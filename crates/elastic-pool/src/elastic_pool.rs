// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! ElasticPool - Auto-scaling actor pool
//!
//! Core implementation of dynamic actor pool with automatic scaling based on load.
//!
//! ## Ownership
//! [`ElasticPool`] is a cheap, clonable handle. All clones share one `PoolOwner`; the
//! background auto-scaler task is stopped when the last clone is dropped or when
//! [`ElasticPool::delete`] is called, whichever comes first.
//!
//! ## Load and timing units
//! * `current_load` is a ratio in `0.0..=1.0`: `min(1, (busy + waiting) / total)`.
//!   `scaling_threshold` and `scale_down_threshold` use the same unit.
//! * Protobuf durations (`scaling_check_interval`, `ScalingPolicy.cooldown`) are converted
//!   with seconds and nanos, negative values are rejected, and the check interval is
//!   clamped to at least [`MIN_SCALING_INTERVAL`].

use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::actor::v1::{ActorSpawnSpec, ActorVisibility};
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::pool::v1::*;
use plexspaces_service_traits::{ActorFactory, ActorId, PoolServiceError};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{oneshot, watch, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant};
use tracing::{debug, warn};

/// Where a pool's workers run: the factory that spawns and stops them and the scope (tenant and
/// namespace) they belong to. A pool never reaches outside its scope.
///
/// Only the scope is kept, not the request that created the pool: background scaling and
/// replacement spawns must not run with that caller's grants or request id.
#[derive(Clone)]
pub struct WorkerHost {
    /// Spawns and stops the worker actors.
    pub factory: Arc<dyn ActorFactory>,
    /// Tenant of the pool; every worker is spawned and stopped in it.
    pub tenant_id: String,
    /// Namespace of the pool.
    pub namespace: String,
}

impl WorkerHost {
    /// The context the pool's background work runs under: its own scope, nothing else.
    fn scope_ctx(&self) -> RequestContext {
        RequestContext::new_without_auth(self.tenant_id.clone(), self.namespace.clone())
    }
}

/// Smallest auto-scaler check interval; shorter configured values are raised to this.
pub const MIN_SCALING_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_SCALING_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(30);
const DEFAULT_MAX_SCALE_STEP: u32 = 10;

/// Convert a protobuf duration (seconds + nanos) into a [`Duration`], rejecting negatives.
fn convert_duration(field: &str, d: &prost_types::Duration) -> Result<Duration, PoolServiceError> {
    if d.seconds < 0 || !(0..1_000_000_000).contains(&d.nanos) {
        return Err(PoolServiceError::InvalidConfig(format!(
            "{field} must be a non-negative duration (seconds={}, nanos={})",
            d.seconds, d.nanos
        )));
    }
    Ok(Duration::new(d.seconds as u64, d.nanos as u32))
}

/// Actor state tracking in pool
#[derive(Debug, Clone, PartialEq)]
enum WorkerState {
    Available,
    Busy,
}

/// Actor metadata in pool
struct Worker {
    state: WorkerState,
    /// The checkout the worker is busy for; only a checkin naming it releases the worker.
    checkout_id: Option<String>,
}

impl Worker {
    fn new() -> Self {
        Self {
            state: WorkerState::Available,
            checkout_id: None,
        }
    }
}

/// Checkout request waiting in queue
struct CheckoutWaiter {
    response_tx: oneshot::Sender<Result<ActorHandle, PoolServiceError>>,
}

/// State shared between the pool handles and the auto-scaler task.
///
/// Lock order (always acquire in this order, never hold any across `update_metrics`):
/// `checkout_queue` -> `available_workers` -> `workers` -> `metrics`.
struct Shared {
    config: PoolConfig,
    host: WorkerHost,
    scaling_interval: Duration,
    cooldown: Duration,
    workers: RwLock<HashMap<String, Worker>>,
    available_workers: Mutex<VecDeque<String>>,
    checkout_queue: Mutex<VecDeque<CheckoutWaiter>>,
    metrics: RwLock<PoolMetrics>,
    scaling_state: RwLock<ScalingState>,
    last_scale_up: Mutex<Option<Instant>>,
    last_scale_down: Mutex<Option<Instant>>,
    draining: AtomicBool,
    /// Held while the worker count is decided and changed, so concurrent resizes and the
    /// auto-scaler cannot overshoot `max_size`.
    resize: Mutex<()>,
    /// Longest a checkout may wait whatever the caller asks (`PoolConfig.checkout_timeout`).
    max_checkout_wait: Option<Duration>,
    /// Number of busy workers; `drain` waits on this reaching zero.
    busy_tx: watch::Sender<u32>,
}

/// Most checkouts that may wait at once; more are refused as exhausted so a flood of waiters
/// cannot grow the queue (and the metrics scan over it) without bound.
const MAX_WAITERS: usize = 1024;

/// Scale-up threshold when the config leaves `scaling_threshold` at 0.
const DEFAULT_SCALING_THRESHOLD: f64 = 0.8;

/// Scale-down threshold when the config leaves `scale_down_threshold` at 0.
const DEFAULT_SCALE_DOWN_THRESHOLD: f64 = 0.3;

