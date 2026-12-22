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

//! The time budget of `Node::shutdown`: per-application limits against the grace period, the
//! global bound, the stage order and the single run.
//!
//! The nodes have no services, so nothing in a shutdown waits on I/O and the paused clock moves
//! only for the timers the shutdown itself sets: every elapsed time asserted here is exact.

use super::support::*;
use async_trait::async_trait;
use plexspaces_application::{Application, ApplicationError, ApplicationNode};
use plexspaces_proto::application::v1::ApplicationSpec;
use plexspaces_proto::node::v1::{ReleaseSpec, ShutdownConfig};
use plexspaces_proto::v1::application::{ApplicationState, HealthStatus};
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

const TENANT: &str = "test-tenant";

const fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

fn ctx(name: &str) -> RequestContext {
    RequestContext::new_without_auth(TENANT.to_string(), name.to_string())
}

/// How an application's `stop` behaves.
#[derive(Clone, Copy)]
enum Stop {
    /// Returns at once.
    Quick,
    /// Ignores its limit and never finishes: the manager force-stops it at its limit.
    Hangs,
    /// Fails at once.
    Fails,
}

/// Records the order in which stops start, so a test sees which applications were reached.
type StopLog = Arc<Mutex<Vec<String>>>;

struct TestApp {
    name: String,
    stop: Stop,
    log: StopLog,
    dependencies: Vec<String>,
    /// The stop limit the application declares at registration.
    shutdown_timeout: Option<prost_types::Duration>,
}

#[async_trait]
impl Application for TestApp {
    fn name(&self) -> &str {
        &self.name
    }

    fn settings(&self) -> plexspaces_application::ApplicationSettings<'_> {
        plexspaces_application::ApplicationSettings {
            dependencies: &self.dependencies,
            start_timeout: None,
            shutdown_timeout: self.shutdown_timeout.as_ref(),
            restart_policy: None,
        }
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }

    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        self.log.lock().unwrap().push(self.name.clone());
        match self.stop {
            Stop::Quick => Ok(()),
            Stop::Hangs => std::future::pending().await,
            Stop::Fails => Err(ApplicationError::ShutdownFailed("refused".to_string())),
        }
    }

    async fn health_check(&self) -> HealthStatus {
        HealthStatus::HealthStatusHealthy
    }
}

/// An application of the release: its behaviour and its own limit in seconds (`None` = unset).
struct Listed {
    name: &'static str,
    stop: Stop,
    own_limit: Option<i64>,
}

fn listed(name: &'static str, stop: Stop, own_limit: Option<i64>) -> Listed {
    Listed {
        name,
        stop,
        own_limit,
    }
}

fn limits(global: u64, grace: u64, drain: u64) -> ShutdownConfig {
    ShutdownConfig {
        global_timeout_seconds: global,
        grace_period_seconds: grace,
        grpc_drain_timeout_seconds: drain,
    }
}

/// A started node whose release lists `apps` in that order (so they stop in reverse). The tests
/// run on a paused clock.
async fn node_running(apps: &[Listed], shutdown: Option<ShutdownConfig>) -> (Arc<Node>, StopLog) {
    let node = Arc::new(Node::new(
        NodeId::new("shutdown-node"),
        crate::node::default_node_config(),
    ));
    let log = StopLog::default();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn ApplicationNode>)
        .await;
    for app in apps {
        let instance = Box::new(TestApp {
            name: app.name.to_string(),
            stop: app.stop,
            log: log.clone(),
            dependencies: Vec::new(),
            shutdown_timeout: app
                .own_limit
                .map(|seconds| prost_types::Duration { seconds, nanos: 0 }),
        });
        node.application_manager()
            .register(&ctx(app.name), instance)
            .await
            .unwrap();
        node.application_manager()
            .start(&ctx(app.name), app.name)
            .await
            .unwrap();
    }
    // The release lists the applications but states no limits: they come from what each
    // application declared at registration.
    node.set_release_spec(ReleaseSpec {
        applications: apps
            .iter()
            .map(|app| ApplicationSpec {
                name: app.name.to_string(),
                tenant_id: TENANT.to_string(),
                enabled: true,
                ..Default::default()
            })
            .collect(),
        shutdown,
        ..Default::default()
    })
    .await;
    (node, log)
}

async fn state(node: &Node, name: &str) -> Option<ApplicationState> {
    node.application_manager().get_state(&ctx(name), name).await
}

/// How long a shutdown with the release's limits takes, and its error text (empty when it succeeds).
async fn timed_shutdown(node: &Node) -> (Duration, String) {
    let started = Instant::now();
    let result = node.shutdown_with_configured_limits().await;
    (
        started.elapsed(),
        result.err().map(|e| e.to_string()).unwrap_or_default(),
    )
}

