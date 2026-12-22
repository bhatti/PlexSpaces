// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Unit and Integration Tests for ShardGroup RPCs (data-parallel sharding)
//!
//! Tests ShardGroup functionality via ActorService:
//! - CreateShardGroup: Create group with N shards
//! - DeleteShardGroup: Delete group and all shards
//! - GetShardGroup: Retrieve group metadata
//! - ListShardGroups: List groups with filtering
//! - SendToShard: Route message to specific shard by partition key
//! - ScatterGather: Query all shards in parallel, aggregate results
//!
//! TDD: Tests written first, will fail until implementation is added.

use async_trait::async_trait;
use plexspaces_actor::behavior::GenServer;
use plexspaces_actor::Message;
use plexspaces_actor::{
    Actor as ActorTrait, ActorContext, ActorRegistry, BehaviorError, BehaviorType,
    NodeRegistryTrait, RequestContext, RequestContextExt, ServiceLocator,
};
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::actor::v1::{
    actor_service_server::ActorService as ActorServiceTrait, AskReplyRequest,
    CreateShardGroupRequest, DataParallelConfig, DeleteShardGroupRequest, GetShardGroupRequest,
    ListShardGroupsRequest, MapShardGroupRequest, PartitionStrategy, RebalancePolicy,
    ScatterGatherRequest, SendMessageRequest, SendToShardRequest, ShardGroupAggregationStrategy,
    ShardGroupState, SpawnActorRequest,
};
use plexspaces_proto::common::v1::{ActorIdentity, Message as ProtoMessage};
use plexspaces_proto::node::v1::{NodeCapacity, NodeRegistration};
use plexspaces_services::actor_service::{ActorServiceImpl, ActorServiceWrapper};
use std::collections::HashMap;
use std::sync::Arc;
use tonic::Request;
use ulid::Ulid;

fn test_request<T>(inner: T) -> Request<T> {
    test_request_with_ns(inner, "test")
}

/// The tenant and namespace of [`test_request`]: the scope its behavior classes are registered in.
fn test_scope() -> RequestContext {
    RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string())
}

fn test_request_with_ns<T>(inner: T, namespace: &str) -> Request<T> {
    let mut req = Request::new(inner);
    req.metadata_mut()
        .insert("x-tenant-id", "test-tenant".parse().unwrap());
    req.metadata_mut()
        .insert("x-namespace", namespace.parse().unwrap());
    // As the gRPC auth layer stamps it for a token that reaches every namespace.
    req.metadata_mut()
        .insert("x-allowed-namespaces", "*".parse().unwrap());
    req.extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
    req
}

fn spawn_actor_request_for_test(
    namespace: &str,
    actor_type: &str,
    instance_name: &str,
    instances_count: u32,
) -> SpawnActorRequest {
    SpawnActorRequest {
        request_id: ulid::Ulid::new().to_string(),
        spec: Some(ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: instance_name.to_string(),
                actor_type: actor_type.to_string(),
            }),
            role: String::new(),
            namespace: String::new(),
            tenant_id: String::new(),
            visibility: 0,
            behavior_kind: String::new(),
            args: HashMap::new(),
            facets: vec![],
            config: None,
            labels: HashMap::new(),
            ..Default::default()
        }),
        namespace: namespace.to_string(),
        instances_count,
    }
}

/// Build CreateShardGroupRequest with unified DataParallelConfig.
/// Labels go in config.placement.required_labels for scheduler node matching.
fn new_create_shard_group_request(
    group_id: &str,
    actor_type: &str,
    shard_count: u32,
    labels: HashMap<String, String>,
) -> CreateShardGroupRequest {
    use plexspaces_proto::actor::v1::{NodePlacement, NodePlacementStrategy};
    CreateShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        config: Some(DataParallelConfig {
            group_id: group_id.to_string(),
            shard_count,
            partition_strategy: PartitionStrategy::PartitionStrategyHash as i32,
            rebalance_policy: RebalancePolicy::RebalancePolicyNone as i32,
            placement: if labels.is_empty() {
                None
            } else {
                Some(NodePlacement {
                    strategy: NodePlacementStrategy::NodePlacementStrategyUnspecified as i32,
                    cluster: String::new(),
                    node_ids: vec![],
                    required_labels: labels,
                    avoid_node_ids: vec![],
                    resource_requirements: None,
                    affinity_labels: HashMap::new(),
                })
            },
        }),
        actor_type: actor_type.to_string(),
        shard_config: None,
        initial_state: Vec::new(),
        metadata: HashMap::new(),
    }
}

/// Build CreateShardGroupRequest with explicit node_ids for multi-node placement.
/// Used by integration tests that spawn shards across multiple nodes.
fn new_create_shard_group_request_with_node_ids(
    group_id: &str,
    actor_type: &str,
    shard_count: u32,
    node_ids: Vec<String>,
) -> CreateShardGroupRequest {
    use plexspaces_proto::actor::v1::{NodePlacement, NodePlacementStrategy};
    CreateShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        config: Some(DataParallelConfig {
            group_id: group_id.to_string(),
            shard_count,
            partition_strategy: PartitionStrategy::PartitionStrategyHash as i32,
            rebalance_policy: RebalancePolicy::RebalancePolicyNone as i32,
            placement: Some(NodePlacement {
                strategy: NodePlacementStrategy::NodePlacementStrategyNodeIds as i32,
                cluster: String::new(),
                node_ids,
                required_labels: HashMap::new(),
                avoid_node_ids: vec![],
                resource_requirements: None,
                affinity_labels: HashMap::new(),
            }),
        }),
        actor_type: actor_type.to_string(),
        shard_config: None,
        initial_state: Vec::new(),
        metadata: HashMap::new(),
    }
}

/// Build CreateShardGroupRequest with registry-based placement.
/// Strategy must ignore `node_ids` and use NodeRegistry membership instead.
fn new_create_shard_group_request_from_registry(
    group_id: &str,
    actor_type: &str,
    shard_count: u32,
    cluster: &str,
    node_ids: Vec<String>,
) -> CreateShardGroupRequest {
    use plexspaces_proto::actor::v1::{NodePlacement, NodePlacementStrategy};
    CreateShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        config: Some(DataParallelConfig {
            group_id: group_id.to_string(),
            shard_count,
            partition_strategy: PartitionStrategy::PartitionStrategyHash as i32,
            rebalance_policy: RebalancePolicy::RebalancePolicyNone as i32,
            placement: Some(NodePlacement {
                strategy: NodePlacementStrategy::NodePlacementStrategyFromRegistry as i32,
                cluster: cluster.to_string(),
                node_ids,
                required_labels: HashMap::new(),
                avoid_node_ids: vec![],
                resource_requirements: None,
                affinity_labels: HashMap::new(),
            }),
        }),
        actor_type: actor_type.to_string(),
        shard_config: None,
        initial_state: Vec::new(),
        metadata: HashMap::new(),
    }
}

// Helper to create test ProtoMessage
fn create_test_proto_message(payload: Vec<u8>) -> ProtoMessage {
    ProtoMessage {
        id: Ulid::new().to_string(),
        sender_id: "test-client".to_string(),
        receiver_id: String::new(),
        channel: String::new(),
        message_type: String::new(),
        payload,
        headers: HashMap::new(),
        timestamp: None,
        priority: 0,
        ttl: None,
        delivery_count: 0,
        idempotency_key: String::new(),
        conflict_resolution: 0,
        correlation_id: String::new(),
        reply_to: String::new(),
        partition_key: String::new(),
        uri_path: String::new(),
        uri_method: String::new(),
    }
}

// Simple counter actor for testing
struct CounterActor {
    count: i64,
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
        self.count += 1;
        // Send reply with current count (required for scatter-gather)
        if !msg.sender_id.is_empty() && !msg.correlation_id.is_empty() {
            let reply_payload = serde_json::json!({ "count": self.count });
            let reply = Message {
                id: format!("res-{}", ulid::Ulid::new()),
                payload: serde_json::to_vec(&reply_payload).unwrap_or_default(),
                message_type: "reply".to_string(),
                ..Default::default()
            };
            let actor_id = ctx
                .self_ref()
                .map(|r| r.id().clone())
                .or_else(|| plexspaces_actor::ActorId::from_canonical(&msg.receiver_id).ok());
            if let Some(actor_id) = actor_id {
                let _ = ctx
                    .send_reply(Some(&msg.correlation_id), &msg.sender_id, actor_id, reply)
                    .await;
            }
        }
        Ok(())
    }
}

/// Counter whose request handler first takes a permit from `gate`, so a test can park one shard
/// mid-message (its mailbox, and any barrier behind the message, stalls) until it adds permits.
struct GatedActor {
    gate: Arc<tokio::sync::Semaphore>,
    counter: CounterActor,
}

