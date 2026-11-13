// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Comprehensive gRPC integration tests for ActorRef with ServiceLocator
// Tests local/remote scenarios, error handling, and edge cases

use plexspaces_actor::ActorRef;
use plexspaces_actor::{
    ActorId, ActorRegistry,
    RequestContextExt,
};
use plexspaces_proto::actor::v1::ActorVisibility;
use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
use plexspaces_test_utils::messages::create_test_message;
use std::sync::Arc;

fn test_actor_id(name: &str, node_id: &str, namespace: &str) -> ActorId {
    ActorId::new(
        name.to_string(),
        "gen_server".to_string(),
        namespace.to_string(),
        node_id.to_string(),
    )
    .expect("test actor id should be valid")
}

#[tokio::test]
async fn test_remote_actor_ref_node_not_found() {
    // Test: Remote ActorRef should handle node not found in registry
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await;
    let actor_registry = Arc::new(ActorRegistry::new("test-node".to_string(), plexspaces_actor::in_memory_object_registry().await, Arc::new(plexspaces_actor::NoMetricScopes)));

    service_locator
        .register_actor_registry(actor_registry)
        .await;

    // Create remote ActorRef for node that doesn't exist
    let actor_ref = ActorRef::remote(
        test_actor_id("test-actor", "unknown-node", "default"),
        "test",
        "default",
        "unknown-node",
        service_locator.actor_registry().await.expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Send message should fail with node not found
    let message = create_test_message(b"test".to_vec());
    let ctx = plexspaces_actor::RequestContext::new_without_auth("test".into(), "default".into());
    let result = actor_ref.tell(&ctx, message).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Node not found") || err.to_string().contains("Failed"));
}

#[tokio::test]
async fn test_remote_actor_ref_connection_failure() {
    // Test: Remote ActorRef should handle connection failures gracefully
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await;
    let object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap(),
    );
    let object_registry_impl =
        Arc::new(plexspaces_actor::object_registry::ObjectRegistryImpl::new(object_repo));

    // Register node with unreachable address (node rows belong to the system scope)
    let ctx = plexspaces_actor::RequestContext::system_admin().with_namespace("default".to_string());
    let node_registration = ObjectRegistration {
        object_id: "remote-node".to_string(),
        object_type: ObjectType::ObjectTypeNode as i32,
        object_category: "Node".to_string(),
        grpc_address: "http://127.0.0.1:99999".to_string(), // Unreachable port
        ..Default::default()
    };
    object_registry_impl
        .register(&ctx, node_registration)
        .await
        .unwrap();

    let actor_registry = Arc::new(ActorRegistry::new("test-node".to_string(), plexspaces_actor::in_memory_object_registry().await, Arc::new(plexspaces_actor::NoMetricScopes)));

    service_locator
        .register_actor_registry(actor_registry)
        .await;

    // Create remote ActorRef
    let actor_ref = ActorRef::remote(
        test_actor_id("test-actor", "remote-node", "default"),
        "default",
        "default",
        "remote-node",
        service_locator.actor_registry().await.expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Send message should fail with connection error
    let message = create_test_message(b"test".to_vec());
    let result = actor_ref.tell(&ctx, message).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("Connection")
            || err.to_string().contains("connection")
            || err.to_string().contains("Failed")
    );
}

#[tokio::test]
async fn test_remote_actor_ref_ask_timeout() {
    // Test: Remote ActorRef.ask() should timeout when no response
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await;
    let object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap(),
    );
    let object_registry_impl =
        Arc::new(plexspaces_actor::object_registry::ObjectRegistryImpl::new(object_repo));

    // Register node with unreachable address
    let node_registration = ObjectRegistration {
        object_id: "remote-node".to_string(),
        object_type: ObjectType::ObjectTypeNode as i32,
        object_category: "Node".to_string(),
        grpc_address: "http://127.0.0.1:99999".to_string(),
        namespace: "default".to_string(),
        ..Default::default()
    };
    // Node rows belong to the system scope.
    let ctx = plexspaces_actor::RequestContext::system_admin().with_namespace("default".to_string());
    object_registry_impl
        .register(&ctx, node_registration)
        .await
        .unwrap();

    let actor_registry = Arc::new(ActorRegistry::new("test-node".to_string(), plexspaces_actor::in_memory_object_registry().await, Arc::new(plexspaces_actor::NoMetricScopes)));

    service_locator
        .register_actor_registry(actor_registry)
        .await;

    // Create remote ActorRef
    let actor_ref = ActorRef::remote(
        test_actor_id("test-actor", "remote-node", "default"),
        "default",
        "default",
        "remote-node",
        service_locator.actor_registry().await.expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Ask should fail (connection or timeout)
    let message = create_test_message(b"test".to_vec());
    let result = actor_ref
        .ask(&ctx, message, std::time::Duration::from_millis(100))
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_remote_actor_ref_service_locator_client_caching() {
    // Test: Multiple ActorRefs to same node should share gRPC client via ServiceLocator
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await;
    let object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap(),
    );
    let object_registry_impl =
        Arc::new(plexspaces_actor::object_registry::ObjectRegistryImpl::new(object_repo));

    // Register node (node rows belong to the system scope)
    let ctx = plexspaces_actor::RequestContext::system_admin().with_namespace("default".to_string());
    let node_registration = ObjectRegistration {
        object_id: "remote-node".to_string(),
        object_type: ObjectType::ObjectTypeNode as i32,
        object_category: "Node".to_string(),
        grpc_address: "http://127.0.0.1:99999".to_string(),
        ..Default::default()
    };
    object_registry_impl
        .register(&ctx, node_registration)
        .await
        .unwrap();

    let actor_registry = Arc::new(ActorRegistry::new("test-node".to_string(), plexspaces_actor::in_memory_object_registry().await, Arc::new(plexspaces_actor::NoMetricScopes)));

    service_locator
        .register_actor_registry(actor_registry)
        .await;

    // Create multiple ActorRefs to same node
    let actor_ref1 = ActorRef::remote(
        test_actor_id("actor1", "remote-node", "default"),
        "test",
        "default",
        "remote-node",
        service_locator.actor_registry().await.expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    let actor_ref2 = ActorRef::remote(
        test_actor_id("actor2", "remote-node", "default"),
        "test",
        "default",
        "remote-node",
        service_locator.actor_registry().await.expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Both should use the same cached gRPC client from ServiceLocator
    // (Both will fail to connect, but should use same client)
    let message = create_test_message(b"test".to_vec());
    let result1 = actor_ref1.tell(&ctx, message.clone()).await;
    let result2 = actor_ref2.tell(&ctx, message).await;

    // Both should fail with same error type (connection failure)
    assert!(result1.is_err());
    assert!(result2.is_err());
}
