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

//! Tests of the termination watcher: how it classifies the end of an actor task and when it
//! cleans up.

use plexspaces_proto::actor_lifecycle_event::EventType;

use super::termination_watch::{classify_termination, TerminationOutcome};
use crate::{ActorId, ExitReason};

fn actor_id() -> ActorId {
    ActorId::new("a", "worker", "ns", "node1").unwrap()
}

fn event_type(outcome: &TerminationOutcome) -> EventType {
    outcome.event.event_type.clone().expect("event type")
}

#[tokio::test]
async fn a_task_that_returns_is_a_normal_termination() {
    let outcome = classify_termination("t1", &actor_id(), Ok(()), None);
    assert_eq!(outcome.exit_reason, ExitReason::Normal);
    assert_eq!(outcome.event.actor_id, actor_id().to_string());
    assert_eq!(outcome.event.tenant_id, "t1");
    assert!(matches!(event_type(&outcome), EventType::Terminated(t) if t.reason == "normal"));
}

#[tokio::test]
async fn a_stored_exit_reason_wins_over_the_task_result() {
    let stored = ExitReason::Error("linked actor died".to_string());
    let outcome = classify_termination("t1", &actor_id(), Ok(()), Some(stored.clone()));
    assert_eq!(outcome.exit_reason, stored);
    assert!(matches!(event_type(&outcome), EventType::Terminated(_)));
}

