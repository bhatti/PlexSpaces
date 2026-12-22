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

//! Lifecycle event subscriptions and node statistics.

use super::support::*;

// ============================================================================
// Lifecycle Event Tests (subscribe/unsubscribe/publish)
// ============================================================================

#[tokio::test]
async fn test_lifecycle_event_subscription() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services().await.unwrap();
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let mut subscription = node.subscribe_lifecycle_events(&ctx).await.unwrap();
    let actor_registry = get_actor_registry(&node).await;

    // Another tenant's event is filtered out; the subscriber's own is delivered.
    actor_registry.publish_lifecycle_event(created_event("tenant-b", "other@test-node"));
    actor_registry.publish_lifecycle_event(created_event("tenant-a", "test-actor@test-node"));

    let received = subscription.events.recv().await.unwrap();
    assert_eq!(received.actor_id, "test-actor@test-node");
    assert_eq!(received.tenant_id, "tenant-a");
    assert_eq!(
        subscription.events.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "the other tenant's event was filtered"
    );
}

#[tokio::test]
async fn test_lifecycle_event_unsubscribe() {
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_in_memory_backends()
            .build()
            .await,
    );
    node.initialize_services().await.unwrap();
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let mut leaving = node.subscribe_lifecycle_events(&ctx).await.unwrap();
    let mut staying = node.subscribe_lifecycle_events(&ctx).await.unwrap();
    let actor_registry = get_actor_registry(&node).await;

    actor_registry.publish_lifecycle_event(created_event("tenant-a", "first@test-node"));
    assert!(
        leaving.events.recv().await.is_some(),
        "subscribed before the unsubscribe"
    );

    node.unsubscribe_lifecycle_events(leaving.id).await.unwrap();
    actor_registry.publish_lifecycle_event(created_event("tenant-a", "second@test-node"));

    // The ended subscription's receiver is closed; the other subscriber is unaffected.
    assert!(leaving.events.recv().await.is_none());
    assert_eq!(
        staying.events.recv().await.unwrap().actor_id,
        "first@test-node"
    );
    assert_eq!(
        staying.events.recv().await.unwrap().actor_id,
        "second@test-node"
    );
}

fn created_event(tenant_id: &str, actor_id: &str) -> plexspaces_proto::ActorLifecycleEvent {
    plexspaces_proto::ActorLifecycleEvent {
        actor_id: actor_id.to_string(),
        tenant_id: tenant_id.to_string(),
        timestamp: Some(prost_types::Timestamp {
            seconds: chrono::Utc::now().timestamp(),
            nanos: 0,
        }),
        event_type: Some(plexspaces_proto::actor_lifecycle_event::EventType::Created(
            plexspaces_proto::v1::actor::ActorCreated {},
        )),
    }
}

#[tokio::test]
async fn test_stats_tracking() {
    let test_db = TestDb::new();
    let node_arc = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let node = node_arc.as_ref();

    // Initial stats
    let node_metrics = node.metrics().await;
    assert_eq!(node_metrics.messages_routed, 0);
    assert_eq!(node_metrics.local_deliveries, 0);
    assert_eq!(node_metrics.active_actors, 0);

    // Register an actor
    let (mailbox_inner, mut mailbox_receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let actor_id = test_runtime_actor_id("test-actor", "test-node");
    let actor_ref = ActorRef::local(
        actor_id,
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register with ActorRegistry (using MessageSender)
    register_actor_for_test(&node, actor_ref.id(), mailbox.clone()).await;

    let actor_registry = get_actor_registry(&node).await;
    let ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let actor_id = actor_ref.id().clone();
    let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(actor_ref.clone());
    actor_registry
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id,
                sender,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // active_actors is only updated when actors are spawned via ActorFactory, not when registered
    // So we check that the actor is registered instead
    let actor_registry = get_actor_registry(&node).await;
    let lookup_result = actor_registry
        .lookup_actor(&empty_scope(), actor_ref.id())
        .await;
    assert!(lookup_result.is_some(), "Actor should be registered");

    // Send local message via ActorRef directly to mailbox
    let message = Message {
        id: ulid::Ulid::new().to_string(),
        payload: vec![1, 2, 3],
        ..Default::default()
    };
    actor_ref.tell(&ctx, message).await.unwrap();

    // Verify delivery: ActorRef::tell() enqueues into the mailbox.
    // Routing counters (messages_routed, local_deliveries) are only updated
    // when messages flow through Node::route_message() / routing.rs — not here.
    let delivered = mailbox_receiver
        .dequeue_with_timeout(Some(MAILBOX_WAIT))
        .await;
    assert!(
        delivered.is_some(),
        "message should be delivered to mailbox"
    );

    // Unregister actor
    let actor_registry = get_actor_registry(&node).await;
    actor_registry
        .unregister_with_cleanup(&empty_scope(), actor_ref.id())
        .await
        .unwrap();

    // Check stats updated
    let node_metrics = node.metrics().await;
    assert_eq!(node_metrics.active_actors, 0);
}
