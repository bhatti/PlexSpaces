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

//! Tests of the health reporter.

use plexspaces_proto::system::v1::{
    DependencyCheck, DependencyRegistrationConfig, HealthProbeConfig, HealthStatus, ServingStatus,
};

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use metrics_util::debugging::{DebuggingRecorder, Snapshotter};
use plexspaces_test_utils::wait::HANG_GUARD;
use rand::rngs::StdRng;
use rand::SeedableRng;
use tokio::sync::Semaphore;
use tokio::time::{Duration, Instant};

use super::checks::{dependency_health, overall_status};
use super::evaluation::{evaluation_interval, next_delay};
use super::{InFlightGuard, PlexSpacesHealthReporter};
use crate::health_checker::{
    HealthCheckContext, HealthCheckError, HealthCheckResult, HealthChecker,
};
use crate::test_metrics::{counter_sum, counter_totals};

#[tokio::test]
async fn test_health_reporter_initialization() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();

    let state = reporter.get_state().await;
    assert_eq!(
        state.serving_status,
        ServingStatus::ServingStatusNotServing as i32
    );
    assert!(!state.startup_complete);
    assert!(state.is_alive);
    assert!(!state.is_ready);
}

#[tokio::test]
async fn test_mark_startup_complete() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();

    let duration = reporter
        .mark_startup_complete(Some("All systems initialized".to_string()))
        .await;

    // Duration should be measurable (even if very small)
    assert!(duration.as_nanos() > 0);

    let state = reporter.get_state().await;
    assert_eq!(
        state.serving_status,
        ServingStatus::ServingStatusServing as i32
    );
    assert!(state.startup_complete);
    assert!(state.is_alive);
    assert!(state.is_ready);
    assert_eq!(state.reason, "All systems initialized");
}

#[tokio::test]
async fn test_begin_shutdown() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();

    // Mark ready first
    reporter.mark_startup_complete(None).await;

    // Begin shutdown
    let (drained, duration, completed) =
        reporter.begin_shutdown(Some(Duration::from_secs(1))).await;

    assert_eq!(drained, 0); // No in-flight requests
    assert!(completed);
    assert!(duration.as_millis() < 1500);

    let state = reporter.get_state().await;
    assert_eq!(
        state.serving_status,
        ServingStatus::ServingStatusNotServing as i32
    );
    assert!(state.shutdown_in_progress);
}

#[tokio::test]
async fn test_readiness_status() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();

    // Initially not ready
    let status = reporter.get_readiness().await;
    assert!(!status.is_ready);
    assert!(status.liveness_passing); // Alive but not ready

    // Mark startup complete
    reporter.mark_startup_complete(None).await;

    let status = reporter.get_readiness().await;
    assert!(status.is_ready);
    assert!(status.liveness_passing);
    assert!(status.queue_depth_ok);
}

#[tokio::test]
async fn test_liveness_and_readiness_checks() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();

    // Initially alive but not ready
    assert!(reporter.is_alive().await);
    assert!(!reporter.is_ready().await);

    // After startup
    reporter.mark_startup_complete(None).await;
    assert!(reporter.is_alive().await);
    assert!(reporter.is_ready().await);

    // During shutdown
    reporter.begin_shutdown(Some(Duration::from_secs(1))).await;
    assert!(!reporter.is_alive().await); // shutdown_in_progress = true
    assert!(!reporter.is_ready().await);
}

/// `count` requests counted as in flight until the returned guards are dropped.
fn begin_requests(reporter: &PlexSpacesHealthReporter, count: usize) -> Vec<InFlightGuard> {
    let requests = reporter.in_flight_requests();
    (0..count).map(|_| requests.begin()).collect()
}

#[tokio::test(start_paused = true)]
async fn test_request_draining() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter.mark_startup_complete(None).await;

    // Simulate in-flight requests
    let requests = begin_requests(&reporter, 5);

    // Drain will timeout because requests never complete
    let (drained, _duration, completed) = reporter
        .begin_shutdown(Some(Duration::from_millis(200)))
        .await;

    assert_eq!(drained, 5);
    assert!(!completed); // Timeout

    // Clear requests
    drop(requests);

    // Now should drain immediately
    let (_drained, _duration, completed) =
        reporter.begin_shutdown(Some(Duration::from_secs(1))).await;
    assert!(completed);
}

#[tokio::test]
async fn test_custom_health_probe_config() {
    // Test with custom drain timeout from config
    // NOTE: default_namespace and default_tenant have been removed from DependencyRegistrationConfig.
    // Tenant comes from auth (JWT/mTLS); namespace from operation context.
    let custom_config = HealthProbeConfig {
        dependency_registration: Some(DependencyRegistrationConfig {
            enabled: false,
            dependencies: vec![],
        }),
        circuit_breaker_config: None,
        monitoring_interval: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        drain_timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        queue_depth_threshold: 100,
        required_nodes: vec!["node1".to_string(), "node2".to_string()],
        enable_detailed_logging: true,
    };

    let (reporter, _service) = PlexSpacesHealthReporter::with_config(custom_config);
    reporter.mark_startup_complete(None).await;

    // Begin shutdown should use config drain_timeout (5s)
    let (_drained, duration, completed) = reporter.begin_shutdown(None).await; // No override - use config

    assert!(completed);
    // Verify it didn't wait the full 5 seconds (completes immediately with no requests)
    assert!(duration.as_secs() < 1);
}

