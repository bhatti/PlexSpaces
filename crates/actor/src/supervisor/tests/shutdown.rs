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

use super::common::{
    create_child_spec_sync, create_child_spec_with, create_test_supervisor, next_event,
    test_actor_id,
};
use crate::supervisor::{RestartPolicy, SupervisionStrategy};
use crate::{Actor, ActorContext, ActorError, BehaviorType, ExitReason};

/// Upper bound for a shutdown that should finish at once; only reached when the supervisor is
/// broken.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);

/// Behavior whose cleanup finishes only once every child sharing the barrier is cleaning up.
struct RendezvousOnTerminate(Arc<tokio::sync::Barrier>);

#[async_trait]
impl Actor for RendezvousOnTerminate {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    async fn terminate(&mut self, _ctx: &ActorContext, _reason: &ExitReason) -> Result<(), ActorError> {
        self.0.wait().await;
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("RendezvousOnTerminate".to_string())
    }
}

#[tokio::test]
async fn children_stop_concurrently_so_a_slow_child_does_not_add_to_the_others() {
    const CHILDREN: u32 = 4;
    let (mut supervisor, _event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne { max_restarts: 3, within_seconds: 60 },
    )
    .await;
    // No child can finish its cleanup before all of them are cleaning up at once, so stopping
    // them one after another never completes.
    let rendezvous = Arc::new(tokio::sync::Barrier::new(CHILDREN as usize));
    for i in 0..CHILDREN {
        let rendezvous = Arc::clone(&rendezvous);
        let spec = create_child_spec_with(format!("slow-{i}"), RestartPolicy::Permanent, move || {
            Box::new(RendezvousOnTerminate(Arc::clone(&rendezvous)))
        });
        supervisor.add_child(spec).await.unwrap();
    }

    tokio::time::timeout(SHUTDOWN_TIMEOUT, supervisor.shutdown())
        .await
        .expect("the children stopped concurrently")
        .unwrap();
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
        .add_child(create_child_spec_sync("child-0".to_string(), RestartPolicy::Permanent))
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
        .add_child(create_child_spec_sync("child-0".to_string(), RestartPolicy::Permanent))
        .await
        .unwrap();
    let _ = next_event(&mut event_rx).await; // ChildStarted
    let registry = std::sync::Arc::clone(&supervisor.actor_registry);
    let supervisor_id: crate::ActorId = supervisor.id.clone().into();
    assert_eq!(registry.get_children(&child_scope(), &supervisor_id).await, vec![child.clone()]);

    supervisor.remove_child(&child).await.unwrap();

    assert!(!registry.is_actor_registered(&child_scope(), &child).await);
    assert!(registry.get_children(&child_scope(), &supervisor_id).await.is_empty());
    assert!(supervisor.remove_child(&child).await.is_err(), "already removed");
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

    async fn terminate(&mut self, _ctx: &ActorContext, _reason: &ExitReason) -> Result<(), ActorError> {
        tokio::time::sleep(self.takes).await;
        self.finished.store(true, std::sync::atomic::Ordering::SeqCst);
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

    async fn terminate(&mut self, _ctx: &ActorContext, _reason: &ExitReason) -> Result<(), ActorError> {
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
        SupervisionStrategy::OneForOne { max_restarts: 3, within_seconds: 60 },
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
        SupervisionStrategy::OneForOne { max_restarts: 3, within_seconds: 60 },
    )
    .await;
    assert_eq!(
        supervisor.default_shutdown_timeout,
        crate::actor_instance::MAX_GRACEFUL_STOP
    );

    let almost_the_whole_stop = crate::actor_instance::MAX_GRACEFUL_STOP - Duration::from_secs(1);
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let child_finished = Arc::clone(&finished);
    shutdown_with_child(None, move || {
        Box::new(SlowTerminate { takes: almost_the_whole_stop, finished: Arc::clone(&child_finished) })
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
        Box::new(GatedCleanup { release: Some(release), finished: Some(finished) })
    })
    .await;

    // The teardown belongs to the actor, not to the waiting supervisor: once it can go on it
    // runs to its end.
    release_tx.send(()).unwrap();
    finished_rx.await.expect("the cleanup was not cut short by the supervisor giving up");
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
                .add_child(create_child_spec_sync(name.to_string(), RestartPolicy::Permanent))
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
        series.values().all(|key_sets| key_sets.iter().all(|k| !k.contains(&"supervisor_id".to_string()) && !k.contains(&"child_id".to_string()))),
        "{series:?}"
    );
}