#[async_trait]
impl ActorTrait for GatedActor {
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
impl GenServer for GatedActor {
    async fn handle_request(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        self.gate
            .acquire()
            .await
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?
            .forget();
        self.counter.handle_request(ctx, msg).await
    }
}

struct MockNodeRegistry {
    nodes: Vec<NodeRegistration>,
}

#[async_trait::async_trait]
impl NodeRegistryTrait for MockNodeRegistry {
    async fn lookup_node(
        &self,
        _ctx: &RequestContext,
        node_id: &str,
    ) -> Result<Option<NodeRegistration>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self
            .nodes
            .iter()
            .find(|node| node.node_id == node_id)
            .cloned())
    }

    async fn register_node(
        &self,
        _ctx: &RequestContext,
        _registration: NodeRegistration,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn unregister_node(
        &self,
        _ctx: &RequestContext,
        _node_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn list_nodes(
        &self,
        _ctx: &RequestContext,
        cluster: Option<&str>,
        _page_size: u32,
        _page_token: &str,
    ) -> Result<(Vec<NodeRegistration>, String), Box<dyn std::error::Error + Send + Sync>> {
        let registrations = self
            .nodes
            .iter()
            .filter(|node| {
                cluster.is_none_or(|cluster_name| {
                    node.capabilities
                        .get("cluster")
                        .map(|value| value == cluster_name)
                        .unwrap_or(false)
                })
            })
            .cloned()
            .collect();
        Ok((registrations, String::new()))
    }

    async fn send_heartbeat(
        &self,
        _ctx: &RequestContext,
        _node_id: &str,
        _capacity: Option<NodeCapacity>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    fn start_gossip_protocol(&self) {}

    async fn stop_gossip_protocol(&self) {}

    fn is_gossip_running(&self) -> bool {
        false
    }

    async fn kickoff_seed_reconcile_ping(
        &self,
        _node_id: String,
        _node_address: String,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn cache_stats(&self) -> (usize, usize, std::time::Duration) {
        (self.nodes.len(), 0, std::time::Duration::from_secs(0))
    }
}

/// Makes `node_ids` the members of the cluster `heat` that `node1` belongs to, so an explicit
/// placement may name them.
async fn join_cluster(locator: &plexspaces_services::ServiceLocatorImpl, node_ids: &[&str]) {
    let nodes = node_ids
        .iter()
        .map(|node_id| NodeRegistration {
            node_id: node_id.to_string(),
            node_address: "127.0.0.1:9001".to_string(),
            capabilities: HashMap::from([("cluster".to_string(), "heat".to_string())]),
            ..Default::default()
        })
        .collect();
    locator
        .register_node_registry(Arc::new(MockNodeRegistry { nodes }))
        .await;
    locator
        .register_node_config(plexspaces_proto::node::v1::NodeConfig {
            id: "node1".to_string(),
            cluster_name: "heat".to_string(),
            ..Default::default()
        })
        .await;
}

/// Helper to create test ActorService with registry and auth disabled
async fn create_test_actor_service(
    node_id: &str,
) -> (
    Arc<ActorServiceImpl>,
    Arc<ActorRegistry>,
    Arc<plexspaces_services::ServiceLocatorImpl>,
) {
    create_test_actor_service_with_gate(node_id, Arc::new(tokio::sync::Semaphore::new(0))).await
}

/// Like [`create_test_actor_service`], and registers the `gated` actor type whose handler waits
/// for a permit of `gate`.
async fn create_test_actor_service_with_gate(
    node_id: &str,
    gate: Arc<tokio::sync::Semaphore>,
) -> (
    Arc<ActorServiceImpl>,
    Arc<ActorRegistry>,
    Arc<plexspaces_services::ServiceLocatorImpl>,
) {
    create_configured_test_actor_service(node_id, gate, None).await
}

/// Like [`create_test_actor_service`] on a node whose release config caps every tenant at
/// `max_actors` registered actors.
async fn create_test_actor_service_with_actor_cap(
    node_id: &str,
    max_actors: u32,
) -> (
    Arc<ActorServiceImpl>,
    Arc<ActorRegistry>,
    Arc<plexspaces_services::ServiceLocatorImpl>,
) {
    create_test_actor_service_with_actor_quota(node_id, max_actors, HashMap::new()).await
}

/// Like [`create_test_actor_service_with_actor_cap`], with per-tenant caps that replace the default.
async fn create_test_actor_service_with_actor_quota(
    node_id: &str,
    default_max_actors: u32,
    tenant_overrides: HashMap<String, u32>,
) -> (
    Arc<ActorServiceImpl>,
    Arc<ActorRegistry>,
    Arc<plexspaces_services::ServiceLocatorImpl>,
) {
    let release = plexspaces_proto::node::v1::ReleaseSpec {
        node: Some(plexspaces_proto::node::v1::NodeConfig {
            actor_quota: Some(plexspaces_proto::node::v1::ActorQuota {
                default_max_actors,
                tenant_overrides,
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    create_configured_test_actor_service(
        node_id,
        Arc::new(tokio::sync::Semaphore::new(0)),
        Some(release),
    )
    .await
}

async fn create_configured_test_actor_service(
    node_id: &str,
    gate: Arc<tokio::sync::Semaphore>,
    release: Option<plexspaces_proto::node::v1::ReleaseSpec>,
) -> (
    Arc<ActorServiceImpl>,
    Arc<ActorRegistry>,
    Arc<plexspaces_services::ServiceLocatorImpl>,
) {
    use plexspaces_node::create_default_service_locator;

    // create_default_service_locator calls initialize_services which creates a fully-wired
    // ActorRegistry (with ActorFactory, ReplyWaiterRegistry, VirtualActorManager, etc.)
    let service_locator = create_default_service_locator(Some(node_id.to_string()), release).await.expect("default service locator");

    // Retrieve the ActorRegistry that initialize_services already created and wired
    let actor_registry: Arc<ActorRegistry> = service_locator
        .actor_registry()
        .await
        .expect("ActorRegistry should be created by initialize_services");

    // Register BehaviorRegistry and behavior for "counter" actor type
    use plexspaces_actor::ServiceLocator;
    let behavior_registry = service_locator.get_behavior_registry().await.unwrap();
    // The registry is keyed by scope: register the classes in every tenant and namespace the
    // tests of this file spawn in.
    for tenant in ["test-tenant", "owner", "intruder", "tenant-a", "tenant-b"] {
        for namespace in [
            "test",
            "ns",
            "other-ns",
            "ns-alpha",
            "ns-beta",
            "default",
            "prod",
            "deploy-ns",
            "heat-diffusion-rust",
        ] {
            let scope = RequestContext::new_without_auth(tenant.to_string(), namespace.to_string());
            behavior_registry
                .register_simple(&scope, "test", "counter", || {
                    Box::pin(async move {
                        Ok(Box::new(CounterActor::new()) as Box<dyn plexspaces_actor::Actor>)
                    })
                })
                .await
                .unwrap();
            let gate = gate.clone();
            behavior_registry
                .register_simple(&scope, "test", "gated", move || {
                    let gate = gate.clone();
                    Box::pin(async move {
                        Ok(Box::new(GatedActor {
                            gate,
                            counter: CounterActor::new(),
                        })
                            as Box<dyn plexspaces_actor::Actor>)
                    })
                })
                .await
                .unwrap();
        }
    }

    // Disable auth for tests
    let config = plexspaces_proto::node::v1::SecurityConfig {
        disable_auth: true,
        oidc: None,
        ..Default::default()
    };
    service_locator.register_security_config(config).await.expect("valid security config");

    // Register gRPC transport clients so remote actor routing works in multi-node tests.
    // GrpcConnectionManager is already registered by initialize_services above.
    {
        use plexspaces_actor::ServiceLocator as _;
        let clients = service_locator
            .get_clients_manager()
            .await
            .expect("clients are created by initialize_services");
        let (grpc_actor, grpc_node) = clients.grpc_transport_clients();
        clients
            .register_actor_transport_client(
                grpc_actor as Arc<dyn plexspaces_service_traits::ActorTransportClient>,
            )
            .await;
        clients
            .register_node_transport_client(
                grpc_node as Arc<dyn plexspaces_service_traits::NodeTransportClient>,
            )
            .await;
    }

    // Cast to ServiceLocatorImpl for return type
    let service_locator_impl =
        service_locator.clone() as Arc<plexspaces_services::ServiceLocatorImpl>;
    let actor_service = Arc::new(ActorServiceImpl::new(
        service_locator.clone(),
        node_id.to_string(),
    ));
    (actor_service, actor_registry, service_locator_impl)
}

// ========================================================================
// CreateShardGroup Tests
// ========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_create_shard_group_success() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(new_create_shard_group_request(
        "test-group",
        "counter",
        4,
        HashMap::new(),
    ));

    let result = service.create_shard_group(req).await;
    assert!(result.is_ok(), "CreateShardGroup should succeed");
    let response = result.unwrap().into_inner();
    let group = response.group.as_ref().expect("group should be present");
    let cfg = group.config.as_ref().expect("config required");
    assert_eq!(cfg.group_id, "test-group");
    assert_eq!(cfg.shard_count, 4);
    assert_eq!(group.shard_actor_ids.len(), 4);
    assert_eq!(group.state, ShardGroupState::ShardGroupStateActive as i32);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_create_shard_group_with_labels() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let mut labels = HashMap::new();
    labels.insert("zone".to_string(), "us-west-1".to_string());
    labels.insert("tier".to_string(), "compute".to_string());

    let req = test_request(new_create_shard_group_request(
        "labeled-group",
        "counter",
        2,
        labels.clone(),
    ));

    let result = service.create_shard_group(req).await;
    assert!(result.is_ok());
    let response = result.unwrap().into_inner();
    let group = response.group.as_ref().expect("group should be present");
    let placement_labels = group
        .config
        .as_ref()
        .and_then(|c| c.placement.as_ref())
        .map(|p| &p.required_labels);
    assert_eq!(placement_labels, Some(&labels));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_create_shard_group_duplicate_id() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req1 = test_request(new_create_shard_group_request(
        "duplicate-group",
        "counter",
        2,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(req1).await;

    let req2 = test_request(new_create_shard_group_request(
        "duplicate-group",
        "counter",
        2,
        HashMap::new(),
    ));
    let result = service.create_shard_group(req2).await;
    let status = result.expect_err("Duplicate group_id should fail");
    assert!(
        status
            .message()
            .contains("ShardGroup duplicate-group already exists"),
        "{status:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_create_shard_group_invalid_shard_count() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(CreateShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        config: Some(DataParallelConfig {
            group_id: "invalid-group".to_string(),
            shard_count: 0, // Invalid: must be >= 1
            partition_strategy: PartitionStrategy::PartitionStrategyHash as i32,
            rebalance_policy: RebalancePolicy::RebalancePolicyNone as i32,
            placement: None,
        }),
        actor_type: "counter".to_string(),
        shard_config: None,
        initial_state: Vec::new(),
        metadata: HashMap::new(),
    });

    let result = service.create_shard_group(req).await;
    let status = result.expect_err("shard_count=0 should fail");
    assert!(
        status.message().contains("config.shard_count must be >= 1"),
        "{status:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_create_shard_group_bounds_the_shard_count_and_the_placement_nodes() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let too_many_shards = test_request(new_create_shard_group_request(
        "huge-group",
        "counter",
        1_000_000_000,
        HashMap::new(),
    ));
    let status = service
        .create_shard_group(too_many_shards)
        .await
        .unwrap_err();
    assert!(
        status.message().contains("shard_count must be <="),
        "{status:?}"
    );

    let node_ids = (0..10_001).map(|n| format!("node-{n}")).collect();
    let too_many_nodes = test_request(new_create_shard_group_request_with_node_ids(
        "wide-group",
        "counter",
        2,
        node_ids,
    ));
    let status = service
        .create_shard_group(too_many_nodes)
        .await
        .unwrap_err();
    assert!(
        status.message().contains("node_ids must hold at most"),
        "{status:?}"
    );
}

/// A guest context reaches the in-process trait directly; the reply addresses of its messages
/// are authorized there, not only in the gRPC handlers.
#[tokio::test(flavor = "multi_thread")]
async fn test_in_process_shard_group_calls_refuse_a_reply_address_outside_the_grant() {
    use plexspaces_actor::actor_context::ActorService;
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    let guest = RequestContext::deployed_code("test-tenant".to_string(), "own".to_string(), &[]);
    let foreign = plexspaces_actor::ActorId::new("victim", "worker", "other", "test-node")
        .unwrap()
        .to_string();
    let forged = || ProtoMessage {
        sender_id: foreign.clone(),
        ..Default::default()
    };
    let refused = |error: Box<dyn std::error::Error + Send + Sync>| {
        let status = error
            .downcast::<tonic::Status>()
            .expect("a refusal stays a Status");
        assert_eq!(status.code(), tonic::Code::PermissionDenied, "{status:?}");
    };

    refused(
        ActorService::broadcast_shard_group(
            &*service,
            &guest,
            plexspaces_proto::actor::v1::BroadcastShardGroupRequest {
                group_id: "g".to_string(),
                message: Some(forged()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err(),
    );
    refused(
        ActorService::scatter_gather(
            &*service,
            &guest,
            plexspaces_proto::actor::v1::ScatterGatherRequest {
                group_id: "g".to_string(),
                query: Some(forged()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err(),
    );
    refused(
        ActorService::bulk_update_shard_group(
            &*service,
            &guest,
            plexspaces_proto::actor::v1::BulkUpdateShardGroupRequest {
                group_id: "g".to_string(),
                updates: HashMap::from([("0".to_string(), forged())]),
                ..Default::default()
            },
        )
        .await
        .unwrap_err(),
    );
}

// ========================================================================
// GetShardGroup Tests
// ========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_get_shard_group_success() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // Create group first
    let create_req = test_request(new_create_shard_group_request(
        "get-test-group",
        "counter",
        3,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // Get group
    let get_req = test_request(GetShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "get-test-group".to_string(),
    });
    let result = service.get_shard_group(get_req).await;
    assert!(result.is_ok());
    let response = result.unwrap().into_inner();
    let group = response.group.as_ref().expect("group should be present");
    let cfg = group.config.as_ref().expect("config required");
    assert_eq!(cfg.group_id, "get-test-group");
    assert_eq!(cfg.shard_count, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_get_shard_group_not_found() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(GetShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "nonexistent-group".to_string(),
    });
    let result = service.get_shard_group(req).await;
    let status = result.expect_err("Non-existent group should return error");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
}

// ========================================================================
// ListShardGroups Tests
// ========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_list_shard_groups_empty() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(ListShardGroupsRequest {
        request_id: ulid::Ulid::new().to_string(),
        actor_type: String::new(),
        state: ShardGroupState::ShardGroupStateUnspecified as i32,
        page: Some(plexspaces_proto::common::v1::PageRequest {
            request_id: ulid::Ulid::new().to_string(),
            offset: 0,
            limit: 100,
            filter: String::new(),
            order_by: String::new(),
        }),
    });

    let result = service.list_shard_groups(req).await;
    assert!(result.is_ok());
    let response = result.unwrap().into_inner();
    assert!(response.groups.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_list_shard_groups_with_filter() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // Create two groups with different actor types
    let req1 = test_request(new_create_shard_group_request(
        "group-counter",
        "counter",
        2,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(req1).await;

    let req2 = test_request(new_create_shard_group_request(
        "group-cache",
        "cache",
        2,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(req2).await;

    // List filtered by actor_type
    let list_req = test_request(ListShardGroupsRequest {
        request_id: ulid::Ulid::new().to_string(),
        actor_type: "counter".to_string(),
        state: ShardGroupState::ShardGroupStateUnspecified as i32,
        page: Some(plexspaces_proto::common::v1::PageRequest {
            request_id: ulid::Ulid::new().to_string(),
            offset: 0,
            limit: 100,
            filter: String::new(),
            order_by: String::new(),
        }),
    });
    let result = service.list_shard_groups(list_req).await;
    assert!(result.is_ok());
    let response = result.unwrap().into_inner();
    assert_eq!(response.groups.len(), 1);
    assert_eq!(response.groups.len(), 1);
    assert_eq!(response.groups[0].actor_type, "counter");
}

// ========================================================================
// DeleteShardGroup Tests
// ========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_delete_shard_group_success() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // Create group
    let create_req = test_request(new_create_shard_group_request(
        "delete-test-group",
        "counter",
        2,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // Delete group
    let delete_req = test_request(DeleteShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "delete-test-group".to_string(),
        force: false,
        shutdown_timeout: None,
    });
    let result = service.delete_shard_group(delete_req).await;
    assert!(result.is_ok());

    // Verify deleted
    let get_req = test_request(GetShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "delete-test-group".to_string(),
    });
    let result = service.get_shard_group(get_req).await;
    let status = result.expect_err("Deleted group should not be found");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_delete_shard_group_not_found() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(DeleteShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "nonexistent-group".to_string(),
        force: false,
        shutdown_timeout: None,
    });
    let result = service.delete_shard_group(req).await;
    // Should be idempotent (succeed even if not found)
    assert!(result.is_ok());
}

// ========================================================================
// SendToShard Tests
// ========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_success() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // Create group
    let create_req = test_request(new_create_shard_group_request(
        "send-test-group",
        "counter",
        4,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // Send message to shard
    let send_req = test_request(SendToShardRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "send-test-group".to_string(),
        partition_key: b"user-123".to_vec(),
        message: Some(create_test_proto_message(b"increment".to_vec())),
        wait_for_response: false,
        timeout: None,
        load_balancing: 0,
    });

    let result = service.send_to_shard(send_req).await;
    assert!(result.is_ok());
    let response = result.unwrap().into_inner();
    assert!(response.shard_id < 4);
    assert!(!response.shard_actor_id.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_same_key_routes_to_same_shard() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // Create group
    let create_req = test_request(new_create_shard_group_request(
        "consistent-routing-group",
        "counter",
        4,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    let partition_key = b"user-456".to_vec();
    let send_req1 = test_request(SendToShardRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "consistent-routing-group".to_string(),
        partition_key: partition_key.clone(),
        message: Some(create_test_proto_message(b"test".to_vec())),
        wait_for_response: false,
        timeout: None,
        load_balancing: 0,
    });
    let result1 = service.send_to_shard(send_req1).await.unwrap().into_inner();
    let shard_id1 = result1.shard_id;

    let send_req2 = test_request(SendToShardRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "consistent-routing-group".to_string(),
        partition_key: partition_key.clone(),
        message: Some(create_test_proto_message(b"test".to_vec())),
        wait_for_response: false,
        timeout: None,
        load_balancing: 0,
    });
    let result2 = service.send_to_shard(send_req2).await.unwrap().into_inner();
    let shard_id2 = result2.shard_id;

    assert_eq!(
        shard_id1, shard_id2,
        "Same partition key should route to same shard"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_group_not_found() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(SendToShardRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "nonexistent-group".to_string(),
        partition_key: b"key".to_vec(),
        message: Some(create_test_proto_message(b"test".to_vec())),
        wait_for_response: false,
        timeout: None,
        load_balancing: 0,
    });

    let result = service.send_to_shard(req).await;
    let status = result.expect_err("Non-existent group should fail");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
}

// SendToShard by load balancing: the task router picks the shard instead of a partition key.

/// The router every node installs at start; tests of this section install it before the group
/// is created so the group is registered with it.
async fn install_task_router(locator: &plexspaces_services::ServiceLocatorImpl) {
    let router = plexspaces_scheduler::TaskRouter::new(|_scope, _name| async {
        Err("these tests select shards only; no channel is used".to_string())
    });
    locator.register_task_router(Arc::new(router)).await;
}

async fn send_balanced(
    service: &ActorServiceImpl,
    group_id: &str,
    strategy: plexspaces_proto::actor::v1::LoadBalancingStrategy,
) -> Result<plexspaces_proto::actor::v1::SendToShardResponse, tonic::Status> {
    let mut message = create_test_proto_message(b"work".to_vec());
    message.message_type = "cast".to_string();
    service
        .send_to_shard(test_request(SendToShardRequest {
            group_id: group_id.to_string(),
            message: Some(message),
            load_balancing: strategy as i32,
            ..Default::default()
        }))
        .await
        .map(|response| response.into_inner())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_requires_exactly_one_of_key_and_load_balancing() {
    use plexspaces_proto::actor::v1::LoadBalancingStrategy;
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    install_task_router(&locator).await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "exactly-one",
            "counter",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");

    for (key, strategy) in [
        (
            b"user-1".to_vec(),
            LoadBalancingStrategy::LoadBalancingRoundRobin as i32,
        ),
        (
            Vec::new(),
            LoadBalancingStrategy::LoadBalancingUnspecified as i32,
        ),
    ] {
        let status = service
            .send_to_shard(test_request(SendToShardRequest {
                group_id: "exactly-one".to_string(),
                partition_key: key,
                message: Some(create_test_proto_message(b"work".to_vec())),
                load_balancing: strategy,
                ..Default::default()
            }))
            .await
            .expect_err("both or neither must be rejected");
        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_round_robin_cycles_through_the_shards() {
    use plexspaces_proto::actor::v1::LoadBalancingStrategy::LoadBalancingRoundRobin;
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    install_task_router(&locator).await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "balanced-rr",
            "counter",
            3,
            HashMap::new(),
        )))
        .await
        .expect("group is created");
    let ids = shard_ids(&service, "balanced-rr").await;

    let mut picked = Vec::new();
    for _ in 0..4 {
        let response = send_balanced(&service, "balanced-rr", LoadBalancingRoundRobin)
            .await
            .expect("one shard takes the message");
        assert_eq!(response.shard_actor_id, ids[response.shard_id as usize]);
        picked.push(response.shard_id);
    }
    assert_eq!(picked, [0, 1, 2, 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_random_reaches_one_shard_of_the_group() {
    use plexspaces_proto::actor::v1::LoadBalancingStrategy::LoadBalancingRandom;
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    install_task_router(&locator).await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "balanced-random",
            "counter",
            3,
            HashMap::new(),
        )))
        .await
        .expect("group is created");
    let ids = shard_ids(&service, "balanced-random").await;

    for _ in 0..10 {
        let response = send_balanced(&service, "balanced-random", LoadBalancingRandom)
            .await
            .expect("one shard takes the message");
        assert_eq!(response.shard_actor_id, ids[response.shard_id as usize]);
    }
}

/// A shard whose mailbox holds queued messages is not picked while another is idle.
#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_least_loaded_avoids_the_shard_with_a_queue() {
    use plexspaces_proto::actor::v1::LoadBalancingStrategy::LoadBalancingLeastLoaded;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (service, registry, locator) =
        create_test_actor_service_with_gate("test-node", gate.clone()).await;
    install_task_router(&locator).await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "balanced-least",
            "gated",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");
    let ids = shard_ids(&service, "balanced-least").await;

    // The first message parks shard 0 in its handler (gate closed), so the second stays queued.
    let ctx = test_scope();
    let busy = plexspaces_actor::ActorId::from_canonical(&ids[0]).expect("canonical id");
    for _ in 0..2 {
        let mut message = create_test_proto_message(b"{}".to_vec());
        message.receiver_id = ids[0].clone();
        message.message_type = "call".to_string();
        registry
            .tell(&ctx, &busy, message)
            .await
            .expect("message is queued");
    }
    assert!(
        registry
            .queue_depth(&ctx, &busy)
            .await
            .expect("local mailbox")
            >= 1
    );

    let response = send_balanced(&service, "balanced-least", LoadBalancingLeastLoaded)
        .await
        .expect("the idle shard takes the message");
    assert_eq!(
        (response.shard_id, response.shard_actor_id),
        (1, ids[1].clone())
    );

    gate.add_permits(8);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_load_balancing_unknown_group_and_other_tenant_are_not_found() {
    use plexspaces_proto::actor::v1::LoadBalancingStrategy::LoadBalancingRoundRobin;
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    install_task_router(&locator).await;
    let status = send_balanced(&service, "nonexistent-group", LoadBalancingRoundRobin)
        .await
        .expect_err("unknown group");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");

    service
        .create_shard_group(request_in(
            new_create_shard_group_request("owned", "counter", 2, HashMap::new()),
            "owner",
            "ns",
        ))
        .await
        .expect("owner creates the group");
    let status = service
        .send_to_shard(request_in(
            SendToShardRequest {
                group_id: "owned".to_string(),
                message: Some(create_test_proto_message(b"work".to_vec())),
                load_balancing: LoadBalancingRoundRobin as i32,
                ..Default::default()
            },
            "intruder",
            "ns",
        ))
        .await
        .expect_err("another tenant cannot select the group's shards");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_to_shard_load_balancing_without_a_task_router_is_failed_precondition() {
    use plexspaces_proto::actor::v1::LoadBalancingStrategy::LoadBalancingRoundRobin;
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "no-router",
            "counter",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");

    let status = send_balanced(&service, "no-router", LoadBalancingRoundRobin)
        .await
        .expect_err("selection needs the router");
    assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{status:?}");
}

// ========================================================================
// ScatterGather Tests
// ========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_scatter_gather_success() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // Create group
    let create_req = test_request(new_create_shard_group_request(
        "scatter-test-group",
        "counter",
        3,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // Scatter-gather query
    let scatter_req = test_request(ScatterGatherRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "scatter-test-group".to_string(),
        query: Some(create_test_proto_message(b"get_count".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
        min_responses: 0,
    });

    let result = service.scatter_gather(scatter_req).await;
    assert!(result.is_ok());
    let response = result.unwrap().into_inner();
    let stats = response.stats.as_ref().expect("stats should be present");
    assert_eq!(stats.shards_queried, 3);
    assert_eq!(response.shard_responses.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_scatter_gather_group_not_found() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(ScatterGatherRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "nonexistent-group".to_string(),
        query: Some(create_test_proto_message(b"test".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
        min_responses: 0,
    });

    let result = service.scatter_gather(req).await;
    let status = result.expect_err("Non-existent group should fail");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
}

// ========================================================================
// Edge Case Tests for Parallel Map/Reduce Operations
// ========================================================================

// Actor that can simulate failures based on message content
struct FailingActor {
    fail_on_message: Option<String>,
}

struct InitAwareMetricsActor {
    initialized: bool,
}

impl InitAwareMetricsActor {
    fn new() -> Self {
        Self { initialized: false }
    }
}

#[async_trait]
impl ActorTrait for InitAwareMetricsActor {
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
impl GenServer for InitAwareMetricsActor {
    async fn handle_request(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        let payload: serde_json::Value = serde_json::from_slice(&msg.payload).map_err(|e| {
            BehaviorError::ProcessingError(format!("Failed to parse metrics payload: {}", e))
        })?;
        let op = payload
            .get("op")
            .and_then(|value| value.as_str())
            .unwrap_or_default();

        let reply_payload = match op {
            "init" => {
                self.initialized = true;
                serde_json::json!({
                    "status": "ok",
                    "initialized": true,
                    "node_id": ctx.node_id,
                })
            }
            "compute" if self.initialized => serde_json::json!({
                "status": "ok",
                "role": "worker",
                "node_id": ctx.node_id,
                "compute_time_ms": 7,
                "coordination_time_ms": 3,
                "tuple_operations": 4,
                "messages_processed": 1,
                "errors": 0,
            }),
            "compute" => serde_json::json!({
                "error": "worker not initialized",
                "node_id": ctx.node_id,
            }),
            _ => serde_json::json!({
                "error": format!("unsupported op '{}'", op),
                "node_id": ctx.node_id,
            }),
        };

        if !msg.sender_id.is_empty() {
            let reply_msg =
                create_test_proto_message(serde_json::to_vec(&reply_payload).map_err(|e| {
                    BehaviorError::ProcessingError(format!(
                        "Failed to serialize metrics payload: {}",
                        e
                    ))
                })?);
            ctx.send_reply(
                if msg.correlation_id.is_empty() {
                    None
                } else {
                    Some(msg.correlation_id.as_str())
                },
                &msg.sender_id,
                ctx.actor_id().clone(),
                reply_msg,
            )
            .await
            .map_err(|e| {
                BehaviorError::ProcessingError(format!("Failed to send metrics reply: {}", e))
            })?;
        }

        Ok(())
    }
}

impl FailingActor {
    fn new() -> Self {
        Self {
            fail_on_message: None,
        }
    }

    fn with_fail_on(mut self, message: String) -> Self {
        self.fail_on_message = Some(message);
        self
    }
}

#[async_trait]
impl ActorTrait for FailingActor {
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
impl GenServer for FailingActor {
    async fn handle_request(
        &mut self,
        _ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        if let Ok(payload_str) = String::from_utf8(msg.payload.clone()) {
            if let Some(fail_on) = &self.fail_on_message {
                if payload_str.contains(fail_on) {
                    return Err(BehaviorError::ProcessingError(format!(
                        "Simulated failure for {}",
                        fail_on
                    )));
                }
            }
        }
        Ok(())
    }
}

// Actor that simulates slow responses
struct SlowActor {
    delay_ms: u64,
}

impl SlowActor {
    fn new(delay_ms: u64) -> Self {
        Self { delay_ms }
    }
}

#[async_trait]
impl ActorTrait for SlowActor {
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
impl GenServer for SlowActor {
    async fn handle_request(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        tokio::time::sleep(tokio::time::Duration::from_millis(self.delay_ms)).await;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_scatter_gather_partial_failures() {
    // Test: Some shards succeed, some fail - should still return partial results
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    let _ctx = RequestContext::new_without_auth("test".to_string(), "default".to_string());

    // Register failing actor behavior
    let behavior_registry = locator.get_behavior_registry().await.unwrap();
    behavior_registry
        .register(
            &test_scope(),
            "test",
            "failing-counter",
            |_scope, _initial_state| {
                Box::pin(async move {
                    Ok(
                        Box::new(FailingActor::new().with_fail_on("fail".to_string()))
                            as Box<dyn ActorTrait>,
                    )
                })
            },
        )
        .await
        .unwrap();

    // Create group with 4 shards
    let create_req = test_request(CreateShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        config: Some(DataParallelConfig {
            group_id: "partial-fail-group".to_string(),
            shard_count: 4,
            partition_strategy: PartitionStrategy::PartitionStrategyHash as i32,
            rebalance_policy: RebalancePolicy::RebalancePolicyNone as i32,
            placement: None,
        }),
        actor_type: "failing-counter".to_string(),
        shard_config: None,
        initial_state: Vec::new(),
        metadata: HashMap::new(),
    });
    let _ = service.create_shard_group(create_req).await;

    // Scatter-gather with query "fail" so all FailingActor shards fail
    let scatter_req = test_request(ScatterGatherRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "partial-fail-group".to_string(),
        query: Some(create_test_proto_message(b"fail".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
        min_responses: 0, // Accept when all fail
    });

    let result = service.scatter_gather(scatter_req).await;
    assert!(
        result.is_ok(),
        "ScatterGather should return Ok with partial/failure stats"
    );
    let response = result.unwrap().into_inner();
    let stats = response.stats.as_ref().expect("stats should be present");
    assert_eq!(stats.shards_queried, 4);
    assert!(
        stats.shards_failed > 0,
        "FailingActor with 'fail' payload should record failures"
    );
    assert!(stats.shards_responded + stats.shards_failed == stats.shards_queried);
}

#[tokio::test]
async fn test_scatter_gather_timeout() {
    // Test: Some shards timeout - should return partial results
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    let _ctx = RequestContext::new_without_auth("test".to_string(), "default".to_string());

    // Register slow actor behavior
    let behavior_registry = locator.get_behavior_registry().await.unwrap();
    behavior_registry
        .register(
            &test_scope(),
            "test",
            "slow-counter",
            |_scope, _initial_state| {
                Box::pin(async move {
                    Ok(Box::new(SlowActor::new(2000)) as Box<dyn ActorTrait>) // 2 second delay
                })
            },
        )
        .await
        .unwrap();

    // Create group
    let create_req = test_request(CreateShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        config: Some(DataParallelConfig {
            group_id: "timeout-group".to_string(),
            shard_count: 3,
            partition_strategy: PartitionStrategy::PartitionStrategyHash as i32,
            rebalance_policy: RebalancePolicy::RebalancePolicyNone as i32,
            placement: None,
        }),
        actor_type: "slow-counter".to_string(),
        shard_config: None,
        initial_state: Vec::new(),
        metadata: HashMap::new(),
    });
    let _ = service.create_shard_group(create_req).await;

    // Scatter-gather with short timeout (500ms)
    let scatter_req = test_request(ScatterGatherRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "timeout-group".to_string(),
        query: Some(create_test_proto_message(b"get_count".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 0,
            nanos: 500_000_000, // 500ms
        }),
        aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
        min_responses: 0, // Accept no responses
    });

    // Paused only after setup: the SQLite connect of the object registry needs real time.
    // The slow actors then sleep on virtual time, so the 500ms scatter timeout fires first.
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let result = service.scatter_gather(scatter_req).await;
    let elapsed = start.elapsed();

    // Should complete quickly (timeout), not wait for slow actors
    assert!(
        elapsed.as_millis() < 1000,
        "Should timeout quickly, not wait 2 seconds"
    );
    assert!(result.is_ok(), "Should succeed with timeout stats");
    let response = result.unwrap().into_inner();
    let stats = response.stats.as_ref().expect("stats should be present");
    assert_eq!(stats.shards_queried, 3);
    assert_eq!(
        stats.shards_responded, 0,
        "No shards should respond within timeout"
    );
    assert_eq!(stats.shards_failed, 3, "All shards should timeout");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_scatter_gather_min_responses_threshold() {
    // Test: min_responses threshold - should fail if not enough responses
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    let _ctx = RequestContext::new_without_auth("test".to_string(), "default".to_string());

    // Register failing actor behavior
    let behavior_registry = locator.get_behavior_registry().await.unwrap();
    behavior_registry
        .register(
            &test_scope(),
            "test",
            "failing-counter-2",
            |_scope, _initial_state| {
                Box::pin(async move {
                    Ok(
                        Box::new(FailingActor::new().with_fail_on("fail".to_string()))
                            as Box<dyn ActorTrait>,
                    )
                })
            },
        )
        .await
        .unwrap();

    // Create group with 4 shards
    let create_req = test_request(new_create_shard_group_request(
        "min-responses-group",
        "failing-counter-2",
        4,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // Scatter-gather with min_responses = 4 (all must succeed)
    let scatter_req = test_request(ScatterGatherRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "min-responses-group".to_string(),
        query: Some(create_test_proto_message(b"fail".to_vec())), // All will fail
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
        min_responses: 4, // Require all 4 responses
    });

    let result = service.scatter_gather(scatter_req).await;
    // When min_responses=4 and all fail, implementation may return Ok with stats or Err
    match result {
        Ok(resp) => {
            let inner = resp.into_inner();
            let stats = inner.stats.as_ref().expect("stats");
            assert_eq!(stats.shards_queried, 4);
            assert_eq!(stats.shards_failed, 4, "All shards should fail");
            assert_eq!(stats.shards_responded, 0);
        }
        Err(_) => {
            // Acceptable when min_responses not met and all fail
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_map_shard_group_partial_failures() {
    // Test: Map operation with partial failures
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    let _ctx = RequestContext::new_without_auth("test".to_string(), "default".to_string());

    // Register failing actor behavior
    let behavior_registry = locator.get_behavior_registry().await.unwrap();
    behavior_registry
        .register(
            &test_scope(),
            "test",
            "failing-counter-3",
            |_scope, _initial_state| {
                Box::pin(async move {
                    Ok(
                        Box::new(FailingActor::new().with_fail_on("fail".to_string()))
                            as Box<dyn ActorTrait>,
                    )
                })
            },
        )
        .await
        .unwrap();

    // Create group
    let create_req = test_request(new_create_shard_group_request(
        "map-partial-fail-group",
        "failing-counter-3",
        3,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // Map query
    let map_req = test_request(MapShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "map-partial-fail-group".to_string(),
        map_function: Some(create_test_proto_message(b"fail".to_vec())), // All will fail
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_responses: 0,
    });

    let result = service.map_shard_group(map_req).await;
    assert!(result.is_ok(), "Should succeed even with failures");
    let response = result.unwrap().into_inner();
    let stats = response.stats.as_ref().expect("stats should be present");
    assert_eq!(stats.shards_queried, 3);
    assert_eq!(stats.shards_failed, 3, "All shards should fail");
    assert_eq!(stats.shards_responded, 0);
    assert_eq!(
        response.shard_results.len(),
        3,
        "Should have results for all shards (including failures)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_scatter_gather_concat_aggregation_edge_cases() {
    // Test: Concatenated JSON parsing edge cases
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // Create group with counter actors
    let create_req = test_request(new_create_shard_group_request(
        "concat-edge-group",
        "counter",
        2,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // Scatter-gather with Concat aggregation
    let scatter_req = test_request(ScatterGatherRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "concat-edge-group".to_string(),
        query: Some(create_test_proto_message(b"get_count".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
        min_responses: 0,
    });

    let result = service.scatter_gather(scatter_req).await;
    assert!(result.is_ok(), "Should succeed");
    let response = result.unwrap().into_inner();

    // Verify we got a result when aggregation is Concat (payload may be empty depending on handler)
    assert!(response.stats.is_some(), "Stats should be present");
    assert_eq!(response.stats.as_ref().unwrap().shards_queried, 2);
}

// ========================================================================
// Multi-Node ShardGroup Integration Tests (in-process two nodes)
// ========================================================================

/// In-process two-node test: CreateShardGroup with node_ids places one shard on node1 and one on node2.
/// Node2 runs on a local gRPC server; node1's ObjectRegistry is updated so ClientsManager::actor_service_client("node2")
/// resolves and remote SpawnActor succeeds. Validates multi-node spawn and that shard_actor_ids reflect both nodes.
#[tokio::test(flavor = "multi_thread")]
async fn test_create_shard_group_multi_node_scatter_gather() {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, _node2_registry, _node2_locator) = create_test_actor_service("node2").await;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local_addr").port();
    let node2_addr = format!("http://127.0.0.1:{}", port);

    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });

    let (node1_service, _node1_registry, node1_locator) = create_test_actor_service("node1").await;

    let obj_reg = node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry");
    // system-scope: only the system scope registers node rows.
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    let registration = ObjectRegistration {
        object_type: ObjectType::ObjectTypeNode as i32,
        object_id: "node2".to_string(),
        grpc_address: node2_addr,
        object_category: "Node".to_string(),
        ..Default::default()
    };
    obj_reg
        .register(&ctx, registration)
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2"]).await;

    let create_req = test_request(new_create_shard_group_request_with_node_ids(
        "multi-node-group",
        "counter",
        2,
        vec!["node1".to_string(), "node2".to_string()],
    ));
    let result = node1_service.create_shard_group(create_req).await;
    assert!(
        result.is_ok(),
        "CreateShardGroup across nodes should succeed: {:?}",
        result.err()
    );
    let create_resp = result.unwrap().into_inner();
    let group = create_resp.group.as_ref().expect("group");
    assert_eq!(group.shard_actor_ids.len(), 2, "two shards (one per node)");
    let has_node1 = group.shard_actor_ids.iter().any(|id| id.contains("node1"));
    let has_node2 = group.shard_actor_ids.iter().any(|id| id.contains("node2"));
    assert!(has_node1, "one shard should be on node1");
    assert!(has_node2, "one shard should be on node2");

    // ScatterGather from node1 must collect replies from both local and remote shards.
    let scatter_req = test_request(ScatterGatherRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "multi-node-group".to_string(),
        query: Some(create_test_proto_message(b"get_count".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
        min_responses: 2,
    });
    let scatter_result = node1_service.scatter_gather(scatter_req).await;
    assert!(
        scatter_result.is_ok(),
        "ScatterGather should succeed: {:?}",
        scatter_result.err()
    );
    let scatter_resp = scatter_result.unwrap().into_inner();
    let stats = scatter_resp.stats.as_ref().expect("stats");
    assert_eq!(stats.shards_queried, 2);
    assert_eq!(stats.shards_responded, 2, "both shards should reply");
}

/// The third shard is placed on a node whose address cannot be resolved: the create fails, and the
/// shards already spawned on this node and on node2 are stopped, so no group and no shard remain.
#[tokio::test(flavor = "multi_thread")]
async fn test_failed_create_stops_local_and_remote_shards_spawned_before_the_failure() {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, node2_registry, _node2_locator) = create_test_actor_service("node2").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let node2_addr = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("local_addr").port()
    );
    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });

    let (node1_service, node1_registry, node1_locator) = create_test_actor_service("node1").await;
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            &ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2", "node3"]).await;

    let result = node1_service
        .create_shard_group(test_request(new_create_shard_group_request_with_node_ids(
            "failing-group",
            "counter",
            3,
            vec![
                "node1".to_string(),
                "node2".to_string(),
                "node3".to_string(),
            ],
        )))
        .await;

    let status = result.expect_err("the third shard cannot be placed");
    assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");
    let listed = node1_service
        .list_shard_groups(test_request(ListShardGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(listed.groups.is_empty());
    assert!(
        node1_registry.registered_actor_ids().await.is_empty(),
        "the local shard is stopped"
    );
    assert!(
        node2_registry.registered_actor_ids().await.is_empty(),
        "the remote shard is stopped"
    );
}

/// Deleting a group stops its shards on this node and on the other nodes of the group.
#[tokio::test(flavor = "multi_thread")]
async fn test_delete_shard_group_stops_local_and_remote_shards() {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, node2_registry, _node2_locator) = create_test_actor_service("node2").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let node2_addr = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("local_addr").port()
    );
    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });

    let (node1_service, node1_registry, node1_locator) = create_test_actor_service("node1").await;
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            &ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2"]).await;

    node1_service
        .create_shard_group(test_request(new_create_shard_group_request_with_node_ids(
            "deleted-group",
            "counter",
            2,
            vec!["node1".to_string(), "node2".to_string()],
        )))
        .await
        .expect("create across two nodes");
    assert!(!node1_registry.registered_actor_ids().await.is_empty());
    assert!(!node2_registry.registered_actor_ids().await.is_empty());

    node1_service
        .delete_shard_group(test_request(DeleteShardGroupRequest {
            request_id: Ulid::new().to_string(),
            group_id: "deleted-group".to_string(),
            force: false,
            shutdown_timeout: None,
        }))
        .await
        .expect("delete");

    assert!(
        node1_registry.registered_actor_ids().await.is_empty(),
        "the local shard is stopped"
    );
    assert!(
        node2_registry.registered_actor_ids().await.is_empty(),
        "the remote shard is stopped"
    );
}

/// Shards that were already stopped (a guest stopped one on each node) count as stopped, and two
/// deletes at once both finish and leave no group.
#[tokio::test(flavor = "multi_thread")]
async fn test_concurrent_deletes_of_a_group_with_shards_already_stopped_both_succeed() {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, node2_registry, node2_locator) = create_test_actor_service("node2").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let node2_addr = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("local_addr").port()
    );
    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });
    let (node1_service, node1_registry, node1_locator) = create_test_actor_service("node1").await;
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            &ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2"]).await;
    let created = node1_service
        .create_shard_group(test_request(new_create_shard_group_request_with_node_ids(
            "gone-group",
            "counter",
            2,
            vec!["node1".to_string(), "node2".to_string()],
        )))
        .await
        .expect("create across two nodes")
        .into_inner();
    for (locator, shard) in [(&node1_locator, 0), (&node2_locator, 1)] {
        let id = plexspaces_actor::ActorId::from_canonical(
            &created.group.as_ref().unwrap().shard_actor_ids[shard],
        )
        .expect("shard id");
        locator
            .get_actor_factory()
            .await
            .expect("factory")
            .stop_actor(&test_scope(), &id)
            .await
            .expect("the guest stops its shard");
    }
    assert!(node1_registry.registered_actor_ids().await.is_empty());
    assert!(node2_registry.registered_actor_ids().await.is_empty());

    let delete = || {
        node1_service.delete_shard_group(test_request(DeleteShardGroupRequest {
            group_id: "gone-group".to_string(),
            ..Default::default()
        }))
    };
    let (first, second) = tokio::join!(delete(), delete());

    first.expect("the first delete finishes");
    second.expect("the second delete finishes");
    let listed = node1_service
        .list_shard_groups(test_request(ListShardGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(listed.groups.is_empty(), "the group is removed");
}

/// A listener in front of `target` that forwards while the returned sender holds `true`; while it
/// holds `false` new connections are closed at once and the forwarded ones are cut. The port stays
/// held for the whole test, so a node "coming back" cannot lose it to another process.
async fn switchable_proxy(
    target: std::net::SocketAddr,
) -> (String, tokio::sync::watch::Sender<bool>) {
    let front = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = format!("http://{}", front.local_addr().expect("local_addr"));
    let (up, up_rx) = tokio::sync::watch::channel(true);
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = front.accept().await {
            let mut state = up_rx.clone();
            if !*state.borrow() {
                continue;
            }
            tokio::spawn(async move {
                let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await else {
                    return;
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                    _ = state.wait_for(|up| !*up) => {}
                }
            });
        }
    });
    (addr, up)
}

/// Starts node2 behind a real gRPC server, registers it with node1 and creates the 3-shard group
/// `group_id` on node2, node1, node2. Returns node1's service and node2's locator.
async fn serve_node2_with_group(
    group_id: &str,
) -> (
    Arc<ActorServiceImpl>,
    Arc<plexspaces_services::ServiceLocatorImpl>,
) {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, _node2_registry, node2_locator) = create_test_actor_service("node2").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let node2_addr = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("local_addr").port()
    );
    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });
    let (node1_service, _node1_registry, node1_locator) = create_test_actor_service("node1").await;
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            &ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2"]).await;
    node1_service
        .create_shard_group(test_request(new_create_shard_group_request_with_node_ids(
            group_id,
            "counter",
            3,
            vec![
                "node2".to_string(),
                "node1".to_string(),
                "node2".to_string(),
            ],
        )))
        .await
        .expect("create across two nodes");
    (node1_service, node2_locator)
}

/// How the stop of [`ScriptedStopFactory`] ends.
#[derive(Clone, Copy)]
enum StopOutcome {
    /// The stop never finishes.
    Never,
    /// The stop fails at once.
    Fails,
}

/// The factory of a node whose stop ends as scripted; it reports each stop it is asked for.
struct ScriptedStopFactory {
    inner: Arc<dyn plexspaces_actor::ActorFactory>,
    stops: tokio::sync::mpsc::UnboundedSender<()>,
    outcome: StopOutcome,
}

#[async_trait::async_trait]
impl plexspaces_actor::ActorFactory for ScriptedStopFactory {
    async fn activate_virtual_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &plexspaces_actor::ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        self.inner.activate_virtual_actor(ctx, actor_id).await
    }

    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spec: &plexspaces_actor::ActorSpawnSpec,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<
        Arc<dyn plexspaces_actor::MessageSender>,
        plexspaces_service_traits::ActorFactoryError,
    > {
        self.inner.spawn_actor(ctx, spec, facets).await
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &plexspaces_actor::ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        self.stops.send(()).ok();
        match self.outcome {
            StopOutcome::Never => std::future::pending().await,
            StopOutcome::Fails => Err("the stop failed".into()),
        }
    }
}

/// A failing remote stop ends the node's turn: the node's other shards are not tried, the delete
/// fails with UNAVAILABLE and the group is kept in STOPPING.
#[tokio::test]
async fn test_delete_shard_group_with_a_remote_stop_that_fails_skips_the_nodes_other_shards() {
    let (node1_service, node2_locator) = serve_node2_with_group("failing-group").await;
    let (stops, mut stop_started) = tokio::sync::mpsc::unbounded_channel();
    let real = node2_locator
        .get_actor_factory()
        .await
        .expect("node2 factory");
    node2_locator
        .register_actor_factory(Arc::new(ScriptedStopFactory {
            inner: real,
            stops,
            outcome: StopOutcome::Fails,
        }))
        .await;

    let refused = node1_service
        .delete_shard_group(test_request(DeleteShardGroupRequest {
            group_id: "failing-group".to_string(),
            ..Default::default()
        }))
        .await
        .expect_err("node2 fails its stop");

    assert_eq!(refused.code(), tonic::Code::Unavailable);
    stop_started
        .try_recv()
        .expect("node2 was asked to stop its first shard");
    assert_eq!(
        stop_started.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "the second shard of the node was not tried"
    );
    let listed = node1_service
        .list_shard_groups(test_request(ListShardGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.groups.len(), 1, "the group is kept");
    assert_eq!(
        listed.groups[0].state,
        ShardGroupState::ShardGroupStateStopping as i32
    );
}

/// A peer that accepts the stop and never answers fails the delete at the bound with UNAVAILABLE,
/// keeps the group, and costs one bound per node: the node's other shards are not tried.
#[tokio::test]
async fn test_delete_shard_group_with_a_peer_that_never_answers_keeps_the_group_after_one_bound() {
    let (node1_service, node2_locator) = serve_node2_with_group("hung-group").await;

    let (stops, mut stop_started) = tokio::sync::mpsc::unbounded_channel();
    let real = node2_locator
        .get_actor_factory()
        .await
        .expect("node2 factory");
    node2_locator
        .register_actor_factory(Arc::new(ScriptedStopFactory {
            inner: real,
            stops,
            outcome: StopOutcome::Never,
        }))
        .await;

    let delete = tokio::spawn({
        let node1_service = node1_service.clone();
        async move {
            node1_service
                .delete_shard_group(test_request(DeleteShardGroupRequest {
                    group_id: "hung-group".to_string(),
                    ..Default::default()
                }))
                .await
        }
    });
    // The stop has reached the peer; from here the bound is crossed by moving the clock.
    stop_started
        .recv()
        .await
        .expect("node2 was asked to stop a shard");
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(11)).await;

    let refused = delete
        .await
        .expect("delete task")
        .expect_err("the peer never answered");
    assert_eq!(refused.code(), tonic::Code::Unavailable);
    assert_eq!(
        stop_started.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "the second shard of the node was not tried"
    );
    let listed = node1_service
        .list_shard_groups(test_request(ListShardGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.groups.len(), 1, "the group is kept");
    assert_eq!(
        listed.groups[0].state,
        ShardGroupState::ShardGroupStateStopping as i32
    );
}

/// A delete that cannot reach a peer fails with the fixed text and keeps the group with the shard
/// that still runs; once the peer is back a retry stops it and removes the group.
#[tokio::test(flavor = "multi_thread")]
async fn test_delete_shard_group_with_an_unreachable_peer_keeps_the_group_until_a_retry_stops_it() {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, node2_registry, _node2_locator) = create_test_actor_service("node2").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let (node2_addr, peer_up) = switchable_proxy(listener.local_addr().expect("local_addr")).await;
    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });

    let (node1_service, node1_registry, node1_locator) = create_test_actor_service("node1").await;
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            &ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2"]).await;
    node1_service
        .create_shard_group(test_request(new_create_shard_group_request_with_node_ids(
            "kept-group",
            "counter",
            2,
            vec!["node1".to_string(), "node2".to_string()],
        )))
        .await
        .expect("create across two nodes");

    peer_up.send(false).expect("take node2 down");

    let delete = || {
        node1_service.delete_shard_group(test_request(DeleteShardGroupRequest {
            request_id: Ulid::new().to_string(),
            group_id: "kept-group".to_string(),
            force: false,
            shutdown_timeout: None,
        }))
    };
    let refused = delete().await.expect_err("node2 is unreachable");
    assert_eq!(refused.code(), tonic::Code::Unavailable);
    assert_eq!(
        refused.message(),
        "Some shards of the ShardGroup could not be stopped; retry the delete"
    );
    assert!(
        node1_registry.registered_actor_ids().await.is_empty(),
        "the local shard is stopped"
    );
    assert!(
        !node2_registry.registered_actor_ids().await.is_empty(),
        "the remote shard still runs"
    );
    let listed = node1_service
        .list_shard_groups(test_request(ListShardGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.groups.len(), 1, "the group is kept");
    assert_eq!(
        listed.groups[0].state,
        ShardGroupState::ShardGroupStateStopping as i32
    );
    let get = node1_service
        .get_shard_group(test_request(GetShardGroupRequest {
            group_id: "kept-group".to_string(),
            ..Default::default()
        }))
        .await
        .expect_err("a group being stopped is refused");
    assert_eq!(get.code(), tonic::Code::FailedPrecondition);

    peer_up.send(true).expect("node2 is back");
    delete().await.expect("the retry finishes the stop");
    assert!(
        node2_registry.registered_actor_ids().await.is_empty(),
        "the remote shard is stopped"
    );
    let listed = node1_service
        .list_shard_groups(test_request(ListShardGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(listed.groups.is_empty(), "the group is removed");
}

/// A shard on a node the registry no longer lists counts as stopped, so the delete does not dial
/// the dead node and removes the group (the unreachable-but-listed peer above keeps it).
#[tokio::test(flavor = "multi_thread")]
async fn test_delete_shard_group_with_a_shard_on_a_node_the_registry_no_longer_lists_removes_the_group(
) {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, node2_registry, _node2_locator) = create_test_actor_service("node2").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let (node2_addr, peer_up) = switchable_proxy(listener.local_addr().expect("local_addr")).await;
    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });
    let (node1_service, node1_registry, node1_locator) = create_test_actor_service("node1").await;
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            &ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2"]).await;
    node1_service
        .create_shard_group(test_request(new_create_shard_group_request_with_node_ids(
            "dead-node-group",
            "counter",
            2,
            vec!["node1".to_string(), "node2".to_string()],
        )))
        .await
        .expect("create across two nodes");

    // node2 dies and leaves the registry; its shard is gone with it from the cluster's view.
    peer_up.send(false).expect("take node2 down");
    join_cluster(&node1_locator, &["node1"]).await;

    node1_service
        .delete_shard_group(test_request(DeleteShardGroupRequest {
            group_id: "dead-node-group".to_string(),
            ..Default::default()
        }))
        .await
        .expect("a shard on an unlisted node counts as stopped");
    assert!(
        node1_registry.registered_actor_ids().await.is_empty(),
        "the local shard is stopped"
    );
    assert!(
        !node2_registry.registered_actor_ids().await.is_empty(),
        "the dead node was never asked"
    );
    let listed = node1_service
        .list_shard_groups(test_request(ListShardGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(listed.groups.is_empty(), "the group is removed");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_remote_spawn_actor_uses_request_namespace_for_actor_id() {
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, node2_registry, _node2_locator) = create_test_actor_service("node2").await;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local_addr").port();

    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });

    let channel = tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{}", port))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect node2");
    let mut client = plexspaces_proto::ActorServiceClient::new(channel);

    let requested_base_id = "remote-counter".to_string();
    let response = client
        .spawn_actor(test_request_with_ns(
            spawn_actor_request_for_test("heat-diffusion-rust", "counter", &requested_base_id, 1),
            "heat-diffusion-rust",
        ))
        .await
        .expect("remote spawn should succeed")
        .into_inner();

    assert_eq!(
        response.actor.as_ref().expect("actor response").actor_type,
        "counter"
    );
    assert_ne!(
        response.actor_ref, requested_base_id,
        "remote spawn must return the canonical actor id built on the receiving node"
    );
    assert!(
        response
            .actor_ref
            .contains("//counter::heat-diffusion-rust@node2"),
        "remote spawn should return canonical actor id with namespace, got {}",
        response.actor_ref
    );
    assert_eq!(
        response.actor.as_ref().expect("actor response").actor_id,
        response.actor_ref
    );
    assert_eq!(
        response.actor.as_ref().expect("actor response").namespace,
        "heat-diffusion-rust"
    );

    let discover_ctx = RequestContext::new_without_auth(
        "test-tenant".to_string(),
        "heat-diffusion-rust".to_string(),
    );
    let discovered = node2_registry
        .discover_actors_by_type(&discover_ctx, "counter")
        .await;
    assert!(
        discovered
            .iter()
            .any(|actor_id| actor_id == &response.actor_ref),
        "spawned actor should be discoverable in the requested namespace"
    );
}

/// In-process two-node test: registry placement must ignore `node_ids` when strategy is FROM_REGISTRY.
#[tokio::test(flavor = "multi_thread")]
async fn test_create_shard_group_from_registry_ignores_stale_node_ids() {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, _node2_registry, _node2_locator) = create_test_actor_service("node2").await;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local_addr").port();
    let node2_addr = format!("http://127.0.0.1:{}", port);

    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });

    let (node1_service, _node1_registry, node1_locator) = create_test_actor_service("node1").await;
    // system-scope: only the system scope registers node rows.
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            &ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2 object registration");

    let mock_registry: Arc<dyn NodeRegistryTrait> = Arc::new(MockNodeRegistry {
        nodes: vec![
            NodeRegistration {
                node_id: "node1".to_string(),
                node_address: "127.0.0.1:9001".to_string(),
                capabilities: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                ..Default::default()
            },
            NodeRegistration {
                node_id: "node2".to_string(),
                node_address: "127.0.0.1:9002".to_string(),
                capabilities: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                ..Default::default()
            },
        ],
    });
    node1_locator.register_node_registry(mock_registry).await;
    // A registry placement stays in the cluster of the node it is created on.
    node1_locator
        .register_node_config(plexspaces_proto::node::v1::NodeConfig {
            id: "node1".to_string(),
            cluster_name: "heat".to_string(),
            ..Default::default()
        })
        .await;

    let create_req = test_request(new_create_shard_group_request_from_registry(
        "from-registry-group",
        "counter",
        2,
        "heat",
        vec!["stale-node".to_string()],
    ));
    let result = node1_service.create_shard_group(create_req).await;
    assert!(
        result.is_ok(),
        "CreateShardGroup should resolve nodes from registry, not stale node_ids: {:?}",
        result.err()
    );

    let group = result
        .unwrap()
        .into_inner()
        .group
        .expect("group should be returned");
    assert_eq!(
        group.shard_actor_ids.len(),
        2,
        "two shards should be spawned"
    );
    assert!(
        group.shard_actor_ids.iter().any(|id| id.contains("node1")),
        "registry placement should include node1"
    );
    assert!(
        group.shard_actor_ids.iter().any(|id| id.contains("node2")),
        "registry placement should include node2"
    );

    let scatter_req = test_request(ScatterGatherRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "from-registry-group".to_string(),
        query: Some(create_test_proto_message(b"get_count".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
        min_responses: 0,
    });
    let scatter_result = node1_service.scatter_gather(scatter_req).await;
    assert!(
        scatter_result.is_ok(),
        "ScatterGather should succeed for registry placement: {:?}",
        scatter_result.err()
    );
    let stats = scatter_result.unwrap().into_inner().stats.expect("stats");
    assert_eq!(stats.shards_queried, 2);
}

/// A seed that never answered keeps its `_unknown_` placeholder id; placement must use only the
/// nodes it can reach, or one dead seed fails every group.
#[tokio::test(flavor = "multi_thread")]
async fn test_create_shard_group_from_registry_skips_a_seed_that_has_no_real_id_yet() {
    let (service, _registry, locator) = create_test_actor_service("node1").await;
    let registered = |node_id: &str, address: &str| NodeRegistration {
        node_id: node_id.to_string(),
        node_address: address.to_string(),
        capabilities: HashMap::from([("cluster".to_string(), "heat".to_string())]),
        ..Default::default()
    };
    let mock_registry: Arc<dyn NodeRegistryTrait> = Arc::new(MockNodeRegistry {
        nodes: vec![
            registered("node1", "127.0.0.1:9001"),
            registered("_unknown_01DEADSEED", "127.0.0.1:9"),
        ],
    });
    locator.register_node_registry(mock_registry).await;
    locator
        .register_node_config(plexspaces_proto::node::v1::NodeConfig {
            id: "node1".to_string(),
            cluster_name: "heat".to_string(),
            ..Default::default()
        })
        .await;

    let result = service
        .create_shard_group(test_request(new_create_shard_group_request_from_registry(
            "dead-seed-group",
            "counter",
            4,
            "heat",
            vec![],
        )))
        .await
        .expect("a dead seed must not fail the placement");
    let group = result.into_inner().group.expect("group");
    assert_eq!(group.shard_actor_ids.len(), 4);
    assert!(
        group
            .shard_actor_ids
            .iter()
            .all(|id| id.contains("node1") && !id.contains("_unknown_")),
        "every shard belongs on the reachable node: {:?}",
        group.shard_actor_ids
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_bulk_update_initializes_remote_shards_before_scatter_gather() {
    use plexspaces_proto::actor::v1::BulkUpdateShardGroupRequest;
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::v1::actor::ConsistencyLevel;
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, _node2_registry, node2_locator) = create_test_actor_service("node2").await;
    node2_locator
        .get_behavior_registry()
        .await
        .expect("node2 behavior registry")
        .register(
            &test_scope(),
            "test",
            "init-aware-metrics",
            |_scope, _initial_state| {
                Box::pin(async move {
                    Ok(Box::new(InitAwareMetricsActor::new()) as Box<dyn ActorTrait>)
                })
            },
        )
        .await
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local_addr").port();
    let node2_addr = format!("http://127.0.0.1:{}", port);

    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });

    let (node1_service, _node1_registry, node1_locator) = create_test_actor_service("node1").await;
    node1_locator
        .get_behavior_registry()
        .await
        .expect("node1 behavior registry")
        .register(
            &test_scope(),
            "test",
            "init-aware-metrics",
            |_scope, _initial_state| {
                Box::pin(async move {
                    Ok(Box::new(InitAwareMetricsActor::new()) as Box<dyn ActorTrait>)
                })
            },
        )
        .await
        .unwrap();

    // system-scope: only the system scope registers node rows.
    let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            &ctx,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2"]).await;

    let create_req = test_request(new_create_shard_group_request_with_node_ids(
        "bulk-update-remote-init-group",
        "init-aware-metrics",
        2,
        vec!["node1".to_string(), "node2".to_string()],
    ));
    let create_resp = node1_service
        .create_shard_group(create_req)
        .await
        .expect("create shard group")
        .into_inner();
    let group = create_resp.group.expect("group");
    assert_eq!(group.shard_actor_ids.len(), 2);

    let init_message = |region_id: usize| {
        let mut msg = create_test_proto_message(
            serde_json::to_vec(&serde_json::json!({
                "op": "init",
                "region_id": region_id,
            }))
            .expect("serialize init payload"),
        );
        msg.message_type = "call".to_string();
        msg
    };
    // Find partition keys that map to different shards (hash-based partitioning).
    // With 2 shards, we try keys until we find one for each shard.
    use plexspaces_services::actor_service::partition::calculate_shard_id;
    let mut shard_keys: HashMap<u32, String> = HashMap::new();
    for i in 0u32..100 {
        let key = format!("region-{}", i);
        let shard_id = calculate_shard_id(
            key.as_bytes(),
            PartitionStrategy::PartitionStrategyHash as i32,
            2,
            None,
        )
        .unwrap();
        shard_keys.entry(shard_id).or_insert(key);
        if shard_keys.len() == 2 {
            break;
        }
    }
    assert_eq!(shard_keys.len(), 2, "should find keys for both shards");
    let mut updates = HashMap::new();
    for (shard_id, key) in &shard_keys {
        updates.insert(key.clone(), init_message(*shard_id as usize));
    }

    let bulk_resp = node1_service
        .bulk_update_shard_group(test_request(BulkUpdateShardGroupRequest {
            request_id: ulid::Ulid::new().to_string(),
            group_id: "bulk-update-remote-init-group".to_string(),
            updates,
            consistency_level: ConsistencyLevel::ConsistencyLevelLinearizable as i32,
            timeout: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            wait_for_responses: true,
        }))
        .await
        .expect("bulk update")
        .into_inner();
    assert_eq!(
        bulk_resp.updates_failed, 0,
        "all init updates should succeed"
    );

    let scatter_resp = node1_service
        .scatter_gather(test_request(ScatterGatherRequest {
            request_id: ulid::Ulid::new().to_string(),
            group_id: "bulk-update-remote-init-group".to_string(),
            query: Some(create_test_proto_message(
                serde_json::to_vec(&serde_json::json!({ "op": "compute" }))
                    .expect("serialize compute payload"),
            )),
            timeout: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
            min_responses: 2,
        }))
        .await
        .expect("scatter gather")
        .into_inner();

    let mut payloads = Vec::new();
    for shard in scatter_resp.shard_responses {
        let response = shard.response.expect("shard response");
        let payload: serde_json::Value =
            serde_json::from_slice(&response.payload).expect("json payload");
        payloads.push(payload);
    }

    assert_eq!(payloads.len(), 2);
    assert!(
        payloads
            .iter()
            .all(|payload| payload.get("error").is_none()),
        "Expected no errors in payloads, got: {:?}",
        payloads
    );
    assert!(payloads
        .iter()
        .all(|payload| payload.get("compute_time_ms").and_then(|v| v.as_u64()) == Some(7)));
    assert!(payloads
        .iter()
        .all(|payload| payload.get("coordination_time_ms").and_then(|v| v.as_u64()) == Some(3)));
    assert!(payloads
        .iter()
        .all(|payload| payload.get("tuple_operations").and_then(|v| v.as_u64()) == Some(4)));
    let node_ids = payloads
        .iter()
        .filter_map(|payload| payload.get("node_id").and_then(|value| value.as_str()))
        .collect::<std::collections::BTreeSet<_>>();
    assert!(node_ids.contains("node1"));
    assert!(node_ids.contains("node2"));
}

// ========================================================================
// Collective Operation Tests (Broadcast, Reduce, AllReduce, Barrier, SpawnActors)
// ========================================================================

use plexspaces_proto::actor::v1::{
    AllReduceShardGroupRequest, BarrierShardGroupRequest, BroadcastShardGroupRequest,
    CollectiveReduction, ReduceShardGroupRequest, SpawnActorsRequest,
};

#[tokio::test(flavor = "multi_thread")]
async fn test_broadcast_shard_group_success() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let create_req = test_request(new_create_shard_group_request(
        "broadcast-group",
        "counter",
        3,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    let req = test_request(BroadcastShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "broadcast-group".to_string(),
        message: Some(create_test_proto_message(
            serde_json::to_vec(&serde_json::json!({"action": "ping"})).unwrap(),
        )),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_acks: 0,
    });

    let result = service.broadcast_shard_group(req).await;
    assert!(
        result.is_ok(),
        "Broadcast should succeed: {:?}",
        result.err()
    );
    let resp = result.unwrap().into_inner();
    let stats = resp.stats.as_ref().expect("stats should be present");
    assert_eq!(stats.shards_queried, 3);
    assert_eq!(resp.shard_responses.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_broadcast_shard_group_not_found() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(BroadcastShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "nonexistent-group".to_string(),
        message: Some(create_test_proto_message(b"test".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_acks: 0,
    });

    let result = service.broadcast_shard_group(req).await;
    let status = result.expect_err("Non-existent group should fail");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reduce_shard_group_no_reducible_values() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let create_req = test_request(new_create_shard_group_request(
        "reduce-group",
        "counter",
        3,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // CounterActor's handle_request returns Ok(()) without an explicit reply payload,
    // so reduce cannot extract numeric values from shard responses.
    let req = test_request(ReduceShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "reduce-group".to_string(),
        map_function: Some(create_test_proto_message(
            serde_json::to_vec(&serde_json::json!({"action": "get_count"})).unwrap(),
        )),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_responses: 0,
        reduction: CollectiveReduction::CollectiveReductionSum as i32,
        target: None,
    });

    let result = service.reduce_shard_group(req).await;
    // Reduce correctly fails when shard responses don't contain reducible values
    let status = result.expect_err("Reduce should fail when actors return empty payloads");
    assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{status:?}");
    assert_eq!(status.message(), "SUM reduction requires numeric values");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reduce_shard_group_not_found() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(ReduceShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "nonexistent-group".to_string(),
        map_function: Some(create_test_proto_message(b"test".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_responses: 0,
        reduction: CollectiveReduction::CollectiveReductionSum as i32,
        target: None,
    });

    let result = service.reduce_shard_group(req).await;
    let status = result.expect_err("Non-existent group should fail");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_all_reduce_shard_group_no_reducible_values() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let create_req = test_request(new_create_shard_group_request(
        "allreduce-group",
        "counter",
        2,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    // All-reduce fails at the reduce step when actors don't return reducible payloads
    let req = test_request(AllReduceShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "allreduce-group".to_string(),
        map_function: Some(create_test_proto_message(
            serde_json::to_vec(&serde_json::json!({"action": "get_count"})).unwrap(),
        )),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_responses: 0,
        reduction: CollectiveReduction::CollectiveReductionSum as i32,
        target: None,
    });

    let result = service.all_reduce_shard_group(req).await;
    let status = result.expect_err("AllReduce should fail when actors return empty payloads");
    assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{status:?}");
    assert_eq!(status.message(), "SUM reduction requires numeric values");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_all_reduce_shard_group_not_found() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(AllReduceShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "nonexistent-group".to_string(),
        map_function: Some(create_test_proto_message(b"test".to_vec())),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_responses: 0,
        reduction: CollectiveReduction::CollectiveReductionSum as i32,
        target: None,
    });

    let result = service.all_reduce_shard_group(req).await;
    let status = result.expect_err("Non-existent group should fail");
    assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_shard_group_success() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let create_req = test_request(new_create_shard_group_request(
        "barrier-group",
        "counter",
        3,
        HashMap::new(),
    ));
    let _ = service.create_shard_group(create_req).await;

    let req = test_request(BarrierShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "barrier-group".to_string(),
        barrier_id: "barrier-1".to_string(),
        round: 1,
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_acks: 0,
    });

    let result = service.barrier_shard_group(req).await;
    assert!(result.is_ok(), "Barrier should succeed: {:?}", result.err());
    let resp = result.unwrap().into_inner();
    let stats = resp.stats.as_ref().expect("stats should be present");
    assert_eq!(stats.shards_queried, 3);
    assert_eq!(resp.shard_responses.len(), 3);
}

fn barrier_request(
    group_id: &str,
    barrier_id: &str,
    round: u64,
    min_acks: u32,
) -> BarrierShardGroupRequest {
    BarrierShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: group_id.to_string(),
        barrier_id: barrier_id.to_string(),
        round,
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_acks,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_rounds_are_sequential_and_retries_idempotent() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "barrier-rounds",
            "counter",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");

    let barrier = |round| {
        service.barrier_shard_group(test_request(barrier_request(
            "barrier-rounds",
            "phase",
            round,
            0,
        )))
    };

    let first = barrier(0)
        .await
        .expect("round 0 runs the next round")
        .into_inner();
    assert_eq!((first.round, first.arrived_shards), (1, 2));
    assert!(first.missing_shard_ids.is_empty());
    assert_eq!(
        barrier(1)
            .await
            .expect("retry of the last round")
            .into_inner()
            .round,
        1
    );
    assert_eq!(barrier(2).await.expect("next round").into_inner().round, 2);

    let skipped = barrier(4).await.expect_err("skipping a round is rejected");
    assert_eq!(skipped.code(), tonic::Code::FailedPrecondition);
    let stale = barrier(1).await.expect_err("a stale round is rejected");
    assert_eq!(stale.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        barrier(3)
            .await
            .expect("rejections leave the sequence intact")
            .into_inner()
            .round,
        3
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_ids_have_independent_rounds() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "barrier-ids",
            "counter",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");

    for barrier_id in ["a", "b"] {
        let resp = service
            .barrier_shard_group(test_request(barrier_request(
                "barrier-ids",
                barrier_id,
                1,
                0,
            )))
            .await
            .expect("each barrier id starts at round 1")
            .into_inner();
        assert_eq!(resp.round, 1);
    }
}

/// A barrier is answered in mailbox order, so every message queued before it has been handled
/// when it returns.
#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_ack_follows_all_earlier_messages() {
    use plexspaces_actor::RequestContextExt;

    let (service, registry, _locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "barrier-fifo",
            "counter",
            1,
            HashMap::new(),
        )))
        .await
        .expect("group is created");
    let group = service
        .get_shard_group(test_request(GetShardGroupRequest {
            request_id: ulid::Ulid::new().to_string(),
            group_id: "barrier-fifo".to_string(),
        }))
        .await
        .expect("group exists")
        .into_inner()
        .group
        .expect("group is present");
    let shard_id = group.shard_actor_ids[0].clone();
    let shard = plexspaces_actor::ActorId::from_canonical(&shard_id).expect("canonical shard id");
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "test-tenant".to_string(),
        "test".to_string(),
    );

    const QUEUED: i64 = 25;
    for _ in 0..QUEUED {
        let mut message = create_test_proto_message(b"{}".to_vec());
        message.receiver_id = shard_id.clone();
        message.message_type = "call".to_string();
        registry
            .tell(&ctx, &shard, message)
            .await
            .expect("message is queued");
    }
    service
        .barrier_shard_group(test_request(barrier_request("barrier-fifo", "drain", 1, 0)))
        .await
        .expect("barrier succeeds");

    let resp = service
        .broadcast_shard_group(test_request(BroadcastShardGroupRequest {
            request_id: ulid::Ulid::new().to_string(),
            group_id: "barrier-fifo".to_string(),
            message: Some(create_test_proto_message(b"{}".to_vec())),
            timeout: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            min_acks: 0,
        }))
        .await
        .expect("broadcast succeeds")
        .into_inner();
    let reply = resp.shard_responses[0]
        .response
        .as_ref()
        .expect("shard replied");
    let count = serde_json::from_slice::<serde_json::Value>(&reply.payload).unwrap()["count"]
        .as_i64()
        .unwrap();
    assert_eq!(
        count,
        QUEUED + 1,
        "all queued messages were processed before the barrier acked"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_min_acks_above_shard_count_is_invalid() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "barrier-quorum",
            "counter",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");

    let status = service
        .barrier_shard_group(test_request(barrier_request("barrier-quorum", "b", 1, 3)))
        .await
        .expect_err("3 acks cannot come from 2 shards");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_shard_group_not_found() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(BarrierShardGroupRequest {
        request_id: ulid::Ulid::new().to_string(),
        group_id: "nonexistent-group".to_string(),
        barrier_id: "b1".to_string(),
        round: 1,
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        min_acks: 0,
    });

    let status = service
        .barrier_shard_group(req)
        .await
        .expect_err("Non-existent group should fail");
    assert_eq!(status.code(), tonic::Code::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_spawn_actors_success() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(SpawnActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        requests: vec![
            spawn_actor_request_for_test("default", "counter", "", 1),
            spawn_actor_request_for_test("default", "counter", "", 1),
        ],
    });

    let result = service.spawn_actors(req).await;
    assert!(
        result.is_ok(),
        "SpawnActors should succeed: {:?}",
        result.err()
    );
    let resp = result.unwrap().into_inner();
    assert_eq!(resp.results.len(), 2);
    assert!(resp.results.iter().all(|r| r.success));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_spawn_actors_empty_request() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(SpawnActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        requests: vec![],
    });

    let result = service.spawn_actors(req).await;
    assert!(result.is_ok(), "Empty SpawnActors should succeed");
    let resp = result.unwrap().into_inner();
    assert_eq!(resp.results.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_spawn_actors_instances_count_replicas() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // Spawn 3 replicas of the same actor type with a single request
    let req = test_request(SpawnActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        requests: vec![spawn_actor_request_for_test(
            "default", "counter", "worker", 3,
        )],
    });

    let result = service.spawn_actors(req).await;
    assert!(
        result.is_ok(),
        "SpawnActors with instances_count=3 should succeed: {:?}",
        result.err()
    );
    let resp = result.unwrap().into_inner();
    assert_eq!(
        resp.results.len(),
        3,
        "Should have 3 results for 3 replicas"
    );
    assert!(resp.results.iter().all(|r| r.success));

    // Verify actor IDs are prefixed correctly: worker-0, worker-1, worker-2
    let actor_refs: Vec<&str> = resp
        .results
        .iter()
        .filter_map(|r| r.response.as_ref())
        .map(|r| r.actor_ref.as_str())
        .collect();
    assert_eq!(actor_refs.len(), 3);
    assert!(actor_refs[0].starts_with("worker-0"));
    assert!(actor_refs[1].starts_with("worker-1"));
    assert!(actor_refs[2].starts_with("worker-2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_spawn_actors_instances_count_zero_spawns_one() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // instances_count=0 should behave as 1
    let req = test_request(SpawnActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        requests: vec![spawn_actor_request_for_test("default", "counter", "", 0)],
    });

    let result = service.spawn_actors(req).await;
    assert!(result.is_ok());
    let resp = result.unwrap().into_inner();
    assert_eq!(
        resp.results.len(),
        1,
        "instances_count=0 should spawn 1 actor"
    );
    assert!(resp.results[0].success);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_spawn_actors_instances_count_auto_id() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // No actor_id + instances_count=2 should generate ULID-based IDs
    let req = test_request(SpawnActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        requests: vec![spawn_actor_request_for_test("default", "counter", "", 2)],
    });

    let result = service.spawn_actors(req).await;
    assert!(result.is_ok());
    let resp = result.unwrap().into_inner();
    assert_eq!(resp.results.len(), 2);
    assert!(resp.results.iter().all(|r| r.success));

    // IDs should be auto-generated (not empty)
    for r in &resp.results {
        let actor_ref = &r.response.as_ref().unwrap().actor_ref;
        assert!(
            !actor_ref.is_empty(),
            "Auto-generated ID should not be empty"
        );
    }
}

// ========================================================================
// purge_shard_groups_for_namespace Tests
// ========================================================================

/// Group ids visible to `tenant`/`namespace` through ListShardGroups.
async fn visible_group_ids(
    service: &ActorServiceImpl,
    tenant: &str,
    namespace: &str,
) -> Vec<String> {
    let mut request = test_request_with_ns(
        plexspaces_proto::actor::v1::ListShardGroupsRequest {
            request_id: Ulid::new().to_string(),
            page: Some(plexspaces_proto::common::v1::PageRequest {
                request_id: Ulid::new().to_string(),
                offset: 0,
                limit: 100,
                filter: String::new(),
                order_by: String::new(),
            }),
            ..Default::default()
        },
        namespace,
    );
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant.parse().unwrap());
    let mut ids: Vec<String> = ActorServiceTrait::list_shard_groups(service, request)
        .await
        .expect("list")
        .into_inner()
        .groups
        .into_iter()
        .map(|g| g.config.expect("config").group_id)
        .collect();
    ids.sort();
    ids
}

/// Verify that purging by namespace removes only groups belonging to that namespace
/// and leaves groups in other namespaces untouched.
#[tokio::test(flavor = "multi_thread")]
async fn test_purge_shard_groups_for_namespace_removes_matching() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    for (group, namespace) in [("group-alpha", "ns-alpha"), ("group-beta", "ns-beta")] {
        ActorServiceTrait::create_shard_group(
            &*service,
            test_request_with_ns(
                new_create_shard_group_request(group, "counter", 2, HashMap::new()),
                namespace,
            ),
        )
        .await
        .unwrap_or_else(|e| panic!("create {group}: {e}"));
    }
    assert_eq!(
        visible_group_ids(&service, "test-tenant", "ns-alpha").await,
        ["group-alpha"]
    );
    assert_eq!(
        visible_group_ids(&service, "test-tenant", "ns-beta").await,
        ["group-beta"]
    );

    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "ns-alpha".to_string());
    let purged = plexspaces_actor::actor_context::ActorService::purge_shard_groups_for_namespace(
        &*service, &ctx, "ns-alpha",
    )
    .await
    .expect("purge ns-alpha");
    assert_eq!(purged, 1, "exactly one group should be purged");

    assert!(visible_group_ids(&service, "test-tenant", "ns-alpha")
        .await
        .is_empty());
    assert_eq!(
        visible_group_ids(&service, "test-tenant", "ns-beta").await,
        ["group-beta"],
        "group-beta should survive"
    );
}

/// Purging a namespace must not touch another tenant's groups in a namespace of the same name.
#[tokio::test(flavor = "multi_thread")]
async fn test_purge_is_scoped_to_the_callers_tenant() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    for tenant in ["tenant-a", "tenant-b"] {
        let mut req = test_request_with_ns(
            new_create_shard_group_request("shared-name", "counter", 1, HashMap::new()),
            "ns",
        );
        req.metadata_mut()
            .insert("x-tenant-id", tenant.parse().unwrap());
        ActorServiceTrait::create_shard_group(&*service, req)
            .await
            .unwrap_or_else(|e| panic!("create for {tenant}: {e}"));
    }

    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let purged = plexspaces_actor::actor_context::ActorService::purge_shard_groups_for_namespace(
        &*service, &ctx, "ns",
    )
    .await
    .expect("purge");

    assert_eq!(purged, 1);
    assert!(visible_group_ids(&service, "tenant-a", "ns")
        .await
        .is_empty());
    assert_eq!(
        visible_group_ids(&service, "tenant-b", "ns").await,
        ["shared-name"]
    );
}

/// Verify that purging an unknown namespace is a no-op (returns 0, no error).
#[tokio::test(flavor = "multi_thread")]
async fn test_purge_shard_groups_for_namespace_noop_on_unknown() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    let req = test_request(new_create_shard_group_request(
        "my-group",
        "counter",
        2,
        HashMap::new(),
    ));
    ActorServiceTrait::create_shard_group(&*service, req)
        .await
        .expect("create my-group");

    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "unknown-ns".to_string());
    let purged = plexspaces_actor::actor_context::ActorService::purge_shard_groups_for_namespace(
        &*service,
        &ctx,
        "unknown-ns",
    )
    .await
    .expect("purge unknown-ns should succeed");
    assert_eq!(
        purged, 0,
        "no groups should be purged for unknown namespace"
    );

    assert_eq!(
        visible_group_ids(&service, "test-tenant", "test").await,
        ["my-group"],
        "group should still be present"
    );
}

