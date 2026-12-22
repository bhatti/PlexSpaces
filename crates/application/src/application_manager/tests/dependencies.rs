// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Dependency-ordered start and stop through the manager: ordering, validation before anything
//! starts, rollback, cascade, and the per-tenant resolution of dependency names.

use super::support::*;
use crate::application_manager::{
    ApplicationManagerImpl, NotAttempted, StartOutcome, DEFAULT_START_TIMEOUT, MAX_START_TIMEOUT,
};
use crate::{Application, ApplicationError, ApplicationNode, ApplicationSettings, FailureCause};
use async_trait::async_trait;
use plexspaces_actor::ApplicationManager as ApplicationManagerTrait;
use plexspaces_proto::v1::application::ApplicationState;
use plexspaces_test_utils::wait::HANG_GUARD;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio::time::{timeout, Duration, Instant};

const STOP_LIMIT: Duration = Duration::from_secs(5);

type Events = Arc<Mutex<Vec<String>>>;

/// Lets a test hold an application inside `start` until it says so.
#[derive(Clone)]
struct Gate {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

/// How `start` or `stop` of a [`RecordingApp`] ends.
#[derive(Clone)]
enum Behaviour {
    Succeeds,
    Fails,
    Hangs,
    /// Signals `entered`, waits for `release`, then succeeds.
    Gated(Gate),
    /// Signals `entered`, waits for `release`, then fails.
    GatedFails(Gate),
    Panics,
}

impl Behaviour {
    async fn run(&self, failure: ApplicationError) -> Result<(), ApplicationError> {
        match self {
            Behaviour::Succeeds => Ok(()),
            Behaviour::Fails => Err(failure),
            Behaviour::Hangs => std::future::pending().await,
            Behaviour::Gated(gate) => {
                gate.entered.notify_one();
                gate.release.notified().await;
                Ok(())
            }
            Behaviour::GatedFails(gate) => {
                gate.entered.notify_one();
                gate.release.notified().await;
                Err(failure)
            }
            Behaviour::Panics => panic!("the application panicked"),
        }
    }
}

fn gate() -> Gate {
    Gate {
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    }
}

/// Records `start:<name>` and `stop:<name>` in the order the manager calls it.
struct RecordingApp {
    name: String,
    dependencies: Vec<String>,
    events: Events,
    start: Behaviour,
    stop: Behaviour,
    /// What `health_check` does; a gated one holds the application's lock.
    health: Behaviour,
    start_timeout: Option<prost_types::Duration>,
}

#[async_trait]
impl Application for RecordingApp {
    fn name(&self) -> &str {
        &self.name
    }

    fn version(&self) -> &str {
        "1.0.0"
    }

    fn settings(&self) -> ApplicationSettings<'_> {
        ApplicationSettings {
            dependencies: &self.dependencies,
            start_timeout: self.start_timeout.as_ref(),
            shutdown_timeout: None,
            restart_policy: None,
        }
    }

    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("start:{}", self.name));
        self.start
            .run(ApplicationError::StartupFailed(format!(
                "{} refused to start",
                self.name
            )))
            .await
    }

    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("stop:{}", self.name));
        self.stop
            .run(ApplicationError::ShutdownFailed(format!(
                "{} refused to stop",
                self.name
            )))
            .await
    }

    async fn health_check(&self) -> plexspaces_proto::v1::application::HealthStatus {
        let _ = self
            .health
            .run(ApplicationError::Other("unhealthy".to_string()))
            .await;
        plexspaces_proto::v1::application::HealthStatus::HealthStatusHealthy
    }
}

fn app(name: &str, dependencies: &[&str], events: &Events) -> RecordingApp {
    RecordingApp {
        name: name.to_string(),
        dependencies: dependencies.iter().map(|d| d.to_string()).collect(),
        events: events.clone(),
        start: Behaviour::Succeeds,
        stop: Behaviour::Succeeds,
        health: Behaviour::Succeeds,
        start_timeout: None,
    }
}

/// A manager with a node context and one shared event log.
struct Fixture {
    manager: ApplicationManagerImpl,
    events: Events,
}

async fn fixture() -> Fixture {
    Fixture {
        manager: manager_with_node().await,
        events: Events::default(),
    }
}

impl Fixture {
    /// Registers a healthy application of [`TENANT`].
    async fn add(&self, name: &str, dependencies: &[&str]) {
        self.add_app(app(name, dependencies, &self.events)).await;
    }

    async fn add_app(&self, app: RecordingApp) {
        let ctx = app_ctx(&app.name);
        self.manager.register(&ctx, Box::new(app)).await.unwrap();
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    async fn state(&self, name: &str) -> Option<ApplicationState> {
        self.manager.get_state(&ctx(), name).await
    }

    async fn stop(&self, name: &str) -> Result<Vec<String>, ApplicationError> {
        self.manager.stop(&ctx(), name, STOP_LIMIT).await
    }

    /// Registers `a` -> `b` -> `c` (`a` depends on `b`), the opposite of dependency order being
    /// registration order.
    async fn add_chain(&self) {
        self.add("a", &["b"]).await;
        self.add("b", &["c"]).await;
        self.add("c", &[]).await;
    }
}

fn target(name: &str) -> (plexspaces_common::RequestContext, String) {
    (ctx(), name.to_string())
}

const RUNNING: Option<ApplicationState> = Some(ApplicationState::ApplicationStateRunning);
const CREATED: Option<ApplicationState> = Some(ApplicationState::ApplicationStateCreated);
const STOPPED: Option<ApplicationState> = Some(ApplicationState::ApplicationStateStopped);
const FAILED: Option<ApplicationState> = Some(ApplicationState::ApplicationStateFailed);

// ---------------------------------------------------------------- start order

#[tokio::test]
async fn starting_an_application_starts_its_dependency_chain_first() {
    let f = fixture().await;
    f.add_chain().await;

    f.manager.start(&ctx(), "a").await.unwrap();

    assert_eq!(f.events(), ["start:c", "start:b", "start:a"]);
    for name in ["a", "b", "c"] {
        assert_eq!(f.state(name).await, RUNNING, "{name}");
    }
}

#[tokio::test]
async fn several_dependencies_start_in_the_order_they_are_declared_before_the_dependent() {
    let f = fixture().await;
    f.add("a", &["c", "b"]).await;
    f.add("b", &[]).await;
    f.add("c", &[]).await;

    f.manager.start(&ctx(), "a").await.unwrap();

    assert_eq!(f.events(), ["start:c", "start:b", "start:a"]);
}

#[tokio::test]
async fn a_diamond_starts_the_shared_dependency_once_before_both_branches() {
    let f = fixture().await;
    f.add("d", &["b", "c"]).await;
    f.add("b", &["a"]).await;
    f.add("c", &["a"]).await;
    f.add("a", &[]).await;

    f.manager.start(&ctx(), "d").await.unwrap();

    assert_eq!(f.events(), ["start:a", "start:b", "start:c", "start:d"]);
}

#[tokio::test]
async fn a_dependency_that_is_already_running_is_not_started_again() {
    let f = fixture().await;
    f.add("a", &["b"]).await;
    f.add("b", &[]).await;
    f.manager.start(&ctx(), "b").await.unwrap();

    f.manager.start(&ctx(), "a").await.unwrap();

    assert_eq!(f.events(), ["start:b", "start:a"]);
}

#[tokio::test]
async fn an_application_without_dependencies_starts_alone() {
    let f = fixture().await;
    f.add("a", &[]).await;
    f.add("other", &[]).await;

    f.manager.start(&ctx(), "a").await.unwrap();

    assert_eq!(f.events(), ["start:a"]);
    assert_eq!(f.state("other").await, CREATED);
}

#[tokio::test]
async fn start_many_orders_the_targets_by_their_dependencies() {
    let f = fixture().await;
    f.add("web", &["db"]).await;
    f.add("db", &[]).await;

    f.manager
        .start_many(&[target("web"), target("db")])
        .await
        .unwrap();

    assert_eq!(f.events(), ["start:db", "start:web"]);
}

// ----------------------------------------------------------- start validation

#[tokio::test]
async fn a_missing_dependency_fails_the_start_naming_both_and_starts_nothing() {
    let f = fixture().await;
    f.add("a", &["ghost"]).await;

    let error = f.manager.start(&ctx(), "a").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::MissingDependency { application, dependency }
            if application == "a" && dependency == "ghost"),
        "{error:?}"
    );
    assert!(f.events().is_empty());
    assert_eq!(f.state("a").await, CREATED);
}

