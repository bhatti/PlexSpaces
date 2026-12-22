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

//! The node's background task service: durable queues drained by elastic-pool workers.
//!
//! # Purpose
//! Implements [`BackgroundTaskService`]. `submit` records the task and enqueues it on the
//! `tasks/<queue>` channel of the caller's scope; one worker loop per `(tenant, namespace,
//! queue)` claims tasks, runs each on a worker checked out of the queue's pool, retries with
//! backoff and records the result.
//!
//! # Who is the authority (decision D12)
//! The queue row is. Its claim (token and lease) decides who owns a task, and its delivery count
//! is the attempt number. The record in the key-value store is a read model written only by the
//! claim holder, so no two writers race and the store needs no compare-and-swap. The cases where
//! the two disagree:
//! 1. Record written, enqueue failed: `submit` removes the record and returns the error. A crash
//!    between the two leaves a PENDING record that nothing will ever run (see "Known limits").
//! 2. Enqueued, record write failed: the claim holder recreates the record from the row.
//! 3. A record's TTL is applied only once it is terminal, never while the task is pending.
//! 4. A duplicate delivery (a lapsed lease): the claim holder rewrites the record by task id,
//!    which is idempotent.
//!
//! # Known limits
//! * A RUNNING task cannot be cancelled; `cancel` of one is `AlreadyFinished`.
//! * Priority is recorded but does not reorder a queue; `initial_delay` is applied by the claim
//!   holder deferring the row.
//! * A task is run at most `visibility_timeout_seconds` (the queue's lease) minus a margin; a
//!   longer run would be claimed again and run twice, so it is cut off and counts as a failed
//!   attempt.
//! * A crash between writing the record and enqueueing leaves an orphan PENDING record; nothing
//!   expires it yet (tracked in PROJECT_TRACKER.md).
//! * A worker loop is retired after `LANE_IDLE_RETIRE` without work and restarted by the next
//!   submit; a periodic sweep also restarts lanes for durable queues that hold due work.
//! * Cancelling a delayed task never lets it run, but its row stays queued until its due time: it
//!   still counts toward `max_pending` and the completion event is published then.
//! * `initial_delay` is at most 7 days (the cancel tombstone's lifetime).

mod store;
#[cfg(test)]
mod tests;

use crate::tasks::store::TaskStore;
use async_trait::async_trait;
use plexspaces_channel::wake::{wait_for_wake, AdaptiveIdle};
use plexspaces_channel::{
    Channel, ChannelError, ChannelRepository, ChannelScope, ClaimOptions, InMemoryChannel,
};
use plexspaces_common::elastic_pool::ElasticPoolService;
use plexspaces_common::event_bus::EventBus;
use plexspaces_common::keyvalue_store::KeyValueStore;
use plexspaces_common::retry::{compute_backoff, should_retry};
use plexspaces_common::task_service::{BackgroundTaskService, TaskServiceError, TaskWorkerClient};
use plexspaces_common::{Clock, RequestContext, RequestContextExt};
use plexspaces_proto::channel::v1::{ChannelConfig, DeliveryGuarantee, OrderingGuarantee};
use plexspaces_proto::common::v1::{Message, RetryPolicy};
use plexspaces_proto::node::v1::{TaskQueueConfig, TaskQuotaConfig};
use plexspaces_proto::tasks::v1::{
    TaskCompletedEvent, TaskRecord, TaskResult, TaskSpec, TaskStatus,
};
use prost::Message as _;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::JoinHandle;

/// Prefix of every task channel name; the rest is the queue name.
pub const TASK_CHANNEL_PREFIX: &str = "tasks/";
const DEFAULT_MAX_PENDING: usize = 10_000;
const DEFAULT_LEASE_SECONDS: u32 = 30;
const DEFAULT_RESULT_TTL_SECONDS: u64 = 3600;
const DEFAULT_MAX_CONCURRENCY: usize = 8;
/// Left of the lease when a run is cut off, so the claim is still ours when we settle it.
const LEASE_MARGIN: Duration = Duration::from_secs(1);
const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_CEILING: Duration = Duration::from_secs(5);
const MAX_QUEUE_NAME_LEN: usize = 64;
/// Most attempts a retry policy may allow (the proto bound of `RetryPolicy.max_attempts`).
const MAX_ATTEMPTS: u32 = 1000;
/// Delivery budget of a task channel: the service decides when a task fails, so the channel's own
/// limit only guards against a row that never settles. The extra deliveries cover `initial_delay`
/// deferrals and a store hiccup.
const CHANNEL_MAX_DELIVERIES: u32 = MAX_ATTEMPTS + 2;
/// How long a claim waits before redelivery when the record store could not be read.
const STORE_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Longest `initial_delay`: a cancel tombstone lives 7 days, so a longer delay could outlive it.
const MAX_INITIAL_DELAY_SECS: i64 = 7 * 24 * 3600;
/// How often idle lanes are retired and durable queues are searched for stranded work.
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// A lane unused this long, with nothing queued, is retired; a later submit starts it again.
const LANE_IDLE_RETIRE: Duration = Duration::from_secs(120);
/// Most durable channels one sweep restarts lanes for.
const SWEEP_LIMIT: u32 = 1_000;

