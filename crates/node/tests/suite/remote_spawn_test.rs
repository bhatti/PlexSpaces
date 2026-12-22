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

//! Remote Actor Spawning Tests
//!
//! Tests for Erlang-style spawn/4 equivalent remote actor spawning.

use std::sync::Arc;

use plexspaces_test_utils::test_db::TestDb;

use plexspaces_actor::{ActorId, RequestContextExt, ServiceLocator};
use plexspaces_node::{default_node_config, Node, NodeId};
use plexspaces_proto::{
    actor::v1::{ActorSpawnSpec, ActorVisibility, SpawnActorRequest},
    common::v1::ActorIdentity,
    ActorService as ActorServiceTrait, ActorServiceServer,
};
use tonic::Request;

fn spawn_actor_grpc_request(
    namespace: &str,
    actor_type: &str,
    role: &str,
    instance_name: &str,
) -> SpawnActorRequest {
    SpawnActorRequest {
        request_id: ulid::Ulid::new().to_string(),
        spec: Some(ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: instance_name.to_string(),
                actor_type: actor_type.to_string(),
            }),
            role: role.to_string(),
            namespace: String::new(),
            behavior_kind: String::new(),
            ..Default::default()
        }),
        namespace: namespace.to_string(),
        instances_count: 1,
    }
}

/// The tenant and namespace [`grpc_request_with_ctx`] spawns in: the scope behavior classes are
/// registered in (the behavior registry is keyed by scope).
fn behavior_scope() -> plexspaces_actor::RequestContext {
    use plexspaces_actor::RequestContextExt;
    plexspaces_actor::RequestContext::new_without_auth(
        "test-tenant".to_string(),
        "default".to_string(),
    )
}

fn grpc_request_with_ctx<T>(body: T, namespace: &str) -> Request<T> {
    let mut req = Request::new(body);
    req.metadata_mut()
        .insert("x-tenant-id", "test-tenant".parse().unwrap());
    req.metadata_mut()
        .insert("x-namespace", namespace.parse().unwrap());
    super::test_helpers::grant_all_namespaces(&mut req);
    req
}

/// Helper to create a test node
async fn create_test_node(id: &str, port: u16) -> (TestDb, Arc<Node>) {
    let test_db = TestDb::new();
    let mut config = default_node_config();
    config.listen_addr = format!("127.0.0.1:{}", port);
    config.heartbeat_interval_ms = 100;

    let node = Node::new(NodeId::new(id), config);
    node.set_release_spec(test_db.release_spec()).await;
    (test_db, Arc::new(node))
}

#[tokio::test]
async fn test_spawn_actor_basic() {
    // Create a node and initialize services (required for ActorFactory to be available)
    let (_db, node) = create_test_node("test-node", 9501).await;
    node.initialize_services().await.unwrap();

    // Register a behavior so ActorFactory can create "test_actor" type actors
    use plexspaces_actor::behavior::MockBehavior;
    use plexspaces_actor::ServiceLocator;
    let behavior_registry = node
        .service_locator()
        .get_behavior_registry()
        .await
        .unwrap();
    behavior_registry
        .register_simple(&behavior_scope(), "test", "test_actor", || {
            Box::pin(async move {
                Ok(Box::new(MockBehavior::new()) as Box<dyn plexspaces_actor::Actor>)
            })
        })
        .await
        .unwrap();

    // Create gRPC service
    let service = plexspaces_services::actor_service::ActorServiceImpl::new(
        node.service_locator(),
        node.id().as_str().to_string(),
    );

    // Create SpawnActorRequest (target node is implicit from gRPC endpoint)
    let request = grpc_request_with_ctx(
        spawn_actor_grpc_request("default", "test_actor", "test_actor", ""),
        "default",
    );

    // Spawn actor via gRPC
    let response = ActorServiceTrait::spawn_actor(&service, request).await;

    // Should succeed
    assert!(
        response.is_ok(),
        "spawn_actor should succeed: {:?}",
        response.as_ref().err()
    );

    let resp = response.unwrap().into_inner();

    // Should return canonical actor_ref with the target node encoded in the ID
    let actor_id = ActorId::from_canonical(&resp.actor_ref).expect("spawn should return ActorId");
    assert!(
        actor_id.node_id() == "test-node",
        "actor_ref should target test-node"
    );

    // Should return actor details
    assert!(resp.actor.is_some(), "actor details should be present");
    let actor = resp.actor.unwrap();
    assert_eq!(actor.actor_type, "test_actor");
    assert_eq!(actor.node_id, "test-node");
}