#[tokio::test]
async fn a_dependency_cycle_fails_the_start_naming_the_path_and_starts_nothing() {
    let f = fixture().await;
    f.add("a", &["b"]).await;
    f.add("b", &["c"]).await;
    f.add("c", &["b"]).await;

    let error = f.manager.start(&ctx(), "a").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::DependencyCycle(path) if path == &["b", "c", "b"]),
        "{error:?}"
    );
    assert!(f.events().is_empty());
    assert_eq!(f.state("a").await, CREATED);
}

#[tokio::test]
async fn an_application_that_depends_on_itself_is_a_cycle() {
    let f = fixture().await;
    f.add("a", &["a"]).await;

    let error = f.manager.start(&ctx(), "a").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::DependencyCycle(path) if path == &["a", "a"]),
        "{error:?}"
    );
}

/// Validation is per dependency group: a broken group is reported and not started, the healthy
/// group starts.
#[tokio::test]
async fn an_invalid_group_does_not_keep_a_healthy_group_from_starting() {
    let f = fixture().await;
    f.add("fine", &[]).await;
    f.add("broken", &["ghost"]).await;
    f.add("sibling", &["broken"]).await;

    let report = f
        .manager
        .start_many(&[target("broken"), target("fine"), target("sibling")])
        .await
        .unwrap();

    assert_eq!(f.events(), ["start:fine"]);
    assert_eq!(f.state("fine").await, RUNNING);
    assert_eq!(f.state("broken").await, CREATED);
    assert_eq!(f.state("sibling").await, CREATED);
    assert!(!report.is_success());
    assert_eq!(report.groups.len(), 2);
    let invalid = report.groups[0]
        .invalid
        .as_ref()
        .expect("the broken group is invalid");
    assert!(
        matches!(invalid, ApplicationError::MissingDependency { application, dependency }
            if application == "broken" && dependency == "ghost"),
        "{invalid:?}"
    );
    assert!(report.groups[0].apps.iter().all(|app| matches!(
        app.outcome,
        StartOutcome::NotAttempted(NotAttempted::InvalidGroup)
    )));
    assert!(matches!(
        report.groups[1].apps[0].outcome,
        StartOutcome::Started
    ));
}

#[tokio::test]
async fn a_dependency_cycle_in_one_group_is_reported_with_its_path_and_other_groups_start() {
    let f = fixture().await;
    f.add("a", &["b"]).await;
    f.add("b", &["a"]).await;
    f.add("ok", &[]).await;

    let report = f
        .manager
        .start_many(&[target("a"), target("ok")])
        .await
        .unwrap();

    let invalid = report.groups[0].invalid.as_ref().unwrap();
    assert!(
        matches!(invalid, ApplicationError::DependencyCycle(path) if path == &["a", "b", "a"]),
        "{invalid:?}"
    );
    assert_eq!(f.state("ok").await, RUNNING);
    assert_eq!(f.state("a").await, CREATED);
}

#[tokio::test]
async fn an_unknown_target_is_not_found() {
    let f = fixture().await;

    let report = f.manager.start_many(&[target("ghost")]).await.unwrap();

    let invalid = report.groups[0].invalid.as_ref().unwrap();
    assert!(
        matches!(invalid, ApplicationError::NotFound(name) if name == "ghost"),
        "{invalid:?}"
    );
    assert_eq!(
        report.groups[0].apps.len(),
        1,
        "the requested target is listed"
    );
}

/// A group that fails rolls back only itself: the group that started before it stays up, the
/// one after it still starts, and applications of the failed group's own are not touched.
#[tokio::test]
async fn a_failure_rolls_back_only_its_own_dependency_group() {
    let f = fixture().await;
    f.add("first", &[]).await;
    f.add("db", &[]).await;
    let mut api = app("api", &["db"], &f.events);
    api.start = Behaviour::Fails;
    f.add_app(api).await;
    f.add("last", &[]).await;

    let report = f
        .manager
        .start_many(&[target("first"), target("api"), target("last")])
        .await
        .unwrap();

    assert_eq!(f.state("first").await, RUNNING);
    assert_eq!(f.state("last").await, RUNNING);
    assert_eq!(
        f.state("db").await,
        STOPPED,
        "db was started for api's group and rolled back with it"
    );
    assert_eq!(f.state("api").await, FAILED);
    let outcomes: Vec<(&str, &str)> = report
        .apps()
        .map(|app| {
            let outcome = match &app.outcome {
                StartOutcome::Started => "started",
                StartOutcome::SkippedRunning => "skipped",
                StartOutcome::Failed(_) => "failed",
                StartOutcome::RolledBack => "rolled back",
                StartOutcome::RollbackFailed(_) => "rollback failed",
                StartOutcome::NotAttempted(_) => "not attempted",
            };
            (app.name.as_str(), outcome)
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            ("first", "started"),
            ("db", "rolled back"),
            ("api", "failed"),
            ("last", "started")
        ]
    );
}

#[tokio::test]
async fn the_rest_of_a_failed_group_is_not_attempted_and_names_the_failure() {
    let f = fixture().await;
    let mut b = app("b", &[], &f.events);
    b.start = Behaviour::Fails;
    f.add_app(b).await;
    f.add("a", &["b"]).await;

    let report = f.manager.start_many(&[target("a")]).await.unwrap();

    let a = report.apps().find(|app| app.name == "a").unwrap();
    assert!(
        matches!(&a.outcome, StartOutcome::NotAttempted(NotAttempted::GroupFailed { failed }) if failed == "b"),
        "{:?}",
        a.outcome
    );
    assert_eq!(f.events(), ["start:b", "stop:b"]);
}

#[tokio::test]
async fn groups_of_different_tenants_with_the_same_names_fail_and_start_independently() {
    let f = fixture().await;
    let failing = |tenant: &str| tenant_app_ctx(tenant, "web");
    let mut bad_web = app("web", &[], &f.events);
    bad_web.start = Behaviour::Fails;
    f.manager
        .register(&failing("tenant-bad"), Box::new(bad_web))
        .await
        .unwrap();
    f.manager
        .register(
            &failing("tenant-good"),
            Box::new(app("web", &[], &f.events)),
        )
        .await
        .unwrap();

    let report = f
        .manager
        .start_many(&[
            (failing("tenant-bad"), "web".to_string()),
            (failing("tenant-good"), "web".to_string()),
        ])
        .await
        .unwrap();

    assert_eq!(
        f.manager.get_state(&failing("tenant-good"), "web").await,
        RUNNING
    );
    assert_eq!(
        f.manager.get_state(&failing("tenant-bad"), "web").await,
        FAILED
    );
    assert_eq!(
        report.groups.len(),
        2,
        "applications of different tenants are never one group"
    );
}

// ------------------------------------------------------------ start rollback