/// Verify that after purging a namespace, create_shard_group with the same group_id succeeds
/// (no "already exists" error), confirming re-deploy works correctly.
#[tokio::test(flavor = "multi_thread")]
async fn test_purge_allows_redeploy_of_same_group() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;

    // First deploy.
    let req1 = test_request_with_ns(
        new_create_shard_group_request("redeploy-group", "counter", 2, HashMap::new()),
        "deploy-ns",
    );
    ActorServiceTrait::create_shard_group(&*service, req1)
        .await
        .expect("first deploy");

    // Simulate undeploy: purge the namespace.
    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "deploy-ns".to_string());
    let purged = plexspaces_actor::actor_context::ActorService::purge_shard_groups_for_namespace(
        &*service,
        &ctx,
        "deploy-ns",
    )
    .await
    .expect("purge on undeploy");
    assert_eq!(purged, 1);

    // Second deploy with the same group_id must succeed.
    let req2 = test_request_with_ns(
        new_create_shard_group_request("redeploy-group", "counter", 2, HashMap::new()),
        "deploy-ns",
    );
    let result = ActorServiceTrait::create_shard_group(&*service, req2).await;
    assert!(
        result.is_ok(),
        "re-creating after purge must succeed, got: {:?}",
        result.err()
    );
}

// ========================================================================
// Barrier: quorum, partial arrival, failure, concurrency, remote shards
// ========================================================================

