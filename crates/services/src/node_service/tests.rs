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

//! Tests of the node service: construction and metrics, connect/disconnect and the seed-node
//! connection logic.

use std::sync::Arc;

use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
use plexspaces_actor::{NodeConnectivity, RequestContext};
use plexspaces_common::RequestContextExt;
use plexspaces_proto::node::v1::node_service_server::NodeService as NodeServiceTrait;
use plexspaces_proto::node::v1::{
    ConnectNodesRequest, ConnectNodesResponse, DisconnectNodesRequest, DisconnectNodesResponse,
    NodeRegistration, NodeStatus, ReleaseSpec,
};
use std::collections::HashMap;

use super::NodeServiceImpl;
use crate::node_address::{dialable_node_address, node_addresses_equivalent};

pub(crate) use crate::host_metrics::test_samplers;

/// A node service started now, with its own samplers.
pub(crate) fn new_service(
    service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
    node_id: String,
) -> NodeServiceImpl {
    new_service_over(
        service_locator,
        node_id,
        Arc::new(plexspaces_actor::FixedMetricsText("")),
    )
}

/// A node service reading its operational counters from `metrics`.
fn new_service_over(
    service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
    node_id: String,
    metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
) -> NodeServiceImpl {
    let (host_metrics, process_sampler) = test_samplers();
    NodeServiceImpl::new(
        service_locator,
        node_id,
        tokio::time::Instant::now(),
        host_metrics,
        process_sampler,
        metrics,
    )
}