/// Refuse a retry policy that would outlast the channel's delivery budget.
fn check_attempts(policy: &RetryPolicy) -> Result<(), TaskServiceError> {
    if policy.max_attempts > MAX_ATTEMPTS {
        return Err(TaskServiceError::InvalidSpec(format!(
            "retry_policy.max_attempts above {MAX_ATTEMPTS}"
        )));
    }
    Ok(())
}

/// Everything the service needs, injected by the node.
pub struct TaskServiceDeps {
    /// `runtime.tasks`: the queues of this node.
    pub queues: Vec<TaskQueueConfig>,
    /// `runtime.task_quota`.
    pub quota: Option<TaskQuotaConfig>,
    /// Holds durable queues; `None` allows only in-memory queues.
    pub repository: Option<Arc<dyn ChannelRepository>>,
    /// Holds task records.
    pub store: Arc<dyn KeyValueStore>,
    /// Source of the workers.
    pub pools: Arc<dyn ElasticPoolService>,
    /// Runs a task on a checked-out worker.
    pub worker: Arc<dyn TaskWorkerClient>,
    /// Receives `TaskCompletedEvent`s.
    pub bus: Arc<EventBus>,
    /// Time source (record timestamps, deadlines, delays).
    pub clock: Arc<dyn Clock>,
}

/// A queue's resolved settings.
struct Queue {
    name: String,
    pool_name: String,
    max_concurrency: usize,
    durable: bool,
    result_ttl: Duration,
    retry_policy: RetryPolicy,
    lease: Duration,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct LaneKey {
    tenant: String,
    namespace: String,
    queue: String,
}

/// The worker loop of one `(tenant, namespace, queue)`.
struct Lane {
    channel: Arc<dyn Channel>,
    wake: Arc<Notify>,
    task: JoinHandle<()>,
    /// Ends this lane only; shutdown ends every lane through it.
    stop: watch::Sender<bool>,
    /// Clock time of the last submit that used the lane.
    last_used_ms: i64,
    /// Tasks queued in this lane and not yet settled. The quota check reads it instead of
    /// counting rows; a sweep corrects any drift from the channel's own count.
    pending: Arc<AtomicU64>,
}

struct Inner {
    /// Monotonic ids: tasks submitted within one millisecond still list in submission order.
    ids: std::sync::Mutex<ulid::Generator>,
    queues: HashMap<String, Arc<Queue>>,
    max_pending: usize,
    max_queues: usize,
    repository: Option<Arc<dyn ChannelRepository>>,
    store: TaskStore,
    pools: Arc<dyn ElasticPoolService>,
    worker: Arc<dyn TaskWorkerClient>,
    bus: Arc<EventBus>,
    clock: Arc<dyn Clock>,
    lanes: Mutex<HashMap<LaneKey, Lane>>,
    stopped: AtomicBool,
    stop: watch::Sender<bool>,
}

/// See the module docs.
pub struct TaskService {
    inner: Arc<Inner>,
}

fn valid_queue_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_QUEUE_NAME_LEN
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl TaskService {
    /// Build the service from `deps`.
    ///
    /// # Errors
    /// [`TaskServiceError::InvalidSpec`] for an invalid or duplicate queue name, and
    /// [`TaskServiceError::Backend`] for a durable queue without a channel repository.
    pub fn start(deps: TaskServiceDeps) -> Result<Arc<Self>, TaskServiceError> {
        let mut queues = HashMap::new();
        for config in &deps.queues {
            if !valid_queue_name(&config.name) {
                return Err(TaskServiceError::InvalidSpec(format!(
                    "invalid queue name '{}'",
                    config.name
                )));
            }
            if config.durable && deps.repository.is_none() {
                return Err(TaskServiceError::Backend(format!(
                    "queue '{}' is durable but the node has no channel repository",
                    config.name
                )));
            }
            let queue = Queue {
                name: config.name.clone(),
                pool_name: config.pool_name.clone(),
                max_concurrency: match config.max_concurrency {
                    0 => DEFAULT_MAX_CONCURRENCY,
                    n => n as usize,
                },
                durable: config.durable,
                result_ttl: Duration::from_secs(match config.result_ttl_seconds {
                    0 => DEFAULT_RESULT_TTL_SECONDS,
                    s => s,
                }),
                retry_policy: config.retry_policy.clone().unwrap_or_default(),
                lease: Duration::from_secs(u64::from(match config.visibility_timeout_seconds {
                    0 => DEFAULT_LEASE_SECONDS,
                    s => s,
                })),
            };
            check_attempts(&queue.retry_policy)?;
            if queues
                .insert(config.name.clone(), Arc::new(queue))
                .is_some()
            {
                return Err(TaskServiceError::InvalidSpec(format!(
                    "duplicate queue name '{}'",
                    config.name
                )));
            }
        }
        let quota = deps.quota.unwrap_or_default();
        let service = Arc::new(Self {
            inner: Arc::new(Inner {
                ids: std::sync::Mutex::new(ulid::Generator::new()),
                queues,
                max_pending: match quota.max_pending {
                    0 => DEFAULT_MAX_PENDING,
                    n => n as usize,
                },
                max_queues: quota.max_queues as usize,
                repository: deps.repository,
                store: TaskStore::new(deps.store),
                pools: deps.pools,
                worker: deps.worker,
                bus: deps.bus,
                clock: deps.clock,
                lanes: Mutex::new(HashMap::new()),
                stopped: AtomicBool::new(false),
                stop: watch::Sender::new(false),
            }),
        });
        tokio::spawn(janitor(service.inner.clone()));
        Ok(service)
    }
}

/// Runs [`Inner::sweep`] every [`SWEEP_INTERVAL`] until the service stops.
async fn janitor(inner: Arc<Inner>) {
    let mut stop = inner.stop.subscribe();
    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = ticker.tick() => inner.sweep().await,
        }
    }
}

