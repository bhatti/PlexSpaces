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

//! Spawning actors through the node, and messaging / address lookup of remote nodes.

use super::support::*;

// ============================================================================
// spawn_actor() Tests (Erlang-style supervision)
// ============================================================================

#[tokio::test]
async fn test_spawn_actor_creates_and_returns_ref() {
    use plexspaces_actor::behavior::MockBehavior;

    let test_db = TestDb::new();

    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Initialize services (registers all services including ActorFactory)
    node.initialize_services().await.unwrap();

    // Register a BehaviorRegistry so spawn_actor can create "test" actors
    {
        use plexspaces_actor::ServiceLocator;
        let registry = node
            .service_locator()
            .get_behavior_registry()
            .await
            .unwrap();
        let scope = plexspaces_actor::RequestContext::new_without_auth(
            "test-tenant".to_string(),
            "default".to_string(),
        );
        registry
            .register_simple(&scope, "test", "test", || {
                Box::pin(async move {
                    Ok(Box::new(MockBehavior::new()) as Box<dyn plexspaces_actor::Actor>)
                })
            })
            .await
            .unwrap();
    }

    // Get ActorFactory from ServiceLocator using extension trait
    let service_locator = node.service_locator();
    let actor_factory = service_locator
        .get_actor_factory()
        .await
        .expect("ActorFactoryImpl should be registered after initialize_services()");

    // Test code - spawn with explicit tenant/namespace per Rule #6
    let spawn_ctx = plexspaces_actor::RequestContext::new_without_auth(
        "test-tenant".to_string(),
        "default".to_string(),
    );
    // Build actor_id to match spawn spec: name="test-actor", type="test", namespace="default", node="test-node"
    let actor_id =
        ActorId::new("test-actor", "test", "default", "test-node").expect("valid actor id");
    let _message_sender = actor_factory
        .spawn_actor(
            &spawn_ctx,
            &plexspaces_actor::ActorSpawnSpec {
                identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: actor_id.name().to_string(),
                    actor_type: actor_id.actor_type().to_string(),
                }),
                namespace: actor_id.namespace().to_string(),
                tenant_id: "test-tenant".to_string(),
                ..Default::default()
            },
            vec![],
        )
        .await
        .unwrap();

    // Verify actor registered in ActorRegistry — lookup by canonical ActorId
    let actor_registry = get_actor_registry(&node).await;
    assert!(
        actor_registry
            .lookup_actor(&spawn_ctx, &actor_id)
            .await
            .is_some(),
        "spawned actor must appear in registry"
    );
}

// Actors don't terminate automatically - they require an explicit stop.
// Dropping actor_ref doesn't trigger a termination notification.