/// Shard actor ids of `group_id` in the default test scope.
async fn shard_ids(service: &ActorServiceImpl, group_id: &str) -> Vec<String> {
    service
        .get_shard_group(test_request(GetShardGroupRequest {
            request_id: ulid::Ulid::new().to_string(),
            group_id: group_id.to_string(),
        }))
        .await
        .expect("group exists")
        .into_inner()
        .group
        .expect("group is present")
        .shard_actor_ids
}

/// A shard that never acks (its mailbox is stalled) must not delay a barrier that only needs
/// one ack: the barrier returns at quorum and reports the straggler as missing.
#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_returns_at_quorum_without_waiting_for_a_slow_shard() {
    use plexspaces_actor::RequestContextExt;

    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (service, registry, _locator) =
        create_test_actor_service_with_gate("test-node", gate.clone()).await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "barrier-slow",
            "gated",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");
    let ids = shard_ids(&service, "barrier-slow").await;

    // Park shard 0 inside a handler; the barrier queued behind it cannot be acked.
    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
    let slow = plexspaces_actor::ActorId::from_canonical(&ids[0]).expect("canonical id");
    let mut parked = create_test_proto_message(b"{}".to_vec());
    parked.receiver_id = ids[0].clone();
    parked.message_type = "call".to_string();
    registry
        .tell(&ctx, &slow, parked)
        .await
        .expect("message is queued");

    let mut request = barrier_request("barrier-slow", "b", 1, 1);
    request.timeout = Some(prost_types::Duration {
        seconds: 60,
        nanos: 0,
    });
    // The outer bound only guards against a hang; a correct barrier returns immediately.
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        service.barrier_shard_group(test_request(request)),
    )
    .await
    .expect("barrier must not wait for the stalled shard")
    .expect("quorum of one ack is met")
    .into_inner();

    assert_eq!((response.round, response.arrived_shards), (1, 1));
    assert_eq!(response.missing_shard_ids, vec![ids[0].clone()]);
    let stats = response.stats.expect("stats");
    assert_eq!((stats.shards_queried, stats.shards_responded), (2, 1));

    gate.add_permits(1);
}