fn backend(e: ChannelError) -> TaskServiceError {
    match e {
        ChannelError::ChannelFull(_) => TaskServiceError::QueueFull,
        other => TaskServiceError::Backend(other.to_string()),
    }
}

impl Inner {
    fn scope_ctx(key: &LaneKey) -> RequestContext {
        RequestContext::new_without_auth(key.tenant.clone(), key.namespace.clone())
    }

    /// The channel of `queue` in `ctx`'s scope: in-memory, or the repository's durable one.
    async fn open_channel(
        &self,
        ctx: &RequestContext,
        queue: &Queue,
    ) -> Result<Arc<dyn Channel>, TaskServiceError> {
        let name = format!("{TASK_CHANNEL_PREFIX}{}", queue.name);
        if queue.durable {
            let repository = self.repository.as_ref().expect("checked at start");
            return repository
                .get_or_create_with_claim(
                    ctx,
                    &name,
                    ClaimOptions {
                        lease: queue.lease,
                        max_deliveries: CHANNEL_MAX_DELIVERIES,
                        // The record holds the failure; a dead-letter row would only pile up.
                        keep_dead_letters: false,
                    },
                )
                .await
                .map_err(backend);
        }
        let scope = ChannelScope::from_context(ctx).map_err(backend)?;
        let config = ChannelConfig {
            name: name.clone(),
            delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
            ordering: OrderingGuarantee::OrderingGuaranteeFifo as i32,
            dlq_enabled: false,
            retry_policy: Some(RetryPolicy {
                max_attempts: CHANNEL_MAX_DELIVERIES,
                ..Default::default()
            }),
            visibility_timeout: Some(prost_types::Duration {
                seconds: queue.lease.as_secs() as i64,
                nanos: 0,
            }),
            ..Default::default()
        };
        let channel = InMemoryChannel::with_clock(&scope, config, self.clock.clone())
            .await
            .map_err(backend)?;
        Ok(Arc::new(channel))
    }