#[tokio::test]
async fn test_queue_depth_threshold() {
    // NOTE: default_namespace and default_tenant have been removed from DependencyRegistrationConfig.
    let config = HealthProbeConfig {
        dependency_registration: Some(DependencyRegistrationConfig {
            enabled: false,
            dependencies: vec![],
        }),
        circuit_breaker_config: None,
        monitoring_interval: None,
        drain_timeout: None,
        queue_depth_threshold: 10, // Low threshold
        required_nodes: vec![],
        enable_detailed_logging: false,
    };

    let (reporter, _service) = PlexSpacesHealthReporter::with_config(config);
    reporter.mark_startup_complete(None).await;

    // Initially ready
    assert!(reporter.is_ready().await);

    // Exceed threshold
    let mut requests = begin_requests(&reporter, 15);
    assert!(!reporter.is_ready().await); // Not ready due to queue depth

    // Below threshold again
    requests.truncate(5);
    assert!(reporter.is_ready().await);
}

#[tokio::test]
async fn test_default_health_reporter() {
    // Test Default trait
    let reporter = PlexSpacesHealthReporter::default();

    let state = reporter.get_state().await;
    assert_eq!(
        state.serving_status,
        ServingStatus::ServingStatusNotServing as i32
    );
    assert!(!state.startup_complete);
    assert!(state.is_alive);
}

#[tokio::test]
async fn test_readiness_with_queue_details() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter.mark_startup_complete(None).await;

    let status = reporter.get_readiness().await;
    assert!(status.is_ready);
    assert!(status.liveness_passing);
    assert!(status.queue_depth_ok);
    assert_eq!(status.total_queue_depth, 0);
    assert!(status.queue_depth_threshold > 0);
}

fn dependency(is_critical: bool, status: HealthStatus) -> DependencyCheck {
    DependencyCheck {
        is_critical,
        status: status as i32,
        ..Default::default()
    }
}

#[test]
fn dependency_health_separates_critical_from_non_critical() {
    let checks = [
        dependency(true, HealthStatus::HealthStatusHealthy),
        dependency(false, HealthStatus::HealthStatusUnhealthy),
    ];
    assert_eq!(dependency_health(&checks), (true, false));

    let checks = [dependency(true, HealthStatus::HealthStatusUnhealthy)];
    assert_eq!(dependency_health(&checks), (false, true));
    assert_eq!(dependency_health(&[]), (true, true));
}

#[test]
fn overall_status_prefers_the_worst_critical_state() {
    assert_eq!(
        overall_status(true, true),
        HealthStatus::HealthStatusHealthy
    );
    assert_eq!(
        overall_status(true, false),
        HealthStatus::HealthStatusDegraded
    );
    assert_eq!(
        overall_status(false, true),
        HealthStatus::HealthStatusUnhealthy
    );
    assert_eq!(
        overall_status(false, false),
        HealthStatus::HealthStatusUnhealthy
    );
}

#[tokio::test]
async fn startup_and_shutdown_move_the_core_services_together() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter.mark_startup_complete(None).await;
    let statuses = reporter.get_all_service_statuses().await;
    assert_eq!(statuses.len(), 4);
    assert!(statuses
        .values()
        .all(|s| *s == ServingStatus::ServingStatusServing));

    reporter.begin_shutdown(Some(Duration::from_secs(1))).await;
    let statuses = reporter.get_all_service_statuses().await;
    assert!(statuses
        .values()
        .all(|s| *s == ServingStatus::ServingStatusNotServing));
    assert!(statuses.contains_key(""));
}

#[tokio::test]
async fn an_unset_queue_threshold_uses_the_default() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    assert_eq!(reporter.queue_depth_threshold(), 10_000);
    let (configured, _service) = PlexSpacesHealthReporter::with_config(HealthProbeConfig {
        queue_depth_threshold: 7,
        ..Default::default()
    });
    assert_eq!(configured.queue_depth_threshold(), 7);
}

/// A drain in progress ends the moment the last in-flight request completes, long before its
/// timeout, without polling.
#[tokio::test(start_paused = true)]
async fn draining_ends_when_the_last_request_completes() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let reporter = std::sync::Arc::new(reporter);
    reporter.mark_startup_complete(None).await;
    let mut requests = begin_requests(&reporter, 3);

    let draining = {
        let reporter = std::sync::Arc::clone(&reporter);
        tokio::spawn(async move { reporter.drain_requests(Duration::from_secs(3600)).await })
    };
    requests.truncate(1);
    requests.clear();

    let (remaining, waited, completed) = draining.await.unwrap();
    assert!(completed);
    assert_eq!(remaining, 0);
    assert!(waited < Duration::from_secs(3600), "{waited:?}");
}

/// The count read after the timeout decides the result: requests that finish exactly at the
/// deadline still count as drained.
#[tokio::test(start_paused = true)]
async fn draining_reports_the_requests_still_in_flight_at_the_deadline() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let _requests = begin_requests(&reporter, 2);

    let (remaining, waited, completed) = reporter.drain_requests(Duration::from_secs(5)).await;

    assert!(!completed);
    assert_eq!(remaining, 2);
    assert_eq!(waited, Duration::from_secs(5));
}

#[tokio::test]
async fn overall_serving_status_follows_aliveness_and_readiness() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    assert_eq!(
        reporter.overall_serving_status().await,
        ServingStatus::ServingStatusNotServing,
        "alive but not ready"
    );

    reporter.mark_startup_complete(None).await;
    assert_eq!(
        reporter.overall_serving_status().await,
        ServingStatus::ServingStatusServing
    );

    let requests = begin_requests(&reporter, 10_001);
    assert_eq!(
        reporter.overall_serving_status().await,
        ServingStatus::ServingStatusNotServing,
        "over the queue depth threshold"
    );
    drop(requests);

    reporter.begin_shutdown(Some(Duration::from_secs(1))).await;
    assert_eq!(
        reporter.overall_serving_status().await,
        ServingStatus::ServingStatusNotServing
    );
}

