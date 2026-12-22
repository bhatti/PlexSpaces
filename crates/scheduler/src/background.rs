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

//! Background scheduler that coordinates through claims in the state store.
//!
//! Processes scheduling requests asynchronously. Any number of schedulers (one per node) can
//! run over one state store: each request is claimed by exactly one of them.
//!
//! ## Design
//! - The worker sweeps the state store for requests that need a scheduler (PENDING, or CLAIMED
//!   with a lapsed claim) when it starts, every poll interval, and whenever a request is
//!   published to `scheduling:requests` (the message is only a wake-up; the store is the
//!   truth).
//! - Per request it calls `claim_request` with its node id and a claim lease; only the winner
//!   selects a node and writes the outcome. The outcome (SCHEDULED or FAILED) carries no claim.
//! - The outcome is written with `finish_request`, which only succeeds while the claim is
//!   still this scheduler's; a lost claim is logged, counted in
//!   `plexspaces_scheduler_claim_lost_total` and never retried.
//! - A scheduler that dies mid-request leaves a CLAIMED request whose claim lapses; the next
//!   sweep of any scheduler claims it again. The lease must therefore outlast one request's
//!   processing; there is no renewal.
//! - `stop` lets the in-flight request finish, then ends the worker: nothing is aborted
//!   between the store update and the log line.
//!
//! Decision: the claim in the request's own row is the only coordination. Rejected
//! alternatives: a per-request lock key in the KV lock manager (a second system to keep
//! consistent with the row) and one lease per node (every node held its own key, so it
//! coordinated nothing, and it needed a process-global registry and a heartbeat).