#[tokio::test]
async fn a_failing_dependency_rolls_back_the_ones_started_before_it_and_names_it() {
    let f = fixture().await;
    f.add("a", &["b"]).await;
    let mut b = app("b", &["c"], &f.events);
    b.start = Behaviour::Fails;
    f.add_app(b).await;
    f.add("c", &[]).await;

    let error = f.manager.start(&ctx(), "a").await.unwrap_err();

    match &error {
        ApplicationError::StartAborted {
            application,
            cause,
            rolled_back,
            rollback_failed,
        } => {
            assert_eq!(application, "b");
            assert!(
                matches!(**cause, ApplicationError::StartupFailed(_)),
                "{cause:?}"
            );
            assert_eq!(rolled_back, &["c"]);
            assert!(rollback_failed.is_empty());
        }
        other => panic!("{other:?}"),
    }
    // "b" is stopped once more right after its failed start, so nothing it created leaks.
    assert_eq!(
        f.events(),
        ["start:c", "start:b", "stop:b", "stop:c"],
        "a is never called"
    );
    assert_eq!(f.state("c").await, STOPPED);
    assert_eq!(f.state("b").await, FAILED);
    assert_eq!(f.state("a").await, CREATED);
}

#[tokio::test]
async fn rollback_stops_the_applications_started_by_the_call_newest_first() {
    let f = fixture().await;
    f.add("x", &[]).await;
    f.add("y", &["x"]).await;
    let mut z = app("z", &["y"], &f.events);
    z.start = Behaviour::Fails;
    f.add_app(z).await;

    let error = f.manager.start(&ctx(), "z").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StartAborted { application, rolled_back, .. }
            if application == "z" && rolled_back == &["y", "x"]),
        "{error:?}"
    );
    assert_eq!(
        f.events(),
        ["start:x", "start:y", "start:z", "stop:z", "stop:y", "stop:x"]
    );
}

#[tokio::test]
async fn rollback_leaves_alone_what_was_running_before_the_call() {
    let f = fixture().await;
    f.add("base", &[]).await;
    let mut top = app("top", &["base"], &f.events);
    top.start = Behaviour::Fails;
    f.add_app(top).await;
    f.manager.start(&ctx(), "base").await.unwrap();

    let error = f.manager.start(&ctx(), "top").await.unwrap_err();

    // Only "top" was to start: its own error comes back and "base" keeps running.
    assert!(
        matches!(error, ApplicationError::StartupFailed(_)),
        "{error:?}"
    );
    assert_eq!(f.state("base").await, RUNNING);
    assert_eq!(f.events(), ["start:base", "start:top", "stop:top"]);
}

/// A stopped or failed application starts again: a stopped dependency is started as part of the
/// plan of its dependent, so a cascade-stopped dependent or an undeployed dependency comes back.
#[tokio::test]
async fn a_stopped_dependency_is_started_again_with_its_dependent() {
    let f = fixture().await;
    f.add("a", &["b"]).await;
    f.add("b", &[]).await;
    f.manager.start(&ctx(), "a").await.unwrap();
    assert_eq!(f.stop("b").await.unwrap(), ["a", "b"]);

    f.manager.start(&ctx(), "a").await.unwrap();

    assert_eq!(f.state("a").await, RUNNING);
    assert_eq!(f.state("b").await, RUNNING);
    assert_eq!(
        f.events(),
        ["start:b", "start:a", "stop:a", "stop:b", "start:b", "start:a"]
    );
}

/// Every state a start may begin from, and the ones it may not.
#[tokio::test]
async fn a_start_begins_from_created_stopped_or_failed_and_is_refused_from_running() {
    for from in ["created", "stopped", "failed", "running"] {
        let f = fixture().await;
        let mut only = app("only", &[], &f.events);
        if from == "failed" {
            only.start = Behaviour::Fails;
        }
        f.add_app(only).await;
        match from {
            "stopped" => {
                f.manager.start(&ctx(), "only").await.unwrap();
                f.stop("only").await.unwrap();
            }
            "failed" => {
                f.manager.start(&ctx(), "only").await.unwrap_err();
            }
            "running" => f.manager.start(&ctx(), "only").await.unwrap(),
            _ => {}
        }

        let result = f.manager.start(&ctx(), "only").await;

        if from == "running" {
            assert!(
                matches!(
                    &result,
                    Err(ApplicationError::InvalidState {
                        state: ApplicationState::ApplicationStateRunning,
                        ..
                    })
                ),
                "{from}: {result:?}"
            );
        } else if from == "failed" {
            // The stub still refuses, so it ends Failed again; what matters is that it was called.
            assert!(
                matches!(result, Err(ApplicationError::StartupFailed(_))),
                "{from}: {result:?}"
            );
            assert_eq!(
                f.events().iter().filter(|e| *e == "start:only").count(),
                2,
                "{from}"
            );
        } else {
            assert!(result.is_ok(), "{from}: {result:?}");
            assert_eq!(f.state("only").await, RUNNING, "{from}");
        }
    }
}

/// A rollback is a real rollback: after it the applications can start again.
#[tokio::test]
async fn after_a_rollback_the_batch_can_be_retried() {
    let f = fixture().await;
    f.add("c", &[]).await;
    let mut b = app("b", &["c"], &f.events);
    b.start = Behaviour::Fails;
    f.add_app(b).await;
    f.manager.start(&ctx(), "b").await.unwrap_err();
    assert_eq!(f.state("c").await, STOPPED);
    assert_eq!(f.state("b").await, FAILED);

    // "b" still fails, but "c" comes back as part of the new attempt.
    f.manager.start(&ctx(), "b").await.unwrap_err();

    assert_eq!(f.events().iter().filter(|e| *e == "start:c").count(), 2);
}

/// The failed application is stopped best-effort so nothing it started leaks, and a failing
/// cleanup does not change the reported error.
#[tokio::test]
async fn a_failed_start_is_followed_by_a_best_effort_stop_whose_failure_is_ignored() {
    let f = fixture().await;
    let mut only = app("only", &[], &f.events);
    only.start = Behaviour::Fails;
    only.stop = Behaviour::Fails;
    f.add_app(only).await;

    let error = f.manager.start(&ctx(), "only").await.unwrap_err();

    assert!(
        matches!(error, ApplicationError::StartupFailed(_)),
        "{error:?}"
    );
    assert_eq!(f.events(), ["start:only", "stop:only"]);
    assert_eq!(f.state("only").await, FAILED);
}

#[tokio::test(start_paused = true)]
async fn the_cleanup_after_a_timed_out_start_is_itself_bounded() {
    let f = fixture().await;
    let mut only = app("only", &[], &f.events);
    only.start = Behaviour::Hangs;
    only.stop = Behaviour::Hangs;
    f.add_app(only).await;

    let error = f.manager.start(&ctx(), "only").await.unwrap_err();

    assert!(
        matches!(error, ApplicationError::StartTimeout(_)),
        "{error:?}"
    );
    assert_eq!(f.events(), ["start:only", "stop:only"]);
    assert_eq!(f.state("only").await, FAILED);
}

// -------------------------------------------------------------- start timeout

fn app_with_start_timeout(name: &str, seconds: i64, events: &Events) -> RecordingApp {
    let mut app = app(name, &[], events);
    app.start_timeout = Some(prost_types::Duration { seconds, nanos: 0 });
    app
}