/// With one shard stopped: a quorum below the shard count passes and names the missing shard,
/// requiring every shard fails, and the failed round is not recorded so it can be retried.
#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_partial_arrival_and_failed_round_is_not_recorded() {
    let (service, _registry, locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "barrier-partial",
            "counter",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");
    let ids = shard_ids(&service, "barrier-partial").await;
    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
    let stopped = plexspaces_actor::ActorId::from_canonical(&ids[1]).expect("canonical id");
    locator
        .get_actor_factory()
        .await
        .expect("actor factory")
        .stop_actor(&ctx, &stopped)
        .await
        .expect("shard is stopped");

    let all = service
        .barrier_shard_group(test_request(barrier_request("barrier-partial", "b", 1, 0)))
        .await
        .expect_err("every shard must ack and one is stopped");
    assert_eq!(all.code(), tonic::Code::FailedPrecondition);
    assert!(
        all.message().contains(&ids[1]),
        "names the missing shard: {}",
        all.message()
    );

    // Round 1 was not recorded by the failure, so "next round" is still round 1.
    let partial = service
        .barrier_shard_group(test_request(barrier_request("barrier-partial", "b", 0, 1)))
        .await
        .expect("one ack is enough")
        .into_inner();
    assert_eq!((partial.round, partial.arrived_shards), (1, 1));
    assert_eq!(partial.missing_shard_ids, vec![ids[1].clone()]);

    let next = service
        .barrier_shard_group(test_request(barrier_request("barrier-partial", "b", 0, 1)))
        .await
        .expect("sequence continues")
        .into_inner();
    assert_eq!(next.round, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_requires_a_barrier_id() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "barrier-no-id",
            "counter",
            1,
            HashMap::new(),
        )))
        .await
        .expect("group is created");

    let status = service
        .barrier_shard_group(test_request(barrier_request("barrier-no-id", "", 1, 0)))
        .await
        .expect_err("empty barrier id");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

