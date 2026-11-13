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

//! Periodic background tasks of a running node: heartbeats, the actor liveness sweep, the
//! actor-registry garbage collectors, idle passivation of virtual actors and the health
//! evaluator.
//!
//! Each task is spawned here and owns only the data it needs, so `Node::start` reads as a list of
//! steps and shutdown does not have to track the tasks individually.

use super::config::heartbeat_interval_ms;
use super::definition::Node;
use super::error::NodeError;
use super::heartbeat::scan_stale_node_registrations;
use plexspaces_actor::{
    ActorRegistry, BoundedScopes, PlexSpacesHealthReporter, ScopeLabels, ServiceLocator as _,
};
use plexspaces_services::ServiceLocatorImpl;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::MissedTickBehavior;

/// How often the node scans virtual actors for idle ones to passivate.
const IDLE_PASSIVATION_INTERVAL: Duration = Duration::from_secs(10);

/// Interval of the stale-monitor garbage collection, in seconds.
const MONITOR_GC_INTERVAL_SECS: u64 = 60;

/// Random delay added to a heartbeat interval to spread load across nodes and avoid a
/// thundering herd.
///
/// - Sub-second intervals (test mode): no jitter — avoids flaky tests.
/// - 1 s – 14 s (default 10 s): up to 1.5 s jitter.
/// - 15 s+ (load-test / high-scale: e.g. 30 s): up to 10 s jitter.
fn heartbeat_jitter_ms(heartbeat_interval: u64) -> u64 {
    use rand::Rng;
    if heartbeat_interval < 1000 {
        0
    } else if heartbeat_interval < 15_000 {
        rand::thread_rng().gen_range(0..=1500u64)
    } else {
        rand::thread_rng().gen_range(0..=10_000u64)
    }
}

impl Node {
    /// Start heartbeat task with capacity tracking.
    ///
    /// Returns the heartbeat interval so dependent tasks (the liveness sweep) can derive theirs.
    pub(super) fn spawn_heartbeat_task(self: &Arc<Self>) -> u64 {
        let node_for_heartbeat = self.clone();
        // Use config value; fall back to DEFAULT_HEARTBEAT_INTERVAL_MS when the field is zero
        // (zero means "not set" — this happens when NodeBuilder is used without a ReleaseSpec).
        let heartbeat_interval = heartbeat_interval_ms(&self.config);

        tokio::spawn(async move {
            loop {
                let jitter_ms = heartbeat_jitter_ms(heartbeat_interval);
                tokio::time::sleep(tokio::time::Duration::from_millis(heartbeat_interval + jitter_ms)).await;

                // Inline heartbeat — no inner spawn needed.  send_heartbeat_with_capacity()
                // uses spawn_blocking for sysinfo, which runs on the blocking thread pool and
                // does not stall Tokio worker threads while awaited.  Eliminating the inner
                // spawn saves one task allocation + Arc clone + scheduler round-trip per tick.
                if let Err(e) = node_for_heartbeat.send_heartbeat_with_capacity().await {
                    tracing::warn!(
                        node_id = %node_for_heartbeat.id.as_str(),
                        error = %e,
                        "Failed to send heartbeat"
                    );
                }
            }
        });
        heartbeat_interval
    }

