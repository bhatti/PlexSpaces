// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Tests for ActorRef integration with ServiceLocator (TDD)

use plexspaces_actor::ActorRef;
use plexspaces_actor::{ActorId, ActorRegistry, RequestContextExt};
use plexspaces_channel::mailbox::Mailbox;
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
async fn test_actor_ref_remote_uses_service_locator() {
    // Test: Remote ActorRef should use ServiceLocator for gRPC client caching
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let actor_registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));

    // Register ActorRegistry in ServiceLocator
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;

    // Create remote ActorRef with ServiceLocator
    let actor_id = test_actor_id("test-actor", "remote-node", "default");
    let actor_ref = ActorRef::remote(
        actor_id.clone(),
        "test",
        "default",
        "remote-node",
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    assert!(actor_ref.is_remote());
    assert_eq!(actor_ref.id(), &actor_id);
}

#[tokio::test]
async fn test_actor_ref_remote_tell_uses_service_locator() {
    // Test: Remote ActorRef.tell() should use ServiceLocator to get gRPC client
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(
            ":memory:",
            Arc::new(plexspaces_common::SystemClock),
        )
        .await
        .unwrap(),
    );
    let object_registry_impl = Arc::new(
        plexspaces_actor::object_registry::ObjectRegistryImpl::new(object_repo),
    );

    // Register node address in ObjectRegistry (node rows belong to the system scope)
    let ctx =
        plexspaces_actor::RequestContext::system_admin().with_namespace("default".to_string());
    let node_registration = ObjectRegistration {
        object_id: "remote-node".to_string(),
        object_type: ObjectType::ObjectTypeNode as i32,
        object_category: "Node".to_string(),
        grpc_address: unreachable_node_address(),
        ..Default::default()
    };
    object_registry_impl
        .register(&ctx, node_registration)
        .await
        .unwrap();

    let actor_registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));

    // Register ActorRegistry in ServiceLocator
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;

    // Create remote ActorRef with ServiceLocator
    let actor_ref = ActorRef::remote(
        test_actor_id("test-actor", "remote-node", "default"),
        "test",
        "default",
        "remote-node",
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // No ActorService reaches the node, so the hop fails at once (nothing to wait for).
    let message = create_test_message(b"test".to_vec());
    let tell_ctx = plexspaces_actor::RequestContext::new_without_auth(
        "test".to_string(),
        "default".to_string(),
    );
    let result = actor_ref.tell(&tell_ctx, message).await;
    assert_remote_hop_failed(result);
}

/// The caller sees the one fixed remote-hop failure, never the transport or node detail.
fn assert_remote_hop_failed<T: std::fmt::Debug>(
    result: Result<T, plexspaces_actor::ActorRefError>,
) {
    match result {
        Err(plexspaces_actor::ActorRefError::SendFailed(text)) => {
            assert_eq!(text, "Send failed: remote node is unavailable")
        }
        other => panic!("expected the fixed remote-hop failure, got {other:?}"),
    }
}

/// Address of a node nobody listens on: a port that was free a moment ago (never a fixed port).
fn unreachable_node_address() -> String {
    format!(
        "http://127.0.0.1:{}",
        plexspaces_test_utils::net::reserve_free_port()
    )
}

#[tokio::test]
async fn test_actor_ref_remote_ask_uses_service_locator() {
    // Test: Remote ActorRef.ask() should use ServiceLocator to get gRPC client
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(
            ":memory:",
            Arc::new(plexspaces_common::SystemClock),
        )
        .await
        .unwrap(),
    );
    let object_registry_impl = Arc::new(
        plexspaces_actor::object_registry::ObjectRegistryImpl::new(object_repo),
    );

    // Register node address in ObjectRegistry (node rows belong to the system scope)
    let ctx =
        plexspaces_actor::RequestContext::system_admin().with_namespace("default".to_string());
    let node_registration = ObjectRegistration {
        object_id: "remote-node".to_string(),
        object_type: ObjectType::ObjectTypeNode as i32,
        object_category: "Node".to_string(),
        grpc_address: unreachable_node_address(),
        ..Default::default()
    };
    object_registry_impl
        .register(&ctx, node_registration)
        .await
        .unwrap();

    let actor_registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));

    // Register ActorRegistry in ServiceLocator
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;

    // Create remote ActorRef with ServiceLocator
    let actor_ref = ActorRef::remote(
        test_actor_id("test-actor", "remote-node", "default"),
        "test",
        "default",
        "remote-node",
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // No ActorService reaches the node: the ask fails at once with the fixed remote-hop failure,
    // it does not wait for its 1 s timeout.
    let message = create_test_message(b"test".to_vec());
    let result = actor_ref
        .ask(&ctx, message, std::time::Duration::from_secs(1))
        .await;
    assert_remote_hop_failed(result);
}

#[tokio::test]
async fn test_actor_ref_local_unchanged() {
    // Test: Local ActorRef should work the same (no ServiceLocator needed)
    use plexspaces_channel::mailbox::mailbox_config_default;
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
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let actor_id = test_actor_id("test-actor", "test-node", "test");
    let actor_ref = ActorRef::local(
        actor_id.clone(),
        "test",
        "test",
        mailbox.clone(),
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    assert!(actor_ref.is_local());
    assert_eq!(actor_ref.id(), &actor_id);

    // Register actor before calling tell()
    use plexspaces_actor::{ActorRegistrationParams, RequestContext};
    let tell_ctx = RequestContext::new_without_auth("test".to_string(), "default".to_string());
    if let Some(registry) = service_locator.actor_registry().await {
        let actor_id = actor_ref.id().clone();
        let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(actor_ref.clone());
        registry
            .register_actor(
                &tell_ctx,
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
    }

    // Send message should work
    let message = create_test_message(b"test".to_vec());
    actor_ref.tell(&tell_ctx, message).await.unwrap();

    // Verify message was delivered
    let received = mailbox_receiver.dequeue().await;
    assert!(received.is_some());
    assert_eq!(received.unwrap().payload, b"test");
}