#[tokio::test]
async fn test_spawn_remote_actor_missing_target_node() {
    let (_db, node) = create_test_node("test-node", 9502).await;
    let service = plexspaces_services::actor_service::ActorServiceImpl::new(
        node.service_locator(),
        node.id().as_str().to_string(),
    );

    // Missing actor_type (should fail)
    let request = Request::new(spawn_actor_grpc_request("", "", "", ""));

    let response = ActorServiceTrait::spawn_actor(&service, request).await;

    // Should fail with invalid_argument
    let err = response.unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message().contains("actor_type")
            || err.message().contains("Missing")
            || err.message().contains("spec.identity")
    );
}

#[tokio::test]
async fn test_spawn_remote_actor_missing_actor_type() {
    let (_db, node) = create_test_node("test-node", 9503).await;
    let service = plexspaces_services::actor_service::ActorServiceImpl::new(
        node.service_locator(),
        node.id().as_str().to_string(),
    );

    // Missing actor_type
    let request = Request::new(spawn_actor_grpc_request("default", "", "", ""));

    let response = ActorServiceTrait::spawn_actor(&service, request).await;

    // Should fail with invalid_argument
    let err = response.unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message().contains("actor_type")
            || err.message().contains("Missing")
            || err.message().contains("spec.identity")
    );
}

#[tokio::test]
async fn test_spawn_remote_actor_wrong_node() {
    let (_db, node) = create_test_node("node1", 9504).await;
    node.initialize_services().await.unwrap();

    // Register behavior so ActorFactory can create "test_actor" type actors
    use plexspaces_actor::behavior::MockBehavior;
    use plexspaces_actor::ServiceLocator;
    let behavior_registry = node
        .service_locator()
        .get_behavior_registry()
        .await
        .unwrap();
    behavior_registry
        .register_simple(&behavior_scope(), "test", "test_actor", || {
            Box::pin(async move {
                Ok(Box::new(MockBehavior::new()) as Box<dyn plexspaces_actor::Actor>)
            })
        })
        .await
        .unwrap();

    let service = plexspaces_services::actor_service::ActorServiceImpl::new(
        node.service_locator(),
        node.id().as_str().to_string(),
    );

    // gRPC spawn_actor always spawns on the node receiving the request
    // The test for "wrong node" doesn't make sense anymore since target is implicit
    // This test is now redundant - spawn_actor always succeeds on the receiving node
    let request = grpc_request_with_ctx(
        spawn_actor_grpc_request("default", "test_actor", "test_actor", ""),
        "default",
    );

    let response = ActorServiceTrait::spawn_actor(&service, request).await;

    // Should succeed - spawns on node1 (the node receiving the request)
    assert!(
        response.is_ok(),
        "spawn_actor should succeed on receiving node: {:?}",
        response.as_ref().err()
    );
}

#[tokio::test]
async fn test_spawn_multiple_remote_actors() {
    let (_db, node) = create_test_node("test-node", 9505).await;
    node.initialize_services().await.unwrap();

    // Register behavior so ActorFactory can create each actor type
    use plexspaces_actor::behavior::MockBehavior;
    use plexspaces_actor::ServiceLocator;
    let behavior_registry = node
        .service_locator()
        .get_behavior_registry()
        .await
        .unwrap();
    for i in 0..3 {
        let type_name = format!("test_actor_{}", i);
        behavior_registry
            .register_simple(&behavior_scope(), "test", type_name, || {
                Box::pin(async move {
                    Ok(Box::new(MockBehavior::new()) as Box<dyn plexspaces_actor::Actor>)
                })
            })
            .await
            .unwrap();
    }

    let service = plexspaces_services::actor_service::ActorServiceImpl::new(
        node.service_locator(),
        node.id().as_str().to_string(),
    );

    // Spawn 3 actors
    for i in 0..3 {
        let request = grpc_request_with_ctx(
            spawn_actor_grpc_request(
                "default",
                &format!("test_actor_{}", i),
                &format!("test_actor_{}", i),
                "",
            ),
            "default",
        );

        let response = ActorServiceTrait::spawn_actor(&service, request).await;
        assert!(response.is_ok(), "spawn {} should succeed", i);

        let resp = response.unwrap().into_inner();
        let actor_id =
            ActorId::from_canonical(&resp.actor_ref).expect("spawn should return ActorId");
        assert_eq!(actor_id.node_id(), "test-node");
    }

    // All 3 should be registered with node
    // (We'd need node.list_actors() to verify, but testing spawn succeeded is enough)
}

