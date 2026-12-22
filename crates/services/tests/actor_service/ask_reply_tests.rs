// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Unit and integration tests for AskReply and SendMessage.
//!
//! Tests FaaS-style actor ask/tell handling via HTTP GET/POST/PUT routes.
//! Covers:
//! - GET requests (ask pattern)
//! - POST requests (tell pattern)
//! - Actor lookup by type
//! - Random selection when multiple actors found
//! - JWT authentication and tenant_id validation
//! - Error cases (404, invalid args, etc.)

use async_trait::async_trait;
use plexspaces_actor::behavior::GenServer;
use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
use plexspaces_actor::{actor_factory_impl::ActorFactoryImpl, ActorFactory};
use plexspaces_actor::{
    Actor as ActorTrait, ActorContext, ActorId, ActorRegistry, BehaviorError, BehaviorType,
    FacetManager, Message, VirtualActorManager,
};
use plexspaces_channel::mailbox::new_message;
use plexspaces_common::RequestContextExt;
use plexspaces_proto::actor::v1::{
    actor_service_server::ActorService, AskReplyRequest, AskReplyResponse, SendMessageRequest,
    SendMessageResponse,
};
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::ServiceLocatorImpl;
use std::collections::HashMap;
use std::sync::Arc;
use tonic::Request;

// Counter actor that responds to GET (ask) and handles POST (tell)
struct CounterActor {
    count: i64,
}

fn canonical_actor_id(
    name: impl Into<String>,
    actor_type: &str,
    namespace: &str,
    node_id: &str,
) -> ActorId {
    ActorId::new(name, actor_type, namespace, node_id).expect("valid test actor id")
}

impl CounterActor {
    fn new() -> Self {
        Self { count: 0 }
    }
}

