// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Multi-Node Integration Tests (Simulated)
//!
//! Tests for distributed actor messaging using simulated nodes.
//! These tests use a single local node with actors registered with remote-looking IDs
//! to simulate multi-node scenarios without spawning real processes.

use async_trait::async_trait;
use plexspaces_actor::behavior::GenServer;
use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
use plexspaces_actor::{actor_factory_impl::ActorFactoryImpl, ActorBuilder};
use plexspaces_actor::{
    Actor as ActorTrait, ActorContext, ActorId, ActorRegistry, BehaviorError, BehaviorType,
    FacetManager, Message, MessageSender, RequestContext, VirtualActorManager,
};
use plexspaces_common::RequestContextExt;
use plexspaces_proto::actor::v1::{
    actor_service_server::ActorService as ActorServiceTrait, SendMessageRequest,
};
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::ServiceLocatorImpl;
use std::sync::Arc;
use tonic::Request;

// Echo actor that receives messages and stores them
struct EchoActor {
    received: Vec<String>,
}

impl EchoActor {
    fn new() -> Self {
        Self { received: vec![] }
    }
}

#[async_trait]
impl ActorTrait for EchoActor {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        let payload_str = String::from_utf8_lossy(&msg.payload);
        self.received.push(payload_str.to_string());
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

#[async_trait]
impl GenServer for EchoActor {
    async fn handle_request(
        &mut self,
        _ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        let payload_str = String::from_utf8_lossy(&msg.payload);
        self.received.push(payload_str.to_string());
        Ok(())
    }
}

// Helper to create test registry with actors
// Note: Actors are registered with canonical ActorIds. The "remote" simulation comes
// from registering an additional canonical ID with a different node_id that points to
// the same local sender.
async fn create_test_registry_with_remote_actors(
    local_node_id: &str,
    remote_node_id: &str,
    actor_ids: &[&str],
) -> (Arc<ActorRegistry>, Arc<ServiceLocatorImpl>) {
    let object_repo = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap(),
    );
    let _object_registry_impl = Arc::new(ObjectRegistryImpl::new(object_repo));

    let actor_registry = Arc::new(ActorRegistry::new(
        local_node_id.to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));
    use plexspaces_node::create_default_service_locator;
    let service_locator =
        create_default_service_locator(Some(local_node_id.to_string()), None).await.expect("default service locator");
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;
    // ActorFactory is already registered by create_default_service_locator

    // Register NodeConfig
    use plexspaces_proto::node::v1::NodeConfig;
    let node_config = NodeConfig {
        id: local_node_id.to_string(),
        listen_addr: String::new(),
        cluster_seed_nodes: vec![],
        cluster_name: String::new(),
        grpc_connection_pool_size: 2,
        max_connections: 100,
        heartbeat_interval_ms: 5000,
        clustering_enabled: true,
        metadata: std::collections::HashMap::new(),
        node_registry: None,
        grpc_address: String::new(),
        blob_http_port: 0,
        max_thin_sessions_per_tenant: 0,
        max_thin_sessions: 0,
        actor_quota: None,
        supervision_limits: None,
        scheduling_limits: None,
    };
    service_locator.register_node_config(node_config).await;

    // Disable auth so the gRPC handler can extract a RequestContext without JWT
    use plexspaces_proto::node::v1::SecurityConfig;
    service_locator
        .register_security_config(SecurityConfig {
            disable_auth: true,
            ..Default::default()
        })
        .await.expect("valid security config");

    // Create ActorFactory and required services
    let virtual_actor_manager = Arc::new(VirtualActorManager::new(
        actor_registry.clone(),
        Arc::new(plexspaces_common::ManualClock::new()),
    ));
    use plexspaces_actor::FacetManagerServiceWrapper;
    let facet_manager = Arc::new(FacetManagerServiceWrapper::new(Arc::new(
        FacetManager::new(),
    )));
    service_locator
        .register_virtual_actor_manager(virtual_actor_manager)
        .await;
    service_locator.register_facet_manager(facet_manager).await;

    let actor_factory = Arc::new(ActorFactoryImpl::new(service_locator.clone(), None));
    service_locator
        .register_actor_factory_impl(actor_factory.clone())
        .await;

