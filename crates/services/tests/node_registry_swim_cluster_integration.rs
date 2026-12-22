// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Integration: when a peer's PingResponse omits cluster_name but the observer has
// NodeConfig.cluster_name set, SWIM reconciliation must label the peer so
// ListConnectedNodes (and from_registry placement) see it under that cluster.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
use plexspaces_actor::{
    GrpcConnectionManager, GrpcNodeTransportClient, NodeRegistryTrait,
    ObjectRegistry as CoreObjectRegistry, ServiceLocator,
};
use plexspaces_proto::node::v1::{
    node_service_client::NodeServiceClient, node_service_server::NodeServiceServer,
    ConnectNodesRequest, ListConnectedNodesRequest, NodeConfig, ReleaseSpec, SecurityConfig,
};
use plexspaces_services::node_registry::{NodeRegistry, NodeRegistryRuntimeConfig, NodeState};
use plexspaces_services::node_service::NodeServiceImpl;
use plexspaces_services::ServiceLocatorImpl;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;
use tonic::Request;

struct SpawnedGossipNode {
    grpc_addr: std::net::SocketAddr,
    node_registry: Arc<NodeRegistry>,
}

/// In-process NodeService with SWIM-capable NodeRegistry and gRPC connection manager.
async fn spawn_gossip_node(
    node_id: &str,
    listen_addr: &str,
    cluster_name_for_ping: &str,
    release_cluster: Option<&str>,
) -> Result<SpawnedGossipNode, Box<dyn std::error::Error + Send + Sync>> {
    let listener = TcpListener::bind(listen_addr).await?;
    let grpc_addr = listener.local_addr()?;
    let local_http_addr = format!("http://127.0.0.1:{}", grpc_addr.port());

    let object_repo = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .map_err(|e| e.to_string())?,
    );
    let object_registry: Arc<dyn CoreObjectRegistry> =
        Arc::new(ObjectRegistryImpl::new(object_repo));

    let mut nr_config = NodeRegistryRuntimeConfig::default();
    nr_config.gossip_enabled = true;
    nr_config.swim_config.protocol_period = Duration::from_millis(20);
    nr_config.swim_config.probe_timeout = Duration::from_secs(2);
    nr_config.swim_config.probe_interval = Duration::from_millis(50);
    nr_config.swim_config.probe_backoff_max = Duration::from_millis(200);

    let node_registry = Arc::new(NodeRegistry::new(
        object_registry.clone(),
        node_id.to_string(),
        local_http_addr.clone(),
        nr_config,
        None,
        Arc::new(plexspaces_common::SystemClock),
    ));

    let service_locator: Arc<ServiceLocatorImpl> = Arc::new(ServiceLocatorImpl::new());
    service_locator
        .register_security_config(SecurityConfig {
            disable_auth: true,
            oidc: None,
            ..Default::default()
        })
        .await.expect("valid security config");
    let grpc_mgr = Arc::new(GrpcConnectionManager::new(Some(2)));
    service_locator
        .register_grpc_connection_manager(grpc_mgr)
        .await;
    service_locator
        .register_node_registry(node_registry.clone())
        .await;

    let connections = service_locator
        .get_grpc_connection_manager()
        .await
        .expect("connection manager registered above");
    let clients = Arc::new(plexspaces_actor::ClientsManager::new(
        object_registry.clone(),
        node_registry.clone(),
        connections.clone(),
    ));
    clients
        .register_node_transport_client(Arc::new(GrpcNodeTransportClient::new(connections)))
        .await;
    service_locator.register_clients_manager(clients).await;

    let node_config = NodeConfig {
        id: node_id.to_string(),
        listen_addr: format!("127.0.0.1:{}", grpc_addr.port()),
        cluster_name: cluster_name_for_ping.to_string(),
        ..Default::default()
    };
    service_locator.register_node_config(node_config).await;

    let (host_metrics, process_sampler) = plexspaces_services::host_metrics::test_samplers();
    let node_service: NodeServiceImpl = if let Some(cluster) = release_cluster {
        let release = ReleaseSpec {
            name: "integration".into(),
            version: "1.0.0".into(),
            description: String::new(),
            node: Some(NodeConfig {
                id: node_id.to_string(),
                cluster_name: cluster.to_string(),
                listen_addr: format!("127.0.0.1:{}", grpc_addr.port()),
                ..Default::default()
            }),
            ..Default::default()
        };
        NodeServiceImpl::with_release_spec(
            service_locator.clone(),
            node_id.to_string(),
            release,
            tokio::time::Instant::now(),
            host_metrics,
            process_sampler,
            std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
        )
    } else {
        NodeServiceImpl::new(
            service_locator.clone(),
            node_id.to_string(),
            tokio::time::Instant::now(),
            host_metrics,
            process_sampler,
            std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
        )
    };

    node_registry
        .set_service_locator(service_locator.clone() as Arc<dyn ServiceLocator>)
        .await;

    let node_svc = NodeServiceServer::new(node_service)
        .max_decoding_message_size(5 * 1024 * 1024)
        .max_encoding_message_size(5 * 1024 * 1024);

    tokio::spawn(
        Server::builder()
            .add_service(node_svc)
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );

    Ok(SpawnedGossipNode {
        grpc_addr,
        node_registry,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swim_reconcile_stamps_local_cluster_when_peer_ping_omits_cluster_name(
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let peer = spawn_gossip_node(
        "node-b",
        "127.0.0.1:0",
        "",
        None, // no ReleaseSpec → connect seeds without cluster on this side only matters for B's view
    )
    .await?;

    let observer = spawn_gossip_node("node-a", "127.0.0.1:0", "heat", Some("heat")).await?;

    let endpoint = format!("http://127.0.0.1:{}", observer.grpc_addr.port());
    let mut client = NodeServiceClient::connect(endpoint).await?;

    client
        .connect_nodes(Request::new(ConnectNodesRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_addresses: vec![format!("127.0.0.1:{}", peer.grpc_addr.port())],
            cluster: "heat".into(),
            timeout: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
        }))
        .await?;

    observer.node_registry.start_gossip_protocol();

    // Wake on membership changes instead of polling; the deadline only bounds a hang.
    let mut changes = observer.node_registry.swim().subscribe_changes();
    let ok = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let list = client
                .list_connected_nodes(Request::new(ListConnectedNodesRequest {
                    request_id: ulid::Ulid::new().to_string(),
                    cluster: "heat".into(),
                    page_size: 100,
                    page_token: String::new(),
                    include_health: false,
                }))
                .await?
                .into_inner();
            if list.nodes.iter().any(|n| {
                n.node_id == "node-b"
                    && n.capabilities.get("cluster").map(String::as_str) == Some("heat")
            }) {
                return Ok::<bool, tonic::Status>(true);
            }
            if changes.changed().await.is_err() {
                return Ok(false);
            }
        }
    })
    .await
    .unwrap_or(Ok(false))?;

    assert!(
        ok,
        "ListConnectedNodes(cluster=heat) should include node-b with cluster=heat after SWIM ping \
         (peer returns empty cluster_name in PingResponse)"
    );

    Ok(())
}