/// Sums the probe counters with the given `source` label recorded while the recorder was
/// installed.
fn probe_counts(snapshotter: &Snapshotter, source: &str) -> (u64, u64) {
    let totals = counter_totals(snapshotter);
    let count = |counter| counter_sum(&totals, counter, "source", source);
    (
        count("plexspaces_node_liveness_checks_total"),
        count("plexspaces_node_readiness_checks_total"),
    )
}

#[tokio::test]
async fn probe_counters_count_external_probes_and_not_the_internal_is_ready() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter.mark_startup_complete(None).await;

    // The internal path records nothing.
    assert!(reporter.is_ready().await);
    assert_eq!(probe_counts(&snapshotter, "probe"), (0, 0));

    // One overall evaluation is one liveness and one readiness probe.
    reporter.overall_serving_status().await;
    assert_eq!(probe_counts(&snapshotter, "probe"), (1, 1));

    // The individual probes and the detailed health each count once.
    reporter.is_alive().await;
    assert_eq!(probe_counts(&snapshotter, "probe"), (2, 1));
    reporter.check_readiness().await;
    assert_eq!(probe_counts(&snapshotter, "probe"), (2, 2));
    reporter.get_detailed_health(true).await;
    assert_eq!(probe_counts(&snapshotter, "probe"), (2, 3));
    assert_eq!(probe_counts(&snapshotter, "background"), (0, 0));
}

/// Publishing, `is_ready` and the read-through refresh behind them are not probes.
#[tokio::test]
async fn publishes_and_read_through_refreshes_count_nothing() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(HealthProbeConfig {
        queue_depth_threshold: 10,
        ..Default::default()
    });
    let dependency = TestChecker::new("db", true, Behavior::Healthy);
    reporter
        .register_readiness_checker(dependency.clone())
        .await;

    reporter.mark_startup_complete(None).await;
    reporter
        .set_service_status("svc", ServingStatus::ServingStatusNotServing)
        .await;
    let requests = begin_requests(&reporter, 11);
    assert!(!reporter.is_ready().await);
    drop(requests);
    assert!(reporter.is_ready().await);

    assert_eq!(dependency.calls(), 1, "the checker ran once, read through");
    assert_eq!(probe_counts(&snapshotter, "probe"), (0, 0));
    assert_eq!(probe_counts(&snapshotter, "background"), (0, 0));
}

/// A checker for the tests: counts its calls and behaves as told.
struct TestChecker {
    name: &'static str,
    critical: bool,
    behavior: Behavior,
    calls: AtomicUsize,
    /// One permit per call, so a test waits for a run instead of sleeping.
    ran: Semaphore,
    /// One permit per call that was dropped before it finished.
    cancelled: Semaphore,
}

enum Behavior {
    Healthy,
    Failing(&'static str),
    /// Never completes, so only the evaluation timeout ends it.
    Hang,
    /// Panics on its first call and is healthy afterwards.
    PanicFirst,
    /// Each call waits for one permit of the gate, then is healthy while the flag is set and
    /// failing otherwise.
    Gated(Arc<Semaphore>, Arc<AtomicBool>),
}

/// Adds a permit to the semaphore when dropped, so a test can wait for a call to be cancelled.
struct SignalOnDrop<'a>(&'a Semaphore);

impl Drop for SignalOnDrop<'_> {
    fn drop(&mut self) {
        self.0.add_permits(1);
    }
}