    /// Sparse actor liveness sweep of the object registry, at 2x the node heartbeat interval
    /// (e.g. 10 s when heartbeat is 5 s). Only actors owned by this node are read; they are
    /// checked against the local actor registry and failures are recorded. The actors of a
    /// node that died are marked DEAD by the node-death cascade instead.
    pub(super) fn spawn_actor_liveness_task(self: &Arc<Self>, heartbeat_interval: u64) {
        let node_for_ping = self.clone();
        let actor_ping_interval = heartbeat_interval * 2;

        // Lives as long as the task so the labels of the unowned-entry counter stay bounded
        // across sweeps.
        let unowned_scopes = BoundedScopes::new(ScopeLabels::new);

        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tokio::time::Duration::from_millis(actor_ping_interval)).await;
                node_for_ping.check_actor_liveness(&unowned_scopes).await;
            }
        });
    }

    /// Check liveness of actor object-registry entries and keep health status in sync
    /// (see [`crate::actor_liveness`]).
    async fn check_actor_liveness(&self, unowned_scopes: &BoundedScopes<ScopeLabels>) {
        let Some(actor_registry) = self.service_locator.actor_registry().await else {
            return;
        };
        let Some(object_registry) = self.service_locator.get_object_registry().await else {
            return;
        };
        crate::actor_liveness::check_actor_liveness(
            self.id.as_str(),
            &actor_registry,
            &object_registry,
            unowned_scopes,
        )
        .await;
    }

    /// Wires the actor registry to the node (remote DOWN/EXIT delivery, listen address) and
    /// starts its garbage collectors for expired temporary senders and stale monitors.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when the actor registry, node registry or connection manager
    /// is not initialized.
    pub(super) async fn start_actor_registry_maintenance(&self) -> Result<(), NodeError> {
        // Start background cleanup task for expired temporary senders (in ActorRegistry)
        let actor_registry = self.actor_registry().await?;

        // Remote DOWN/EXIT delivery goes through the locator's actor service.
        if let Some(actor_service) = self.service_locator.get_actor_service().await {
            actor_registry.set_actor_service(actor_service).await;
        }

        actor_registry
            .set_local_listen_addr(plexspaces_common::advertised_grpc_address(&self.config))
            .await;

        ActorRegistry::start_pending_asks_gc(actor_registry.clone());

        // Start stale monitor GC background task (default 60s interval).
        let node_registry = self.service_locator.get_node_registry().await.ok_or_else(|| {
            NodeError::ConfigError("NodeRegistry is not initialized".to_string())
        })?;
        let connections = self.service_locator.get_grpc_connection_manager().await.ok_or_else(|| {
            NodeError::ConfigError("GrpcConnectionManager is not initialized".to_string())
        })?;
        plexspaces_actor::start_monitor_gc_task(
            actor_registry.actor_monitor().clone(),
            self.id.as_str().to_string(),
            Arc::new(plexspaces_actor::GrpcRemoteActorStates::new(node_registry, connections)),
            MONITOR_GC_INTERVAL_SECS,
        );
        Ok(())
    }

    /// Starts the periodic passivation of idle virtual actors.
    ///
    /// ## Purpose
    /// Runs the virtual actor manager's passivation pass every [`IDLE_PASSIVATION_INTERVAL`];
    /// the manager decides which actors are idle and stops them through the actor factory in
    /// their own tenant scope. `Node::start` calls this once the services exist; `shutdown`
    /// stops the loop before applications stop. Calling it while the loop already runs does
    /// nothing, so a second loop can never double the work.
    ///
    /// ## Panics
    /// Needs a running Tokio runtime.
    pub fn start_idle_timeout_monitor(&self) {
        let mut running = self
            .idle_passivation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if running.is_some() {
            return;
        }
        let service_locator = self.service_locator.clone();
        *running = Some(StoppableTask::spawn(|mut stop| async move {
            // Delay: a pass that overruns its interval must not be followed by a burst of
            // catch-up passes.
            let mut interval = tokio::time::interval(IDLE_PASSIVATION_INTERVAL);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = &mut stop => return,
                }
                // A pass can run as long as the slowest stop. Stopping the node abandons it
                // instead of waiting: the actors it was stopping finish their teardown on
                // their own.
                tokio::select! {
                    _ = run_idle_passivation_pass(&service_locator) => {}
                    _ = &mut stop => return,
                }
            }
        }));
    }

    /// Stops the idle-passivation loop; a pass in flight is abandoned, not awaited.
    pub(super) async fn stop_idle_timeout_monitor(&self) {
        stop_task(&self.idle_passivation).await;
    }

    /// Starts the periodic scan for node registrations whose heartbeats stopped.
    ///
    /// ## Purpose
    /// The scan reads every stale node registration, which on a large registry is a full scan,
    /// so it runs on its own task at [`stale_scan_interval`] instead of inside the node's own
    /// heartbeat tick. `shutdown` stops it with the node. Calling it while the loop already
    /// runs does nothing.
    pub(super) fn start_stale_node_scan(&self, heartbeat_interval: u64) {
        let mut running = self
            .stale_scan
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if running.is_some() {
            return;
        }
        let node_id = self.id.as_str().to_string();
        let service_locator = self.service_locator.clone();
        let period = stale_scan_interval(heartbeat_interval);
        *running = Some(StoppableTask::spawn(|mut stop| async move {
            // The first scan is one period away: a node that has just started has not yet
            // registered itself or seen its peers' heartbeats.
            let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = &mut stop => return,
                }
                tokio::select! {
                    _ = scan_stale_node_registrations(&node_id, &service_locator, heartbeat_interval) => {}
                    _ = &mut stop => return,
                }
            }
        }));
    }

    /// Stops the stale-registration scan; a scan in flight is abandoned, not awaited.
    pub(super) async fn stop_stale_node_scan(&self) {
        stop_task(&self.stale_scan).await;
    }

    /// Starts the health evaluator of `reporter`.
    ///
    /// ## Purpose
    /// The evaluator re-runs the readiness checkers on the reporter's interval, which keeps the
    /// cache that `Check` reads fresh and pushes status changes to `Watch` streams. It runs on
    /// its own task, owned by the node: `shutdown` stops it only after the final NOT_SERVING is
    /// published, so the cache stays fresh while requests drain. Calling it while the evaluator
    /// already runs does nothing.
    pub(super) fn start_health_evaluator(&self, reporter: Arc<PlexSpacesHealthReporter>) {
        let mut running = self
            .health_evaluator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if running.is_some() {
            return;
        }
        *running = Some(StoppableTask::spawn(|mut stop| async move {
            // `run_evaluator` never returns on its own; dropping it at the stop signal ends
            // a run in flight, including a hung checker.
            tokio::select! {
                _ = reporter.run_evaluator() => {
                    tracing::error!("Health evaluator ended unexpectedly; readiness is refreshed only by probes now");
                }
                _ = &mut stop => {}
            }
        }));
    }

    /// Stops the health evaluator; a run in flight is abandoned, not awaited.
    pub(super) async fn stop_health_evaluator(&self) {
        stop_task(&self.health_evaluator).await;
    }
}