/// Coordinators are independent drains: equal explicit rounds both succeed with that round, and
/// concurrent "next round" calls resolve to rounds that continue the sequence.
#[tokio::test(flavor = "multi_thread")]
async fn test_concurrent_coordinators_share_one_round_sequence() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(test_request(new_create_shard_group_request(
            "barrier-concurrent",
            "counter",
            2,
            HashMap::new(),
        )))
        .await
        .expect("group is created");

    let barrier = |round| {
        service.barrier_shard_group(test_request(barrier_request(
            "barrier-concurrent",
            "phase",
            round,
            0,
        )))
    };

    let (a, b) = tokio::join!(barrier(1), barrier(1));
    assert_eq!(a.expect("first coordinator").into_inner().round, 1);
    assert_eq!(b.expect("second coordinator").into_inner().round, 1);

    let (a, b) = tokio::join!(barrier(0), barrier(0));
    let (a, b) = (
        a.expect("first").into_inner().round,
        b.expect("second").into_inner().round,
    );
    assert!(
        (2..=3).contains(&a) && (2..=3).contains(&b),
        "rounds {a} and {b} continue the sequence"
    );

    let next = barrier(0)
        .await
        .expect("sequence continues")
        .into_inner()
        .round;
    assert_eq!(
        next,
        a.max(b) + 1,
        "the highest completed round is recorded"
    );
}