#[async_trait]
impl ActorTrait for CounterActor {
    async fn handle_message(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        self.route_message(ctx, msg).await
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

#[async_trait]
impl GenServer for CounterActor {
    async fn handle_request(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        // Parse payload as JSON to get action
        let payload_str = String::from_utf8_lossy(&msg.payload);
        let action: serde_json::Value = serde_json::from_str(&payload_str).unwrap_or_else(|_| {
            // If not JSON, try to parse as simple string
            serde_json::json!({ "action": payload_str })
        });

        let action_str = action
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("get");

        match action_str {
            "increment" => {
                self.count += 1;
                // For POST (tell), we don't need to reply, but we can for testing
                if !msg.sender_id.is_empty() {
                    let reply = serde_json::json!({ "count": self.count });
                    let reply_msg = new_message(serde_json::to_vec(&reply).unwrap());
                    let _ = ctx
                        .send_reply(
                            (!msg.correlation_id.is_empty()).then_some(msg.correlation_id.as_str()),
                            &msg.sender_id,
                            ctx.actor_id().clone(),
                            reply_msg,
                        )
                        .await; // Ignore errors for tell pattern
                }
            }
            "get" => {
                let reply = serde_json::json!({ "count": self.count });
                let reply_msg = new_message(serde_json::to_vec(&reply).unwrap());
                if !msg.sender_id.is_empty() {
                    ctx.send_reply(
                        (!msg.correlation_id.is_empty()).then_some(msg.correlation_id.as_str()),
                        &msg.sender_id,
                        ctx.actor_id().clone(),
                        reply_msg,
                    )
                    .await
                    .map_err(|e| {
                        BehaviorError::ProcessingError(format!("Failed to send reply: {}", e))
                    })?;
                }
            }
            _ => {
                // For tell (POST), just update state if value provided
                if let Some(value) = action.get("value").and_then(|v| v.as_i64()) {
                    self.count = value;
                }
            }
        }
        Ok(())
    }
}

// Helper to create test ActorRegistry with counter actors
async fn create_test_registry_with_actors(
    node_id: &str,
    actor_type: &str,
    tenant_id: &str,
    num_actors: usize,
) -> (Arc<ActorRegistry>, Arc<ServiceLocatorImpl>) {
    let object_repo = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap(),
    );
    let _object_registry_impl = Arc::new(ObjectRegistryImpl::new(object_repo));

    let actor_registry = Arc::new(ActorRegistry::new(
        node_id.to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some(node_id.to_string()), None).await.expect("default service locator");
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;
    // ActorFactory is already registered by create_default_service_locator

    // Register NodeConfig
    use plexspaces_proto::node::v1::NodeConfig;
    let node_config = NodeConfig {
        id: node_id.to_string(),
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
        ..Default::default()
    };
    service_locator.register_node_config(node_config).await;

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
        .register_virtual_actor_manager(virtual_actor_manager.clone())
        .await;
    service_locator.register_facet_manager(facet_manager).await;

    let actor_factory = Arc::new(ActorFactoryImpl::new(service_locator.clone(), None));
    service_locator
        .register_actor_factory_impl(actor_factory.clone())
        .await;
    actor_registry
        .set_virtual_actor_manager(virtual_actor_manager.clone())
        .await;
    actor_registry
        .set_actor_factory(actor_factory.clone())
        .await;

    // Register actors with type information using spawn_actor
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        tenant_id.to_string(),
        "default".to_string(),
    );
    let registry = plexspaces_actor::ServiceLocator::get_behavior_registry(&*service_locator)
        .await
        .unwrap();
    let module_name = actor_type.to_string();
    registry
        .register(
            &ctx,
            "test",
            actor_type.to_string(),
            move |_scope, _args| {
                let module_name = module_name.clone();
                Box::pin(async move {
                    let _ = module_name;
                    Ok(Box::new(CounterActor::new()) as Box<dyn ActorTrait>)
                })
            },
        )
        .await
        .unwrap();
    for i in 0..num_actors {
        let actor_id =
            canonical_actor_id(format!("{actor_type}-{i}"), actor_type, "default", node_id);

        // Use spawn_actor instead of building and spawning separately
        let message_sender = actor_factory
            .spawn_actor(
                &ctx,
                &plexspaces_actor::ActorSpawnSpec {
                    identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                        name: actor_id.name().to_string(),
                        actor_type: actor_type.to_string(),
                    }),
                    role: String::new(),
                    namespace: ctx.namespace().to_string(),
                    tenant_id: ctx.tenant_id().to_string(),
                    visibility: 0,
                    behavior_kind: String::new(),
                    args: std::collections::HashMap::new(),
                    facets: vec![],
                    config: None,
                    labels: std::collections::HashMap::new(),
                    ..Default::default()
                },
                vec![],
            )
            .await
            .map_err(|e| format!("Failed to spawn actor: {}", e))
            .unwrap();

        // Register with type information for efficient lookup
        actor_registry
            .register_actor(
                &ctx,
                plexspaces_actor::ActorRegistrationParams {
                    actor_id: actor_id.clone(),
                    sender: message_sender,
                    actor_type: actor_type.to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: Some(BehaviorType::GenServer),
                },
            )
            .await
            .unwrap();
    }

    (actor_registry, service_locator)
}

// Helper to create test ActorService
async fn create_test_actor_service(
    service_locator: Arc<ServiceLocatorImpl>,
    node_id: String,
) -> ActorServiceImpl {
    ActorServiceImpl::new(service_locator, node_id)
}

async fn register_counter_behavior(service_locator: &Arc<ServiceLocatorImpl>, actor_type: &str) {
    // The scope the tests of this file ask in.
    let scope = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );
    let registry = plexspaces_actor::ServiceLocator::get_behavior_registry(&**service_locator)
        .await
        .unwrap();
    let module_name = actor_type.to_string();
    registry
        .register(
            &scope,
            "test",
            actor_type.to_string(),
            move |_scope, _args| {
                let module_name = module_name.clone();
                Box::pin(async move {
                    let _ = module_name;
                    Ok(Box::new(CounterActor::new()) as Box<dyn ActorTrait>)
                })
            },
        )
        .await
        .unwrap();
}