/// Period of the stale-registration scan. One scan per heartbeat interval records one missed
/// heartbeat per interval for a stale node, so a node is marked dead `max_heartbeat_failures`
/// intervals after its registration went stale.
fn stale_scan_interval(heartbeat_interval_ms: u64) -> Duration {
    Duration::from_millis(heartbeat_interval_ms)
}

/// Takes the task out of `slot` and stops it.
async fn stop_task(slot: &std::sync::Mutex<Option<StoppableTask>>) {
    let task = slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(task) = task {
        task.stop().await;
    }
}

/// One passivation pass; `None` when the manager or the actor factory is not registered
/// (yet), which is not an error: the next tick looks again.
async fn run_idle_passivation_pass(
    service_locator: &ServiceLocatorImpl,
) -> Option<Vec<plexspaces_actor::ActorId>> {
    let manager = service_locator.virtual_actor_manager().await?;
    let actor_factory = service_locator.get_actor_factory().await?;
    Some(manager.run_passivation_pass(&actor_factory).await)
}

/// A spawned loop that ends when told to, so shutdown never leaves it running against
/// services that are being closed.
pub(super) struct StoppableTask {
    stop: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl StoppableTask {
    /// Spawns the future built from the stop receiver; the future must return when it fires.
    fn spawn<F, Fut>(build: F) -> Self
    where
        F: FnOnce(tokio::sync::oneshot::Receiver<()>) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (stop, stop_rx) = tokio::sync::oneshot::channel();
        Self {
            stop,
            handle: tokio::spawn(build(stop_rx)),
        }
    }

