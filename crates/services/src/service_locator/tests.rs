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

//! Tests of typed service registration and retrieval, concurrent access and initialization.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_actor::{NodeRegistryTrait, RequestContext, RequestContextExt as _};
use plexspaces_proto::node::v1::{NodeCapacity, NodeRegistration};
use plexspaces_actor::{
    OutboundHttpClient, OutboundHttpClientError, OutboundHttpRequest, OutboundHttpResponse,
};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::ServiceLocatorImpl;

    struct CountingOutboundHttpClient {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl OutboundHttpClient for CountingOutboundHttpClient {
        async fn execute(
            &self,
            _link_name: &str,
            _request: OutboundHttpRequest,
        ) -> Result<OutboundHttpResponse, OutboundHttpClientError> {
            let call_number = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(OutboundHttpResponse {
                status: 200,
                headers: vec![],
                body: format!("call-{call_number}").into_bytes(),
                request_id: ulid::Ulid::new().to_string(),
            })
        }

        async fn link_allows_tenant(&self, _link_name: &str, _tenant_id: &str) -> bool {
            true
        }
    }

    async fn test_actor_registry() -> Arc<plexspaces_actor::ActorRegistry> {
        Arc::new(plexspaces_actor::ActorRegistry::new(
            "test-node".to_string(),
            plexspaces_actor::in_memory_object_registry().await,
            Arc::new(plexspaces_actor::NoMetricScopes),
        ))
    }

    #[tokio::test]
    async fn test_register_and_get_actor_registry() {
        let locator = ServiceLocatorImpl::new();
        let registry = test_actor_registry().await;

        locator.register_actor_registry(registry.clone()).await;

        let retrieved = locator.actor_registry().await.unwrap();
        assert_eq!(Arc::as_ptr(&retrieved), Arc::as_ptr(&registry));
    }

    #[tokio::test]
    async fn test_actor_registry_not_registered() {
        let locator = ServiceLocatorImpl::new();
        assert!(locator.actor_registry().await.is_none());
        assert!(locator.virtual_actor_manager().await.is_none());
        assert!(locator.facet_manager().await.is_none());
        assert!(locator.facet_registry().await.is_none());
    }

    #[tokio::test]
    async fn test_actor_registry_overwrite() {
        let locator = ServiceLocatorImpl::new();
        let first = test_actor_registry().await;
        let second = test_actor_registry().await;

        locator.register_actor_registry(first).await;
        locator.register_actor_registry(second.clone()).await;

        let retrieved = locator.actor_registry().await.unwrap();
        assert_eq!(Arc::as_ptr(&retrieved), Arc::as_ptr(&second));
    }

    #[tokio::test]
    async fn test_concurrent_actor_registry_access() {
        let locator = Arc::new(ServiceLocatorImpl::new());
        let registry = test_actor_registry().await;
        locator.register_actor_registry(registry.clone()).await;

        let mut handles = vec![];
        for _ in 0..10 {
            let locator_clone = locator.clone();
            handles.push(tokio::spawn(async move {
                locator_clone.actor_registry().await.map(|r| Arc::as_ptr(&r) as usize)
            }));
        }

        for handle in handles {
            assert_eq!(handle.await.unwrap(), Some(Arc::as_ptr(&registry) as usize));
        }
    }

    #[tokio::test]
    async fn the_forwarding_client_follows_the_locators_current_client() {
        let locator = Arc::new(ServiceLocatorImpl::new());
        let (clients, _) = clients_with_nodes(Vec::new()).await;
        let clients = Arc::new(clients);
        locator.register_clients_manager(clients.clone()).await;
        let forwarding = plexspaces_actor::LocatorOutboundHttpClient::new(locator.clone());
        let request = || OutboundHttpRequest { method: "GET".into(), ..Default::default() };

        // No client registered: every link is unknown and no tenant may use it.
        let error = forwarding.execute("billing", request()).await.unwrap_err();
        assert!(matches!(error, OutboundHttpClientError::UnknownLink(link) if link == "billing"));
        assert!(!forwarding.link_allows_tenant("billing", "acme").await);

        // A client registered after the forwarding client was built is used at once.
        let client = Arc::new(CountingOutboundHttpClient { calls: AtomicUsize::new(0) });
        clients.register_outbound_http_client(client.clone() as Arc<dyn OutboundHttpClient>).await;
        assert_eq!(forwarding.execute("billing", request()).await.unwrap().body, b"call-1");
        assert!(forwarding.link_allows_tenant("billing", "acme").await);

        // The check and the send use the client current at that call: a replacement that
        // restricts the link refuses the tenant before anything is sent.
        struct Restricted;
        #[async_trait]
        impl OutboundHttpClient for Restricted {
            async fn execute(
                &self,
                _link: &str,
                _request: OutboundHttpRequest,
            ) -> Result<OutboundHttpResponse, OutboundHttpClientError> {
                panic!("a refused tenant must not reach execute");
            }
            async fn link_allows_tenant(&self, _link: &str, _tenant: &str) -> bool {
                false
            }
        }
        let allowed = forwarding.execute_for_tenant("billing", "acme", request()).await;
        assert_eq!(allowed.unwrap().body, b"call-2");
        clients.register_outbound_http_client(Arc::new(Restricted)).await;
        let refused = forwarding.execute_for_tenant("billing", "acme", request()).await;
        assert!(
            matches!(refused, Err(OutboundHttpClientError::TenantNotAllowed { .. })),
            "{refused:?}"
        );

        // A removed client (last link deleted) is not kept.
        clients.unregister_outbound_http_client().await;
        let error = forwarding.execute("billing", request()).await.unwrap_err();
        assert!(matches!(error, OutboundHttpClientError::UnknownLink(_)), "{error:?}");
    }

    #[tokio::test]
    async fn test_concurrent_outbound_http_client_access() {
        let (clients, _) = clients_with_nodes(Vec::new()).await;
        let clients = Arc::new(clients);
        let client = Arc::new(CountingOutboundHttpClient {
            calls: AtomicUsize::new(0),
        });
        clients
            .register_outbound_http_client(client.clone() as Arc<dyn OutboundHttpClient>)
            .await;

        let mut handles = Vec::new();
        for _ in 0..16 {
            let clients_clone = clients.clone();
            handles.push(tokio::spawn(async move {
                let client = clients_clone
                    .outbound_http_client()
                    .await
                    .expect("outbound client should be registered");
                let response = client
                    .execute(
                        "weather-api",
                        OutboundHttpRequest {
                            method: "GET".to_string(),
                            path_and_query: "/forecast".to_string(),
                            headers: vec![],
                            body: vec![],
                            request_id: ulid::Ulid::new().to_string(),
                        },
                    )
                    .await
                    .expect("request should succeed");
                assert_eq!(response.status, 200);
                String::from_utf8(response.body).expect("response body should be utf8")
            }));
        }

        let mut bodies = Vec::new();
        for handle in handles {
            bodies.push(handle.await.expect("task should complete"));
        }

        bodies.sort();
        bodies.dedup();

        assert_eq!(bodies.len(), 16);
        assert_eq!(client.calls.load(Ordering::SeqCst), 16);
    }

    #[tokio::test]
    async fn test_default_impl() {
        let locator = ServiceLocatorImpl::default();
        assert!(locator.actor_registry().await.is_none());
    }

    #[tokio::test]
    async fn test_resolve_application_service_target_normalizes_direct_loopback_address() {
        let (clients, _) = clients_with_nodes(Vec::new()).await;
        let system = RequestContext::system_admin();

        let (connection_key, node_address) = clients
            .resolve_application_service_target(&system, "http://0.0.0.0:8093")
            .await
            .expect("direct address should resolve without registry lookup");

        assert_eq!(connection_key, "http://localhost:8093");
        assert_eq!(node_address, "http://localhost:8093");
    }

    /// A node registry with fixed rows; it counts the listings it serves.
    struct StubNodeRegistry {
        nodes: Vec<NodeRegistration>,
        listings: AtomicUsize,
    }

    type Failure = Box<dyn std::error::Error + Send + Sync>;

    #[async_trait]
    impl NodeRegistryTrait for StubNodeRegistry {
        async fn lookup_node(
            &self,
            _: &RequestContext,
            target: &str,
        ) -> Result<Option<NodeRegistration>, Failure> {
            Ok(self
                .nodes
                .iter()
                .find(|node| {
                    node.node_id == target
                        || plexspaces_common::node_addresses_equivalent(&node.node_address, target)
                })
                .cloned())
        }
        async fn register_node(&self, _: &RequestContext, _: NodeRegistration) -> Result<(), Failure> {
            Ok(())
        }
        async fn unregister_node(&self, _: &RequestContext, _: &str) -> Result<(), Failure> {
            Ok(())
        }
        async fn list_nodes(
            &self,
            _: &RequestContext,
            _: Option<&str>,
            _: u32,
            _: &str,
        ) -> Result<(Vec<NodeRegistration>, String), Failure> {
            self.listings.fetch_add(1, Ordering::SeqCst);
            Ok((self.nodes.clone(), String::new()))
        }
        async fn send_heartbeat(
            &self,
            _: &RequestContext,
            _: &str,
            _: Option<NodeCapacity>,
        ) -> Result<(), Failure> {
            Ok(())
        }
        async fn kickoff_seed_reconcile_ping(&self, _: String, _: String) -> Result<(), Failure> {
            Ok(())
        }
        fn start_gossip_protocol(&self) {}
        async fn stop_gossip_protocol(&self) {}
        fn is_gossip_running(&self) -> bool {
            false
        }
        async fn cache_stats(&self) -> (usize, usize, std::time::Duration) {
            (0, 0, std::time::Duration::ZERO)
        }
    }

    fn node_row(node_id: &str, address: &str) -> NodeRegistration {
        NodeRegistration {
            node_id: node_id.to_string(),
            node_address: address.to_string(),
            ..Default::default()
        }
    }

    fn clients_over(
        objects: Arc<dyn plexspaces_actor::ObjectRegistry>,
        nodes: Arc<dyn NodeRegistryTrait>,
    ) -> plexspaces_actor::ClientsManager {
        plexspaces_actor::ClientsManager::new(
            objects,
            nodes,
            Arc::new(plexspaces_actor::GrpcConnectionManager::new(None)),
        )
    }

    async fn clients_with_nodes(
        nodes: Vec<NodeRegistration>,
    ) -> (plexspaces_actor::ClientsManager, Arc<StubNodeRegistry>) {
        let registry = Arc::new(StubNodeRegistry { nodes, listings: AtomicUsize::new(0) });
        let clients = clients_over(
            plexspaces_actor::in_memory_object_registry().await,
            registry.clone(),
        );
        (clients, registry)
    }

    fn tenant() -> RequestContext {
        use plexspaces_actor::RequestContextExt as _;
        RequestContext::new_without_auth("acme".to_string(), "ns".to_string())
    }

    struct NoopHttpClient;

    #[async_trait::async_trait]
    impl plexspaces_actor::OutboundHttpClient for NoopHttpClient {
        async fn execute(
            &self,
            _link_name: &str,
            request: plexspaces_actor::OutboundHttpRequest,
        ) -> Result<
            plexspaces_actor::OutboundHttpResponse,
            plexspaces_actor::OutboundHttpClientError,
        > {
            Ok(plexspaces_actor::OutboundHttpResponse {
                request_id: request.request_id,
                status: 200,
                headers: vec![],
                body: vec![],
            })
        }

        async fn link_allows_tenant(&self, _link_name: &str, _tenant_id: &str) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn the_http_client_is_replaced_and_removed_on_the_manager() {
        let (clients, _) = clients_with_nodes(vec![]).await;
        assert!(clients.outbound_http_client().await.is_none());

        let first: Arc<dyn plexspaces_actor::OutboundHttpClient> = Arc::new(NoopHttpClient);
        clients.register_outbound_http_client(first.clone()).await;
        assert!(Arc::ptr_eq(&clients.outbound_http_client().await.unwrap(), &first));

        let second: Arc<dyn plexspaces_actor::OutboundHttpClient> = Arc::new(NoopHttpClient);
        clients.register_outbound_http_client(second.clone()).await;
        assert!(Arc::ptr_eq(&clients.outbound_http_client().await.unwrap(), &second));

        clients.unregister_outbound_http_client().await;
        assert!(clients.outbound_http_client().await.is_none());
    }

    #[tokio::test]
    async fn the_transport_clients_are_those_registered() {
        let (clients, _) = clients_with_nodes(vec![]).await;
        assert!(clients.actor_transport_client().await.is_none());
        assert!(clients.node_transport_client().await.is_none());

        let (actor, node) = clients.grpc_transport_clients();
        let actor: Arc<dyn plexspaces_service_traits::ActorTransportClient> = actor;
        let node: Arc<dyn plexspaces_service_traits::NodeTransportClient> = node;
        clients.register_actor_transport_client(actor.clone()).await;
        clients.register_node_transport_client(node.clone()).await;

        assert!(Arc::ptr_eq(&clients.actor_transport_client().await.unwrap(), &actor));
        assert!(Arc::ptr_eq(&clients.node_transport_client().await.unwrap(), &node));
    }

    #[tokio::test]
    async fn an_actor_service_channel_to_an_unregistered_node_is_an_error() {
        let (clients, _) = clients_with_nodes(vec![]).await;
        let Err(error) = clients.actor_service_client("unknown-node").await else { panic!("a channel to an unregistered node") };
        assert!(error.to_string().contains("Node not found: unknown-node"), "{error}");
    }

    #[tokio::test]
    async fn an_application_service_channel_to_an_unregistered_node_is_an_error_for_a_tenant() {
        let (clients, _) = clients_with_nodes(vec![]).await;
        let Err(error) = clients.application_service_client(&tenant(), "unknown-node").await else { panic!("a channel to an unregistered node") };
        assert_eq!(error.to_string(), "Node not found: unknown-node");
    }

    #[tokio::test]
    async fn a_tenant_target_must_be_a_registered_full_node() {
        let (clients, registry) = clients_with_nodes(vec![
            node_row("node-1", "10.0.0.1:9000"),
            node_row("thin:acme:c1", "ws://thin:acme:c1"),
        ])
        .await;

        let by_id = clients.resolve_application_service_target(&tenant(), "node-1").await;
        assert_eq!(by_id.unwrap(), ("node-1".to_string(), "http://10.0.0.1:9000".to_string()));
        let by_address =
            clients.resolve_application_service_target(&tenant(), "10.0.0.1:9000").await;
        assert_eq!(by_address.unwrap().0, "node-1", "a registered address names its node");

        for refused in ["169.254.169.254:80", "http://10.9.9.9:8091", "missing", "thin:acme:c1"] {
            let error = clients
                .resolve_application_service_target(&tenant(), refused)
                .await
                .expect_err(refused);
            assert!(error.to_string().contains("Node not found"), "{refused}: {error}");
        }
        assert_eq!(registry.listings.load(Ordering::SeqCst), 0, "no cluster listing for a tenant");
    }

    #[tokio::test]
    async fn the_system_scope_lists_only_for_an_address_form_miss() {
        let (clients, registry) = clients_with_nodes(Vec::new()).await;
        let system = RequestContext::system_admin();

        let error = clients
            .resolve_application_service_target(&system, "missing")
            .await
            .expect_err("a plain name that is not registered");
        assert!(error.to_string().contains("Node not found"));
        assert_eq!(registry.listings.load(Ordering::SeqCst), 0, "a plain-name miss costs no listing");

        clients
            .resolve_application_service_target(&system, "localhost")
            .await
            .expect_err("nothing registered");
        assert_eq!(registry.listings.load(Ordering::SeqCst), 1, "an address-form miss lists once");
    }

    #[tokio::test]
    async fn the_system_scope_never_dials_a_thin_id() {
        let (clients, _) = clients_with_nodes(vec![
            node_row("thin:acme:c1", "ws://thin:acme:c1"),
            node_row("node-1", "10.0.0.1:9000"),
        ])
        .await;
        let system = RequestContext::system_admin();

        let error = clients
            .resolve_application_service_target(&system, "thin:acme:c1")
            .await
            .expect_err("a thin id is not a dialable target");
        assert!(error.to_string().contains("Node not found"), "{error}");
        let full = clients.resolve_application_service_target(&system, "node-1").await;
        assert_eq!(full.unwrap().0, "node-1");
    }

    /// A NODE row of the object registry owned by `tenant` (the system tenant when empty).
    async fn register_object_node_row(
        registry: &dyn plexspaces_actor::ObjectRegistry,
        tenant: &str,
        node_id: &str,
        grpc_address: &str,
    ) {
        use plexspaces_actor::RequestContextExt as _;
        use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
        let scope = if tenant.is_empty() {
            RequestContext::system_admin()
        } else {
            RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
        };
        registry
            .register(
                &scope,
                ObjectRegistration {
                    object_type: ObjectType::ObjectTypeNode as i32,
                    object_id: node_id.to_string(),
                    object_name: node_id.to_string(),
                    node_id: node_id.to_string(),
                    grpc_address: grpc_address.to_string(),
                    tenant_id: tenant.to_string(),
                    namespace: if tenant.is_empty() { String::new() } else { "ns".to_string() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_system_scope_never_dials_the_address_of_a_tenants_node_row() {
        // The real registries refuse to store a tenant's NODE row, so a stub holds one.
        let (_, nodes) = clients_with_nodes(Vec::new()).await;
        let clients = clients_over(
            std::sync::Arc::new(plexspaces_test_utils::object_registry_stub::TenantNodeRowRegistry),
            nodes,
        );
        let system = RequestContext::system_admin();

        let refused = clients.resolve_application_service_target(&system, "victim").await;

        let error = refused.unwrap_err().to_string();
        assert!(error.contains("Node not found"), "{error}");
        assert!(!error.contains(plexspaces_test_utils::object_registry_stub::TENANT_NODE_ROW_ADDRESS), "{error}");
    }

    #[tokio::test]
    async fn the_system_scope_dials_the_address_of_a_system_node_row() {
        let (_, nodes) = clients_with_nodes(Vec::new()).await;
        let objects = plexspaces_actor::in_memory_object_registry().await;
        register_object_node_row(objects.as_ref(), "", "real-node", "http://10.0.0.5:9000").await;
        let clients = clients_over(objects, nodes);
        let system = RequestContext::system_admin();

        let real = clients.resolve_application_service_target(&system, "real-node").await;

        assert_eq!(real.unwrap(), ("real-node".to_string(), "http://10.0.0.5:9000".to_string()));
    }

    #[tokio::test]
    async fn test_initialize_services_registers_effective_runtime_config_without_release_runtime() {
        use plexspaces_actor::ServiceLocator as _;
        use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec, RuntimeConfig};
        use plexspaces_proto::storage::v1::SharedDbConfig;
        use plexspaces_test_utils::test_db::TestDb;

        let test_db = TestDb::new();
        let locator = Arc::new(ServiceLocatorImpl::new());
        let release = ReleaseSpec {
            node: Some(NodeConfig {
                id: "runtime-config-test".to_string(),
                listen_addr: "127.0.0.1:0".to_string(),
                grpc_connection_pool_size: 2,
                max_connections: 100,
                heartbeat_interval_ms: 5000,
                clustering_enabled: true,
                ..Default::default()
            }),
            runtime: Some(RuntimeConfig {
                db: Some(SharedDbConfig {
                    connection_string: test_db.url(),
                    auto_migrate: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        locator.initialize_services(Some(release)).await;

        let runtime = locator
            .get_runtime_config()
            .await
            .expect("runtime config should be registered");
        let shared_db = runtime
            .db
            .expect("effective runtime config should include shared db");

        assert_eq!(shared_db.connection_string, test_db.url());
        assert!(locator.actor_registry().await.is_some());
        assert!(locator.get_lock_manager().await.is_some());
        assert!(locator.get_journal_storage().await.is_some());
        assert!(locator.get_scoped_purge().await.is_some());
        assert!(locator.get_object_registry().await.is_some());
        assert!(locator.get_keyvalue_store().await.is_some());

        assert!(
            test_db.path().exists(),
            "shared sqlite DB should exist after initialization"
        );
    }

    #[tokio::test]
    async fn runtime_pools_register_the_pool_service_over_the_nodes_actor_factory() {
        use plexspaces_actor::ServiceLocator as _;
        use plexspaces_common::RequestContextExt;
        use plexspaces_proto::node::v1::{NodeConfig, PoolTemplate, ReleaseSpec, RuntimeConfig};
        use plexspaces_proto::pool::v1::{ActorConfig, PoolConfig};
        use plexspaces_proto::storage::v1::SharedDbConfig;
        use plexspaces_service_traits::PoolServiceError;
        use plexspaces_test_utils::test_db::TestDb;

        let test_db = TestDb::new();
        let locator = Arc::new(ServiceLocatorImpl::new());
        let release = ReleaseSpec {
            node: Some(NodeConfig {
                id: "pool-wiring-test".to_string(),
                listen_addr: "127.0.0.1:0".to_string(),
                grpc_connection_pool_size: 2,
                max_connections: 100,
                heartbeat_interval_ms: 5000,
                clustering_enabled: true,
                ..Default::default()
            }),
            runtime: Some(RuntimeConfig {
                db: Some(SharedDbConfig {
                    connection_string: test_db.url(),
                    auto_migrate: true,
                    ..Default::default()
                }),
                pools: vec![PoolTemplate {
                    pool: Some(PoolConfig {
                        name: "workers".to_string(),
                        min_size: 1,
                        max_size: 2,
                        initial_size: 1,
                        actor_config: Some(ActorConfig {
                            actor_type: "NoSuchBehavior".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        locator.initialize_services(Some(release)).await;

        let pools = locator.get_elastic_pool_service().await.expect("pool service registered");
        let ctx = plexspaces_common::RequestContext::new_without_auth("acme".into(), "prod".into());
        let wait = std::time::Duration::from_secs(1);

        // A name without a template is unknown.
        let err = pools.checkout(&ctx, "other", wait).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::PoolNotFound(_)), "{err:?}");
        // A template creates the scope's pool through the node's real actor factory, which
        // refuses a behavior class nobody registered: the pool is not a placeholder.
        let err = pools.checkout(&ctx, "workers", wait).await.unwrap_err();
        assert!(matches!(&err, PoolServiceError::ActorError(m) if m.contains("NoSuchBehavior")), "{err:?}");
    }

    #[tokio::test]
    async fn test_tuplespace_provider_config_selects_persistent_factory() {
        use plexspaces_actor::ServiceLocator as _;
        use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec, RuntimeConfig};
        use plexspaces_proto::storage::v1::{SharedDbConfig, StorageProvider, StorageProviderConfig};
        use plexspaces_tuplespace::{Pattern, PatternField, Tuple, TupleField};

        use plexspaces_test_utils::test_db::TestDb;

        let test_db = TestDb::new();
        let release = || ReleaseSpec {
            node: Some(NodeConfig {
                id: "tuplespace-provider-test".to_string(),
                listen_addr: "127.0.0.1:0".to_string(),
                grpc_connection_pool_size: 2,
                max_connections: 100,
                heartbeat_interval_ms: 5000,
                clustering_enabled: true,
                ..Default::default()
            }),
            runtime: Some(RuntimeConfig {
                db: Some(SharedDbConfig {
                    connection_string: test_db.url(),
                    auto_migrate: true,
                    ..Default::default()
                }),
                tuplespace_provider: Some(StorageProviderConfig {
                    provider: StorageProvider::StorageProviderSqlite as i32,
                    config: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let any = || Pattern::new(vec![PatternField::Wildcard]);

        let first = Arc::new(ServiceLocatorImpl::new());
        first.initialize_services(Some(release())).await;
        first
            .get_tuplespace_factory()
            .await
            .expect("factory registered")
            .space("tenant-a", "ns")
            .write(Tuple::new(vec![TupleField::from(1_i64)]))
            .await
            .unwrap();

        let second = Arc::new(ServiceLocatorImpl::new());
        second.initialize_services(Some(release())).await;
        let factory = second.get_tuplespace_factory().await.unwrap();
        assert_eq!(factory.space("tenant-a", "ns").count(any()).await.unwrap(), 1);
        assert_eq!(factory.space("tenant-b", "ns").count(any()).await.unwrap(), 0);
    }

    fn security(disable_auth: bool) -> plexspaces_proto::node::v1::SecurityConfig {
        plexspaces_proto::node::v1::SecurityConfig {
            disable_auth,
            ..Default::default()
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_invalid_security_config_is_fatal_at_registration() {
        let mut env = plexspaces_test_utils::env::EnvGuard::new();
        for name in [
            "PLEXSPACES_JWT_SECRET",
            "PLEXSPACES_JWT_PRIVATE_KEY",
            "PLEXSPACES_JWT_PRIVATE_KEY_FILE",
            "PLEXSPACES_DISABLE_AUTH",
        ] {
            env.unset(name);
        }
        let config = plexspaces_proto::node::v1::SecurityConfig {
            jwt: Some(plexspaces_proto::security::v1::JwtConfig {
                enable_jwt: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let locator = ServiceLocatorImpl::new();
        // A spawned task contains the panic that stands in for the process exit.
        let joined = tokio::spawn(async move { locator.register_security_config(config).await })
            .await
            .unwrap_err();
        let panic = joined.into_panic();
        let text = panic.downcast_ref::<String>().expect("formatted panic message");
        assert!(text.contains("Security configuration validation failed"), "{text}");
    }

    #[tokio::test]
    async fn registering_security_keeps_the_other_runtime_settings() {
        let locator = ServiceLocatorImpl::new();
        locator
            .register_runtime_config(plexspaces_proto::node::v1::RuntimeConfig {
                wasm_apps_directory: "/apps".to_string(),
                ..Default::default()
            })
            .await;
        locator.register_security_config(security(true)).await;

        let runtime = locator.get_runtime_config().await.unwrap();
        assert_eq!(runtime.wasm_apps_directory, "/apps");
        assert!(runtime.security.unwrap().disable_auth);
    }

    #[tokio::test]
    async fn registering_security_on_an_empty_locator_creates_a_runtime_config_holding_it() {
        let locator = ServiceLocatorImpl::new();
        locator.register_security_config(security(true)).await;

        let runtime = locator.get_runtime_config().await.unwrap();
        assert!(runtime.security.unwrap().disable_auth);
    }

    #[tokio::test]
    async fn a_later_runtime_config_replaces_the_security_registered_before_it() {
        let locator = ServiceLocatorImpl::new();
        locator.register_security_config(security(true)).await;
        locator
            .register_runtime_config(plexspaces_proto::node::v1::RuntimeConfig::default())
            .await;

        assert!(locator.get_runtime_config().await.unwrap().security.is_none());
        assert!(!locator.is_auth_disabled().await, "no security section: authentication stays on");
    }

    #[tokio::test]
    async fn the_frozen_auth_switch_cannot_be_flipped_by_later_security_config_changes() {
        // A node that started with authentication on keeps it on, whatever is registered later
        // and whatever other tests do to PLEXSPACES_DISABLE_AUTH meanwhile (the frozen value
        // is never re-read from the environment).
        let locator = ServiceLocatorImpl::new();
        locator.freeze_auth_disabled(false).unwrap();
        locator.register_security_config(security(true)).await;
        assert!(!locator.is_auth_disabled().await);
    }

    #[tokio::test]
    async fn the_auth_switch_is_read_live_only_until_it_is_frozen() {
        let locator = ServiceLocatorImpl::new();
        locator.register_security_config(security(true)).await;
        assert!(locator.is_auth_disabled().await, "unfrozen: follows the config");
        locator.freeze_auth_disabled(true).unwrap();
        assert!(locator.is_auth_disabled().await);
    }

    #[test]
    fn freezing_the_auth_switch_twice_succeeds_only_for_the_same_value() {
        let locator = ServiceLocatorImpl::new();
        locator.freeze_auth_disabled(false).unwrap();
        assert!(locator.freeze_auth_disabled(false).is_ok());
        assert_eq!(locator.freeze_auth_disabled(true), Err(false));
    }

    #[tokio::test]
    async fn clones_of_the_locator_share_the_frozen_switch() {
        let locator = ServiceLocatorImpl::new();
        let clone = locator.clone();
        locator.freeze_auth_disabled(true).unwrap();
        assert!(clone.is_auth_disabled().await);
    }

#[tokio::test]
async fn a_scoped_purge_can_be_registered_without_a_journal() {
    use plexspaces_test_utils::purge_failures::PurgeFailingJournal;
    let locator = ServiceLocatorImpl::new();
    assert!(locator.get_scoped_purge().await.is_none());
    locator.register_scoped_purge(Arc::new(PurgeFailingJournal)).await;
    assert!(locator.get_scoped_purge().await.is_some());
    assert!(locator.get_journal_storage().await.is_none());
}