    /// The lane of `queue` in `ctx`'s scope, started on first use.
    async fn ensure_lane(
        self: &Arc<Self>,
        ctx: &RequestContext,
        queue: &Arc<Queue>,
    ) -> Result<(Arc<dyn Channel>, Arc<Notify>), TaskServiceError> {
        let key = LaneKey {
            tenant: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            queue: queue.name.clone(),
        };
        if let Some(lane) = self.lanes.lock().expect("lanes poisoned").get_mut(&key) {
            lane.last_used_ms = self.clock.now_ms();
            return Ok((lane.channel.clone(), lane.wake.clone()));
        }
        if self.max_queues > 0 {
            let used = self
                .lanes
                .lock()
                .expect("lanes poisoned")
                .keys()
                .filter(|k| k.tenant == key.tenant && k.namespace == key.namespace)
                .count();
            if used >= self.max_queues {
                return Err(TaskServiceError::QuotaExceeded(format!(
                    "at most {} queues per scope",
                    self.max_queues
                )));
            }
        }
        let channel = self.open_channel(ctx, queue).await?;
        // A durable queue may already hold rows from an earlier run.
        let queued = channel
            .get_stats()
            .await
            .map_or(0, |stats| stats.messages_pending);
        let mut lanes = self.lanes.lock().expect("lanes poisoned");
        if let Some(lane) = lanes.get(&key) {
            return Ok((lane.channel.clone(), lane.wake.clone()));
        }
        if self.stopped.load(Ordering::Acquire) {
            return Err(TaskServiceError::Backend(
                "the task service is shut down".to_string(),
            ));
        }
        let wake = Arc::new(Notify::new());
        let (stop, stop_rx) = watch::channel(false);
        let pending = Arc::new(AtomicU64::new(queued));
        let task = tokio::spawn(run_lane(
            self.clone(),
            key.clone(),
            queue.clone(),
            channel.clone(),
            wake.clone(),
            pending.clone(),
            stop_rx,
        ));
        let last_used_ms = self.clock.now_ms();
        lanes.insert(
            key,
            Lane {
                channel: channel.clone(),
                wake: wake.clone(),
                task,
                stop,
                last_used_ms,
                pending,
            },
        );
        Ok((channel, wake))
    }

    /// Restart lanes for durable queues that hold due work (after a restart, or after a lane was
    /// retired with work still deferred), then retire lanes that stayed idle.
    async fn sweep(self: &Arc<Self>) {
        if let Some(repository) = self.repository.as_ref() {
            match repository
                .pending_channels(TASK_CHANNEL_PREFIX, SWEEP_LIMIT)
                .await
            {
                Ok(due) => {
                    for found in due {
                        let queue = found
                            .channel_name
                            .strip_prefix(TASK_CHANNEL_PREFIX)
                            .and_then(|name| self.queues.get(name))
                            .filter(|q| q.durable);
                        let Some(queue) = queue else { continue };
                        // tenant-source: the scope stored on the pending channel row.
                        let ctx =
                            RequestContext::new_without_auth(found.tenant_id, found.namespace);
                        match self.ensure_lane(&ctx, queue).await {
                            Ok((_, wake)) => wake.notify_one(),
                            Err(e) => {
                                tracing::warn!(error = %e, queue = %queue.name, "tasks: sweep could not start a lane")
                            }
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "tasks: sweep failed"),
            }
        }
        self.retire_idle().await;
    }

    /// Stop the lanes that were unused for [`LANE_IDLE_RETIRE`] and hold nothing. A lane's running
    /// tasks finish first; a later submit (or a sweep, for durable work) starts the lane again.
    async fn retire_idle(&self) {
        let now = self.clock.now_ms();
        let idle_ms = LANE_IDLE_RETIRE.as_millis() as i64;
        let candidates: Vec<(LaneKey, Arc<dyn Channel>, Arc<AtomicU64>)> = self
            .lanes
            .lock()
            .expect("lanes poisoned")
            .iter()
            .filter(|(_, lane)| now.saturating_sub(lane.last_used_ms) >= idle_ms)
            .map(|(key, lane)| (key.clone(), lane.channel.clone(), lane.pending.clone()))
            .collect();
        for (key, channel, pending) in candidates {
            // The channel's own count is the truth; it also corrects the lane's counter.
            let Ok(stats) = channel.get_stats().await else {
                continue;
            };
            pending.store(stats.messages_pending, Ordering::Relaxed);
            if stats.messages_pending != 0 {
                continue;
            }
            let mut lanes = self.lanes.lock().expect("lanes poisoned");
            // A submit since the check keeps the lane.
            if lanes
                .get(&key)
                .is_some_and(|lane| now.saturating_sub(lane.last_used_ms) >= idle_ms)
            {
                if let Some(lane) = lanes.remove(&key) {
                    lane.stop.send_replace(true);
                }
            }
        }
    }

    /// Adds `delta` to the queued count of the lane of `queue_name` in `ctx`'s scope.
    fn count_queued(&self, ctx: &RequestContext, queue_name: &str, delta: i64) {
        let key = LaneKey {
            tenant: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            queue: queue_name.to_string(),
        };
        if let Some(lane) = self.lanes.lock().expect("lanes poisoned").get(&key) {
            let _ = lane
                .pending
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_add_signed(delta))
                });
        }
    }

    /// Pending tasks of `ctx`'s scope across its lanes (no I/O: the lanes keep their counts).
    fn pending_in_scope(&self, ctx: &RequestContext) -> u64 {
        self.lanes
            .lock()
            .expect("lanes poisoned")
            .iter()
            .filter(|(k, _)| k.tenant == ctx.tenant_id() && k.namespace == ctx.namespace())
            .map(|(_, l)| l.pending.load(Ordering::Relaxed))
            .sum()
    }
}