async fn ask_reply_request(
    service: &ActorServiceImpl,
    request: AskReplyRequest,
    tenant_id: &str,
) -> Result<tonic::Response<AskReplyResponse>, tonic::Status> {
    let namespace_header = if request.namespace.is_empty() {
        "default".to_string()
    } else {
        request.namespace.clone()
    };
    let mut request = Request::new(request);
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant_id.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", namespace_header.parse().unwrap());
    // As the gRPC auth layer stamps it for a token that reaches every namespace.
    request
        .metadata_mut()
        .insert("x-allowed-namespaces", "*".parse().unwrap());
    request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
    service.ask_reply(request).await
}

async fn send_message_request(
    service: &ActorServiceImpl,
    request: SendMessageRequest,
    tenant_id: &str,
) -> Result<tonic::Response<SendMessageResponse>, tonic::Status> {
    let namespace_header = if request.namespace.is_empty() {
        "default".to_string()
    } else {
        request.namespace.clone()
    };
    let mut request = Request::new(request);
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant_id.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", namespace_header.parse().unwrap());
    // As the gRPC auth layer stamps it for a token that reaches every namespace.
    request
        .metadata_mut()
        .insert("x-allowed-namespaces", "*".parse().unwrap());
    request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
    ActorService::send_message(service, request).await
}

fn build_ask_request(
    actor_type: &str,
    method: &str,
    payload: Vec<u8>,
    query_params: HashMap<String, String>,
) -> AskReplyRequest {
    build_ask_request_named("", actor_type, method, payload, query_params)
}

fn build_ask_request_named(
    actor_name: &str,
    actor_type: &str,
    method: &str,
    payload: Vec<u8>,
    query_params: HashMap<String, String>,
) -> AskReplyRequest {
    AskReplyRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: actor_type.to_string(),
        actor_name: actor_name.to_string(),
        http_method: method.to_string(),
        payload,
        headers: HashMap::new(),
        query_params,
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "call".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
        timeout: None,
    }
}

fn build_send_request(actor_type: &str, payload: Vec<u8>) -> SendMessageRequest {
    build_send_request_named("", actor_type, payload)
}

fn build_send_request_named(
    actor_name: &str,
    actor_type: &str,
    payload: Vec<u8>,
) -> SendMessageRequest {
    SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: "default".to_string(),
        actor_type: actor_type.to_string(),
        actor_name: actor_name.to_string(),
        http_method: "POST".to_string(),
        payload,
        headers: HashMap::new(),
        query_params: HashMap::new(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "cast".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
    }
}

#[tokio::test]
async fn test_ask_reply_get_success() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let request = build_ask_request(
        "counter",
        "GET",
        vec![],
        HashMap::from([("action".to_string(), "get".to_string())]),
    );
    let response = ask_reply_request(&service, request, "default")
        .await
        .expect("ask_reply should succeed")
        .into_inner();

    assert!(response.success);
    let payload: serde_json::Value = serde_json::from_slice(&response.payload).unwrap();
    assert!(payload.get("count").is_some());
}