#[tokio::test(start_paused = true)]
async fn the_start_timeout_of_the_application_replaces_the_default() {
    let f = fixture().await;
    let mut short = app_with_start_timeout("short", 5, &f.events);
    short.start = Behaviour::Hangs;
    f.add_app(short).await;
    let started = tokio::time::Instant::now();

    let error = f.manager.start(&ctx(), "short").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StartTimeout(d) if d.seconds == 5),
        "{error:?}"
    );
    // 5 s to start, then the (instant) cleanup stop; far less than the 60 s default.
    assert!(started.elapsed() < DEFAULT_START_TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn an_unset_or_zero_start_timeout_means_the_default() {
    for declared in [None, Some(0)] {
        let f = fixture().await;
        let mut only = app("only", &[], &f.events);
        only.start_timeout = declared.map(|seconds| prost_types::Duration { seconds, nanos: 0 });
        only.start = Behaviour::Hangs;
        f.add_app(only).await;

        let error = f.manager.start(&ctx(), "only").await.unwrap_err();

        assert!(
            matches!(&error, ApplicationError::StartTimeout(d) if d.seconds == DEFAULT_START_TIMEOUT.as_secs() as i64),
            "{declared:?}: {error:?}"
        );
    }
}

#[tokio::test]
async fn an_invalid_start_timeout_is_refused_at_registration() {
    let f = fixture().await;
    for seconds in [-1, MAX_START_TIMEOUT.as_secs() as i64 + 1] {
        let app = app_with_start_timeout("bad", seconds, &f.events);
        let error = f
            .manager
            .register(&app_ctx("bad"), Box::new(app))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ApplicationError::ConfigError(_)),
            "{seconds}: {error:?}"
        );
    }
    assert_eq!(f.state("bad").await, None);
    let at_max = app_with_start_timeout("max", MAX_START_TIMEOUT.as_secs() as i64, &f.events);
    f.manager
        .register(&app_ctx("max"), Box::new(at_max))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_application_that_never_finishes_starting_times_out_and_is_failed() {
    let f = fixture().await;
    let mut slow = app("slow", &[], &f.events);
    slow.start = Behaviour::Hangs;
    f.add_app(slow).await;

    let error = f.manager.start(&ctx(), "slow").await.unwrap_err();

    assert!(
        matches!(error, ApplicationError::StartTimeout(_)),
        "{error:?}"
    );
    assert_eq!(f.state("slow").await, FAILED);
}

#[tokio::test(start_paused = true)]
async fn a_dependency_that_times_out_rolls_back_the_batch_and_the_dependent_never_starts() {
    let f = fixture().await;
    f.add("a", &["b"]).await;
    let mut b = app("b", &["c"], &f.events);
    b.start = Behaviour::Hangs;
    f.add_app(b).await;
    f.add("c", &[]).await;

    let error = f.manager.start(&ctx(), "a").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StartAborted { application, cause, rolled_back, .. }
            if application == "b"
                && matches!(**cause, ApplicationError::StartTimeout(_))
                && rolled_back == &["c"]),
        "{error:?}"
    );
    assert_eq!(f.events(), ["start:c", "start:b", "stop:b", "stop:c"]);
    assert_eq!(f.state("a").await, CREATED);
}