    /// Signals the loop and waits until it has returned.
    async fn stop(self) {
        // Err means the loop already ended; the join below reports how.
        let _ = self.stop.send(());
        if let Err(error) = self.handle.await {
            tracing::error!(error = %error, "Background task ended abnormally");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pass_without_manager_or_factory_is_skipped() {
        let locator = ServiceLocatorImpl::new();
        assert!(run_idle_passivation_pass(&locator).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn loop_survives_missing_services_and_stops_on_request() {
        let node = Node::new(
            super::super::types::NodeId::new("idle-monitor-node"),
            super::super::config::default_node_config(),
        );
        node.start_idle_timeout_monitor();
        node.start_idle_timeout_monitor(); // idempotent
        // Several ticks with no manager registered: the loop keeps running.
        for _ in 0..3 {
            tokio::time::advance(IDLE_PASSIVATION_INTERVAL).await;
        }
        assert!(
            !node
                .idle_passivation
                .lock()
                .unwrap()
                .as_ref()
                .expect("loop is registered")
                .handle
                .is_finished(),
            "missing services must not end the loop"
        );
        node.stop_idle_timeout_monitor().await;
        assert!(node.idle_passivation.lock().unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn stale_scan_loop_survives_missing_services_and_stops_on_request() {
        const HEARTBEAT_INTERVAL_MS: u64 = 1000;
        let node = Node::new(
            super::super::types::NodeId::new("stale-scan-node"),
            super::super::config::default_node_config(),
        );
        node.start_stale_node_scan(HEARTBEAT_INTERVAL_MS);
        node.start_stale_node_scan(HEARTBEAT_INTERVAL_MS); // idempotent
        for _ in 0..3 {
            tokio::time::advance(stale_scan_interval(HEARTBEAT_INTERVAL_MS)).await;
        }
        assert!(
            !node
                .stale_scan
                .lock()
                .unwrap()
                .as_ref()
                .expect("loop is registered")
                .handle
                .is_finished(),
            "missing services must not end the loop"
        );
        node.stop_stale_node_scan().await;
        assert!(node.stale_scan.lock().unwrap().is_none());
    }

    /// Counts its runs and signals each one, so a test waits for a run instead of sleeping.
    struct CountingChecker {
        calls: std::sync::atomic::AtomicUsize,
        ran: tokio::sync::Semaphore,
    }

    #[async_trait::async_trait]
    impl plexspaces_actor::HealthChecker for CountingChecker {
        fn name(&self) -> &str {
            "counting"
        }

        fn is_critical(&self) -> bool {
            true
        }

        async fn check(
            &self,
            _ctx: &plexspaces_actor::HealthCheckContext,
        ) -> plexspaces_actor::HealthCheckResult {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.ran.add_permits(1);
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn health_evaluator_runs_until_stopped_and_start_is_idempotent() {
        let node = Node::new(
            super::super::types::NodeId::new("health-evaluator-node"),
            super::super::config::default_node_config(),
        );
        let (reporter, _service) = PlexSpacesHealthReporter::new();
        let reporter = Arc::new(reporter);
        let checker = Arc::new(CountingChecker {
            calls: std::sync::atomic::AtomicUsize::new(0),
            ran: tokio::sync::Semaphore::new(0),
        });
        reporter.register_readiness_checker(checker.clone()).await;

        node.start_health_evaluator(reporter.clone());
        node.start_health_evaluator(reporter.clone()); // idempotent
        tokio::time::timeout(plexspaces_test_utils::wait::HANG_GUARD, checker.ran.acquire())
            .await
            .expect("the evaluator never ran the checker")
            .unwrap()
            .forget();

        node.stop_health_evaluator().await;
        assert!(node.health_evaluator.lock().unwrap().is_none());

        // A second evaluator left running by the repeated start would keep calling the checker.
        let calls = checker.calls.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(300)).await;
        assert_eq!(checker.calls.load(std::sync::atomic::Ordering::SeqCst), calls);
    }

    /// Real time: the node's storage setup does not run under paused time.
    #[tokio::test]
    async fn start_runs_the_health_evaluator_and_shutdown_stops_it() {
        use plexspaces_proto::system::v1::ServingStatus;
        use plexspaces_test_utils::wait::{wait_for, HANG_GUARD};

        let node = Arc::new(
            crate::NodeBuilder::new("health-evaluator-lifecycle-node")
                .with_in_memory_backends()
                .with_auth_disabled()
                .with_listen_addr("127.0.0.1:0")
                .build()
                .await,
        );
        let serving = tokio::spawn({
            let node = node.clone();
            async move { node.start().await }
        });

        let reporter = wait_for(HANG_GUARD, || async { node.health_reporter().await })
            .await
            .expect("start never created the health reporter");
        let mut statuses = reporter.subscribe();
        tokio::time::timeout(
            HANG_GUARD,
            statuses.wait_for(|snapshot| snapshot.overall == ServingStatus::ServingStatusServing),
        )
        .await
        .expect("the node never became SERVING")
        .unwrap();
        // Started once every readiness checker is registered, right after the node is SERVING.
        wait_for(HANG_GUARD, || async {
            node.health_evaluator.lock().unwrap().is_some().then_some(())
        })
        .await
        .expect("start never started the evaluator");

        node.shutdown(Duration::from_secs(5)).await.unwrap();
        assert!(node.health_evaluator.lock().unwrap().is_none());
        let last = statuses.borrow().clone();
        assert!(last.shutting_down);
        assert_eq!(last.overall, ServingStatus::ServingStatusNotServing);
        serving.abort();
    }
}