/// A seed that is not up when this node connects keeps its placeholder registration and is
/// probed again and again (backed off), so the node finds it when it starts later and replaces
/// the placeholder with the real identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seed_that_starts_after_the_connect_is_found_by_the_probe_loop(
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // A free port that nothing listens on yet.
    let reserved = TcpListener::bind("127.0.0.1:0").await?;
    let seed_addr = reserved.local_addr()?;
    drop(reserved);

    let observer = spawn_gossip_node("node-a", "127.0.0.1:0", "heat", Some("heat")).await?;
    let mut client =
        NodeServiceClient::connect(format!("http://127.0.0.1:{}", observer.grpc_addr.port()))
            .await?;
    let connect = client
        .connect_nodes(Request::new(ConnectNodesRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_addresses: vec![seed_addr.to_string()],
            cluster: "heat".into(),
            timeout: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
        }))
        .await?
        .into_inner();
    assert_eq!(
        connect.failed.len(),
        1,
        "the seed is not up yet: {connect:?}"
    );

    observer.node_registry.start_gossip_protocol();
    let _peer = spawn_gossip_node("node-b", &seed_addr.to_string(), "heat", Some("heat")).await?;

    let mut changes = observer.node_registry.swim().subscribe_changes();
    let found = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let list = client
                .list_connected_nodes(Request::new(ListConnectedNodesRequest {
                    request_id: ulid::Ulid::new().to_string(),
                    cluster: "heat".into(),
                    page_size: 100,
                    page_token: String::new(),
                    include_health: false,
                }))
                .await?
                .into_inner();
            if list.nodes.iter().any(|n| n.node_id == "node-b") {
                return Ok::<bool, tonic::Status>(true);
            }
            if changes.changed().await.is_err() {
                return Ok(false);
            }
        }
    })
    .await
    .unwrap_or(Ok(false))?;
    assert!(
        found,
        "the probe loop should find node-b once it listens on the seed address"
    );

    observer.node_registry.stop_gossip_protocol().await;
    Ok(())
}

/// A live peer is probed again and again, not once: each answer is reconciled into the cache
/// (waking subscribers) and moves the peer's last successful probe forward. This is what keeps
/// its registration inside the heartbeat staleness window on a node with no shared database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_peer_is_probed_again_and_again(
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let observer = spawn_gossip_node("node-a", "127.0.0.1:0", "heat", Some("heat")).await?;
    let peer = spawn_gossip_node("node-b", "127.0.0.1:0", "heat", Some("heat")).await?;
    let mut client =
        NodeServiceClient::connect(format!("http://127.0.0.1:{}", observer.grpc_addr.port()))
            .await?;
    let connect = client
        .connect_nodes(Request::new(ConnectNodesRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_addresses: vec![peer.grpc_addr.to_string()],
            cluster: "heat".into(),
            timeout: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
        }))
        .await?
        .into_inner();
    assert!(connect.failed.is_empty(), "{connect:?}");

    let mut changes = observer.node_registry.swim().subscribe_changes();
    let first = observer
        .node_registry
        .swim()
        .get_member("node-b")
        .await
        .and_then(|m| m.last_probe_success);
    observer.node_registry.start_gossip_protocol();
    tokio::time::timeout(Duration::from_secs(30), async {
        // The first probe moves it off its start; three more answers show the loop keeps going.
        for _ in 0..4 {
            changes.changed().await.expect("the observer is alive");
        }
    })
    .await?;

    let member = observer
        .node_registry
        .swim()
        .get_member("node-b")
        .await
        .unwrap();
    let last = member.last_probe_success.expect("node-b answered a probe");
    assert!(first.map_or(true, |first| last > first));
    assert_eq!(member.state, NodeState::Alive);
    observer.node_registry.stop_gossip_protocol().await;
    Ok(())
}