/// A dependency that a concurrent stop took down after the start was planned must not be
/// started against: the check is made under the lock that moves the application to `Starting`.
#[tokio::test]
async fn a_dependency_stopped_after_planning_fails_the_dependent_in_its_own_group() {
    let f = fixture().await;
    let gate = Gate {
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    f.add("db", &[]).await;
    let mut slow = app("slow", &[], &f.events);
    slow.start = Behaviour::Gated(gate.clone());
    f.add_app(slow).await;
    f.add("web", &["db"]).await;
    f.manager.start(&ctx(), "db").await.unwrap();

    // "db" is running when the batch is planned, so only "slow" and "web" are to start.
    let manager = f.manager.clone();
    let batch =
        tokio::spawn(async move { manager.start_many(&[target("slow"), target("web")]).await });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();
    f.stop("db").await.unwrap();
    gate.release.notify_one();
    let report = timeout(HANG_GUARD, batch).await.unwrap().unwrap().unwrap();

    // "web" (its group is just "web": "db" was running) fails; "slow" is another group and
    // stays up.
    let web = report.apps().find(|app| app.name == "web").unwrap();
    assert!(
        matches!(
            &web.outcome,
            StartOutcome::Failed(ApplicationError::DependencyFailed(_))
        ),
        "{:?}",
        web.outcome
    );
    assert_eq!(f.state("web").await, CREATED);
    assert_eq!(f.state("slow").await, RUNNING);
}

// ------------------------------------------------------------------ stop order

#[tokio::test]
async fn stop_all_stops_dependents_before_dependencies_whatever_the_registration_order() {
    let f = fixture().await;
    f.add_chain().await;
    f.add("last-registered", &[]).await;
    f.manager.start(&ctx(), "a").await.unwrap();
    f.manager.start(&ctx(), "last-registered").await.unwrap();
    let started = f.events().len();

    f.manager.stop_all(STOP_LIMIT).await.unwrap();

    assert_eq!(
        f.events()[started..],
        ["stop:last-registered", "stop:a", "stop:b", "stop:c"],
        "dependency order first, otherwise the newest registered first"
    );
}

#[tokio::test]
async fn running_application_keys_and_order_for_stop_put_dependents_first() {
    let f = fixture().await;
    f.add_chain().await;
    f.manager.start(&ctx(), "a").await.unwrap();
    let tenant = |name: &str| (TENANT.to_string(), name.to_string());

    assert_eq!(
        f.manager.running_application_keys().await,
        [tenant("a"), tenant("b"), tenant("c")]
    );
    assert_eq!(
        f.manager
            .order_for_stop(&[tenant("c"), tenant("unknown"), tenant("b"), tenant("a")])
            .await,
        [tenant("a"), tenant("b"), tenant("c"), tenant("unknown")],
        "preference order c, unknown, b, a: c waits for its dependents, an unregistered key keeps its turn after c"
    );
}

// --------------------------------------------------------------------- cascade

#[tokio::test]
async fn stopping_a_dependency_stops_its_running_dependents_first_and_lists_them() {
    let f = fixture().await;
    f.add_chain().await;
    f.add("unrelated", &[]).await;
    f.manager.start(&ctx(), "a").await.unwrap();
    f.manager.start(&ctx(), "unrelated").await.unwrap();

    let stopped = f.stop("c").await.unwrap();

    assert_eq!(stopped, ["a", "b", "c"]);
    for name in ["a", "b", "c"] {
        assert_eq!(f.state(name).await, STOPPED, "{name}");
    }
    assert_eq!(f.state("unrelated").await, RUNNING);
}

#[tokio::test]
async fn the_stop_plan_names_what_a_stop_would_stop_and_stops_nothing() {
    let f = fixture().await;
    f.add_chain().await;
    f.add("unrelated", &[]).await;
    f.manager.start(&ctx(), "a").await.unwrap();

    let plan = f.manager.stop_plan(&ctx(), "c").await.unwrap();
    let missing = f.manager.stop_plan(&ctx(), "absent").await.unwrap_err();

    assert_eq!(plan, ["a", "b", "c"]);
    assert!(
        matches!(missing, ApplicationError::NotFound(_)),
        "{missing:?}"
    );
    for name in ["a", "b", "c"] {
        assert_eq!(f.state(name).await, RUNNING, "{name} is untouched");
    }
}

#[tokio::test]
async fn the_application_count_covers_every_registered_application() {
    let f = fixture().await;
    assert_eq!(f.manager.application_count().await, 0);

    f.add("one", &[]).await;
    f.add("two", &[]).await;

    assert_eq!(f.manager.application_count().await, 2);
}

#[tokio::test]
async fn stopping_a_dependent_leaves_its_dependencies_running() {
    let f = fixture().await;
    f.add_chain().await;
    f.manager.start(&ctx(), "a").await.unwrap();

    let stopped = f.stop("a").await.unwrap();

    assert_eq!(stopped, ["a"]);
    assert_eq!(f.state("b").await, RUNNING);
    assert_eq!(f.state("c").await, RUNNING);
}

#[tokio::test]
async fn the_cascade_of_a_diamond_stops_the_join_before_its_branches() {
    let f = fixture().await;
    f.add("d", &["b", "c"]).await;
    f.add("b", &["a"]).await;
    f.add("c", &["a"]).await;
    f.add("a", &[]).await;
    f.manager.start(&ctx(), "d").await.unwrap();

    let stopped = f.stop("a").await.unwrap();

    assert_eq!(stopped, ["d", "c", "b", "a"]);
}

#[tokio::test]
async fn stopping_an_application_that_is_not_running_and_has_no_running_dependents_stops_nothing() {
    let f = fixture().await;
    f.add("a", &["b"]).await;
    f.add("b", &[]).await;

    assert!(f.stop("b").await.unwrap().is_empty());
    assert_eq!(f.state("b").await, CREATED);
}

#[tokio::test]
async fn a_failing_dependent_aborts_the_cascade_names_it_and_leaves_the_dependency_running() {
    let f = fixture().await;
    f.add("a", &["b"]).await;
    let mut b = app("b", &["c"], &f.events);
    b.stop = Behaviour::Fails;
    f.add_app(b).await;
    f.add("c", &[]).await;
    f.manager.start(&ctx(), "a").await.unwrap();

    let error = f.stop("c").await.unwrap_err();

    match &error {
        ApplicationError::StopAborted {
            application,
            cause,
            stopped,
        } => {
            assert_eq!(application, "b");
            assert!(
                matches!(**cause, ApplicationError::ShutdownFailed(_)),
                "{cause:?}"
            );
            assert_eq!(stopped, &["a"]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(f.state("a").await, STOPPED);
    assert_eq!(f.state("b").await, FAILED);
    assert_eq!(
        f.state("c").await,
        RUNNING,
        "nothing is stopped under a dependent that failed to stop"
    );
}

#[tokio::test]
async fn a_stop_of_one_application_returns_its_own_error() {
    let f = fixture().await;
    let mut only = app("only", &[], &f.events);
    only.stop = Behaviour::Fails;
    f.add_app(only).await;
    f.manager.start(&ctx(), "only").await.unwrap();

    let error = f.stop("only").await.unwrap_err();

    assert!(
        matches!(error, ApplicationError::ShutdownFailed(_)),
        "{error:?}"
    );
}

// --------------------------------------------------------------- tenant scoping

#[tokio::test]
async fn dependency_names_resolve_inside_the_tenant_of_the_dependent() {
    let f = fixture().await;
    let other = |name: &str| tenant_app_ctx("other-tenant", name);
    // "db" exists only for the other tenant, so it does not satisfy this tenant's "web".
    f.manager
        .register(&other("db"), Box::new(app("db", &[], &f.events)))
        .await
        .unwrap();
    f.add("web", &["db"]).await;

    let error = f.manager.start(&ctx(), "web").await.unwrap_err();

    assert!(
        matches!(error, ApplicationError::MissingDependency { .. }),
        "{error:?}"
    );
    assert!(
        f.events().is_empty(),
        "the other tenant's db was not started"
    );
    assert_eq!(f.manager.get_state(&other("x"), "db").await, CREATED);
}

#[tokio::test]
async fn applications_of_two_tenants_with_the_same_names_start_and_stop_independently() {
    let f = fixture().await;
    let first = |name: &str| tenant_app_ctx("tenant-1", name);
    let second = |name: &str| tenant_app_ctx("tenant-2", name);
    for tenant in ["tenant-1", "tenant-2"] {
        f.manager
            .register(
                &tenant_app_ctx(tenant, "db"),
                Box::new(app("db", &[], &f.events)),
            )
            .await
            .unwrap();
        f.manager
            .register(
                &tenant_app_ctx(tenant, "web"),
                Box::new(app("web", &["db"], &f.events)),
            )
            .await
            .unwrap();
    }

    f.manager.start(&first("x"), "web").await.unwrap();
    f.manager.start(&second("x"), "web").await.unwrap();
    let stopped = f.manager.stop(&first("x"), "db", STOP_LIMIT).await.unwrap();

    assert_eq!(stopped, ["web", "db"]);
    assert_eq!(f.manager.get_state(&first("x"), "web").await, STOPPED);
    assert_eq!(f.manager.get_state(&second("x"), "web").await, RUNNING);
    assert_eq!(f.manager.get_state(&second("x"), "db").await, RUNNING);
}

// ---------------------------------------------------- concurrent batches (races)

/// Waits, without polling or sleeping, until `name` is in `want`.
async fn wait_for_state(f: &Fixture, name: &str, want: Option<ApplicationState>) {
    let mut changes = f.manager.state_changes.subscribe();
    timeout(HANG_GUARD, async {
        loop {
            if f.state(name).await == want {
                return;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{name} never reached {want:?}"));
}

/// Yields until `count` change receivers exist: a start or stop that waits for another batch
/// holds one while it waits, so this proves the wait began, without sleeping.
async fn wait_for_receivers(f: &Fixture, count: usize) {
    timeout(HANG_GUARD, async {
        while f.manager.state_changes.receiver_count() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the wait never began");
}

#[tokio::test(start_paused = true)]
async fn two_starts_sharing_a_dependency_start_it_once_and_both_succeed() {
    let f = fixture().await;
    let gate = gate();
    let mut shared = app("shared", &[], &f.events);
    shared.start = Behaviour::Gated(gate.clone());
    f.add_app(shared).await;
    f.add("a", &["shared"]).await;
    f.add("b", &["shared"]).await;

    let first = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "a").await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();
    // "shared" is Starting: the second start waits for it instead of aborting.
    let baseline = f.manager.state_changes.receiver_count();
    let second = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "b").await }
    });
    // The second start is waiting for "shared" once it holds a change receiver of its own.
    wait_for_receivers(&f, baseline + 1).await;
    gate.release.notify_one();

    timeout(HANG_GUARD, first).await.unwrap().unwrap().unwrap();
    timeout(HANG_GUARD, second).await.unwrap().unwrap().unwrap();
    assert_eq!(
        f.events().iter().filter(|e| *e == "start:shared").count(),
        1
    );
    for name in ["shared", "a", "b"] {
        assert_eq!(f.state(name).await, RUNNING, "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_dependency_that_fails_in_the_other_batch_fails_the_waiting_one_cleanly() {
    let f = fixture().await;
    let gate = gate();
    let mut shared = app("shared", &[], &f.events);
    shared.start = Behaviour::GatedFails(gate.clone());
    f.add_app(shared).await;
    f.add("a", &["shared"]).await;
    f.add("b", &["shared"]).await;

    let first = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "a").await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();
    let baseline = f.manager.state_changes.receiver_count();
    let second = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "b").await }
    });
    // The second start is waiting for "shared" once it holds a change receiver of its own.
    wait_for_receivers(&f, baseline + 1).await;
    gate.release.notify_one();

    let first = timeout(HANG_GUARD, first)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    let second = timeout(HANG_GUARD, second)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    // "shared" was the only application either batch tried, so each gets its own error.
    assert!(
        matches!(&first, ApplicationError::StartupFailed(_)),
        "{first:?}"
    );
    assert!(
        matches!(&second, ApplicationError::DependencyFailed(_)),
        "{second:?}"
    );
    assert_eq!(f.state("shared").await, FAILED);
    assert_eq!(f.state("b").await, CREATED);
}

/// A rollback never pulls a dependency out from under a dependent another batch started on it.
#[tokio::test]
async fn a_rollback_refused_because_another_batch_depends_on_the_application_is_reported() {
    let f = fixture().await;
    let gate = gate();
    f.add("d", &[]).await;
    let mut z = app("z", &["d"], &f.events);
    z.start = Behaviour::GatedFails(gate.clone());
    f.add_app(z).await;
    f.add("w", &["d"]).await;

    let batch = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "z").await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();
    // "d" is running (started by the batch of "z"); "w" starts on it.
    f.manager.start(&ctx(), "w").await.unwrap();
    gate.release.notify_one();
    let error = timeout(HANG_GUARD, batch)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StartAborted { application, rolled_back, rollback_failed, .. }
            if application == "z" && rolled_back.is_empty() && rollback_failed == &["d"]),
        "{error:?}"
    );
    assert_eq!(f.state("d").await, RUNNING);
    assert_eq!(f.state("w").await, RUNNING);
}