impl TestChecker {
    fn new(name: &'static str, critical: bool, behavior: Behavior) -> Arc<Self> {
        Arc::new(Self {
            name,
            critical,
            behavior,
            calls: AtomicUsize::new(0),
            ran: Semaphore::new(0),
            cancelled: Semaphore::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Waits until one call has been dropped before it finished.
    async fn next_cancellation(&self) {
        tokio::time::timeout(HANG_GUARD, self.cancelled.acquire())
            .await
            .expect("no call was cancelled")
            .unwrap()
            .forget();
    }

    /// Waits for one more call of the checker than was waited for before.
    async fn next_call(&self) {
        tokio::time::timeout(HANG_GUARD, self.ran.acquire())
            .await
            .expect("the checker was not called")
            .unwrap()
            .forget();
    }
}

#[async_trait::async_trait]
impl HealthChecker for TestChecker {
    fn name(&self) -> &str {
        self.name
    }

    fn is_critical(&self) -> bool {
        self.critical
    }

    async fn check(&self, _ctx: &HealthCheckContext) -> HealthCheckResult {
        let previous_calls = self.calls.fetch_add(1, Ordering::SeqCst);
        self.ran.add_permits(1);
        let signal_if_dropped = SignalOnDrop(&self.cancelled);
        let result = match &self.behavior {
            Behavior::Healthy => Ok(()),
            Behavior::Failing(reason) => Err(HealthCheckError::CheckFailed(reason.to_string())),
            Behavior::Hang => std::future::pending().await,
            Behavior::PanicFirst if previous_calls == 0 => panic!("checker panic under test"),
            Behavior::PanicFirst => Ok(()),
            Behavior::Gated(gate, healthy) => {
                gate.acquire().await.unwrap().forget();
                if healthy.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(HealthCheckError::CheckFailed("gated".to_string()))
                }
            }
        };
        // Finished: the drop of the guard must not count as a cancellation.
        std::mem::forget(signal_if_dropped);
        result
    }
}

fn config_with_interval(seconds: i64) -> HealthProbeConfig {
    HealthProbeConfig {
        monitoring_interval: Some(prost_types::Duration { seconds, nanos: 0 }),
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn concurrent_probes_share_one_run_of_the_checkers() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let reporter = Arc::new(reporter);
    let dependency = TestChecker::new("db", true, Behavior::Healthy);
    reporter
        .register_readiness_checker(dependency.clone())
        .await;

    let probes: Vec<_> = (0..8)
        .map(|_| {
            let reporter = Arc::clone(&reporter);
            tokio::spawn(async move { reporter.check_readiness().await })
        })
        .collect();
    for probe in probes {
        probe.await.unwrap();
    }

    assert_eq!(dependency.calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn probes_reuse_a_fresh_cache_and_refresh_it_at_twice_the_interval() {
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(config_with_interval(5));
    let dependency = TestChecker::new("db", true, Behavior::Healthy);
    reporter
        .register_readiness_checker(dependency.clone())
        .await;

    reporter.check_readiness().await;
    assert_eq!(dependency.calls(), 1, "an empty cache evaluates on demand");

    reporter.check_readiness().await;
    reporter.get_detailed_health(true).await;
    reporter.overall_serving_status().await;
    assert_eq!(dependency.calls(), 1, "a fresh cache costs no checker call");

    tokio::time::advance(Duration::from_millis(9_999)).await;
    reporter.check_readiness().await;
    assert_eq!(
        dependency.calls(),
        1,
        "just under twice the interval is still fresh"
    );

    tokio::time::advance(Duration::from_millis(1)).await;
    reporter.check_readiness().await;
    assert_eq!(dependency.calls(), 2, "twice the interval is stale");
}

#[tokio::test(start_paused = true)]
async fn a_critical_failure_is_not_serving_with_its_reason() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter
        .register_readiness_checker(TestChecker::new("db", true, Behavior::Failing("down")))
        .await;
    reporter.mark_startup_complete(None).await;

    assert_eq!(
        reporter.check_readiness().await,
        (
            false,
            "Critical dependency 'db' unhealthy: Health check failed: down".to_string()
        )
    );
    assert_eq!(
        reporter.overall_serving_status().await,
        ServingStatus::ServingStatusNotServing
    );
    assert!(!reporter.is_ready().await);
    assert_eq!(
        reporter.subscribe().borrow().overall,
        ServingStatus::ServingStatusNotServing,
        "SERVING is not published when the dependencies failed"
    );
}

#[tokio::test(start_paused = true)]
async fn a_non_critical_failure_stays_serving_and_degraded() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let critical = TestChecker::new("db", true, Behavior::Healthy);
    let optional = TestChecker::new("cache", false, Behavior::Failing("cold"));
    reporter.register_readiness_checker(critical.clone()).await;
    reporter.register_readiness_checker(optional.clone()).await;
    reporter.mark_startup_complete(None).await;

    assert_eq!(
        reporter.check_readiness().await,
        (
            true,
            "Degraded mode: non-critical dependencies unhealthy: cache".to_string()
        )
    );
    assert_eq!(
        reporter.overall_serving_status().await,
        ServingStatus::ServingStatusServing
    );

    let detailed = reporter.get_detailed_health(true).await;
    assert_eq!(
        detailed.overall_status,
        HealthStatus::HealthStatusDegraded as i32
    );
    assert_eq!(detailed.dependency_checks.len(), 2);
    assert!(detailed
        .dependency_checks
        .iter()
        .all(|c| c.checked_at.is_some()));
    let critical_only = reporter.get_detailed_health(false).await;
    assert_eq!(critical_only.dependency_checks.len(), 1);
    assert_eq!(critical_only.dependency_checks[0].name, "db");

    assert_eq!(
        (critical.calls(), optional.calls()),
        (1, 1),
        "all served from one run"
    );
}

#[tokio::test(start_paused = true)]
async fn a_hung_checker_is_cut_off_at_its_timeout() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter
        .register_readiness_checker(TestChecker::new("db", true, Behavior::Hang))
        .await;
    let started = Instant::now();

    let (ready, reason) = reporter.check_readiness().await;

    assert!(!ready);
    assert_eq!(
        reason,
        "Critical dependency 'db' unhealthy: health check timed out after 5s"
    );
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(6),
        "the 5 s timeout plus the evaluator's 1 s backstop, for a checker that does not enforce it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_panicking_checker_is_contained_and_the_next_run_recovers() {
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(config_with_interval(5));
    let flaky = TestChecker::new("flaky", true, Behavior::PanicFirst);
    reporter.register_readiness_checker(flaky.clone()).await;
    reporter.mark_startup_complete(None).await;
    let status = reporter.subscribe();

    assert_eq!(
        reporter.check_readiness().await,
        (
            false,
            "Critical dependency 'flaky' unhealthy: dependency evaluation failed".to_string()
        )
    );
    assert_eq!(
        status.borrow().overall,
        ServingStatus::ServingStatusNotServing
    );

    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(reporter.check_readiness().await, (true, String::new()));
    assert_eq!(status.borrow().overall, ServingStatus::ServingStatusServing);
    assert_eq!(flaky.calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn registering_a_checker_drops_the_cache_and_hides_serving_until_it_is_seen() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let first = TestChecker::new("first", true, Behavior::Healthy);
    reporter.register_readiness_checker(first.clone()).await;
    reporter.mark_startup_complete(None).await;
    let status = reporter.subscribe();
    assert_eq!(status.borrow().overall, ServingStatus::ServingStatusServing);

    let second = TestChecker::new("second", true, Behavior::Healthy);
    reporter.register_readiness_checker(second.clone()).await;
    assert_eq!(
        status.borrow().overall,
        ServingStatus::ServingStatusNotServing,
        "the new checker's result has not been seen"
    );

    assert!(reporter.check_readiness().await.0);
    assert_eq!((first.calls(), second.calls()), (2, 1));
    assert_eq!(status.borrow().overall, ServingStatus::ServingStatusServing);
}

#[tokio::test]
async fn lifecycle_events_move_the_subscription_without_an_evaluator() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let mut status = reporter.subscribe();
    assert_eq!(
        status.borrow().overall,
        ServingStatus::ServingStatusNotServing
    );
    assert!(!status.has_changed().unwrap());

    reporter.mark_startup_complete(None).await;
    assert!(status.has_changed().unwrap());
    {
        let started = status.borrow_and_update();
        assert_eq!(started.overall, ServingStatus::ServingStatusServing);
        assert_eq!(started.services.len(), 4);
        assert!(started
            .services
            .values()
            .all(|s| *s == ServingStatus::ServingStatusServing));
        assert!(!started.shutting_down);
    }

    reporter.begin_shutdown(Some(Duration::from_secs(1))).await;
    assert!(status.has_changed().unwrap());
    let stopped = status.borrow_and_update();
    assert_eq!(stopped.overall, ServingStatus::ServingStatusNotServing);
    assert!(stopped.shutting_down);
    assert!(stopped
        .services
        .values()
        .all(|s| *s == ServingStatus::ServingStatusNotServing));
}

#[tokio::test]
async fn crossing_the_queue_depth_threshold_reaches_watchers_at_the_next_publish() {
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(HealthProbeConfig {
        queue_depth_threshold: 10,
        ..Default::default()
    });
    reporter.mark_startup_complete(None).await;
    let mut status = reporter.subscribe();
    status.mark_unchanged();

    // The guards count without publishing (see `in_flight.rs`): watchers learn at the next publish.
    let mut requests = begin_requests(&reporter, 5);
    reporter.publish().await;
    assert!(!status.has_changed().unwrap(), "below the threshold");

    requests.extend(begin_requests(&reporter, 10));
    assert!(
        !status.has_changed().unwrap(),
        "counting a request publishes nothing"
    );
    reporter.publish().await;
    assert!(status.has_changed().unwrap());
    assert_eq!(
        status.borrow_and_update().overall,
        ServingStatus::ServingStatusNotServing
    );

    requests.extend(begin_requests(&reporter, 5));
    reporter.publish().await;
    assert!(!status.has_changed().unwrap(), "still over the threshold");

    requests.truncate(5);
    reporter.publish().await;
    assert!(status.has_changed().unwrap());
    assert_eq!(
        status.borrow_and_update().overall,
        ServingStatus::ServingStatusServing
    );
}

#[tokio::test]
async fn setting_a_service_status_publishes_that_entry_once() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter.mark_startup_complete(None).await;
    let mut status = reporter.subscribe();
    status.mark_unchanged();

    reporter
        .set_service_status("svc.A", ServingStatus::ServingStatusNotServing)
        .await;
    assert!(status.has_changed().unwrap());
    assert_eq!(
        status.borrow_and_update().services["svc.A"],
        ServingStatus::ServingStatusNotServing
    );

    reporter
        .set_service_status("svc.A", ServingStatus::ServingStatusNotServing)
        .await;
    assert!(
        !status.has_changed().unwrap(),
        "the same status again changes nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refresh_that_finds_nothing_new_does_not_notify() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter
        .register_readiness_checker(TestChecker::new("db", true, Behavior::Healthy))
        .await;
    reporter.mark_startup_complete(None).await;
    let mut status = reporter.subscribe();
    status.mark_unchanged();

    reporter.refresh_dependencies(Duration::ZERO).await;
    reporter.refresh_dependencies(Duration::ZERO).await;

    assert!(!status.has_changed().unwrap());
}

#[test]
fn the_evaluation_interval_defaults_and_is_clamped() {
    let interval = |config: HealthProbeConfig| evaluation_interval(&config);
    let with = |seconds: i64, nanos: i32| HealthProbeConfig {
        monitoring_interval: Some(prost_types::Duration { seconds, nanos }),
        ..Default::default()
    };
    assert_eq!(
        interval(HealthProbeConfig::default()),
        Duration::from_secs(5),
        "unset"
    );
    assert_eq!(interval(with(0, 0)), Duration::from_secs(5), "zero");
    assert_eq!(interval(with(-3, 0)), Duration::from_secs(5), "negative");
    assert_eq!(
        interval(with(0, 100_000_000)),
        Duration::from_secs(1),
        "100 ms"
    );
    assert_eq!(interval(with(7, 0)), Duration::from_secs(7));
    assert_eq!(interval(with(3600, 0)), Duration::from_secs(60), "one hour");
}

#[test]
fn the_delay_stays_within_ten_percent_of_the_interval() {
    let interval = Duration::from_secs(5);
    let mut rng = StdRng::seed_from_u64(7);
    let delays: Vec<Duration> = (0..1000).map(|_| next_delay(interval, &mut rng)).collect();
    assert!(delays
        .iter()
        .all(|d| *d >= Duration::from_millis(4500) && *d <= Duration::from_millis(5500)));
    assert!(delays.iter().any(|d| *d < interval) && delays.iter().any(|d| *d > interval));
}

/// The evaluator evaluates at once, then keeps to the jittered interval, and each run is one
/// background liveness and readiness probe.
#[tokio::test(start_paused = true)]
async fn the_evaluator_runs_at_once_and_then_at_the_jittered_interval() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(config_with_interval(5));
    let reporter = Arc::new(reporter);
    let dependency = TestChecker::new("db", true, Behavior::Healthy);
    reporter
        .register_readiness_checker(dependency.clone())
        .await;
    let started = Instant::now();
    let evaluator = {
        let reporter = Arc::clone(&reporter);
        tokio::spawn(async move { reporter.run_evaluator().await })
    };

    dependency.next_call().await;
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "the first run is immediate"
    );
    let mut previous = started.elapsed();
    for _ in 0..20 {
        dependency.next_call().await;
        let now = started.elapsed();
        let gap = now - previous;
        assert!(
            gap >= Duration::from_millis(4500) && gap <= Duration::from_millis(5501),
            "{gap:?}"
        );
        previous = now;
    }