/// A barrier over shards on two nodes: the remote shard acks through the gRPC reply path.
#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_across_nodes_collects_remote_acks() {
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use plexspaces_proto::ActorServiceServer;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    let (node2_service, _node2_registry, _node2_locator) = create_test_actor_service("node2").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let node2_addr = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("addr").port()
    );
    tokio::spawn({
        let svc = ActorServiceWrapper::new(node2_service.clone());
        async move {
            Server::builder()
                .add_service(ActorServiceServer::new(svc))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("node2 server");
        }
    });

    let (node1_service, _node1_registry, node1_locator) = create_test_actor_service("node1").await;
    node1_locator
        .get_object_registry()
        .await
        .expect("node1 ObjectRegistry")
        .register(
            // system-scope: only the system scope registers node rows.
            &RequestContext::new_without_auth(String::new(), String::new()).with_admin(true),
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeNode as i32,
                object_id: "node2".to_string(),
                grpc_address: node2_addr,
                object_category: "Node".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register node2");
    join_cluster(&node1_locator, &["node1", "node2"]).await;
    node1_service
        .create_shard_group(test_request(new_create_shard_group_request_with_node_ids(
            "barrier-remote",
            "counter",
            2,
            vec!["node1".to_string(), "node2".to_string()],
        )))
        .await
        .expect("group is created across nodes");

    let response = node1_service
        .barrier_shard_group(test_request(barrier_request("barrier-remote", "b", 1, 0)))
        .await
        .expect("both nodes ack")
        .into_inner();

    assert_eq!((response.round, response.arrived_shards), (1, 2));
    assert!(response.missing_shard_ids.is_empty());
    assert_eq!(response.shard_responses.len(), 2);
}

