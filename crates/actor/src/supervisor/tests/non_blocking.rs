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

//! Tests that failure handling never waits on something outside the supervisor: a backoff, a
//! full event channel, or a teardown that does not finish.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::supervision::v1::SupervisorEventType;

use super::common::{create_child_spec_sync, create_test_supervisor, test_actor_id, test_actor_id_string};
use crate::actor_registry::ActorRegistrationParams;
use crate::supervisor::{RestartPolicy, SupervisionStrategy, Supervisor};
use crate::{ActorId, ActorRegistry, ActorStateHandle, MessageSender, RequestContext, RequestContextExt};

fn one_for_one(max_restarts: u32) -> SupervisionStrategy {
    SupervisionStrategy::OneForOne { max_restarts, within_seconds: 60 }
}

#[tokio::test]
async fn a_child_supervisor_in_backoff_does_not_hold_the_restart_turn() {
    const BACKOFF: Duration = Duration::from_secs(3600);
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let (parent, mut parent_events) = Supervisor::new(
        test_actor_id_string("parent"),
        one_for_one(5),
        Arc::clone(&registry),
        Arc::new(plexspaces_facet::FacetRegistry::new()),
    );
    let (child, _child_events) = Supervisor::new(
        test_actor_id_string("child-supervisor"),
        one_for_one(5),
        Arc::clone(&registry),
        Arc::new(plexspaces_facet::FacetRegistry::new()),
    );
    let (forwarded_tx, forwarded_rx) = tokio::sync::mpsc::channel(1);
    drop(forwarded_tx);
    parent
        .add_supervisor_child(
            child,
            forwarded_rx,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::ExponentialBackoff {
                initial_delay_ms: BACKOFF.as_millis() as u64,
                max_delay_ms: BACKOFF.as_millis() as u64,
                factor: 1.0,
            },
            None,
        )
        .await
        .unwrap();
    while parent_events.try_recv().is_ok() {}
    // Paused only after setup: the SQLite connect of the object registry needs real time.
    tokio::time::pause();

    let failing = parent.clone();
    let handled = tokio::spawn(async move {
        failing
            .handle_supervisor_failure(&test_actor_id_string("child-supervisor"), "boom".to_string())
            .await
    });
    // On the current-thread runtime the task runs until it waits for the backoff.
    tokio::task::yield_now().await;

    assert!(
        parent.restart_turn.try_lock().is_ok(),
        "the backoff wait must not hold the turn other failures need"
    );
    assert!(!handled.is_finished(), "the restart waits for its backoff");

    // One millisecond short of the backoff it is still waiting; the last millisecond ends it.
    // Were the task not yet waiting, its deadline would lie beyond this and the wait for it
    // below would run into the hang guard instead of passing.
    tokio::time::advance(BACKOFF - Duration::from_millis(1)).await;
    assert!(!handled.is_finished(), "the backoff has not elapsed yet");
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::time::timeout(Duration::from_secs(30), handled)
        .await
        .expect("the restart completes once its backoff elapsed")
        .unwrap()
        .unwrap();
    let mut restarted = false;
    while let Ok(event) = parent_events.try_recv() {
        restarted |= event.event_type == SupervisorEventType::SupervisorEventChildRestarted as i32;
    }
    assert!(restarted, "the child supervisor was restarted after its backoff");
}

#[tokio::test]
async fn failure_handling_does_not_wait_for_room_in_a_full_event_channel() {
    const FAILURES: usize = 60;
    let (supervisor, mut events) =
        create_test_supervisor("sup".to_string(), one_for_one(1000)).await;
    supervisor
        .add_child(create_child_spec_sync("worker".to_string(), RestartPolicy::Permanent))
        .await
        .unwrap();

    // Nobody reads the events: two per failure overflow the channel of 100 several times over.
    for _ in 0..FAILURES {
        supervisor
            .handle_failure(&test_actor_id("worker"), "boom".to_string(), None)
            .await
            .unwrap();
    }

    let mut queued = 0;
    while events.try_recv().is_ok() {
        queued += 1;
    }
    assert_eq!(queued, 100, "the channel holds its capacity; the rest was dropped");
}

#[test]
fn dropped_supervisor_events_are_counted_per_scope() {
    use crate::test_metrics::{keys, series_label_keys_async};

    let series = series_label_keys_async(async {
        let (supervisor, _events) =
            create_test_supervisor("sup".to_string(), one_for_one(1000)).await;
        for _ in 0..101 {
            supervisor.emit(SupervisorEventType::SupervisorEventChildStarted, "x".to_string());
        }
    });

    assert_eq!(
        series["plexspaces_supervisor_events_dropped_total"],
        [keys(&["tenant_id", "namespace", "event_type"])]
    );
}

/// Sender of a monitoring actor whose mailbox never accepts a message, like a remote node that
/// does not answer.
struct UnresponsiveSender;

#[async_trait]
impl MessageSender for UnresponsiveSender {
    async fn tell(
        &self,
        _ctx: &RequestContext,
        _message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        std::future::pending().await
    }

    fn tenant_id(&self) -> Option<&str> {
        Some("test-tenant")
    }

    fn local_state_handle(&self) -> Option<Arc<dyn ActorStateHandle>> {
        None
    }

    async fn set_local_state_handle(&self, _handle: Option<Arc<dyn ActorStateHandle>>) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[test]
fn a_teardown_that_never_finishes_does_not_block_the_restart() {
    use crate::test_metrics::{keys, series_label_keys_async};

    let series = series_label_keys_async(async {
        let (supervisor, _events) =
            create_test_supervisor("sup".to_string(), one_for_one(5)).await;
        supervisor
            .add_child(create_child_spec_sync("watched".to_string(), RestartPolicy::Permanent))
            .await
            .unwrap();
        let scope = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
        let observer = ActorId::new("observer", "worker", "default", "test-node").unwrap();
        supervisor
            .actor_registry
            .register_actor(
                &scope,
                ActorRegistrationParams {
                    actor_id: observer.clone(),
                    sender: Arc::new(UnresponsiveSender),
                    actor_type: "worker".to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await;
        supervisor
            .actor_registry
            .local_monitor(&scope, &test_actor_id("watched"), &observer, "monitor-1".to_string())
            .await
            .unwrap();
        // Paused only after setup: the SQLite connect of the object registry needs real time.
        tokio::time::pause();

        supervisor
            .handle_failure(&test_actor_id("watched"), "boom".to_string(), None)
            .await
            .unwrap();

        assert_eq!(supervisor.children.read().await[&test_actor_id("watched")].restart_count, 1);
    });

    assert_eq!(
        series["plexspaces_supervisor_retire_timeouts_total"],
        [keys(&["tenant_id", "namespace"])]
    );
}