use crate::capacity_tracker::CapacityTracker;
use crate::state_store::{SchedulingStateStore, SchedulingStoreError};
use futures::StreamExt;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_channel::Channel;
use plexspaces_proto::{
    prost_types::Timestamp,
    scheduling::v1::{SchedulingRequest, SchedulingStatus},
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::{watch, Notify};
use tokio::time::{interval, Duration, MissedTickBehavior};
use tracing::{debug, error, info, warn};

/// Error types for background scheduler
#[derive(Debug, thiserror::Error)]
pub enum BackgroundSchedulerError {
    /// This scheduler is already running
    #[error("Background scheduler already running for node {0}")]
    AlreadyStarted(String),

    /// Lock manager error
    #[error("Lock manager error: {0}")]
    LockError(String),

    /// Channel error
    #[error("Channel error: {0}")]
    ChannelError(String),

    /// State store error
    #[error("State store error: {0}")]
    StateStoreError(#[from] SchedulingStoreError),

    /// Node selection error
    #[error("Node selection error: {0}")]
    NodeSelectionError(String),
}

impl BackgroundSchedulerError {
    /// Return the proto error code for this error.
    pub fn code(&self) -> plexspaces_proto::node::v1::BackgroundSchedulerErrorCode {
        use plexspaces_proto::node::v1::BackgroundSchedulerErrorCode;
        match self {
            BackgroundSchedulerError::AlreadyStarted(_) => {
                BackgroundSchedulerErrorCode::BackgroundSchedulerErrorAlreadyStarted
            }
            BackgroundSchedulerError::LockError(_) => {
                BackgroundSchedulerErrorCode::BackgroundSchedulerErrorLockError
            }
            BackgroundSchedulerError::ChannelError(_) => {
                BackgroundSchedulerErrorCode::BackgroundSchedulerErrorChannelError
            }
            BackgroundSchedulerError::StateStoreError(_) => {
                BackgroundSchedulerErrorCode::BackgroundSchedulerErrorStateStoreError
            }
            BackgroundSchedulerError::NodeSelectionError(_) => {
                BackgroundSchedulerErrorCode::BackgroundSchedulerErrorNodeSelectionError
            }
        }
    }
}

/// Claims of one request that may fail before it ends FAILED (`node.scheduling_limits`).
const DEFAULT_MAX_ATTEMPTS: u32 = 5;

/// Requests one sweep loads at a time.
const DEFAULT_SWEEP_LIMIT: u32 = 100;

/// Bounds of the scheduler: a request is abandoned after `max_attempts` claims, and a sweep
/// holds at most `sweep_limit` requests in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerLimits {
    /// Claims of one request before it ends FAILED.
    pub max_attempts: u32,
    /// Requests loaded per sweep step.
    pub sweep_limit: u32,
}

impl SchedulerLimits {
    /// The limits of the node config; an absent block or a zero field keeps the default.
    pub fn from_config(config: Option<&plexspaces_proto::node::v1::SchedulingLimits>) -> Self {
        let pick = |value: Option<u32>, default| value.filter(|v| *v != 0).unwrap_or(default);
        Self {
            max_attempts: pick(config.map(|c| c.max_attempts), DEFAULT_MAX_ATTEMPTS),
            sweep_limit: pick(config.map(|c| c.sweep_limit), DEFAULT_SWEEP_LIMIT),
        }
    }
}

/// Result type for background scheduler
pub type BackgroundSchedulerResult<T> = Result<T, BackgroundSchedulerError>;

/// Background scheduler that claims and processes scheduling requests.
pub struct BackgroundScheduler {
    /// Node ID (the claimant written into each claim)
    node_id: String,
    /// State store for scheduling requests
    state_store: Arc<dyn SchedulingStateStore>,
    /// Capacity tracker for node resources
    capacity_tracker: Arc<CapacityTracker>,
    /// Channel whose messages wake the worker
    request_channel: Arc<dyn Channel>,
    /// How long a claim holds before another scheduler may take the request over
    claim_lease: Duration,
    /// How often the worker sweeps without a wake-up
    poll_interval: Duration,
    /// Attempt cap and sweep size
    limits: SchedulerLimits,
    /// Set while `start` runs, so one scheduler never runs two workers
    running: watch::Sender<bool>,
    /// Set by `stop`; the worker ends after the request in flight
    stopped: AtomicBool,
    /// Wakes the worker when `stop` is called
    stop_signal: Notify,
}

impl BackgroundScheduler {
    /// `node_id` identifies this scheduler in its claims. `claim_lease` must outlast one
    /// request's processing (claims are never renewed). `poll_interval` is the sweep period when
    /// nothing is published; `limits` caps attempts and sweep size.
    ///
    /// Runs as a system process: it discovers the work of every tenant, then claims and writes
    /// each request in that request's own tenant scope.
    pub fn new(
        node_id: String,
        state_store: Arc<dyn SchedulingStateStore>,
        capacity_tracker: Arc<CapacityTracker>,
        request_channel: Arc<dyn Channel>,
        claim_lease: Duration,
        poll_interval: Duration,
        limits: SchedulerLimits,
    ) -> Self {
        Self {
            node_id,
            state_store,
            capacity_tracker,
            request_channel,
            claim_lease,
            poll_interval,
            limits,
            running: watch::channel(false).0,
            stopped: AtomicBool::new(false),
            stop_signal: Notify::new(),
        }
    }

    /// Run the worker until `stop` is called.
    ///
    /// ## Errors
    /// `AlreadyStarted` when this scheduler already runs; `ChannelError` when the request
    /// channel cannot be subscribed.
    pub async fn start(self: &Arc<Self>) -> BackgroundSchedulerResult<()> {
        if self.running.send_replace(true) {
            return Err(BackgroundSchedulerError::AlreadyStarted(
                self.node_id.clone(),
            ));
        }
        let result = self.run_worker_loop().await;
        self.running.send_replace(false);
        info!("Background scheduler {} stopped", self.node_id);
        result
    }

    /// Stop the background scheduler: the request in flight finishes, then `start` returns.
    /// A stop that arrives before `start` makes `start` return at once.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.stop_signal.notify_one();
    }

    /// Waits until no worker runs: after `stop`, the request in flight has been written.
    /// Returns at once when the scheduler never started.
    pub async fn wait_stopped(&self) {
        let mut running = self.running.subscribe();
        // The sender lives in `self`, so the wait ends only when the worker is gone.
        let _ = running.wait_for(|running| !*running).await;
    }

    /// Worker loop: sweep on start, on every poll tick and on every published request.
    async fn run_worker_loop(&self) -> BackgroundSchedulerResult<()> {
        let mut wakeups = self
            .request_channel
            .subscribe(None)
            .await
            .map_err(|e| BackgroundSchedulerError::ChannelError(e.to_string()))?;
        info!(
            "Background scheduler {} subscribed to channel",
            self.node_id
        );

        let mut ticker = interval(self.poll_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut subscribed = true;

        while !self.stopped.load(Ordering::Acquire) {
            // Only the wait is raced against the stop signal: a sweep, once begun, is never
            // dropped, so a request is never cut between its store update and its log line.
            tokio::select! {
                _ = self.stop_signal.notified() => {}
                _ = ticker.tick() => {}
                woken = wakeups.next(), if subscribed => {
                    // A closed channel leaves the poll interval as the only trigger.
                    subscribed = woken.is_some();
                }
            }
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            if let Err(e) = self.process_pending().await {
                error!("Scheduler sweep failed: {}", e);
            }
        }
        Ok(())
    }

    /// One sweep: claim and process every request that needs a scheduler, `sweep_limit`
    /// requests at a time (a claimed request leaves the next query, so the loop advances).
    ///
    /// Stops between requests once `stop` was called; the request in flight always finishes.
    pub async fn process_pending(&self) -> BackgroundSchedulerResult<()> {
        loop {
            let (full, progressed) = self.process_page().await?;
            // No claim made means the same rows would come back: end the sweep, never spin.
            if !full || !progressed || self.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
        }
    }

    /// Claims and processes one page; returns whether the page was full and whether any claim
    /// attempt left its request out of the next query.
    async fn process_page(&self) -> BackgroundSchedulerResult<(bool, bool)> {
        // system-scope: the sweep discovers the queued requests of every tenant; each request
        // is then claimed and written in its own tenant scope.
        let discovery_ctx = RequestContext::system_admin();
        let limit = self.limits.sweep_limit;
        let pending = self
            .state_store
            .query_pending_requests(&discovery_ctx, limit)
            .await?;
        let full = pending.len() >= limit as usize;
        let mut progressed = false;

        for request in pending {
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            // tenant-source: the request names its tenant and namespace, and the state store
            // only accepts a claim or write in that scope.
            let request_ctx = RequestContext::new_without_auth(
                request.tenant_id.clone(),
                request.namespace.clone(),
            );
            match self
                .state_store
                .claim_request(
                    &request_ctx,
                    &request.request_id,
                    &self.node_id,
                    self.claim_lease,
                )
                .await
            {
                Ok(true) => {
                    progressed = true;
                    if let Err(e) = self.process_claimed(&request_ctx, request).await {
                        // The claim is left to lapse, and the request is taken again.
                        error!("Failed to process request: {}", e);
                    }
                }
                Ok(false) => {
                    progressed = true;
                    debug!(
                        "Request {} was claimed by another scheduler",
                        request.request_id
                    )
                }
                Err(e) => error!("Failed to claim request {}: {}", request.request_id, e),
            }
        }
        Ok((full, progressed))
    }

    /// Processes a request this scheduler just claimed, or ends it FAILED when earlier claims
    /// (`request.attempts` counts those before this one) already used up the attempts.
    async fn process_claimed(
        &self,
        request_ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> BackgroundSchedulerResult<()> {
        if request.attempts < self.limits.max_attempts {
            return self.process_request(request_ctx, request).await;
        }
        let mut abandoned = request;
        abandoned.claimed_by = String::new();
        abandoned.claim_expires_at = None;
        abandoned.status = SchedulingStatus::SchedulingStatusFailed as i32;
        abandoned.error_message = format!(
            "scheduling abandoned after {} attempts",
            self.limits.max_attempts
        );
        abandoned.completed_at = Some(Timestamp::from(SystemTime::now()));
        warn!(request_id = %abandoned.request_id, "Scheduling request abandoned");
        metrics::counter!("plexspaces_scheduler_requests_abandoned_total").increment(1);
        self.record_outcome(request_ctx, &abandoned).await?;
        Ok(())
    }

    /// Process a claimed scheduling request: select a node and record the outcome.
    async fn process_request(
        &self,
        request_ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> BackgroundSchedulerResult<()> {
        info!("Processing scheduling request: {}", request.request_id);

        // system-scope: node capacities are cluster-wide, read by the background scheduler as a
        // system process.
        let ctx = RequestContext::system_admin();

        // Node capacities are cluster-wide: read in the system scope, not the request's tenant.
        let node_capacities = self
            .capacity_tracker
            .list_node_capacities(&ctx, None, None)
            .await
            .map_err(|e| BackgroundSchedulerError::NodeSelectionError(e.to_string()))?;

        // Select best node
        let requirements = request.requirements.as_ref().ok_or_else(|| {
            BackgroundSchedulerError::NodeSelectionError("Missing requirements".to_string())
        })?;

        // The outcome is final, so it carries no claim.
        let mut updated_request = request.clone();
        updated_request.claimed_by = String::new();
        updated_request.claim_expires_at = None;

        match crate::node_selector::NodeSelector::select_node(requirements, &node_capacities) {
            Ok((node_id, _score)) => {
                updated_request.status = SchedulingStatus::SchedulingStatusScheduled as i32;
                updated_request.selected_node_id = node_id.clone();
                updated_request.scheduled_at = Some(Timestamp::from(SystemTime::now()));
                updated_request.completed_at = Some(Timestamp::from(SystemTime::now()));

                if self.record_outcome(request_ctx, &updated_request).await? {
                    info!(
                        "Scheduled request {} on node {}",
                        request.request_id, node_id
                    );
                }
            }
            Err(e) => {
                updated_request.status = SchedulingStatus::SchedulingStatusFailed as i32;
                // Fixed text: the detail (node ids, capacities) stays in the log, not the tenant.
                updated_request.error_message = e.client_message().to_string();
                updated_request.completed_at = Some(Timestamp::from(SystemTime::now()));

                if self.record_outcome(request_ctx, &updated_request).await? {
                    warn!("Failed to schedule request {}: {}", request.request_id, e);
                }
            }
        }

        Ok(())
    }

    /// Writes the outcome while this scheduler still holds the claim; a lost claim means a
    /// newer claimant owns the request, so the outcome is dropped, counted and never retried.
    async fn record_outcome(
        &self,
        request_ctx: &RequestContext,
        outcome: &SchedulingRequest,
    ) -> BackgroundSchedulerResult<bool> {
        let finished = self
            .state_store
            .finish_request(request_ctx, outcome, &self.node_id)
            .await?;
        if !finished {
            warn!(
                request_id = %outcome.request_id,
                tenant_id = %outcome.tenant_id,
                namespace = %outcome.namespace,
                claimant = %self.node_id,
                "Claim lost before the outcome was written; the outcome is dropped"
            );
            metrics::counter!("plexspaces_scheduler_claim_lost_total").increment(1);
        }
        Ok(finished)
    }
}

#[cfg(all(test, feature = "sqlite-backend"))]
mod tests {
    use super::*;
    use crate::state_store::sql::SqliteSchedulingStateStore;
    use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
    use plexspaces_actor::ObjectRegistry;
    use plexspaces_channel::InMemoryChannel;
    use plexspaces_common::ManualClock;
    use plexspaces_proto::channel::v1::ChannelConfig;
    use plexspaces_proto::common::v1::Message;
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::v1::actor::ActorResourceRequirements;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::time::timeout;

    const LEASE: Duration = Duration::from_secs(30);
    /// An hour: the tests drive sweeps by wake-ups and `process_pending`, never by the tick.
    const POLL: Duration = Duration::from_secs(3600);
    /// Bound on waits that only end by a bug; a passing run never waits for it.
    const GUARD: Duration = Duration::from_secs(30);

    /// A store that records every update, and can hold an update until the test releases it.
    struct ProbeStore {
        inner: SqliteSchedulingStateStore,
        updates: Mutex<Vec<String>>,
        /// Every finish attempt: the claimant and whether its outcome was written.
        finishes: Mutex<Vec<(String, bool)>>,
        hold_updates: AtomicBool,
        queried: Notify,
        entered: Notify,
        release: Notify,
        updated: Notify,
    }

    impl ProbeStore {
        fn updated_ids(&self) -> Vec<String> {
            let mut ids = self.updates.lock().unwrap().clone();
            ids.sort();
            ids
        }
    }

    #[async_trait::async_trait]
    impl SchedulingStateStore for ProbeStore {
        async fn store_request(
            &self,
            ctx: &RequestContext,
            request: SchedulingRequest,
        ) -> Result<(), SchedulingStoreError> {
            self.inner.store_request(ctx, request).await
        }

        async fn get_request(
            &self,
            ctx: &RequestContext,
            request_id: &str,
        ) -> Result<Option<SchedulingRequest>, SchedulingStoreError> {
            self.inner.get_request(ctx, request_id).await
        }

        async fn update_request(
            &self,
            ctx: &RequestContext,
            request: SchedulingRequest,
        ) -> Result<(), SchedulingStoreError> {
            self.inner.update_request(ctx, request).await
        }

        async fn finish_request(
            &self,
            ctx: &RequestContext,
            request: &SchedulingRequest,
            claimant: &str,
        ) -> Result<bool, SchedulingStoreError> {
            self.entered.notify_one();
            if self.hold_updates.load(Ordering::Acquire) {
                self.release.notified().await;
            }
            let result = self.inner.finish_request(ctx, request, claimant).await;
            if let Ok(finished) = &result {
                self.finishes
                    .lock()
                    .unwrap()
                    .push((claimant.to_string(), *finished));
                if *finished {
                    self.updates
                        .lock()
                        .unwrap()
                        .push(request.request_id.clone());
                }
            }
            self.updated.notify_one();
            result
        }

        async fn query_pending_requests(
            &self,
            ctx: &RequestContext,
            limit: u32,
        ) -> Result<Vec<SchedulingRequest>, SchedulingStoreError> {
            let result = self.inner.query_pending_requests(ctx, limit).await;
            self.queried.notify_one();
            result
        }

        async fn claim_request(
            &self,
            ctx: &RequestContext,
            request_id: &str,
            claimant: &str,
            lease: Duration,
        ) -> Result<bool, SchedulingStoreError> {
            self.inner
                .claim_request(ctx, request_id, claimant, lease)
                .await
        }
    }

    struct Fixture {
        store: Arc<ProbeStore>,
        clock: Arc<ManualClock>,
        registry: Arc<dyn ObjectRegistry>,
        channel: Arc<InMemoryChannel>,
    }

    impl Fixture {
        /// One store, one node registry and one channel, shared by every scheduler of a test.
        async fn new() -> Self {
            let clock = Arc::new(ManualClock::new());
            let inner = SqliteSchedulingStateStore::new(":memory:", clock.clone())
                .await
                .unwrap();
            let store = Arc::new(ProbeStore {
                inner,
                updates: Mutex::new(Vec::new()),
                finishes: Mutex::new(Vec::new()),
                hold_updates: AtomicBool::new(false),
                queried: Notify::new(),
                entered: Notify::new(),
                release: Notify::new(),
                updated: Notify::new(),
            });
            let repo = Arc::new(
                SqliteObjectRegistryRepository::new(
                    ":memory:",
                    Arc::new(plexspaces_common::SystemClock),
                )
                .await
                .unwrap(),
            );
            let registry: Arc<dyn ObjectRegistry> = Arc::new(ObjectRegistryImpl::new(repo));
            let config = ChannelConfig {
                name: "scheduling:requests".to_string(),
                provider: plexspaces_proto::channel::v1::ChannelProvider::ChannelProviderInMemory
                    as i32,
                capacity: 100,
                delivery:
                    plexspaces_proto::channel::v1::DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce
                        as i32,
                ordering: plexspaces_proto::channel::v1::OrderingGuarantee::OrderingGuaranteeFifo
                    as i32,
                ..Default::default()
            };
            let scope = plexspaces_channel::ChannelScope::new("test-tenant", "test-ns");
            let channel = Arc::new(InMemoryChannel::new(&scope, config).await.unwrap());
            Self {
                store,
                clock,
                registry,
                channel,
            }
        }

        fn scheduler(&self, node_id: &str) -> Arc<BackgroundScheduler> {
            self.scheduler_with(node_id, SchedulerLimits::from_config(None))
        }

        fn scheduler_with(
            &self,
            node_id: &str,
            limits: SchedulerLimits,
        ) -> Arc<BackgroundScheduler> {
            Arc::new(BackgroundScheduler::new(
                node_id.to_string(),
                self.store.clone(),
                Arc::new(CapacityTracker::new(self.registry.clone())),
                self.channel.clone(),
                LEASE,
                POLL,
                limits,
            ))
        }

        /// Registers a node that can host any request.
        async fn register_node(&self, node_id: &str) {
            let registration = ObjectRegistration {
                object_id: node_id.to_string(),
                object_name: node_id.to_string(),
                object_type: ObjectType::ObjectTypeNode as i32,
                version: "1.0.0".to_string(),
                node_id: node_id.to_string(),
                grpc_address: format!("http://{}:8000", node_id),
                object_category: "node".to_string(),
                health_status: 1,
                metrics: HashMap::from([
                    ("total_cpu_cores".to_string(), 4.0),
                    ("total_memory_mb".to_string(), 8192.0),
                ]),
                ..Default::default()
            };
            // system-scope: node rows are cluster infrastructure, not a tenant's.
            self.registry
                .register(&RequestContext::system_admin(), registration)
                .await
                .unwrap();
        }

        async fn store_pending(&self, tenant: &str, namespace: &str, id: &str, created: i64) {
            let ctx = RequestContext::new_without_auth(tenant.to_string(), namespace.to_string());
            let request = SchedulingRequest {
                request_id: id.to_string(),
                requirements: Some(ActorResourceRequirements { placement: None }),
                tenant_id: tenant.to_string(),
                namespace: namespace.to_string(),
                status: SchedulingStatus::SchedulingStatusPending as i32,
                created_at: Some(Timestamp {
                    seconds: created,
                    nanos: 0,
                }),
                ..Default::default()
            };
            self.store.store_request(&ctx, request).await.unwrap();
        }

        async fn request(&self, tenant: &str, namespace: &str, id: &str) -> SchedulingRequest {
            let ctx = RequestContext::new_without_auth(tenant.to_string(), namespace.to_string());
            self.store
                .get_request(&ctx, id)
                .await
                .unwrap()
                .expect("the request is stored")
        }
    }

    fn status(request: &SchedulingRequest) -> SchedulingStatus {
        SchedulingStatus::try_from(request.status).unwrap()
    }

    #[tokio::test]
    async fn a_request_of_a_tenant_is_scheduled_in_that_tenants_scope() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        fixture.store_pending("acme", "prod", "r1", 1).await;

        fixture.scheduler("node-a").process_pending().await.unwrap();

        let stored = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusScheduled);
        assert_eq!(stored.selected_node_id, "node-1");
        assert!(stored.claimed_by.is_empty() && stored.claim_expires_at.is_none());
    }

    #[tokio::test]
    async fn a_request_no_node_can_host_fails_with_its_reason() {
        let fixture = Fixture::new().await;
        fixture.store_pending("acme", "prod", "r1", 1).await;

        fixture.scheduler("node-a").process_pending().await.unwrap();

        let stored = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusFailed);
        assert!(
            !stored.error_message.is_empty(),
            "the failure names its reason"
        );
        assert!(stored.selected_node_id.is_empty());
        assert!(stored.claimed_by.is_empty() && stored.claim_expires_at.is_none());
    }

    #[tokio::test]
    async fn a_failed_request_shows_its_tenant_no_node_ids() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-secret-7").await;
        let ctx = RequestContext::new_without_auth("acme".to_string(), "prod".to_string());
        let placement = plexspaces_proto::v1::actor::NodePlacement {
            required_labels: HashMap::from([("gpu".to_string(), "yes".to_string())]),
            ..Default::default()
        };
        let request = SchedulingRequest {
            request_id: "r1".to_string(),
            requirements: Some(ActorResourceRequirements {
                placement: Some(placement),
            }),
            tenant_id: "acme".to_string(),
            namespace: "prod".to_string(),
            status: SchedulingStatus::SchedulingStatusPending as i32,
            created_at: Some(Timestamp {
                seconds: 1,
                nanos: 0,
            }),
            ..Default::default()
        };
        fixture.store.store_request(&ctx, request).await.unwrap();

        fixture.scheduler("node-a").process_pending().await.unwrap();

        let stored = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusFailed);
        let expected = crate::node_selector::NodeSelectionError::NoMatchingNode(String::new());
        assert_eq!(stored.error_message, expected.client_message());
        assert!(!stored.error_message.contains("node-secret-7"));
    }

    #[tokio::test]
    async fn a_request_whose_claims_keep_lapsing_ends_failed_at_the_attempt_cap() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        fixture.store_pending("acme", "prod", "r1", 1).await;
        let ctx = RequestContext::new_without_auth("acme".to_string(), "prod".to_string());
        // Two schedulers claimed it and died: the cap of 2 attempts is used up.
        for _ in 0..2 {
            assert!(fixture
                .store
                .claim_request(&ctx, "r1", "dead-node", LEASE)
                .await
                .unwrap());
            fixture.clock.advance(LEASE + Duration::from_secs(1));
        }

        let limits = SchedulerLimits {
            max_attempts: 2,
            sweep_limit: 100,
        };
        fixture
            .scheduler_with("node-a", limits)
            .process_pending()
            .await
            .unwrap();

        let stored = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusFailed);
        assert!(
            stored.selected_node_id.is_empty(),
            "the request was never scheduled"
        );
        assert!(
            stored.error_message.contains('2'),
            "{}",
            stored.error_message
        );
    }

    #[tokio::test]
    async fn a_request_below_the_attempt_cap_is_still_scheduled() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        fixture.store_pending("acme", "prod", "r1", 1).await;
        let ctx = RequestContext::new_without_auth("acme".to_string(), "prod".to_string());
        assert!(fixture
            .store
            .claim_request(&ctx, "r1", "dead-node", LEASE)
            .await
            .unwrap());
        fixture.clock.advance(LEASE + Duration::from_secs(1));

        let limits = SchedulerLimits {
            max_attempts: 2,
            sweep_limit: 100,
        };
        fixture
            .scheduler_with("node-a", limits)
            .process_pending()
            .await
            .unwrap();

        let stored = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusScheduled);
    }

    #[tokio::test]
    async fn a_sweep_works_through_a_backlog_larger_than_its_page() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        for n in 0..5 {
            fixture
                .store_pending("acme", "prod", &format!("r{n}"), n)
                .await;
        }

        let limits = SchedulerLimits {
            max_attempts: 5,
            sweep_limit: 2,
        };
        fixture
            .scheduler_with("node-a", limits)
            .process_pending()
            .await
            .unwrap();

        for n in 0..5 {
            let stored = fixture.request("acme", "prod", &format!("r{n}")).await;
            assert_eq!(
                status(&stored),
                SchedulingStatus::SchedulingStatusScheduled,
                "r{n}"
            );
        }
    }

    #[test]
    fn limits_take_the_config_and_fall_back_to_the_defaults() {
        use plexspaces_proto::node::v1::SchedulingLimits;
        assert_eq!(
            SchedulerLimits::from_config(None),
            SchedulerLimits {
                max_attempts: 5,
                sweep_limit: 100
            }
        );
        let zero = SchedulingLimits {
            max_attempts: 0,
            sweep_limit: 0,
        };
        assert_eq!(
            SchedulerLimits::from_config(Some(&zero)),
            SchedulerLimits::from_config(None)
        );
        let set = SchedulingLimits {
            max_attempts: 3,
            sweep_limit: 7,
        };
        assert_eq!(
            SchedulerLimits::from_config(Some(&set)),
            SchedulerLimits {
                max_attempts: 3,
                sweep_limit: 7
            }
        );
    }

    #[tokio::test]
    async fn two_schedulers_over_one_store_process_each_request_once() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        let mut ids = Vec::new();
        for (n, (tenant, namespace)) in [
            ("acme", "prod"),
            ("globex", "dev"),
            ("acme", "prod"),
            ("globex", "dev"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("r{n}");
            fixture
                .store_pending(tenant, namespace, &id, n as i64)
                .await;
            ids.push(id);
        }

        let (a, b) = (fixture.scheduler("node-a"), fixture.scheduler("node-b"));
        let (first, second) = tokio::join!(a.process_pending(), b.process_pending());
        first.unwrap();
        second.unwrap();

        assert_eq!(
            fixture.store.updated_ids(),
            ids,
            "each request is written once"
        );
        for (n, tenant) in ["acme", "globex", "acme", "globex"].into_iter().enumerate() {
            let namespace = if tenant == "acme" { "prod" } else { "dev" };
            let stored = fixture.request(tenant, namespace, &format!("r{n}")).await;
            assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusScheduled);
        }
    }

    #[tokio::test]
    async fn a_live_claim_is_left_alone_and_a_lapsed_one_is_taken_over() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        fixture.store_pending("acme", "prod", "r1", 1).await;
        let ctx = RequestContext::new_without_auth("acme".to_string(), "prod".to_string());
        // A scheduler that died right after it claimed.
        assert!(fixture
            .store
            .claim_request(&ctx, "r1", "dead-node", LEASE)
            .await
            .unwrap());
        let survivor = fixture.scheduler("node-b");

        survivor.process_pending().await.unwrap();
        let held = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&held), SchedulingStatus::SchedulingStatusClaimed);
        assert_eq!(held.claimed_by, "dead-node");

        fixture.clock.advance(LEASE + Duration::from_millis(1));
        survivor.process_pending().await.unwrap();

        let stored = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusScheduled);
        assert!(stored.claimed_by.is_empty());
    }

    #[tokio::test]
    async fn a_stalled_scheduler_cannot_overwrite_the_outcome_of_its_successor() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        fixture.store_pending("acme", "prod", "r1", 1).await;
        fixture.store.hold_updates.store(true, Ordering::Release);
        let stalled = fixture.scheduler("node-a");
        let first = tokio::spawn(async move { stalled.process_pending().await });
        // node-a holds the claim and is about to write its outcome.
        timeout(GUARD, fixture.store.entered.notified())
            .await
            .expect("the write begins");

        fixture.clock.advance(LEASE + Duration::from_millis(1));
        fixture.store.hold_updates.store(false, Ordering::Release);
        fixture.scheduler("node-b").process_pending().await.unwrap();
        fixture.store.release.notify_one();
        timeout(GUARD, first)
            .await
            .expect("node-a ends")
            .unwrap()
            .unwrap();

        let finishes = fixture.store.finishes.lock().unwrap().clone();
        assert_eq!(
            finishes,
            [("node-b".to_string(), true), ("node-a".to_string(), false)],
            "the late outcome of node-a is dropped"
        );
        let stored = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusScheduled);
        assert_eq!(
            fixture.store.updated_ids(),
            ["r1"],
            "written once, by node-b"
        );
    }

    #[tokio::test]
    async fn stop_lets_the_request_in_flight_finish_and_a_restart_takes_the_rest() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        fixture.store_pending("acme", "prod", "first", 1).await;
        fixture.store_pending("acme", "prod", "second", 2).await;
        fixture.store.hold_updates.store(true, Ordering::Release);
        let scheduler = fixture.scheduler("node-a");
        let worker = tokio::spawn({
            let scheduler = scheduler.clone();
            async move { scheduler.start().await }
        });

        // The first request is claimed and its outcome is about to be written.
        timeout(GUARD, fixture.store.entered.notified())
            .await
            .expect("the update begins");
        scheduler.stop();
        fixture.store.release.notify_one();
        let stopped = timeout(GUARD, worker)
            .await
            .expect("the worker stops")
            .unwrap();

        assert!(stopped.is_ok(), "{stopped:?}");
        let first = fixture.request("acme", "prod", "first").await;
        assert_eq!(
            status(&first),
            SchedulingStatus::SchedulingStatusScheduled,
            "finished"
        );
        let second = fixture.request("acme", "prod", "second").await;
        assert_eq!(
            status(&second),
            SchedulingStatus::SchedulingStatusPending,
            "not started"
        );

        fixture.store.hold_updates.store(false, Ordering::Release);
        fixture.scheduler("node-a").process_pending().await.unwrap();

        let second = fixture.request("acme", "prod", "second").await;
        assert_eq!(status(&second), SchedulingStatus::SchedulingStatusScheduled);
        assert_eq!(fixture.store.updated_ids(), ["first", "second"]);
    }

    #[tokio::test]
    async fn a_scheduler_runs_one_worker_at_a_time() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        fixture.store_pending("acme", "prod", "r1", 1).await;
        fixture.store.hold_updates.store(true, Ordering::Release);
        let scheduler = fixture.scheduler("node-a");
        let worker = tokio::spawn({
            let scheduler = scheduler.clone();
            async move { scheduler.start().await }
        });
        timeout(GUARD, fixture.store.entered.notified())
            .await
            .expect("the worker runs");

        let second = scheduler.start().await;

        let already_started = matches!(
            second,
            Err(BackgroundSchedulerError::AlreadyStarted(ref id)) if id == "node-a"
        );
        assert!(already_started, "{second:?}");
        scheduler.stop();
        fixture.store.release.notify_one();
        timeout(GUARD, worker)
            .await
            .expect("the worker stops")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_published_request_wakes_the_worker() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        let scheduler = fixture.scheduler("node-a");
        let worker = tokio::spawn({
            let scheduler = scheduler.clone();
            async move { scheduler.start().await }
        });
        // The first sweep found nothing; the poll tick is an hour away.
        timeout(GUARD, fixture.store.queried.notified())
            .await
            .expect("the first sweep runs");
        fixture.store_pending("acme", "prod", "r1", 1).await;

        let wake = Message {
            id: ulid::Ulid::new().to_string(),
            channel: "scheduling:requests".to_string(),
            message_type: "scheduling_request".to_string(),
            ..Default::default()
        };
        plexspaces_channel::Channel::publish(&*fixture.channel, wake)
            .await
            .unwrap();
        timeout(GUARD, fixture.store.updated.notified())
            .await
            .expect("the request is processed");

        let stored = fixture.request("acme", "prod", "r1").await;
        assert_eq!(status(&stored), SchedulingStatus::SchedulingStatusScheduled);
        scheduler.stop();
        timeout(GUARD, worker)
            .await
            .expect("the worker stops")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn wait_stopped_returns_once_the_request_in_flight_is_written() {
        let fixture = Fixture::new().await;
        fixture.register_node("node-1").await;
        fixture.store_pending("acme", "prod", "r1", 1).await;
        fixture.store.hold_updates.store(true, Ordering::Release);
        let scheduler = fixture.scheduler("node-a");
        tokio::spawn({
            let scheduler = scheduler.clone();
            async move { scheduler.start().await }
        });
        timeout(GUARD, fixture.store.entered.notified())
            .await
            .expect("the write begins");

        scheduler.stop();
        fixture.store.release.notify_one();
        timeout(GUARD, scheduler.wait_stopped())
            .await
            .expect("the worker ends");

        assert_eq!(
            fixture.store.updated_ids(),
            ["r1"],
            "the write finished before the wait"
        );
    }

    #[tokio::test]
    async fn wait_stopped_returns_at_once_for_a_scheduler_that_never_started() {
        let fixture = Fixture::new().await;

        timeout(GUARD, fixture.scheduler("node-a").wait_stopped())
            .await
            .expect("no worker");
    }

    #[tokio::test]
    async fn a_stop_before_start_ends_the_worker_at_once() {
        let fixture = Fixture::new().await;
        let scheduler = fixture.scheduler("node-a");

        scheduler.stop();
        let stopped = timeout(GUARD, scheduler.start())
            .await
            .expect("the scheduler stops");

        assert!(stopped.is_ok(), "{stopped:?}");
        assert!(fixture.store.updated_ids().is_empty());
    }
}