/// The stop-side mirror of the claim-time check: a dependent that started after the cascade was
/// planned stops the dependency from being stopped.
#[tokio::test]
async fn a_dependent_started_after_the_cascade_was_planned_keeps_the_dependency_running() {
    let f = fixture().await;
    let gate = gate();
    f.add("d", &[]).await;
    let mut a = app("a", &["d"], &f.events);
    a.stop = Behaviour::Gated(gate.clone());
    f.add_app(a).await;
    f.add("w", &["d"]).await;
    f.manager.start(&ctx(), "a").await.unwrap();

    // The cascade of "d" is [a, d] ("w" is only Created) and stops at the gate of "a".
    let cascade = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.stop(&ctx(), "d", STOP_LIMIT).await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();
    f.manager.start(&ctx(), "w").await.unwrap();
    gate.release.notify_one();
    let error = timeout(HANG_GUARD, cascade)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StopAborted { application, cause, stopped }
            if application == "d"
                && matches!(**cause, ApplicationError::DependencyFailed(_))
                && stopped == &["a"]),
        "{error:?}"
    );
    assert_eq!(f.state("d").await, RUNNING);
    assert_eq!(f.state("w").await, RUNNING);
}

#[tokio::test]
async fn a_cascade_meeting_a_dependent_that_is_still_starting_stops_nothing() {
    let f = fixture().await;
    let gate = gate();
    f.add("d", &[]).await;
    let mut w = app("w", &["d"], &f.events);
    w.start = Behaviour::Gated(gate.clone());
    f.add_app(w).await;
    f.manager.start(&ctx(), "d").await.unwrap();
    let starting = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "w").await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();

    let error = f.stop("d").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StopAborted { application, cause, stopped }
            if application == "w"
                && matches!(**cause, ApplicationError::InvalidState { state: ApplicationState::ApplicationStateStarting, .. })
                && stopped.is_empty()),
        "{error:?}"
    );
    assert_eq!(f.state("d").await, RUNNING);
    gate.release.notify_one();
    timeout(HANG_GUARD, starting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

// ------------------------------------------------------------- rollback failures

#[tokio::test]
async fn a_rollback_stop_that_fails_is_reported_as_possibly_still_running() {
    let f = fixture().await;
    let mut c = app("c", &[], &f.events);
    c.stop = Behaviour::Fails;
    f.add_app(c).await;
    f.add("b", &["c"]).await;
    let mut top = app("top", &["b"], &f.events);
    top.start = Behaviour::Fails;
    f.add_app(top).await;

    let error = f.manager.start(&ctx(), "top").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StartAborted { application, rolled_back, rollback_failed, .. }
            if application == "top" && rolled_back == &["b"] && rollback_failed == &["c"]),
        "{error:?}"
    );
    assert_eq!(f.state("b").await, STOPPED);
    assert_eq!(f.state("c").await, FAILED);
}

/// 30 s per application and 60 s in all: the third application is not even tried.
#[tokio::test(start_paused = true)]
async fn the_rollback_is_bounded_in_total_and_names_what_it_did_not_reach() {
    let f = fixture().await;
    for (name, deps) in [("x", &[][..]), ("y", &["x"][..]), ("z", &["y"][..])] {
        let mut hung = app(name, deps, &f.events);
        hung.stop = Behaviour::Hangs;
        f.add_app(hung).await;
    }
    let mut top = app("top", &["z"], &f.events);
    top.start = Behaviour::Fails;
    f.add_app(top).await;
    let started = tokio::time::Instant::now();

    let error = f.manager.start(&ctx(), "top").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StartAborted { rolled_back, rollback_failed, .. }
            if rolled_back.is_empty() && rollback_failed == &["z", "y", "x"]),
        "{error:?}"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(60));
    assert_eq!(
        f.events(),
        [
            "start:x",
            "start:y",
            "start:z",
            "start:top",
            "stop:top",
            "stop:z",
            "stop:y"
        ],
        "x was never asked to stop"
    );
}

// ------------------------------------------------------------ start_many roots

#[tokio::test]
async fn start_many_leaves_a_target_that_is_already_running_alone() {
    let f = fixture().await;
    f.add("up", &[]).await;
    f.add("new", &["up"]).await;
    f.manager.start(&ctx(), "up").await.unwrap();

    f.manager
        .start_many(&[target("up"), target("new")])
        .await
        .unwrap();

    assert_eq!(f.events(), ["start:up", "start:new"]);
    assert_eq!(f.state("new").await, RUNNING);
}

#[tokio::test]
async fn start_many_of_only_running_targets_does_nothing() {
    let f = fixture().await;
    f.add("up", &[]).await;
    f.manager.start(&ctx(), "up").await.unwrap();

    f.manager.start_many(&[target("up")]).await.unwrap();

    assert_eq!(f.events(), ["start:up"]);
}

// ---------------------------------------------------------- batch ownership

/// The caller gives up while the batch waits on its first application; the batch still ends.
#[tokio::test(start_paused = true)]
async fn a_caller_that_is_dropped_mid_batch_does_not_leave_a_half_started_batch() {
    let f = fixture().await;
    let gate = gate();
    let mut b = app("b", &[], &f.events);
    b.start = Behaviour::Gated(gate.clone());
    f.add_app(b).await;
    f.add("a", &["b"]).await;

    let abandoned = timeout(Duration::from_secs(1), f.manager.start(&ctx(), "a")).await;
    assert_eq!(
        abandoned.unwrap_err().to_string(),
        "deadline has elapsed",
        "the caller was dropped at its own timeout"
    );
    gate.release.notify_one();

    wait_for_state(&f, "a", RUNNING).await;
    assert_eq!(f.state("b").await, RUNNING);
    assert_eq!(f.events(), ["start:b", "start:a"]);
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_is_dropped_mid_batch_does_not_skip_the_rollback() {
    let f = fixture().await;
    let gate = gate();
    let mut b = app("b", &[], &f.events);
    b.start = Behaviour::Gated(gate.clone());
    f.add_app(b).await;
    let mut a = app("a", &["b"], &f.events);
    a.start = Behaviour::Fails;
    f.add_app(a).await;

    let abandoned = timeout(Duration::from_secs(1), f.manager.start(&ctx(), "a")).await;
    assert_eq!(abandoned.unwrap_err().to_string(), "deadline has elapsed");
    gate.release.notify_one();

    wait_for_state(&f, "b", STOPPED).await;
    assert_eq!(f.state("a").await, FAILED);
}

#[tokio::test(start_paused = true)]
async fn a_cascade_whose_caller_is_dropped_still_stops_every_application() {
    let f = fixture().await;
    let gate = gate();
    let mut a = app("a", &["b"], &f.events);
    a.stop = Behaviour::Gated(gate.clone());
    f.add_app(a).await;
    f.add("b", &[]).await;
    f.manager.start(&ctx(), "a").await.unwrap();

    let abandoned = timeout(
        Duration::from_secs(1),
        f.manager.stop(&ctx(), "b", STOP_LIMIT),
    )
    .await;
    assert_eq!(abandoned.unwrap_err().to_string(), "deadline has elapsed");
    gate.release.notify_one();

    wait_for_state(&f, "b", STOPPED).await;
    assert_eq!(f.state("a").await, STOPPED);
}

#[tokio::test]
async fn a_panic_in_the_application_is_an_error_for_the_caller_and_leaves_it_failed() {
    let f = fixture().await;
    let mut boom = app("boom", &[], &f.events);
    boom.start = Behaviour::Panics;
    f.add_app(boom).await;

    let error = f.manager.start(&ctx(), "boom").await.unwrap_err();

    assert!(
        matches!(error, ApplicationError::LifecycleTaskFailed(_)),
        "{error:?}"
    );
    wait_for_state(&f, "boom", FAILED).await;
    // An abandoned transition may have left anything behind: it is not started again by itself.
    let again = f.manager.start(&ctx(), "boom").await.unwrap_err();
    assert!(
        matches!(
            again,
            ApplicationError::NotRestartable {
                cause: FailureCause::Abandoned,
                ..
            }
        ),
        "{again:?}"
    );
}

/// A panic in the application during a batch still rolls back what its group had started.
#[tokio::test]
async fn a_panic_during_a_batch_still_rolls_back_what_the_group_started() {
    let f = fixture().await;
    f.add("x", &[]).await;
    let mut z = app("z", &["x"], &f.events);
    z.start = Behaviour::Panics;
    f.add_app(z).await;

    let error = f.manager.start(&ctx(), "z").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::LifecycleTaskFailed(message) if message.contains("rolled back 1")),
        "{error:?}"
    );
    assert_eq!(f.state("x").await, STOPPED);
    wait_for_state(&f, "z", FAILED).await;
}