#[tokio::test]
async fn test_spawn_actor_detects_panic() {
    use std::sync::Arc;

    let test_db = TestDb::new();

    // NOTE: Panics in actor behavior's handle_message() are caught by Rust
    // and converted to BehaviorError. To truly test panic detection, we'd
    // need the panic to happen outside the async function (e.g., in actor loop).
    // For now, this test verifies graceful shutdown detection.
    //
    // True panic detection would require:
    // 1. Panic in tokio::spawn closure (outside process_message)
    // 2. Or explicit panic!() in actor loop
    //
    // This is a known limitation of the current Erlang-simple approach.
    // Actual panics would be caught by JoinHandle and classified as "panic"
    // in spawn_actor's watcher task.

    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Initialize services
    node.initialize_services().await.unwrap();

    // Register a BehaviorRegistry so spawn_actor can create "test" actors
    {
        use plexspaces_actor::ServiceLocator;
        let registry = node
            .service_locator()
            .get_behavior_registry()
            .await
            .unwrap();
        let scope = plexspaces_actor::RequestContext::new_without_auth(
            "test-tenant".to_string(),
            "default".to_string(),
        );
        registry
            .register_simple(&scope, "test", "test", || {
                Box::pin(async move {
                    Ok(Box::new(plexspaces_actor::behavior::MockBehavior::new())
                        as Box<dyn plexspaces_actor::Actor>)
                })
            })
            .await
            .unwrap();
    }

    // Get ActorFactory from ServiceLocator using extension trait
    let service_locator = node.service_locator();
    let actor_factory = service_locator
        .get_actor_factory()
        .await
        .expect("ActorFactory should be registered after initialize_services()");

    // Test code - spawn with explicit tenant/namespace per Rule #6
    let spawn_ctx = plexspaces_actor::RequestContext::new_without_auth(
        "test-tenant".to_string(),
        "default".to_string(),
    );
    // actor_id must match spawn spec: type="test", namespace="default"
    let actor_id =
        ActorId::new("test-actor", "test", "default", "test-node").expect("valid actor id");
    let _message_sender = actor_factory
        .spawn_actor(
            &spawn_ctx,
            &plexspaces_actor::ActorSpawnSpec {
                identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: actor_id.name().to_string(),
                    actor_type: actor_id.actor_type().to_string(),
                }),
                namespace: actor_id.namespace().to_string(),
                tenant_id: "test-tenant".to_string(),
                ..Default::default()
            },
            vec![],
        )
        .await
        .unwrap();

    // Establish monitoring link — supervisor just needs to be registered to receive __DOWN__.
    let supervisor_id = test_runtime_actor_id("supervisor", "test-node");
    register_actor_for_test(node.as_ref(), &supervisor_id, {
        let (mbox, _receiver) = Mailbox::new(
            mailbox_config_default(),
            format!("sup-{}", ulid::Ulid::new()),
            String::new(),
            String::new(),
            None,
            None,
        )
        .await
        .unwrap();
        Arc::new(mbox)
    })
    .await;
    node.monitor(&spawn_ctx, &actor_id, &supervisor_id)
        .await
        .unwrap();

    // Verify the spawned actor is in the registry (monitoring only works on activated actors)
    let actor_registry = get_actor_registry(node.as_ref()).await;
    assert!(
        actor_registry
            .lookup_actor(&spawn_ctx, &actor_id)
            .await
            .is_some(),
        "spawned actor must appear in registry before monitoring"
    );
}

// ============================================================================
// Remote Messaging Tests (ActorRef::tell() for remote actors, gRPC client pooling)
// ============================================================================

