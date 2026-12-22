// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Start, stop, stop-all and health of registered applications.

use super::support::*;
use crate::application_manager::lifecycle::force_stop_allowance;
use crate::application_manager::ApplicationManagerImpl;
use crate::test_recorder::{with_gauge_recorder, GaugeRecorder};
use crate::{Application, ApplicationError, ApplicationNode};
use async_trait::async_trait;
use plexspaces_actor::ApplicationManager as ApplicationManagerTrait;
use plexspaces_proto::v1::application::{ApplicationState, HealthStatus};
use std::sync::Arc;
use tokio::time::Duration;

#[tokio::test]
async fn test_start_application_success() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test]
async fn test_start_application_failure() {
    let manager = manager_with_node().await;

    let mut app = mock_app("test-app");
    app.should_fail_start = true;

    manager.register(&app_ctx("test-app"), app).await.unwrap();
    let result = manager.start(&ctx(), "test-app").await;

    assert!(
        matches!(result, Err(ApplicationError::StartupFailed(_))),
        "{result:?}"
    );
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
}

#[tokio::test]
async fn test_stop_application_success() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();
    manager
        .stop(&ctx(), "test-app", Duration::from_secs(5))
        .await
        .unwrap();

    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[tokio::test(start_paused = true)]
async fn test_stop_application_timeout() {
    let manager = manager_with_node().await;

    let mut app = mock_app("test-app");
    app.hang_on_stop = true;

    manager.register(&app_ctx("test-app"), app).await.unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    let result = manager
        .stop(&ctx(), "test-app", Duration::from_millis(100))
        .await;

    assert!(
        matches!(result, Err(ApplicationError::ShutdownTimeout(_))),
        "{result:?}"
    );
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
}

/// An application that records the limit its `stop` receives, can fail its start and can ignore
/// the limit by never finishing its stop.
struct LimitRecordingApplication {
    fail_start: bool,
    stop_hangs: bool,
    stop_limits: Arc<std::sync::Mutex<Vec<Duration>>>,
}

