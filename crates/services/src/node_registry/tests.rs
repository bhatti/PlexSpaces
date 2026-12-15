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

//! Tests of the node registry: registration and lookup, listing, SWIM integration, probe
//! reconciliation and configuration from the proto.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost_types::Timestamp;

use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
use plexspaces_actor::{NodeRegistryTrait, RequestContext, RequestContextExt};
use plexspaces_common::{
    thin_node_address, thin_node_id, Clock as _, ManualClock, SystemClock,
};
use plexspaces_proto::common::v1::Metadata as CommonMetadata;
use plexspaces_proto::node::v1::{NodeRegistration, PingResponse};
use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};

use super::config::{
    NodeRegistryRuntimeConfig, DEFAULT_ACTIVE_NODE_WINDOW, DEFAULT_CACHE_TTL_SECONDS,
    SWIM_NODE_TYPE_KEY, SWIM_NODE_TYPE_THIN,
};
use super::registry::NodeRegistry;
use super::swim::{NodeState, SwimMember};

    async fn create_test_node_registry() -> NodeRegistry {
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
                .await
                .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));
        let mut config = NodeRegistryRuntimeConfig::default();
        config.gossip_enabled = false; // Disable for unit tests
        config.use_shared_db = false;

        NodeRegistry::new(
            object_registry,
            "test-node".to_string(),
            "localhost:8000".to_string(),
            config,
            None,
            Arc::new(SystemClock),
        )
    }

    async fn create_test_node_registry_with_db() -> NodeRegistry {
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
                .await
                .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));
        let mut config = NodeRegistryRuntimeConfig::default();
        config.gossip_enabled = false;
        config.use_shared_db = true;
        config.db_max_attempts = 3; // Fewer retries for tests
        config.db_backoff_base = Duration::from_millis(10);
        config.db_backoff_cap = Duration::from_millis(100);

        NodeRegistry::new(
            object_registry,
            "test-node".to_string(),
            "localhost:8000".to_string(),
            config,
            None,
            Arc::new(SystemClock),
        )
    }

    /// A registry whose object registry and node registry both read `clock`.
    async fn create_test_node_registry_with_clock(clock: &Arc<ManualClock>) -> NodeRegistry {
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", clock.clone())
                .await
                .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));
        let mut config = NodeRegistryRuntimeConfig::default();
        config.gossip_enabled = false;
        config.use_shared_db = false;
        NodeRegistry::new(
            object_registry,
            "test-node".to_string(),
            "localhost:8000".to_string(),
            config,
            None,
            clock.clone(),
        )
    }

    #[tokio::test]
    async fn heartbeats_are_stamped_from_the_injected_clock() {
        let clock = Arc::new(ManualClock::at(1_700_000_123_456));
        assert_eq!(
            NodeRegistry::now_timestamp(clock.as_ref()),
            Timestamp { seconds: 1_700_000_123, nanos: 456_000_000 }
        );

        clock.advance(Duration::from_secs(2));
        assert_eq!(NodeRegistry::now_timestamp(clock.as_ref()).seconds, 1_700_000_125);
    }

    #[tokio::test]
    async fn a_heartbeat_is_within_the_window_up_to_and_including_its_length() {
        let clock = Arc::new(ManualClock::new());
        let registry = create_test_node_registry_with_clock(&clock).await;
        let window = Duration::from_secs(60);
        let aged = |age_secs: i64| Timestamp {
            seconds: clock.now_ms() / 1000 - age_secs,
            nanos: 0,
        };

        assert!(registry.timestamp_within_age(Some(&aged(60)), window), "exactly the window");
        assert!(!registry.timestamp_within_age(Some(&aged(61)), window), "past the window");
        assert!(registry.timestamp_within_age(Some(&aged(-5)), window), "ahead of the clock");
        assert!(!registry.timestamp_within_age(None, window), "no heartbeat");

        let before = aged(59);
        assert!(registry.timestamp_within_age(Some(&before), window));
        clock.advance(Duration::from_secs(2));
        assert!(!registry.timestamp_within_age(Some(&before), window), "the clock moved on");
    }

    #[tokio::test]
    async fn test_register_and_lookup_node() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        let node_reg = NodeRegistration {
            node_id: "node-1".to_string(),
            node_address: "http://localhost:8001".to_string(),
            ..Default::default()
        };

        registry
            .register_node(&ctx, node_reg.clone())
            .await
            .unwrap();

        let result = registry.lookup_node(&ctx, "node-1").await.unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().node_id, "node-1");
    }

    #[tokio::test]
    async fn test_lookup_node_by_address_collapses_loopback_aliases() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-loopback".to_string(),
                    node_address: "http://0.0.0.0:8002".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let result = registry
            .lookup_node(&ctx, "http://localhost:8002")
            .await
            .unwrap()
            .expect("address lookup should resolve canonical loopback alias");
        assert_eq!(result.node_id, "node-loopback");
    }

    #[tokio::test]
    async fn a_seed_is_a_probe_target_and_never_a_listed_or_found_node() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);

        // The same address, written two ways and connected twice: one target.
        registry.track_seed_target("_unknown_a", "http://localhost:8117").await;
        registry.track_seed_target("_unknown_b", "localhost:8117").await;

        let targets = registry.swim.active_members().await;
        assert_eq!(targets.len(), 1, "one probe target per canonical address: {targets:?}");
        let (nodes, _) = registry.list_nodes(&ctx, None, 100, "").await.unwrap();
        assert!(nodes.is_empty(), "a seed is not a node: {nodes:?}");
        for target in ["_unknown_a", "http://localhost:8117", "localhost:8117"] {
            assert!(
                registry.lookup_node(&ctx, target).await.unwrap().is_none(),
                "a seed is not found by {target}"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_connects_of_one_seed_leave_one_probe_target() {
        let registry = create_test_node_registry().await;

        let (first, second) = tokio::join!(
            registry.swim.add_probe_target(SwimMember::new("_unknown_a".to_string(), "localhost:8119".to_string())),
            registry.swim.add_probe_target(SwimMember::new("_unknown_b".to_string(), "http://127.0.0.1:8119".to_string())),
        );

        assert!(first ^ second, "exactly one call adds the target: {first} {second}");
        assert_eq!(registry.swim.active_members().await.len(), 1);
    }

    #[tokio::test]
    async fn the_node_that_answers_a_seed_replaces_its_probe_target() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);
        registry.track_seed_target("_unknown_a", "http://localhost:8118").await;

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-real".to_string(),
                    node_address: "http://localhost:8118".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let (nodes, _) = registry.list_nodes(&ctx, None, 100, "").await.unwrap();
        assert_eq!(nodes.len(), 1, "{nodes:?}");
        assert_eq!(nodes[0].node_id, "node-real");
        assert!(registry.swim.get_member("_unknown_a").await.is_none(), "the target is gone");
    }

    #[tokio::test]
    async fn test_register_node_upserts_unknown_seed_to_concrete_node_in_local_state() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "_unknown_seed".to_string(),
                    node_address: "http://localhost:8116".to_string(),
                    capabilities: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-concrete".to_string(),
                    node_address: "http://0.0.0.0:8116".to_string(),
                    capabilities: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let by_id = registry
            .lookup_node(&ctx, "node-concrete")
            .await
            .unwrap()
            .expect("concrete node should remain registered");
        assert_eq!(by_id.node_address, "http://0.0.0.0:8116");

        assert!(
            registry
                .lookup_node(&ctx, "_unknown_seed")
                .await
                .unwrap()
                .is_none(),
            "placeholder identity should be removed once a concrete node claims the address"
        );

        let by_address = registry
            .lookup_node(&ctx, "http://localhost:8116")
            .await
            .unwrap()
            .expect("address lookup should resolve to the concrete node");
        assert_eq!(by_address.node_id, "node-concrete");

        let (nodes, _) = registry
            .list_nodes(&ctx, Some("heat"), 100, "")
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, "node-concrete");
    }

    #[test]
    fn test_cluster_label_prefers_the_reported_cluster_then_the_local_one() {
        let cases = [
            ("remote", "local", "remote"),
            ("remote", "", "remote"),
            ("", "local", "local"),
            ("", "", ""),
        ];
        for (remote, local, expected) in cases {
            assert_eq!(
                NodeRegistry::cluster_label_for(remote, local),
                expected,
                "remote={remote:?} local={local:?}"
            );
        }
    }

    #[test]
    fn test_to_node_registration_preserves_metadata_labels() {
        let registration = NodeRegistry::to_node_registration(&ObjectRegistration {
            object_id: "node-labeled".to_string(),
            grpc_address: "http://localhost:8119".to_string(),
            capabilities: vec!["cluster".to_string(), "gpu".to_string()],
            metadata: Some(CommonMetadata {
                labels: HashMap::from([
                    ("cluster".to_string(), "heat".to_string()),
                    ("rack".to_string(), "r1".to_string()),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        });

        assert_eq!(
            registration.capabilities.get("cluster"),
            Some(&"heat".to_string())
        );
        assert_eq!(
            registration.capabilities.get("rack"),
            Some(&"r1".to_string())
        );
        assert_eq!(
            registration.capabilities.get("gpu"),
            Some(&"true".to_string())
        );
    }

    #[tokio::test]
    async fn listing_all_nodes_pages_through_every_registration() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();
        for i in 0..5 {
            registry
                .register_node(
                    &ctx,
                    NodeRegistration {
                        node_id: format!("node-{}", i),
                        node_address: format!("http://localhost:800{}", i),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }

        let (first_page, token) = registry.list_nodes(&ctx, None, 2, "").await.unwrap();
        assert_eq!(first_page.len(), 2);
        assert!(!token.is_empty(), "more nodes follow the first page");

        let all = plexspaces_actor::list_all_nodes(&registry, &ctx, None).await.unwrap();
        let ids: Vec<&str> = all.iter().map(|node| node.node_id.as_str()).collect();
        assert_eq!(ids, ["node-0", "node-1", "node-2", "node-3", "node-4"]);

        let (last_page, token) = registry.list_nodes(&ctx, None, 10, "node-3").await.unwrap();
        assert_eq!(last_page.len(), 1);
        assert!(token.is_empty(), "the last page has no continuation");
    }

    #[tokio::test]
    async fn listing_all_nodes_reads_past_the_page_limit() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();
        let total = plexspaces_common::MAX_PAGE_SIZE + 1;
        for i in 0..total {
            registry
                .register_node(
                    &ctx,
                    NodeRegistration {
                        node_id: format!("node-{i:05}"),
                        node_address: format!("http://10.0.{}.{}:8000", i / 250, i % 250),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }

        let all = plexspaces_actor::list_all_nodes(&registry, &ctx, None).await.unwrap();

        assert_eq!(all.len(), total);
    }

    #[tokio::test]
    async fn test_unregister_node() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        let node_reg = NodeRegistration {
            node_id: "node-2".to_string(),
            node_address: "http://localhost:8002".to_string(),
            ..Default::default()
        };

        registry.register_node(&ctx, node_reg).await.unwrap();
        registry.unregister_node(&ctx, "node-2").await.unwrap();

        let result = registry.lookup_node(&ctx, "node-2").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn an_unregistered_node_has_left_and_is_not_probed() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();
        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-2".to_string(),
                    node_address: "http://localhost:8002".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(registry.swim().due_probe_targets().await.iter().any(|m| m.node_id == "node-2"));

        registry.unregister_node(&ctx, "node-2").await.unwrap();

        let member = registry.swim().get_member("node-2").await.unwrap();
        assert_eq!(member.state, NodeState::Left);
        assert!(registry.swim().due_probe_targets().await.is_empty());
    }

    #[test]
    fn gossip_stays_on_unless_the_config_turns_it_off() {
        let block = plexspaces_proto::node::v1::NodeRegistryConfig::default();
        assert!(NodeRegistry::config_from_proto(Some(&block)).gossip_enabled);
        let off = plexspaces_proto::node::v1::NodeRegistryConfig { gossip_enabled: Some(false), ..Default::default() };
        assert!(!NodeRegistry::config_from_proto(Some(&off)).gossip_enabled);
    }

    #[tokio::test]
    async fn registering_an_unregistered_node_again_makes_it_probe_able() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();
        let registration = NodeRegistration {
            node_id: "node-2".to_string(),
            node_address: "http://localhost:8002".to_string(),
            ..Default::default()
        };
        registry.register_node(&ctx, registration.clone()).await.unwrap();
        registry.unregister_node(&ctx, "node-2").await.unwrap();

        registry.register_node(&ctx, registration).await.unwrap();

        let member = registry.swim().get_member("node-2").await.unwrap();
        assert_eq!(member.state, NodeState::Alive);
        assert!(registry.swim().due_probe_targets().await.iter().any(|m| m.node_id == "node-2"));
    }

    #[tokio::test]
    async fn an_answer_from_another_node_than_the_probed_one_is_an_error() {
        let registry = create_test_node_registry_with_db().await;
        let ctx = RequestContext::system_admin();
        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-2".to_string(),
                    node_address: "http://localhost:8002".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let target = registry.swim.get_member("node-2").await.unwrap();

        let result = NodeRegistry::reconcile_ping_response(
            &registry.cache,
            &registry.swim,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            registry.config.cache_ttl,
            &target,
            &PingResponse {
                node_id: "node-9".to_string(),
                cluster_name: "cluster-a".to_string(),
                node_address: "http://localhost:9009".to_string(),
                request_id: ulid::Ulid::new().to_string(),
                ..Default::default()
            },
            "cluster-a",
        )
        .await;

        let message = result.unwrap_err().to_string();
        assert!(message.contains("node-9") && message.contains("node-2"), "{message}");
    }

    #[tokio::test]
    async fn test_list_nodes() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        for i in 0..3 {
            let node_reg = NodeRegistration {
                node_id: format!("node-{}", i),
                node_address: format!("http://localhost:800{}", i),
                ..Default::default()
            };
            registry.register_node(&ctx, node_reg).await.unwrap();
        }

        let (nodes, _token) = registry.list_nodes(&ctx, None, 10, "").await.unwrap();
        assert_eq!(nodes.len(), 3);
    }

    #[tokio::test]
    async fn test_heartbeat() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        let node_reg = NodeRegistration {
            node_id: "node-heartbeat".to_string(),
            node_address: "http://localhost:8099".to_string(),
            ..Default::default()
        };

        registry.register_node(&ctx, node_reg).await.unwrap();
        registry
            .send_heartbeat(&ctx, "node-heartbeat", None)
            .await
            .unwrap();

        let result = registry.lookup_node(&ctx, "node-heartbeat").await.unwrap();
        assert!(result.is_some());
    }

    #[tokio::test]
    async fn test_list_nodes_includes_recent_object_registry_entries() {
        let registry = create_test_node_registry_with_db().await;
        let ctx =
            RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);
        let timestamp = Timestamp {
            seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            nanos: 0,
        };

        registry
            .object_registry
            .register(
                &ctx,
                ObjectRegistration {
                    object_type: ObjectType::ObjectTypeNode as i32,
                    object_id: "db-node-visible".to_string(),
                    node_id: "db-node-visible".to_string(),
                    grpc_address: "http://localhost:8111".to_string(),
                    object_category: "Node".to_string(),
                    capabilities: vec!["cluster".to_string()],
                    metadata: Some(CommonMetadata {
                        labels: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                        ..Default::default()
                    }),
                    last_heartbeat: Some(timestamp.clone()),
                    updated_at: Some(timestamp),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let (nodes, _) = registry
            .list_nodes(&ctx, Some("heat"), 100, "")
            .await
            .unwrap();
        assert!(nodes.iter().any(|node| node.node_id == "db-node-visible"));
    }

    #[tokio::test]
    async fn a_tenant_scoped_node_row_is_not_in_the_node_table() {
        use plexspaces_actor::object_registry::ObjectRegistryRepository;

        let repository = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
                .await
                .unwrap(),
        );
        let mut config = NodeRegistryRuntimeConfig::default();
        config.gossip_enabled = false;
        config.use_shared_db = true;
        let registry = NodeRegistry::new(
            Arc::new(ObjectRegistryImpl::new(repository.clone())),
            "test-node".to_string(),
            "localhost:8000".to_string(),
            config,
            None,
            Arc::new(SystemClock),
        );
        let system =
            RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);
        let tenant = RequestContext::new_without_auth("tenant-a".to_string(), "heat".to_string());
        let timestamp = Timestamp {
            seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            nanos: 0,
        };
        let row = |id: &str, port: u16| ObjectRegistration {
            object_type: ObjectType::ObjectTypeNode as i32,
            object_id: id.to_string(),
            node_id: id.to_string(),
            grpc_address: format!("http://localhost:{port}"),
            object_category: "Node".to_string(),
            metadata: Some(CommonMetadata {
                labels: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                ..Default::default()
            }),
            last_heartbeat: Some(timestamp.clone()),
            updated_at: Some(timestamp.clone()),
            ..Default::default()
        };
        registry.object_registry.register(&system, row("system-node", 8121)).await.unwrap();
        // The registry refuses a tenant's node row, so the row is written below it, as one left
        // by an earlier door would be.
        let mut tenant_row = row("tenant-node", 8122);
        tenant_row.tenant_id = "tenant-a".to_string();
        tenant_row.namespace = "heat".to_string();
        repository.put(&tenant, &tenant_row).await.unwrap();

        let (nodes, _) = registry.list_nodes(&system, Some("heat"), 100, "").await.unwrap();
        assert!(nodes.iter().any(|node| node.node_id == "system-node"));
        assert!(!nodes.iter().any(|node| node.node_id == "tenant-node"));
    }

    fn system_node_row(id: &str, owner_node_id: &str) -> ObjectRegistration {
        ObjectRegistration {
            object_type: ObjectType::ObjectTypeNode as i32,
            object_id: id.to_string(),
            node_id: id.to_string(),
            grpc_address: format!("ws://{id}"),
            object_category: "Node".to_string(),
            owner_node_id: owner_node_id.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_row_with_a_thin_id_and_no_owner_is_not_adopted_by_lookup_or_sync() {
        let forged = "thin:acme:forged";
        let owned = "thin:acme:real";
        let ctx = RequestContext::system_admin();

        let registry = create_test_node_registry().await;
        let system = registry.system_registry_context(None).await;
        registry.object_registry.register(&system, system_node_row(forged, "")).await.unwrap();
        registry.object_registry.register(&system, system_node_row(owned, "full-1")).await.unwrap();
        assert!(registry.lookup_node(&ctx, forged).await.unwrap().is_none());
        assert!(registry.swim().get_member(forged).await.is_none());
        assert!(registry.lookup_node(&ctx, owned).await.unwrap().is_some(), "an owned thin row is a thin node");

        let registry = create_test_node_registry_with_db().await;
        let system = registry.system_registry_context(None).await;
        registry.object_registry.register(&system, system_node_row(forged, "")).await.unwrap();
        registry.object_registry.register(&system, system_node_row(owned, "full-1")).await.unwrap();
        registry.sync_with_db(&ctx).await.unwrap();
        assert!(registry.swim().get_member(forged).await.is_none());
        assert!(registry.swim().get_member(owned).await.is_some());
    }

    #[tokio::test]
    async fn a_thin_row_read_back_from_the_database_keeps_its_thin_role_in_swim() {
        let owned = "thin:acme:real";
        let registry = create_test_node_registry_with_db().await;
        let system = registry.system_registry_context(None).await;
        registry.object_registry.register(&system, system_node_row(owned, "full-1")).await.unwrap();

        registry.sync_with_db(&RequestContext::system_admin()).await.unwrap();

        let member = registry.swim().get_member(owned).await.expect("the owned thin row is synced");
        assert_eq!(member.metadata.get(SWIM_NODE_TYPE_KEY).map(String::as_str), Some(SWIM_NODE_TYPE_THIN));
    }

    #[tokio::test]
    async fn an_address_lookup_skips_a_full_row_with_a_thin_id_and_finds_the_genuine_row() {
        let registry = create_test_node_registry().await;
        let system = registry.system_registry_context(None).await;
        let at_address = |id: &str, owner: &str| ObjectRegistration {
            grpc_address: "127.0.0.1:9001".to_string(),
            ..system_node_row(id, owner)
        };
        registry.object_registry.register(&system, at_address("thin:acme:forged", "")).await.unwrap();
        registry.object_registry.register(&system, at_address("node-real", "")).await.unwrap();

        let found = NodeRegistry::lookup_node_in_object_registry(
            &registry.object_registry,
            &system,
            "127.0.0.1:9001",
        )
        .await
        .unwrap()
        .expect("the genuine row is found");

        assert_eq!(found.object_id, "node-real");
    }

    #[tokio::test]
    async fn test_list_nodes_excludes_stale_object_registry_entries() {
        let registry = create_test_node_registry_with_db().await;
        let ctx =
            RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);
        let stale_timestamp = Timestamp {
            seconds: (SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                - Duration::from_secs(2 * 24 * 60 * 60))
            .as_secs() as i64,
            nanos: 0,
        };

        registry
            .object_registry
            .register(
                &ctx,
                ObjectRegistration {
                    object_type: ObjectType::ObjectTypeNode as i32,
                    object_id: "db-node-stale".to_string(),
                    node_id: "db-node-stale".to_string(),
                    grpc_address: "http://localhost:8112".to_string(),
                    object_category: "Node".to_string(),
                    capabilities: vec!["cluster".to_string()],
                    metadata: Some(CommonMetadata {
                        labels: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                        ..Default::default()
                    }),
                    last_heartbeat: Some(stale_timestamp.clone()),
                    updated_at: Some(stale_timestamp),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let (nodes, _) = registry
            .list_nodes(&ctx, Some("heat"), 100, "")
            .await
            .unwrap();
        assert!(!nodes.iter().any(|node| node.node_id == "db-node-stale"));
    }

    #[tokio::test]
    async fn test_list_nodes_lists_one_node_for_a_loopback_alias_of_one_address() {
        let registry = create_test_node_registry_with_db().await;
        let ctx =
            RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);
        let timestamp = Timestamp {
            seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            nanos: 0,
        };

        for (object_id, address) in [
            (
                "db-node-alias".to_string(),
                "http://localhost:8114".to_string(),
            ),
            (
                "db-node-concrete".to_string(),
                "http://0.0.0.0:8114".to_string(),
            ),
        ] {
            registry
                .object_registry
                .register(
                    &ctx,
                    ObjectRegistration {
                        object_type: ObjectType::ObjectTypeNode as i32,
                        object_id: object_id.clone(),
                        node_id: object_id,
                        grpc_address: address,
                        object_category: "Node".to_string(),
                        capabilities: vec!["cluster".to_string()],
                        metadata: Some(CommonMetadata {
                            labels: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                            ..Default::default()
                        }),
                        last_heartbeat: Some(timestamp.clone()),
                        updated_at: Some(timestamp.clone()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }

        let (nodes, _) = registry
            .list_nodes(&ctx, Some("heat"), 100, "")
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1, "one canonical address is one node: {nodes:?}");
    }

    #[tokio::test]
    async fn test_register_node_rejects_duplicate_concrete_address() {
        let registry = create_test_node_registry_with_db().await;
        let ctx =
            RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-a".to_string(),
                    node_address: "http://localhost:8115".to_string(),
                    capabilities: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-b".to_string(),
                    node_address: "http://0.0.0.0:8115".to_string(),
                    capabilities: HashMap::from([("cluster".to_string(), "heat".to_string())]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let (nodes, _) = registry
            .list_nodes(&ctx, Some("heat"), 100, "")
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, "node-a");
    }

    #[tokio::test]
    async fn test_list_nodes_uses_object_registry_as_source_of_truth_in_shared_db_mode() {
        let registry = create_test_node_registry_with_db().await;
        let ctx =
            RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);

        let mut transient_member = SwimMember::new(
            "swim-only-node".to_string(),
            "http://localhost:8113".to_string(),
        );
        transient_member
            .metadata
            .insert("cluster".to_string(), "heat".to_string());
        registry.swim.upsert_member(transient_member).await;

        let (nodes, _) = registry
            .list_nodes(&ctx, Some("heat"), 100, "")
            .await
            .unwrap();
        assert!(!nodes.iter().any(|node| node.node_id == "swim-only-node"));
    }

    /// A registry that publishes to a real bus, plus streams of its reachability events.
    async fn registry_with_bus() -> (
        NodeRegistry,
        futures::stream::BoxStream<'static, plexspaces_proto::events::v1::NodeReachableEvent>,
        futures::stream::BoxStream<'static, plexspaces_proto::events::v1::NodeUnreachableEvent>,
    ) {
        let registry = create_test_node_registry().await;
        let bus = Arc::new(plexspaces_common::event_bus::EventBus::new(Arc::new(
            plexspaces_channel::ChannelServiceImpl::new(),
        )));
        let reachable = bus.subscribe_system().await.unwrap();
        let unreachable = bus.subscribe_system().await.unwrap();
        registry
            .swim
            .set_reachability(plexspaces_common::reachability::ReachabilitySink::spawn(bus));
        (registry, reachable, unreachable)
    }

    async fn answer_probe(registry: &NodeRegistry, node_id: &str) {
        let target = SwimMember::new(node_id.to_string(), "http://localhost:8200".to_string());
        NodeRegistry::reconcile_ping_response(
            &registry.cache,
            &registry.swim,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            registry.config.cache_ttl,
            &target,
            &PingResponse {
                node_id: node_id.to_string(),
                cluster_name: "cluster-a".to_string(),
                node_address: "http://localhost:8200".to_string(),
                request_id: ulid::Ulid::new().to_string(),
                ..Default::default()
            },
            "cluster-a",
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_probe_answer_from_an_unknown_peer_publishes_one_swim_probe_event() {
        use futures::StreamExt;
        let (registry, mut reachable, _unreachable) = registry_with_bus().await;
        answer_probe(&registry, "peer-1").await;

        let event = reachable.next().await.unwrap();
        assert_eq!(event.node_id, "peer-1");
        assert_eq!(
            event.source,
            plexspaces_proto::events::v1::NodeReachableSource::NodeReachableSourceSwimProbe as i32
        );
    }

    #[tokio::test]
    async fn repeated_probes_of_a_live_peer_publish_nothing_more() {
        use futures::StreamExt;
        let (registry, mut reachable, _unreachable) = registry_with_bus().await;
        answer_probe(&registry, "peer-a").await;
        answer_probe(&registry, "peer-a").await;
        answer_probe(&registry, "peer-b").await;

        assert_eq!(reachable.next().await.unwrap().node_id, "peer-a");
        assert_eq!(
            reachable.next().await.unwrap().node_id,
            "peer-b",
            "the second probe of peer-a published nothing"
        );
    }

    #[tokio::test]
    async fn gossip_alone_publishes_nothing() {
        use futures::StreamExt;
        let (registry, mut reachable, _unreachable) = registry_with_bus().await;
        registry.swim.process_alive("gossiped", 1, "http://localhost:8300").await;
        answer_probe(&registry, "probed").await;

        assert_eq!(
            reachable.next().await.unwrap().node_id,
            "probed",
            "learning of a node by gossip is not a reachability event"
        );
    }

    #[tokio::test]
    async fn a_death_publishes_unreachable_once_and_a_probe_after_it_publishes_reachable_again() {
        use futures::StreamExt;
        let (registry, mut reachable, mut unreachable) = registry_with_bus().await;
        answer_probe(&registry, "peer-d").await;
        registry.swim.declare_dead("peer-d").await;
        registry.swim.declare_dead("peer-d").await; // already dead: no second event
        registry.swim.declare_dead("unknown-peer").await; // unknown member: nothing
        answer_probe(&registry, "peer-d").await; // a probe answered after the death
        answer_probe(&registry, "sentinel").await;
        registry.swim.declare_dead("sentinel").await;

        assert_eq!(reachable.next().await.unwrap().node_id, "peer-d");
        assert_eq!(reachable.next().await.unwrap().node_id, "peer-d", "reachable again after death");
        assert_eq!(reachable.next().await.unwrap().node_id, "sentinel");
        assert_eq!(unreachable.next().await.unwrap().node_id, "peer-d");
        assert_eq!(
            unreachable.next().await.unwrap().node_id,
            "sentinel",
            "peer-d's repeated and unknown deaths published nothing"
        );
    }

    #[tokio::test]
    async fn test_reconcile_ping_response_replaces_unknown_node_id() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "_unknown_test".to_string(),
                    node_address: "http://localhost:8002".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target = registry.swim.get_member("_unknown_test").await.unwrap();
        NodeRegistry::reconcile_ping_response(
            &registry.cache,
            &registry.swim,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            registry.config.cache_ttl,
            &target,
            &PingResponse {
                node_id: "node-2".to_string(),
                sequence_number: 0,
                incarnation: 0,
                updates: vec![],
                cluster_name: "cluster-a".to_string(),
                node_address: "http://localhost:8122".to_string(),
                last_heartbeat: None,
                request_id: ulid::Ulid::new().to_string(),
                resources: None,
            },
            "cluster-a",
        )
        .await
        .unwrap();

        assert!(registry
            .lookup_node(&ctx, "_unknown_test")
            .await
            .unwrap()
            .is_none());
        let resolved = registry.lookup_node(&ctx, "node-2").await.unwrap().unwrap();
        // The probed address stays; the address in the response is not taken.
        assert_eq!(resolved.node_address, "http://localhost:8002");
        assert_eq!(
            resolved.capabilities.get("cluster"),
            Some(&"cluster-a".to_string())
        );
    }

    #[tokio::test]
    async fn test_reconcile_ping_response_updates_heartbeat_in_registry() {
        let registry = create_test_node_registry_with_db().await;
        let ctx =
            RequestContext::system_admin();

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "_unknown_test".to_string(),
                    node_address: "http://localhost:8004".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target = registry.swim.get_member("_unknown_test").await.unwrap();
        let heartbeat = Timestamp {
            seconds: 1_700_000_000,
            nanos: 123_000_000,
        };
        NodeRegistry::reconcile_ping_response(
            &registry.cache,
            &registry.swim,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            registry.config.cache_ttl,
            &target,
            &PingResponse {
                node_id: "node-4".to_string(),
                sequence_number: 0,
                incarnation: 0,
                updates: vec![],
                cluster_name: "cluster-a".to_string(),
                node_address: "http://localhost:8124".to_string(),
                last_heartbeat: Some(heartbeat.clone()),
                request_id: ulid::Ulid::new().to_string(),
                resources: None,
            },
            "cluster-a",
        )
        .await
        .unwrap();

        let cluster_ctx = RequestContext::new_without_auth(String::new(), "cluster-a".to_string())
            .with_admin(true);
        let resolved = registry
            .lookup_node(&cluster_ctx, "node-4")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.node_address, "http://localhost:8004");
        assert_eq!(resolved.last_heartbeat, Some(heartbeat.clone()));

        let object_registration = registry
            .object_registry
            .lookup_full(&cluster_ctx, ObjectType::ObjectTypeNode, "node-4")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(object_registration.last_heartbeat, Some(heartbeat));
    }

    #[tokio::test]
    async fn a_later_probe_answer_refreshes_the_heartbeat_and_keeps_the_registered_capabilities() {
        let registry = create_test_node_registry_with_db().await;
        let ctx = RequestContext::system_admin();
        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-4".to_string(),
                    node_address: "http://localhost:8004".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let answer = |seconds: i64| PingResponse {
            node_id: "node-4".to_string(),
            cluster_name: "cluster-a".to_string(),
            node_address: "http://localhost:8004".to_string(),
            last_heartbeat: Some(Timestamp { seconds, nanos: 0 }),
            request_id: ulid::Ulid::new().to_string(),
            ..Default::default()
        };
        let reconcile = |response: PingResponse| {
            let registry = &registry;
            async move {
                let target = registry.swim.get_member("node-4").await.unwrap();
                NodeRegistry::reconcile_ping_response(
                    &registry.cache,
                    &registry.swim,
                    &registry.object_registry,
                    &registry.clock,
                    &registry.service_locator,
                    registry.config.cache_ttl,
                    &target,
                    &response,
                    "cluster-a",
                )
                .await
                .unwrap();
            }
        };
        reconcile(answer(1_700_000_000)).await;

        // The row gains a capability that the probe does not know (a registration set it).
        let cluster_ctx = RequestContext::new_without_auth(String::new(), "cluster-a".to_string())
            .with_admin(true);
        let mut row = registry
            .object_registry
            .lookup_full(&cluster_ctx, ObjectType::ObjectTypeNode, "node-4")
            .await
            .unwrap()
            .unwrap();
        row.metadata.get_or_insert_with(Default::default).labels.insert("gpu".into(), "yes".into());
        registry.object_registry.register(&cluster_ctx, row).await.unwrap();

        reconcile(answer(1_700_000_010)).await;

        let row = registry
            .object_registry
            .lookup_full(&cluster_ctx, ObjectType::ObjectTypeNode, "node-4")
            .await
            .unwrap()
            .unwrap();
        // Stamped by this node's clock when the answer arrived, not the peer's report.
        assert!(row.last_heartbeat.unwrap().seconds > 1_700_000_010);
        let labels = row.metadata.unwrap().labels;
        assert_eq!(labels.get("gpu").map(String::as_str), Some("yes"));
        assert_eq!(labels.get("cluster").map(String::as_str), Some("cluster-a"));
    }

    #[tokio::test]
    async fn a_protocol_round_probes_every_due_member_and_backs_off_the_ones_that_do_not_answer() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();
        for (id, port) in [("node-2", 8002), ("node-3", 8003)] {
            registry
                .register_node(
                    &ctx,
                    NodeRegistration {
                        node_id: id.to_string(),
                        node_address: format!("http://localhost:{port}"),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(registry.swim().due_probe_targets().await.len(), 2);

        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        NodeRegistry::protocol_round(
            &registry.swim,
            &registry.cache,
            registry.config.cache_ttl,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            &registry.config.swim_config,
            &shutdown_rx,
        )
        .await;

        // This registry has no way to reach a peer, so both probes failed: each was counted and
        // scheduled again, and neither is due at once.
        for id in ["node-2", "node-3"] {
            let member = registry.swim().get_member(id).await.unwrap();
            assert_eq!(member.failed_probes, 1, "{id}");
            assert_eq!(member.state, NodeState::Suspect, "{id}");
        }
        assert!(registry.swim().due_probe_targets().await.is_empty());
    }

    #[tokio::test]
    async fn a_heartbeat_of_a_node_moves_its_swim_member_forward() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();
        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-2".to_string(),
                    node_address: "http://localhost:8002".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let before = registry.swim().get_member("node-2").await.unwrap().last_probe_success;

        registry.send_heartbeat(&ctx, "node-2", None).await.unwrap();

        // The member is what answers a lookup once the cached registration has expired, and
        // what a ping reports as the node's own heartbeat, so it must follow every heartbeat.
        let after = registry.swim().get_member("node-2").await.unwrap().last_probe_success;
        assert!(after.is_some() && after > before, "{before:?} -> {after:?}");
    }

    #[tokio::test]
    async fn a_heartbeat_does_not_undo_an_unregistration_but_revives_a_dead_member() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();
        for (id, port) in [("left", 8011), ("dead", 8012)] {
            registry
                .register_node(
                    &ctx,
                    NodeRegistration {
                        node_id: id.to_string(),
                        node_address: format!("http://localhost:{port}"),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        registry.unregister_node(&ctx, "left").await.unwrap();
        registry.swim().declare_dead("dead").await;
        let changes = registry.swim().subscribe_changes();

        registry.send_heartbeat(&ctx, "left", None).await.unwrap();
        registry.send_heartbeat(&ctx, "dead", None).await.unwrap();

        assert_eq!(registry.swim().get_member("left").await.unwrap().state, NodeState::Left);
        assert_eq!(registry.swim().get_member("dead").await.unwrap().state, NodeState::Alive);
        assert!(changes.has_changed().unwrap(), "the revival wakes subscribers");
    }

    #[tokio::test]
    async fn a_registration_under_a_new_address_is_probed_at_that_address() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();
        let registration = |address: &str| NodeRegistration {
            node_id: "node-2".to_string(),
            node_address: address.to_string(),
            ..Default::default()
        };
        registry.register_node(&ctx, registration("http://localhost:8002")).await.unwrap();

        registry.register_node(&ctx, registration("http://localhost:9002")).await.unwrap();

        let member = registry.swim().get_member("node-2").await.unwrap();
        assert!(member.address.contains("9002"), "{}", member.address);
    }

    #[tokio::test]
    async fn a_probe_answer_keeps_the_capabilities_a_node_registered_with() {
        let registry = create_test_node_registry_with_db().await;
        let ctx = RequestContext::system_admin();
        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-4".to_string(),
                    node_address: "http://localhost:8004".to_string(),
                    capabilities: [("gpu".to_string(), "yes".to_string())].into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let target = registry.swim.get_member("node-4").await.unwrap();

        let applied = NodeRegistry::reconcile_ping_response(
            &registry.cache,
            &registry.swim,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            registry.config.cache_ttl,
            &target,
            &PingResponse {
                node_id: "node-4".to_string(),
                cluster_name: "cluster-a".to_string(),
                node_address: "http://localhost:8004".to_string(),
                request_id: ulid::Ulid::new().to_string(),
                ..Default::default()
            },
            "cluster-a",
        )
        .await
        .unwrap();

        assert!(applied);
        let cached = registry.lookup_node(&ctx, "node-4").await.unwrap().unwrap();
        assert_eq!(cached.capabilities.get("gpu").map(String::as_str), Some("yes"));
        let member = registry.swim().get_member("node-4").await.unwrap();
        assert_eq!(member.metadata.get("gpu").map(String::as_str), Some("yes"));
    }

    #[tokio::test]
    async fn an_answer_to_a_probe_that_was_in_flight_when_the_node_left_is_dropped() {
        let registry = create_test_node_registry_with_db().await;
        let ctx = RequestContext::system_admin();
        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "node-4".to_string(),
                    node_address: "http://localhost:8004".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut target = registry.swim.get_member("node-4").await.unwrap();
        // The probe started a moment before the node was unregistered.
        target.state_changed_at = std::time::Instant::now() - Duration::from_secs(1);
        registry.unregister_node(&ctx, "node-4").await.unwrap();

        let applied = NodeRegistry::reconcile_ping_response(
            &registry.cache,
            &registry.swim,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            registry.config.cache_ttl,
            &target,
            &PingResponse {
                node_id: "node-4".to_string(),
                cluster_name: "cluster-a".to_string(),
                node_address: "http://localhost:8004".to_string(),
                request_id: ulid::Ulid::new().to_string(),
                ..Default::default()
            },
            "cluster-a",
        )
        .await
        .unwrap();

        assert!(!applied);
        assert_eq!(registry.swim().get_member("node-4").await.unwrap().state, NodeState::Left);
        assert!(registry.cache.read().await.get("node-4").is_none());
    }

    #[tokio::test]
    async fn a_row_written_for_a_peer_that_left_meanwhile_is_removed_again() {
        let registry = create_test_node_registry_with_db().await;
        let ctx = RequestContext::system_admin();
        let registration = NodeRegistration {
            node_id: "node-4".to_string(),
            node_address: "http://localhost:8004".to_string(),
            ..Default::default()
        };
        registry.register_node(&ctx, registration.clone()).await.unwrap();
        // The peer is unregistered between the check before the persist and the write itself:
        // its member is Left and its row is gone, then the probe's first write lands.
        registry.unregister_node(&ctx, "node-4").await.unwrap();

        NodeRegistry::persist_reconciled_peer(
            &registry.swim,
            &registry.object_registry,
            registry.clock.as_ref(),
            &registry.service_locator,
            &registration,
            "cluster-a",
        )
        .await
        .unwrap();

        let cluster_ctx = RequestContext::new_without_auth(String::new(), "cluster-a".to_string())
            .with_admin(true);
        assert!(registry
            .object_registry
            .lookup_full(&cluster_ctx, ObjectType::ObjectTypeNode, "node-4")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn the_probe_loop_ends_when_stopped_and_a_restart_starts_exactly_one_new_loop() {
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
                .await
                .unwrap(),
        );
        let mut config = NodeRegistryRuntimeConfig::default();
        config.gossip_enabled = true;
        config.swim_config.protocol_period = Duration::from_millis(10);
        let registry = NodeRegistry::new(
            Arc::new(ObjectRegistryImpl::new(object_repo)),
            "test-node".to_string(),
            "localhost:8000".to_string(),
            config,
            None,
            Arc::new(SystemClock),
        );
        let take_loop = || registry.gossip_loop.lock().unwrap().take();

        registry.start_gossip_protocol();
        assert!(registry.is_gossip_running());
        // A second start while it runs neither replaces nor duplicates the loop.
        let first_shutdown = registry.gossip_loop.lock().unwrap().as_ref().unwrap().shutdown.clone();
        registry.start_gossip_protocol();
        assert!(registry.gossip_loop.lock().unwrap().as_ref().unwrap().shutdown.same_channel(&first_shutdown));

        // Stop and start again at once: the first loop ends for good even though a loop runs
        // again (its receiver is dropped only when it exits), and the new one runs.
        registry.stop_gossip_protocol().await;
        assert!(!registry.is_gossip_running());
        // Stop waits for the loop: its receiver is already gone when it returns.
        assert!(first_shutdown.is_closed(), "the loop had not ended when stop returned");
        registry.start_gossip_protocol();
        assert!(registry.is_gossip_running());
        tokio::time::timeout(Duration::from_secs(10), first_shutdown.closed())
            .await
            .expect("the stopped loop ends");
        let second = take_loop().expect("the restarted loop runs");
        assert!(!second.task.is_finished());
        assert!(!second.shutdown.same_channel(&first_shutdown));
        second.shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), second.task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_reconcile_ping_response_removes_cluster_mismatch() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "_unknown_test".to_string(),
                    node_address: "http://localhost:8003".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target = registry.swim.get_member("_unknown_test").await.unwrap();
        let result = NodeRegistry::reconcile_ping_response(
            &registry.cache,
            &registry.swim,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            registry.config.cache_ttl,
            &target,
            &PingResponse {
                node_id: "node-3".to_string(),
                sequence_number: 0,
                incarnation: 0,
                updates: vec![],
                cluster_name: "cluster-b".to_string(),
                node_address: "http://localhost:8123".to_string(),
                last_heartbeat: None,
                request_id: ulid::Ulid::new().to_string(),
                resources: None,
            },
            "cluster-a",
        )
        .await;

        let refusal = result.unwrap_err().to_string();
        assert!(
            refusal.starts_with("cluster mismatch for ")
                && refusal.ends_with("local=cluster-a, remote=cluster-b"),
            "{refusal}"
        );
        assert!(registry
            .lookup_node(&ctx, "_unknown_test")
            .await
            .unwrap()
            .is_none());
        assert!(registry
            .lookup_node(&ctx, "node-3")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_reconcile_ping_response_stamps_local_cluster_when_remote_empty() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        registry
            .register_node(
                &ctx,
                NodeRegistration {
                    node_id: "_unknown_test".to_string(),
                    node_address: "http://localhost:8005".to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target = registry.swim.get_member("_unknown_test").await.unwrap();
        NodeRegistry::reconcile_ping_response(
            &registry.cache,
            &registry.swim,
            &registry.object_registry,
            &registry.clock,
            &registry.service_locator,
            registry.config.cache_ttl,
            &target,
            &PingResponse {
                node_id: "node-without-remote-cluster".to_string(),
                sequence_number: 0,
                incarnation: 0,
                updates: vec![],
                cluster_name: String::new(),
                node_address: "http://localhost:8125".to_string(),
                last_heartbeat: None,
                request_id: ulid::Ulid::new().to_string(),
                resources: None,
            },
            "heat",
        )
        .await
        .unwrap();

        let resolved = registry
            .lookup_node(&ctx, "node-without-remote-cluster")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.node_address, "http://localhost:8005");
        assert_eq!(
            resolved.capabilities.get("cluster"),
            Some(&"heat".to_string())
        );

        let heat_ctx =
            RequestContext::new_without_auth(String::new(), "heat".to_string()).with_admin(true);
        let (listed, _) = registry
            .list_nodes(&heat_ctx, Some("heat"), 100, "")
            .await
            .unwrap();
        assert!(listed
            .iter()
            .any(|n| n.node_id == "node-without-remote-cluster"));
    }

    #[tokio::test]
    async fn test_swim_integration() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        // Register nodes
        for i in 0..5 {
            let node_reg = NodeRegistration {
                node_id: format!("swim-node-{}", i),
                node_address: format!("http://localhost:900{}", i),
                ..Default::default()
            };
            registry.register_node(&ctx, node_reg).await.unwrap();
        }

        // Check SWIM has all members
        let members = registry.swim().active_members().await;
        assert_eq!(members.len(), 5);

        // Suspect a node
        registry.swim().suspect_member("swim-node-0").await;

        let member = registry.swim().get_member("swim-node-0").await.unwrap();
        assert_eq!(member.state, NodeState::Suspect);
    }

    #[tokio::test]
    async fn test_db_fallback_with_backoff() {
        let registry = create_test_node_registry_with_db().await;
        let ctx =
            RequestContext::system_admin();

        let node_reg = NodeRegistration {
            node_id: "db-node-1".to_string(),
            node_address: "http://localhost:8001".to_string(),
            ..Default::default()
        };

        // Register should persist to DB
        registry
            .register_node(&ctx, node_reg.clone())
            .await
            .unwrap();

        // Lookup should work
        let result = registry.lookup_node(&ctx, "db-node-1").await.unwrap();
        assert!(result.is_some());
    }

    #[tokio::test]
    async fn test_gossip_protocol_disabled() {
        let registry = create_test_node_registry().await;

        assert!(!registry.is_gossip_running());
        registry.start_gossip_protocol();
        // Should still not be running since gossip is disabled in config
        assert!(!registry.is_gossip_running());
    }

    #[tokio::test]
    async fn test_cache_stats() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        let (size, _hits, ttl) = registry.cache_stats().await;
        assert_eq!(size, 0);
        assert_eq!(ttl, Duration::from_secs(60));

        let node_reg = NodeRegistration {
            node_id: "node-stats".to_string(),
            node_address: "http://localhost:7777".to_string(),
            ..Default::default()
        };
        registry.register_node(&ctx, node_reg).await.unwrap();

        let (size, _, _) = registry.cache_stats().await;
        assert_eq!(size, 1);
    }

    #[tokio::test]
    async fn test_pagination() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        for i in 0..10 {
            let node_reg = NodeRegistration {
                node_id: format!("paginated-node-{:02}", i),
                node_address: format!("http://localhost:{}", 9000 + i),
                ..Default::default()
            };
            registry.register_node(&ctx, node_reg).await.unwrap();
        }

        let (nodes, _token) = registry.list_nodes(&ctx, None, 5, "").await.unwrap();
        assert_eq!(nodes.len(), 5);
    }

    #[tokio::test]
    async fn test_swim_member_state_transitions() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        let node_reg = NodeRegistration {
            node_id: "state-node".to_string(),
            node_address: "http://localhost:8888".to_string(),
            ..Default::default()
        };
        registry.register_node(&ctx, node_reg).await.unwrap();

        // Should be alive initially
        let member = registry.swim().get_member("state-node").await.unwrap();
        assert_eq!(member.state, NodeState::Alive);

        // Suspect
        registry.swim().suspect_member("state-node").await;
        let member = registry.swim().get_member("state-node").await.unwrap();
        assert_eq!(member.state, NodeState::Suspect);

        // Declare dead
        registry.swim().declare_dead("state-node").await;
        let member = registry.swim().get_member("state-node").await.unwrap();
        assert_eq!(member.state, NodeState::Dead);
    }

    #[tokio::test]
    async fn test_cluster_filter() {
        let registry = create_test_node_registry().await;
        let ctx =
            RequestContext::system_admin();

        // Add nodes to different clusters
        let mut node1 = NodeRegistration {
            node_id: "cluster-a-node".to_string(),
            node_address: "http://localhost:8001".to_string(),
            ..Default::default()
        };
        node1
            .capabilities
            .insert("cluster".to_string(), "cluster-a".to_string());
        registry.register_node(&ctx, node1).await.unwrap();

        let mut node2 = NodeRegistration {
            node_id: "cluster-b-node".to_string(),
            node_address: "http://localhost:8002".to_string(),
            ..Default::default()
        };
        node2
            .capabilities
            .insert("cluster".to_string(), "cluster-b".to_string());
        registry.register_node(&ctx, node2).await.unwrap();

        // List all
        let (all_nodes, _) = registry.list_nodes(&ctx, None, 10, "").await.unwrap();
        assert_eq!(all_nodes.len(), 2);

        // List cluster-a only
        let (cluster_a_nodes, _) = registry
            .list_nodes(&ctx, Some("cluster-a"), 10, "")
            .await
            .unwrap();
        assert_eq!(cluster_a_nodes.len(), 1);
        assert_eq!(cluster_a_nodes[0].node_id, "cluster-a-node");
    }

    #[tokio::test]
    async fn test_exponential_backoff_integration() {
        let registry = create_test_node_registry_with_db().await;

        // Verify backoff config
        assert_eq!(registry.config.db_max_attempts, 3);
        assert_eq!(registry.config.db_backoff_base, Duration::from_millis(10));
    }

    #[tokio::test]
    async fn test_swim_refute_self_suspicion() {
        let registry = create_test_node_registry().await;

        let initial = registry.swim().local_incarnation();

        // Process suspicion about self
        registry.swim().process_suspect("test-node", 0).await;

        // Incarnation should have increased (refutation)
        let new_incarnation = registry.swim().local_incarnation();
        assert!(new_incarnation > initial);
    }

    // ============================================================
    // Proto Config Conversion Tests
    // ============================================================

    #[test]
    fn test_config_from_proto_defaults() {
        // When no proto config is provided, should use defaults
        let config = NodeRegistry::config_from_proto(None);

        assert_eq!(
            config.cache_ttl,
            Duration::from_secs(DEFAULT_CACHE_TTL_SECONDS)
        );
        assert!(config.gossip_enabled); // Default is true
        assert!(!config.use_shared_db); // Default is false
        assert_eq!(config.db_max_attempts, 10);
        assert_eq!(config.active_node_window, DEFAULT_ACTIVE_NODE_WINDOW);
    }

    #[test]
    fn test_config_from_proto_with_values() {
        use plexspaces_proto::common::v1::RetryPolicy;
        use plexspaces_proto::node::v1::{
            NodeRegistryConfig as ProtoNodeRegistryConfig, SwimConfig as ProtoSwimConfig,
        };

        let proto_config = ProtoNodeRegistryConfig {
            cache_ttl_seconds: 120,
            gossip_enabled: Some(true),
            swim: Some(ProtoSwimConfig {
                protocol_period_ms: 2000,
                probe_timeout_ms: 1000,
                indirect_ping_nodes: 5,
                suspicion_multiplier: 6,
                suspicion_min_ms: 5000,
                suspicion_max_ms: 60000,
                dead_node_reap_seconds: 600,
                max_piggyback_updates: 20,
                broadcast_limit: 10,
                probe_interval_ms: 8000,
                probe_backoff_max_ms: 120000,
            }),
            use_shared_db: true,
            db_sync_interval_seconds: 60,
            active_node_window_seconds: 7200,
            db_backoff: Some(RetryPolicy {
                max_attempts: 5,
                initial_delay: Some(plexspaces_proto::prost_types::Duration {
                    seconds: 0,
                    nanos: 200_000_000, // 200ms
                }),
                max_delay: Some(plexspaces_proto::prost_types::Duration {
                    seconds: 60,
                    nanos: 0, // 60s
                }),
                ..Default::default()
            }),
        };

        let config = NodeRegistry::config_from_proto(Some(&proto_config));

        // Cache config
        assert_eq!(config.cache_ttl, Duration::from_secs(120));

        // Gossip config
        assert!(config.gossip_enabled);

        // SWIM config
        assert_eq!(
            config.swim_config.protocol_period,
            Duration::from_millis(2000)
        );
        assert_eq!(
            config.swim_config.probe_timeout,
            Duration::from_millis(1000)
        );
        assert_eq!(config.swim_config.indirect_ping_nodes, 5);
        assert_eq!(config.swim_config.suspicion_mult, 6);
        assert_eq!(
            config.swim_config.suspicion_min,
            Duration::from_millis(5000)
        );
        assert_eq!(
            config.swim_config.suspicion_max,
            Duration::from_millis(60000)
        );
        assert_eq!(
            config.swim_config.dead_node_reap_timeout,
            Duration::from_secs(600)
        );
        assert_eq!(config.swim_config.max_piggyback_updates, 20);
        assert_eq!(config.swim_config.broadcast_limit, 10);
        assert_eq!(config.swim_config.probe_interval, Duration::from_millis(8000));
        assert_eq!(config.swim_config.probe_backoff_max, Duration::from_secs(120));

        // DB config
        assert!(config.use_shared_db);
        assert_eq!(config.db_sync_interval, Duration::from_secs(60));
        assert_eq!(config.active_node_window, Duration::from_secs(7200));
        assert_eq!(config.db_backoff_base, Duration::from_millis(200));
        assert_eq!(config.db_backoff_cap, Duration::from_millis(60000));
        assert_eq!(config.db_max_attempts, 5);
    }

    #[test]
    fn test_config_from_proto_partial() {
        use plexspaces_proto::node::v1::NodeRegistryConfig as ProtoNodeRegistryConfig;

        // Only set some fields - others should use defaults
        let proto_config = ProtoNodeRegistryConfig {
            cache_ttl_seconds: 30,
            gossip_enabled: Some(false),
            ..Default::default()
        };

        let config = NodeRegistry::config_from_proto(Some(&proto_config));

        // Explicitly set values
        assert_eq!(config.cache_ttl, Duration::from_secs(30));
        assert!(!config.gossip_enabled);

        // Default values for unset fields
        assert!(!config.use_shared_db);
        assert_eq!(config.db_max_attempts, 10);
        assert_eq!(config.active_node_window, DEFAULT_ACTIVE_NODE_WINDOW);
    }

    #[test]
    fn test_swim_config_from_proto() {
        use plexspaces_proto::node::v1::SwimConfig as ProtoSwimConfig;

        let proto = ProtoSwimConfig {
            protocol_period_ms: 500,
            probe_timeout_ms: 250,
            indirect_ping_nodes: 2,
            suspicion_multiplier: 3,
            suspicion_min_ms: 1000,
            suspicion_max_ms: 15000,
            dead_node_reap_seconds: 120,
            max_piggyback_updates: 5,
            broadcast_limit: 3,
            probe_interval_ms: 2500,
            probe_backoff_max_ms: 30000,
        };

        let config = NodeRegistry::swim_config_from_proto(&proto);

        assert_eq!(config.protocol_period, Duration::from_millis(500));
        assert_eq!(config.probe_timeout, Duration::from_millis(250));
        assert_eq!(config.indirect_ping_nodes, 2);
        assert_eq!(config.suspicion_mult, 3);
        assert_eq!(config.suspicion_min, Duration::from_millis(1000));
        assert_eq!(config.suspicion_max, Duration::from_millis(15000));
        assert_eq!(config.dead_node_reap_timeout, Duration::from_secs(120));
        assert_eq!(config.max_piggyback_updates, 5);
        assert_eq!(config.broadcast_limit, 3);
        assert_eq!(config.probe_interval, Duration::from_millis(2500));
        assert_eq!(config.probe_backoff_max, Duration::from_secs(30));
    }

    #[test]
    fn unset_probe_schedule_fields_keep_the_defaults() {
        let config = NodeRegistry::swim_config_from_proto(&Default::default());
        assert_eq!(config.probe_interval, Duration::from_secs(5));
        assert_eq!(config.probe_backoff_max, Duration::from_secs(60));
    }

    #[test]
    fn test_config_from_proto_active_node_window() {
        let proto_config = plexspaces_proto::node::v1::NodeRegistryConfig {
            active_node_window_seconds: 7200,
            ..Default::default()
        };

        let config = NodeRegistry::config_from_proto(Some(&proto_config));
        assert_eq!(config.active_node_window, Duration::from_secs(7200));
    }

    #[tokio::test]
    async fn test_from_node_config() {
        use plexspaces_proto::node::v1::{
            NodeConfig, NodeRegistryConfig as ProtoNodeRegistryConfig,
            SwimConfig as ProtoSwimConfig,
        };

        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
                .await
                .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));

        let node_config = NodeConfig {
            id: "test-node-proto".to_string(),
            listen_addr: "0.0.0.0:8000".to_string(),
            grpc_address: "http://localhost:8000".to_string(),
            node_registry: Some(ProtoNodeRegistryConfig {
                cache_ttl_seconds: 90,
                gossip_enabled: Some(true),
                swim: Some(ProtoSwimConfig {
                    protocol_period_ms: 1500,
                    indirect_ping_nodes: 4,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let registry = NodeRegistry::from_config(object_registry, &node_config, None, Arc::new(SystemClock));

        assert_eq!(registry.swim.local_node_id(), "test-node-proto");
        assert_eq!(registry.config.cache_ttl, Duration::from_secs(90));
        assert!(registry.config.gossip_enabled);
        assert_eq!(
            registry.config.swim_config.protocol_period,
            Duration::from_millis(1500)
        );
        assert_eq!(registry.config.swim_config.indirect_ping_nodes, 4);
    }

    /// The registry advertises the node's address through the one shared definition, so an empty
    /// `grpc_address` falls back to the listen address instead of yielding an empty endpoint.
    #[tokio::test]
    async fn test_from_config_advertises_the_shared_dialable_address() {
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
                .await
                .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));
        let node_config = plexspaces_proto::node::v1::NodeConfig {
            id: "addr-node".to_string(),
            listen_addr: "0.0.0.0:8000".to_string(),
            grpc_address: String::new(),
            ..Default::default()
        };

        let registry = NodeRegistry::from_config(object_registry, &node_config, None, Arc::new(SystemClock));

        assert_eq!(
            registry.swim.local_address(),
            plexspaces_common::advertised_grpc_address(&node_config)
        );
        assert_eq!(registry.swim.local_address(), "http://localhost:8000");
    }

    /// Reproduces the dashboard bug: home page nodes table shows only 1 node even when multiple
    /// nodes are registered in ObjectRegistry.
    ///
    /// In non-shared-db mode, `list_nodes` used only SWIM active members + local cache.
    /// A remote node that registered itself in ObjectRegistry (the canonical membership record)
    /// was invisible unless SWIM gossip had already propagated — causing the dashboard to show
    /// fewer nodes than the Object Registry page.
    #[tokio::test]
    async fn test_list_nodes_includes_object_registry_nodes_in_non_shared_db_mode() {
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
                .await
                .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));
        let mut config = NodeRegistryRuntimeConfig::default();
        config.gossip_enabled = false;
        config.use_shared_db = false; // default production mode

        let registry = NodeRegistry::new(
            object_registry.clone(),
            "local-node".to_string(),
            "localhost:8000".to_string(),
            config,
            None,
            Arc::new(SystemClock),
        );

        let ctx =
            RequestContext::new_without_auth(String::new(), "default".to_string()).with_admin(true);

        // Register the local node (simulates node startup)
        let local_reg = NodeRegistration {
            node_id: "local-node".to_string(),
            node_address: "http://localhost:8000".to_string(),
            ..Default::default()
        };
        registry.register_node(&ctx, local_reg).await.unwrap();

        // Simulate a remote node registering itself in ObjectRegistry (as happens during its startup).
        // This node has NOT been seen by SWIM — it is only in ObjectRegistry.
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let now_ts = Timestamp {
            seconds: now_secs,
            nanos: 0,
        };
        object_registry
            .register(
                &ctx,
                ObjectRegistration {
                    object_type: ObjectType::ObjectTypeNode as i32,
                    object_id: "remote-node".to_string(),
                    node_id: "remote-node".to_string(),
                    grpc_address: "http://localhost:8001".to_string(),
                    object_category: "Node".to_string(),
                    last_heartbeat: Some(now_ts.clone()),
                    updated_at: Some(now_ts),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Both nodes must appear in list_nodes — the remote node is in ObjectRegistry but not SWIM.
        let (nodes, _) = registry.list_nodes(&ctx, None, 100, "").await.unwrap();
        let node_ids: Vec<&str> = nodes.iter().map(|n| n.node_id.as_str()).collect();
        assert!(
            node_ids.contains(&"remote-node"),
            "remote-node should appear in list_nodes (only in ObjectRegistry, not SWIM), got: {:?}",
            node_ids
        );
        assert!(
            node_ids.contains(&"local-node"),
            "local-node should appear in list_nodes, got: {:?}",
            node_ids
        );
        assert_eq!(nodes.len(), 2, "expected 2 nodes, got: {:?}", node_ids);
    }

    #[tokio::test]
    async fn test_lookup_node_finds_object_registry_node_in_non_shared_db_mode() {
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
                .await
                .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));
        let mut config = NodeRegistryRuntimeConfig::default();
        config.gossip_enabled = false;
        config.use_shared_db = false;

        let registry = NodeRegistry::new(
            object_registry.clone(),
            "local-node".to_string(),
            "localhost:8000".to_string(),
            config,
            None,
            Arc::new(SystemClock),
        );

        // Use empty namespace — matches what system_registry_context(None) produces
        // when no service_locator/cluster is configured (production nodes use cluster name).
        let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let now_ts = Timestamp {
            seconds: now_secs,
            nanos: 0,
        };
        object_registry
            .register(
                &ctx,
                ObjectRegistration {
                    object_type: ObjectType::ObjectTypeNode as i32,
                    object_id: "remote-node".to_string(),
                    node_id: "remote-node".to_string(),
                    grpc_address: "http://localhost:8001".to_string(),
                    object_category: "Node".to_string(),
                    last_heartbeat: Some(now_ts.clone()),
                    updated_at: Some(now_ts),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let result = registry.lookup_node(&ctx, "remote-node").await.unwrap();
        assert!(
            result.is_some(),
            "lookup_node must find remote-node via ObjectRegistry when not in SWIM/cache"
        );
        let reg = result.unwrap();
        assert_eq!(reg.node_id, "remote-node");
        assert_eq!(reg.node_address, "http://localhost:8001");
    }

    /// A thin id contains `:`, so it also reads as an address; the registration cached under
    /// the id (role and capabilities) must win over the SWIM member found by that address.
    #[tokio::test]
    async fn a_thin_node_is_looked_up_by_id_before_by_address() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();
        let id = "thin:t1:c1";
        let mut capabilities = HashMap::new();
        capabilities.insert("lang".to_string(), "go".to_string());
        let thin = NodeRegistration {
            node_id: id.to_string(),
            node_address: thin_node_address(id),
            node_role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32,
            capabilities,
            ..Default::default()
        };
        registry.register_node(&ctx, thin).await.unwrap();

        let found = registry.lookup_node(&ctx, id).await.unwrap().expect("the thin node");

        assert_eq!(found.node_id, id);
        assert_eq!(found.node_role, plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32);
        assert_eq!(found.capabilities.get("lang").map(String::as_str), Some("go"));
    }

    #[tokio::test]
    async fn thin_node_registration_sets_swim_metadata() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();

        let thin_reg = NodeRegistration {
            node_id: "thin-node-1".to_string(),
            node_address: "localhost:9001".to_string(),
            node_role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32,
            ..Default::default()
        };

        registry.register_node(&ctx, thin_reg).await.unwrap();

        // SWIM member for the thin node must have node_type=thin in metadata
        let member = registry.swim().get_member("thin-node-1").await;
        assert!(
            member.is_some(),
            "thin node must be in SWIM after register_node"
        );
        let m = member.unwrap();
        assert_eq!(
            m.metadata.get(SWIM_NODE_TYPE_KEY).map(|s| s.as_str()),
            Some(SWIM_NODE_TYPE_THIN),
            "SWIM metadata must carry node_type=thin so intermediary selection can filter it"
        );
    }

    #[tokio::test]
    async fn thin_node_excluded_from_swim_indirect_targets() {
        let registry = create_test_node_registry().await;
        let ctx = RequestContext::system_admin();

        // Register a full node and a thin node
        let full_reg = NodeRegistration {
            node_id: "full-node-1".to_string(),
            node_address: "localhost:9002".to_string(),
            node_role: plexspaces_proto::node::v1::NodeRole::NodeRoleFull as i32,
            ..Default::default()
        };
        let thin_reg = NodeRegistration {
            node_id: "thin-node-2".to_string(),
            node_address: "localhost:9003".to_string(),
            node_role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32,
            ..Default::default()
        };

        registry.register_node(&ctx, full_reg).await.unwrap();
        registry.register_node(&ctx, thin_reg).await.unwrap();

        let targets = registry
            .swim()
            .select_indirect_targets("some-other-node")
            .await;

        assert!(
            !targets.iter().any(|m| m.node_id == "thin-node-2"),
            "thin node must be excluded from SWIM indirect ping intermediaries"
        );
        assert!(
            targets.iter().any(|m| m.node_id == "full-node-1"),
            "full node must remain a SWIM indirect ping candidate"
        );
    }

#[test]
fn resolved_identity_accepts_a_reported_id_only_for_the_probed_id_or_a_placeholder() {
    let thin = plexspaces_common::thin_node_id("acme", "c1");
    let probed = SwimMember::new("probed-id".to_string(), "probed:1".to_string());
    let placeholder = SwimMember::new("_unknown_x".to_string(), "probed:1".to_string());
    // (target, reported id, reported address, wanted id, wanted address)
    let cases = [
        (&probed, "", "", "probed-id", "probed:1"),
        // The address is the one that was probed, whatever the peer reports.
        (&probed, "probed-id", "peer:2", "probed-id", "probed:1"),
        (&probed, "", "peer:2", "probed-id", "probed:1"),
        // A peer cannot take over another member's id, the local id or a thin id.
        (&probed, "peer-id", "peer:2", "probed-id", "probed:1"),
        (&placeholder, "peer-id", "peer:2", "peer-id", "probed:1"),
        (&placeholder, "peer-id", "", "peer-id", "probed:1"),
        (&placeholder, "local-node", "peer:2", "_unknown_x", "probed:1"),
        (&placeholder, thin.as_str(), "peer:2", "_unknown_x", "probed:1"),
    ];
    for (target, node_id, node_address, want_id, want_address) in cases {
        let response = PingResponse {
            node_id: node_id.to_string(),
            node_address: node_address.to_string(),
            ..Default::default()
        };
        assert_eq!(
            NodeRegistry::resolved_identity(target, &response, "local-node", None),
            (want_id.to_string(), want_address.to_string()),
            "{} reported ({node_id:?}, {node_address:?})",
            target.node_id
        );
    }
}

#[test]
fn a_claimed_id_that_is_known_at_another_address_is_refused_and_counted() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    let placeholder = SwimMember::new("_unknown_x".to_string(), "probed:1".to_string());
    let response = PingResponse { node_id: "peer-id".to_string(), ..Default::default() };
    let elsewhere = SwimMember::new("peer-id".to_string(), "real:9".to_string());
    let here = SwimMember::new("peer-id".to_string(), "probed:1".to_string());
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();

    let (refused, accepted) = metrics::with_local_recorder(&recorder, || {
        (
            NodeRegistry::resolved_identity(&placeholder, &response, "local-node", Some(&elsewhere)),
            NodeRegistry::resolved_identity(&placeholder, &response, "local-node", Some(&here)),
        )
    });

    assert_eq!(refused, ("_unknown_x".to_string(), "probed:1".to_string()));
    assert_eq!(accepted, ("peer-id".to_string(), "probed:1".to_string()), "the same address is no conflict");
    let counted = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .find(|(key, ..)| key.key().name() == super::swim::METRIC_PEER_IDENTITY_REJECTED)
        .map(|(_, _, _, value)| value);
    assert_eq!(counted, Some(DebugValue::Counter(1)));
}

#[test]
fn a_probed_peer_is_registered_ready_with_its_cluster_label_and_a_heartbeat() {
    let clock = ManualClock::new();
    let reported = Timestamp { seconds: 42, nanos: 7 };

    // No label: no capabilities. No reported heartbeat: the clock's now, also as registered_at.
    let (registration, capabilities) =
        NodeRegistry::registration_from_ping(&clock, "n1", "n1:1", "", None);
    assert!(capabilities.is_empty());
    assert!(registration.capabilities.is_empty());
    assert_eq!(registration.node_id, "n1");
    assert_eq!(registration.node_address, "n1:1");
    assert_eq!(
        registration.status,
        plexspaces_proto::node::v1::NodeStatus::NodeStatusReady as i32
    );
    let now = NodeRegistry::now_timestamp(&clock);
    assert_eq!(registration.last_heartbeat, Some(now));
    assert_eq!(registration.registered_at, Some(now));
    assert_eq!(
        (registration.actor_count, registration.message_count, registration.error_count),
        (0, 0, 0)
    );

    // A label becomes the "cluster" capability; the reported heartbeat is kept.
    let (registration, capabilities) =
        NodeRegistry::registration_from_ping(&clock, "n1", "n1:1", "east", Some(reported.clone()));
    assert_eq!(capabilities.get("cluster").map(String::as_str), Some("east"));
    assert_eq!(registration.capabilities, capabilities);
    assert_eq!(registration.last_heartbeat, Some(reported.clone()));
    assert_eq!(registration.registered_at, Some(reported));
}

fn thin_registration(node_id: &str) -> NodeRegistration {
    NodeRegistration {
        node_id: node_id.to_string(),
        node_address: format!("ws://{node_id}"),
        node_role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32,
        ..Default::default()
    }
}

fn full_registration(node_id: &str, address: &str) -> NodeRegistration {
    NodeRegistration {
        node_id: node_id.to_string(),
        node_address: address.to_string(),
        node_role: plexspaces_proto::node::v1::NodeRole::NodeRoleFull as i32,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_tenant_registers_unregisters_and_heartbeats_only_its_own_thin_ids() {
    let registry = create_test_node_registry().await;
    let acme = RequestContext::new_without_auth("acme".to_string(), String::new());
    let other = RequestContext::new_without_auth("other".to_string(), String::new());
    let id = thin_node_id("acme", "c1");

    registry.register_node(&acme, thin_registration(&id)).await.unwrap();
    registry.send_heartbeat(&acme, &id, None).await.unwrap();
    assert!(registry.lookup_node(&acme, &id).await.unwrap().is_some());

    let not_owned = format!("the request context does not own node '{id}'");
    assert_eq!(
        registry.send_heartbeat(&other, &id, None).await.unwrap_err().to_string(),
        not_owned
    );
    assert_eq!(
        registry.unregister_node(&other, &id).await.unwrap_err().to_string(),
        not_owned
    );
    assert!(registry.lookup_node(&acme, &id).await.unwrap().is_some(), "still registered");

    registry.unregister_node(&acme, &id).await.unwrap();
    assert!(registry.lookup_node(&acme, &id).await.unwrap().is_none());
}

#[tokio::test]
async fn another_tenant_cannot_find_a_thin_node_by_any_form_of_its_address() {
    let registry = create_test_node_registry().await;
    let acme = RequestContext::new_without_auth("acme".to_string(), String::new());
    let other = RequestContext::new_without_auth("other".to_string(), String::new());
    let id = thin_node_id("acme", "c1");
    registry.register_node(&acme, thin_registration(&id)).await.unwrap();

    for target in [
        id.clone(),
        format!("ws://{id}"),
        format!("wss://{id}"),
        format!("http://{id}"),
        id.replacen("thin", "Thin", 1),
        format!("WS://{}", id.to_uppercase()),
    ] {
        assert!(registry.lookup_node(&other, &target).await.unwrap().is_none(), "{target}");
    }
    assert!(registry.lookup_node(&acme, &format!("ws://{id}")).await.unwrap().is_some());
}

#[tokio::test]
async fn a_tenant_cannot_register_a_node_id_that_is_not_a_thin_id_of_its_tenant() {
    let registry = create_test_node_registry().await;
    let acme = RequestContext::new_without_auth("acme".to_string(), String::new());

    for id in ["node-1", "thin:other:c1", "thin:acme", "thin:acmeX:c1"] {
        let refused = registry.register_node(&acme, thin_registration(id)).await;
        assert_eq!(
            refused.unwrap_err().to_string(),
            format!("the request context does not own node '{id}'"),
            "{id}"
        );
        assert!(registry.lookup_node(&acme, id).await.unwrap().is_none(), "{id}");
    }

    // A tenant never registers a full node, not even under its own thin prefix.
    let own = thin_node_id("acme", "c2");
    let full = full_registration(&own, "http://203.0.113.9:8000");
    assert_eq!(
        registry.register_node(&acme, full).await.unwrap_err().to_string(),
        "only the system scope registers a full node"
    );
}

#[tokio::test]
async fn a_tenant_cannot_unregister_or_heartbeat_a_full_node() {
    let registry = create_test_node_registry().await;
    let system = RequestContext::system_admin();
    let acme = RequestContext::new_without_auth("acme".to_string(), String::new());
    registry
        .register_node(&system, full_registration("node-7", "http://node7:8000"))
        .await
        .unwrap();

    let not_owned = "the request context does not own node 'node-7'";
    assert_eq!(
        registry.unregister_node(&acme, "node-7").await.unwrap_err().to_string(),
        not_owned
    );
    assert_eq!(
        registry.send_heartbeat(&acme, "node-7", None).await.unwrap_err().to_string(),
        not_owned
    );
    assert!(registry.lookup_node(&system, "node-7").await.unwrap().is_some());

    registry.unregister_node(&system, "node-7").await.unwrap();
    assert!(registry.lookup_node(&system, "node-7").await.unwrap().is_none());
}

#[tokio::test]
async fn a_node_row_of_a_tenant_is_not_read_as_a_node_by_id() {
    use plexspaces_actor::object_registry::ObjectRegistryRepository;
    use plexspaces_actor::ObjectRegistry;

    let repository = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock)).await.unwrap(),
    );
    let tenant_ctx = RequestContext::new_without_auth("acme".to_string(), "ns".to_string());
    // Written below the registry, as a row left by an earlier door would be.
    repository
        .put(
            &tenant_ctx,
            &ObjectRegistration {
                object_id: "ghost".to_string(),
                object_type: ObjectType::ObjectTypeNode as i32,
                grpc_address: "http://203.0.113.5:9000".to_string(),
                tenant_id: "acme".to_string(),
                namespace: "ns".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let registry: Arc<dyn ObjectRegistry> = Arc::new(ObjectRegistryImpl::new(repository));

    let found = NodeRegistry::lookup_node_in_object_registry(&registry, &tenant_ctx, "ghost")
        .await
        .unwrap();
    assert!(found.is_none(), "{found:?}");

    let before = registry
        .lookup_full(&tenant_ctx, ObjectType::ObjectTypeNode, "ghost")
        .await
        .unwrap()
        .unwrap();
    let refreshed = NodeRegistry::refresh_node_heartbeat_in_registry(
        &registry,
        &tenant_ctx,
        "ghost",
        Timestamp { seconds: 1, nanos: 0 },
        None,
    )
    .await;
    assert!(refreshed.is_ok());
    let after = registry
        .lookup_full(&tenant_ctx, ObjectType::ObjectTypeNode, "ghost")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.last_heartbeat, before.last_heartbeat, "the tenant row is left alone");
    assert_eq!(after.updated_at, before.updated_at);
}

#[tokio::test]
async fn thin_nodes_with_distinct_ids_are_distinct_rows_in_the_node_table_and_the_registry() {
    use plexspaces_actor::DiscoverOptions;

    let registry = create_test_node_registry().await;
    let acme = RequestContext::new_without_auth("acme".to_string(), String::new());
    let system = RequestContext::system_admin();
    let ids = ["c1", "c2", "c3"].map(|client| thin_node_id("acme", client));

    for id in &ids {
        registry.register_node(&acme, thin_registration(id)).await.unwrap();
    }

    let (nodes, _) = registry.list_nodes(&system, None, 100, "").await.unwrap();
    for id in &ids {
        assert!(nodes.iter().any(|node| &node.node_id == id), "{id} missing from {nodes:?}");
    }
    let rows = registry
        .object_registry
        .discover(
            &system,
            DiscoverOptions {
                object_type: Some(ObjectType::ObjectTypeNode),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for id in &ids {
        assert!(rows.iter().any(|row| &row.object_id == id), "{id} has no registry row");
    }
}

/// A registry over a repository that is also returned, so a tenant's NODE row can be written
/// below the registry (which refuses it).
async fn registry_with_tenant_node_row(
    shared_db: bool,
) -> (NodeRegistry, Arc<SqliteObjectRegistryRepository>) {
    use plexspaces_actor::object_registry::ObjectRegistryRepository;

    let repository = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock)).await.unwrap(),
    );
    let mut config = NodeRegistryRuntimeConfig::default();
    config.gossip_enabled = false;
    config.use_shared_db = shared_db;
    let registry = NodeRegistry::new(
        Arc::new(ObjectRegistryImpl::new(repository.clone())),
        "test-node".to_string(),
        "localhost:8000".to_string(),
        config,
        None,
        Arc::new(SystemClock),
    );
    let tenant = RequestContext::new_without_auth("acme".to_string(), "ns".to_string());
    let now = Timestamp {
        seconds: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64,
        nanos: 0,
    };
    repository
        .put(
            &tenant,
            &ObjectRegistration {
                object_id: "ghost".to_string(),
                node_id: "ghost".to_string(),
                object_type: ObjectType::ObjectTypeNode as i32,
                grpc_address: "http://203.0.113.5:9000".to_string(),
                tenant_id: "acme".to_string(),
                namespace: "ns".to_string(),
                last_heartbeat: Some(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    (registry, repository)
}

#[tokio::test]
async fn a_tenant_node_row_is_not_synced_into_the_cache_or_swim() {
    let (registry, _repository) = registry_with_tenant_node_row(true).await;

    registry.sync_with_db(&RequestContext::system_admin()).await.unwrap();

    assert!(!registry.cache.read().await.contains_key("ghost"));
    assert!(registry.swim.get_member("ghost").await.is_none());
}

#[tokio::test]
async fn the_stored_namespace_of_a_node_ignores_a_tenant_row_of_the_same_id() {
    let (registry, _repository) = registry_with_tenant_node_row(false).await;

    let namespace = NodeRegistry::stored_namespace_of(&registry.object_registry, "ghost").await;

    assert_eq!(namespace, "", "the tenant row's namespace is not the node's");
}

#[tokio::test]
async fn a_swim_member_keeps_the_role_its_id_implies() {
    use plexspaces_proto::node::v1::NodeRole;
    let registry = create_test_node_registry().await;
    let member = |id: &str| SwimMember::new(id.to_string(), "node:1".to_string());

    let thin = registry.swim_member_to_node_registration(&member(&thin_node_id("acme", "c1")));
    let full = registry.swim_member_to_node_registration(&member("node1"));

    assert_eq!(thin.node_role, NodeRole::NodeRoleThin as i32);
    assert_eq!(full.node_role, NodeRole::NodeRoleFull as i32);
}

#[tokio::test]
async fn a_full_node_never_takes_an_id_in_the_thin_namespace() {
    let registry = create_test_node_registry().await;
    let system = RequestContext::system_admin();
    let id = thin_node_id("acme", "c1");

    let refused = registry
        .register_node(&system, full_registration(&id, "http://node8:8000"))
        .await;

    assert_eq!(
        refused.unwrap_err().to_string(),
        format!("node id '{id}' is in the thin-node namespace")
    );
    assert!(registry.lookup_node(&system, &id).await.unwrap().is_none());
}