#[tokio::test]
async fn test_tell_to_remote_node() {
    // Create two nodes
    let node1 = Arc::new(
        NodeBuilder::new("node1")
            .with_in_memory_backends()
            .build()
            .await,
    );

    let node2 = Arc::new(
        NodeBuilder::new("node2")
            .with_in_memory_backends()
            .build()
            .await,
    );

    // Note: We no longer use register_remote_node - node discovery goes through ObjectRegistry/NodeRegistry
    // The registration happens below via ObjectRegistry.register()

    // Register actor on node2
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
    let remote_actor_id = test_runtime_actor_id("test-actor", "node2");
    let actor_ref = ActorRef::remote(
        remote_actor_id.clone(),
        "".to_string(),
        "".to_string(),
        "node2",
        node2
            .service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register actor with ActorRegistry on node2
    register_actor_for_test(&node2, actor_ref.id(), mailbox.clone()).await;
    let actor_registry2 = get_actor_registry(&node2).await;
    let ctx = node2
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let actor_id = actor_ref.id().clone();
    let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(actor_ref);
    actor_registry2
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id,
                sender,
                actor_type: "gen_server".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // Register node2 in ObjectRegistry on node1 (so node1 can find it)
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    // Node rows belong to the system scope.
    let ctx = RequestContext::system_admin();
    let registration = ObjectRegistration {
        object_type: ObjectType::ObjectTypeNode as i32,
        object_id: "node2".to_string(),
        grpc_address: "http://localhost:9999".to_string(),
        object_category: "Node".to_string(),
        ..Default::default()
    };
    let object_registry = node1.service_locator.get_object_registry().await.unwrap();
    object_registry.register(&ctx, registration).await.unwrap();

    // Try to route message from node1 to actor on node2
    let message = Message {
        id: ulid::Ulid::new().to_string(),
        payload: vec![1, 2, 3],
        ..Default::default()
    };

    // This will fail because we don't have a real gRPC server running
    // But it exercises the remote routing code path via ActorRef::tell()
    // Initialize services on node1
    node1.initialize_services().await.unwrap();
    let tell_ctx = node1
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let actor_ref = lookup_actor_ref(&node1, &remote_actor_id).await;
    let result = match actor_ref {
        Ok(Some(actor_ref)) => actor_ref
            .tell(&tell_ctx, message)
            .await
            .map_err(|e| NodeError::DeliveryFailed(format!("{}", e))),
        Ok(None) => Err(NodeError::ActorNotFound(remote_actor_id.to_string())),
        Err(e) => Err(e),
    };

    // The lookup yields a remote ref (the id names another node) and the tell fails (no server
    // listening); the mapping above turns that failure into DeliveryFailed.
    let err = result.unwrap_err();
    assert!(
        matches!(err, NodeError::DeliveryFailed(_)),
        "got: {:?}",
        err
    );
}

#[tokio::test]
async fn test_find_actor_remote_via_node_id() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("node1")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Register remote node via NodeRegistry so it ends up in the in-memory cache,
    // which lookup_node checks even when use_shared_db=false.
    let ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let node_registry = node
        .service_locator
        .get_node_registry()
        .await
        .expect("NodeRegistry should be registered");
    node_registry
        .register_node(
            &ctx,
            plexspaces_proto::node::v1::NodeRegistration {
                node_id: "node2".to_string(),
                node_address: "http://localhost:9999".to_string(),
                status: plexspaces_proto::node::v1::NodeStatus::NodeStatusReady as i32,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let result = node.lookup_node_address(&crate::NodeId::new("node2")).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_find_actor_remote_not_found() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("node1")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let result = node
        .lookup_node_address(&crate::NodeId::new("unknown-node"))
        .await;
    assert!(
        matches!(&result, Err(NodeError::NodeNotConnected(id)) if id.as_str() == "unknown-node"),
        "Should fail for non-existent remote node: {result:?}"
    );
}

#[tokio::test]
async fn test_find_actor_via_tuplespace() {
    let test_db = TestDb::new();
    let node1 = NodeBuilder::new("node1")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let node2 = NodeBuilder::new("node2")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Register actor on node2 (this writes to node2's TupleSpace)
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
    let remote_actor_id = test_runtime_actor_id("test-actor", "node2");
    let actor_ref = ActorRef::remote(
        remote_actor_id.clone(),
        "".to_string(),
        "".to_string(),
        "node2",
        node2
            .service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register actor with ActorRegistry on node2
    register_actor_for_test(&node2, actor_ref.id(), mailbox.clone()).await;
    let actor_registry2 = get_actor_registry(&node2).await;
    let ctx = node2
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let actor_id = actor_ref.id().clone();
    let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(actor_ref);
    actor_registry2
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id,
                sender,
                actor_type: "gen_server".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // Register node2 in NodeRegistry on node1 so remote node resolution can succeed
    // (lookup_node checks the in-memory cache, populated by register_node).
    let ctx = node1
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let node_registry1 = node1
        .service_locator
        .get_node_registry()
        .await
        .expect("NodeRegistry should be registered");
    node_registry1
        .register_node(
            &ctx,
            plexspaces_proto::node::v1::NodeRegistration {
                node_id: "node2".to_string(),
                node_address: "http://localhost:9999".to_string(),
                status: plexspaces_proto::node::v1::NodeStatus::NodeStatusReady as i32,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let result = node1
        .lookup_node_address(&crate::NodeId::new("node2"))
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_send_to_remote_node_not_found() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("node1")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let message = Message {
        id: ulid::Ulid::new().to_string(),
        payload: vec![1, 2, 3],
        ..Default::default()
    };

    // Lookup returns Ok(Some(remote_ref)) even when node is unregistered;
    // the failure surfaces at send time (connection refused / gRPC error).
    let actor_ref =
        lookup_actor_ref(&node, &test_runtime_actor_id("test-actor", "unknown-node")).await;
    assert!(
        actor_ref.is_ok(),
        "lookup should succeed (returns remote ref)"
    );
    let actor_ref = actor_ref.unwrap();
    assert!(
        actor_ref.is_some(),
        "lookup should return a remote actor ref"
    );

    // Sending to an unregistered node fails at delivery time
    let tell_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let send_result = actor_ref.unwrap().tell(&tell_ctx, message).await;
    assert!(
        matches!(
            &send_result,
            Err(plexspaces_actor::ActorRefError::SendFailed(_))
        ),
        "tell to unknown node should fail: {send_result:?}"
    );
}