// ------------------------------------------------------------ failure causes

/// Only a start that failed with a successful cleanup is started again by itself.
#[tokio::test]
async fn a_failed_application_is_started_again_only_after_a_start_that_cleaned_up() {
    // Start failed, cleanup failed: not restartable.
    let f = fixture().await;
    let mut only = app("only", &[], &f.events);
    only.start = Behaviour::Fails;
    only.stop = Behaviour::Fails;
    f.add_app(only).await;
    f.manager.start(&ctx(), "only").await.unwrap_err();
    let again = f.manager.start(&ctx(), "only").await.unwrap_err();
    assert!(
        matches!(
            again,
            ApplicationError::NotRestartable {
                cause: FailureCause::CleanupFailed,
                ..
            }
        ),
        "{again:?}"
    );

    // Stop failed: not restartable either.
    let f = fixture().await;
    let mut only = app("only", &[], &f.events);
    only.stop = Behaviour::Fails;
    f.add_app(only).await;
    f.manager.start(&ctx(), "only").await.unwrap();
    f.stop("only").await.unwrap_err();
    let again = f.manager.start(&ctx(), "only").await.unwrap_err();
    assert!(
        matches!(
            again,
            ApplicationError::NotRestartable {
                cause: FailureCause::StopFailed,
                ..
            }
        ),
        "{again:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_cleanup_that_times_out_leaves_the_application_not_restartable() {
    let f = fixture().await;
    let mut only = app("only", &[], &f.events);
    only.start = Behaviour::Hangs;
    only.stop = Behaviour::Hangs;
    f.add_app(only).await;
    f.manager.start(&ctx(), "only").await.unwrap_err();

    let again = f.manager.start(&ctx(), "only").await.unwrap_err();

    assert!(
        matches!(
            again,
            ApplicationError::NotRestartable {
                cause: FailureCause::CleanupFailed,
                ..
            }
        ),
        "{again:?}"
    );
}

#[tokio::test]
async fn a_dependency_that_is_not_restartable_fails_the_dependent_naming_the_cause() {
    let f = fixture().await;
    let mut db = app("db", &[], &f.events);
    db.stop = Behaviour::Fails;
    f.add_app(db).await;
    f.add("web", &["db"]).await;
    f.manager.start(&ctx(), "db").await.unwrap();
    f.stop("db").await.unwrap_err();

    let error = f.manager.start(&ctx(), "web").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::NotRestartable { application, cause: FailureCause::StopFailed } if application == "db"),
        "{error:?}"
    );
    assert_eq!(f.state("web").await, CREATED);
}

// ------------------------------------------------------ waiting on other batches

/// A dependency that stays `Starting` (its starter never settles it) ends the wait at the
/// dependency's start timeout, with an error that says so.
#[tokio::test(start_paused = true)]
async fn the_wait_for_a_dependency_that_never_settles_ends_at_its_start_timeout() {
    let f = fixture().await;
    f.add_app(app_with_start_timeout("db", 5, &f.events)).await;
    f.add("web", &["db"]).await;
    {
        // A start in flight that never settles.
        let mut apps = f.manager.applications.write().await;
        apps.values_mut()
            .find(|instance| instance.dependencies.is_empty())
            .unwrap()
            .state = ApplicationState::ApplicationStateStarting;
    }
    let waiting = Instant::now();

    let error = f.manager.start(&ctx(), "web").await.unwrap_err();

    assert!(
        matches!(&error, ApplicationError::DependencyFailed(message) if message.contains("still starting after")),
        "{error:?}"
    );
    assert_eq!(waiting.elapsed(), Duration::from_secs(5));
}

/// A root of `start_many` that another batch is starting is waited for like a dependency.
#[tokio::test(start_paused = true)]
async fn a_root_another_batch_is_starting_is_awaited_not_refused() {
    let f = fixture().await;
    let gate = gate();
    let mut slow = app("slow", &[], &f.events);
    slow.start = Behaviour::Gated(gate.clone());
    f.add_app(slow).await;
    let first = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "slow").await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();
    let baseline = f.manager.state_changes.receiver_count();
    let second = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start_many(&[target("slow")]).await }
    });
    wait_for_receivers(&f, baseline + 1).await;
    gate.release.notify_one();

    timeout(HANG_GUARD, first).await.unwrap().unwrap().unwrap();
    let report = timeout(HANG_GUARD, second).await.unwrap().unwrap().unwrap();
    assert!(report.is_success());
    assert!(matches!(
        report.groups[0].apps[0].outcome,
        StartOutcome::SkippedRunning
    ));
    assert_eq!(f.events().iter().filter(|e| *e == "start:slow").count(), 1);
}

/// A stop of a dependency waits for a dependent another stop is taking down.
#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_a_dependent_that_is_stopping_and_then_stops_the_dependency() {
    let f = fixture().await;
    let gate = gate();
    let mut web = app("web", &["db"], &f.events);
    web.stop = Behaviour::Gated(gate.clone());
    f.add_app(web).await;
    f.add("db", &[]).await;
    f.manager.start(&ctx(), "web").await.unwrap();
    let stopping_web = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.stop(&ctx(), "web", STOP_LIMIT).await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();
    let baseline = f.manager.state_changes.receiver_count();
    // The shutdown path: it finds "db" running and "web" already on its way down.
    let shutdown_pass = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.stop_running(STOP_LIMIT).await }
    });
    wait_for_receivers(&f, baseline + 1).await;
    gate.release.notify_one();

    timeout(HANG_GUARD, stopping_web)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let report = timeout(HANG_GUARD, shutdown_pass).await.unwrap().unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(f.state("db").await, STOPPED);
    assert_eq!(f.state("web").await, STOPPED);
}

// ------------------------------------------------------------------ shutdown