    assert_eq!(probe_counts(&snapshotter, "background"), (21, 21));
    assert_eq!(probe_counts(&snapshotter, "probe"), (0, 0));
    evaluator.abort();
}

#[tokio::test(start_paused = true)]
async fn registering_a_checker_does_not_wake_the_evaluator() {
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(config_with_interval(60));
    let reporter = Arc::new(reporter);
    let first = TestChecker::new("first", true, Behavior::Healthy);
    reporter.register_readiness_checker(first.clone()).await;
    let evaluator = {
        let reporter = Arc::clone(&reporter);
        tokio::spawn(async move { reporter.run_evaluator().await })
    };
    first.next_call().await;

    let second = TestChecker::new("second", false, Behavior::Healthy);
    reporter.register_readiness_checker(second.clone()).await;
    // The next run is at least 54 s away (60 s -10%): nothing runs the new checker before.
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(
        second.calls(),
        0,
        "registration must not trigger an evaluation"
    );

    tokio::time::advance(Duration::from_secs(31)).await;
    second.next_call().await;
    evaluator.abort();
}

/// Registration does not queue behind a refresh that is stuck on a hung checker.
#[tokio::test(start_paused = true)]
async fn registering_a_checker_does_not_wait_for_a_hung_refresh() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let reporter = Arc::new(reporter);
    let hung = TestChecker::new("hung", true, Behavior::Hang);
    reporter.register_readiness_checker(hung.clone()).await;
    let probe = {
        let reporter = Arc::clone(&reporter);
        tokio::spawn(async move { reporter.check_readiness().await })
    };
    hung.next_call().await;
    let before = Instant::now();

    let late = TestChecker::new("late", true, Behavior::Healthy);
    reporter.register_readiness_checker(late.clone()).await;

    assert_eq!(
        before.elapsed(),
        Duration::ZERO,
        "registration waited for the hung checker"
    );
    probe.abort();
}