#[tokio::test]
async fn a_panicking_task_is_a_failure_carrying_the_panic_message() {
    let result = tokio::spawn(async { panic!("boom") }).await;
    let outcome = classify_termination("t1", &actor_id(), result, None);
    assert_eq!(
        outcome.exit_reason,
        ExitReason::Error("panic: boom".to_string())
    );
    match event_type(&outcome) {
        EventType::Failed(failed) => {
            assert_eq!(failed.error, "panic: boom");
            assert_eq!(failed.stack_trace, "Error: panic: boom");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn an_aborted_task_is_a_killed_termination() {
    let handle = tokio::spawn(std::future::pending::<()>());
    handle.abort();
    let outcome = classify_termination("t1", &actor_id(), handle.await, None);
    assert_eq!(outcome.exit_reason, ExitReason::Killed);
    assert!(matches!(event_type(&outcome), EventType::Terminated(t) if t.reason == "killed"));
}

#[tokio::test]
async fn a_panic_message_that_reads_like_a_keyword_stays_an_error() {
    // The watcher builds the reason from the task result, not by re-parsing text.
    let stored = ExitReason::Error("normal".to_string());
    let outcome = classify_termination("t1", &actor_id(), Ok(()), Some(stored.clone()));
    assert_eq!(outcome.exit_reason, stored);
}

mod watcher {
    use std::sync::Arc;

    use async_trait::async_trait;
    use plexspaces_proto::common::v1::Message;
    use plexspaces_proto::v1::actor::ActorState;
    use tokio::sync::{mpsc, oneshot, RwLock};

    use crate::recording_sender::RecordingSender;

    use super::super::{ActorRegistrationParams, ActorRegistry, WatchedActor};
    use crate::{
        ActorId, ActorStateHandle, ExitReason, MessageSender, RequestContext, RequestContextExt,
    };

    struct Handle;

    #[async_trait]
    impl ActorStateHandle for Handle {
        async fn actor_state(&self) -> ActorState {
            ActorState::ActorStateActive
        }

        async fn stop_actor(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }
    }

    fn scope(tenant: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
    }

    fn id() -> ActorId {
        ActorId::new("a", "worker", "ns", "test-node").unwrap()
    }

    fn watcher_id() -> ActorId {
        ActorId::new("watcher", "observer", "ns", "test-node").unwrap()
    }

    async fn register_sender(
        registry: &ActorRegistry,
        actor_id: ActorId,
        tenant: &str,
        sender: Arc<RecordingSender>,
    ) {
        registry
            .register_actor(
                &scope(tenant),
                ActorRegistrationParams {
                    actor_id,
                    sender,
                    actor_type: "worker".to_string(),
                    config: None,
                    instance: Some(Arc::new(Handle)),
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }

    async fn register(registry: &ActorRegistry, tenant: &str) -> Arc<RecordingSender> {
        let (sender, _deliveries) = RecordingSender::new(tenant);
        register_sender(registry, id(), tenant, sender.clone()).await;
        sender
    }

    /// An actor task that ends when the returned sender fires.
    fn task() -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let (end, ended) = oneshot::channel::<()>();
        (
            end,
            tokio::spawn(async move {
                ended.await.ok();
            }),
        )
    }

    fn watched(tenant: &str, join_handle: tokio::task::JoinHandle<()>) -> WatchedActor {
        WatchedActor {
            scope: scope(tenant),
            actor_id: id(),
            join_handle,
            exit_reason: Arc::new(RwLock::new(None)),
        }
    }

    /// Registers a monitoring actor that reports its messages, and monitors `id()` from it.
    async fn monitor_from_observer(
        registry: &ActorRegistry,
        tenant: &str,
    ) -> mpsc::UnboundedReceiver<Message> {
        let (sender, rx) = RecordingSender::new(tenant);
        register_sender(registry, watcher_id(), tenant, sender).await;
        registry
            .local_monitor(&scope(tenant), &id(), &watcher_id(), "ref-1".to_string())
            .await
            .unwrap();
        rx
    }

    #[tokio::test]
    async fn an_actor_that_ends_on_its_own_is_torn_down_and_its_watcher_removed() {
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        let (end, task) = task();
        let exit = registry.watch_actor_termination(watched("t1", task)).await;
        assert_eq!(registry.armed_watchers(), 1);

        end.send(()).unwrap();
        let exit = exit.await.unwrap();

        assert_eq!(exit.reason, ExitReason::Normal);
        assert!(!exit.requested);
        assert!(registry.lookup_actor(&scope("t1"), &id()).await.is_none());
        assert_eq!(registry.armed_watchers(), 0);
    }

    #[tokio::test]
    async fn a_terminated_actor_is_unregistered_from_the_object_registry() {
        use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};

        let objects = crate::in_memory_object_registry().await;
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            objects.clone(),
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
        let object_id = id().to_string();
        objects
            .register(
                &ctx,
                ObjectRegistration {
                    object_type: ObjectType::ObjectTypeActor as i32,
                    object_id: object_id.clone(),
                    object_name: "worker/a".to_string(),
                    object_category: "worker".to_string(),
                    node_id: "test-node".to_string(),
                    grpc_address: "http://test-node:8000".to_string(),
                    tenant_id: "t1".to_string(),
                    namespace: "ns".to_string(),
                    health_status: HealthStatus::HealthStatusHealthy as i32,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(objects
            .lookup_full(&ctx, ObjectType::ObjectTypeActor, &object_id)
            .await
            .unwrap()
            .is_some());
        let (end, task) = task();
        let exit = registry.watch_actor_termination(watched("t1", task)).await;

        end.send(()).unwrap();
        exit.await.unwrap();

        assert!(objects
            .lookup_full(&ctx, ObjectType::ObjectTypeActor, &object_id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn a_crashing_actor_reports_the_panic_and_its_monitors_get_down() {
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        let mut downs = monitor_from_observer(&registry, "t1").await;
        let (crash, ended) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            ended.await.ok();
            panic!("boom");
        });
        let exit = registry.watch_actor_termination(watched("t1", task)).await;

        crash.send(()).unwrap();
        let exit = exit.await.unwrap();

        assert_eq!(exit.reason, ExitReason::Error("panic: boom".to_string()));
        assert!(!exit.requested);
        let down = downs.recv().await.unwrap();
        assert_eq!(down.message_type, "__DOWN__");
        assert_eq!(down.headers["down_reason"], "panic: boom");
        assert!(registry.lookup_actor(&scope("t1"), &id()).await.is_none());
    }

    #[tokio::test]
    async fn a_requested_stop_supplies_the_reason_and_monitors_hear_it_once() {
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        let mut downs = monitor_from_observer(&registry, "t1").await;
        let (end, task) = task();
        let exit = registry.watch_actor_termination(watched("t1", task)).await;

        let ticket = registry.request_stop(&scope("t1"), &id(), ExitReason::Shutdown);
        assert!(ticket.is_some());
        end.send(()).unwrap();
        registry
            .complete_stop(&scope("t1"), &id(), ticket, ExitReason::Shutdown)
            .await;

        let exit = exit.await.unwrap();
        assert!(exit.requested);
        assert_eq!(exit.reason, ExitReason::Shutdown);
        assert!(registry.lookup_actor(&scope("t1"), &id()).await.is_none());
        assert_eq!(registry.armed_watchers(), 0);
        let down = downs.recv().await.unwrap();
        assert_eq!(down.headers["down_reason"], "shutdown");
        // A second teardown (the stop path finding the cleanup done) delivers nothing more.
        registry
            .complete_stop(&scope("t1"), &id(), None, ExitReason::Shutdown)
            .await;
        assert!(matches!(
            downs.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn the_first_stop_request_wins() {
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        let (end, task) = task();
        let exit = registry.watch_actor_termination(watched("t1", task)).await;

        registry.request_stop(&scope("t1"), &id(), ExitReason::Shutdown);
        registry.request_stop(&scope("t1"), &id(), ExitReason::Killed);
        end.send(()).unwrap();

        assert_eq!(exit.await.unwrap().reason, ExitReason::Shutdown);
    }

    #[tokio::test]
    async fn stopping_an_actor_without_a_watcher_tears_it_down_directly() {
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        let mut downs = monitor_from_observer(&registry, "t1").await;

        let ticket = registry.request_stop(&scope("t1"), &id(), ExitReason::Shutdown);
        assert!(ticket.is_none());
        registry
            .complete_stop(&scope("t1"), &id(), ticket, ExitReason::Shutdown)
            .await;

        assert!(registry.lookup_actor(&scope("t1"), &id()).await.is_none());
        assert_eq!(
            downs.recv().await.unwrap().headers["down_reason"],
            "shutdown"
        );
        assert_eq!(registry.armed_watchers(), 0);
    }

    #[tokio::test]
    async fn a_stop_in_one_tenant_leaves_the_actor_of_another_tenant_alone() {
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        register(&registry, "t2").await;
        let (end_a, task_a) = task();
        let (_end_b, task_b) = task();
        let exit_a = registry
            .watch_actor_termination(watched("t1", task_a))
            .await;
        let _exit_b = registry
            .watch_actor_termination(watched("t2", task_b))
            .await;

        let ticket = registry.request_stop(&scope("t1"), &id(), ExitReason::Shutdown);
        end_a.send(()).unwrap();
        registry
            .complete_stop(&scope("t1"), &id(), ticket, ExitReason::Shutdown)
            .await;
        exit_a.await.unwrap();

        assert!(registry.lookup_actor(&scope("t1"), &id()).await.is_none());
        assert!(registry.lookup_actor(&scope("t2"), &id()).await.is_some());
        assert_eq!(registry.armed_watchers(), 1);
    }

    #[tokio::test]
    async fn a_replacement_registered_before_the_old_task_ends_survives_the_old_watcher() {
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        let mut downs = monitor_from_observer(&registry, "t1").await;
        let (end, task) = task();
        let exit = registry.watch_actor_termination(watched("t1", task)).await;

        // A restart registers the replacement before the old task is observed ending.
        let replacement = register(&registry, "t1").await;
        end.send(()).unwrap();
        exit.await.unwrap();

        let current = registry
            .lookup_actor(&scope("t1"), &id())
            .await
            .expect("registered");
        let replacement: Arc<dyn MessageSender> = replacement;
        assert!(
            Arc::ptr_eq(&current, &replacement),
            "the replacement stays registered"
        );
        assert_eq!(
            registry
                .discover_actors_by_type(&scope("t1"), "worker")
                .await
                .len(),
            2,
            "the type index keeps the replacement (and the observer)"
        );
        assert_eq!(
            downs.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
            "the new instance's monitors are untouched"
        );
    }

    #[tokio::test]
    async fn a_restart_triggered_by_the_exit_report_is_not_undone_by_the_old_watcher() {
        let registry = Arc::new(ActorRegistry::new(
            "test-node".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        ));
        register(&registry, "t1").await;
        let (end, first) = task();
        let exit = registry.watch_actor_termination(watched("t1", first)).await;

        end.send(()).unwrap();
        // The exit is reported after the teardown, so a supervisor that restarts on the report
        // registers into a free id and nothing of the old watcher runs afterwards.
        exit.await.unwrap();
        assert!(registry.lookup_actor(&scope("t1"), &id()).await.is_none());
        let replacement = register(&registry, "t1").await;
        let (_end, second) = task();
        let _exit = registry
            .watch_actor_termination(watched("t1", second))
            .await;

        let current = registry
            .lookup_actor(&scope("t1"), &id())
            .await
            .expect("registered");
        let replacement: Arc<dyn MessageSender> = replacement;
        assert!(Arc::ptr_eq(&current, &replacement));
        assert_eq!(registry.armed_watchers(), 1);
    }
}
