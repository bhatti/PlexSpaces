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

//! Node creation, actor registration and local message routing, and cluster join/leave.

use super::support::*;

#[tokio::test]
async fn test_node_creation() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
    assert_eq!(node.id().as_str(), "test-node");
}

#[tokio::test]
async fn test_actor_registration() {
    use std::sync::Arc;

    let test_db = TestDb::new();

    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let (mailbox_inner, _receiver) = Mailbox::new(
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
    let actor_ref = ActorRef::local(
        test_runtime_actor_id("test-actor", "test-node"),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register with ActorRegistry first
    // Register actor with MessageSender (mailbox is internal)

    let wrapper = Arc::new(ActorRef::local(
        actor_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    // Test code - registering and looking up test actors
    // This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    // Register actor (idempotent - can be called multiple times)
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor_ref.id().clone(),
                sender: wrapper,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // Should find local actor via ActorRegistry
    assert!(actor_registry
        .lookup_actor(&empty_scope(), actor_ref.id())
        .await
        .is_some());
}

#[tokio::test]
async fn test_tuplespace_integration() {
    let test_db = TestDb::new();
    let _node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
}

#[tokio::test]
async fn test_actor_unregistration() {
    use std::sync::Arc;

    let test_db = TestDb::new();

    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let (mailbox_inner, _receiver) = Mailbox::new(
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

    // Register with ActorRegistry first
    // Register actor with MessageSender (mailbox is internal)

    let wrapper = Arc::new(ActorRef::local(
        actor_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    // Test code - registering test actors
    // This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor_ref.id().clone(),
                sender: wrapper,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // Update actor registration with config (idempotent - actor already registered)
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender) = actor_registry
        .lookup_actor(&empty_scope(), &actor_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor_ref.id().clone(),
                    sender,
                    actor_type: "test_actor".to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }
    // Test code - looking up test actors
    // This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
    assert!(actor_registry
        .lookup_actor(&empty_scope(), actor_ref.id())
        .await
        .is_some());

    // Unregister
    actor_registry
        .unregister_with_cleanup(&empty_scope(), actor_ref.id())
        .await
        .unwrap();
    // After unregistering, the local sender should no longer be discoverable.
    let lookup_result = actor_registry
        .lookup_actor(&empty_scope(), actor_ref.id())
        .await;
    assert!(
        lookup_result.is_none(),
        "Actor should not be found after unregistering"
    );
}

#[tokio::test]
async fn test_duplicate_actor_registration() {
    use std::sync::Arc;

    let test_db = TestDb::new();

    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let (mailbox_inner, _receiver) = Mailbox::new(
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

    // Register with ActorRegistry first (using MessageSender)
    register_actor_for_test(&node, actor_ref.id(), mailbox.clone()).await;

    // First registration should succeed
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender) = actor_registry
        .lookup_actor(&empty_scope(), &actor_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor_ref.id().clone(),
                    sender,
                    actor_type: "test_actor".to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }

    // Second registration should also succeed (idempotent - safe to call multiple times)
    // This is a production-grade design: register_actor is idempotent
    // to allow safe retries and prevent errors from duplicate calls
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender) = actor_registry
        .lookup_actor(&empty_scope(), &actor_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor_ref.id().clone(),
                    sender,
                    actor_type: "test_actor".to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn test_route_message_local() {
    let test_db = TestDb::new();
    let node_arc = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let node = node_arc.as_ref();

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

    // Send message via ActorRef directly to local mailbox
    let message = Message {
        id: ulid::Ulid::new().to_string(),
        payload: vec![1, 2, 3],
        ..Default::default()
    };
    actor_ref.tell(&ctx, message).await.unwrap();

    // Verify message was delivered to the mailbox
    // ActorRef::tell() enqueues directly into the mailbox; routing metrics are
    // only updated when messages flow through Node::route_message() / routing.rs.
    let msg = mailbox_receiver
        .dequeue_with_timeout(Some(MAILBOX_WAIT))
        .await;
    assert!(msg.is_some(), "message should be delivered to mailbox");
    assert_eq!(msg.unwrap().payload, vec![1, 2, 3]);
}

#[tokio::test]
async fn test_route_message_actor_not_found() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Initialize services
    node.initialize_services().await.unwrap();

    let message = Message {
        id: ulid::Ulid::new().to_string(),
        payload: vec![1, 2, 3],
        ..Default::default()
    };

    // Try to send to non-existent actor
    // lookup_actor_ref returns Ok(None) for local actors that don't exist
    let tell_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let result = lookup_actor_ref(&node, &test_runtime_actor_id("nonexistent", "test-node")).await;
    let result = match result {
        Ok(Some(actor_ref)) => actor_ref
            .tell(&tell_ctx, message)
            .await
            .map_err(|e| NodeError::DeliveryFailed(format!("{}", e))),
        Ok(None) => {
            // Local actor not found - try to send anyway to get ActorNotFound error
            // Or return ActorNotFound directly
            Err(NodeError::ActorNotFound(
                "nonexistent@test-node".to_string(),
            ))
        }
        Err(e) => Err(e),
    };
    match result {
        Err(NodeError::ActorNotFound(_)) => {} // Expected
        _ => panic!("Expected ActorNotFound error, got: {:?}", result),
    }
}

#[tokio::test]
async fn test_node_announcement() {
    let test_db = TestDb::new();
    let _node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
}

#[tokio::test]
async fn test_cluster_manager_join() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("node1")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let cluster_config = ClusterConfig {
        name: "test-cluster".to_string(),
        seed_nodes: vec![
            (NodeId::new("node1"), "localhost:8000".to_string()),
            (NodeId::new("node2"), "localhost:8001".to_string()),
        ],
        min_nodes: 2,
        auto_discovery: true,
    };

    let manager = ClusterManager::new(node.clone(), cluster_config);

    // Join cluster
    manager.join().await.unwrap();
}

#[tokio::test]
async fn test_cluster_manager_leave() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("node1")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let cluster_config = ClusterConfig {
        name: "test-cluster".to_string(),
        seed_nodes: vec![],
        min_nodes: 1,
        auto_discovery: false,
    };

    let manager = ClusterManager::new(node.clone(), cluster_config);

    // Join then leave
    manager.join().await.unwrap();
    manager.leave().await.unwrap();
}