/// A probe that is cancelled while the checkers run does not discard the run: its results
/// reach the cache and its statuses are published.
#[tokio::test(start_paused = true)]
async fn a_cancelled_probe_still_fills_the_cache_and_publishes() {
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(config_with_interval(5));
    let reporter = Arc::new(reporter);
    let gate = Arc::new(Semaphore::new(1));
    let healthy = Arc::new(AtomicBool::new(true));
    let dependency = TestChecker::new("db", true, Behavior::Gated(gate.clone(), healthy.clone()));
    reporter
        .register_readiness_checker(dependency.clone())
        .await;
    reporter.mark_startup_complete(None).await;
    let mut status = reporter.subscribe();
    status.mark_unchanged();
    assert_eq!(status.borrow().overall, ServingStatus::ServingStatusServing);

    // The cache is stale and the dependency is now down; the probe is cancelled mid-run.
    healthy.store(false, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(10)).await;
    let probe = {
        let reporter = Arc::clone(&reporter);
        tokio::spawn(async move { reporter.check_readiness().await })
    };
    dependency.next_call().await;
    dependency.next_call().await;
    probe.abort();
    assert!(probe.await.unwrap_err().is_cancelled());
    gate.add_permits(1);

    tokio::time::timeout(HANG_GUARD, status.changed())
        .await
        .expect("the run was discarded: nothing was published")
        .unwrap();
    assert_eq!(
        status.borrow().overall,
        ServingStatus::ServingStatusNotServing
    );
    assert_eq!(
        dependency.calls(),
        2,
        "one run for the cancelled probe, not a second one"
    );
    assert!(!reporter.check_readiness().await.0);
    assert_eq!(dependency.calls(), 2, "the cancelled run filled the cache");
}

/// Dropping the reporter aborts a refresh that is still running.
#[tokio::test(start_paused = true)]
async fn dropping_the_reporter_aborts_the_refresh_in_flight() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let reporter = Arc::new(reporter);
    let hung = TestChecker::new("hung", true, Behavior::Hang);
    reporter.register_readiness_checker(hung.clone()).await;
    let probe = {
        let reporter = Arc::clone(&reporter);
        tokio::spawn(async move { reporter.check_readiness().await })
    };
    hung.next_call().await;
    probe.abort();
    let _ = probe.await;

    drop(reporter);

    hung.next_cancellation().await;
}

/// A checker registered while a run is in flight is not hidden by that run: its results,
/// which lack the checker, are not cached.
#[tokio::test(start_paused = true)]
async fn a_run_that_started_before_a_registration_does_not_fill_the_cache() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let reporter = Arc::new(reporter);
    let gate = Arc::new(Semaphore::new(0));
    let slow = TestChecker::new(
        "slow",
        true,
        Behavior::Gated(gate.clone(), Arc::new(AtomicBool::new(true))),
    );
    reporter.register_readiness_checker(slow.clone()).await;
    let probe = {
        let reporter = Arc::clone(&reporter);
        tokio::spawn(async move { reporter.check_readiness().await })
    };
    slow.next_call().await;

    let late = TestChecker::new("late", true, Behavior::Failing("down"));
    reporter.register_readiness_checker(late.clone()).await;
    gate.add_permits(2);
    probe.await.unwrap();

    let (ready, reason) = reporter.check_readiness().await;
    assert!(!ready);
    assert!(reason.contains("'late'"), "{reason}");
    assert_eq!(late.calls(), 1, "the next probe ran the new checker");
}