#[tokio::test]
async fn nothing_starts_once_shutdown_is_requested() {
    let f = fixture().await;
    f.add("a", &[]).await;
    f.manager.request_shutdown().await;

    let error = f.manager.start(&ctx(), "a").await.unwrap_err();
    let report = f.manager.start_many(&[target("a")]).await.unwrap();

    assert!(matches!(error, ApplicationError::ShuttingDown), "{error:?}");
    assert!(matches!(
        report.groups[0].apps[0].outcome,
        StartOutcome::NotAttempted(NotAttempted::ShuttingDown)
    ));
    assert_eq!(f.state("a").await, CREATED);
    assert!(f.events().is_empty());
}

/// A start in flight is cancelled by shutdown: its application gets the cleanup stop and ends
/// `Failed` (restartable), its group rolls back, and `wait_for_batches` sees the batch end.
#[tokio::test(start_paused = true)]
async fn a_batch_cancelled_by_shutdown_cleans_up_and_rolls_back() {
    let f = fixture().await;
    let gate = gate();
    f.add("c", &[]).await;
    let mut b = app("b", &["c"], &f.events);
    b.start = Behaviour::Gated(gate.clone());
    f.add_app(b).await;
    f.add("a", &["b"]).await;
    let batch = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "a").await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();

    f.manager.request_shutdown().await;
    let error = timeout(HANG_GUARD, batch)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();

    assert!(
        matches!(&error, ApplicationError::StartAborted { application, cause, rolled_back, .. }
            if application == "b"
                && matches!(**cause, ApplicationError::ShuttingDown)
                && rolled_back == &["c"]),
        "{error:?}"
    );
    assert_eq!(f.events(), ["start:c", "start:b", "stop:b", "stop:c"]);
    assert_eq!(f.state("b").await, FAILED);
    assert_eq!(f.state("c").await, STOPPED);
    assert_eq!(f.state("a").await, CREATED);
    assert!(f.manager.wait_for_batches(Duration::from_secs(1)).await);
}

#[tokio::test(start_paused = true)]
async fn wait_for_batches_is_bounded_while_a_batch_is_still_running() {
    let f = fixture().await;
    let gate = gate();
    let mut slow = app("slow", &[], &f.events);
    slow.start = Behaviour::Gated(gate.clone());
    f.add_app(slow).await;
    let batch = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.start(&ctx(), "slow").await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();

    assert!(!f.manager.wait_for_batches(Duration::from_secs(3)).await);

    gate.release.notify_one();
    timeout(HANG_GUARD, batch).await.unwrap().unwrap().unwrap();
    assert!(f.manager.wait_for_batches(Duration::from_secs(3)).await);
}

// ------------------------------------------------------------------ lock bound

// ------------------------------------------------- groups through running dependencies

/// A running dependency does not join the groups of the applications that use it.
#[tokio::test]
async fn two_requested_applications_sharing_a_running_dependency_are_separate_groups() {
    let f = fixture().await;
    f.add("db", &[]).await;
    f.add("a", &["db"]).await;
    let mut b = app("b", &["db"], &f.events);
    b.start = Behaviour::Fails;
    f.add_app(b).await;
    f.manager.start(&ctx(), "db").await.unwrap();

    let report = f
        .manager
        .start_many(&[target("a"), target("b")])
        .await
        .unwrap();

    assert_eq!(report.groups.len(), 2, "{report:?}");
    // "b" failing rolls back only its own group: "a" and the running "db" stay up.
    assert_eq!(f.state("a").await, RUNNING);
    assert_eq!(f.state("db").await, RUNNING);
    assert_eq!(f.state("b").await, FAILED);
}

#[tokio::test]
async fn an_invalid_group_does_not_list_a_healthy_running_member_as_unattempted() {
    let f = fixture().await;
    f.add("db", &[]).await;
    f.add("web", &["db", "ghost"]).await;
    f.manager.start(&ctx(), "db").await.unwrap();

    let report = f.manager.start_many(&[target("web")]).await.unwrap();

    let names: Vec<&str> = report.apps().map(|app| app.name.as_str()).collect();
    assert_eq!(
        names,
        ["web"],
        "the running dependency is not part of the invalid group"
    );
    assert!(matches!(
        report.groups[0].invalid,
        Some(ApplicationError::MissingDependency { .. })
    ));
}

/// A first dependency that fails is the only application that was tried: its own error comes
/// back and the dependent that waited behind it is not named.
#[tokio::test]
async fn a_start_whose_first_dependency_fails_returns_that_dependencys_own_error() {
    let f = fixture().await;
    let mut db = app("db", &[], &f.events);
    db.start = Behaviour::Fails;
    f.add_app(db).await;
    f.add("web", &["db"]).await;

    let error = f.manager.start(&ctx(), "web").await.unwrap_err();

    assert!(
        matches!(error, ApplicationError::StartupFailed(_)),
        "{error:?}"
    );
    assert_eq!(f.state("web").await, CREATED);
}

#[tokio::test]
async fn a_start_timeout_with_a_fraction_of_a_second_is_refused() {
    let f = fixture().await;
    let mut fractional = app("fraction", &[], &f.events);
    fractional.start_timeout = Some(prost_types::Duration {
        seconds: 5,
        nanos: 500,
    });

    let error = f
        .manager
        .register(&app_ctx("fraction"), Box::new(fractional))
        .await
        .unwrap_err();

    assert!(
        matches!(error, ApplicationError::ConfigError(_)),
        "{error:?}"
    );
}

// ------------------------------------------------------------ panics keep the report

/// A panic in a later group loses neither the earlier group's result nor the rollback of the
/// running group, and the batch counter returns to zero.
#[tokio::test]
async fn a_panic_in_a_later_group_keeps_the_report_of_the_earlier_ones() {
    let f = fixture().await;
    f.add("first", &[]).await;
    f.add("db", &[]).await;
    let mut boom = app("boom", &["db"], &f.events);
    boom.start = Behaviour::Panics;
    f.add_app(boom).await;

    let report = f
        .manager
        .start_many(&[target("first"), target("boom")])
        .await
        .unwrap();

    assert!(
        report
            .abnormal
            .as_deref()
            .is_some_and(|message| message.contains("rolled back 1")),
        "{report:?}"
    );
    assert!(!report.is_success());
    let outcomes: Vec<(&str, bool)> = report
        .apps()
        .map(|app| {
            (
                app.name.as_str(),
                matches!(
                    app.outcome,
                    StartOutcome::Started | StartOutcome::RolledBack
                ),
            )
        })
        .collect();
    assert_eq!(outcomes, [("first", true), ("db", true)]);
    assert_eq!(f.state("first").await, RUNNING);
    assert_eq!(f.state("db").await, STOPPED);
    assert!(
        f.manager.wait_for_batches(Duration::from_secs(1)).await,
        "no batch is left counted"
    );
}

/// The application's lock is part of the stop bound: a health check that holds it longer than the
/// stop's limit cannot stall the stop (a probe is itself bounded, so only a short limit meets it).
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_for_the_applications_lock_beyond_its_limit() {
    let f = fixture().await;
    let gate = gate();
    let mut only = app("only", &[], &f.events);
    only.health = Behaviour::Gated(gate.clone());
    f.add_app(only).await;
    f.manager.start(&ctx(), "only").await.unwrap();
    let health = tokio::spawn({
        let manager = f.manager.clone();
        async move { manager.health_check(&ctx(), "only").await }
    });
    timeout(HANG_GUARD, gate.entered.notified()).await.unwrap();

    let error = f
        .manager
        .stop(&ctx(), "only", Duration::from_secs(1))
        .await
        .unwrap_err();

    assert!(
        matches!(error, ApplicationError::ShutdownTimeout(_)),
        "{error:?}"
    );
    assert_eq!(f.state("only").await, FAILED);
    gate.release.notify_one();
    timeout(HANG_GUARD, health).await.unwrap().unwrap().unwrap();
}
