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

//! Tests of adding, removing and listing children.

use std::sync::Arc;

use super::common::{
    create_child_spec_sync, create_test_supervisor, next_event, test_actor_id, test_actor_id_string,
};
use crate::supervisor::{RestartPolicy, SupervisionStrategy, SupervisorBuilder, SupervisorError};
use crate::ActorId;

#[tokio::test]
async fn test_supervisor_creation() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add a child
    let spec = create_child_spec_sync("test-child".to_string(), RestartPolicy::Permanent);

    let actor_ref = supervisor.add_child(spec).await.unwrap();
    assert_eq!(actor_ref.id(), &test_actor_id("test-child"));

    // Check event
    if let Some(event) = next_event(&mut event_rx).await {
        assert_eq!(
            event.event_type,
            plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildStarted
                as i32
        );
        assert_eq!(
            ActorId::from(event.actor_id.clone()),
            test_actor_id("test-child")
        );
    }
}

#[tokio::test]
async fn test_supervisor_builder() {
    let spec = create_child_spec_sync("worker-1".to_string(), RestartPolicy::Transient);
    let (_supervisor, _event_rx) = SupervisorBuilder::new(test_actor_id_string("root"))
        .with_strategy(SupervisionStrategy::OneForAll {
            max_restarts: 5,
            within_seconds: 30,
        })
        .add_child(spec)
        .build(
            Arc::new(crate::ActorRegistry::new("test-node".to_string(), crate::in_memory_object_registry().await, Arc::new(crate::NoMetricScopes))),
            Arc::new(plexspaces_facet::FacetRegistry::new()),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_remove_child() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add a child
    let spec = create_child_spec_sync("removable-child".to_string(), RestartPolicy::Permanent);

    supervisor.add_child(spec).await.unwrap();
    let _ = next_event(&mut event_rx).await; // Consume ChildStarted event

    // Remove the child
    supervisor
        .remove_child(&test_actor_id("removable-child"))
        .await
        .unwrap();

    // Check event
    if let Some(event) = next_event(&mut event_rx).await {
        assert_eq!(
            event.event_type,
            plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildStopped
                as i32
        );
        assert_eq!(
            ActorId::from(event.actor_id.clone()),
            test_actor_id("removable-child")
        );
    }
}

#[tokio::test]
async fn test_remove_nonexistent_child() {
    let (supervisor, _event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Try to remove a child that doesn't exist
    let result = supervisor.remove_child(&test_actor_id("nonexistent")).await;
    assert!(result.is_err());
    match result.unwrap_err() {
        SupervisorError::ChildNotFound(_) => (),
        _ => panic!("Expected ChildNotFound error"),
    }
}

#[tokio::test]
async fn test_supervisor_stats() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 5,
            within_seconds: 60,
        },
    )
    .await;

    let spec = create_child_spec_sync("stats-child".to_string(), RestartPolicy::Permanent);

    supervisor.add_child(spec).await.unwrap();
    let _ = next_event(&mut event_rx).await; // ChildStarted

    // Trigger a failure and restart
    supervisor
        .handle_failure(
            &test_actor_id("stats-child"),
            "test error".to_string(),
            None, // Will be parsed from reason string
        )
        .await
        .unwrap();

    let _ = next_event(&mut event_rx).await; // ChildFailed
    let _ = next_event(&mut event_rx).await; // ChildRestarted

    // Check stats
    let stats = supervisor.stats().await;
    assert_eq!(stats.total_restarts, 1);
    assert_eq!(stats.successful_restarts, 1);
    assert_eq!(stats.failed_restarts, 0);
    assert_eq!(stats.failure_patterns.get("EXIT_REASON_ERROR"), Some(&1));
    assert_eq!(stats.failure_patterns.len(), 1, "the reason text is not a key");
}

#[tokio::test]
async fn test_with_parent_supervisor() {
    let (parent, _parent_rx) = create_test_supervisor(
        "parent-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    let parent = Arc::new(parent);

    let (mut child_supervisor, _child_rx) = create_test_supervisor(
        "child-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    child_supervisor = child_supervisor.with_parent(parent.clone());

    // Verify parent is set (we can't directly access it due to privacy, but test compiles)
    let strategy = child_supervisor.strategy.read().await.clone();
    match strategy {
        SupervisionStrategy::OneForOne {
            max_restarts,
            within_seconds,
        } => {
            assert_eq!(max_restarts, 3);
            assert_eq!(within_seconds, 60);
        }
        _ => panic!("Wrong strategy type"),
    }
}

/// A supervised child whose task ends on its own is unregistered by the registry's watcher, so
/// its registry entry and active gauge do not leak; a stop by the supervisor is not repeated.
#[tokio::test]
async fn a_supervised_child_that_stops_on_its_own_is_unregistered() {
    use crate::{RequestContext, RequestContextExt};
    use plexspaces_proto::actor_lifecycle_event::EventType;

    let registry = Arc::new(crate::ActorRegistry::new("test-node".to_string(), crate::in_memory_object_registry().await, Arc::new(crate::NoMetricScopes)));
    let mut events = registry
        .subscribe_lifecycle_events(&RequestContext::system_admin())
        .unwrap()
        .events;
    let (supervisor, _supervisor_events) = crate::supervisor::Supervisor::new(
        test_actor_id_string("watching-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        Arc::clone(&registry),
        Arc::new(plexspaces_facet::FacetRegistry::new()),
    );
    let child = test_actor_id("self-ending");
    let actor_ref = supervisor
        .add_child(create_child_spec_sync("self-ending".to_string(), RestartPolicy::Temporary))
        .await
        .unwrap();
    let scope = RequestContext::new_without_auth(
        actor_ref.tenant_id().to_string(),
        actor_ref.namespace().to_string(),
    );
    assert!(registry.lookup_actor(&scope, &child).await.is_some());

    // Ending the actor through its state handle is not a supervisor stop.
    registry
        .get_actor_instance(&scope, &child)
        .await
        .unwrap()
        .stop_actor()
        .await
        .unwrap();
    let terminated = async {
        loop {
            let event = events.recv().await.expect("lifecycle event");
            if event.actor_id == child.to_string() && matches!(event.event_type, Some(EventType::Terminated(_))) {
                break;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), terminated)
        .await
        .expect("the watcher announces the termination");

    // The event is published after the cleanup, so the actor is already gone.
    assert!(registry.lookup_actor(&scope, &child).await.is_none());
}