#[tokio::test]
async fn startup_completing_after_shutdown_began_stays_not_serving() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter.begin_shutdown(Some(Duration::ZERO)).await;

    reporter.mark_startup_complete(None).await;

    let statuses = reporter.get_all_service_statuses().await;
    assert_eq!(statuses.len(), 4);
    assert!(statuses.values().all(|s| *s == NOT_SERVING), "{statuses:?}");
    let snapshot = reporter.subscribe().borrow().clone();
    assert!(snapshot.shutting_down);
    assert_eq!(snapshot.overall, NOT_SERVING);
    assert!(!reporter.get_state().await.startup_complete);
}

/// `set_core_services(SERVING)` that was waiting for the state lock when shutdown began must
/// not overwrite the shutdown's `NOT_SERVING`.
#[tokio::test]
async fn a_serving_update_racing_with_shutdown_is_skipped() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let reporter = Arc::new(reporter);
    let update = {
        // The update cannot take the state lock while this guard is held; shutdown begins
        // under the guard, before the update gets to look.
        let mut state = reporter.state.write().await;
        let reporter = Arc::clone(&reporter);
        let update = tokio::spawn(async move { reporter.set_core_services(SERVING).await });
        state.shutdown_in_progress = true;
        update
    };
    update.await.unwrap();

    assert!(
        reporter.get_all_service_statuses().await.is_empty(),
        "the SERVING update must be skipped"
    );
    let snapshot = reporter.subscribe().borrow().clone();
    assert_eq!(snapshot.overall, NOT_SERVING);
    assert!(snapshot.services.is_empty());
}

/// A dependency refresh that finishes after shutdown began cannot publish `SERVING` again.
#[tokio::test(start_paused = true)]
async fn a_refresh_finishing_after_shutdown_publishes_not_serving() {
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(config_with_interval(5));
    let reporter = Arc::new(reporter);
    let gate = Arc::new(Semaphore::new(1));
    let dependency = TestChecker::new(
        "db",
        true,
        Behavior::Gated(gate.clone(), Arc::new(AtomicBool::new(true))),
    );
    reporter
        .register_readiness_checker(dependency.clone())
        .await;
    reporter.mark_startup_complete(None).await;

    tokio::time::advance(Duration::from_secs(10)).await;
    let probe = {
        let reporter = Arc::clone(&reporter);
        tokio::spawn(async move { reporter.check_readiness().await })
    };
    dependency.next_call().await;
    dependency.next_call().await;
    reporter.begin_shutdown(Some(Duration::ZERO)).await;
    let mut status = reporter.subscribe();
    status.mark_unchanged();

    gate.add_permits(1);
    probe.await.unwrap();

    let snapshot = status.borrow().clone();
    assert!(snapshot.shutting_down);
    assert_eq!(snapshot.overall, NOT_SERVING);
    assert!(snapshot.services.values().all(|s| *s == NOT_SERVING));
}

#[tokio::test]
async fn shutdown_runs_the_hook_once_however_often_it_is_begun() {
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_calls = Arc::clone(&calls);
    let (reporter, _service) = PlexSpacesHealthReporter::with_config_and_shutdown_hook(
        HealthProbeConfig::default(),
        Some(Arc::new(move || {
            hook_calls.fetch_add(1, Ordering::SeqCst);
        })),
    );
    reporter.mark_startup_complete(None).await;

    reporter.begin_shutdown(Some(Duration::ZERO)).await;
    let entered = reporter.get_state().await.state_entered_at;
    reporter.begin_shutdown(Some(Duration::ZERO)).await;

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        reporter.get_state().await.state_entered_at,
        entered,
        "the first call set the state"
    );
}

/// A startup dependency that hangs holds neither the state lock nor the checker list.
#[tokio::test(start_paused = true)]
async fn a_hung_startup_checker_blocks_neither_state_updates_nor_registration() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let reporter = Arc::new(reporter);
    let hung = TestChecker::new("hung", true, Behavior::Hang);
    reporter.register_startup_checker(hung.clone()).await;
    let startup_check = {
        let reporter = Arc::clone(&reporter);
        tokio::spawn(async move { reporter.check_startup().await })
    };
    hung.next_call().await;
    let before = Instant::now();

    reporter
        .register_startup_checker(TestChecker::new("other", true, Behavior::Healthy))
        .await;
    let _request = begin_requests(&reporter, 1);
    assert!(!reporter.get_state().await.startup_complete);
    reporter.mark_startup_complete(None).await;

    assert_eq!(
        before.elapsed(),
        Duration::ZERO,
        "something waited for the hung checker"
    );
    let (complete, reason) = startup_check.await.unwrap();
    assert!(!complete);
    assert!(
        reason.starts_with("Critical startup dependency 'hung' unhealthy: Health check timeout"),
        "{reason}"
    );
    assert_eq!(before.elapsed(), Duration::from_secs(5));
}

const SERVING: ServingStatus = ServingStatus::ServingStatusServing;
const NOT_SERVING: ServingStatus = ServingStatus::ServingStatusNotServing;
const UNKNOWN: ServingStatus = ServingStatus::ServingStatusUnknown;

/// The statuses of `["", "liveness", "readiness", "startup"]`, in that order.
async fn probe_statuses(reporter: &PlexSpacesHealthReporter) -> [ServingStatus; 4] {
    [
        reporter.serving_status_of("").await,
        reporter.serving_status_of("liveness").await,
        reporter.serving_status_of("readiness").await,
        reporter.serving_status_of("startup").await,
    ]
}

