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

use plexspaces_proto::pool::v1::*;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{oneshot, watch, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant};
use tracing::debug;

use plexspaces_proto::pool::v1::ElasticPoolError as ElasticPoolErrorProto;

/// Error types for ElasticPool operations
///
/// ## Proto-First Design
/// The proto enum is the source of truth. This wrapper provides:
/// - String messages and Duration (proto enum doesn't have payloads)
/// - thiserror::Error implementation
#[derive(Debug, thiserror::Error)]
pub enum ElasticPoolError {
    /// The requested pool was not found
    #[error("Pool not found: {0}")]
    PoolNotFound(String),

    /// A checkout request exceeded the given wait duration
    #[error("Checkout timeout: waited {0:?} for actor")]
    CheckoutTimeout(Duration),

    /// All actors are busy and the pool has reached its maximum size
    #[error("Pool exhausted: all actors busy, max size reached")]
    PoolExhausted,

    /// The circuit breaker is open due to too many recent failures
    #[error("Circuit open: too many failures")]
    CircuitOpen,

    /// The pool is draining and not accepting new requests
    #[error("Pool draining: not accepting new requests")]
    PoolDraining,

    /// The supplied pool configuration is invalid
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    /// An error was returned from the actor
    #[error("Actor error: {0}")]
    ActorError(String),
}

impl From<ElasticPoolError> for ElasticPoolErrorProto {
    fn from(err: ElasticPoolError) -> Self {
        match err {
            ElasticPoolError::PoolNotFound(_) => {
                ElasticPoolErrorProto::ElasticPoolErrorPoolNotFound
            }
            ElasticPoolError::CheckoutTimeout(_) => {
                ElasticPoolErrorProto::ElasticPoolErrorCheckoutTimeout
            }
            ElasticPoolError::PoolExhausted => ElasticPoolErrorProto::ElasticPoolErrorPoolExhausted,
            ElasticPoolError::CircuitOpen => ElasticPoolErrorProto::ElasticPoolErrorCircuitOpen,
            ElasticPoolError::PoolDraining => ElasticPoolErrorProto::ElasticPoolErrorPoolDraining,
            ElasticPoolError::InvalidConfig(_) => {
                ElasticPoolErrorProto::ElasticPoolErrorInvalidConfig
            }
            ElasticPoolError::ActorError(_) => ElasticPoolErrorProto::ElasticPoolErrorActorError,
        }
    }
}

impl From<ElasticPoolErrorProto> for ElasticPoolError {
    fn from(proto: ElasticPoolErrorProto) -> Self {
        match proto {
            ElasticPoolErrorProto::ElasticPoolErrorUnspecified => {
                ElasticPoolError::ActorError("Unspecified error".to_string())
            }
            ElasticPoolErrorProto::ElasticPoolErrorPoolNotFound => {
                ElasticPoolError::PoolNotFound("Pool not found".to_string())
            }
            ElasticPoolErrorProto::ElasticPoolErrorCheckoutTimeout => {
                ElasticPoolError::CheckoutTimeout(Duration::from_secs(0))
            }
            ElasticPoolErrorProto::ElasticPoolErrorPoolExhausted => ElasticPoolError::PoolExhausted,
            ElasticPoolErrorProto::ElasticPoolErrorCircuitOpen => ElasticPoolError::CircuitOpen,
            ElasticPoolErrorProto::ElasticPoolErrorPoolDraining => ElasticPoolError::PoolDraining,
            ElasticPoolErrorProto::ElasticPoolErrorInvalidConfig => {
                ElasticPoolError::InvalidConfig("Invalid config".to_string())
            }
            ElasticPoolErrorProto::ElasticPoolErrorActorError => {
                ElasticPoolError::ActorError("Actor error".to_string())
            }
        }
    }
}

/// Smallest auto-scaler check interval; shorter configured values are raised to this.
pub const MIN_SCALING_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_SCALING_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(30);
const DEFAULT_MAX_SCALE_STEP: u32 = 10;