// ========================================================================
// Tenant isolation: groups are visible only inside their own tenant and namespace
// ========================================================================

fn request_in<T>(inner: T, tenant: &str, namespace: &str) -> Request<T> {
    let mut request = test_request_with_ns(inner, namespace);
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant.parse().unwrap());
    request
}

/// Every group operation answers NOT_FOUND for a group of another tenant or namespace, and
/// none of them touches it.
#[tokio::test(flavor = "multi_thread")]
async fn test_shard_group_operations_do_not_cross_tenant_or_namespace() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    service
        .create_shard_group(request_in(
            new_create_shard_group_request("private", "counter", 2, HashMap::new()),
            "owner",
            "ns",
        ))
        .await
        .expect("owner creates the group");

    for (tenant, namespace) in [("intruder", "ns"), ("owner", "other-ns")] {
        let label = format!("{tenant}/{namespace}");
        let message = || Some(create_test_proto_message(b"{}".to_vec()));
        let timeout = Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        });

        let get = service
            .get_shard_group(request_in(
                GetShardGroupRequest {
                    request_id: String::new(),
                    group_id: "private".into(),
                },
                tenant,
                namespace,
            ))
            .await
            .expect_err("get");
        assert_eq!(get.code(), tonic::Code::NotFound, "get as {label}");

        let barrier = service
            .barrier_shard_group(request_in(
                barrier_request("private", "b", 1, 0),
                tenant,
                namespace,
            ))
            .await
            .expect_err("barrier");
        assert_eq!(barrier.code(), tonic::Code::NotFound, "barrier as {label}");

        let broadcast = service
            .broadcast_shard_group(request_in(
                BroadcastShardGroupRequest {
                    request_id: String::new(),
                    group_id: "private".into(),
                    message: message(),
                    timeout,
                    min_acks: 0,
                },
                tenant,
                namespace,
            ))
            .await
            .expect_err("broadcast");
        assert_eq!(
            broadcast.code(),
            tonic::Code::NotFound,
            "broadcast as {label}"
        );

        let scatter = service
            .scatter_gather(request_in(
                ScatterGatherRequest {
                    request_id: String::new(),
                    group_id: "private".into(),
                    query: message(),
                    timeout,
                    aggregation: ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32,
                    min_responses: 0,
                },
                tenant,
                namespace,
            ))
            .await
            .expect_err("scatter");
        assert_eq!(scatter.code(), tonic::Code::NotFound, "scatter as {label}");

        let send = service
            .send_to_shard(request_in(
                SendToShardRequest {
                    request_id: String::new(),
                    group_id: "private".into(),
                    partition_key: b"k".to_vec(),
                    message: message(),
                    wait_for_response: false,
                    timeout: None,
                    load_balancing: 0,
                },
                tenant,
                namespace,
            ))
            .await
            .expect_err("send_to_shard");
        assert_eq!(
            send.code(),
            tonic::Code::NotFound,
            "send_to_shard as {label}"
        );

        assert!(
            visible_group_ids(&service, tenant, namespace)
                .await
                .is_empty(),
            "list as {label}"
        );

        // Delete is idempotent for unknown groups and must leave the owner's group alone.
        service
            .delete_shard_group(request_in(
                DeleteShardGroupRequest {
                    request_id: String::new(),
                    group_id: "private".into(),
                    ..Default::default()
                },
                tenant,
                namespace,
            ))
            .await
            .expect("delete of an unknown group is a no-op");
        assert_eq!(
            visible_group_ids(&service, "owner", "ns").await,
            ["private"]
        );
    }

    // The same id is free in another scope, and the two groups stay separate.
    service
        .create_shard_group(request_in(
            new_create_shard_group_request("private", "counter", 1, HashMap::new()),
            "intruder",
            "ns",
        ))
        .await
        .expect("same group id in another tenant");
    let owner = service
        .get_shard_group(request_in(
            GetShardGroupRequest {
                request_id: String::new(),
                group_id: "private".into(),
            },
            "owner",
            "ns",
        ))
        .await
        .expect("owner's group")
        .into_inner()
        .group
        .expect("group");
    assert_eq!(owner.shard_actor_ids.len(), 2, "owner's group is untouched");
}

/// A barrier round recorded in one scope does not advance the same group id in another.
#[tokio::test(flavor = "multi_thread")]
async fn test_barrier_rounds_are_per_scope() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    for tenant in ["tenant-a", "tenant-b"] {
        service
            .create_shard_group(request_in(
                new_create_shard_group_request("same-id", "counter", 1, HashMap::new()),
                tenant,
                "ns",
            ))
            .await
            .unwrap_or_else(|e| panic!("create for {tenant}: {e}"));
    }

    for round in [1, 2] {
        service
            .barrier_shard_group(request_in(
                barrier_request("same-id", "b", round, 0),
                "tenant-a",
                "ns",
            ))
            .await
            .expect("tenant-a rounds");
    }
    let b = service
        .barrier_shard_group(request_in(
            barrier_request("same-id", "b", 0, 0),
            "tenant-b",
            "ns",
        ))
        .await
        .expect("tenant-b starts at round 1")
        .into_inner();
    assert_eq!(b.round, 1);
}

// ========================================================================
// A failed hop to another node: restricted callers never see the transport text
// ========================================================================

const FIXED_HOP_TEXT: &str = "Send failed: remote node is unavailable";
const GHOST_TARGET: &str = "ghost-actor//counter::test@ghost-node";

fn as_admin<T>(mut request: Request<T>) -> Request<T> {
    request
        .metadata_mut()
        .insert(plexspaces_common::ADMIN_HEADER, "true".parse().unwrap());
    request
}

/// An auth-enabled caller that is not an admin, and the same caller as an admin.
fn restricted_and_admin_contexts() -> (RequestContext, RequestContext) {
    let restricted = RequestContext {
        auth_enabled: true,
        ..RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string())
    };
    let admin = RequestContext {
        admin: true,
        ..restricted.clone()
    };
    (restricted, admin)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_message_to_an_unreachable_node_hides_the_transport_text_from_every_caller() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    let request = || SendMessageRequest {
        namespace: "test".to_string(),
        actor_type: GHOST_TARGET.to_string(),
        payload: b"{}".to_vec(),
        ..Default::default()
    };

    let restricted = ActorServiceTrait::send_message(&*service, test_request(request()))
        .await
        .expect_err("the node does not exist");
    assert_eq!(
        (restricted.code(), restricted.message()),
        (tonic::Code::Internal, FIXED_HOP_TEXT)
    );

    let admin = ActorServiceTrait::send_message(&*service, as_admin(test_request(request())))
        .await
        .expect_err("the node does not exist");
    assert_eq!(
        (admin.code(), admin.message()),
        (tonic::Code::Internal, FIXED_HOP_TEXT)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_ask_reply_to_an_unreachable_node_hides_the_transport_text_from_every_caller() {
    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    let request = || AskReplyRequest {
        namespace: "test".to_string(),
        actor_type: GHOST_TARGET.to_string(),
        payload: b"{}".to_vec(),
        http_method: "POST".to_string(),
        ..Default::default()
    };

    let restricted = ActorServiceTrait::ask_reply(&*service, test_request(request()))
        .await
        .expect_err("the node does not exist");
    assert_eq!(
        (restricted.code(), restricted.message()),
        (tonic::Code::Internal, FIXED_HOP_TEXT)
    );

    let admin = ActorServiceTrait::ask_reply(&*service, as_admin(test_request(request())))
        .await
        .expect_err("the node does not exist");
    assert_eq!(
        (admin.code(), admin.message()),
        (tonic::Code::Internal, FIXED_HOP_TEXT)
    );
}

/// The four supervision hops fail alike when the target's node has no client.
#[tokio::test(flavor = "multi_thread")]
async fn test_supervision_hops_to_an_unknown_node_hide_the_lookup_error_from_every_caller() {
    use plexspaces_actor::ActorService as InProcess;

    let (service, _registry, _locator) = create_test_actor_service("test-node").await;
    let (restricted, admin) = restricted_and_admin_contexts();
    let other = "other//counter::test@ghost-node";

    for ctx in [&restricted, &admin] {
        let errors = [
            InProcess::monitor_actor(&*service, ctx, GHOST_TARGET, "sup", "cb")
                .await
                .map(drop),
            InProcess::demonitor_actor(&*service, ctx, GHOST_TARGET, "sup", "ref").await,
            InProcess::peer_link_actor(&*service, ctx, GHOST_TARGET, other).await,
            InProcess::peer_unlink_actor(&*service, ctx, GHOST_TARGET, other).await,
        ];
        for result in errors {
            let text = result.expect_err("the node has no client").to_string();
            assert_eq!(text, FIXED_HOP_TEXT);
        }
    }
}

fn counter_spawn_spec(name: &str) -> plexspaces_proto::actor::v1::ActorSpawnSpec {
    plexspaces_proto::actor::v1::ActorSpawnSpec {
        identity: Some(plexspaces_proto::common::v1::ActorIdentity {
            name: name.to_string(),
            actor_type: "counter".to_string(),
        }),
        namespace: "test".to_string(),
        ..Default::default()
    }
}

fn create_group_request(group_id: &str, shards: u32) -> tonic::Request<CreateShardGroupRequest> {
    test_request(new_create_shard_group_request(
        group_id,
        "counter",
        shards,
        HashMap::new(),
    ))
}

/// A group whose node share does not fit the tenant's cap fails before its first shard starts,
/// with RESOURCE_EXHAUSTED and the fixed text.
#[tokio::test]
async fn test_a_shard_group_over_the_actor_cap_is_refused_before_any_shard_starts() {
    let (service, registry, _locator) = create_test_actor_service_with_actor_cap("node1", 2).await;

    let refused = service
        .create_shard_group(create_group_request("too-big", 3))
        .await
        .expect_err("3 shards over a cap of 2");

    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
    assert_eq!(
        refused.message(),
        "the actor limit of the tenant is reached"
    );
    assert!(
        registry.registered_actor_ids().await.is_empty(),
        "no shard was started"
    );
}

/// The pre-check, not the cleanup after a failed create, refuses the group: no behavior is even
/// built (a create that started shards and stopped them again would also leave the registry empty).
#[tokio::test]
async fn test_a_shard_group_over_the_actor_cap_builds_no_behavior() {
    use plexspaces_actor::ServiceLocator;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (service, _registry, locator) = create_test_actor_service_with_actor_cap("node1", 2).await;
    let built = Arc::new(AtomicUsize::new(0));
    let scope = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
    let counted = built.clone();
    locator
        .get_behavior_registry()
        .await
        .unwrap()
        .register_simple(&scope, "test", "counted", move || {
            let counted = counted.clone();
            Box::pin(async move {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(CounterActor::new()) as Box<dyn plexspaces_actor::Actor>)
            })
        })
        .await
        .unwrap();

    let refused = service
        .create_shard_group(test_request(new_create_shard_group_request(
            "too-big",
            "counted",
            3,
            HashMap::new(),
        )))
        .await
        .expect_err("3 shards over a cap of 2");

    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
    assert_eq!(
        built.load(Ordering::SeqCst),
        0,
        "refused before any shard was built"
    );
}

/// A per-tenant cap of the release config replaces the default for that tenant only, through the
/// node's own initialization (not just the config conversion).
#[tokio::test]
async fn test_a_tenant_override_of_the_release_config_replaces_the_default_cap() {
    let (_service, registry, locator) = create_test_actor_service_with_actor_quota(
        "node1",
        1,
        HashMap::from([("owner".to_string(), 3)]),
    )
    .await;
    let factory = locator.get_actor_factory().await.expect("factory");

    for (tenant, allowed) in [("test-tenant", 1), ("owner", 3)] {
        let ctx = RequestContext::new_without_auth(tenant.to_string(), "test".to_string());
        for i in 0..allowed {
            factory
                .spawn_actor(&ctx, &counter_spawn_spec(&format!("{tenant}-{i}")), vec![])
                .await
                .unwrap_or_else(|error| panic!("{tenant} actor {i} is within its cap: {error}"));
        }
        let refusal = factory
            .spawn_actor(&ctx, &counter_spawn_spec(&format!("{tenant}-over")), vec![])
            .await
            .err()
            .expect("over the cap");
        assert!(
            matches!(
                refusal,
                plexspaces_actor::ActorFactoryError::LimitReached(_)
            ),
            "{tenant}"
        );
    }
    assert_eq!(registry.registered_actor_ids().await.len(), 4);
}

/// The cap counts the shards that run, and deleting a group frees their slots.
#[tokio::test]
async fn test_shards_hold_slots_until_their_group_is_deleted() {
    let (service, _registry, _locator) = create_test_actor_service_with_actor_cap("node1", 2).await;
    service
        .create_shard_group(create_group_request("first", 2))
        .await
        .expect("fits the cap");

    let refused = service
        .create_shard_group(create_group_request("second", 1))
        .await
        .expect_err("the cap is full");
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);

    service
        .delete_shard_group(test_request(DeleteShardGroupRequest {
            group_id: "first".to_string(),
            ..Default::default()
        }))
        .await
        .expect("delete");
    service
        .create_shard_group(create_group_request("second", 1))
        .await
        .expect("the slots are free again");
}

/// Each spawn enforces the cap on its own: concurrent direct spawns at a cap of 3 start exactly 3
/// actors, whatever the group pre-check saw.
#[tokio::test(flavor = "multi_thread")]
async fn test_concurrent_spawns_never_exceed_the_actor_cap() {
    let (_service, registry, locator) = create_test_actor_service_with_actor_cap("node1", 3).await;
    let factory = locator.get_actor_factory().await.expect("factory");
    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());

    let attempts = (0..12).map(|i| {
        let (factory, ctx) = (factory.clone(), ctx.clone());
        tokio::spawn(async move {
            factory
                .spawn_actor(&ctx, &counter_spawn_spec(&format!("a{i}")), vec![])
                .await
        })
    });
    let mut refused = 0;
    for attempt in attempts {
        if let Err(error) = attempt.await.expect("task") {
            assert!(matches!(
                error,
                plexspaces_actor::ActorFactoryError::LimitReached(_)
            ));
            refused += 1;
        }
    }

    assert_eq!(refused, 9);
    assert_eq!(registry.registered_actor_ids().await.len(), 3);
}