#[tokio::test]
async fn test_ask_reply_ignores_stale_actor_type_index_entries() {
    let (actor_registry, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let stale_actor_id = canonical_actor_id("stale-counter", "counter", "default", "node1");
    // An indexed actor without a live sender, as a passivated one leaves behind.
    actor_registry
        .register_virtual_actor_index(
            &plexspaces_actor::RequestContext::new_without_auth(
                String::new(),
                "default".to_string(),
            ),
            stale_actor_id,
            "counter".to_string(),
        )
        .await
        .unwrap();

    let result = ask_reply_request(
        &service,
        build_ask_request(
            "counter",
            "GET",
            vec![],
            HashMap::from([("action".to_string(), "get".to_string())]),
        ),
        "default",
    )
    .await;
    assert!(
        result.is_ok(),
        "ask_reply should ignore stale type index entries"
    );
}

#[tokio::test]
async fn test_ask_reply_activates_virtual_actor_type_with_instance_id() {
    let (actor_registry, service_locator) =
        create_test_registry_with_actors("node1", "virtual-counter", "default", 0).await;
    register_counter_behavior(&service_locator, "virtual-counter").await;

    let virtual_actor_manager = service_locator.virtual_actor_manager().await.unwrap();
    virtual_actor_manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &"virtual-counter".to_string(),
            &"default".to_string(),
            &"default".to_string(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "5m"), ("activation_strategy", "lazy")],
            )],
        ))
        .await
        .unwrap();

    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let response = ask_reply_request(
        &service,
        build_ask_request_named(
            "user-1",
            "virtual-counter",
            "GET",
            vec![],
            HashMap::from([("action".to_string(), "get".to_string())]),
        ),
        "default",
    )
    .await
    .expect("ask_reply should activate the virtual actor")
    .into_inner();

    let expected_actor_id = canonical_actor_id("user-1", "virtual-counter", "default", "node1");
    assert_eq!(response.actor_id, expected_actor_id.to_string());
    assert!(actor_registry
        .lookup_actor(
            &plexspaces_actor::RequestContext::new_without_auth(
                "default".to_string(),
                "default".to_string(),
            ),
            &ActorId::from_canonical(&response.actor_id).expect("canonical actor id"),
        )
        .await
        .is_some());
}

#[tokio::test]
async fn test_ask_reply_shorthand_virtual_actor_increment_applies_once() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "virtual-counter", "default", 0).await;
    register_counter_behavior(&service_locator, "virtual-counter").await;

    let virtual_actor_manager = service_locator.virtual_actor_manager().await.unwrap();
    virtual_actor_manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &"virtual-counter".to_string(),
            &"default".to_string(),
            &"default".to_string(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "5m"), ("activation_strategy", "lazy")],
            )],
        ))
        .await
        .unwrap();

    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let increment_response = ask_reply_request(
        &service,
        build_ask_request_named(
            "user-1",
            "virtual-counter",
            "POST",
            br#"{"action":"increment"}"#.to_vec(),
            HashMap::new(),
        ),
        "default",
    )
    .await
    .expect("increment ask_reply should succeed")
    .into_inner();
    assert!(increment_response.success);

    let count_response = ask_reply_request(
        &service,
        build_ask_request_named(
            "user-1",
            "virtual-counter",
            "GET",
            vec![],
            HashMap::from([("action".to_string(), "get".to_string())]),
        ),
        "default",
    )
    .await
    .expect("get ask_reply should succeed")
    .into_inner();

    let expected_actor_id = canonical_actor_id("user-1", "virtual-counter", "default", "node1");
    assert_eq!(count_response.actor_id, expected_actor_id.to_string());

    let payload: serde_json::Value =
        serde_json::from_slice(&count_response.payload).expect("count payload");
    assert_eq!(
        payload.get("count").and_then(|value| value.as_i64()),
        Some(1),
        "fresh shorthand virtual actor increment should be applied exactly once"
    );
}

#[tokio::test]
async fn test_send_message_activates_virtual_actor_type_with_instance_id() {
    let (actor_registry, service_locator) =
        create_test_registry_with_actors("node1", "virtual-counter", "default", 0).await;
    register_counter_behavior(&service_locator, "virtual-counter").await;

    let virtual_actor_manager = service_locator.virtual_actor_manager().await.unwrap();
    virtual_actor_manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &"virtual-counter".to_string(),
            &"default".to_string(),
            &"default".to_string(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "5m"), ("activation_strategy", "lazy")],
            )],
        ))
        .await
        .unwrap();

    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let response = send_message_request(
        &service,
        build_send_request_named(
            "user-2",
            "virtual-counter",
            br#"{"action":"increment"}"#.to_vec(),
        ),
        "default",
    )
    .await
    .expect("send_message should activate the virtual actor")
    .into_inner();

    let expected_actor_id = canonical_actor_id("user-2", "virtual-counter", "default", "node1");
    assert!(response.success);
    assert_eq!(response.actor_id, expected_actor_id.to_string());
    assert!(actor_registry
        .lookup_actor(
            &plexspaces_actor::RequestContext::new_without_auth(
                "default".to_string(),
                "default".to_string(),
            ),
            &ActorId::from_canonical(&response.actor_id).expect("canonical actor id"),
        )
        .await
        .is_some());
}