#[async_trait]
impl Application for LimitRecordingApplication {
    fn name(&self) -> &str {
        "limited"
    }
    fn version(&self) -> &str {
        "1.0.0"
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        if self.fail_start {
            Err(ApplicationError::StartupFailed("refused".to_string()))
        } else {
            Ok(())
        }
    }
    async fn stop(&mut self, limit: Duration) -> Result<(), ApplicationError> {
        self.stop_limits.lock().unwrap().push(limit);
        if self.stop_hangs {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn stop_hands_the_application_the_limit_less_the_force_stop_allowance() {
    let manager = manager_with_node().await;
    let stop_limits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Box::new(LimitRecordingApplication {
        fail_start: false,
        stop_hangs: false,
        stop_limits: stop_limits.clone(),
    });
    manager.register(&app_ctx("limited"), app).await.unwrap();
    manager.start(&ctx(), "limited").await.unwrap();

    manager
        .stop(&ctx(), "limited", Duration::from_secs(42))
        .await
        .unwrap();

    assert_eq!(*stop_limits.lock().unwrap(), [Duration::from_secs(37)]);
}

#[tokio::test(start_paused = true)]
async fn a_short_limit_reserves_a_fifth_of_itself_for_the_force_stop() {
    let manager = manager_with_node().await;
    let stop_limits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Box::new(LimitRecordingApplication {
        fail_start: false,
        stop_hangs: false,
        stop_limits: stop_limits.clone(),
    });
    manager.register(&app_ctx("limited"), app).await.unwrap();
    manager.start(&ctx(), "limited").await.unwrap();

    manager
        .stop(&ctx(), "limited", Duration::from_millis(100))
        .await
        .unwrap();

    assert_eq!(*stop_limits.lock().unwrap(), [Duration::from_millis(80)]);
}

#[tokio::test(start_paused = true)]
async fn a_limit_beyond_the_shutdown_maximum_is_cut_to_it() {
    let manager = manager_with_node().await;
    let stop_limits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Box::new(LimitRecordingApplication {
        fail_start: false,
        stop_hangs: false,
        stop_limits: stop_limits.clone(),
    });
    manager.register(&app_ctx("limited"), app).await.unwrap();
    manager.start(&ctx(), "limited").await.unwrap();

    manager
        .stop(&ctx(), "limited", Duration::MAX)
        .await
        .unwrap();

    let maximum =
        Duration::from_secs(plexspaces_common::release_config::MAX_SHUTDOWN_TIMEOUT_SECONDS);
    assert_eq!(
        *stop_limits.lock().unwrap(),
        [maximum - force_stop_allowance(maximum)]
    );
}

/// An application whose `stop` takes `takes` of virtual time, or never returns without it.
struct SlowStopApplication {
    takes: Option<Duration>,
}

#[async_trait]
impl Application for SlowStopApplication {
    fn name(&self) -> &str {
        "slow"
    }
    fn version(&self) -> &str {
        "1.0.0"
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }
    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        match self.takes {
            Some(takes) => tokio::time::sleep(takes).await,
            None => std::future::pending().await,
        }
        Ok(())
    }
}

/// An application whose supervision tree latches `failure` when the test says a child is lost.
struct TreeApplication {
    failure: tokio::sync::watch::Sender<bool>,
    policy: Option<plexspaces_proto::application::v1::ApplicationRestartPolicy>,
    /// The time of each start, so a test can read the count and the backoff before the start.
    starts: tokio::sync::watch::Sender<Vec<tokio::time::Instant>>,
    /// How often the manager stopped it.
    stops: Arc<std::sync::atomic::AtomicUsize>,
    name: String,
    dependencies: Vec<String>,
    /// How many of the next starts fail.
    fail_starts: Arc<std::sync::atomic::AtomicUsize>,
    /// Whether stops fail.
    fail_stop: Arc<std::sync::atomic::AtomicBool>,
    /// "start:<name>" / "stop:<name>" in the order they happen, shared by several applications.
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

impl TreeApplication {
    fn new(
        policy: Option<plexspaces_proto::application::v1::ApplicationRestartPolicy>,
    ) -> (
        Self,
        tokio::sync::watch::Sender<bool>,
        tokio::sync::watch::Receiver<Vec<tokio::time::Instant>>,
    ) {
        let (failure, _) = tokio::sync::watch::channel(false);
        let (starts, seen) = tokio::sync::watch::channel(Vec::new());
        (
            Self {
                failure: failure.clone(),
                policy,
                starts,
                stops: Default::default(),
                name: "tree".to_string(),
                dependencies: Vec::new(),
                fail_starts: Default::default(),
                fail_stop: Default::default(),
                log: Default::default(),
            },
            failure,
            seen,
        )
    }

    /// The same application under another name, depending on `dependencies`, writing to `log`.
    fn named(
        mut self,
        name: &str,
        dependencies: &[&str],
        log: &Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Self {
        self.name = name.to_string();
        self.dependencies = dependencies.iter().map(|d| d.to_string()).collect();
        self.log = log.clone();
        self
    }
}

#[async_trait]
impl Application for TreeApplication {
    fn name(&self) -> &str {
        &self.name
    }
    fn version(&self) -> &str {
        "1.0.0"
    }
    fn settings(&self) -> crate::ApplicationSettings<'_> {
        crate::ApplicationSettings {
            dependencies: &self.dependencies,
            restart_policy: self.policy.as_ref(),
            ..Default::default()
        }
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        use std::sync::atomic::Ordering::SeqCst;
        self.starts
            .send_modify(|starts| starts.push(tokio::time::Instant::now()));
        let failing = self
            .fail_starts
            .fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if failing {
            return Err(ApplicationError::StartupFailed(
                "the test start fails".to_string(),
            ));
        }
        // A new tree has lost nothing.
        self.failure.send_replace(false);
        self.log
            .lock()
            .unwrap()
            .push(format!("start:{}", self.name));
        Ok(())
    }
    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.log.lock().unwrap().push(format!("stop:{}", self.name));
        if self.fail_stop.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ApplicationError::ShutdownFailed(
                "the test stop fails".to_string(),
            ));
        }
        Ok(())
    }
    async fn tree_failure(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        Some(self.failure.subscribe())
    }
}

fn restart_policy(
    max_restarts: u32,
    window_secs: i64,
    backoff_secs: i64,
) -> plexspaces_proto::application::v1::ApplicationRestartPolicy {
    plexspaces_proto::application::v1::ApplicationRestartPolicy {
        max_restarts,
        window: Some(prost_types::Duration {
            seconds: window_secs,
            nanos: 0,
        }),
        backoff: Some(prost_types::Duration {
            seconds: backoff_secs,
            nanos: 0,
        }),
    }
}

/// Waits, without polling, until the application has started `count` times.
async fn wait_for_starts(
    starts: &mut tokio::sync::watch::Receiver<Vec<tokio::time::Instant>>,
    count: usize,
) -> Vec<tokio::time::Instant> {
    // Guard, in virtual time: a manager that never restarts fails here instead of hanging.
    let seen = tokio::time::timeout(
        Duration::from_secs(600),
        starts.wait_for(|s| s.len() >= count),
    )
    .await
    .expect("the application starts again")
    .expect("the application outlives the test");
    seen.clone()
}

/// Waits, without polling, until `name` is in `state`.
async fn wait_for_state(manager: &ApplicationManagerImpl, name: &str, state: ApplicationState) {
    let mut changes = manager.state_changes.subscribe();
    let wanted = Some(state);
    loop {
        if manager.get_state(&ctx(), name).await == wanted {
            return;
        }
        changes
            .changed()
            .await
            .expect("the manager outlives the test");
    }
}