/// Owns the auto-scaler task; dropped when the last [`ElasticPool`] clone goes away.
struct PoolOwner {
    shared: Arc<Shared>,
    shutdown_tx: watch::Sender<bool>,
    scaler: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for PoolOwner {
    fn drop(&mut self) {
        self.shutdown_tx.send_replace(true);
        if let Some(handle) = self.scaler.get_mut().take() {
            handle.abort();
        }
    }
}

/// ElasticPool - Auto-scaling actor pool
///
/// Cloning is cheap and yields another handle to the same pool. The auto-scaler stops when
/// the last handle is dropped or [`ElasticPool::delete`] is called.
#[derive(Clone)]
pub struct ElasticPool {
    inner: Arc<PoolOwner>,
}

impl ElasticPool {
    /// Create a new elastic pool with given configuration
    ///
    /// ## Arguments
    /// * `config` - Pool configuration (min/max size, scaling policy, etc.)
    ///
    /// ## Returns
    /// A new `ElasticPool` instance ready for use
    ///
    /// ## Errors
    /// - [`PoolServiceError::InvalidConfig`]: If sizes are inconsistent or a duration is negative
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_elastic_pool::*;
    /// # use plexspaces_proto::pool::v1::{PoolConfig, ScalingPolicy};
    /// # async fn example(host: WorkerHost) -> Result<(), PoolServiceError> {
    /// let config = PoolConfig {
    ///     name: "test-pool".to_string(),
    ///     min_size: 2,
    ///     max_size: 10,
    ///     initial_size: 5,
    ///     ..Default::default()
    /// };
    /// let pool = ElasticPool::new(config, host).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(mut config: PoolConfig, host: WorkerHost) -> Result<Self, PoolServiceError> {
        // 0 is the proto default, not a threshold: a pool that scaled up at any load above 0
        // and never scaled down would follow from taking it literally.
        if config.scaling_threshold <= 0.0 {
            config.scaling_threshold = DEFAULT_SCALING_THRESHOLD;
        }
        if config.scale_down_threshold <= 0.0 {
            config.scale_down_threshold = DEFAULT_SCALE_DOWN_THRESHOLD;
        }
        if config.min_size > config.max_size {
            return Err(PoolServiceError::InvalidConfig(
                "min_size cannot exceed max_size".to_string(),
            ));
        }
        if config.initial_size < config.min_size || config.initial_size > config.max_size {
            return Err(PoolServiceError::InvalidConfig(
                "initial_size must be between min_size and max_size".to_string(),
            ));
        }

        let scaling_interval = match config.scaling_check_interval.as_ref() {
            Some(d) => convert_duration("scaling_check_interval", d)?.max(MIN_SCALING_INTERVAL),
            None => DEFAULT_SCALING_INTERVAL,
        };
        let cooldown = match config.scaling_policy.as_ref().and_then(|p| p.cooldown.as_ref()) {
            Some(d) => convert_duration("scaling_policy.cooldown", d)?,
            None => DEFAULT_COOLDOWN,
        };

        let max_checkout_wait = match config.checkout_timeout.as_ref() {
            Some(d) => Some(convert_duration("checkout_timeout", d)?),
            None => None,
        };
        let initial_size = config.initial_size as usize;
        let shared = Arc::new(Shared {
            scaling_interval,
            cooldown,
            workers: RwLock::new(HashMap::new()),
            available_workers: Mutex::new(VecDeque::new()),
            checkout_queue: Mutex::new(VecDeque::new()),
            metrics: RwLock::new(Self::initial_metrics(&config)),
            scaling_state: RwLock::new(ScalingState::ScalingStateStable),
            last_scale_up: Mutex::new(None),
            last_scale_down: Mutex::new(None),
            draining: AtomicBool::new(false),
            resize: Mutex::new(()),
            max_checkout_wait,
            busy_tx: watch::channel(0).0,
            host,
            config,
        });
        shared.spawn_workers(initial_size).await?;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let scaler = tokio::spawn(shared.clone().auto_scaler_loop(shutdown_rx));
        Ok(Self {
            inner: Arc::new(PoolOwner {
                shared,
                shutdown_tx,
                scaler: Mutex::new(Some(scaler)),
            }),
        })
    }

    /// Initialize metrics structure
    fn initial_metrics(config: &PoolConfig) -> PoolMetrics {
        PoolMetrics {
            name: config.name.clone(),
            scaling_state: ScalingState::ScalingStateStable as i32,
            circuit_state: "closed".to_string(),
            ..Default::default()
        }
    }