#[tokio::test]
async fn test_spawn_remote_actor_via_grpc() {
    use plexspaces_actor::behavior::MockBehavior;
    use plexspaces_actor::ServiceLocator;
    use plexspaces_node::NodeBuilder;
    use plexspaces_services::actor_service::ActorServiceImpl;
    use tonic::transport::Server;

    let test_db = TestDb::new();

    let node = Arc::new(
        NodeBuilder::new("node1")
            .with_shared_db_connection_string(test_db.url())
            .with_auth_disabled()
            .build()
            .await,
    );

    // Register a behavior so spawn can succeed
    let behavior_registry = node
        .service_locator()
        .get_behavior_registry()
        .await
        .unwrap();
    behavior_registry
        .register_simple(&behavior_scope(), "test", "remote_test_actor", || {
            Box::pin(async move {
                Ok(Box::new(MockBehavior::new()) as Box<dyn plexspaces_actor::Actor>)
            })
        })
        .await
        .unwrap();

    // Start gRPC server on a random port
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let service = ActorServiceImpl::new(node.service_locator(), "node1".to_string());
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound_addr = listener.local_addr().unwrap();
    let server_url = format!("http://{}", bound_addr);
    tokio::spawn(async move {
        Server::builder()
            .add_service(ActorServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .ok();
    });
    tokio::task::yield_now().await;

    // Spawn actor via gRPC using direct proto client with namespace headers
    use plexspaces_proto::ActorServiceClient;
    let mut grpc_client = ActorServiceClient::connect(server_url.clone())
        .await
        .expect("should connect");
    let spawn_req = spawn_actor_grpc_request("default", "remote_test_actor", "", "test-actor-1");
    let response = grpc_client
        .spawn_actor(grpc_request_with_ctx(spawn_req, "default"))
        .await;
    assert!(
        response.is_ok(),
        "gRPC spawn should succeed: {:?}",
        response.err()
    );

    let resp = response.unwrap().into_inner();
    assert!(!resp.actor_ref.is_empty(), "actor_ref should not be empty");
    let actor_id = ActorId::from_canonical(&resp.actor_ref).expect("valid actor id");
    assert_eq!(actor_id.node_id(), "node1");
}

// =============================================================================
// Tests merged from remote_routing.rs (5 tests)
// =============================================================================

use plexspaces_actor::ActorRef;
use plexspaces_actor::{Actor, ActorBuilder, ActorContext, BehaviorError, BehaviorType, Message};
use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use plexspaces_services::actor_service::ActorServiceImpl;
use tonic::transport::Server;

use super::test_helpers::{lookup_actor_ref, spawn_actor_helper, test_runtime_actor_id};

/// Actor that counts received messages and notifies waiting tests.
struct CountingActor {
    notify: Arc<tokio::sync::Notify>,
    count: Arc<std::sync::atomic::AtomicUsize>,
}

impl CountingActor {
    fn new(notify: Arc<tokio::sync::Notify>, count: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self { notify, count }
    }
}

#[async_trait::async_trait]
impl Actor for CountingActor {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_one();
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

/// Helper to create a test message
fn create_routing_test_message(payload: Vec<u8>) -> plexspaces_actor::Message {
    plexspaces_actor::Message {
        id: ulid::Ulid::new().to_string(),
        payload,
        ..Default::default()
    }
}

/// Helper to start a gRPC server for testing
async fn start_test_server(node: Arc<Node>) -> String {
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let service = ActorServiceImpl::new(node.service_locator(), node.id().as_str().to_string());

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound_addr = listener.local_addr().unwrap();

    // This server has no auth layer. The interceptor does what the receiving node's layer does
    // for a delegated node call: stamps the wildcard grant of the (already authorized) tenant.
    let granted = ActorServiceServer::with_interceptor(service, |mut req: Request<()>| {
        super::test_helpers::grant_all_namespaces(&mut req);
        Ok(req)
    });
    tokio::spawn(async move {
        Server::builder()
            .add_service(granted)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .expect("Server failed");
    });

    assert!(
        plexspaces_test_utils::net::wait_until_listening(
            bound_addr,
            super::test_helpers::HANG_GUARD
        )
        .await,
        "gRPC test server on {bound_addr} never listened"
    );

    bound_addr.to_string()
}

#[tokio::test]
async fn test_node_route_local_message() {
    use plexspaces_node::NodeBuilder;

    let test_db = TestDb::new();

    let node = Arc::new(
        NodeBuilder::new("node1")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let actor_id = test_runtime_actor_id("test-actor", "node1");
    let mut mailbox_config = MailboxConfig::default();
    mailbox_config.capacity = 1000;
    let (mailbox_inner, mut mailbox_rx) = Mailbox::new(
        mailbox_config,
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let service_locator = node.service_locator().clone();
    let actor_ref = ActorRef::local(
        actor_id.clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    let wrapper = Arc::new(ActorRef::local(
        actor_id.clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry: Arc<plexspaces_actor::ActorRegistry> = node
        .service_locator()
        .actor_registry()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError("ActorRegistry not found".to_string())
        })
        .unwrap();
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );
    actor_registry
        .register_actor(
            &ctx,
            plexspaces_actor::ActorRegistrationParams {
                actor_id: actor_id.clone(),
                sender: wrapper,
                actor_type: "gen_server".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    let message = create_routing_test_message(vec![1, 2, 3]);
    let result = actor_ref.tell(&ctx, message).await;

    assert!(result.is_ok(), "Local routing should succeed");
    let received = mailbox_rx.dequeue().await;
    assert!(received.is_some(), "Message should be in mailbox");
}

#[tokio::test]
async fn test_node_route_remote_message() {
    use plexspaces_node::NodeBuilder;
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};

    let test_db = TestDb::new();

    let notify = Arc::new(tokio::sync::Notify::new());
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let node1 = Arc::new(
        NodeBuilder::new("route-msg-node1")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    let node2 = Arc::new(
        NodeBuilder::new("route-msg-node2")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Spawn CountingActor on node2 via actor factory
    let behavior = Box::new(CountingActor::new(notify.clone(), count.clone()));
    let actor_instance = ActorBuilder::new(behavior)
        .with_name("remote-actor")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();
    let actor_ref2 = spawn_actor_helper(&node2, actor_instance).await.unwrap();

    // Start gRPC server for node2
    let node2_address = start_test_server(node2.clone()).await;

    // Register node2's gRPC address in node1's object registry
    let object_registry = node1.service_locator().get_object_registry().await.unwrap();
    let reg_ctx = plexspaces_actor::RequestContext::system_admin();
    let grpc_address = node2_address
        .strip_prefix("http://")
        .unwrap_or(&node2_address)
        .to_string();
    object_registry
        .register(
            &reg_ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "route-msg-node2".to_string(),
                grpc_address,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Send a message from node1 to the actor on node2 via remote ActorRef
    let remote_actor_ref = ActorRef::remote(
        actor_ref2.id().clone(),
        "".to_string(),
        "default".to_string(),
        "route-msg-node2".to_string(),
        node1
            .service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    let tell_ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );
    let result = remote_actor_ref
        .tell(
            &tell_ctx,
            create_routing_test_message(b"{\"data\":\"routing-test\"}".to_vec()),
        )
        .await;
    assert!(
        result.is_ok(),
        "Remote routing should succeed: {:?}",
        result.err()
    );

    // Wait for the actor on node2 to process the message (up to 5s)
    tokio::time::timeout(tokio::time::Duration::from_secs(5), notify.notified())
        .await
        .expect("Message should arrive at remote actor within 5 seconds");
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "Exactly one message should have been delivered"
    );
}

#[tokio::test]
async fn test_node_route_to_unregistered_remote() {
    use plexspaces_node::NodeBuilder;

    let test_db = TestDb::new();

    let node = Arc::new(
        NodeBuilder::new("node1")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    let missing_actor_id = test_runtime_actor_id("actor", "node999");

    let message = create_routing_test_message(vec![7, 8, 9]);
    let tell_ctx = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "system".to_string(),
    );
    let result = match lookup_actor_ref(&node, &missing_actor_id).await {
        Ok(Some(actor_ref)) => actor_ref
            .tell(&tell_ctx, message)
            .await
            .map_err(|e| plexspaces_node::NodeError::DeliveryFailed(format!("{}", e))),
        Ok(None) => Err(plexspaces_node::NodeError::ActorNotFound(
            missing_actor_id.to_string(),
        )),
        Err(e) => Err(e),
    };

    assert!(
        matches!(&result, Err(plexspaces_node::NodeError::ActorNotFound(id))
            if id == &missing_actor_id.to_string()),
        "Should fail for unregistered node: {result:?}"
    );
}

#[tokio::test]
async fn test_connection_pooling() {
    use plexspaces_node::NodeBuilder;
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};

    let test_db = TestDb::new();

    let notify = Arc::new(tokio::sync::Notify::new());
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let node1 = Arc::new(
        NodeBuilder::new("pool-node1")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    let node2 = Arc::new(
        NodeBuilder::new("pool-node2")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Spawn CountingActor on node2 via actor factory
    let behavior = Box::new(CountingActor::new(notify.clone(), count.clone()));
    let actor_instance = ActorBuilder::new(behavior)
        .with_name("pooled-actor")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();
    let actor_ref2 = spawn_actor_helper(&node2, actor_instance).await.unwrap();

    // Start gRPC server for node2
    let node2_address = start_test_server(node2.clone()).await;

    // Register node2's gRPC address in node1's object registry
    let object_registry = node1.service_locator().get_object_registry().await.unwrap();
    let reg_ctx = plexspaces_actor::RequestContext::system_admin();
    let grpc_address = node2_address
        .strip_prefix("http://")
        .unwrap_or(&node2_address)
        .to_string();
    object_registry
        .register(
            &reg_ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "pool-node2".to_string(),
                grpc_address,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Send 5 messages from node1 to the actor on node2 via remote ActorRef
    let remote_actor_ref = ActorRef::remote(
        actor_ref2.id().clone(),
        "".to_string(),
        "default".to_string(),
        "pool-node2".to_string(),
        node1
            .service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    let tell_ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );
    for i in 0..5 {
        let payload = format!("{{\"seq\":{}}}", i).into_bytes();
        let result = remote_actor_ref
            .tell(&tell_ctx, create_routing_test_message(payload))
            .await;
        assert!(
            result.is_ok(),
            "Message {} should succeed: {:?}",
            i,
            result.err()
        );
    }

    // Wait for all 5 messages to be processed (up to 5s each)
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
    loop {
        let received = count.load(std::sync::atomic::Ordering::SeqCst);
        if received >= 5 {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "All 5 messages should have been delivered: got {}",
                received
            );
        }
        tokio::time::timeout(tokio::time::Duration::from_millis(100), notify.notified())
            .await
            .ok();
    }
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        5,
        "All 5 messages should have been delivered"
    );
}

#[tokio::test]
async fn test_node_discovery() {
    use plexspaces_node::NodeBuilder;

    let test_db = TestDb::new();

    let node1 = Arc::new(
        NodeBuilder::new("node1")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    let node2 = Arc::new(
        NodeBuilder::new("node2")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let node2_address = start_test_server(node2.clone()).await;

    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    let ctx = node1
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let registration = ObjectRegistration {
        object_type: ObjectType::ObjectTypeNode as i32,
        object_id: "node2".to_string(),
        grpc_address: node2_address,
        object_category: "Node".to_string(),
        ..Default::default()
    };
    let object_registry: Arc<dyn plexspaces_actor::ObjectRegistry> =
        node1.service_locator().object_registry().await.unwrap();
    object_registry.register(&ctx, registration).await.unwrap();

    let lookup_result = object_registry
        .lookup(&ctx, "node2", Some(ObjectType::ObjectTypeNode))
        .await;
    assert!(
        lookup_result.is_ok() && lookup_result.unwrap().is_some(),
        "node2 should be registered in ObjectRegistry"
    );
}