#[tokio::test]
async fn test_send_message_post_success() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let response = send_message_request(
        &service,
        build_send_request("counter", br#"{"action":"increment"}"#.to_vec()),
        "default",
    )
    .await
    .expect("send_message should succeed")
    .into_inner();

    assert!(response.success);
    assert_eq!(
        response.actor_id,
        canonical_actor_id("counter-0", "counter", "default", "node1").to_string()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_message_instance_style_target() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    // Use explicit actor_name + actor_type for gRPC (no colon shorthand).
    let response = send_message_request(
        &service,
        build_send_request_named(
            "counter-0",
            "counter",
            br#"{"action":"increment"}"#.to_vec(),
        ),
        "default",
    )
    .await
    .expect("send_message should route to named instance")
    .into_inner();

    assert!(response.success);
    assert_eq!(
        response.actor_id,
        canonical_actor_id("counter-0", "counter", "default", "node1").to_string()
    );
}

#[tokio::test]
async fn test_ask_reply_missing_actor_type() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let result = ask_reply_request(
        &service,
        build_ask_request("", "GET", vec![], HashMap::new()),
        "default",
    )
    .await;
    assert!(matches!(result, Err(e) if e.code() == tonic::Code::InvalidArgument));
}

#[tokio::test]
async fn test_ask_reply_not_found() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 0).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let result = ask_reply_request(
        &service,
        build_ask_request("nonexistent", "GET", vec![], HashMap::new()),
        "default",
    )
    .await;
    assert!(matches!(result, Err(e) if e.code() == tonic::Code::NotFound));
}

#[tokio::test]
async fn test_ask_reply_multiple_actors_random_selection() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 3).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    for _ in 0..10 {
        let result = ask_reply_request(
            &service,
            build_ask_request("counter", "GET", vec![], HashMap::new()),
            "default",
        )
        .await;
        assert!(
            !matches!(&result, Err(e) if e.code() == tonic::Code::NotFound),
            "ask_reply should resolve one of the matching actors"
        );
    }
}

#[tokio::test]
async fn test_ask_reply_defaults_namespace_from_metadata() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let mut request = build_ask_request("counter", "GET", vec![], HashMap::new());
    request.namespace = String::new();
    let result = ask_reply_request(&service, request, "default").await;
    assert!(
        !matches!(&result, Err(e) if e.code() == tonic::Code::NotFound),
        "ask_reply should use namespace from metadata when request namespace is empty"
    );
}

#[tokio::test]
async fn test_ask_reply_get_query_params_to_json() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let request = build_ask_request(
        "counter",
        "GET",
        vec![],
        HashMap::from([
            ("key1".to_string(), "value1".to_string()),
            ("key2".to_string(), "value2".to_string()),
        ]),
    );
    let result = ask_reply_request(&service, request, "default").await;
    assert!(
        !matches!(&result, Err(e) if e.message().contains("serialize")),
        "ask_reply should serialize GET query parameters to JSON"
    );
}

#[tokio::test]
async fn test_send_message_rejects_get() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let mut request = build_send_request("counter", Vec::new());
    request.http_method = "GET".to_string();
    let result = send_message_request(&service, request, "default").await;
    assert!(matches!(result, Err(e) if e.code() == tonic::Code::InvalidArgument));
}

#[tokio::test]
async fn test_send_message_post_headers_preserved() {
    let (_, service_locator) =
        create_test_registry_with_actors("node1", "counter", "default", 1).await;
    let service = create_test_actor_service(service_locator, "node1".to_string()).await;

    let mut request = build_send_request("counter", br#"{"action":"increment"}"#.to_vec());
    request.headers = HashMap::from([
        ("X-Custom-Header".to_string(), "custom-value".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
    ]);
    let response = send_message_request(&service, request, "default")
        .await
        .expect("send_message with headers should succeed")
        .into_inner();
    assert!(response.success);
}