#[tokio::test]
async fn the_probe_names_follow_startup() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    assert_eq!(
        probe_statuses(&reporter).await,
        [NOT_SERVING, SERVING, NOT_SERVING, NOT_SERVING],
        "alive, but neither ready nor started"
    );
    assert_eq!(reporter.serving_status_of("no.such.Service").await, UNKNOWN);

    reporter.mark_startup_complete(None).await;
    assert_eq!(probe_statuses(&reporter).await, [SERVING; 4]);
}

#[tokio::test(start_paused = true)]
async fn liveness_ignores_a_failing_dependency_that_fails_readiness() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter
        .register_readiness_checker(TestChecker::new("db", true, Behavior::Failing("down")))
        .await;
    reporter.mark_startup_complete(None).await;

    assert_eq!(
        probe_statuses(&reporter).await,
        [NOT_SERVING, SERVING, NOT_SERVING, SERVING],
        "a dependency outage must not restart the node"
    );
}

#[tokio::test]
async fn every_probe_name_is_not_serving_once_shutdown_began() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter.mark_startup_complete(None).await;
    reporter.begin_shutdown(Some(Duration::ZERO)).await;

    assert_eq!(probe_statuses(&reporter).await, [NOT_SERVING; 4]);
    let snapshot = reporter.subscribe().borrow().clone();
    for name in ["", "liveness", "readiness", "startup"] {
        assert_eq!(snapshot.status_of(name), NOT_SERVING, "{name:?}");
    }
}

#[tokio::test]
async fn the_snapshot_reports_the_same_statuses_as_a_check() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let status = reporter.subscribe();
    let snapshot_statuses = || {
        let snapshot = status.borrow().clone();
        ["", "liveness", "readiness", "startup", "svc"].map(|name| snapshot.status_of(name))
    };
    assert_eq!(
        snapshot_statuses(),
        [NOT_SERVING, SERVING, NOT_SERVING, NOT_SERVING, UNKNOWN]
    );

    reporter.set_service_status("svc", NOT_SERVING).await;
    reporter.mark_startup_complete(None).await;
    assert_eq!(
        snapshot_statuses(),
        [SERVING, SERVING, SERVING, SERVING, NOT_SERVING]
    );
}

#[tokio::test]
async fn a_check_counts_the_probe_it_asks_for() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (reporter, _service) = PlexSpacesHealthReporter::new();

    reporter.serving_status_of("liveness").await;
    assert_eq!(probe_counts(&snapshotter, "probe"), (1, 0));
    reporter.serving_status_of("readiness").await;
    assert_eq!(probe_counts(&snapshotter, "probe"), (1, 1));
    reporter.serving_status_of("startup").await;
    reporter.serving_status_of("some.Service").await;
    assert_eq!(
        probe_counts(&snapshotter, "probe"),
        (1, 1),
        "nothing counts these"
    );
    reporter.serving_status_of("").await;
    assert_eq!(probe_counts(&snapshotter, "probe"), (2, 2));
    assert_eq!(probe_counts(&snapshotter, "background"), (0, 0));
}

#[tokio::test]
async fn check_counts_as_a_probe_not_as_a_background_run() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (reporter, _service) = PlexSpacesHealthReporter::new();

    reporter.overall_serving_status().await;

    assert_eq!(probe_counts(&snapshotter, "probe"), (1, 1));
    assert_eq!(probe_counts(&snapshotter, "background"), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn entering_shutdown_flips_the_status_without_waiting_for_requests() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    reporter.mark_startup_complete(None).await;
    let _request = reporter.in_flight_requests().begin();
    let started = Instant::now();

    reporter.enter_shutdown().await;
    reporter.enter_shutdown().await;

    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "no drain wait, however many calls"
    );
    assert!(reporter.is_shutting_down().await);
    assert_eq!(
        reporter.overall_serving_status().await,
        ServingStatus::ServingStatusNotServing
    );
}

#[tokio::test(start_paused = true)]
async fn the_drain_waits_for_counted_requests_and_ends_when_the_last_one_does() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let requests = reporter.in_flight_requests();
    let (first, second) = (requests.begin(), requests.begin());
    reporter.enter_shutdown().await;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        drop(first);
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(second);
    });

    let (remaining, waited, completed) = reporter.drain_requests(Duration::from_secs(60)).await;

    assert_eq!((remaining, completed), (0, true));
    assert_eq!(
        waited,
        Duration::from_secs(5),
        "returned when the last request finished"
    );
}

#[tokio::test(start_paused = true)]
async fn a_request_that_never_ends_holds_the_drain_to_its_timeout() {
    let (reporter, _service) = PlexSpacesHealthReporter::new();
    let _stuck = reporter.in_flight_requests().begin();

    let (remaining, waited, completed) = reporter.drain_requests(Duration::from_secs(7)).await;

    assert_eq!(
        (remaining, waited, completed),
        (1, Duration::from_secs(7), false)
    );
}

#[tokio::test]
async fn counted_requests_feed_the_queue_depth_readiness_input() {
    let (reporter, _service) = PlexSpacesHealthReporter::with_config(HealthProbeConfig {
        queue_depth_threshold: 2,
        ..Default::default()
    });
    reporter.mark_startup_complete(None).await;
    let requests = reporter.in_flight_requests();

    let held: Vec<_> = (0..3).map(|_| requests.begin()).collect();
    let readiness = reporter.get_readiness().await;
    assert_eq!(
        (readiness.total_queue_depth, readiness.queue_depth_ok),
        (3, false)
    );
    assert_eq!(reporter.get_state().await.in_flight_requests, 3);
    assert!(!reporter.is_ready().await, "over the threshold");

    drop(held);
    let readiness = reporter.get_readiness().await;
    assert_eq!(
        (readiness.total_queue_depth, readiness.queue_depth_ok),
        (0, true)
    );
    assert!(reporter.is_ready().await);
}