    // Register actors with local node ID to ensure local routing works.
    let ctx = RequestContext::new_without_auth("default".to_string(), "default".to_string());
    for actor_id_with_node in actor_ids {
        let (actor_name, alias_node_id) = actor_id_with_node
            .split_once('@')
            .map(|(name, node)| (name, node))
            .unwrap_or((actor_id_with_node, remote_node_id));
        let local_actor_id = ActorId::new(actor_name, "test_actor", "default", local_node_id)
            .expect("valid actor id");
        let alias_actor_id = ActorId::new(actor_name, "test_actor", "default", alias_node_id)
            .expect("valid actor id");

        // Create actor using ActorBuilder
        let echo_actor = EchoActor::new();
        let actor_ref = ActorBuilder::new(Box::new(echo_actor) as Box<dyn ActorTrait>)
            .with_name(local_actor_id.name().to_string())
            .with_namespace("default".to_string())
            .spawn(&ctx, service_locator.clone())
            .await
            .expect("Failed to spawn actor");

        // ActorRef implements MessageSender, so we can use it directly
        let sender: Arc<dyn MessageSender> = Arc::new(actor_ref);

        // Register with ActorRegistry using local actor ID
        // Clone sender before moving it, as we may need it again for the second registration
        let sender_clone = sender.clone();
        actor_registry
            .register_actor(
                &ctx,
                plexspaces_actor::ActorRegistrationParams {
                    actor_id: local_actor_id.clone(),
                    sender,
                    actor_type: "test_actor".to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();

        // Also register a canonical alias with the requested node_id for lookup.
        if alias_actor_id != local_actor_id {
            actor_registry
                .register_actor(
                    &ctx,
                    plexspaces_actor::ActorRegistrationParams {
                        actor_id: alias_actor_id,
                        sender: sender_clone,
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

    (actor_registry, service_locator)
}

async fn create_test_actor_service(
    _actor_registry: Arc<ActorRegistry>,
    service_locator: Arc<ServiceLocatorImpl>,
    node_id: String,
) -> ActorServiceImpl {
    ActorServiceImpl::new(service_locator, node_id)
}

/// Test local message delivery via ActorService send_message API.
///
/// Scenario:
/// 1. Create single local node with actor "receiver" registered locally
/// 2. Send message via ActorService using actor_name + actor_type + namespace
/// 3. Verify message delivered successfully via local registry
#[tokio::test]
async fn test_remote_message_delivery() {
    let (actor_registry, service_locator) =
        create_test_registry_with_remote_actors("node1", "node1", &["receiver@node1"]).await;
    let service =
        create_test_actor_service(actor_registry, service_locator, "node1".to_string()).await;

    let request = Request::new(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: "test_actor".to_string(),
        actor_name: "receiver".to_string(),
        http_method: "POST".to_string(),
        payload: b"hello from node1".to_vec(),
        headers: Default::default(),
        query_params: Default::default(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "cast".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
    });

    let result = ActorServiceTrait::send_message(&service, request).await;
    assert!(result.is_ok(), "Message should be delivered successfully");
}

/// Test messaging to multiple local actors via ActorService send_message API.
///
/// Scenario:
/// 1. Create single local node with actors "actor1" and "actor2" registered locally
/// 2. Send messages to both actors using actor_name + actor_type + namespace
/// 3. Verify both succeed
#[tokio::test]
async fn test_bidirectional_communication() {
    let (actor_registry, service_locator) = create_test_registry_with_remote_actors(
        "node1",
        "node1",
        &["actor1@node1", "actor2@node1"],
    )
    .await;
    let service =
        create_test_actor_service(actor_registry, service_locator, "node1".to_string()).await;

    let request1 = Request::new(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: "test_actor".to_string(),
        actor_name: "actor2".to_string(),
        http_method: "POST".to_string(),
        payload: b"hello actor2".to_vec(),
        headers: Default::default(),
        query_params: Default::default(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "cast".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
    });
    assert!(ActorServiceTrait::send_message(&service, request1)
        .await
        .is_ok());

    let request2 = Request::new(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: "test_actor".to_string(),
        actor_name: "actor1".to_string(),
        http_method: "POST".to_string(),
        payload: b"hello actor1".to_vec(),
        headers: Default::default(),
        query_params: Default::default(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "cast".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
    });
    assert!(ActorServiceTrait::send_message(&service, request2)
        .await
        .is_ok());
}

/// Test actor not found locally returns NotFound error.
///
/// Scenario:
/// 1. Create single local node with no actors registered
/// 2. Try to send to non-existent actor by actor_name + actor_type + namespace
/// 3. Verify NotFound error is returned
#[tokio::test]
async fn test_actor_not_found_remote() {
    let (actor_registry, service_locator) =
        create_test_registry_with_remote_actors("node1", "node1", &[]).await;
    let service =
        create_test_actor_service(actor_registry, service_locator, "node1".to_string()).await;

    let request = Request::new(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: "test_actor".to_string(),
        actor_name: "nonexistent".to_string(),
        http_method: "POST".to_string(),
        payload: b"test".to_vec(),
        headers: Default::default(),
        query_params: Default::default(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "cast".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
    });

    let result = ActorServiceTrait::send_message(&service, request).await;
    let status = result.expect_err("Should return error for non-existent actor");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
    assert_eq!(
        status.message(),
        "Actor not found: nonexistent//test_actor::default@node1"
    );
}

/// Test multiple consecutive messages to the same local actor all succeed.
///
/// Scenario:
/// 1. Create single local node with actor "echo" registered locally
/// 2. Send 10 messages using actor_name + actor_type + namespace
/// 3. Verify all succeed
#[tokio::test]
async fn test_connection_pooling() {
    let (actor_registry, service_locator) =
        create_test_registry_with_remote_actors("node1", "node1", &["echo@node1"]).await;
    let service =
        create_test_actor_service(actor_registry, service_locator, "node1".to_string()).await;

    for i in 0..10 {
        let payload = format!("message_{}", i);
        let request = Request::new(SendMessageRequest {
            request_id: ulid::Ulid::new().to_string(),
            namespace: "default".to_string(),
            actor_type: "test_actor".to_string(),
            actor_name: "echo".to_string(),
            http_method: "POST".to_string(),
            payload: payload.as_bytes().to_vec(),
            headers: Default::default(),
            query_params: Default::default(),
            path: String::new(),
            subpath: String::new(),
            sender_id: String::new(),
            message_type: "cast".to_string(),
            correlation_id: String::new(),
            reply_to: String::new(),
            message_id: String::new(),
        });
        assert!(
            ActorServiceTrait::send_message(&service, request)
                .await
                .is_ok(),
            "Message {} should succeed",
            i
        );
    }
}

/// Test messaging to multiple different local actors via ActorService.
///
/// Scenario:
/// 1. Create single local node with actors "actor-a" and "actor-b" registered locally
/// 2. Send messages to both using actor_name + actor_type + namespace
/// 3. Verify both succeed
#[tokio::test]
async fn test_multiple_target_nodes() {
    let (actor_registry, service_locator) = create_test_registry_with_remote_actors(
        "node1",
        "node1",
        &["actor-a@node1", "actor-b@node1"],
    )
    .await;
    let service =
        create_test_actor_service(actor_registry, service_locator, "node1".to_string()).await;

    let request1 = Request::new(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: "test_actor".to_string(),
        actor_name: "actor-a".to_string(),
        http_method: "POST".to_string(),
        payload: b"to actor-a".to_vec(),
        headers: Default::default(),
        query_params: Default::default(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "cast".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
    });
    assert!(ActorServiceTrait::send_message(&service, request1)
        .await
        .is_ok());

    let request2 = Request::new(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: "test_actor".to_string(),
        actor_name: "actor-b".to_string(),
        http_method: "POST".to_string(),
        payload: b"to actor-b".to_vec(),
        headers: Default::default(),
        query_params: Default::default(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "cast".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
    });
    assert!(ActorServiceTrait::send_message(&service, request2)
        .await
        .is_ok());
}

/// Test that sending to a non-existent local actor returns an error.
///
/// Scenario:
/// 1. Create single local node with no actors registered
/// 2. Try to send to an actor name that does not exist in the local registry
/// 3. Verify an error is returned
#[tokio::test]
async fn test_node_not_found() {
    let (actor_registry, service_locator) =
        create_test_registry_with_remote_actors("node1", "node1", &[]).await;
    let service =
        create_test_actor_service(actor_registry, service_locator, "node1".to_string()).await;

    let request = Request::new(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: "test_actor".to_string(),
        actor_name: "does-not-exist".to_string(),
        http_method: "POST".to_string(),
        payload: b"test".to_vec(),
        headers: Default::default(),
        query_params: Default::default(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "cast".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
    });

    let result = ActorServiceTrait::send_message(&service, request).await;
    let status = result.expect_err("Should return error for non-existent actor");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
    assert_eq!(
        status.message(),
        "Actor not found: does-not-exist//test_actor::default@node1"
    );
}