/// Convert a protobuf duration (seconds + nanos) into a [`Duration`], rejecting negatives.
fn convert_duration(field: &str, d: &prost_types::Duration) -> Result<Duration, ElasticPoolError> {
    if d.seconds < 0 || !(0..1_000_000_000).contains(&d.nanos) {
        return Err(ElasticPoolError::InvalidConfig(format!(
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
}

impl Worker {
    fn new() -> Self {
        Self {
            state: WorkerState::Available,
        }
    }
}

/// Checkout request waiting in queue
struct CheckoutWaiter {
    response_tx: oneshot::Sender<Result<ActorHandle, ElasticPoolError>>,
}

/// State shared between the pool handles and the auto-scaler task.
///
/// Lock order (always acquire in this order, never hold any across `update_metrics`):
/// `checkout_queue` -> `available_workers` -> `workers` -> `metrics`.
struct Shared {
    config: PoolConfig,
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
    /// Number of busy workers; `drain` waits on this reaching zero.
    busy_tx: watch::Sender<u32>,
}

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
    /// - [`ElasticPoolError::InvalidConfig`]: If sizes are inconsistent or a duration is negative
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_elastic_pool::*;
    /// # use plexspaces_proto::pool::v1::{PoolConfig, ScalingPolicy};
    /// # async fn example() -> Result<(), ElasticPoolError> {
    /// let config = PoolConfig {
    ///     name: "test-pool".to_string(),
    ///     min_size: 2,
    ///     max_size: 10,
    ///     initial_size: 5,
    ///     ..Default::default()
    /// };
    /// let pool = ElasticPool::new(config).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(config: PoolConfig) -> Result<Self, ElasticPoolError> {
        if config.min_size > config.max_size {
            return Err(ElasticPoolError::InvalidConfig(
                "min_size cannot exceed max_size".to_string(),
            ));
        }
        if config.initial_size < config.min_size || config.initial_size > config.max_size {
            return Err(ElasticPoolError::InvalidConfig(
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
            busy_tx: watch::channel(0).0,
            config,
        });
        shared.spawn_workers(initial_size).await;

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
    /// - [`ElasticPoolError::CheckoutTimeout`]: If no worker available within timeout
    /// - [`ElasticPoolError::PoolDraining`]: If pool is draining
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_elastic_pool::*;
    /// # async fn example(pool: &ElasticPool) -> Result<(), ElasticPoolError> {
    /// let handle = pool.checkout(std::time::Duration::from_secs(5)).await?;
    /// // Use worker...
    /// pool.checkin(handle).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn checkout(&self, timeout: Duration) -> Result<ActorHandle, ElasticPoolError> {
        self.inner.shared.checkout(timeout).await
    }

    /// Checkin an actor to pool
    ///
    /// ## Arguments
    /// * `handle` - Handle returned from checkout()
    ///
    /// ## Errors
    /// - [`ElasticPoolError::ActorError`]: The worker is unknown or is not checked out
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_elastic_pool::*;
    /// # async fn example(pool: &ElasticPool) -> Result<(), ElasticPoolError> {
    /// let handle = pool.checkout(std::time::Duration::from_secs(5)).await?;
    /// // Use worker...
    /// pool.checkin(handle).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn checkin(&self, handle: ActorHandle) -> Result<(), ElasticPoolError> {
        self.inner.shared.checkin(handle.actor_id).await
    }

    /// Get pool metrics
    pub async fn get_metrics(&self) -> Result<PoolMetrics, ElasticPoolError> {
        // Overlay the live scaling_state: pause/resume only update `scaling_state`, the
        // metrics cache is refreshed lazily.
        let shared = &self.inner.shared;
        let mut m = shared.metrics.read().await.clone();
        m.scaling_state = shared.scaling_state.read().await.clone() as i32;
        Ok(m)
    }

    /// Scale pool to absolute size
    pub async fn scale_to(&self, size: u32) -> Result<(), ElasticPoolError> {
        let shared = &self.inner.shared;
        let current_size = shared.workers.read().await.len() as u32;
        if size > current_size {
            shared.spawn_workers((size - current_size) as usize).await;
        } else if size < current_size {
            shared.remove_workers((current_size - size) as usize).await;
        }
        Ok(())
    }

    /// Scale pool by relative amount, clamped to `min_size..=max_size`
    pub async fn scale_by(&self, delta: i32) -> Result<(), ElasticPoolError> {
        let shared = &self.inner.shared;
        let current_size = shared.workers.read().await.len() as i64;
        let new_size = (current_size + delta as i64)
            .max(shared.config.min_size as i64)
            .min(shared.config.max_size as i64);
        self.scale_to(new_size as u32).await
    }

    /// Pause auto-scaling
    pub async fn pause_scaling(&self) -> Result<(), ElasticPoolError> {
        *self.inner.shared.scaling_state.write().await = ScalingState::ScalingStatePaused;
        Ok(())
    }

    /// Resume auto-scaling
    pub async fn resume_scaling(&self) -> Result<(), ElasticPoolError> {
        *self.inner.shared.scaling_state.write().await = ScalingState::ScalingStateStable;
        Ok(())
    }

    /// Drain pool: stop accepting checkouts and wait until every worker is checked in.
    ///
    /// Returns the pool size on success, or [`ElasticPoolError::CheckoutTimeout`] if workers
    /// are still checked out when `timeout` elapses.
    pub async fn drain(&self, timeout: Duration) -> Result<u32, ElasticPoolError> {
        let shared = &self.inner.shared;
        shared.draining.store(true, Ordering::SeqCst);

        let mut busy_rx = shared.busy_tx.subscribe();
        let drained = tokio::time::timeout(timeout, busy_rx.wait_for(|busy| *busy == 0))
            .await
            .map(|r| r.is_ok());
        if drained != Ok(true) {
            return Err(ElasticPoolError::CheckoutTimeout(timeout));
        }
        Ok(shared.workers.read().await.len() as u32)
    }

    /// Delete pool: stop the auto-scaler (waiting for it to exit), reject new checkouts and
    /// remove all idle workers.
    pub async fn delete(&self, _force: bool) -> Result<(), ElasticPoolError> {
        let owner = &self.inner;
        owner.shutdown_tx.send_replace(true);
        if let Some(handle) = owner.scaler.lock().await.take() {
            // A cancelled/panicked scaler is already stopped; nothing more to do.
            let _ = handle.await;
        }

        let shared = &owner.shared;
        shared.draining.store(true, Ordering::SeqCst);
        *shared.scaling_state.write().await = ScalingState::ScalingStatePaused;
        let count = shared.workers.read().await.len();
        shared.remove_workers(count).await;
        Ok(())
    }
}

impl Shared {
    /// Spawn N idle workers.
    async fn spawn_workers(&self, count: usize) {
        {
            let mut available = self.available_workers.lock().await;
            let mut workers = self.workers.write().await;
            for _ in 0..count {
                let worker_id = ulid::Ulid::new().to_string();
                workers.insert(worker_id.clone(), Worker::new());
                available.push_back(worker_id);
            }
        }
        self.update_metrics().await;
    }

    /// Remove up to N idle workers; busy workers are never removed. Returns the number removed.
    async fn remove_workers(&self, count: usize) -> usize {
        let removed = {
            let mut available = self.available_workers.lock().await;
            let mut workers = self.workers.write().await;
            let take = count.min(available.len());
            for worker_id in available.drain(..take) {
                workers.remove(&worker_id);
            }
            take
        };
        self.update_metrics().await;
        removed
    }

    async fn checkout(&self, timeout: Duration) -> Result<ActorHandle, ElasticPoolError> {
        if self.draining.load(Ordering::SeqCst) {
            return Err(ElasticPoolError::PoolDraining);
        }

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
            let (tx, rx) = oneshot::channel();
            queue.push_back(CheckoutWaiter { response_tx: tx });
            rx
        };
        self.update_metrics().await;

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ElasticPoolError::ActorError(
                "Checkout channel closed".to_string(),
            )),
            Err(_) => {
                self.metrics.write().await.total_timeouts += 1;
                Err(ElasticPoolError::CheckoutTimeout(timeout))
            }
        }
    }

    /// Mark a worker busy and build its handle. Callers refresh metrics afterwards.
    async fn set_busy(&self, worker_id: &str) -> Result<ActorHandle, ElasticPoolError> {
        {
            let mut workers = self.workers.write().await;
            let worker = workers.get_mut(worker_id).ok_or_else(|| {
                ElasticPoolError::ActorError(format!("Actor {worker_id} not found"))
            })?;
            worker.state = WorkerState::Busy;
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
            checkout_id: ulid::Ulid::new().to_string(),
            metadata: HashMap::new(),
        })
    }

    async fn checkin(&self, worker_id: String) -> Result<(), ElasticPoolError> {
        {
            let mut workers = self.workers.write().await;
            let worker = workers.get_mut(&worker_id).ok_or_else(|| {
                ElasticPoolError::ActorError(format!("Actor {worker_id} not found during checkin"))
            })?;
            if worker.state != WorkerState::Busy {
                return Err(ElasticPoolError::ActorError(format!(
                    "Actor {worker_id} is not checked out"
                )));
            }
            worker.state = WorkerState::Available;
        }
        self.metrics.write().await.total_checkins += 1;

        self.release(&worker_id).await;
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
        let current = self.workers.read().await.len() as u32;
        let to_add = self
            .scale_amount(current)
            .min(self.config.max_size.saturating_sub(current));
        if to_add == 0 {
            return;
        }
        self.spawn_workers(to_add as usize).await;
        *self.last_scale_up.lock().await = Some(Instant::now());
        debug!(pool = %self.config.name, from = current, to = current + to_add, load, "scaled up");
    }

    /// Remove idle workers, never going below `min_size`.
    async fn scale_down(&self, load: f64) {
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

    fn config_with(interval: ProtoDuration, strategy: Strategy, max_step: u32) -> PoolConfig {
        PoolConfig {
            name: "test-pool".to_string(),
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
        let pool = ElasticPool::new(config).await.unwrap();
        let handles = checkout_n(&pool, busy).await;
        (pool, handles)
    }

    #[tokio::test(start_paused = true)]
    async fn test_create_pool() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!(metrics.total_actors, 5);
        assert_eq!(metrics.available_actors, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_checkout_checkin() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
        let handle = pool.checkout(Duration::from_secs(1)).await.unwrap();
        assert!(!handle.actor_id.is_empty());

        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!(metrics.busy_actors, 1);
        assert_eq!(metrics.available_actors, 4);

        pool.checkin(handle).await.unwrap();
        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!(metrics.busy_actors, 0);
        assert_eq!(metrics.available_actors, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_double_checkin_rejected() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
        let handle = pool.checkout(Duration::from_secs(1)).await.unwrap();
        pool.checkin(handle.clone()).await.unwrap();
        assert!(pool.checkin(handle).await.is_err());
        assert_eq!(pool.get_metrics().await.unwrap().available_actors, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_checkout_timeout_then_checkin_does_not_strand_worker() {
        let mut config = manual_config();
        config.min_size = 1;
        config.initial_size = 1;
        let pool = ElasticPool::new(config).await.unwrap();

        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();
        let err = pool.checkout(Duration::from_secs(5)).await.unwrap_err();
        assert!(matches!(err, ElasticPoolError::CheckoutTimeout(_)));
        assert_eq!(pool.get_metrics().await.unwrap().total_timeouts, 1);

        // The timed-out waiter is still queued; checkin must skip it, not hand it the worker.
        pool.checkin(held).await.unwrap();
        let metrics = pool.get_metrics().await.unwrap();
        assert_eq!((metrics.busy_actors, metrics.available_actors), (0, 1));
        assert!(pool.checkout(Duration::from_secs(1)).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_waiter_receives_checked_in_worker() {
        let mut config = manual_config();
        config.min_size = 1;
        config.initial_size = 1;
        let pool = ElasticPool::new(config).await.unwrap();
        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();

        let waiter_pool = pool.clone();
        let waiter =
            tokio::spawn(async move { waiter_pool.checkout(Duration::from_secs(60)).await });
        tokio::task::yield_now().await;
        pool.checkin(held.clone()).await.unwrap();

        let got = waiter.await.unwrap().unwrap();
        assert_eq!(got.actor_id, held.actor_id);
        assert_eq!(pool.get_metrics().await.unwrap().busy_actors, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_scale_to_and_by_respect_limits() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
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
    async fn test_pause_resume_scaling() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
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
        let pool = ElasticPool::new(config).await.unwrap();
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
        let pool = ElasticPool::new(config).await.unwrap();
        let _held = checkout_n(&pool, 8).await;
        shared(&pool).scaling_tick().await; // would double to 16
        assert_eq!(size(&pool).await, 10);
    }

    #[tokio::test(start_paused = true)]
    async fn test_exponential_scale_down_clamped_to_min_size() {
        let mut config = config_with(HOUR, Strategy::StrategyExponential, 100);
        config.initial_size = 4;
        let pool = ElasticPool::new(config).await.unwrap();
        shared(&pool).scaling_tick().await; // would halve to 0; min_size is 2
        assert_eq!(size(&pool).await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_unset_max_scale_step_uses_default() {
        let mut config = config_with(HOUR, Strategy::StrategyExponential, 0);
        config.max_size = 100;
        config.initial_size = 20;
        let pool = ElasticPool::new(config).await.unwrap();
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
        let pool = ElasticPool::new(config).await.unwrap();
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
        let pool = ElasticPool::new(config).await.unwrap();
        assert_eq!(shared(&pool).scaling_interval, MIN_SCALING_INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn test_negative_durations_rejected() {
        let negative = ProtoDuration {
            seconds: -1,
            nanos: 0,
        };
        let config = config_with(negative.clone(), Strategy::StrategyIncremental, 5);
        let err = ElasticPool::new(config).await.err().unwrap();
        assert!(matches!(err, ElasticPoolError::InvalidConfig(m) if m.contains("scaling_check_interval")));

        let mut config = manual_config();
        config.scaling_policy.as_mut().unwrap().cooldown = Some(negative);
        let err = ElasticPool::new(config).await.err().unwrap();
        assert!(matches!(err, ElasticPoolError::InvalidConfig(m) if m.contains("cooldown")));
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
        assert!(convert_duration("x", &bad_nanos).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn test_dropping_a_clone_keeps_scaler_running() {
        let interval = ProtoDuration {
            seconds: 0,
            nanos: 100_000_000,
        };
        let config = config_with(interval, Strategy::StrategyIncremental, 5);
        let pool = ElasticPool::new(config).await.unwrap();
        drop(pool.clone());
        let _held = checkout_n(&pool, 5).await;

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(size(&pool).await, 6);
    }

    #[tokio::test(start_paused = true)]
    async fn test_dropping_last_handle_stops_scaler() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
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
    async fn test_delete_stops_scaler_and_rejects_checkout() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();
        pool.delete(false).await.unwrap();

        assert!(pool.inner.scaler.lock().await.is_none());
        assert_eq!(size(&pool).await, 1, "busy worker is not removed");
        assert!(matches!(
            pool.checkout(Duration::from_secs(1)).await,
            Err(ElasticPoolError::PoolDraining)
        ));
        pool.checkin(held).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn test_drain_waits_for_checkin() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
        let held = pool.checkout(Duration::from_secs(1)).await.unwrap();

        let drain_pool = pool.clone();
        let drain_task =
            tokio::spawn(async move { drain_pool.drain(Duration::from_secs(5)).await });
        tokio::task::yield_now().await;
        pool.checkin(held).await.unwrap();

        assert_eq!(drain_task.await.unwrap().unwrap(), 5);
        // The original handle is still fully functional after a clone is dropped.
        assert_eq!(size(&pool).await, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_drain_times_out_with_busy_workers() {
        let pool = ElasticPool::new(manual_config()).await.unwrap();
        let _held = pool.checkout(Duration::from_secs(1)).await.unwrap();
        let err = pool.drain(Duration::from_secs(5)).await.unwrap_err();
        assert!(matches!(err, ElasticPoolError::CheckoutTimeout(_)));
    }

    #[tokio::test]
    async fn test_invalid_config() {
        let mut config = manual_config();
        config.min_size = 10;
        config.max_size = 5;
        assert!(ElasticPool::new(config).await.is_err());

        let mut config = manual_config();
        config.initial_size = 11;
        assert!(ElasticPool::new(config).await.is_err());
    }
}