#[async_trait]
impl BackgroundTaskService for TaskService {
    async fn submit(
        &self,
        ctx: &RequestContext,
        spec: TaskSpec,
    ) -> Result<String, TaskServiceError> {
        let inner = &self.inner;
        if inner.stopped.load(Ordering::Acquire) {
            return Err(TaskServiceError::Backend(
                "the task service is shut down".to_string(),
            ));
        }
        if ctx.tenant_id().is_empty() {
            return Err(TaskServiceError::InvalidSpec("empty tenant".to_string()));
        }
        let queue = inner
            .queues
            .get(&spec.queue_name)
            .ok_or_else(|| TaskServiceError::QueueNotFound(spec.queue_name.clone()))?
            .clone();
        if spec.method.is_empty() || spec.method.len() > 64 {
            return Err(TaskServiceError::InvalidSpec(
                "method must be 1..64 characters".to_string(),
            ));
        }
        if spec.payload.len() > 1_048_576 {
            return Err(TaskServiceError::InvalidSpec(
                "payload above 1 MiB".to_string(),
            ));
        }
        if let Some(policy) = spec.retry_policy.as_ref() {
            check_attempts(policy)?;
        }
        let now_ms = inner.clock.now_ms();
        if spec
            .deadline
            .as_ref()
            .is_some_and(|d| timestamp_ms(d) <= now_ms)
        {
            return Err(TaskServiceError::InvalidSpec(
                "deadline already passed".to_string(),
            ));
        }
        if let Some(delay) = spec.initial_delay.as_ref() {
            if !(0..=MAX_INITIAL_DELAY_SECS).contains(&delay.seconds)
                || !(0..1_000_000_000).contains(&delay.nanos)
            {
                return Err(TaskServiceError::InvalidSpec(format!(
                    "initial_delay must be within 0..={MAX_INITIAL_DELAY_SECS} seconds"
                )));
            }
        }
        if !spec.idempotency_key.is_empty() {
            if let Some(existing) = inner
                .store
                .task_for_key(ctx, &queue.name, &spec.idempotency_key)
                .await?
            {
                return Ok(existing);
            }
        }
        let (channel, wake) = inner.ensure_lane(ctx, &queue).await?;
        if inner.pending_in_scope(ctx) >= inner.max_pending as u64 {
            return Err(TaskServiceError::QuotaExceeded(format!(
                "{} pending tasks",
                inner.max_pending
            )));
        }

        let task_id = inner
            .ids
            .lock()
            .expect("id generator poisoned")
            .generate()
            .unwrap_or_else(|_| ulid::Ulid::new())
            .to_string();
        let record = TaskRecord {
            task_id: task_id.clone(),
            spec: Some(spec.clone()),
            status: TaskStatus::TaskStatusPending as i32,
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            submitted_at: Some(timestamp_of(now_ms)),
            ..Default::default()
        };
        inner.store.put_pending(ctx, &record).await?;
        let message = Message {
            id: task_id.clone(),
            payload: record.encode_to_vec(),
            message_type: "task".to_string(),
            timestamp: Some(timestamp_of(now_ms)),
            ..Default::default()
        };
        // Counted before the send: the lane may settle the row before this call returns.
        inner.count_queued(ctx, &queue.name, 1);
        if let Err(e) = channel.send(message).await {
            // Case 1 of the module docs: nothing will ever run this record.
            inner.count_queued(ctx, &queue.name, -1);
            inner.store.delete(ctx, &task_id).await;
            return Err(backend(e));
        }
        wake.notify_one();
        // The key is remembered only once the task is queued, so a failed submit leaves no key
        // pointing at a task that does not exist. Deduplication is best effort: two concurrent
        // submits with one key can both enqueue (the store has no put-if-absent).
        if !spec.idempotency_key.is_empty() {
            if let Err(e) = inner
                .store
                .remember_key(
                    ctx,
                    &queue.name,
                    &spec.idempotency_key,
                    &task_id,
                    queue.result_ttl,
                )
                .await
            {
                tracing::warn!(task_id = %task_id, error = %e, "tasks: idempotency key not recorded");
            }
        }
        metrics::counter!(
            "plexspaces_task_submitted_total",
            "tenant_id" => ctx.tenant_id().to_string(), "namespace" => ctx.namespace().to_string()
        )
        .increment(1);
        Ok(task_id)
    }

