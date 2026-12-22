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

//! Tests of supervisor shutdown.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_test_utils::faulty_object_registry::{FaultyObjectRegistry, NullObjectRegistry};

use super::common::{
    create_child_spec_sync, create_child_spec_with, create_test_supervisor,
    create_test_supervisor_with, next_event, test_actor_id,
};
use crate::supervisor::{RestartPolicy, StopTaskFailure, SupervisionStrategy, SupervisorError};
use crate::{Actor, ActorContext, ActorError, BehaviorType, ExitReason};

/// Upper bound for a shutdown that should finish at once; only reached when the supervisor is
/// broken.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);

/// Behavior whose cleanup yields between its start and end marks, so a stop that overlaps
/// another child's stop interleaves the marks.
struct MarksStopSpan {
    name: &'static str,
    marks: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl Actor for MarksStopSpan {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        self.marks
            .lock()
            .unwrap()
            .push(format!("start-{}", self.name));
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        self.marks
            .lock()
            .unwrap()
            .push(format!("end-{}", self.name));
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("MarksStopSpan".to_string())
    }
}

#[tokio::test]
async fn workers_stop_one_at_a_time_newest_first() {
    let (mut supervisor, _event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let marks = Arc::new(std::sync::Mutex::new(Vec::new()));
    for name in ["db", "cache", "api"] {
        let marks = Arc::clone(&marks);
        let spec = create_child_spec_with(name.to_string(), RestartPolicy::Permanent, move || {
            Box::new(MarksStopSpan {
                name,
                marks: Arc::clone(&marks),
            })
        });
        supervisor.add_child(spec).await.unwrap();
    }

    tokio::time::timeout(SHUTDOWN_TIMEOUT, supervisor.shutdown())
        .await
        .unwrap()
        .unwrap();

    // A worker that depends on an older one is gone before the older one starts stopping.
    assert_eq!(
        *marks.lock().unwrap(),
        [
            "start-api",
            "end-api",
            "start-cache",
            "end-cache",
            "start-db",
            "end-db"
        ]
    );
}

#[tokio::test]
async fn test_shutdown() {
    let (mut supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add multiple children (reduced to 2 for faster tests)
    for i in 0..2 {
        let id = format!("child-{}", i);
        let spec = create_child_spec_sync(id.clone(), RestartPolicy::Permanent);

        supervisor.add_child(spec).await.unwrap();
        let _ = next_event(&mut event_rx).await; // ChildStarted
    }

    // Shutdown all children
    supervisor.shutdown().await.unwrap();

    // Should get ChildStopped for all 2 children
    for _ in 0..2 {
        let event = next_event(&mut event_rx).await.unwrap();
        assert_eq!(
            event.event_type,
            plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildStopped
                as i32,
            "Expected ChildStopped event"
        );
    }
}

fn child_scope() -> crate::RequestContext {
    use crate::RequestContextExt;
    // The test children run in this tenant (see `create_child_spec_sync`).
    crate::RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string())
}

#[tokio::test]
async fn shutdown_removes_the_children_from_the_actor_registry() {
    let (mut supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let child = super::common::test_actor_id("child-0");
    supervisor
        .add_child(create_child_spec_sync(
            "child-0".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    let _ = next_event(&mut event_rx).await; // ChildStarted
    let registry = std::sync::Arc::clone(&supervisor.actor_registry);
    assert!(registry.is_actor_activated(&child_scope(), &child).await);

    supervisor.shutdown().await.unwrap();

    assert!(
        !registry.is_actor_activated(&child_scope(), &child).await,
        "a stopped child must not stay registered"
    );
    assert!(!registry.is_actor_registered(&child_scope(), &child).await);
}

#[tokio::test]
async fn remove_child_stops_it_and_unregisters_it() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let child = super::common::test_actor_id("child-0");
    supervisor
        .add_child(create_child_spec_sync(
            "child-0".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    let _ = next_event(&mut event_rx).await; // ChildStarted
    let registry = std::sync::Arc::clone(&supervisor.actor_registry);
    let supervisor_id: crate::ActorId = supervisor.id.clone().into();
    assert_eq!(
        registry.get_children(&child_scope(), &supervisor_id).await,
        vec![child.clone()]
    );

    supervisor.remove_child(&child).await.unwrap();

    assert!(!registry.is_actor_registered(&child_scope(), &child).await);
    assert!(registry
        .get_children(&child_scope(), &supervisor_id)
        .await
        .is_empty());
    let again = supervisor.remove_child(&child).await;
    assert!(
        matches!(&again, Err(crate::supervisor::SupervisorError::ChildNotFound(id)) if *id == child),
        "already removed: {again:?}"
    );
}

/// Behavior whose cleanup panics.
struct PanicsOnTerminate;

#[async_trait]
impl Actor for PanicsOnTerminate {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        panic!("the cleanup panicked");
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("PanicsOnTerminate".to_string())
    }
}

/// A supervisor over a no-I/O registry that panics when `victim` is removed.
///
/// The removal panics first in the actor's termination watcher (a task of its own) and again in
/// the supervisor's stop task, which then tears down without the watcher; only that second panic
/// reaches the supervisor. (An actor's `terminate` runs in the actor's teardown task, which
/// contains a panic: see `a_panic_in_a_childs_terminate_is_contained_by_its_own_teardown`.)
fn supervisor_over_stub_registry(
    id: &str,
    victim: &'static str,
) -> (
    crate::supervisor::Supervisor,
    tokio::sync::mpsc::Receiver<crate::supervisor::SupervisorEvent>,
) {
    // No I/O, so the tests below run on a paused clock.
    let registry = Arc::new(
        FaultyObjectRegistry::over(Arc::new(NullObjectRegistry)).panicking_unregister_of(victim),
    );
    create_test_supervisor_with(
        id.to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        registry,
    )
}

#[tokio::test(start_paused = true)]
async fn a_panic_in_a_stop_task_is_an_error_and_the_other_children_still_stop() {
    let (mut supervisor, _events) = supervisor_over_stub_registry("test-supervisor", "panicking");
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&finished);
    let healthy =
        create_child_spec_with("healthy".to_string(), RestartPolicy::Permanent, move || {
            Box::new(SlowTerminate {
                takes: Duration::ZERO,
                finished: Arc::clone(&flag),
            })
        });
    let panicking =
        create_child_spec_with("panicking".to_string(), RestartPolicy::Permanent, || {
            Box::new(SlowTerminate {
                takes: Duration::ZERO,
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            })
        });
    supervisor.add_child(healthy).await.unwrap();
    supervisor.add_child(panicking).await.unwrap();

    let outcome = supervisor.shutdown().await;

    assert!(
        matches!(
            outcome,
            Err(SupervisorError::ShutdownTaskFailed(
                StopTaskFailure::Panicked
            ))
        ),
        "{outcome:?}"
    );
    assert!(
        finished.load(std::sync::atomic::Ordering::SeqCst),
        "the other child was stopped"
    );
}

#[tokio::test]
async fn a_panic_in_a_childs_terminate_is_contained_by_its_own_teardown() {
    let (mut supervisor, _events) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let panicking =
        create_child_spec_with("panicking".to_string(), RestartPolicy::Permanent, || {
            Box::new(PanicsOnTerminate)
        });
    supervisor.add_child(panicking).await.unwrap();

    let outcome = supervisor.shutdown().await;

    assert!(
        outcome.is_ok(),
        "the actor's teardown task contains the panic: {outcome:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_panic_in_a_child_supervisors_stop_task_reaches_the_root() {
    // The root has no actor of its own, so its registry never panics; it is built the same way
    // because the SQLite-backed test registry does not start on a paused clock.
    let (mut root, _events) = supervisor_over_stub_registry("root", "panicking");
    let (child, _child_events) = supervisor_over_stub_registry("child", "panicking");
    let panicking =
        create_child_spec_with("panicking".to_string(), RestartPolicy::Permanent, || {
            Box::new(SlowTerminate {
                takes: Duration::ZERO,
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            })
        });
    child.add_child(panicking).await.unwrap();
    let (forwarded_tx, forwarded_rx) = tokio::sync::mpsc::channel(1);
    drop(forwarded_tx);
    root.add_supervisor_child(
        child,
        forwarded_rx,
        plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
        RestartPolicy::Permanent,
        None,
    )
    .await
    .unwrap();

    let outcome = root.shutdown().await;

    assert!(
        matches!(
            outcome,
            Err(SupervisorError::ShutdownTaskFailed(
                StopTaskFailure::Panicked
            ))
        ),
        "{outcome:?}"
    );
}

/// Behavior whose cleanup takes `takes` and records that it ran to the end.
struct SlowTerminate {
    takes: Duration,
    finished: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl Actor for SlowTerminate {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        tokio::time::sleep(self.takes).await;
        self.finished
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("SlowTerminate".to_string())
    }
}

/// Behavior whose cleanup waits for the test, then reports that it ran to the end.
struct GatedCleanup {
    release: Option<tokio::sync::oneshot::Receiver<()>>,
    finished: Option<tokio::sync::oneshot::Sender<()>>,
}

#[async_trait]
impl Actor for GatedCleanup {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        if let Some(release) = self.release.take() {
            let _ = release.await;
        }
        if let Some(finished) = self.finished.take() {
            let _ = finished.send(());
        }
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("GatedCleanup".to_string())
    }
}

/// Shuts down a supervisor (with `default_timeout` if given) whose one child is built by
/// `behavior`. Time is paused once the child runs, so the cleanup and the supervisor's timeout
/// race on virtual time only.
async fn shutdown_with_child(
    default_timeout: Option<Duration>,
    behavior: impl Fn() -> Box<dyn Actor> + Send + Sync + 'static,
) {
    let (supervisor, _events) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let mut supervisor = match default_timeout {
        Some(timeout) => supervisor.with_default_shutdown_timeout(timeout),
        None => supervisor,
    };
    // Without a budget of its own the child is bounded by the supervisor's default timeout.
    let spec = create_child_spec_with("slow".to_string(), RestartPolicy::Permanent, behavior)
        .with_shutdown(crate::child_spec::ShutdownSpec::Infinity);
    supervisor.add_child(spec).await.unwrap();

    tokio::time::pause();
    supervisor.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_default_shutdown_timeout_covers_a_full_graceful_actor_stop() {
    let (supervisor, _rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    assert_eq!(
        supervisor.default_shutdown_timeout(),
        crate::actor_instance::MAX_GRACEFUL_STOP
    );

    let almost_the_whole_stop = crate::actor_instance::MAX_GRACEFUL_STOP - Duration::from_secs(1);
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let child_finished = Arc::clone(&finished);
    shutdown_with_child(None, move || {
        Box::new(SlowTerminate {
            takes: almost_the_whole_stop,
            finished: Arc::clone(&child_finished),
        })
    })
    .await;
    assert!(
        finished.load(std::sync::atomic::Ordering::SeqCst),
        "a cleanup that takes nearly the longest graceful stop must be waited for"
    );
}

#[tokio::test]
async fn a_shorter_default_shutdown_timeout_stops_the_wait_but_not_the_cleanup() {
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    let gates = std::sync::Mutex::new(Some((release_rx, finished_tx)));

    // The cleanup is held shut, so the supervisor's timeout is what ends its wait.
    shutdown_with_child(Some(Duration::from_secs(2)), move || {
        let (release, finished) = gates.lock().unwrap().take().expect("the child starts once");
        Box::new(GatedCleanup {
            release: Some(release),
            finished: Some(finished),
        })
    })
    .await;

    // The teardown belongs to the actor, not to the waiting supervisor: once it can go on it
    // runs to its end.
    release_tx.send(()).unwrap();
    finished_rx
        .await
        .expect("the cleanup was not cut short by the supervisor giving up");
}

#[tokio::test]
async fn a_child_deadline_is_its_own_budget_but_never_past_the_shared_deadline() {
    let (supervisor, _rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    tokio::time::pause();
    let now = tokio::time::Instant::now();
    let shared = now + Duration::from_secs(10);
    let default = crate::actor_instance::MAX_GRACEFUL_STOP;

    // Unset ("infinity") is the default budget, cut at the shared deadline.
    assert_eq!(supervisor.child_deadline(shared, None), shared);
    assert_eq!(
        supervisor.child_deadline(now + default * 2, None),
        now + default
    );
    // An own timeout counts from now, and a longer one or an overflowing one is cut as well.
    assert_eq!(
        supervisor.child_deadline(shared, Some(Duration::from_secs(3))),
        now + Duration::from_secs(3)
    );
    assert_eq!(
        supervisor.child_deadline(shared, Some(Duration::from_secs(30))),
        shared
    );
    assert_eq!(
        supervisor.child_deadline(shared, Some(Duration::MAX)),
        shared
    );
}

#[tokio::test]
async fn the_graceful_wait_for_a_hung_child_ends_exactly_at_its_deadline() {
    let (supervisor, _rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    supervisor
        .add_child(super::common::hung_child_spec("hung"))
        .await
        .unwrap();
    let id = test_actor_id("hung");
    let (actor, handle) = {
        let children = supervisor.children.read().await;
        (
            std::sync::Arc::clone(&children[&id].actor),
            children[&id].handle.clone(),
        )
    };
    tokio::time::pause();
    let started = tokio::time::Instant::now();

    supervisor
        .stop_with_timeout(&id, &actor, handle, started + Duration::from_secs(10))
        .await;

    // The timer wheel rounds up to the millisecond.
    assert_eq!(started.elapsed().as_secs(), 10, "{:?}", started.elapsed());
}

/// A hung child of a child supervisor is cut at the root's deadline, not at the child
/// supervisor's own 40 s default: the subtree shares the one deadline.
#[tokio::test(start_paused = true)]
async fn a_child_supervisor_stops_by_the_deadline_of_the_root() {
    // Registry stubs without I/O: the SQLite-backed one does not start on a paused clock.
    let (root, _events) = supervisor_over_stub_registry("root", "never");
    let (child, _child_events) = supervisor_over_stub_registry("child", "never");
    child
        .add_child(super::common::hung_child_spec("hung"))
        .await
        .unwrap();
    let (_forwarded_tx, forwarded_rx) = tokio::sync::mpsc::channel(1);
    root.add_supervisor_child(
        child,
        forwarded_rx,
        plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
        RestartPolicy::Permanent,
        None,
    )
    .await
    .unwrap();
    let started = tokio::time::Instant::now();

    root.shutdown_by(started + Duration::from_secs(10))
        .await
        .unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

/// A child supervisor that cannot be locked by its deadline was not stopped; that is an error,
/// not a clean shutdown.
#[tokio::test(start_paused = true)]
async fn a_child_supervisor_busy_at_the_deadline_is_a_failed_shutdown() {
    let (root, _events) = supervisor_over_stub_registry("root", "never");
    let (child, _child_events) = supervisor_over_stub_registry("child", "never");
    let (_forwarded_tx, forwarded_rx) = tokio::sync::mpsc::channel(1);
    root.add_supervisor_child(
        child,
        forwarded_rx,
        plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
        RestartPolicy::Permanent,
        None,
    )
    .await
    .unwrap();
    let held = {
        let children = root.child_supervisors.read().await;
        std::sync::Arc::clone(&children.values().next().unwrap().supervisor)
    };
    let _busy = held.write().await;

    let outcome = root
        .shutdown_by(tokio::time::Instant::now() + Duration::from_secs(1))
        .await;

    assert!(
        matches!(
            outcome,
            Err(SupervisorError::ShutdownTaskFailed(
                StopTaskFailure::SupervisorBusy
            ))
        ),
        "{outcome:?}"
    );
}

/// Supervisor series are labelled by tenant and namespace only; the supervisor and child ids
/// (one new value per child) never become labels.
#[test]
fn supervisor_series_carry_exactly_tenant_and_namespace() {
    use crate::test_metrics::{keys, series_label_keys_async};

    let series = series_label_keys_async(async {
        let (mut supervisor, _events) = create_test_supervisor(
            "labelled-supervisor".to_string(),
            SupervisionStrategy::OneForOne {
                max_restarts: 5,
                within_seconds: 60,
            },
        )
        .await;
        for name in ["child-a", "child-b"] {
            supervisor
                .add_child(create_child_spec_sync(
                    name.to_string(),
                    RestartPolicy::Permanent,
                ))
                .await
                .unwrap();
        }
        supervisor
            .handle_failure(&test_actor_id("child-a"), "boom".to_string(), None)
            .await
            .unwrap();
        supervisor.shutdown().await.unwrap();
    });

    let scope = keys(&["tenant_id", "namespace"]);
    for name in [
        "plexspaces_supervisor_child_started_total",
        "plexspaces_supervisor_child_restarted_total",
        "plexspaces_supervisor_child_shutdown_total",
    ] {
        assert_eq!(series[name], [scope.clone()], "{name}");
    }
    assert!(
        series.values().all(|key_sets| key_sets
            .iter()
            .all(|k| !k.contains(&"supervisor_id".to_string())
                && !k.contains(&"child_id".to_string()))),
        "{series:?}"
    );
}

#[test]
fn a_failed_stop_task_has_its_own_proto_code_and_a_payload_free_text() {
    use plexspaces_proto::actor::v1::SupervisorErrorCode;
    for cause in [
        StopTaskFailure::Panicked,
        StopTaskFailure::Cancelled,
        StopTaskFailure::SupervisorBusy,
    ] {
        let error = SupervisorError::ShutdownTaskFailed(cause);
        assert_eq!(
            error.code(),
            SupervisorErrorCode::SupervisorErrorShutdownTaskFailed
        );
        assert_eq!(error.to_string(), format!("Shutdown task failed: {cause}"));
    }
}

/// Behavior that appends its name to `order` when it is stopped.
struct RecordsStop {
    name: &'static str,
    order: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl Actor for RecordsStop {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        self.order.lock().unwrap().push(self.name);
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("RecordsStop".to_string())
    }
}

#[tokio::test]
async fn children_stop_newest_first_across_workers_and_child_supervisors() {
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recording = |name: &'static str| {
        let order = Arc::clone(&order);
        create_child_spec_with(name.to_string(), RestartPolicy::Permanent, move || {
            Box::new(RecordsStop {
                name,
                order: Arc::clone(&order),
            })
        })
    };
    let strategy = SupervisionStrategy::OneForOne {
        max_restarts: 3,
        within_seconds: 60,
    };
    let (mut root, _root_events) =
        create_test_supervisor("root".to_string(), strategy.clone()).await;
    let (db, db_events) = create_test_supervisor("db".to_string(), strategy).await;
    db.add_child(recording("db-worker")).await.unwrap();
    // Start order: the "db" child supervisor, then the "api" worker.
    root.add_supervisor_child(
        db,
        db_events,
        plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
        RestartPolicy::Permanent,
        None,
    )
    .await
    .unwrap();
    root.add_child(recording("api")).await.unwrap();

    root.shutdown().await.unwrap();

    assert_eq!(*order.lock().unwrap(), ["api", "db-worker"]);
}
