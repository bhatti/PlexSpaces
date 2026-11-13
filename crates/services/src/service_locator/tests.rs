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

//! Tests of service registration and retrieval, concurrent access and initialization.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_actor::Service;
use plexspaces_actor::{
    OutboundHttpClient, OutboundHttpClientError, OutboundHttpRequest, OutboundHttpResponse,
};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::ServiceLocatorImpl;

    struct MockService {
        value: u32,
    }

    impl Service for MockService {
        fn service_name(&self) -> String {
            "MockService".to_string()
        }
    }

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

        fn link_allows_tenant(&self, _link_name: &str, _tenant_id: &str) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn test_register_and_get_service() {
        let locator = ServiceLocatorImpl::new();
        let service = Arc::new(MockService { value: 42 });

        locator.register_service(service.clone()).await;

        // Use get_service_by_name since register_service uses service_name() not type_name()
        let retrieved: Arc<MockService> = locator.get_service_by_name("MockService").await.unwrap();
        assert_eq!(retrieved.value, 42);
    }

    #[tokio::test]
    async fn test_get_service_not_registered() {
        let locator = ServiceLocatorImpl::new();
        let retrieved: Option<Arc<MockService>> = locator.get_service_by_name("MockService").await;
        assert!(retrieved.is_none());
    }

    #[tokio::test]
    async fn test_service_type_safety() {
        let locator = ServiceLocatorImpl::new();

        struct ServiceA;
        impl Service for ServiceA {
            fn service_name(&self) -> String {
                "ServiceA".to_string()
            }
        }

        struct ServiceB;
        impl Service for ServiceB {
            fn service_name(&self) -> String {
                "ServiceB".to_string()
            }
        }

        locator.register_service(Arc::new(ServiceA)).await;
        locator.register_service(Arc::new(ServiceB)).await;

        let a: Option<Arc<ServiceA>> = locator.get_service_by_name("ServiceA").await;
        let b: Option<Arc<ServiceB>> = locator.get_service_by_name("ServiceB").await;

        assert!(a.is_some());
        assert!(b.is_some());
    }

    #[tokio::test]
    async fn test_multiple_services() {
        let locator = ServiceLocatorImpl::new();

        let _service_a = Arc::new(MockService { value: 10 });
        let _service_b = Arc::new(MockService { value: 20 });

        // Register different service types
        struct ServiceA;
        impl Service for ServiceA {
            fn service_name(&self) -> String {
                "ServiceA".to_string()
            }
        }

        struct ServiceB;
        impl Service for ServiceB {
            fn service_name(&self) -> String {
                "ServiceB".to_string()
            }
        }

        let service_a_impl = Arc::new(ServiceA);
        let service_b_impl = Arc::new(ServiceB);

        locator.register_service(service_a_impl.clone()).await;
        locator.register_service(service_b_impl.clone()).await;

        let retrieved_a: Arc<ServiceA> = locator.get_service_by_name("ServiceA").await.unwrap();
        let retrieved_b: Arc<ServiceB> = locator.get_service_by_name("ServiceB").await.unwrap();

        assert_eq!(Arc::as_ptr(&retrieved_a), Arc::as_ptr(&service_a_impl));
        assert_eq!(Arc::as_ptr(&retrieved_b), Arc::as_ptr(&service_b_impl));
    }

    #[tokio::test]
    async fn test_service_overwrite() {
        let locator = ServiceLocatorImpl::new();

        let service1 = Arc::new(MockService { value: 1 });
        let service2 = Arc::new(MockService { value: 2 });

        locator.register_service(service1.clone()).await;
        locator.register_service(service2.clone()).await; // Overwrites service1

        let retrieved: Arc<MockService> = locator.get_service_by_name("MockService").await.unwrap();
        assert_eq!(retrieved.value, 2);
    }

    #[tokio::test]
    async fn test_concurrent_service_access() {
        let locator = Arc::new(ServiceLocatorImpl::new());
        let service = Arc::new(MockService { value: 100 });

        locator.register_service(service.clone()).await;

        // Spawn multiple tasks that concurrently access the service
        let mut handles = vec![];
        for _ in 0..10 {
            let locator_clone = locator.clone();
            let handle = tokio::spawn(async move {
                let retrieved: Option<Arc<MockService>> =
                    locator_clone.get_service_by_name("MockService").await;
                retrieved.map(|s| s.value)
            });
            handles.push(handle);
        }

        // All tasks should successfully retrieve the service
        for handle in handles {
            let value = handle.await.unwrap();
            assert_eq!(value, Some(100));
        }
    }

    #[tokio::test]
    async fn test_concurrent_outbound_http_client_access() {
        let locator = Arc::new(ServiceLocatorImpl::new());
        let client = Arc::new(CountingOutboundHttpClient {
            calls: AtomicUsize::new(0),
        });
        locator
            .register_outbound_http_client(client.clone() as Arc<dyn OutboundHttpClient>)
            .await;

        let mut handles = Vec::new();
        for _ in 0..16 {
            let locator_clone = locator.clone();
            handles.push(tokio::spawn(async move {
                let client = locator_clone
                    .get_outbound_http_client()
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
        let service = Arc::new(MockService { value: 99 });

        locator.register_service(service.clone()).await;
        let retrieved: Arc<MockService> = locator.get_service_by_name("MockService").await.unwrap();
        assert_eq!(retrieved.value, 99);
    }

    #[tokio::test]
    async fn test_resolve_application_service_target_normalizes_direct_loopback_address() {
        let locator = ServiceLocatorImpl::new();

        let (connection_key, node_address) = locator
            .resolve_application_service_target("http://0.0.0.0:8093")
            .await
            .expect("direct address should resolve without registry lookup");

        assert_eq!(connection_key, "http://localhost:8093");
        assert_eq!(node_address, "http://localhost:8093");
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
        assert!(locator.get_object_registry().await.is_some());
        assert!(locator.get_keyvalue_store().await.is_some());

        assert!(
            test_db.path().exists(),
            "shared sqlite DB should exist after initialization"
        );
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