    async fn get(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<TaskRecord, TaskServiceError> {
        self.inner.store.get(ctx, task_id).await
    }

    async fn cancel(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<TaskStatus, TaskServiceError> {
        let record = self.inner.store.get(ctx, task_id).await?;
        match TaskStatus::try_from(record.status).unwrap_or(TaskStatus::TaskStatusUnspecified) {
            TaskStatus::TaskStatusCancelled => Ok(TaskStatus::TaskStatusCancelled),
            TaskStatus::TaskStatusPending => {
                self.inner.store.cancel(ctx, task_id).await?;
                // The claim holder may have started the task between the read and the tombstone.
                match self.inner.store.get_raw(ctx, task_id).await? {
                    Some(r) if r.status == TaskStatus::TaskStatusRunning as i32 => {
                        Err(TaskServiceError::AlreadyFinished)
                    }
                    _ => Ok(TaskStatus::TaskStatusCancelled),
                }
            }
            _ => Err(TaskServiceError::AlreadyFinished),
        }
    }

    async fn list(
        &self,
        ctx: &RequestContext,
        offset: usize,
        limit: usize,
        status: Option<TaskStatus>,
    ) -> Result<(Vec<TaskRecord>, bool), TaskServiceError> {
        self.inner.store.list(ctx, offset, limit, status).await
    }

    async fn shutdown(&self, timeout: Duration) {
        self.inner.stopped.store(true, Ordering::Release);
        self.inner.stop.send_replace(true);
        let tasks: Vec<JoinHandle<()>> = self
            .inner
            .lanes
            .lock()
            .expect("lanes poisoned")
            .drain()
            .map(|(_, lane)| {
                lane.stop.send_replace(true);
                lane.task
            })
            .collect();
        let settle = async {
            for task in tasks {
                let _ = task.await;
            }
        };
        if tokio::time::timeout(timeout, settle).await.is_err() {
            tracing::warn!("tasks: workers did not settle within the shutdown timeout");
        }
    }
}

fn timestamp_ms(t: &prost_types::Timestamp) -> i64 {
    t.seconds
        .saturating_mul(1000)
        .saturating_add(i64::from(t.nanos) / 1_000_000)
}

fn timestamp_of(ms: i64) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
    }
}

/// Claim tasks one at a time (a permit per task, so a lane never runs more than its
/// concurrency) and hand each to its own task; wait for a wake when the queue is empty.
async fn run_lane(
    inner: Arc<Inner>,
    key: LaneKey,
    queue: Arc<Queue>,
    channel: Arc<dyn Channel>,
    wake: Arc<Notify>,
    pending: Arc<AtomicU64>,
    mut stop: watch::Receiver<bool>,
) {
    let permits = Arc::new(Semaphore::new(queue.max_concurrency));
    let mut idle = AdaptiveIdle::new(plexspaces_channel::wake::IDLE_MIN, IDLE_CEILING);
    let ctx = Inner::scope_ctx(&key);
    loop {
        if *stop.borrow() {
            break;
        }
        let permit = tokio::select! {
            permit = permits.clone().acquire_owned() => permit.expect("semaphore never closed"),
            _ = stop.wait_for(|stopped| *stopped) => break,
        };
        match channel.try_receive(1).await {
            Ok(mut claimed) if !claimed.is_empty() => {
                idle.reset();
                let message = claimed.remove(0);
                let (inner, queue, channel, ctx, pending) = (
                    inner.clone(),
                    queue.clone(),
                    channel.clone(),
                    ctx.clone(),
                    pending.clone(),
                );
                tokio::spawn(async move {
                    run_claimed(&inner, &queue, &channel, &ctx, &pending, message).await;
                    drop(permit);
                });
            }
            Ok(_) => {
                drop(permit);
                wait_for_wake(&mut idle, &wake, &mut stop).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, queue = %queue.name, "tasks: claim failed");
                drop(permit);
                wait_for_wake(&mut idle, &wake, &mut stop).await;
            }
        }
    }
    // Running tasks finish: take every permit back before the lane is gone.
    let _ = permits.acquire_many(queue.max_concurrency as u32).await;
}