#[tokio::test(start_paused = true)]
async fn a_running_application_whose_tree_lost_a_child_ends_failed_and_not_restartable() {
    let manager = manager_with_node().await;
    let (app, failure, _) = TreeApplication::new(None);
    let stops = app.stops.clone();
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    assert_eq!(
        manager.get_state(&ctx(), "tree").await,
        Some(ApplicationState::ApplicationStateRunning)
    );

    failure.send_replace(true);
    // Guard, in virtual time: a manager that never watches fails here instead of hanging.
    tokio::time::timeout(
        Duration::from_secs(60),
        wait_for_state(&manager, "tree", ApplicationState::ApplicationStateFailed),
    )
    .await
    .expect("the application ends Failed");
    // The surviving workers were stopped, not left running under a Failed application
    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);

    let restarted = manager.start(&ctx(), "tree").await;
    assert!(
        matches!(
            restarted,
            Err(ApplicationError::NotRestartable {
                cause: crate::FailureCause::TreeFailed,
                ..
            })
        ),
        "{restarted:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_tree_that_lost_a_child_restarts_the_application_after_the_backoff() {
    let manager = manager_with_node().await;
    let (app, failure, mut starts) = TreeApplication::new(Some(restart_policy(2, 60, 5)));
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    let lost_at = tokio::time::Instant::now();

    failure.send_replace(true);
    let seen = wait_for_starts(&mut starts, 2).await;
    wait_for_state(&manager, "tree", ApplicationState::ApplicationStateRunning).await;

    assert!(
        seen[1] - lost_at >= Duration::from_secs(5),
        "the backoff comes before the start"
    );
    assert_eq!(
        manager.get_state(&ctx(), "tree").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test(start_paused = true)]
async fn a_tree_that_keeps_failing_ends_failed_once_the_restart_budget_is_spent() {
    let manager = manager_with_node().await;
    let (app, failure, mut starts) = TreeApplication::new(Some(restart_policy(1, 600, 1)));
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    failure.send_replace(true);
    wait_for_starts(&mut starts, 2).await;
    wait_for_state(&manager, "tree", ApplicationState::ApplicationStateRunning).await;

    failure.send_replace(true);

    tokio::time::timeout(
        Duration::from_secs(60),
        wait_for_state(&manager, "tree", ApplicationState::ApplicationStateFailed),
    )
    .await
    .expect("the second loss is over the budget");
    assert_eq!(starts.borrow().len(), 2, "no third start");
    let restarted = manager.start(&ctx(), "tree").await;
    assert!(
        matches!(
            restarted,
            Err(ApplicationError::NotRestartable {
                cause: crate::FailureCause::TreeFailed,
                ..
            })
        ),
        "{restarted:?}"
    );
    assert_eq!(
        starts.borrow().len(),
        2,
        "the refused start did not start it"
    );
}

#[tokio::test(start_paused = true)]
async fn restarts_older_than_the_window_do_not_count_against_the_budget() {
    let manager = manager_with_node().await;
    let (app, failure, mut starts) = TreeApplication::new(Some(restart_policy(1, 30, 1)));
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    failure.send_replace(true);
    wait_for_starts(&mut starts, 2).await;
    wait_for_state(&manager, "tree", ApplicationState::ApplicationStateRunning).await;

    tokio::time::advance(Duration::from_secs(31)).await;
    failure.send_replace(true);

    wait_for_starts(&mut starts, 3).await;
}

#[tokio::test]
async fn a_restart_policy_with_an_out_of_range_duration_is_refused_at_registration() {
    let manager = manager_with_node().await;
    let (app, _, _) = TreeApplication::new(Some(restart_policy(1, -1, 1)));

    let refused = manager.register(&app_ctx("tree"), Box::new(app)).await;

    assert!(
        matches!(refused, Err(ApplicationError::ConfigError(ref m)) if m.contains("window")),
        "{refused:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_tree_failure_after_a_stop_does_not_fail_the_stopped_application() {
    let manager = manager_with_node().await;
    let (app, failure, starts) = TreeApplication::new(Some(restart_policy(2, 600, 1)));
    let stops = app.stops.clone();
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    manager
        .stop(&ctx(), "tree", Duration::from_secs(5))
        .await
        .unwrap();

    failure.send_replace(true);
    let_the_clock_run().await;

    // Neither failed nor restarted, though it had a restart budget.
    assert_eq!(
        manager.get_state(&ctx(), "tree").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
    assert_eq!(starts.borrow().len(), 1, "no start after the stop");
    assert_eq!(
        stops.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no second stop"
    );
}

/// Runs the paused clock past any backoff the tests declare; a paused-clock sleep ends only when
/// every ready task is idle, so whatever was going to happen has happened.
async fn let_the_clock_run() {
    tokio::time::sleep(Duration::from_secs(3000)).await;
}

/// Latches the tree loss of `tree` and waits until the manager has stopped it for the restart.
async fn lose_the_tree(
    failure: &tokio::sync::watch::Sender<bool>,
    manager: &ApplicationManagerImpl,
) {
    failure.send_replace(true);
    tokio::time::timeout(
        Duration::from_secs(60),
        wait_for_state(manager, "tree", ApplicationState::ApplicationStateStopped),
    )
    .await
    .expect("the application is stopped for the restart");
}

#[tokio::test(start_paused = true)]
async fn a_redeploy_during_the_backoff_is_not_started_by_the_pending_restart() {
    let manager = manager_with_node().await;
    let (app, failure, _) = TreeApplication::new(Some(restart_policy(2, 600, 30)));
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    lose_the_tree(&failure, &manager).await;
    manager.unregister(&ctx(), "tree").await.unwrap();
    let (again, _, again_starts) = TreeApplication::new(None);
    manager
        .register(&app_ctx("tree"), Box::new(again))
        .await
        .unwrap();

    let_the_clock_run().await;

    assert!(
        again_starts.borrow().is_empty(),
        "the new deployment was started by the old restart"
    );
    assert_eq!(
        manager.get_state(&ctx(), "tree").await,
        Some(ApplicationState::ApplicationStateCreated)
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_backoff_cancels_the_pending_restart() {
    let manager = manager_with_node().await;
    let (app, failure, starts) = TreeApplication::new(Some(restart_policy(2, 600, 30)));
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    lose_the_tree(&failure, &manager).await;

    manager
        .stop(&ctx(), "tree", Duration::from_secs(5))
        .await
        .unwrap();
    let_the_clock_run().await;

    assert_eq!(starts.borrow().len(), 1, "only the first start happened");
    assert_eq!(
        manager.get_state(&ctx(), "tree").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_during_the_backoff_cancels_the_pending_restart() {
    let manager = manager_with_node().await;
    let (app, failure, starts) = TreeApplication::new(Some(restart_policy(2, 600, 30)));
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    lose_the_tree(&failure, &manager).await;

    manager.request_shutdown().await;
    let_the_clock_run().await;

    assert_eq!(
        starts.borrow().len(),
        1,
        "no start after the shutdown request"
    );
    assert_eq!(
        manager.get_state(&ctx(), "tree").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[tokio::test(start_paused = true)]
async fn a_start_that_fails_after_a_restart_is_retried_within_the_budget() {
    let manager = manager_with_node().await;
    let (app, failure, mut starts) = TreeApplication::new(Some(restart_policy(3, 600, 2)));
    let fail_starts = app.fail_starts.clone();
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    fail_starts.store(1, std::sync::atomic::Ordering::SeqCst);

    failure.send_replace(true);
    let seen = wait_for_starts(&mut starts, 3).await;
    wait_for_state(&manager, "tree", ApplicationState::ApplicationStateRunning).await;

    assert!(
        seen[2] - seen[1] >= Duration::from_secs(4),
        "the retry waits twice the backoff"
    );
}

#[tokio::test(start_paused = true)]
async fn start_failures_that_use_up_the_budget_end_failed_as_tree_failed() {
    let manager = manager_with_node().await;
    let (app, failure, starts) = TreeApplication::new(Some(restart_policy(1, 600, 1)));
    let fail_starts = app.fail_starts.clone();
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    fail_starts.store(10, std::sync::atomic::Ordering::SeqCst);

    failure.send_replace(true);
    tokio::time::timeout(
        Duration::from_secs(600),
        wait_for_state(&manager, "tree", ApplicationState::ApplicationStateFailed),
    )
    .await
    .expect("the budget is spent");
    let_the_clock_run().await;

    assert_eq!(
        starts.borrow().len(),
        2,
        "the first start and the one restart attempt"
    );
    let again = manager.start(&ctx(), "tree").await;
    assert!(
        matches!(
            again,
            Err(ApplicationError::NotRestartable {
                cause: crate::FailureCause::TreeFailed,
                ..
            })
        ),
        "{again:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_stops_the_dependents_first_and_starts_them_after_the_application() {
    let manager = manager_with_node().await;
    let log: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let (a, failure, _) = TreeApplication::new(Some(restart_policy(2, 600, 1)));
    let (b, _, _) = TreeApplication::new(None);
    manager
        .register(&app_ctx("a"), Box::new(a.named("a", &[], &log)))
        .await
        .unwrap();
    manager
        .register(&app_ctx("b"), Box::new(b.named("b", &["a"], &log)))
        .await
        .unwrap();
    manager.start(&ctx(), "b").await.unwrap();

    failure.send_replace(true);
    // `b` is the last to start again.
    let mut changes = manager.state_changes.subscribe();
    while log.lock().unwrap().len() < 6 {
        changes.changed().await.unwrap();
    }

    assert_eq!(
        *log.lock().unwrap(),
        ["start:a", "start:b", "stop:b", "stop:a", "start:a", "start:b"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_guard_dropped_while_the_table_is_locked_settles_once_the_lock_is_free() {
    use crate::application_manager::lifecycle::TransitionGuard;
    use crate::application_manager::state::AppKey;
    let manager = manager_with_node().await;
    let log: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let (app, _, _) = TreeApplication::new(None);
    manager
        .register(&app_ctx("g"), Box::new(app.named("g", &[], &log)))
        .await
        .unwrap();
    let key = AppKey::new(TENANT, "g");
    let mut changes = manager.state_changes.subscribe();

    let held = manager.applications.write().await;
    drop(TransitionGuard::new(
        &manager,
        &key,
        ApplicationState::ApplicationStateStopped,
    ));
    let before = held.get(&key).expect("registered").state.clone();
    assert_ne!(
        before,
        ApplicationState::ApplicationStateStopped,
        "nothing settles under the lock"
    );
    drop(held);

    changes
        .changed()
        .await
        .expect("the settlement announces itself");
    assert_eq!(
        manager.get_state(&ctx(), "g").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[test]
fn a_restart_counts_each_dependent_it_cascades_to_and_not_the_failed_application() {
    let recorder = GaugeRecorder::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    metrics::with_local_recorder(&recorder, || {
        runtime.block_on(async {
            let manager = manager_with_node().await;
            let log: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
            let (a, failure, _) = TreeApplication::new(Some(restart_policy(2, 600, 1)));
            let (b, _, _) = TreeApplication::new(None);
            manager
                .register(&app_ctx("a"), Box::new(a.named("a", &[], &log)))
                .await
                .unwrap();
            manager
                .register(&app_ctx("b"), Box::new(b.named("b", &["a"], &log)))
                .await
                .unwrap();
            manager.start(&ctx(), "b").await.unwrap();

            failure.send_replace(true);
            let mut changes = manager.state_changes.subscribe();
            while log.lock().unwrap().len() < 6 {
                changes.changed().await.unwrap();
            }
        })
    });

    const NAME: &str = "plexspaces_application_cascaded_restarts_total";
    assert_eq!(
        recorder.counter(NAME, TENANT, "b"),
        Some(1.0),
        "the dependent is counted"
    );
    assert_eq!(
        recorder.counter(NAME, TENANT, "a"),
        None,
        "the failed application is not"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_fails_during_a_restart_leaves_the_application_failed_and_starts_nothing() {
    let manager = manager_with_node().await;
    let (app, failure, starts) = TreeApplication::new(Some(restart_policy(2, 600, 1)));
    let fail_stop = app.fail_stop.clone();
    manager
        .register(&app_ctx("tree"), Box::new(app))
        .await
        .unwrap();
    manager.start(&ctx(), "tree").await.unwrap();
    fail_stop.store(true, std::sync::atomic::Ordering::SeqCst);

    failure.send_replace(true);
    tokio::time::timeout(
        Duration::from_secs(60),
        wait_for_state(&manager, "tree", ApplicationState::ApplicationStateFailed),
    )
    .await
    .expect("the failed stop leaves it Failed");
    let_the_clock_run().await;

    assert_eq!(starts.borrow().len(), 1, "no restart after a failed stop");
}

#[test]
fn the_force_stop_allowance_is_a_fifth_of_the_limit_capped_at_five_seconds() {
    let cases = [
        (Duration::ZERO, Duration::ZERO),
        (Duration::from_millis(1), Duration::from_micros(200)),
        (Duration::from_millis(100), Duration::from_millis(20)),
        (Duration::from_secs(10), Duration::from_secs(2)),
        (Duration::from_secs(25), Duration::from_secs(5)),
        (Duration::from_secs(26), Duration::from_secs(5)),
        (Duration::from_secs(60), Duration::from_secs(5)),
        (Duration::MAX, Duration::from_secs(5)),
    ];
    for (limit, allowance) in cases {
        assert_eq!(force_stop_allowance(limit), allowance, "limit {limit:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_application_that_finishes_inside_its_force_stop_allowance_is_stopped() {
    let manager = manager_with_node().await;
    let limit = Duration::from_secs(10);
    // The application ends its own stop by force after its graceful budget, inside the limit.
    let takes = limit - force_stop_allowance(limit) / 2;
    manager
        .register(
            &app_ctx("slow"),
            Box::new(SlowStopApplication { takes: Some(takes) }),
        )
        .await
        .unwrap();
    manager.start(&ctx(), "slow").await.unwrap();

    manager
        .stop(&ctx(), "slow", limit)
        .await
        .expect("the application finished within the limit");

    assert_eq!(
        manager.get_state(&ctx(), "slow").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[tokio::test(start_paused = true)]
async fn an_application_that_ignores_its_limit_is_force_stopped_at_the_limit_and_ends_failed() {
    let manager = manager_with_node().await;
    let limit = Duration::from_secs(10);
    manager
        .register(
            &app_ctx("slow"),
            Box::new(SlowStopApplication { takes: None }),
        )
        .await
        .unwrap();
    manager.start(&ctx(), "slow").await.unwrap();
    let started = tokio::time::Instant::now();

    let result = manager.stop(&ctx(), "slow", limit).await;

    assert!(
        matches!(result, Err(ApplicationError::ShutdownTimeout(_))),
        "{result:?}"
    );
    assert_eq!(
        started.elapsed(),
        limit,
        "the declared limit is the whole bound"
    );
    assert_eq!(
        manager.get_state(&ctx(), "slow").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
}

#[tokio::test(start_paused = true)]
async fn an_application_that_takes_longer_than_its_limit_is_cut_at_the_limit() {
    let manager = manager_with_node().await;
    let limit = Duration::from_secs(10);
    let takes = limit + Duration::from_millis(1);
    manager
        .register(
            &app_ctx("slow"),
            Box::new(SlowStopApplication { takes: Some(takes) }),
        )
        .await
        .unwrap();
    manager.start(&ctx(), "slow").await.unwrap();
    let started = tokio::time::Instant::now();

    let result = manager.stop(&ctx(), "slow", limit).await;

    assert!(
        matches!(result, Err(ApplicationError::ShutdownTimeout(_))),
        "{result:?}"
    );
    assert_eq!(started.elapsed(), limit);
    assert_eq!(
        manager.get_state(&ctx(), "slow").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
}

#[tokio::test(start_paused = true)]
async fn the_cleanup_stop_after_a_failed_start_gets_the_cleanup_limit_less_the_allowance() {
    let manager = manager_with_node().await;
    let stop_limits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Box::new(LimitRecordingApplication {
        fail_start: true,
        stop_hangs: false,
        stop_limits: stop_limits.clone(),
    });
    manager.register(&app_ctx("limited"), app).await.unwrap();

    let started = manager.start(&ctx(), "limited").await;

    assert!(
        matches!(started, Err(ApplicationError::StartupFailed(_))),
        "{started:?}"
    );
    let cleanup = crate::application_manager::lifecycle::FAILED_START_CLEANUP_TIMEOUT;
    assert_eq!(
        *stop_limits.lock().unwrap(),
        [cleanup - force_stop_allowance(cleanup)]
    );
}

#[tokio::test(start_paused = true)]
async fn the_cleanup_stop_of_an_application_that_ignores_its_limit_ends_at_the_cleanup_limit() {
    let manager = manager_with_node().await;
    let app = Box::new(LimitRecordingApplication {
        fail_start: true,
        stop_hangs: true,
        stop_limits: Arc::default(),
    });
    manager.register(&app_ctx("limited"), app).await.unwrap();
    let started_at = tokio::time::Instant::now();

    let started = manager.start(&ctx(), "limited").await;

    assert!(
        matches!(started, Err(ApplicationError::StartupFailed(_))),
        "{started:?}"
    );
    assert_eq!(
        started_at.elapsed(),
        crate::application_manager::lifecycle::FAILED_START_CLEANUP_TIMEOUT
    );
}

#[tokio::test]
async fn test_stop_all_applications() {
    let manager = manager_with_node().await;

    // Register and start multiple applications
    for i in 1..=3 {
        let name = format!("test-app-{}", i);
        manager
            .register(&app_ctx(&name), mock_app(&name))
            .await
            .unwrap();
        manager.start(&ctx(), &name).await.unwrap();
    }

    manager.stop_all(Duration::from_secs(5)).await.unwrap();

    // Verify all stopped
    for i in 1..=3 {
        assert_eq!(
            manager.get_state(&ctx(), &format!("test-app-{}", i)).await,
            Some(ApplicationState::ApplicationStateStopped)
        );
    }

    assert!(manager.is_shutdown_requested().await);
}

#[tokio::test]
async fn test_health_check() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    let health = manager.health_check(&ctx(), "test-app").await.unwrap();
    assert_eq!(health, HealthStatus::HealthStatusHealthy);
}

/// `update_supervisor_count()` after `start()` takes the table lock and must show up in the
/// application info.
#[tokio::test]
async fn test_supervisor_count_can_be_updated_after_start() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    manager
        .update_supervisor_count(&ctx(), "test-app", 3)
        .await
        .unwrap();

    let info = manager
        .get_application_info(&ctx(), "test-app")
        .await
        .unwrap();
    let metrics = info.metrics.expect("metrics should be present");
    assert_eq!(metrics.supervisor_count, 3);
}

/// `start()` does not hold the table lock while the application starts, so an application may
/// call back into the manager from its `start()`.
#[tokio::test(start_paused = true)]
async fn test_app_start_may_reenter_manager() {
    struct MockAppWithReentrantCall {
        name: String,
        manager: Arc<ApplicationManagerImpl>,
    }

    #[async_trait]
    impl Application for MockAppWithReentrantCall {
        fn name(&self) -> &str {
            &self.name
        }
        fn version(&self) -> &str {
            "1.0"
        }
        async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
            // Paused time turns a re-entrant call that blocks on the table lock into a
            // timeout instead of a hung test.
            tokio::time::timeout(
                Duration::from_secs(5),
                self.manager.update_supervisor_count(&ctx(), &self.name, 2),
            )
            .await
            .expect("the table lock is not held during start()")
        }
        async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
            Ok(())
        }
        async fn health_check(&self) -> HealthStatus {
            HealthStatus::HealthStatusHealthy
        }
        async fn cleanup_for_undeploy(&mut self) -> Result<(), ApplicationError> {
            Ok(())
        }
    }

    let manager = Arc::new(ApplicationManagerImpl::new());
    manager.set_node_context(Arc::new(MockNode::new())).await;

    let app = Box::new(MockAppWithReentrantCall {
        name: "test-app".to_string(),
        manager: manager.clone(),
    });
    manager.register(&app_ctx("test-app"), app).await.unwrap();

    manager.start(&ctx(), "test-app").await.unwrap();
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

/// An application whose start and stop can be held open, to observe the manager meanwhile.
struct GatedApplication {
    name: String,
    /// Signalled when `start()` has begun.
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    /// `start()` returns when this fires.
    release: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[async_trait]
impl Application for GatedApplication {
    fn name(&self) -> &str {
        &self.name
    }
    fn version(&self) -> &str {
        "1.0"
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).ok();
        }
        if let Some(release) = self.release.take() {
            release.await.ok();
        }
        Ok(())
    }
    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        Ok(())
    }
}

/// Registers a gated application for `tenant` and returns the signals that observe and release
/// its start.
async fn register_gated(
    manager: &ApplicationManagerImpl,
    tenant: &str,
    name: &str,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let app = Box::new(GatedApplication {
        name: name.to_string(),
        entered: Some(entered_tx),
        release: Some(release_rx),
    });
    manager
        .register(&tenant_app_ctx(tenant, name), app)
        .await
        .unwrap();
    (entered_rx, release_tx)
}

#[tokio::test(start_paused = true)]
async fn slow_start_of_one_tenant_does_not_block_another_tenant() {
    let manager = Arc::new(manager_with_node().await);
    let (entered, release) = register_gated(&manager, "tenant-a", "slow").await;
    let starting = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start(&tenant_ctx("tenant-a"), "slow").await })
    };
    entered.await.unwrap();

    // Paused time makes a call that waits for tenant A's start fail instead of hanging.
    let other_tenant_work = async {
        let b = tenant_ctx("tenant-b");
        manager
            .register(&tenant_app_ctx("tenant-b", "fast"), mock_app("fast"))
            .await
            .unwrap();
        assert_eq!(
            manager.list_applications(&b).await,
            vec!["fast".to_string()]
        );
        assert_eq!(
            manager.health_check(&b, "fast").await.unwrap(),
            HealthStatus::HealthStatusUnhealthy
        );
        manager.start(&b, "fast").await.unwrap();
        assert_eq!(
            manager.health_check(&b, "fast").await.unwrap(),
            HealthStatus::HealthStatusHealthy
        );
        // Views of the starting application itself do not wait for it either.
        let a = tenant_ctx("tenant-a");
        assert_eq!(
            manager.get_state(&a, "slow").await,
            Some(ApplicationState::ApplicationStateStarting)
        );
        assert_eq!(
            manager.health_check(&a, "slow").await.unwrap(),
            HealthStatus::HealthStatusUnhealthy
        );
        assert!(manager.get_application_info(&a, "slow").await.is_some());
    };
    tokio::time::timeout(Duration::from_secs(5), other_tenant_work)
        .await
        .expect("tenant B must not wait for tenant A's start");

    release.send(()).unwrap();
    starting.await.unwrap().unwrap();
    assert_eq!(
        manager.get_state(&tenant_ctx("tenant-a"), "slow").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_transitions_of_the_same_application_are_rejected() {
    let manager = Arc::new(manager_with_node().await);
    let (entered, release) = register_gated(&manager, TENANT, "slow").await;
    let starting = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start(&ctx(), "slow").await })
    };
    entered.await.unwrap();

    let second_start = manager.start(&ctx(), "slow").await.unwrap_err();
    assert!(
        matches!(
            second_start,
            ApplicationError::InvalidState {
                state: ApplicationState::ApplicationStateStarting,
                ..
            }
        ),
        "{second_start:?}"
    );
    let stop = manager
        .stop(&ctx(), "slow", Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(
        matches!(stop, ApplicationError::InvalidState { .. }),
        "{stop:?}"
    );
    assert!(
        matches!(
            manager.unregister(&ctx(), "slow").await,
            Err(ApplicationError::InvalidState { .. })
        ),
        "a starting application cannot be unregistered"
    );

    release.send(()).unwrap();
    starting.await.unwrap().unwrap();
    assert_eq!(
        manager.get_state(&ctx(), "slow").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test]
async fn start_without_node_context_restores_the_previous_state() {
    let manager = ApplicationManagerImpl::new();
    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();

    assert!(
        matches!(
            manager.start(&ctx(), "test-app").await,
            Err(ApplicationError::NodeContextNotSet)
        ),
        "no node context: the start is refused"
    );
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateCreated)
    );

    manager.set_node_context(Arc::new(MockNode::new())).await;
    manager.start(&ctx(), "test-app").await.unwrap();
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test]
async fn a_start_outlives_a_caller_that_is_dropped() {
    let manager = Arc::new(manager_with_node().await);
    let (entered, release) = register_gated(&manager, TENANT, "slow").await;
    let starting = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start(&ctx(), "slow").await })
    };
    entered.await.unwrap();

    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());

    // The start runs in a task of the manager: dropping the caller does not abandon it, so the
    // application is neither stuck nor failed, and the start completes.
    assert_eq!(
        manager.get_state(&ctx(), "slow").await,
        Some(ApplicationState::ApplicationStateStarting)
    );
    let mut changes = manager.state_changes.subscribe();
    release.send(()).unwrap();
    tokio::time::timeout(plexspaces_test_utils::wait::HANG_GUARD, async {
        while manager.get_state(&ctx(), "slow").await
            != Some(ApplicationState::ApplicationStateRunning)
        {
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
}

/// An application that records when it stops.
struct OrderedApplication {
    name: String,
    stops: Arc<std::sync::Mutex<Vec<String>>>,
    fail_stop: bool,
}

#[async_trait]
impl Application for OrderedApplication {
    fn name(&self) -> &str {
        &self.name
    }
    fn version(&self) -> &str {
        "1.0"
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }
    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        self.stops.lock().unwrap().push(self.name.clone());
        if self.fail_stop {
            Err(ApplicationError::ShutdownFailed("mock failure".to_string()))
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn stop_running_stops_in_reverse_registration_order_and_counts_the_result() {
    let manager = manager_with_node().await;
    let stops = Arc::new(std::sync::Mutex::new(Vec::new()));
    for (tenant, name, fail_stop) in [
        ("tenant-a", "first", false),
        ("tenant-b", "second", true),
        ("tenant-a", "third", false),
    ] {
        let app = Box::new(OrderedApplication {
            name: name.to_string(),
            stops: stops.clone(),
            fail_stop,
        });
        manager
            .register(&tenant_app_ctx(tenant, name), app)
            .await
            .unwrap();
    }
    // Starting in another order must not change the stop order.
    for (tenant, name) in [
        ("tenant-a", "third"),
        ("tenant-a", "first"),
        ("tenant-b", "second"),
    ] {
        manager.start(&tenant_ctx(tenant), name).await.unwrap();
    }

    let report = manager.stop_running(Duration::from_secs(5)).await;

    assert_eq!(*stops.lock().unwrap(), vec!["third", "second", "first"]);
    assert_eq!(report.stopped, 2);
    assert_eq!(report.failures.len(), 1);
    assert!(
        report.failures[0].starts_with("second: "),
        "{:?}",
        report.failures
    );
}

#[tokio::test]
async fn running_application_keys_lists_every_tenants_running_applications_newest_first() {
    let manager = manager_with_node().await;
    let stops = Arc::new(std::sync::Mutex::new(Vec::new()));
    for (tenant, name) in [
        ("tenant-a", "first"),
        ("tenant-b", "second"),
        ("tenant-a", "third"),
        ("tenant-b", "never-started"),
    ] {
        let app = Box::new(OrderedApplication {
            name: name.to_string(),
            stops: stops.clone(),
            fail_stop: false,
        });
        manager
            .register(&tenant_app_ctx(tenant, name), app)
            .await
            .unwrap();
    }
    for (tenant, name) in [
        ("tenant-a", "third"),
        ("tenant-a", "first"),
        ("tenant-b", "second"),
    ] {
        manager.start(&tenant_ctx(tenant), name).await.unwrap();
    }
    let key = |tenant: &str, name: &str| (tenant.to_string(), name.to_string());

    assert_eq!(
        manager.running_application_keys().await,
        [
            key("tenant-a", "third"),
            key("tenant-b", "second"),
            key("tenant-a", "first")
        ],
        "registration order, newest first, not start order; unstarted applications are left out"
    );

    manager
        .stop(&tenant_ctx("tenant-b"), "second", Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        manager.running_application_keys().await,
        [key("tenant-a", "third"), key("tenant-a", "first")],
        "a stopped application is no longer running"
    );
    assert_eq!(
        *stops.lock().unwrap(),
        ["second"],
        "listing stopped nothing"
    );
}

#[test]
fn lifecycle_counters_are_emitted_once_per_call_under_bounded_labels() {
    let recorder = GaugeRecorder::default();

    with_gauge_recorder(&recorder, async {
        let manager = manager_with_node().await;
        manager
            .register(&app_ctx("app-a"), mock_app("app-a"))
            .await
            .unwrap();
        manager.start(&ctx(), "app-a").await.unwrap();
        manager
            .stop(&ctx(), "app-a", Duration::from_secs(5))
            .await
            .unwrap();
    });

    for name in [
        "plexspaces_application_startup_total",
        "plexspaces_application_startup_success_total",
        "plexspaces_application_shutdown_total",
        "plexspaces_application_shutdown_success_total",
    ] {
        assert_eq!(recorder.counter(name, TENANT, "app-a"), Some(1.0), "{name}");
    }
}

/// An application whose health probe never finishes.
struct HangingHealthApplication;

#[async_trait]
impl Application for HangingHealthApplication {
    fn name(&self) -> &str {
        "hanging-health"
    }
    fn version(&self) -> &str {
        "1.0.0"
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }
    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        Ok(())
    }
    async fn health_check(&self) -> HealthStatus {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn a_hung_health_probe_reads_unhealthy_and_does_not_block_a_stop() {
    let manager = manager_with_node().await;
    manager
        .register(
            &app_ctx("hanging-health"),
            Box::new(HangingHealthApplication),
        )
        .await
        .unwrap();
    manager.start(&ctx(), "hanging-health").await.unwrap();

    let health = manager
        .health_check(&ctx(), "hanging-health")
        .await
        .unwrap();
    manager
        .stop(&ctx(), "hanging-health", Duration::from_secs(5))
        .await
        .unwrap();

    assert_eq!(health, HealthStatus::HealthStatusUnhealthy);
}