    /// Checkout a worker from pool
    ///
    /// ## Arguments
    /// * `timeout` - Maximum time to wait for available worker
    ///
    /// ## Returns
    /// `ActorHandle` for the checked-out worker
    ///
    /// ## Errors
    /// - [`PoolServiceError::CheckoutTimeout`]: If no worker available within timeout
    /// - [`PoolServiceError::PoolDraining`]: If pool is draining
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_elastic_pool::*;
    /// # async fn example(pool: &ElasticPool) -> Result<(), PoolServiceError> {
    /// let handle = pool.checkout(std::time::Duration::from_secs(5)).await?;
    /// // Use worker...
    /// pool.checkin(handle, true).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn checkout(&self, timeout: Duration) -> Result<ActorHandle, PoolServiceError> {
        self.inner.shared.checkout(timeout).await
    }

    /// Checkin an actor to pool
    ///
    /// ## Arguments
    /// * `handle` - Handle returned from checkout()
    ///
    /// ## Errors
    /// - [`PoolServiceError::InvalidCheckout`]: The handle's checkout is not an open one of this
    ///   pool (unknown, already returned, or another worker's)
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_elastic_pool::*;
    /// # async fn example(pool: &ElasticPool) -> Result<(), PoolServiceError> {
    /// let handle = pool.checkout(std::time::Duration::from_secs(5)).await?;
    /// // Use worker...
    /// pool.checkin(handle, true).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn checkin(
        &self,
        handle: ActorHandle,
        healthy: bool,
    ) -> Result<(), PoolServiceError> {
        self.inner
            .shared
            .checkin(&handle.actor_id, &handle.checkout_id, healthy)
            .await
    }

    /// Get pool metrics
    pub async fn get_metrics(&self) -> Result<PoolMetrics, PoolServiceError> {
        // Overlay the live scaling_state: pause/resume only update `scaling_state`, the
        // metrics cache is refreshed lazily.
        let shared = &self.inner.shared;
        let mut m = shared.metrics.read().await.clone();
        m.scaling_state = shared.scaling_state.read().await.clone() as i32;
        Ok(m)
    }

    /// Scale pool to an absolute size, clamped to `min_size..=max_size` (the quota counts
    /// `max_size`, so a size beyond it must never be reachable)
    pub async fn scale_to(&self, size: u32) -> Result<(), PoolServiceError> {
        let shared = &self.inner.shared;
        let _resize = shared.resize.lock().await;
        let size = size.clamp(shared.config.min_size, shared.config.max_size);
        let current_size = shared.workers.read().await.len() as u32;
        if size > current_size {
            shared.spawn_workers((size - current_size) as usize).await?;
        } else if size < current_size {
            shared.remove_workers((current_size - size) as usize).await;
        }
        Ok(())
    }

    /// Scale pool by relative amount, clamped to `min_size..=max_size`
    pub async fn scale_by(&self, delta: i32) -> Result<(), PoolServiceError> {
        let shared = &self.inner.shared;
        let current_size = shared.workers.read().await.len() as i64;
        let new_size = (current_size + delta as i64)
            .max(shared.config.min_size as i64)
            .min(shared.config.max_size as i64);
        self.scale_to(new_size as u32).await
    }

    /// Pause auto-scaling
    pub async fn pause_scaling(&self) -> Result<(), PoolServiceError> {
        *self.inner.shared.scaling_state.write().await = ScalingState::ScalingStatePaused;
        Ok(())
    }

    /// Resume auto-scaling
    pub async fn resume_scaling(&self) -> Result<(), PoolServiceError> {
        *self.inner.shared.scaling_state.write().await = ScalingState::ScalingStateStable;
        Ok(())
    }

    /// Drain pool: stop accepting checkouts and wait until every worker is checked in.
    ///
    /// Returns the pool size on success, or [`PoolServiceError::CheckoutTimeout`] if workers
    /// are still checked out when `timeout` elapses.
    pub async fn drain(&self, timeout: Duration) -> Result<u32, PoolServiceError> {
        let shared = &self.inner.shared;
        shared.draining.store(true, Ordering::SeqCst);

        let mut busy_rx = shared.busy_tx.subscribe();
        let drained = tokio::time::timeout(timeout, busy_rx.wait_for(|busy| *busy == 0))
            .await
            .map(|r| r.is_ok());
        if drained != Ok(true) {
            return Err(PoolServiceError::CheckoutTimeout(timeout));
        }
        Ok(shared.workers.read().await.len() as u32)
    }

    /// Delete pool: stop the auto-scaler (waiting for it to exit), reject new checkouts and
    /// stop every idle worker. Workers still checked out are an error unless `force` is set,
    /// which stops them too (their holders' next call fails).
    pub async fn delete(&self, force: bool) -> Result<(), PoolServiceError> {
        let owner = &self.inner;
        let shared = &owner.shared;
        {
            // The refusal and the draining flag are one step under the workers lock: a checkout
            // cannot start between them, and a refused delete leaves the pool untouched.
            let workers = shared.workers.write().await;
            let checked_out =
                workers.values().filter(|worker| worker.state == WorkerState::Busy).count();
            if checked_out > 0 && !force {
                return Err(PoolServiceError::PoolBusy(format!(
                    "pool {} has {checked_out} workers checked out; drain it first or delete \
                     with force",
                    shared.config.name
                )));
            }
            shared.draining.store(true, Ordering::SeqCst);
        }

        owner.shutdown_tx.send_replace(true);
        if let Some(handle) = owner.scaler.lock().await.take() {
            // A cancelled/panicked scaler is already stopped; nothing more to do.
            let _ = handle.await;
        }

        shared.draining.store(true, Ordering::SeqCst);
        *shared.scaling_state.write().await = ScalingState::ScalingStatePaused;
        let count = shared.workers.read().await.len();
        shared.remove_workers(count).await;
        let busy: Vec<String> = shared.workers.write().await.drain().map(|(id, _)| id).collect();
        for worker_id in &busy {
            shared.stop_worker(worker_id).await;
        }
        shared.update_metrics().await;
        Ok(())
    }
}

impl Shared {
    /// Spawns `count` idle workers as real actors of the template's behavior class, in the
    /// pool's scope. A pool that ends up smaller than asked keeps working (the scaler tries
    /// again); asking for workers and getting none is an error carrying the first failure.
    async fn spawn_workers(&self, count: usize) -> Result<usize, PoolServiceError> {
        let mut spawned = Vec::with_capacity(count);
        let mut first_error = None;
        for _ in 0..count {
            match self.spawn_worker().await {
                Ok(worker_id) => spawned.push(worker_id),
                Err(error) => {
                    warn!(pool = %self.config.name, %error, "could not spawn a pool worker");
                    first_error.get_or_insert(error);
                }
            }
        }
        if spawned.is_empty() {
            if let Some(error) = first_error {
                return Err(error);
            }
        }
        let created = self.park_new_workers(spawned).await;
        self.update_metrics().await;
        Ok(created)
    }

    /// Adds freshly spawned workers as available, unless the pool is draining or deleted by
    /// now: then they are stopped instead, so a delete never leaves running actors behind.
    /// Returns the number added.
    async fn park_new_workers(&self, worker_ids: Vec<String>) -> usize {
        let rejected = {
            let mut available = self.available_workers.lock().await;
            let mut workers = self.workers.write().await;
            if self.draining.load(Ordering::SeqCst) {
                worker_ids
            } else {
                for worker_id in &worker_ids {
                    workers.insert(worker_id.clone(), Worker::new());
                    available.push_back(worker_id.clone());
                }
                drop(workers);
                drop(available);
                for worker_id in &worker_ids {
                    self.serve_waiter_with(worker_id).await;
                }
                return worker_ids.len();
            }
        };
        for worker_id in &rejected {
            self.stop_worker(worker_id).await;
        }
        0
    }

    /// Gives an available worker to the first queued checkout, if one is waiting: a pool that
    /// grew because of waiters must serve them, not wait for the next checkin.
    async fn serve_waiter_with(&self, worker_id: &str) {
        let queue = self.checkout_queue.lock().await;
        if !queue.iter().any(|waiter| !waiter.response_tx.is_closed()) {
            return;
        }
        let taken = {
            let mut available = self.available_workers.lock().await;
            available.iter().position(|id| id == worker_id).and_then(|at| available.remove(at))
        };
        drop(queue);
        if let Some(worker_id) = taken {
            self.release(&worker_id).await;
        }
    }