/// Run one claimed task to its next state and settle the claim.
async fn run_claimed(
    inner: &Arc<Inner>,
    queue: &Queue,
    channel: &Arc<dyn Channel>,
    ctx: &RequestContext,
    pending: &AtomicU64,
    message: Message,
) {
    let task_id = message.id.clone();
    let now_ms = inner.clock.now_ms();
    let claimed_at = tokio::time::Instant::now();

    // The row is the authority: the record is rebuilt from it when the store lost it (case 2).
    let mut rebuilt = false;
    let mut record = match inner.store.get_raw(ctx, &task_id).await {
        Ok(Some(record)) => record,
        Err(e) => {
            // Unreadable is not missing: running now could repeat a finished task.
            tracing::warn!(task_id = %task_id, error = %e, "tasks: record store unavailable");
            let _ = channel.nack(&task_id, true, Some(STORE_RETRY_DELAY)).await;
            return;
        }
        Ok(None) => match TaskRecord::decode(message.payload.as_slice()) {
            Ok(record) => {
                rebuilt = true;
                record
            }
            Err(e) => {
                tracing::error!(task_id = %task_id, error = %e, "tasks: undecodable task row");
                settle(channel, pending, &task_id, true, false).await;
                return;
            }
        },
    };
    let spec = record.spec.clone().unwrap_or_default();
    // Attempts live in the record: a deferral or store retry also redelivers the row, so the
    // delivery count would overstate them. A rebuilt record falls back to the delivery count.
    let attempt = if rebuilt {
        message.delivery_count + 1
    } else {
        record.attempts + 1
    };
    let status = |r: &TaskRecord| {
        TaskStatus::try_from(r.status).unwrap_or(TaskStatus::TaskStatusUnspecified)
    };

    // Cancelled before it started, or already finished by an earlier delivery.
    let tombstone = match inner.store.is_cancelled(ctx, &task_id).await {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(task_id = %task_id, error = %e, "tasks: record store unavailable");
            let _ = channel.nack(&task_id, true, Some(STORE_RETRY_DELAY)).await;
            return;
        }
    };
    if status(&record) == TaskStatus::TaskStatusCancelled || tombstone {
        let stored = finish(
            inner,
            queue,
            ctx,
            &mut record,
            TaskStatus::TaskStatusCancelled,
            None,
            attempt,
        )
        .await;
        settle(channel, pending, &task_id, stored, true).await;
        return;
    }
    if matches!(
        status(&record),
        TaskStatus::TaskStatusSucceeded | TaskStatus::TaskStatusFailed
    ) {
        settle(channel, pending, &task_id, true, true).await;
        return;
    }
    if spec
        .deadline
        .as_ref()
        .is_some_and(|d| timestamp_ms(d) <= now_ms)
    {
        let stored = finish(
            inner,
            queue,
            ctx,
            &mut record,
            TaskStatus::TaskStatusCancelled,
            None,
            attempt,
        )
        .await;
        settle(channel, pending, &task_id, stored, true).await;
        return;
    }
    // `initial_delay`: defer the row until the delay has passed.
    if let (Some(delay), Some(submitted)) =
        (spec.initial_delay.as_ref(), record.submitted_at.as_ref())
    {
        let due_ms = timestamp_ms(submitted)
            .saturating_add(delay.seconds.saturating_mul(1000))
            .saturating_add(i64::from(delay.nanos) / 1_000_000);
        if due_ms > now_ms {
            let _ = channel
                .nack(
                    &task_id,
                    true,
                    Some(Duration::from_millis((due_ms - now_ms) as u64)),
                )
                .await;
            return;
        }
    }

    record.status = TaskStatus::TaskStatusRunning as i32;
    record.attempts = attempt;
    record.started_at = Some(timestamp_of(now_ms));
    if let Err(e) = inner.store.put(ctx, &record, None).await {
        tracing::warn!(task_id = %task_id, error = %e, "tasks: could not record RUNNING");
    }
    // A cancel that landed between the first check and RUNNING still wins.
    if matches!(inner.store.is_cancelled(ctx, &task_id).await, Ok(true)) {
        let stored = finish(
            inner,
            queue,
            ctx,
            &mut record,
            TaskStatus::TaskStatusCancelled,
            None,
            attempt,
        )
        .await;
        settle(channel, pending, &task_id, stored, true).await;
        return;
    }

    let outcome = execute(inner, queue, ctx, &spec, claimed_at).await;
    match outcome {
        Ok(payload) => {
            let result = TaskResult {
                success: true,
                payload,
                error_message: String::new(),
            };
            let stored = finish(
                inner,
                queue,
                ctx,
                &mut record,
                TaskStatus::TaskStatusSucceeded,
                Some(result),
                attempt,
            )
            .await;
            settle(channel, pending, &task_id, stored, true).await;
        }
        Err(error) => {
            let policy = spec.retry_policy.as_ref().unwrap_or(&queue.retry_policy);
            if should_retry(policy, attempt, &error) {
                let backoff = compute_backoff(policy, attempt, &mut rand::thread_rng());
                metrics::counter!(
                    "plexspaces_task_retries_total",
                    "tenant_id" => ctx.tenant_id().to_string(),
                    "namespace" => ctx.namespace().to_string()
                )
                .increment(1);
                record.status = TaskStatus::TaskStatusPending as i32;
                let _ = inner.store.put(ctx, &record, None).await;
                let _ = channel.nack(&task_id, true, Some(backoff)).await;
            } else {
                let result = TaskResult {
                    success: false,
                    payload: Vec::new(),
                    error_message: error.chars().take(1024).collect(),
                };
                let stored = finish(
                    inner,
                    queue,
                    ctx,
                    &mut record,
                    TaskStatus::TaskStatusFailed,
                    Some(result),
                    attempt,
                )
                .await;
                settle(channel, pending, &task_id, stored, false).await;
            }
        }
    }
}