/// A node service for `release_spec`, started now, with its own samplers.
fn new_service_with_spec(
    service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
    node_id: String,
    release_spec: ReleaseSpec,
) -> NodeServiceImpl {
    let (host_metrics, process_sampler) = test_samplers();
    NodeServiceImpl::with_release_spec(
        service_locator,
        node_id,
        release_spec,
        tokio::time::Instant::now(),
        host_metrics,
        process_sampler,
        Arc::new(plexspaces_actor::FixedMetricsText("")),
    )
}

    #[tokio::test]
    async fn test_node_service_impl_new() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let node_id = "test-node-1".to_string();

        let service = new_service(service_locator.clone(), node_id.clone());

        assert_eq!(service.local_node_id, node_id);
        assert_eq!(service.uptime_seconds(), 0); // Just created, uptime is 0
    }

    #[tokio::test]
    async fn test_node_service_with_release_spec() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let node_id = "test-node-2".to_string();

        let release_spec = ReleaseSpec {
            version: "1.0.0".to_string(),
            name: "test-release".to_string(),
            ..Default::default()
        };

        let service = new_service_with_spec(
            service_locator.clone(),
            node_id.clone(),
            release_spec.clone(),
        );

        assert_eq!(service.local_node_id, node_id);

        // Test get_release_spec_internal returns the spec
        let spec = service.get_release_spec_internal().await;
        assert!(spec.is_some());
        let retrieved_spec = spec.unwrap();
        assert_eq!(retrieved_spec.version, "1.0.0");
        assert_eq!(retrieved_spec.name, "test-release");
    }

    #[tokio::test]
    async fn test_node_service_set_release_spec() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let service = new_service(service_locator, "test-node".to_string());

        // Initially no spec
        assert!(service.get_release_spec_internal().await.is_none());

        // Set a spec
        let spec = ReleaseSpec {
            version: "2.0.0".to_string(),
            name: "updated-release".to_string(),
            ..Default::default()
        };
        service.set_release_spec(spec).await;

        // Now spec exists
        let retrieved = service.get_release_spec_internal().await;
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().version, "2.0.0");
    }

    #[tokio::test]
    async fn test_node_service_increment_metrics() {
        let h = crate::metrics_service::install_metrics_recorder(&Default::default());
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let node_id = format!("test-node-inc-metrics-{}", ulid::Ulid::new());
        let metrics = Arc::new(crate::metrics_service::MetricsServiceImpl::new(h));
        let service = new_service_over(service_locator, node_id, metrics);

        service.increment_messages_routed();
        service.increment_messages_routed();
        service.increment_local_deliveries();
        service.increment_remote_deliveries();
        service.increment_failed_deliveries();

        let m = service.get_metrics_internal().await;
        assert_eq!(m.messages_routed, 2);
        assert_eq!(m.local_deliveries, 1);
        assert_eq!(m.remote_deliveries, 1);
        assert_eq!(m.failed_deliveries, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_node_service_uptime() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let service = new_service(service_locator, "test-node".to_string());

        // Initial uptime should be 0
        assert_eq!(service.uptime_seconds(), 0);

        tokio::time::advance(tokio::time::Duration::from_secs(1)).await;

        // Now uptime should be at least 1
        assert!(service.uptime_seconds() >= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn uptime_and_memory_come_from_the_injected_instant_and_sampler() {
        use crate::host_metrics::{HostMetricsSampler, HostReading, MemoryReading};
        const GB: u64 = 1024 * 1024 * 1024;
        let started_at = tokio::time::Instant::now();
        tokio::time::advance(std::time::Duration::from_secs(90)).await;
        let sampler = Arc::new(HostMetricsSampler::with_source(|_| HostReading {
            taken_at: std::time::Duration::from_secs(1),
            cpu_usage_percent: None,
            load_average: None,
            memory: MemoryReading { total_bytes: 16 * GB, used_bytes: 4 * GB, free_bytes: GB },
            mounts: Vec::new(),
            network_received_bytes: 0,
            network_sent_bytes: 0,
        }));
        let (_, process_sampler) = test_samplers();
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let service = NodeServiceImpl::new(
            locator,
            "test-node".to_string(),
            started_at,
            sampler,
            process_sampler,
            Arc::new(plexspaces_actor::FixedMetricsText("")),
        );

        let metrics = service.get_metrics_internal().await;

        assert_eq!(service.uptime_seconds(), 90);
        assert_eq!(metrics.uptime_seconds, 90);
        assert_eq!(metrics.memory_available_bytes, 12 * GB);
    }

    #[tokio::test]
    async fn test_calculate_capacity_internal() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let service = new_service(service_locator, "test-node".to_string());

        let capacity = service.calculate_capacity_internal().await;

        // Should have reasonable values
        let total = capacity.total.expect("Should have total resources");
        let available = capacity.available.expect("Should have available resources");
        assert!(total.cpu_cores > 0.0);
        assert!(total.memory_bytes > 0);
        assert!(available.cpu_cores >= 0.0);
        // available.memory_bytes is u64, always >= 0
    }

    #[tokio::test]
    async fn test_get_metrics_internal() {
        let h = crate::metrics_service::install_metrics_recorder(&Default::default());
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let node_id = format!("test-node-get-metrics-{}", ulid::Ulid::new());
        let metrics = Arc::new(crate::metrics_service::MetricsServiceImpl::new(h));
        let service = new_service_over(service_locator, node_id.clone(), metrics);

        service.increment_messages_routed();
        service.increment_local_deliveries();

        let metrics = service.get_metrics_internal().await;

        assert_eq!(metrics.node_id, node_id);
        assert_eq!(metrics.messages_routed, 1);
        assert_eq!(metrics.local_deliveries, 1);
        assert!(metrics.memory_available_bytes > 0 || metrics.memory_used_bytes > 0);
    }

    // ============================================================================
    // ConnectNodes / DisconnectNodes Tests
    // ============================================================================

    #[test]
    fn test_dialable_node_address_adds_scheme() {
        assert_eq!(
            dialable_node_address("localhost:8091"),
            "http://localhost:8091"
        );
        assert_eq!(
            dialable_node_address("http://localhost:8091"),
            "http://localhost:8091"
        );
    }

    #[tokio::test]
    async fn test_connect_to_nodes_impl_skips_local_seed_address_alias() {
        use plexspaces_actor::NodeRegistryTrait;
        use plexspaces_proto::node::v1::NodeConfig;

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator
            .register_node_registry(node_registry.clone())
            .await;
        register_answering_transport(&service_locator).await;

        let release_spec = ReleaseSpec {
            version: "1.0.0".to_string(),
            name: "test".to_string(),
            node: Some(NodeConfig {
                id: "test-node".to_string(),
                listen_addr: "0.0.0.0:8090".to_string(),
                cluster_seed_nodes: vec![],
                cluster_name: "my-cluster".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let service = new_service_with_spec(
            service_locator,
            "test-node".to_string(),
            release_spec,
        );

        let result = service
            .connect_to_nodes_impl(
                vec!["localhost:8090".to_string(), "192.0.2.2:8000".to_string()],
                1,
            )
            .await
            .unwrap();

        assert_eq!(result.connected.len(), 1);
        assert!(!result.failed.contains_key("localhost:8090"));
        let (_, address) = result.connected.iter().next().unwrap();
        assert_eq!(address, "http://192.0.2.2:8000");

        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        let (nodes, _) = node_registry.list_nodes(&ctx, None, 100, "").await.unwrap();
        assert!(
            nodes
                .iter()
                .all(|node| !node_addresses_equivalent(&node.node_address, "localhost:8090")),
            "self address alias should not be registered as a remote seed node"
        );
    }

    #[test]
    fn test_seeded_node_registration_uses_unknown_node_id() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let service = new_service(service_locator, "test-node".to_string());
        let registration = service.seeded_node_registration("localhost:8093", "cluster-a");

        assert!(registration
            .node_id
            .starts_with(NodeServiceImpl::UNKNOWN_NODE_ID_PREFIX));
        assert_eq!(registration.node_address, "http://localhost:8093");
        assert_eq!(
            registration.capabilities.get("cluster"),
            Some(&"cluster-a".to_string())
        );
    }

    #[tokio::test]
    async fn test_connect_nodes_empty_addresses() {
        use tonic::Request;

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let service = new_service(service_locator, "test-node".to_string());

        let request = Request::new(ConnectNodesRequest {
            node_addresses: vec![],
            cluster: String::new(),
            timeout: None,
            request_id: ulid::Ulid::new().to_string(),
        });

        let result = service.connect_nodes(request).await;

        let status = result.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(status.message().contains("At least one node address"));
    }

    #[tokio::test]
    async fn test_connect_nodes_no_registry() {
        use tonic::Request;

        // Create service without registering NodeRegistry
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let service = new_service(service_locator, "test-node".to_string());

        let request = Request::new(ConnectNodesRequest {
            node_addresses: vec!["192.0.2.1:8000".to_string()],
            cluster: String::new(),
            timeout: Some(prost_types::Duration {
                seconds: 0,
                nanos: 100_000_000,
            }), // 100ms
            request_id: ulid::Ulid::new().to_string(),
        });

        let result = service.connect_nodes(request).await;

        // Should fail because NodeRegistry is not available
        let status = result.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Internal);
        assert!(status.message().contains("NodeRegistry not available"));
    }

    /// Registers a SecurityConfig with auth disabled so extract_context succeeds in unit tests.
    async fn register_test_security_config_disable_auth(
        service_locator: &Arc<crate::service_locator::ServiceLocatorImpl>,
    ) {
        let config = plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: true,
            oidc: None,
            ..Default::default()
        };
        service_locator.register_security_config(config).await;
    }

    /// Helper to create a test NodeRegistry with SQLite backend
    async fn create_test_node_registry(node_id: &str) -> Arc<crate::node_registry::NodeRegistry> {
        use crate::node_registry::{NodeRegistry, NodeRegistryRuntimeConfig};
        use plexspaces_actor::ObjectRegistry as ObjectRegistryTrait;

        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
                .await
                .unwrap(),
        );
        let object_registry: Arc<dyn ObjectRegistryTrait> =
            Arc::new(ObjectRegistryImpl::new(object_repo));

        let config = NodeRegistryRuntimeConfig {
            cache_ttl: std::time::Duration::from_secs(60),
            gossip_enabled: false,
            ..NodeRegistryRuntimeConfig::default()
        };
        Arc::new(NodeRegistry::new(
            object_registry,
            node_id.to_string(),
            String::new(),
            config,
            None,
            Arc::new(plexspaces_common::SystemClock),
        ))
    }

    /// Transport whose pings answer, fail or never return, depending on the address pinged.
    struct ScriptedTransport {
        /// Addresses (substrings) that accept the ping and never answer.
        silent: Vec<&'static str>,
        /// Addresses (substrings) that refuse it.
        refusing: Vec<&'static str>,
        /// Pings currently waiting, and the most that ever waited at once.
        in_flight: std::sync::atomic::AtomicUsize,
        max_in_flight: std::sync::atomic::AtomicUsize,
    }

    /// Counts a ping as in flight until it is answered or abandoned.
    struct InFlight<'a>(&'a std::sync::atomic::AtomicUsize);

    impl<'a> InFlight<'a> {
        fn enter(transport: &'a ScriptedTransport) -> Self {
            use std::sync::atomic::Ordering::SeqCst;
            let now = transport.in_flight.fetch_add(1, SeqCst) + 1;
            transport.max_in_flight.fetch_max(now, SeqCst);
            Self(&transport.in_flight)
        }
    }

    impl Drop for InFlight<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl plexspaces_service_traits::NodeTransportClient for ScriptedTransport {
        async fn ping(
            &self,
            _node_id: &str,
            address: &str,
            _request: plexspaces_proto::node::v1::PingRequest,
            _timeout: std::time::Duration,
        ) -> Result<plexspaces_proto::node::v1::PingResponse, Box<dyn std::error::Error + Send + Sync>>
        {
            let _in_flight = InFlight::enter(self);
            if self.silent.iter().any(|silent| address.contains(silent)) {
                std::future::pending::<()>().await;
            }
            if self.refusing.iter().any(|refusing| address.contains(refusing)) {
                return Err("connection refused".into());
            }
            Ok(plexspaces_proto::node::v1::PingResponse::default())
        }

        async fn ping_req(
            &self,
            _node_id: &str,
            _address: &str,
            _request: plexspaces_proto::node::v1::PingReqRequest,
            _timeout: std::time::Duration,
        ) -> Result<plexspaces_proto::node::v1::PingReqResponse, Box<dyn std::error::Error + Send + Sync>>
        {
            Err("not scripted".into())
        }
    }

    /// Gives the locator a transport that answers every ping.
    async fn register_answering_transport(
        service_locator: &Arc<crate::service_locator::ServiceLocatorImpl>,
    ) {
        register_scripted_transport(service_locator, vec![], vec![]).await;
    }


    async fn register_scripted_transport(
        service_locator: &Arc<crate::service_locator::ServiceLocatorImpl>,
        silent: Vec<&'static str>,
        refusing: Vec<&'static str>,
    ) -> Arc<ScriptedTransport> {
        let transport = Arc::new(ScriptedTransport {
            silent,
            refusing,
            in_flight: Default::default(),
            max_in_flight: Default::default(),
        });
        clients_for(service_locator).await.register_node_transport_client(transport.clone()).await;
        transport
    }

    /// Gives `service_locator` a `ClientsManager` over its node registry (an in-memory object
    /// registry and a fresh connection manager back the parts the test does not exercise).
    async fn clients_for(
        service_locator: &Arc<crate::service_locator::ServiceLocatorImpl>,
    ) -> Arc<plexspaces_actor::ClientsManager> {
        use plexspaces_actor::ServiceLocator as _;
        let nodes = service_locator.get_node_registry().await.expect("node registry registered");
        let clients = Arc::new(plexspaces_actor::ClientsManager::new(
            plexspaces_actor::in_memory_object_registry().await,
            nodes,
            Arc::new(plexspaces_actor::GrpcConnectionManager::new(None)),
        ));
        service_locator.register_clients_manager(clients.clone()).await;
        clients
    }

    #[tokio::test]
    async fn test_connect_nodes_unreachable_addresses() {
        use tonic::Request;

        // Create service with NodeRegistry
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator.register_node_registry(node_registry).await;
        register_scripted_transport(&service_locator, vec![], vec!["192.0.2.1", "192.0.2.2"]).await;

        let service = new_service(service_locator, "test-node".to_string());

        let request = Request::new(ConnectNodesRequest {
            node_addresses: vec![
                "192.0.2.1:8000".to_string(), // TEST-NET-1, unreachable
                "192.0.2.2:8000".to_string(),
            ],
            cluster: "test-cluster".to_string(),
            timeout: Some(prost_types::Duration {
                seconds: 1,
                nanos: 0,
            }),
            request_id: ulid::Ulid::new().to_string(),
        });

        let response = service.connect_nodes(request).await.unwrap().into_inner();

        assert!(response.connected.is_empty(), "{:?}", response.connected);
        assert_eq!(response.failed.len(), 2, "{:?}", response.failed);
        for address in ["192.0.2.1:8000", "192.0.2.2:8000"] {
            let reason = &response.failed[address];
            assert!(reason.contains("connection refused"), "{address}: {reason}");
        }
        assert!(response.total_time.is_some());
    }

    #[test]
    fn test_requested_timeout_secs() {
        let secs = |seconds, nanos| {
            NodeServiceImpl::requested_timeout_secs(Some(&prost_types::Duration { seconds, nanos }))
        };
        assert_eq!(NodeServiceImpl::requested_timeout_secs(None), 5, "default");
        assert_eq!(secs(30, 0), 30);
        assert_eq!(secs(0, 200_000_000), 1, "a partial second rounds up");
        assert_eq!(secs(2, 1), 3);
        assert_eq!(secs(-4, 0), 0, "a negative timeout is no time at all");
        assert_eq!(secs(-4, -500), 0);
        assert_eq!(secs(i64::MAX, 0), 300, "capped at the maximum connect timeout");
    }

    #[tokio::test]
    async fn test_disconnect_nodes_empty_node_ids() {
        use tonic::Request;

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let service = new_service(service_locator, "test-node".to_string());

        let request = Request::new(DisconnectNodesRequest {
            node_ids: vec![],
            notify_remote: false,
            request_id: ulid::Ulid::new().to_string(),
        });

        let result = service.disconnect_nodes(request).await;

        let status = result.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(status.message().contains("At least one node_id"));
    }

    #[tokio::test]
    async fn test_disconnect_nodes_no_registry() {
        use tonic::Request;

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let service = new_service(service_locator, "test-node".to_string());

        let request = Request::new(DisconnectNodesRequest {
            node_ids: vec!["node-1".to_string()],
            notify_remote: false,
            request_id: ulid::Ulid::new().to_string(),
        });

        let result = service.disconnect_nodes(request).await;

        let status = result.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Internal);
        assert!(status.message().contains("NodeRegistry not available"));
    }

    #[tokio::test]
    async fn test_disconnect_nodes_unknown_node_idempotent() {
        use tonic::Request;

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator.register_node_registry(node_registry).await;

        let service = new_service(service_locator, "test-node".to_string());

        // Try to disconnect a node that doesn't exist
        let request = Request::new(DisconnectNodesRequest {
            node_ids: vec!["nonexistent-node".to_string()],
            notify_remote: false,
            request_id: ulid::Ulid::new().to_string(),
        });

        let result = service.disconnect_nodes(request).await;

        // Should succeed (idempotent behavior)
        assert!(result.is_ok());
        let response = result.unwrap().into_inner();

        // Either in disconnected (idempotent success) or failed
        // The exact behavior depends on NodeRegistry implementation
        assert!(
            response
                .disconnected
                .contains(&"nonexistent-node".to_string())
                || response.failed.contains_key("nonexistent-node"),
            "Node should be in either disconnected or failed list"
        );
    }

    #[tokio::test]
    async fn test_disconnect_nodes_with_registered_node() {
        use plexspaces_actor::{NodeRegistryTrait, RequestContext};
        use tonic::Request;

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator
            .register_node_registry(node_registry.clone())
            .await;

        // First register a node
        let ctx = RequestContext::system_admin();
        let registration = NodeRegistration {
            node_id: "remote-node-1".to_string(),
            node_address: "http://remote:8000".to_string(),
            capabilities: HashMap::new(),
            status: NodeStatus::NodeStatusReady as i32,
            last_heartbeat: None,
            actor_count: 0,
            message_count: 0,
            error_count: 0,
            registered_at: None,
            node_role: 0,
            resource_hints: None,
        };
        let _ = node_registry.register_node(&ctx, registration).await;

        let service = new_service(service_locator, "test-node".to_string());

        // Now disconnect it
        let request = Request::new(DisconnectNodesRequest {
            node_ids: vec!["remote-node-1".to_string()],
            notify_remote: false,
            request_id: ulid::Ulid::new().to_string(),
        });

        let result = service.disconnect_nodes(request).await;

        assert!(result.is_ok());
        let response = result.unwrap().into_inner();

        // Should be in disconnected list
        assert!(
            response.disconnected.contains(&"remote-node-1".to_string()),
            "Node should be disconnected, got: {:?}",
            response
        );
        assert!(response.failed.is_empty());
    }

    #[tokio::test]
    async fn test_connect_nodes_timeout_configuration() {
        use plexspaces_actor::NodeRegistryTrait;
        use tonic::Request;

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator
            .register_node_registry(node_registry.clone())
            .await;

        let connections = Arc::new(plexspaces_actor::GrpcConnectionManager::new(Some(1)));
        service_locator
            .register_grpc_connection_manager(connections.clone())
            .await;
        clients_for(&service_locator)
            .await
            .register_node_transport_client(Arc::new(plexspaces_actor::GrpcNodeTransportClient::new(
                connections,
            )))
            .await;

        let service = new_service(service_locator, "test-node".to_string());

        // A peer that accepts connections and never answers.
        let silent_peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_address = silent_peer.local_addr().unwrap().to_string();
        let request = Request::new(ConnectNodesRequest {
            node_addresses: vec![peer_address.clone()],
            cluster: String::new(),
            timeout: Some(prost_types::Duration {
                seconds: 3,
                nanos: 0,
            }),
            request_id: ulid::Ulid::new().to_string(),
        });

        // Paused only now: the registry above needed real SQLite I/O. The three seconds of the
        // request pass in virtual time once everything else is waiting.
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let response = service.connect_nodes(request).await.unwrap().into_inner();

        assert!(started.elapsed() >= std::time::Duration::from_secs(3), "the probe waited out its timeout");
        assert!(response.connected.is_empty(), "{:?}", response.connected);
        let reason = response.failed.get(&peer_address).expect("the silent peer is reported failed");
        assert!(reason.contains("timed out after 3s"), "{reason}");
        // It stays registered under its placeholder id, so the periodic probes keep trying it.
        let system = RequestContext::new_without_auth("test-tenant".to_string(), "default".to_string());
        let (registered, _) = node_registry.list_nodes(&system, None, 10, "").await.unwrap();
        let seed = registered
            .iter()
            .find(|node| node_addresses_equivalent(&node.node_address, &peer_address))
            .expect("the seed is in the node registry");
        assert!(seed.node_id.starts_with(NodeServiceImpl::UNKNOWN_NODE_ID_PREFIX));
    }

    #[tokio::test]
    async fn test_connect_nodes_reports_only_the_seeds_that_did_not_answer() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator.register_node_registry(node_registry).await;
        let transport =
            register_scripted_transport(&service_locator, vec!["192.0.2.2", "192.0.2.4"], vec!["192.0.2.3"]).await;
        let service = new_service(service_locator, "test-node".to_string());

        tokio::time::pause();
        let result = service
            .connect_to_nodes_impl(
                vec![
                    "192.0.2.1:8000".to_string(),
                    "192.0.2.2:8000".to_string(),
                    "192.0.2.3:8000".to_string(),
                    "192.0.2.4:8000".to_string(),
                ],
                4,
            )
            .await
            .unwrap();

        assert_eq!(
            transport.max_in_flight.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both silent seeds wait at the same time, so the call takes one timeout in total"
        );
        assert_eq!(result.connected.len(), 1, "{:?}", result.connected);
        assert_eq!(result.connected.values().next().unwrap(), "http://192.0.2.1:8000");
        assert!(result.failed["192.0.2.2:8000"].contains("timed out after 4s"));
        assert!(result.failed["192.0.2.4:8000"].contains("timed out after 4s"));
        assert!(result.failed["192.0.2.3:8000"].contains("connection refused"));
    }

    #[tokio::test]
    async fn test_connect_nodes_without_a_transport_fails_the_seeds_closed() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator.register_node_registry(node_registry).await;
        let service = new_service(service_locator, "test-node".to_string());

        let result = service
            .connect_to_nodes_impl(vec!["192.0.2.1:8000".to_string()], 1)
            .await
            .unwrap();

        assert!(result.connected.is_empty());
        assert!(result.failed["192.0.2.1:8000"].contains("NodeTransportClient not available"));
    }

    #[test]
    fn test_connect_nodes_request_validation() {
        // Test request structure
        let request = ConnectNodesRequest {
            node_addresses: vec!["node1:8000".to_string(), "node2:8000".to_string()],
            cluster: "test-cluster".to_string(),
            timeout: Some(prost_types::Duration {
                seconds: 10,
                nanos: 0,
            }),
            request_id: ulid::Ulid::new().to_string(),
        };

        assert_eq!(request.node_addresses.len(), 2);
        assert_eq!(request.cluster, "test-cluster");
        assert!(request.timeout.is_some());
    }

    #[test]
    fn test_disconnect_nodes_request_validation() {
        // Test request structure
        let request = DisconnectNodesRequest {
            node_ids: vec!["node-1".to_string(), "node-2".to_string()],
            notify_remote: true,
            request_id: ulid::Ulid::new().to_string(),
        };

        assert_eq!(request.node_ids.len(), 2);
        assert!(request.notify_remote);
    }

    #[test]
    fn test_connect_nodes_response_structure() {
        // Test response structure
        let mut connected = HashMap::new();
        connected.insert("node-1".to_string(), "http://node1:8000".to_string());

        let mut failed = HashMap::new();
        failed.insert("node2:8000".to_string(), "Connection refused".to_string());

        let response = ConnectNodesResponse {
            connected,
            failed,
            total_time: Some(prost_types::Duration {
                seconds: 1,
                nanos: 500_000_000,
            }),
            request_id: ulid::Ulid::new().to_string(),
        };

        assert_eq!(response.connected.len(), 1);
        assert_eq!(response.failed.len(), 1);
        assert!(response.total_time.is_some());
    }

    #[test]
    fn test_disconnect_nodes_response_structure() {
        // Test response structure
        let mut failed = HashMap::new();
        failed.insert("node-3".to_string(), "Internal error".to_string());

        let response = DisconnectNodesResponse {
            disconnected: vec!["node-1".to_string(), "node-2".to_string()],
            failed,
            request_id: ulid::Ulid::new().to_string(),
        };

        assert_eq!(response.disconnected.len(), 2);
        assert_eq!(response.failed.len(), 1);
    }

    #[tokio::test]
    async fn test_notify_disconnect_without_connection_manager_fails() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let service = new_service(service_locator, "local-node".to_string());

        let result = service.notify_disconnect("peer", "127.0.0.1:1").await;

        assert!(result.unwrap_err().contains("not initialized"));
    }

    #[tokio::test]
    async fn test_notify_disconnect_unreachable() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        service_locator
            .register_grpc_connection_manager(Arc::new(
                plexspaces_actor::GrpcConnectionManager::new(Some(1)),
            ))
            .await;
        let service = new_service(service_locator, "local-node".to_string());

        // Port 1 refuses connections, so the ping fails without waiting for a timeout.
        let result = service.notify_disconnect("peer", "127.0.0.1:1").await;

        assert!(result.unwrap_err().starts_with("Notification failed: "));
    }

    // ============================================================================
    // looks_like_address, lookup by address/id, get/register_node_connectivity
    // ============================================================================

    #[test]
    fn test_looks_like_address() {
        use plexspaces_actor::looks_like_node_address as looks_like_address;
        assert!(looks_like_address("localhost:8091"));
        assert!(looks_like_address("192.168.1.1:8000"));
        assert!(looks_like_address("http://host:80"));
        assert!(looks_like_address("https://host:443"));
        assert!(!looks_like_address("node-1"));
        assert!(!looks_like_address("my-node"));
    }

    #[tokio::test]
    async fn test_connect_to_nodes_impl_node_id_in_registry_returns_connected() {
        use plexspaces_actor::{NodeRegistryTrait, RequestContext};

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator
            .register_node_registry(node_registry.clone())
            .await;

        let ctx = RequestContext::system_admin();
        let reg = NodeRegistration {
            node_id: "peer-1".to_string(),
            node_address: "http://peer1:8000".to_string(),
            capabilities: HashMap::new(),
            status: NodeStatus::NodeStatusReady as i32,
            last_heartbeat: None,
            actor_count: 0,
            message_count: 0,
            error_count: 0,
            registered_at: None,
            node_role: 0,
            resource_hints: None,
        };
        node_registry.register_node(&ctx, reg).await.unwrap();

        let service = new_service(service_locator, "test-node".to_string());
        let result = service
            .connect_to_nodes_impl(vec!["peer-1".to_string()], 5)
            .await
            .unwrap();

        assert_eq!(
            result.connected.get("peer-1"),
            Some(&"http://peer1:8000".to_string())
        );
        assert!(result.failed.is_empty());
    }

    #[tokio::test]
    async fn test_connect_to_nodes_impl_node_id_not_in_registry_returns_failed() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator.register_node_registry(node_registry).await;

        let service = new_service(service_locator, "test-node".to_string());
        let result = service
            .connect_to_nodes_impl(vec!["unknown-node-id".to_string()], 5)
            .await
            .unwrap();

        assert!(result.connected.is_empty());
        assert_eq!(
            result.failed.get("unknown-node-id"),
            Some(&"node_id not in registry".to_string())
        );
    }

    #[tokio::test]
    async fn test_connect_to_nodes_impl_mixed_node_id_and_address() {
        use plexspaces_actor::{NodeRegistryTrait, RequestContext};

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator
            .register_node_registry(node_registry.clone())
            .await;
        register_answering_transport(&service_locator).await;

        let ctx = RequestContext::system_admin();
        let reg = NodeRegistration {
            node_id: "known-peer".to_string(),
            node_address: "http://known:8000".to_string(),
            capabilities: HashMap::new(),
            status: NodeStatus::NodeStatusReady as i32,
            last_heartbeat: None,
            actor_count: 0,
            message_count: 0,
            error_count: 0,
            registered_at: None,
            node_role: 0,
            resource_hints: None,
        };
        node_registry.register_node(&ctx, reg).await.unwrap();

        let service = new_service(service_locator, "test-node".to_string());
        // known-peer -> from registry (connected); unknown-id -> failed; address -> placeholder registration
        let result = service
            .connect_to_nodes_impl(
                vec![
                    "known-peer".to_string(),
                    "unknown-id".to_string(),
                    "192.0.2.1:8000".to_string(),
                ],
                1,
            )
            .await
            .unwrap();

        assert_eq!(
            result.connected.get("known-peer"),
            Some(&"http://known:8000".to_string())
        );
        assert_eq!(
            result.failed.get("unknown-id"),
            Some(&"node_id not in registry".to_string())
        );
        let placeholder = result
            .connected
            .iter()
            .find(|(node_id, address)| {
                node_id.starts_with(NodeServiceImpl::UNKNOWN_NODE_ID_PREFIX)
                    && *address == "http://192.0.2.1:8000"
            })
            .map(|(node_id, _)| node_id.clone());
        assert!(
            placeholder.is_some(),
            "seed address should register immediately"
        );
        assert!(!result.failed.contains_key("192.0.2.1:8000"));
    }

    #[tokio::test]
    async fn test_get_node_connectivity_and_register_node_connectivity() {
        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let node_service: Arc<NodeServiceImpl> = Arc::new(new_service(
            service_locator.clone(),
            "test-node".to_string(),
        ));

        assert!(node_service.get_node_connectivity().await.is_none());

        node_service
            .register_node_connectivity(node_service.clone() as Arc<dyn NodeConnectivity>)
            .await;
        let conn = node_service.get_node_connectivity().await;
        assert!(conn.is_some());

        // connect_to_node_addresses on empty list should succeed
        let result = conn
            .unwrap()
            .connect_to_node_addresses(vec![])
            .await
            .unwrap();
        assert!(result.connected.is_empty());
        assert!(result.failed.is_empty());
    }

    #[tokio::test]
    async fn test_connect_to_nodes_impl_cluster_from_release_spec_unknown_node() {
        use plexspaces_proto::node::v1::NodeConfig;

        let service_locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        register_test_security_config_disable_auth(&service_locator).await;
        let node_registry = create_test_node_registry("test-node").await;
        service_locator.register_node_registry(node_registry).await;
        register_answering_transport(&service_locator).await;

        let release_spec = ReleaseSpec {
            version: "1.0.0".to_string(),
            name: "test".to_string(),
            node: Some(NodeConfig {
                id: "test-node".to_string(),
                listen_addr: "0.0.0.0:8090".to_string(),
                cluster_seed_nodes: vec![],
                cluster_name: "my-cluster".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let service = new_service_with_spec(
            service_locator,
            "test-node".to_string(),
            release_spec,
        );

        let result = service
            .connect_to_nodes_impl(vec!["192.0.2.2:8000".to_string()], 1)
            .await
            .unwrap();
        let (_, address) = result.connected.iter().next().unwrap();
        assert_eq!(address, "http://192.0.2.2:8000");
        assert!(result.failed.is_empty());
    }