    /// Spawns one worker actor and returns its canonical id.
    async fn spawn_worker(&self) -> Result<String, PoolServiceError> {
        let actor_type = self
            .config
            .actor_config
            .as_ref()
            .map(|actor| actor.actor_type.clone())
            .filter(|actor_type| !actor_type.is_empty())
            .ok_or_else(|| {
                PoolServiceError::InvalidConfig("actor_config.actor_type is required".to_string())
            })?;
        let spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: format!("{}-{}", self.config.name, ulid::Ulid::new()),
                actor_type,
            }),
            namespace: self.host.namespace.clone(),
            tenant_id: self.host.tenant_id.clone(),
            visibility: ActorVisibility::ActorVisibilityPublic as i32,
            labels: HashMap::from([("pool".to_string(), self.config.name.clone())]),
            ..Default::default()
        };
        let sender = self
            .host
            .factory
            .spawn_actor(&self.host.scope_ctx(), &spec, vec![])
            .await
            .map_err(|e| PoolServiceError::ActorError(e.to_string()))?;
        sender.actor_id().ok_or_else(|| {
            PoolServiceError::ActorError("the spawned worker has no actor id".to_string())
        })
    }

    /// Stops a worker actor; a failure is logged (the worker is already out of the pool).
    async fn stop_worker(&self, worker_id: &str) {
        let stopped = match ActorId::from_canonical(worker_id) {
            Ok(actor_id) => {
                self.host.factory.stop_actor(&self.host.scope_ctx(), &actor_id).await
            }
            Err(error) => Err(error.to_string().into()),
        };
        if let Err(error) = stopped {
            warn!(
                pool = %self.config.name, worker = worker_id, %error,
                "could not stop a pool worker"
            );
        }
    }

    /// Remove up to N idle workers and stop their actors; busy workers are never removed.
    /// Returns the number removed.
    async fn remove_workers(&self, count: usize) -> usize {
        let removed: Vec<String> = {
            let mut available = self.available_workers.lock().await;
            let mut workers = self.workers.write().await;
            let take = count.min(available.len());
            let ids: Vec<String> = available.drain(..take).collect();
            for worker_id in &ids {
                workers.remove(worker_id);
            }
            ids
        };
        for worker_id in &removed {
            self.stop_worker(worker_id).await;
        }
        self.update_metrics().await;
        removed.len()
    }

    async fn checkout(&self, timeout: Duration) -> Result<ActorHandle, PoolServiceError> {
        if self.draining.load(Ordering::SeqCst) {
            return Err(PoolServiceError::PoolDraining);
        }
        let timeout = self.max_checkout_wait.map_or(timeout, |max| timeout.min(max));

        // Hold the queue lock while looking at `available_workers` so a concurrent release
        // cannot slip a worker in between "none available" and "enqueued".
        let rx = {
            let mut queue = self.checkout_queue.lock().await;
            let maybe_worker = self.available_workers.lock().await.pop_front();
            if let Some(worker_id) = maybe_worker {
                drop(queue);
                let handle = self.set_busy(&worker_id).await;
                self.update_metrics().await;
                return handle;
            }
            // Waiters that timed out are only dropped here or when a worker is released, so a
            // saturated pool purges them on every new wait.
            queue.retain(|waiter| !waiter.response_tx.is_closed());
            if queue.len() >= MAX_WAITERS {
                return Err(PoolServiceError::PoolExhausted);
            }
            let (tx, rx) = oneshot::channel();
            queue.push_back(CheckoutWaiter { response_tx: tx });
            rx
        };
        self.update_metrics().await;

        let mut rx = rx;
        match tokio::time::timeout(timeout, &mut rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(PoolServiceError::ActorError(
                "Checkout channel closed".to_string(),
            )),
            Err(_) => {
                // A worker handed over between the timer and now is ours: taking it keeps it
                // from staying busy for a caller that already gave up.
                rx.close();
                if let Ok(handed_over) = rx.try_recv() {
                    return handed_over;
                }
                self.metrics.write().await.total_timeouts += 1;
                Err(PoolServiceError::CheckoutTimeout(timeout))
            }
        }
    }

    /// Mark a worker busy and build its handle. Callers refresh metrics afterwards.
    async fn set_busy(&self, worker_id: &str) -> Result<ActorHandle, PoolServiceError> {
        let checkout_id = ulid::Ulid::new().to_string();
        {
            let mut workers = self.workers.write().await;
            let worker = workers.get_mut(worker_id).ok_or_else(|| {
                PoolServiceError::ActorError(format!("Actor {worker_id} not found"))
            })?;
            worker.state = WorkerState::Busy;
            worker.checkout_id = Some(checkout_id.clone());
        }
        self.metrics.write().await.total_checkouts += 1;

        let wall_clock = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        Ok(ActorHandle {
            actor_id: worker_id.to_string(),
            pool_name: self.config.name.clone(),
            checkout_time: Some(prost_types::Timestamp {
                seconds: wall_clock.as_secs() as i64,
                nanos: wall_clock.subsec_nanos() as i32,
            }),
            checkout_id,
            metadata: HashMap::new(),
        })
    }

    /// Returns a worker. `checkout_id` must be the one `set_busy` issued for it, so a caller
    /// can only return what it checked out; an unhealthy worker is stopped and replaced.
    async fn checkin(
        &self,
        worker_id: &str,
        checkout_id: &str,
        healthy: bool,
    ) -> Result<(), PoolServiceError> {
        {
            let mut workers = self.workers.write().await;
            let matches = workers.get(worker_id).is_some_and(|worker| {
                worker.state == WorkerState::Busy
                    && worker.checkout_id.as_deref() == Some(checkout_id)
            });
            if !matches {
                // One answer for unknown, idle and foreign: the caller learns nothing about
                // other checkouts.
                return Err(PoolServiceError::InvalidCheckout(format!(
                    "{worker_id} is not checked out under {checkout_id}"
                )));
            }
            if healthy {
                if let Some(worker) = workers.get_mut(worker_id) {
                    worker.state = WorkerState::Available;
                    worker.checkout_id = None;
                }
            } else {
                workers.remove(worker_id);
            }
        }
        self.metrics.write().await.total_checkins += 1;

        if healthy {
            self.release(worker_id).await;
        } else {
            self.stop_worker(worker_id).await;
            // Keep the size: the replacement serves the first waiter or parks as available.
            match self.spawn_worker().await {
                Ok(replacement) => {
                    // Parked (and handed to a waiter), or stopped when the pool is being deleted.
                    self.park_new_workers(vec![replacement]).await;
                }
                Err(error) => {
                    warn!(
                        pool = %self.config.name, %error,
                        "could not replace an unhealthy worker"
                    );
                }
            }
        }
        self.update_metrics().await;
        Ok(())
    }

    /// Hand a returned worker to the first live waiter, or park it as available.
    async fn release(&self, worker_id: &str) {
        let mut queue = self.checkout_queue.lock().await;
        loop {
            let Some(waiter) = queue.pop_front() else {
                self.available_workers
                    .lock()
                    .await
                    .push_back(worker_id.to_string());
                if let Some(w) = self.workers.write().await.get_mut(worker_id) {
                    w.state = WorkerState::Available;
                }
                return;
            };
            if waiter.response_tx.is_closed() {
                continue; // waiter timed out; never strand a worker on it
            }
            let handed_over = self.set_busy(worker_id).await;
            let failed = handed_over.is_err();
            if waiter.response_tx.send(handed_over).is_ok() || failed {
                return;
            }
        }
    }

    /// Recompute the metrics snapshot from live state.
    async fn update_metrics(&self) {
        let (total, busy, avail_len, waiting) = {
            let queue = self.checkout_queue.lock().await;
            let available = self.available_workers.lock().await;
            let workers = self.workers.read().await;
            let busy = workers
                .values()
                .filter(|w| w.state == WorkerState::Busy)
                .count() as u32;
            let waiting = queue.iter().filter(|w| !w.response_tx.is_closed()).count() as u32;
            (workers.len() as u32, busy, available.len() as u32, waiting)
        };
        let scaling_state = self.scaling_state.read().await.clone() as i32;

        let mut metrics = self.metrics.write().await;
        metrics.total_actors = total;
        metrics.available_actors = avail_len;
        metrics.busy_actors = busy;
        metrics.waiting_requests = waiting;
        metrics.current_load = if total > 0 {
            ((busy + waiting) as f64 / total as f64).min(1.0)
        } else {
            0.0
        };
        metrics.scaling_state = scaling_state;
        drop(metrics);
        self.busy_tx.send_replace(busy);
    }

    /// Auto-scaler main loop; exits when the shutdown flag flips or its sender is dropped.
    async fn auto_scaler_loop(self: Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(self.scaling_interval) => {}
                _ = shutdown_rx.changed() => break,
            }
            self.scaling_tick().await;
        }
    }

    /// One scaling decision: scale up above `scaling_threshold`, down below
    /// `scale_down_threshold`, subject to size limits and cooldown.
    async fn scaling_tick(&self) {
        if *self.scaling_state.read().await == ScalingState::ScalingStatePaused {
            return;
        }
        self.update_metrics().await;
        let (load, total) = {
            let m = self.metrics.read().await;
            (m.current_load, m.total_actors)
        };

        if load > self.config.scaling_threshold
            && total < self.config.max_size
            && self.cooldown_elapsed(&self.last_scale_up).await
        {
            self.scale_up(load).await;
        } else if load < self.config.scale_down_threshold
            && total > self.config.min_size
            && self.cooldown_elapsed(&self.last_scale_down).await
        {
            self.scale_down(load).await;
        }
    }

    /// True when no scaling of this direction happened within the cooldown window.
    async fn cooldown_elapsed(&self, last: &Mutex<Option<Instant>>) -> bool {
        match *last.lock().await {
            Some(at) => at.elapsed() >= self.cooldown,
            None => true,
        }
    }

    /// Add workers, never exceeding `max_size`.
    async fn scale_up(&self, load: f64) {
        let _resize = self.resize.lock().await;
        let current = self.workers.read().await.len() as u32;
        let to_add = self
            .scale_amount(current)
            .min(self.config.max_size.saturating_sub(current));
        if to_add == 0 {
            return;
        }
        if self.spawn_workers(to_add as usize).await.is_err() {
            return; // logged; the next tick tries again
        }
        *self.last_scale_up.lock().await = Some(Instant::now());
        debug!(pool = %self.config.name, from = current, to = current + to_add, load, "scaled up");
    }

    /// Remove idle workers, never going below `min_size`.
    async fn scale_down(&self, load: f64) {
        let _resize = self.resize.lock().await;
        let current = self.workers.read().await.len() as u32;
        let to_remove = self
            .scale_amount(current)
            .min(current.saturating_sub(self.config.min_size));
        let removed = self.remove_workers(to_remove as usize).await as u32;
        if removed == 0 {
            return;
        }
        *self.last_scale_down.lock().await = Some(Instant::now());
        debug!(pool = %self.config.name, from = current, to = current - removed, load, "scaled down");
    }

    /// Workers to add/remove for the configured strategy, within the policy's step bounds
    /// (`max_scale_step == 0` means the default of 10).
    fn scale_amount(&self, current_size: u32) -> u32 {
        use scaling_policy::Strategy;

        let policy = self.config.scaling_policy.as_ref();
        let strategy = policy
            .and_then(|p| Strategy::try_from(p.strategy).ok())
            .unwrap_or(Strategy::StrategyIncremental);

        let amount = match strategy {
            Strategy::StrategyIncremental => 1,
            Strategy::StrategyPercentage => {
                let factor = policy.map(|p| p.scale_factor).unwrap_or(0.5);
                ((current_size as f64) * factor).max(1.0) as u32
            }
            Strategy::StrategyExponential => current_size, // Double or halve
            Strategy::StrategyCustom => 1, // Custom scaling function not implemented; steps by one
        };

        let min_step = policy.map(|p| p.min_scale_step).unwrap_or(1).max(1);
        let max_step = match policy.map(|p| p.max_scale_step) {
            Some(step) if step > 0 => step,
            _ => DEFAULT_MAX_SCALE_STEP,
        };
        amount.max(min_step).min(max_step.max(min_step))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::pool::v1::scaling_policy::Strategy;
    use prost_types::Duration as ProtoDuration;

    const HOUR: ProtoDuration = ProtoDuration {
        seconds: 3600,
        nanos: 0,
    };

    use crate::test_support::{test_host, test_host_with_factory};

    fn config_with(interval: ProtoDuration, strategy: Strategy, max_step: u32) -> PoolConfig {
        PoolConfig {
            name: "test-pool".to_string(),
            actor_config: Some(ActorConfig {
                actor_type: "Worker".to_string(),
                ..Default::default()
            }),
            min_size: 2,
            max_size: 10,
            initial_size: 5,
            scaling_threshold: 0.8,
            scale_down_threshold: 0.3,
            scaling_check_interval: Some(interval),
            scaling_policy: Some(ScalingPolicy {
                strategy: strategy as i32,
                scale_factor: 0.5,
                min_scale_step: 1,
                max_scale_step: max_step,
                cooldown: Some(ProtoDuration {
                    seconds: 1,
                    nanos: 0,
                }),
            }),
            ..Default::default()
        }
    }

    /// Config whose background scaler effectively never fires; tests drive `scaling_tick`.
    fn manual_config() -> PoolConfig {
        config_with(HOUR, Strategy::StrategyIncremental, 5)
    }

    fn shared(pool: &ElasticPool) -> &Arc<Shared> {
        &pool.inner.shared
    }

    async fn size(pool: &ElasticPool) -> u32 {
        pool.get_metrics().await.unwrap().total_actors
    }

    async fn checkout_n(pool: &ElasticPool, n: usize) -> Vec<ActorHandle> {
        let mut handles = Vec::new();
        for _ in 0..n {
            handles.push(pool.checkout(Duration::from_secs(1)).await.unwrap());
        }
        handles
    }

    async fn pool_with(total: u32, busy: usize) -> (ElasticPool, Vec<ActorHandle>) {
        let mut config = manual_config();
        config.min_size = 2;
        config.max_size = 20;
        config.initial_size = total;
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        let handles = checkout_n(&pool, busy).await;
        (pool, handles)
    }

    #[tokio::test(start_paused = true)]
    async fn test_create_pool() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!(metrics.total_actors, 5);
        assert_eq!(metrics.available_actors, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_checkout_checkin() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        let handle = pool.checkout(Duration::from_secs(1)).await.unwrap();
        assert!(!handle.actor_id.is_empty());

        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!(metrics.busy_actors, 1);
        assert_eq!(metrics.available_actors, 4);

        pool.checkin(handle, true).await.unwrap();
        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!(metrics.busy_actors, 0);
        assert_eq!(metrics.available_actors, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_double_checkin_rejected() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        let handle = pool.checkout(Duration::from_secs(1)).await.unwrap();
        pool.checkin(handle.clone(), true).await.unwrap();
        let id = handle.actor_id.clone();
        let err = pool.checkin(handle, true).await.unwrap_err();
        assert!(matches!(&err, PoolServiceError::InvalidCheckout(m) if m.contains(&id)), "{err:?}");
        assert_eq!(pool.get_metrics().await.unwrap().available_actors, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_checkout_timeout_then_checkin_does_not_strand_worker() {
        let mut config = manual_config();
        config.min_size = 1;
        config.initial_size = 1;
        let pool = ElasticPool::new(config, test_host()).await.unwrap();

        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();
        let err = pool.checkout(Duration::from_secs(5)).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::CheckoutTimeout(_)));
        assert_eq!(pool.get_metrics().await.unwrap().total_timeouts, 1);

        // The timed-out waiter is still queued; checkin must skip it, not hand it the worker.
        pool.checkin(held, true).await.unwrap();
        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!((metrics.busy_actors, metrics.available_actors), (0, 1));
        assert!(pool.checkout(Duration::from_secs(1)).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_waiter_receives_checked_in_worker() {
        let mut config = manual_config();
        config.min_size = 1;
        config.initial_size = 1;
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();

        let waiter_pool = pool.clone();
        let waiter =
            tokio::spawn(async move { waiter_pool.checkout(Duration::from_secs(60)).await });
        tokio::task::yield_now().await;
        pool.checkin(held.clone(), true).await.unwrap();

        let got = waiter.await.unwrap().unwrap();
        assert_eq!(got.actor_id, held.actor_id);
        assert_eq!(pool.get_metrics().await.unwrap().busy_actors, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_scale_to_and_by_respect_limits() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        pool.scale_to(8).await.unwrap();
        assert_eq!(size(&pool).await, 8);
        pool.scale_to(3).await.unwrap();
        assert_eq!(size(&pool).await, 3);
        pool.scale_by(100).await.unwrap();
        assert_eq!(size(&pool).await, 10);
        pool.scale_by(-100).await.unwrap();
        assert_eq!(size(&pool).await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn scale_to_never_goes_beyond_the_configured_size() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        pool.scale_to(1000).await.unwrap();
        assert_eq!(size(&pool).await, 10, "max_size bounds every way of growing the pool");
        pool.scale_to(0).await.unwrap();
        assert_eq!(size(&pool).await, 2, "and min_size every way of shrinking it");
    }

    #[tokio::test(start_paused = true)]
    async fn unset_thresholds_take_the_documented_defaults() {
        let mut config = manual_config();
        config.scaling_threshold = 0.0;
        config.scale_down_threshold = 0.0;
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        let config = &pool.inner.shared.config;
        assert_eq!((config.scaling_threshold, config.scale_down_threshold), (0.8, 0.3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_checkout_waits_at_most_the_pools_checkout_timeout() {
        let mut config = manual_config();
        config.checkout_timeout = Some(ProtoDuration { seconds: 0, nanos: 100_000_000 });
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        for _ in 0..5 {
            pool.checkout(Duration::from_secs(1)).await.unwrap();
        }

        let err = pool.checkout(Duration::from_secs(3600)).await.unwrap_err();

        assert!(
            matches!(err, PoolServiceError::CheckoutTimeout(d) if d == Duration::from_millis(100)),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_waiters_do_not_pile_up_in_a_saturated_pool() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        for _ in 0..5 {
            pool.checkout(Duration::from_secs(1)).await.unwrap();
        }
        for _ in 0..200 {
            let err = pool.checkout(Duration::from_millis(1)).await.unwrap_err();
            assert!(matches!(err, PoolServiceError::CheckoutTimeout(_)), "{err:?}");
        }
        assert!(pool.inner.shared.checkout_queue.lock().await.len() <= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_added_for_a_waiting_checkout_serves_it() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        for _ in 0..5 {
            pool.checkout(Duration::from_secs(1)).await.unwrap();
        }
        let waiting = pool.clone();
        let waiter = tokio::spawn(async move { waiting.checkout(Duration::from_secs(3600)).await });
        tokio::task::yield_now().await;

        pool.scale_to(6).await.unwrap();

        let handle = waiter.await.unwrap().unwrap();
        assert!(!handle.actor_id.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_that_finishes_spawning_after_delete_is_stopped_not_leaked() {
        let (host, factory) = test_host_with_factory();
        let pool = ElasticPool::new(manual_config(), host).await.unwrap();
        pool.delete(false).await.unwrap();
        let stopped_by_delete = factory.stopped.lock().unwrap().len();

        let late = "late//Worker::ns1@node1".to_string();
        let parked = pool.inner.shared.park_new_workers(vec![late.clone()]).await;

        assert_eq!(parked, 0);
        assert_eq!(size(&pool).await, 0);
        let stopped = factory.stopped.lock().unwrap();
        assert_eq!(stopped.len(), stopped_by_delete + 1);
        assert!(stopped.contains(&late));
    }

    #[tokio::test(start_paused = true)]
    async fn test_pause_resume_scaling() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        pool.pause_scaling().await.unwrap();
        let state = pool.get_metrics().await.unwrap().scaling_state;
        assert_eq!(state, ScalingState::ScalingStatePaused as i32);
        pool.resume_scaling().await.unwrap();
        let state = pool.get_metrics().await.unwrap().scaling_state;
        assert_eq!(state, ScalingState::ScalingStateStable as i32);
    }

    #[tokio::test(start_paused = true)]
    async fn test_paused_scaler_does_not_scale() {
        let (pool, _held) = pool_with(10, 10).await;
        pool.pause_scaling().await.unwrap();
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 10);
    }

    #[tokio::test(start_paused = true)]
    async fn test_load_is_a_ratio() {
        let (pool, _held) = pool_with(10, 1).await;
        let load = pool.get_metrics().await.unwrap().current_load;
        assert!((load - 0.1).abs() < 1e-9, "load was {load}");
    }

    #[tokio::test(start_paused = true)]
    async fn test_load_counts_waiters_and_is_capped() {
        let mut config = manual_config();
        config.min_size = 1;
        config.initial_size = 1;
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        let _held = pool.checkout(Duration::from_secs(1)).await.unwrap();
        let waiter_pool = pool.clone();
        let _w1 = tokio::spawn(async move { waiter_pool.checkout(Duration::from_secs(60)).await });
        tokio::task::yield_now().await;
        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!(metrics.waiting_requests, 1);
        assert_eq!(metrics.current_load, 1.0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_one_busy_of_ten_scales_down_not_up() {
        let (pool, _held) = pool_with(10, 1).await; // load 0.1: below 0.3, far below 0.8
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 9);
    }

    #[tokio::test(start_paused = true)]
    async fn test_scale_up_threshold_boundary() {
        let (pool, _held) = pool_with(10, 8).await; // load == 0.8, not strictly above
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 10);

        let (pool, _held) = pool_with(10, 9).await; // load 0.9 > 0.8
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 11);
    }

    #[tokio::test(start_paused = true)]
    async fn test_scale_down_threshold_boundary() {
        let (pool, _held) = pool_with(10, 3).await; // load == 0.3, not strictly below
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 10);

        let (pool, _held) = pool_with(10, 2).await; // load 0.2 < 0.3
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 9);
    }

    #[tokio::test(start_paused = true)]
    async fn test_cooldown_gates_repeated_scaling() {
        let (pool, _held) = pool_with(10, 10).await;
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 11);
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 11, "still within the 1s cooldown");

        tokio::time::advance(Duration::from_secs(1)).await;
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 12);
    }

    #[tokio::test(start_paused = true)]
    async fn test_exponential_scale_up_clamped_to_max_size() {
        let mut config = config_with(HOUR, Strategy::StrategyExponential, 100);
        config.initial_size = 8;
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        let _held = checkout_n(&pool, 8).await;
        shared(&pool).scaling_tick().await; // would double to 16
        assert_eq!(size(&pool).await, 10);
    }

    #[tokio::test(start_paused = true)]
    async fn test_exponential_scale_down_clamped_to_min_size() {
        let mut config = config_with(HOUR, Strategy::StrategyExponential, 100);
        config.initial_size = 4;
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        shared(&pool).scaling_tick().await; // would halve to 0; min_size is 2
        assert_eq!(size(&pool).await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_unset_max_scale_step_uses_default() {
        let mut config = config_with(HOUR, Strategy::StrategyExponential, 0);
        config.max_size = 100;
        config.initial_size = 20;
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        let _held = checkout_n(&pool, 20).await;
        shared(&pool).scaling_tick().await;
        assert_eq!(size(&pool).await, 20 + DEFAULT_MAX_SCALE_STEP);
    }

    #[tokio::test(start_paused = true)]
    async fn test_background_scaler_scales_on_sub_second_interval() {
        let interval = ProtoDuration {
            seconds: 0,
            nanos: 100_000_000,
        };
        let config = config_with(interval, Strategy::StrategyIncremental, 5);
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        let _held = checkout_n(&pool, 5).await;
        assert_eq!(shared(&pool).scaling_interval, Duration::from_millis(100));

        // Auto-advance fires the scaler's 100ms timers once every task is idle.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(size(&pool).await, 6);
    }

    #[tokio::test(start_paused = true)]
    async fn test_zero_interval_is_clamped_to_minimum() {
        let config = config_with(
            ProtoDuration {
                seconds: 0,
                nanos: 0,
            },
            Strategy::StrategyIncremental,
            5,
        );
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        assert_eq!(shared(&pool).scaling_interval, MIN_SCALING_INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn test_negative_durations_rejected() {
        let negative = ProtoDuration {
            seconds: -1,
            nanos: 0,
        };
        let config = config_with(negative.clone(), Strategy::StrategyIncremental, 5);
        let err = ElasticPool::new(config, test_host()).await.err().unwrap();
        assert!(matches!(err, PoolServiceError::InvalidConfig(m) if m.contains("scaling_check_interval")));

        let mut config = manual_config();
        config.scaling_policy.as_mut().unwrap().cooldown = Some(negative);
        let err = ElasticPool::new(config, test_host()).await.err().unwrap();
        assert!(matches!(err, PoolServiceError::InvalidConfig(m) if m.contains("cooldown")));
    }

    #[test]
    fn test_convert_duration_uses_seconds_and_nanos() {
        let d = ProtoDuration {
            seconds: 2,
            nanos: 500_000_000,
        };
        assert_eq!(
            convert_duration("x", &d).unwrap(),
            Duration::from_millis(2500)
        );
        let bad_nanos = ProtoDuration {
            seconds: 0,
            nanos: 1_000_000_000,
        };
        assert!(matches!(
            convert_duration("x", &bad_nanos),
            Err(PoolServiceError::InvalidConfig(m))
                if m == "x must be a non-negative duration (seconds=0, nanos=1000000000)"
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn test_dropping_a_clone_keeps_scaler_running() {
        let interval = ProtoDuration {
            seconds: 0,
            nanos: 100_000_000,
        };
        let config = config_with(interval, Strategy::StrategyIncremental, 5);
        let pool = ElasticPool::new(config, test_host()).await.unwrap();
        drop(pool.clone());
        let _held = checkout_n(&pool, 5).await;

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(size(&pool).await, 6);
    }

    #[tokio::test(start_paused = true)]
    async fn test_dropping_last_handle_stops_scaler() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        let weak = Arc::downgrade(shared(&pool));
        let clone = pool.clone();
        drop(pool);
        assert!(weak.upgrade().is_some(), "a clone is still alive");
        drop(clone);

        // Yield so the aborted scaler task is dropped by the runtime.
        tokio::task::yield_now().await;
        assert!(weak.upgrade().is_none(), "scaler must release the pool state");
    }

    #[tokio::test(start_paused = true)]
    async fn delete_refuses_while_a_worker_is_checked_out_and_leaves_the_pool_working() {
        let (host, factory) = test_host_with_factory();
        let pool = ElasticPool::new(manual_config(), host).await.unwrap();
        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();

        let err = pool.delete(false).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::PoolBusy(_)), "{err:?}");
        assert!(factory.stopped.lock().unwrap().is_empty(), "nothing was stopped");
        assert!(pool.inner.scaler.lock().await.is_some(), "the scaler still runs");

        pool.checkin(held, true).await.unwrap();
        pool.delete(false).await.unwrap();
        assert_eq!(factory.stopped.lock().unwrap().len(), 5, "every worker actor is stopped");
        assert_eq!(size(&pool).await, 0);
        assert!(pool.inner.scaler.lock().await.is_none());
        assert!(matches!(
            pool.checkout(Duration::from_secs(1)).await,
            Err(PoolServiceError::PoolDraining)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_forced_delete_also_stops_the_checked_out_workers() {
        let (host, factory) = test_host_with_factory();
        let pool = ElasticPool::new(manual_config(), host).await.unwrap();
        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();

        pool.delete(true).await.unwrap();

        assert_eq!(factory.stopped.lock().unwrap().len(), 5);
        assert!(factory.stopped.lock().unwrap().contains(&held.actor_id));
        let err = pool.checkin(held, true).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::InvalidCheckout(_)), "{err:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_checkin_must_name_its_own_checkout() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        let first = pool.checkout(Duration::from_secs(1)).await.unwrap();
        let second = pool.checkout(Duration::from_secs(1)).await.unwrap();

        let mut forged = first.clone();
        forged.checkout_id = second.checkout_id.clone();
        let err = pool.checkin(forged, true).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::InvalidCheckout(_)), "{err:?}");
        let mut unknown = first.clone();
        unknown.actor_id = "nobody".to_string();
        let err = pool.checkin(unknown, true).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::InvalidCheckout(_)), "{err:?}");

        // The real handles still work: nothing was released by the refused calls.
        pool.checkin(first, true).await.unwrap();
        pool.checkin(second, true).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_unhealthy_checkin_stops_the_worker_and_keeps_the_size() {
        let (host, factory) = test_host_with_factory();
        let pool = ElasticPool::new(manual_config(), host).await.unwrap();
        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();

        pool.checkin(held.clone(), false).await.unwrap();

        assert_eq!(*factory.stopped.lock().unwrap(), vec![held.actor_id.clone()]);
        assert_eq!(size(&pool).await, 5, "a replacement was spawned");
        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!((metrics.busy_actors, metrics.available_actors), (0, 5));
    }

    #[tokio::test(start_paused = true)]
    async fn workers_are_real_actors_and_a_pool_whose_workers_cannot_start_is_an_error() {
        let (host, factory) = test_host_with_factory();
        factory.fail_spawn.store(true, Ordering::SeqCst);
        let err = ElasticPool::new(manual_config(), host).await.err().unwrap();
        let refused = matches!(&err, PoolServiceError::ActorError(m) if m.contains("spawn refused"));
        assert!(refused, "{err:?}");
        assert_eq!(factory.next.load(Ordering::SeqCst), 0);

        factory.fail_spawn.store(false, Ordering::SeqCst);
        let host = WorkerHost {
            factory: factory.clone(),
            tenant_id: "t1".to_string(),
            namespace: "ns1".to_string(),
        };
        let _pool = ElasticPool::new(manual_config(), host).await.unwrap();
        assert_eq!(factory.next.load(Ordering::SeqCst), 5, "one actor per worker");
    }

    #[tokio::test(start_paused = true)]
    async fn test_drain_waits_for_checkin() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();

        let drain_pool = pool.clone();
        let drain_task =
            tokio::spawn(async move { drain_pool.drain(Duration::from_secs(5)).await });
        tokio::task::yield_now().await;
        pool.checkin(held, true).await.unwrap();

        assert_eq!(drain_task.await.unwrap().unwrap(), 5);
        // The original handle is still fully functional after a clone is dropped.
        assert_eq!(size(&pool).await, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_drain_times_out_with_busy_workers() {
        let pool = ElasticPool::new(manual_config(), test_host()).await.unwrap();
        let _held = pool.checkout(Duration::from_secs(1)).await.unwrap();
        let err = pool.drain(Duration::from_secs(5)).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::CheckoutTimeout(_)));
    }

    #[tokio::test]
    async fn test_invalid_config() {
        let mut config = manual_config();
        config.min_size = 10;
        config.max_size = 5;
        assert!(matches!(
            ElasticPool::new(config, test_host()).await,
            Err(PoolServiceError::InvalidConfig(m)) if m == "min_size cannot exceed max_size"
        ));

        let mut config = manual_config();
        config.initial_size = 11;
        assert!(matches!(
            ElasticPool::new(config, test_host()).await,
            Err(PoolServiceError::InvalidConfig(m)) if m == "initial_size must be between min_size and max_size"
        ));
    }
}