/// Ack a settled claim, or requeue it shortly when the terminal record was not stored.
async fn settle(
    channel: &Arc<dyn Channel>,
    pending: &AtomicU64,
    task_id: &str,
    stored: bool,
    ack: bool,
) {
    if stored {
        // The row leaves the queue; a requeue (not stored) keeps it counted.
        let _ = pending.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            Some(n.saturating_sub(1))
        });
    }
    let _ = if !stored {
        channel.nack(task_id, true, Some(STORE_RETRY_DELAY)).await
    } else if ack {
        channel.ack(task_id).await
    } else {
        channel.nack(task_id, false, None).await
    };
}

/// Check a worker out, run the task on it within the lease, and always check it back in.
async fn execute(
    inner: &Inner,
    queue: &Queue,
    ctx: &RequestContext,
    spec: &TaskSpec,
    claimed_at: tokio::time::Instant,
) -> Result<Vec<u8>, String> {
    // One deadline from the claim covers the wait for a worker and the run, so the claim is
    // still ours when the outcome is settled.
    let deadline = claimed_at
        + queue
            .lease
            .saturating_sub(LEASE_MARGIN)
            .max(Duration::from_secs(1));
    let left = || deadline.saturating_duration_since(tokio::time::Instant::now());
    let handle = inner
        .pools
        .checkout(ctx, &queue.pool_name, CHECKOUT_TIMEOUT.min(left()))
        .await
        .map_err(|e| format!("no worker available: {e}"))?;
    let run_for = left();
    let outcome = match tokio::time::timeout(
        run_for,
        inner.worker.run(ctx, &handle.actor_id, spec, run_for),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(format!("task exceeded its {run_for:?} lease")),
    };
    if let Err(e) = inner
        .pools
        .checkin(
            ctx,
            &queue.pool_name,
            &handle.actor_id,
            &handle.checkout_id,
            outcome.is_ok(),
        )
        .await
    {
        tracing::warn!(error = %e, pool = %queue.pool_name, "tasks: worker check-in failed");
    }
    outcome
}

/// Record a terminal state (with the queue's result TTL) and publish the completion event.
/// Returns false when the record could not be stored; the caller then leaves the row to be
/// redelivered instead of acking a result nobody can read.
async fn finish(
    inner: &Inner,
    queue: &Queue,
    ctx: &RequestContext,
    record: &mut TaskRecord,
    status: TaskStatus,
    result: Option<TaskResult>,
    attempts: u32,
) -> bool {
    let label = status
        .as_str_name()
        .trim_start_matches("TASK_STATUS_")
        .to_ascii_lowercase();
    let code = status as i32;
    record.status = code;
    record.attempts = attempts;
    record.result = result;
    record.finished_at = Some(timestamp_of(inner.clock.now_ms()));
    if let Err(e) = inner.store.put(ctx, record, Some(queue.result_ttl)).await {
        tracing::warn!(task_id = %record.task_id, error = %e, "tasks: could not record the result");
        return false;
    }
    metrics::counter!(
        "plexspaces_task_completed_total",
        "tenant_id" => ctx.tenant_id().to_string(),
        "namespace" => ctx.namespace().to_string(),
        "outcome" => label
    )
    .increment(1);
    let event = TaskCompletedEvent {
        task_id: record.task_id.clone(),
        status: code,
        attempts,
    };
    if let Err(e) = inner.bus.publish_system(&event).await {
        tracing::debug!(error = %e, "tasks: completion event not published");
    }
    true
}