#[tokio::test(start_paused = true)]
async fn a_hung_application_is_abandoned_at_its_own_limit_and_the_next_one_still_stops() {
    // Stop order: tail, hung, head.
    let (node, log) = node_running(
        &[
            listed("head", Stop::Quick, None),
            listed("hung", Stop::Hangs, Some(5)),
            listed("tail", Stop::Quick, None),
        ],
        Some(limits(30, 25, 10)),
    )
    .await;

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(
        elapsed,
        secs(5),
        "own limit 5 s is shorter than the 25 s grace"
    );
    assert!(
        error.contains("hung") && !error.contains("head") && !error.contains("tail"),
        "{error}"
    );
    assert_eq!(
        state(&node, "hung").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
    assert_eq!(
        state(&node, "head").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
    assert_eq!(
        state(&node, "tail").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
    assert_eq!(*log.lock().unwrap(), ["tail", "hung", "head"]);
}

#[tokio::test(start_paused = true)]
async fn an_application_the_release_does_not_list_is_stopped_at_the_limit_it_declared() {
    let (node, log) = node_running(&[], Some(limits(30, 25, 10))).await;
    let deployed = Box::new(TestApp {
        name: "deployed".to_string(),
        stop: Stop::Hangs,
        log: log.clone(),
        dependencies: Vec::new(),
        shutdown_timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
    });
    node.application_manager()
        .register(&ctx("deployed"), deployed)
        .await
        .unwrap();
    node.application_manager()
        .start(&ctx("deployed"), "deployed")
        .await
        .unwrap();

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(elapsed, secs(5), "its own 5 s, not the 25 s grace period");
    assert!(error.contains("deployed"), "{error}");
    assert_eq!(*log.lock().unwrap(), ["deployed"]);
}

#[tokio::test(start_paused = true)]
async fn applications_reached_after_the_grace_period_are_not_stopped_and_are_listed() {
    // Stop order: slow-2, slow-1. Each may take 30 s, the grace period is 20 s.
    let (node, log) = node_running(
        &[
            listed("slow-1", Stop::Hangs, Some(30)),
            listed("slow-2", Stop::Hangs, Some(30)),
        ],
        Some(limits(30, 20, 10)),
    )
    .await;

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(
        elapsed,
        secs(20),
        "the first takes the whole grace period, the second is not tried"
    );
    assert!(
        error.contains("slow-2") && error.contains("slow-1"),
        "both are listed: {error}"
    );
    assert_eq!(
        *log.lock().unwrap(),
        ["slow-2"],
        "slow-1 was never asked to stop"
    );
    assert_eq!(
        state(&node, "slow-2").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
    assert_eq!(
        state(&node, "slow-1").await,
        Some(ApplicationState::ApplicationStateRunning),
        "not reached, so untouched"
    );
}

#[tokio::test(start_paused = true)]
async fn an_early_finisher_returns_its_time_to_the_next_application() {
    // Stop order: quick, hung. The quick one needs no time, so the hung one gets the full grace.
    let (node, _) = node_running(
        &[
            listed("hung", Stop::Hangs, None),
            listed("quick", Stop::Quick, None),
        ],
        Some(limits(30, 20, 10)),
    )
    .await;

    let (elapsed, _) = timed_shutdown(&node).await;

    assert_eq!(elapsed, secs(20));
    assert_eq!(
        state(&node, "quick").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[tokio::test(start_paused = true)]
async fn an_unset_or_zero_application_limit_uses_the_grace_period_and_a_larger_one_is_capped() {
    for own_limit in [None, Some(0), Some(60)] {
        let (node, _) = node_running(
            &[listed("hung", Stop::Hangs, own_limit)],
            Some(limits(30, 7, 5)),
        )
        .await;

        let (elapsed, error) = timed_shutdown(&node).await;

        assert_eq!(elapsed, secs(7), "own limit {own_limit:?}");
        assert!(error.contains("hung"), "{error}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_hung_application_is_cut_off_before_the_teardown_reserve_and_the_node_still_unregisters()
{
    // The in-flight request keeps the drain at its 10 s cap, so the applications start at 10 s
    // with 25 s of grace, but the stages before the teardown end 2 s before the 30 s bound.
    let (node, log) = node_running(
        &[
            listed("hung", Stop::Hangs, None),
            listed("quick-tail", Stop::Quick, None),
        ],
        Some(limits(30, 25, 10)),
    )
    .await;
    let registry = register_probe_registry(&node, Hang::Never).await;
    let reporter = node.create_health_reporter().await;
    let _request = reporter.in_flight_requests().begin();

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(
        elapsed,
        secs(28),
        "the applications end at global minus the reserve"
    );
    assert!(
        error.contains("hung"),
        "the unfinished application is named: {error}"
    );
    assert!(
        !error.contains("global timeout"),
        "the bound itself was not exceeded: {error}"
    );
    assert_eq!(*log.lock().unwrap(), ["quick-tail", "hung"]);
    assert_eq!(
        registry.unregistered(),
        ["shutdown-node"],
        "the teardown ran in the reserve"
    );
}

#[tokio::test(start_paused = true)]
async fn a_caller_timeout_shorter_than_the_grace_period_is_the_global_bound() {
    let (node, _) = node_running(
        &[listed("hung", Stop::Hangs, None)],
        Some(limits(30, 25, 10)),
    )
    .await;
    let registry = register_probe_registry(&node, Hang::Never).await;

    let started = Instant::now();
    let error = node.shutdown(secs(12)).await.unwrap_err().to_string();

    assert_eq!(
        started.elapsed(),
        secs(10),
        "grace is clamped to 12 s, minus the 2 s teardown reserve"
    );
    assert!(
        error.contains("hung") && !error.contains("global timeout"),
        "{error}"
    );
    assert_eq!(registry.unregistered(), ["shutdown-node"]);
}

#[tokio::test(start_paused = true)]
async fn a_request_that_never_completes_holds_the_drain_to_its_cap_and_shutdown_continues() {
    let (node, log) =
        node_running(&[listed("app", Stop::Quick, None)], Some(limits(30, 25, 4))).await;
    let reporter = node.create_health_reporter().await;
    let _stuck = (
        reporter.in_flight_requests().begin(),
        reporter.in_flight_requests().begin(),
    );

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(elapsed, secs(4));
    assert!(
        error.is_empty(),
        "stragglers at the drain cap are not a failure: {error}"
    );
    assert_eq!(
        *log.lock().unwrap(),
        ["app"],
        "the stages after the drain still ran"
    );
    assert_eq!(
        state(&node, "app").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[tokio::test(start_paused = true)]
async fn a_slow_request_is_waited_for_and_the_drain_ends_when_it_completes() {
    let (node, log) = node_running(
        &[listed("app", Stop::Quick, None)],
        Some(limits(30, 25, 10)),
    )
    .await;
    let reporter = node.create_health_reporter().await;
    let request = reporter.in_flight_requests().begin();
    let finish = tokio::spawn(async move {
        tokio::time::sleep(secs(3)).await;
        drop(request);
    });

    let (elapsed, error) = timed_shutdown(&node).await;
    finish.await.unwrap();

    assert_eq!((elapsed, error.as_str()), (secs(3), ""));
    assert_eq!(
        *log.lock().unwrap(),
        ["app"],
        "the application stopped after the request"
    );
}

#[tokio::test(start_paused = true)]
async fn a_drain_cannot_outlast_the_global_bound() {
    // The caller's 4 s clamps the 10 s drain cap, and 1 s of it is the teardown reserve: a stuck
    // request uses the 3 s before it, so the application is named as not stopped.
    let (node, log) = node_running(
        &[listed("app", Stop::Quick, None)],
        Some(limits(30, 25, 10)),
    )
    .await;
    let reporter = node.create_health_reporter().await;
    let _stuck = reporter.in_flight_requests().begin();

    let started = Instant::now();
    let error = node.shutdown(secs(4)).await.unwrap_err().to_string();

    assert_eq!(started.elapsed(), secs(3));
    assert!(
        error.contains("app: not stopped, the grace period ended"),
        "{error}"
    );
    assert!(log.lock().unwrap().is_empty(), "no application was stopped");
}

#[tokio::test(start_paused = true)]
async fn a_failing_stop_is_reported_without_waiting() {
    let (node, _) = node_running(
        &[
            listed("broken", Stop::Fails, None),
            listed("fine", Stop::Quick, None),
        ],
        None,
    )
    .await;

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(elapsed, Duration::ZERO);
    assert!(
        error.contains("broken") && error.contains("refused"),
        "{error}"
    );
    assert_eq!(
        state(&node, "fine").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

/// Registers and starts applications the release does not list, oldest first.
async fn start_unlisted(node: &Node, log: &StopLog, apps: &[(&str, Stop)]) {
    for (name, stop) in apps {
        let app = Box::new(TestApp {
            name: name.to_string(),
            stop: *stop,
            log: log.clone(),
            dependencies: Vec::new(),
            shutdown_timeout: None,
        });
        node.application_manager()
            .register(&ctx(name), app)
            .await
            .unwrap();
        node.application_manager()
            .start(&ctx(name), name)
            .await
            .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_unlisted_application_the_grace_period_ends_before_is_named_and_left_running() {
    let (node, log) = node_running(&[], Some(limits(30, 6, 5))).await;
    // Stop order: unlisted-2, unlisted-1. The first has no limit of its own, so it takes the grace.
    start_unlisted(
        &node,
        &log,
        &[("unlisted-1", Stop::Hangs), ("unlisted-2", Stop::Hangs)],
    )
    .await;

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(
        elapsed,
        secs(6),
        "two hung applications end at the grace period, not at twice it"
    );
    assert!(
        error.contains("unlisted-2"),
        "the one that hung is named: {error}"
    );
    assert!(
        error.contains("unlisted-1: not stopped"),
        "the one not reached is named: {error}"
    );
    assert_eq!(*log.lock().unwrap(), ["unlisted-2"]);
    assert_eq!(
        state(&node, "unlisted-2").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
    assert_eq!(
        state(&node, "unlisted-1").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test(start_paused = true)]
async fn listed_applications_stop_before_unlisted_ones_which_are_stopped_like_them() {
    let (node, log) = node_running(
        &[
            listed("listed-a", Stop::Quick, None),
            listed("listed-b", Stop::Fails, None),
        ],
        Some(limits(30, 25, 10)),
    )
    .await;
    start_unlisted(
        &node,
        &log,
        &[("unlisted-1", Stop::Quick), ("unlisted-2", Stop::Fails)],
    )
    .await;

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(elapsed, Duration::ZERO);
    assert_eq!(
        *log.lock().unwrap(),
        ["listed-b", "listed-a", "unlisted-2", "unlisted-1"],
        "the release in reverse, then the others newest first; a failure does not stop the pass"
    );
    assert!(
        error.contains("listed-b: ") && error.contains("unlisted-2: "),
        "{error}"
    );
    assert!(
        !error.contains("listed-a") && !error.contains("unlisted-1"),
        "{error}"
    );
    assert_eq!(
        state(&node, "unlisted-1").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

/// Registers `name` with the given dependencies; the caller starts it.
async fn register_dependent(node: &Node, log: &StopLog, name: &str, dependencies: &[&str]) {
    let app = Box::new(TestApp {
        name: name.to_string(),
        stop: Stop::Quick,
        log: log.clone(),
        dependencies: dependencies.iter().map(|d| d.to_string()).collect(),
        shutdown_timeout: None,
    });
    node.application_manager()
        .register(&ctx(name), app)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn dependents_stop_before_the_applications_they_depend_on_whatever_the_registration_order() {
    let (node, log) = node_running(&[], Some(limits(30, 25, 10))).await;
    // "web" is registered first and "db" last, so newest first would stop "db" under "web".
    register_dependent(&node, &log, "web", &["cache"]).await;
    register_dependent(&node, &log, "cache", &["db"]).await;
    register_dependent(&node, &log, "db", &[]).await;
    node.application_manager()
        .start(&ctx("web"), "web")
        .await
        .unwrap();

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(error, "");
    assert_eq!(elapsed, Duration::ZERO);
    assert_eq!(*log.lock().unwrap(), ["web", "cache", "db"]);
}

#[tokio::test(start_paused = true)]
async fn a_listed_dependency_is_stopped_after_its_unlisted_dependent() {
    let (node, log) =
        node_running(&[listed("db", Stop::Quick, None)], Some(limits(30, 25, 10))).await;
    register_dependent(&node, &log, "worker", &["db"]).await;
    node.application_manager()
        .start(&ctx("worker"), "worker")
        .await
        .unwrap();

    let (_, error) = timed_shutdown(&node).await;

    assert_eq!(error, "");
    assert_eq!(
        *log.lock().unwrap(),
        ["worker", "db"],
        "the unlisted dependent goes before the listed dependency"
    );
}

#[tokio::test(start_paused = true)]
async fn an_application_stopped_by_its_own_name_is_not_stopped_a_second_time_as_unlisted() {
    let (node, log) = node_running(
        &[listed("app", Stop::Quick, None)],
        Some(limits(30, 25, 10)),
    )
    .await;

    let (_, error) = timed_shutdown(&node).await;

    assert_eq!(error, "");
    assert_eq!(*log.lock().unwrap(), ["app"]);
}

/// Writes down, when it is asked to stop, what the earlier stages already did to the node.
struct ProbeApp {
    node: Arc<Node>,
    observed: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Application for ProbeApp {
    fn name(&self) -> &str {
        "probe"
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }

    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        let reporter = self
            .node
            .health_reporter
            .read()
            .await
            .clone()
            .expect("health reporter");
        let requested = format!(
            "shutdown requested: {}",
            self.node.is_shutdown_requested().await
        );
        let health = format!("health: {:?}", reporter.overall_serving_status().await);
        self.observed.lock().unwrap().extend([requested, health]);
        Ok(())
    }

    async fn health_check(&self) -> HealthStatus {
        HealthStatus::HealthStatusHealthy
    }
}

/// What an application sees of the node when its stop begins, after `shutdown` ran.
async fn observed_at_application_stop(
    shutdown: impl for<'a> FnOnce(
        &'a Node,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>,
) -> Vec<String> {
    let (node, _) = node_running(&[], Some(limits(30, 25, 10))).await;
    node.create_health_reporter().await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let probe = Box::new(ProbeApp {
        node: node.clone(),
        observed: observed.clone(),
    });
    node.application_manager()
        .register(&ctx("probe"), probe)
        .await
        .unwrap();
    node.application_manager()
        .start(&ctx("probe"), "probe")
        .await
        .unwrap();
    shutdown(&node).await;
    let observed = observed.lock().unwrap().clone();
    observed
}

#[tokio::test(start_paused = true)]
async fn a_programmatic_shutdown_and_a_signal_shutdown_stop_applications_after_the_same_earlier_stages(
) {
    let programmatic = observed_at_application_stop(|node| {
        Box::pin(async move { node.shutdown(secs(30)).await.unwrap() })
    })
    .await;
    let signalled = observed_at_application_stop(|node| {
        Box::pin(async move { node.shutdown_with_configured_limits().await.unwrap() })
    })
    .await;

    assert_eq!(
        programmatic,
        [
            "shutdown requested: true",
            "health: ServingStatusNotServing"
        ],
        "stages 0 and 1 are over when the applications stop"
    );
    assert_eq!(signalled, programmatic);
}

#[tokio::test(start_paused = true)]
async fn concurrent_shutdowns_run_the_sequence_once_and_share_its_result() {
    let (node, log) = node_running(
        &[
            listed("broken", Stop::Fails, None),
            listed("fine", Stop::Quick, None),
        ],
        None,
    )
    .await;

    let (first, second, third) = tokio::join!(
        node.shutdown(secs(30)),
        node.shutdown(secs(5)),
        node.shutdown_with_configured_limits()
    );

    let texts: Vec<String> = [first, second, third]
        .into_iter()
        .map(|result| result.unwrap_err().to_string())
        .collect();
    assert!(texts[0].contains("broken"), "{}", texts[0]);
    assert_eq!(texts[0], texts[1]);
    assert_eq!(texts[0], texts[2]);
    assert_eq!(
        log.lock().unwrap().len(),
        2,
        "each application was stopped once"
    );

    // A call after the shutdown finished gets the same result and runs nothing.
    let later = node.shutdown(secs(30)).await.unwrap_err().to_string();
    assert_eq!(later, texts[0]);
    assert_eq!(log.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn quiesce_stops_the_listener_once_health_is_not_serving_and_a_waiter_for_the_end_joins() {
    let (node, log) = node_running(&[listed("app", Stop::Quick, None)], None).await;
    let reporter = node.create_health_reporter().await;
    // What `Node::start` installs: the receiver stops the server's accepting.
    let (tx, listener_stop) = tokio::sync::oneshot::channel();
    *node.shutdown_tx.write().await = Some(tx);
    // What the serving node does when a signal or a programmatic call started the sequence.
    let waiter = tokio::spawn({
        let node = node.clone();
        async move { node.wait_until_shut_down().await }
    });

    let programmatic = node.shutdown(secs(30)).await;

    assert!(programmatic.is_ok() && waiter.await.unwrap().is_ok());
    listener_stop
        .await
        .expect("quiesce signals the listener stop");
    assert!(
        node.shutdown_tx.read().await.is_none(),
        "the stop signal is sent once"
    );
    assert_eq!(
        reporter.overall_serving_status().await,
        plexspaces_proto::system::v1::ServingStatus::ServingStatusNotServing
    );
    assert_eq!(
        log.lock().unwrap().len(),
        1,
        "one sequence: the application stopped once"
    );
}

#[tokio::test(start_paused = true)]
async fn cancelling_the_first_caller_neither_repeats_nor_cancels_the_sequence() {
    // Stop order: hung (own limit 5 s). The first caller gives up after 1 s, in the middle of it.
    let (node, log) = node_running(
        &[listed("hung", Stop::Hangs, Some(5))],
        Some(limits(30, 25, 10)),
    )
    .await;
    let started = Instant::now();

    let cancelled = tokio::time::timeout(secs(1), node.shutdown(secs(30))).await;
    let _elapsed: tokio::time::error::Elapsed =
        cancelled.expect_err("the first caller was cancelled mid-sequence");
    let second = node.shutdown(secs(30)).await.unwrap_err().to_string();

    assert_eq!(
        started.elapsed(),
        secs(5),
        "the sequence went on from where it was; it did not restart"
    );
    assert!(second.contains("hung"), "{second}");
    assert_eq!(
        *log.lock().unwrap(),
        ["hung"],
        "the application was asked to stop once"
    );
    let stored = node.shutdown_result().expect("finished").unwrap_err();
    assert!(second.ends_with(&stored), "{second} / {stored}");
}

#[tokio::test(start_paused = true)]
async fn a_panic_in_the_sequence_is_an_error_for_every_caller() {
    let (node, _) = node_running(&[listed("app", Stop::Quick, None)], None).await;
    register_probe_registry(&node, Hang::Panics).await;

    let (first, second) = tokio::join!(node.shutdown(secs(30)), node.shutdown(secs(30)));

    for result in [first, second] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("The shutdown task failed"), "{error}");
    }
    assert!(
        matches!(node.shutdown_result(), Some(Err(text)) if text.contains("The shutdown task failed"))
    );
}

#[tokio::test(start_paused = true)]
async fn the_configured_shutdown_timeout_is_the_normalized_global_bound() {
    for (config, expected) in [
        (Some(limits(60, 40, 5)), secs(60)),
        (Some(ShutdownConfig::default()), secs(30)),
        (None, secs(30)),
        (Some(limits(10, 20, 5)), secs(30)),
    ] {
        let (node, _) = node_running(&[], config).await;
        assert_eq!(node.configured_shutdown_timeout().await, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn the_configured_shutdown_grace_is_the_normalized_grace_period() {
    for (config, expected) in [
        (Some(limits(60, 40, 5)), secs(40)),
        (Some(ShutdownConfig::default()), secs(25)),
        (None, secs(25)),
        (Some(limits(10, 20, 5)), secs(25)),
    ] {
        let (node, _) = node_running(&[], config).await;
        assert_eq!(node.configured_shutdown_grace().await, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn the_shutdown_result_is_known_only_once_the_shutdown_finished() {
    let (node, _) = node_running(&[listed("broken", Stop::Fails, None)], None).await;
    assert_eq!(node.shutdown_result(), None, "not started");

    let (_, error) = timed_shutdown(&node).await;

    let result = node.shutdown_result().expect("finished").unwrap_err();
    assert!(
        result.contains("broken") && error.ends_with(&result),
        "{result} / {error}"
    );

    let (clean, _) = node_running(&[listed("fine", Stop::Quick, None)], None).await;
    clean.shutdown(secs(30)).await.unwrap();
    assert_eq!(clean.shutdown_result(), Some(Ok(())));
}

/// How the node registry of a test misbehaves.
#[derive(Clone, Copy)]
enum Hang {
    /// It answers at once.
    Never,
    /// `list_nodes` never returns (the `prepare` stage reads the registry).
    ListNodes,
    /// `unregister_node` never returns (the `teardown` stage).
    Unregister,
    /// `list_nodes` panics, which ends the shutdown task abnormally.
    Panics,
}

/// A node registry that records the unregistrations it was asked for.
struct ProbeRegistry {
    hang: Hang,
    unregistered: Mutex<Vec<String>>,
}

impl ProbeRegistry {
    fn unregistered(&self) -> Vec<String> {
        self.unregistered.lock().unwrap().clone()
    }
}

type RegistryError = Box<dyn std::error::Error + Send + Sync>;

#[async_trait]
impl plexspaces_actor::NodeRegistryTrait for ProbeRegistry {
    async fn lookup_node(
        &self,
        _ctx: &RequestContext,
        _node_id: &str,
    ) -> Result<Option<plexspaces_proto::node::v1::NodeRegistration>, RegistryError> {
        Ok(None)
    }

    async fn register_node(
        &self,
        _ctx: &RequestContext,
        _registration: plexspaces_proto::node::v1::NodeRegistration,
    ) -> Result<(), RegistryError> {
        Ok(())
    }

    async fn unregister_node(
        &self,
        _ctx: &RequestContext,
        node_id: &str,
    ) -> Result<(), RegistryError> {
        if matches!(self.hang, Hang::Unregister) {
            std::future::pending::<()>().await;
        }
        self.unregistered.lock().unwrap().push(node_id.to_string());
        Ok(())
    }

    async fn list_nodes(
        &self,
        _ctx: &RequestContext,
        _cluster: Option<&str>,
        _page_size: u32,
        _page_token: &str,
    ) -> Result<(Vec<plexspaces_proto::node::v1::NodeRegistration>, String), RegistryError> {
        match self.hang {
            Hang::ListNodes => std::future::pending::<()>().await,
            Hang::Panics => panic!("the registry failed"),
            Hang::Never | Hang::Unregister => {}
        }
        Ok((Vec::new(), String::new()))
    }

    async fn send_heartbeat(
        &self,
        _ctx: &RequestContext,
        _node_id: &str,
        _capacity: Option<plexspaces_proto::node::v1::NodeCapacity>,
    ) -> Result<(), RegistryError> {
        Ok(())
    }

    async fn kickoff_seed_reconcile_ping(
        &self,
        _node_id: String,
        _node_address: String,
    ) -> Result<(), RegistryError> {
        Ok(())
    }

    fn start_gossip_protocol(&self) {}

    async fn stop_gossip_protocol(&self) {}

    fn is_gossip_running(&self) -> bool {
        false
    }

    async fn cache_stats(&self) -> (usize, usize, Duration) {
        (0, 0, Duration::ZERO)
    }
}

/// Gives the node the registry its shutdown unregisters from.
async fn register_probe_registry(node: &Node, hang: Hang) -> Arc<ProbeRegistry> {
    let registry = Arc::new(ProbeRegistry {
        hang,
        unregistered: Mutex::new(Vec::new()),
    });
    node.service_locator()
        .register_node_registry(registry.clone())
        .await;
    registry
}

#[tokio::test(start_paused = true)]
async fn a_completed_shutdown_unregisters_this_node_as_its_last_stage() {
    let (node, _) = node_running(&[listed("app", Stop::Quick, None)], None).await;
    let registry = register_probe_registry(&node, Hang::Never).await;

    node.shutdown(secs(30)).await.unwrap();

    assert_eq!(
        registry.unregistered(),
        ["shutdown-node"],
        "this node and no other"
    );
}

#[tokio::test(start_paused = true)]
async fn a_prepare_stage_that_hangs_abandons_the_sequence_at_the_global_bound() {
    let (node, log) = node_running(
        &[listed("app", Stop::Quick, None)],
        Some(limits(30, 25, 10)),
    )
    .await;
    let registry = register_probe_registry(&node, Hang::ListNodes).await;

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(
        elapsed,
        secs(30),
        "no reserve applies to a stage that cannot be cut short"
    );
    assert!(
        error.contains("global timeout of 30s") && error.contains("stage 'prepare'"),
        "{error}"
    );
    assert!(log.lock().unwrap().is_empty(), "no application was stopped");
    assert!(
        registry.unregistered().is_empty(),
        "the node stays registered"
    );
}

#[tokio::test(start_paused = true)]
async fn a_quiesce_stage_that_hangs_abandons_the_sequence_at_the_global_bound() {
    let (node, log) = node_running(
        &[listed("app", Stop::Quick, None)],
        Some(limits(30, 25, 10)),
    )
    .await;
    let registry = register_probe_registry(&node, Hang::Never).await;
    node.create_health_reporter().await;
    // Quiesce reads the reporter first; a held write lock stands for any step that never returns.
    let _blocked = node.health_reporter.write().await;

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(elapsed, secs(30));
    assert!(
        error.contains("global timeout of 30s") && error.contains("stage 'quiesce'"),
        "{error}"
    );
    assert!(log.lock().unwrap().is_empty(), "no application was stopped");
    assert!(registry.unregistered().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_teardown_stage_that_hangs_abandons_the_sequence_at_the_global_bound() {
    let (node, log) = node_running(
        &[listed("app", Stop::Quick, None)],
        Some(limits(30, 25, 10)),
    )
    .await;
    let registry = register_probe_registry(&node, Hang::Unregister).await;

    let (elapsed, error) = timed_shutdown(&node).await;

    assert_eq!(
        elapsed,
        secs(30),
        "the teardown may use the reserve and nothing past it"
    );
    assert!(
        error.contains("global timeout of 30s") && error.contains("stage 'teardown'"),
        "{error}"
    );
    assert_eq!(
        *log.lock().unwrap(),
        ["app"],
        "the applications had stopped"
    );
    assert!(registry.unregistered().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_zero_caller_bound_is_a_zero_bound_not_the_default() {
    let (node, log) = node_running(
        &[listed("hung", Stop::Hangs, None)],
        Some(limits(30, 25, 10)),
    )
    .await;

    let started = Instant::now();
    let error = node.shutdown(Duration::ZERO).await.unwrap_err().to_string();

    assert_eq!(started.elapsed(), Duration::ZERO);
    assert!(
        error.contains("global timeout of 0s") && error.contains("[hung]"),
        "{error}"
    );
    assert!(
        log.lock().unwrap().is_empty(),
        "no application was asked to stop"
    );
}

/// Not a `#[tokio::test]`: the metrics helpers drive the scenario on their own current-thread
/// runtime, where the recorder is installed.
#[test]
fn the_shutdown_metrics_use_the_closed_stage_and_result_labels() {
    use plexspaces_actor::test_metrics::{
        counter_sum, counter_totals_async, keys, series_label_keys_async,
    };

    let run = || async {
        tokio::time::pause();
        let (node, _) =
            node_running(&[listed("hung", Stop::Hangs, None)], Some(limits(30, 7, 5))).await;
        let _ = node.shutdown_with_configured_limits().await;
        // A zero bound leaves no time for any stage: the global bound passes in `applications`.
        let (node, _) = node_running(
            &[listed("hung", Stop::Hangs, None)],
            Some(limits(30, 25, 5)),
        )
        .await;
        let _ = node.shutdown(Duration::ZERO).await;
    };

    let series = series_label_keys_async(run());
    assert_eq!(
        series["plexspaces_node_shutdown_stage_duration_seconds"],
        vec![keys(&["stage"])]
    );
    assert_eq!(
        series["plexspaces_node_shutdown_stage_timeouts_total"],
        vec![keys(&["stage"])]
    );
    assert_eq!(
        series["plexspaces_node_shutdown_total"],
        vec![keys(&["result"])]
    );

    let totals = counter_totals_async(run());
    assert_eq!(
        counter_sum(
            &totals,
            "plexspaces_node_shutdown_total",
            "result",
            "completed"
        ),
        1
    );
    assert_eq!(
        counter_sum(
            &totals,
            "plexspaces_node_shutdown_total",
            "result",
            "forced"
        ),
        1
    );
    assert_eq!(
        counter_sum(
            &totals,
            "plexspaces_node_shutdown_stage_timeouts_total",
            "stage",
            "applications"
        ),
        2,
        "the first run used the whole application budget, the second had none"
    );
}

/// Same runtime note as above.
#[test]
fn only_a_drain_that_reaches_its_cap_counts_as_a_drain_timeout() {
    use plexspaces_actor::test_metrics::{counter_sum, counter_totals_async};

    let run = |stuck: bool| async move {
        tokio::time::pause();
        let (node, _) = node_running(&[], Some(limits(30, 25, 4))).await;
        let reporter = node.create_health_reporter().await;
        let _request = stuck.then(|| reporter.in_flight_requests().begin());
        let _ = node.shutdown_with_configured_limits().await;
    };
    let drain_timeouts = |totals| {
        counter_sum(
            &totals,
            "plexspaces_node_shutdown_stage_timeouts_total",
            "stage",
            "drain",
        )
    };

    assert_eq!(drain_timeouts(counter_totals_async(run(true))), 1);
    assert_eq!(drain_timeouts(counter_totals_async(run(false))), 0);
}

/// An application that records who owned a workflow execution at the moment it was asked to stop.
struct OwnerProbe {
    storage: Arc<dyn plexspaces_workflow::WorkflowStorage>,
    scope: RequestContext,
    execution_id: Arc<Mutex<String>>,
    owner_when_stopped: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl Application for OwnerProbe {
    fn name(&self) -> &str {
        "owner-probe"
    }

    fn settings(&self) -> plexspaces_application::ApplicationSettings<'_> {
        plexspaces_application::ApplicationSettings {
            dependencies: &[],
            start_timeout: None,
            shutdown_timeout: None,
            restart_policy: None,
        }
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }

    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        let id = self.execution_id.lock().unwrap().clone();
        let owner = self
            .storage
            .get_execution(&self.scope, &id)
            .await
            .map(|e| e.node_id);
        *self.owner_when_stopped.lock().unwrap() = owner.ok();
        Ok(())
    }

    async fn health_check(&self) -> HealthStatus {
        HealthStatus::HealthStatusHealthy
    }
}

/// Saves a workflow whose only step waits an hour and starts an execution of it through `runner`
/// in `scope`: a run that stays live until it is stopped.
async fn start_parked_run(
    runner: &plexspaces_workflow::WorkflowRunner,
    scope: &RequestContext,
) -> String {
    use plexspaces_workflow::{make_step, make_workflow_definition, StepType};
    let step = make_step(
        "wait",
        "Wait",
        StepType::StepTypeWait,
        serde_json::json!({"duration_ms": 3_600_000}),
        None,
        None,
        None,
    )
    .unwrap();
    runner
        .storage()
        .save_definition(
            scope,
            &make_workflow_definition("parked", "Parked", "1.0", vec![step]),
        )
        .await
        .unwrap();
    runner
        .start(
            scope,
            "parked",
            "1.0",
            serde_json::json!({}),
            Default::default(),
        )
        .await
        .unwrap()
}

/// A bad `workflow_runner` block refuses the start of a node that has NO workflow storage: the
/// block is validated before the storage is opened.
#[tokio::test]
async fn a_bad_workflow_runner_block_refuses_the_start_without_workflow_storage() {
    use plexspaces_proto::node::v1::{RuntimeConfig, WorkflowRunnerConfig};
    use plexspaces_proto::storage::v1::{SharedDbConfig, StorageProvider, StorageProviderConfig};

    // Redis is not a workflow storage provider, so the workflow storage cannot open (the node
    // would otherwise serve without workflows)
    let spec = ReleaseSpec {
        name: "test".to_string(),
        version: "0.0.0".to_string(),
        runtime: Some(RuntimeConfig {
            db: Some(SharedDbConfig {
                connection_string: "sqlite::memory:".to_string(),
                pool_size: 1,
                auto_migrate: true,
                ..Default::default()
            }),
            workflow_provider: Some(StorageProviderConfig {
                provider: StorageProvider::StorageProviderRedis as i32,
                config: None,
            }),
            workflow_runner: Some(WorkflowRunnerConfig {
                stale_threshold_seconds: 10,
                heartbeat_interval_seconds: 10,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let node = Arc::new(
        crate::NodeBuilder::new("bad-runner-node")
            .with_release_spec(spec)
            .with_auth_disabled()
            .with_listen_addr("127.0.0.1:0")
            .build()
            .await,
    );

    let started = node.start().await;

    let error =
        started.expect_err("a heartbeat equal to the stale threshold must refuse the start");
    assert!(
        error.to_string().contains("Workflow runner configuration"),
        "{error}"
    );
}

/// Real time (the node's storage setup does not run under paused time).
#[tokio::test]
async fn the_node_starts_its_workflow_runner_and_releases_it_first_in_the_applications_stage() {
    use plexspaces_test_utils::wait::{wait_for, HANG_GUARD};
    use plexspaces_workflow::{ExecutionStatus, RunnerError, WorkflowExecutionExt};

    let node = Arc::new(
        crate::NodeBuilder::new("workflow-runner-node")
            .with_in_memory_backends()
            .with_auth_disabled()
            .with_listen_addr("127.0.0.1:0")
            .build()
            .await,
    );
    assert!(
        node.workflow_runner().is_none(),
        "no runner before the node starts"
    );
    let serving = tokio::spawn({
        let node = node.clone();
        async move { node.start().await }
    });

    // The shared database opened at start, so the runner exists and its scan runs
    let runner = wait_for(HANG_GUARD, || async { node.workflow_runner() })
        .await
        .expect("start never created the workflow runner");
    assert!(runner.health().supervisor_running);
    assert_eq!(runner.node_id(), "workflow-runner-node");

    // A run parked on a one hour wait, owned by this node
    let scope = RequestContext::new_without_auth("tenant-w".into(), "ns-w".into());
    let id = start_parked_run(&runner, &scope).await;
    assert_eq!(
        runner
            .storage()
            .get_execution(&scope, &id)
            .await
            .unwrap()
            .node_id,
        "workflow-runner-node"
    );

    let owner_when_stopped = Arc::new(Mutex::new(None));
    let probe = OwnerProbe {
        storage: runner.storage().clone(),
        scope: scope.clone(),
        execution_id: Arc::new(Mutex::new(id.clone())),
        owner_when_stopped: owner_when_stopped.clone(),
    };
    let app_scope = ctx("owner-probe");
    node.application_manager()
        .register(&app_scope, Box::new(probe))
        .await
        .unwrap();
    node.application_manager()
        .start(&app_scope, "owner-probe")
        .await
        .unwrap();

    node.shutdown(Duration::from_secs(10)).await.unwrap();

    // The runner was stopped and released BEFORE the application was asked to stop
    assert_eq!(*owner_when_stopped.lock().unwrap(), Some(String::new()));
    let stored = runner.storage().get_execution(&scope, &id).await.unwrap();
    assert_eq!(
        stored.execution_status(),
        ExecutionStatus::ExecutionStatusRunning
    );
    assert_eq!(
        stored.node_id, "",
        "released, so a peer can take it over at once"
    );
    assert_eq!(runner.live_runs(), 0);
    assert!(node.workflow_runner().is_none());
    let refused = runner
        .start(
            &scope,
            "parked",
            "1.0",
            serde_json::json!({}),
            Default::default(),
        )
        .await;
    assert!(
        matches!(refused, Err(RunnerError::ShuttingDown)),
        "{refused:?}"
    );
    serving.abort();
}
