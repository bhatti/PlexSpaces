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

//! Tests of dashboard scoping, pagination and node-locality rules.

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use tonic::Request;

use plexspaces_actor::{ActorId, RequestContextExt, ServiceLocator as ServiceLocatorTrait};
use plexspaces_proto::common::v1::PageRequest;
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetDashboardMetricsRequest,
    GetNodeDashboardRequest, GetSummaryRequest, GetWorkflowsRequest,
};
use plexspaces_proto::node::v1::NodeMetrics as ProtoNodeMetrics;
use plexspaces_workflow::storage::{SqlWorkflowStorage, WorkflowStorage};

use super::scope::{open_node_scope, tenant_view_of_node_metrics};
use super::service::DashboardServiceImpl;

    /// The caller context the dashboard derives from the headers the layer stamped, on a node that
    /// authenticates (`auth_enabled`) or not, before the open-node rule.
    fn scope_for(
        auth_enabled: bool,
        tenant: &str,
        namespace: &str,
        admin_header: bool,
    ) -> Result<plexspaces_actor::RequestContext, plexspaces_common::RequestContextError> {
        let mut md = tonic::metadata::MetadataMap::new();
        for (name, value) in [("x-tenant-id", tenant), ("x-namespace", namespace)] {
            if !value.is_empty() {
                md.insert(name, value.parse().unwrap());
            }
        }
        if admin_header {
            md.insert("x-admin", "true".parse().unwrap());
        }
        plexspaces_actor::request_context_from_grpc_metadata(&md, &HashMap::new(), auth_enabled)
            .map(|ctx| open_node_scope(ctx, !tenant.is_empty()))
    }

    #[test]
    fn only_a_node_without_auth_gives_a_request_the_system_scope() {
        // No auth: no tenant identity to protect, the dashboard sees everything.
        let open = scope_for(false, "", "", false).unwrap();
        assert!(open.is_system_admin());

        // With auth, an admin flag is an admin of its tenant ...
        let tenant_admin = scope_for(true, "t1", "ns", true).unwrap();
        assert!(tenant_admin.is_admin() && !tenant_admin.is_system_admin());
        // ... and a request without a tenant never becomes the system scope: it is refused.
        assert!(matches!(
            scope_for(true, "", "", true),
            Err(plexspaces_common::RequestContextError::MissingTenantId)
        ));
    }

    /// The caller context of a token of `tenant` whose grant is `grant` (comma-joined names or
    /// `*`; empty for none), built from the headers the layer stamps, like `scope_for`.
    fn granted_scope(tenant: &str, grant: &str) -> plexspaces_actor::RequestContext {
        let mut md = tonic::metadata::MetadataMap::new();
        md.insert("x-tenant-id", tenant.parse().unwrap());
        if !grant.is_empty() {
            md.insert("x-allowed-namespaces", grant.parse().unwrap());
        }
        plexspaces_actor::request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap()
    }

    #[test]
    fn the_system_scope_of_an_open_node_is_the_typed_system_admin() {
        let open = scope_for(false, "", "ns", false).unwrap();
        assert!(open.is_system_admin());
        assert_eq!(open.namespace(), "ns");

        // A tenant named on an open node stays that tenant's scope.
        let named = scope_for(false, "t1", "", false).unwrap();
        assert!(!named.is_system_admin());
        assert_eq!(named.tenant_id(), "t1");
    }

    #[test]
    fn a_tenant_sees_resource_use_but_no_cross_tenant_node_counters() {
        let full = ProtoNodeMetrics {
            memory_used_bytes: 7,
            cpu_usage_percent: 1.5,
            uptime_seconds: 9,
            node_id: "node-1".to_string(),
            active_actors: 40,
            connected_nodes: 3,
            messages_routed: 100,
            failed_deliveries: 2,
            shard_groups_created: 5,
            cluster_name: "prod-cluster".to_string(),
            ..Default::default()
        };

        let view = tenant_view_of_node_metrics(full);

        assert_eq!(view.memory_used_bytes, 7);
        assert_eq!(view.node_id, "node-1");
        assert_eq!(view.active_actors, 0);
        assert_eq!(view.connected_nodes, 0);
        assert_eq!(view.messages_routed, 0);
        assert_eq!(view.failed_deliveries, 0);
        assert_eq!(view.shard_groups_created, 0);
        assert!(view.cluster_name.is_empty());
    }

    #[tokio::test]
    async fn admin_headers_do_not_widen_a_listing_beyond_the_verified_tenant() {
        // The stub always has authentication enabled, whatever the process environment says.
        let locator: Arc<dyn ServiceLocatorTrait> =
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new());
        let service = plain_dashboard(locator, None, tokio::time::Instant::now());

        let mut request = Request::new(GetSummaryRequest {
            tenant_id: "tenant-b".to_string(),
            ..Default::default()
        });
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        let md = request.metadata_mut();
        md.insert("x-tenant-id", "tenant-a".parse().unwrap());
        md.insert("x-admin", "true".parse().unwrap());
        md.insert("x-user-roles", "admin".parse().unwrap());

        let denied = service.get_summary(request).await.unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    }

    const EXPOSITION: &str = "# TYPE node_up gauge\n\
        node_up 1\n\
        # TYPE work_total counter\n\
        work_total{tenant_id=\"tenant-a\"} 3\n\
        work_total{tenant_id=\"tenant-b\"} 5\n";

    /// A dashboard over a real locator whose recorder holds series of two tenants.
    async fn dashboard_over(auth_disabled: bool) -> DashboardServiceImpl {
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(auth_disabled).unwrap();
        dashboard_exposing(
            locator as Arc<dyn ServiceLocatorTrait>,
            None,
            tokio::time::Instant::now(),
            EXPOSITION,
        )
    }

    /// A dashboard over an authenticating node whose workflow storage is `storage`.
    fn dashboard_with_workflows(storage: Option<Arc<dyn WorkflowStorage>>) -> DashboardServiceImpl {
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(false).unwrap();
        plain_dashboard(
            locator as Arc<dyn ServiceLocatorTrait>,
            storage,
            tokio::time::Instant::now(),
        )
    }

    fn workflows_request(tenant: &str, namespace: &str) -> Request<GetWorkflowsRequest> {
        let mut request = Request::new(GetWorkflowsRequest::default());
        // What the authentication layer leaves on a request it verified.
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        let metadata = request.metadata_mut();
        metadata.insert("x-tenant-id", tenant.parse().unwrap());
        metadata.insert("x-namespace", namespace.parse().unwrap());
        metadata.insert("x-allowed-namespaces", namespace.parse().unwrap());
        request
    }

    #[tokio::test]
    async fn workflows_need_a_workflow_storage() {
        let service = dashboard_with_workflows(None);

        let error = service.get_workflows(workflows_request("t", "ns")).await.unwrap_err();

        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn workflows_are_read_from_the_one_storage_the_service_was_built_with() {
        // An in-memory database lives in one connection: only the injected instance, not a
        // storage opened per request, can see what is written through it
        let storage = Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        let ctx = plexspaces_actor::RequestContext::new_without_auth("t".into(), "ns".into());
        let definition = plexspaces_workflow::storage::definition_codec::make_workflow_definition(
            "wf", "Flow", "1.0", vec![],
        );
        storage.save_definition(&ctx, &definition).await.unwrap();
        let execution_id = storage
            .create_execution(&ctx, "wf", "1.0", serde_json::json!({}), Default::default())
            .await
            .unwrap();
        let service = dashboard_with_workflows(Some(storage));

        let listed = service
            .get_workflows(workflows_request("t", "ns"))
            .await
            .unwrap()
            .into_inner()
            .workflows;

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].execution.as_ref().unwrap().execution_id, execution_id);
        assert_eq!(listed[0].definition.as_ref().unwrap().name, "Flow");
    }

    /// A storage with `count` PENDING executions of definitions `wf-a` and `wf-b`, alternating,
    /// in scope `t`/`ns`; returns the storage and the execution ids in creation order.
    async fn storage_with_executions(count: usize) -> (Arc<SqlWorkflowStorage>, Vec<(String, String)>) {
        let storage = Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        let ctx = plexspaces_actor::RequestContext::new_without_auth("t".into(), "ns".into());
        let mut created = Vec::new();
        for definition_id in ["wf-a", "wf-b"] {
            let definition = plexspaces_workflow::storage::definition_codec::make_workflow_definition(
                definition_id, "Flow", "1.0", vec![],
            );
            storage.save_definition(&ctx, &definition).await.unwrap();
        }
        for index in 0..count {
            let definition_id = if index % 2 == 0 { "wf-a" } else { "wf-b" };
            let id = storage
                .create_execution(&ctx, definition_id, "1.0", serde_json::json!({}), Default::default())
                .await
                .unwrap();
            created.push((definition_id.to_string(), id));
        }
        (storage, created)
    }

    fn workflows_page(page_size: i32, page_token: &str, definition_id: &str) -> Request<GetWorkflowsRequest> {
        let mut request = workflows_request("t", "ns");
        let body = request.get_mut();
        body.page_size = page_size;
        body.page_token = page_token.to_string();
        body.definition_id = definition_id.to_string();
        request
    }

    #[tokio::test]
    async fn workflows_page_by_keyset_token_and_the_last_page_has_none() {
        let (storage, created) = storage_with_executions(5).await;
        let service = dashboard_with_workflows(Some(storage));

        let mut seen = Vec::new();
        let mut sizes = Vec::new();
        let mut token = String::new();
        loop {
            let response = service.get_workflows(workflows_page(2, &token, "")).await.unwrap().into_inner();
            sizes.push(response.workflows.len());
            seen.extend(
                response.workflows.iter().map(|w| w.execution.as_ref().unwrap().execution_id.clone()),
            );
            assert!(response.workflows.iter().all(|w| w.definition.is_some()), "definitions are paired");
            token = response.next_page_token;
            if token.is_empty() {
                break;
            }
        }
        assert_eq!(sizes, vec![2, 2, 1]);
        assert_eq!(seen, created.iter().map(|(_, id)| id.clone()).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn workflows_filtered_by_definition_come_in_full_pages() {
        let (storage, created) = storage_with_executions(8).await;
        let service = dashboard_with_workflows(Some(storage));

        let mut seen = Vec::new();
        let mut sizes = Vec::new();
        let mut token = String::new();
        loop {
            let response = service.get_workflows(workflows_page(3, &token, "wf-b")).await.unwrap().into_inner();
            sizes.push(response.workflows.len());
            seen.extend(
                response.workflows.iter().map(|w| w.execution.as_ref().unwrap().execution_id.clone()),
            );
            token = response.next_page_token;
            if token.is_empty() {
                break;
            }
        }
        let expected: Vec<String> =
            created.iter().filter(|(d, _)| d == "wf-b").map(|(_, id)| id.clone()).collect();
        assert_eq!(seen, expected, "every match once");
        // Four wf-b executions: the filter runs in the query, so pages are full except the last
        assert_eq!(sizes, vec![3, 1]);
    }

    #[tokio::test]
    async fn workflow_page_sizes_are_clamped_and_bad_or_foreign_tokens_are_invalid_arguments() {
        let (storage, _) = storage_with_executions(3).await;
        let service = dashboard_with_workflows(Some(storage));

        for page_size in [0, 1000, 1001, i32::MAX] {
            let response = service.get_workflows(workflows_page(page_size, "", "")).await.unwrap();
            assert_eq!(response.into_inner().workflows.len(), 3, "page_size {page_size}");
        }
        let negative = service.get_workflows(workflows_page(-1, "", "")).await.unwrap_err();
        assert_eq!(negative.code(), tonic::Code::InvalidArgument);

        let token = service
            .get_workflows(workflows_page(1, "", ""))
            .await
            .unwrap()
            .into_inner()
            .next_page_token;
        assert!(!token.is_empty());
        let garbage = service.get_workflows(workflows_page(1, "garbage", "")).await.unwrap_err();
        assert_eq!(garbage.code(), tonic::Code::InvalidArgument);
        // The token of scope t/ns, presented by another tenant
        let mut foreign = workflows_page(1, &token, "");
        foreign.metadata_mut().insert("x-tenant-id", "other".parse().unwrap());
        let refused = service.get_workflows(foreign).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(refused.message().contains("another tenant"), "{}", refused.message());
    }

    #[tokio::test]
    async fn a_storage_failure_reaches_the_caller_as_a_generic_error() {
        // A database file without the workflow tables: every query fails with a message
        // naming the table and the driver
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("empty.db");
        let storage = SqlWorkflowStorage::new_sqlite(path.to_str().unwrap()).await.unwrap();
        let service = dashboard_with_workflows(Some(Arc::new(storage)));

        let error = service.get_workflows(workflows_request("t", "ns")).await.unwrap_err();

        assert_eq!(error.code(), tonic::Code::Internal);
        assert_eq!(error.message(), "Failed to list workflow executions");
    }

    fn metrics_request(tenant: Option<&str>) -> Request<GetDashboardMetricsRequest> {
        let mut request = Request::new(GetDashboardMetricsRequest {
            include_prometheus_text: true,
            // A forged filter must not widen the view.
            label_filter: [("tenant_id".to_string(), "tenant-b".to_string())].into(),
            ..Default::default()
        });
        // The layer's marker says whether it authenticated: it did for a request with a tenant.
        request
            .extensions_mut()
            .insert(plexspaces_actor::AuthLayerApplied::new(tenant.is_some()));
        if let Some(tenant) = tenant {
            request.metadata_mut().insert("x-tenant-id", tenant.parse().unwrap());
            request.metadata_mut().insert("x-allowed-namespaces", "*".parse().unwrap());
        }
        request
    }

    #[tokio::test]
    async fn dashboard_metrics_show_a_tenant_only_its_own_series() {
        let service = dashboard_over(false).await;
        let response = service
            .get_dashboard_metrics(metrics_request(Some("tenant-a")))
            .await
            .unwrap()
            .into_inner();
        let tenants: Vec<_> = response.metrics.iter().map(|m| m.labels["tenant_id"].as_str()).collect();
        assert_eq!(tenants, ["tenant-a"]);
        assert!(response.prometheus_text.contains("tenant-a"));
        for hidden in ["tenant-b", "node_up"] {
            assert!(!response.prometheus_text.contains(hidden), "{}", response.prometheus_text);
        }
    }

    #[tokio::test]
    async fn dashboard_metrics_need_a_verified_tenant_when_auth_is_on() {
        let service = dashboard_over(false).await;
        let denied = service.get_dashboard_metrics(metrics_request(None)).await.unwrap_err();
        assert_eq!(denied.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn dashboard_metrics_of_an_open_node_are_the_whole_recorder() {
        let service = dashboard_over(true).await;
        let mut request = metrics_request(None);
        request.get_mut().label_filter.clear();
        let response = service.get_dashboard_metrics(request).await.unwrap().into_inner();
        assert_eq!(response.metrics.len(), 3);
        assert_eq!(response.prometheus_text, EXPOSITION);
    }

    #[test]
    fn tenant_scope_is_the_verified_tenant_for_non_admins() {
        let verified = || Some("tenant-a".to_string());
        for requested in ["", "tenant-a"] {
            let scope = DashboardServiceImpl::resolve_tenant_scope(requested, false, verified());
            assert_eq!(scope.unwrap().as_deref(), Some("tenant-a"));
        }
        let denied = DashboardServiceImpl::resolve_tenant_scope("tenant-b", false, verified());
        assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
    }

    #[test]
    fn non_admin_without_a_verified_tenant_is_unauthenticated() {
        for verified in [None, Some(String::new())] {
            let scope = DashboardServiceImpl::resolve_tenant_scope("", false, verified);
            assert_eq!(scope.unwrap_err().code(), tonic::Code::Unauthenticated);
        }
    }

    #[test]
    fn system_scope_may_name_a_tenant_or_see_all() {
        let verified = || Some("tenant-a".to_string());
        let named = DashboardServiceImpl::resolve_tenant_scope("tenant-b", true, verified());
        assert_eq!(named.unwrap().as_deref(), Some("tenant-b"));
        let all = DashboardServiceImpl::resolve_tenant_scope("", true, verified());
        assert_eq!(all.unwrap(), None);
    }

    #[tokio::test]
    async fn test_pagination() {
        let items: Vec<i32> = (0..100).collect();
        let page_request = Some(PageRequest {
            offset: 0,
            limit: 10,
            filter: String::new(),
            order_by: String::new(),
            request_id: ulid::Ulid::new().to_string(),
        });

        let (paginated, page_response) =
            DashboardServiceImpl::apply_pagination(items, page_request).unwrap();

        assert_eq!(paginated.len(), 10);
        assert_eq!(paginated[0], 0);
        assert_eq!(paginated[9], 9);
        assert_eq!(page_response.total_size, 100);
        assert_eq!(page_response.offset, 0);
        assert_eq!(page_response.limit, 10);
        assert!(page_response.has_next);
    }

    #[tokio::test]
    async fn test_pagination_last_page() {
        let items: Vec<i32> = (0..15).collect();
        let page_request = Some(PageRequest {
            offset: 10,
            limit: 10,
            filter: String::new(),
            order_by: String::new(),
            request_id: ulid::Ulid::new().to_string(),
        });

        let (paginated, page_response) =
            DashboardServiceImpl::apply_pagination(items, page_request).unwrap();

        assert_eq!(paginated.len(), 5);
        assert_eq!(paginated[0], 10);
        assert_eq!(page_response.total_size, 15);
        assert_eq!(page_response.offset, 10);
        assert_eq!(page_response.limit, 10);
        assert!(!page_response.has_next);
    }

    #[test]
    fn test_actor_namespace_is_read_from_structured_actor_id() {
        let actor_id =
            ActorId::from_canonical("actor//worker::tenant-a@node").expect("canonical actor id");
        assert_eq!(actor_id.namespace(), "tenant-a");

        let actor_id2 =
            ActorId::from_canonical("actor//worker::default@node").expect("canonical actor id");
        assert_eq!(actor_id2.namespace(), "default");
    }

    #[tokio::test]
    async fn test_default_since() {
        let since = DashboardServiceImpl::default_since();
        let now = Utc::now();
        let since_dt = DateTime::<Utc>::from_timestamp(since.seconds, since.nanos as u32).unwrap();

        // Should be approximately 24 hours ago
        let diff = now.signed_duration_since(since_dt);
        let hours = diff.num_hours();
        assert!(hours >= 23 && hours <= 25);
    }

    #[test]
    fn test_is_local_node_empty_node_id_is_local() {
        // Empty node_id always routes locally
        assert!(DashboardServiceImpl::is_local_node_id("local-node", ""));
    }

    #[test]
    fn test_is_local_node_matching_is_local() {
        assert!(DashboardServiceImpl::is_local_node_id(
            "my-node-123",
            "my-node-123"
        ));
    }

    #[test]
    fn test_is_local_node_different_id_is_remote() {
        assert!(!DashboardServiceImpl::is_local_node_id("node-a", "node-b"));
    }

    #[test]
    fn test_is_local_node_keyword_local() {
        assert!(DashboardServiceImpl::is_local_node_id(
            "any-node-id",
            "local"
        ));
    }

    const LOCAL_NODE: &str = "local-node";
    const PEER_NODE: &str = "peer-node";

    /// A dashboard over a real locator whose node is `LOCAL_NODE`, with `PEER_NODE` known to
    /// the node registry but absent from the object registry the dashboard reads, so asking
    /// for the peer's metrics fails at once instead of dialing out.
    async fn dashboard_of_a_node_with_a_peer(auth_disabled: bool) -> DashboardServiceImpl {
        dashboard_of_a_clustered_node_with_a_peer(auth_disabled, "").await
    }

    /// [`dashboard_of_a_node_with_a_peer`] for a local node of cluster `cluster_name` (none when
    /// empty); the node registry lists only the nodes of the local cluster.
    async fn dashboard_of_a_clustered_node_with_a_peer(
        auth_disabled: bool,
        cluster_name: &str,
    ) -> DashboardServiceImpl {
        use crate::node_registry::{NodeRegistry, NodeRegistryRuntimeConfig};
        use plexspaces_actor::{NodeRegistryTrait as _};
        use plexspaces_proto::node::v1::{NodeConfig, NodeRegistration, NodeRole};

        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(auth_disabled).unwrap();
        locator
            .register_node_config(NodeConfig {
                id: LOCAL_NODE.to_string(),
                cluster_name: cluster_name.to_string(),
                ..Default::default()
            })
            .await;
        locator
            .register_object_registry(plexspaces_actor::in_memory_object_registry().await)
            .await;
        let node_registry = Arc::new(NodeRegistry::new(
            plexspaces_actor::in_memory_object_registry().await,
            LOCAL_NODE.to_string(),
            String::new(),
            NodeRegistryRuntimeConfig {
                gossip_enabled: false,
                ..NodeRegistryRuntimeConfig::default()
            },
            Some(locator.clone() as Arc<dyn ServiceLocatorTrait>),
            Arc::new(plexspaces_common::SystemClock),
        ));
        node_registry
            .register_node(
                &plexspaces_actor::RequestContext::system_admin(),
                plexspaces_proto::node::v1::NodeRegistration {
                    node_id: PEER_NODE.to_string(),
                    node_address: "http://peer:9000".to_string(),
                    node_role: NodeRole::NodeRoleFull as i32,
                    ..NodeRegistration::default()
                },
            )
            .await
            .unwrap();
        locator.register_node_registry(node_registry).await;
        plain_dashboard(
            locator as Arc<dyn ServiceLocatorTrait>,
            None,
            tokio::time::Instant::now(),
        )
    }

    #[tokio::test]
    async fn a_node_table_larger_than_one_page_is_resource_exhausted_not_truncated() {
        use plexspaces_proto::node::v1::{NodeRegistration, NodeRole};

        let service = dashboard_of_a_node_with_a_peer(true).await;
        assert_eq!(service.registered_nodes().await.unwrap().len(), 1);
        let registry = service.service_locator.get_node_registry().await.expect("node registry");
        let ctx = plexspaces_actor::RequestContext::system_admin();
        for n in 0..plexspaces_common::MAX_PAGE_SIZE {
            let registration = NodeRegistration {
                node_id: format!("extra-{n:04}"),
                node_address: format!("http://extra-{n}:9000"),
                node_role: NodeRole::NodeRoleFull as i32,
                ..NodeRegistration::default()
            };
            registry.register_node(&ctx, registration).await.unwrap();
        }

        let status = service.registered_nodes().await.unwrap_err();

        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert_eq!(status.message(), "the node table is too large to list");
    }

    #[tokio::test]
    async fn more_thin_rows_than_one_page_do_not_break_the_full_node_read() {
        use plexspaces_proto::node::v1::{NodeRegistration, NodeRole};

        let service = dashboard_of_a_node_with_a_peer(true).await;
        let registry = service.service_locator.get_node_registry().await.expect("node registry");
        let ctx = plexspaces_actor::RequestContext::system_admin();
        for n in 0..=plexspaces_common::MAX_PAGE_SIZE {
            let id = format!("thin:tenant-a:c{n:04}");
            let registration = NodeRegistration {
                node_address: format!("ws://{id}"),
                node_id: id,
                node_role: NodeRole::NodeRoleThin as i32,
                ..NodeRegistration::default()
            };
            registry.register_node(&ctx, registration).await.unwrap();
        }

        let full_nodes = service.registered_nodes().await.unwrap();

        assert_eq!(full_nodes.len(), 1, "only the peer is a full node");
    }

    /// The `system_metrics` that `GetNodeDashboard` returns for `node_id`, asked by `tenant`
    /// (no tenant header when `None`).
    async fn system_metrics_of(
        service: &DashboardServiceImpl,
        node_id: &str,
        tenant: Option<&str>,
    ) -> plexspaces_proto::metrics::v1::SystemMetrics {
        let mut request = Request::new(GetNodeDashboardRequest {
            node_id: node_id.to_string(),
            ..Default::default()
        });
        request
            .extensions_mut()
            .insert(plexspaces_actor::AuthLayerApplied::new(tenant.is_some()));
        if let Some(tenant) = tenant {
            request.metadata_mut().insert("x-tenant-id", tenant.parse().unwrap());
        }
        service
            .get_node_dashboard(request)
            .await
            .expect("node dashboard")
            .into_inner()
            .system_metrics
            .expect("system_metrics is always present")
    }

    fn has_no_host_figures(metrics: &plexspaces_proto::metrics::v1::SystemMetrics) -> bool {
        metrics.cpu.is_none()
            && metrics.memory.is_none()
            && metrics.disk.is_none()
            && metrics.network.is_none()
    }

    #[tokio::test]
    async fn the_local_node_row_reports_the_uptime_of_the_service_and_a_tenant_keeps_it() {
        let service = dashboard_of_a_node_with_a_peer(true).await;
        // Paused only after the setup, which needs real time for its in-memory databases.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(90)).await;

        let metrics = service.node_to_proto().await.unwrap().metrics.expect("local metrics");

        assert!(metrics.uptime_seconds >= 90, "{}", metrics.uptime_seconds);
        let tenant_view = tenant_view_of_node_metrics(metrics.clone());
        assert_eq!(tenant_view.uptime_seconds, metrics.uptime_seconds);
        assert!(tenant_view.memory_used_bytes > 0, "the process's own memory is shown");
    }

    /// A local-node dashboard over `sampler` whose node started at `started_at`.
    async fn local_dashboard(
        sampler: Arc<crate::host_metrics::HostMetricsSampler>,
        started_at: tokio::time::Instant,
    ) -> DashboardServiceImpl {
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(true).unwrap();
        locator
            .register_node_config(plexspaces_proto::node::v1::NodeConfig {
                id: LOCAL_NODE.to_string(),
                ..Default::default()
            })
            .await;
        DashboardServiceImpl::with_health_reporter(
            locator as Arc<dyn ServiceLocatorTrait>,
            Arc::new(NoHealth),
            sampler,
            crate::node_service::tests::test_samplers().1,
            None,
            started_at, std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn instances_given_the_same_start_instant_report_the_same_uptime() {
        let started_at = tokio::time::Instant::now();
        let first = local_dashboard(Arc::default(), started_at).await;
        tokio::time::advance(std::time::Duration::from_secs(90)).await;
        let second = local_dashboard(Arc::default(), started_at).await;

        let first = first.node_to_proto().await.unwrap().metrics.expect("local metrics");
        let second = second.node_to_proto().await.unwrap().metrics.expect("local metrics");

        assert_eq!(first.uptime_seconds, 90);
        assert_eq!(second.uptime_seconds, 90);
    }

    #[tokio::test(start_paused = true)]
    async fn the_local_node_available_memory_is_the_samplers_unused_memory() {
        use crate::host_metrics::{HostReading, HostMetricsSampler, MemoryReading};
        const GB: u64 = 1024 * 1024 * 1024;
        let sampler = Arc::new(HostMetricsSampler::with_source(|_| HostReading {
            taken_at: std::time::Duration::from_secs(1),
            cpu_usage_percent: None,
            load_average: None,
            memory: MemoryReading {
                total_bytes: 16 * GB,
                used_bytes: 4 * GB,
                free_bytes: GB,
            },
            mounts: Vec::new(),
            network_received_bytes: 0,
            network_sent_bytes: 0,
        }));
        let service = local_dashboard(sampler, tokio::time::Instant::now()).await;

        let metrics = service.node_to_proto().await.unwrap().metrics.expect("local metrics");

        assert_eq!(metrics.memory_available_bytes, 12 * GB);
    }

    #[tokio::test]
    async fn system_scope_on_the_local_node_returns_host_values() {
        let service = dashboard_of_a_node_with_a_peer(true).await;

        let metrics = system_metrics_of(&service, LOCAL_NODE, None).await;

        let memory = metrics.memory.expect("host memory in system scope");
        assert!(memory.total_mb > 0);
        assert!(memory.used_mb <= memory.total_mb);
        let components = metrics.components.expect("components");
        assert!(
            !components.active_actors_by_type.contains_key("standard"),
            "no placeholder actor type"
        );
    }

    #[tokio::test]
    async fn tenant_scope_gets_only_actor_counts_never_host_values() {
        let service = dashboard_of_a_node_with_a_peer(false).await;

        let metrics = system_metrics_of(&service, LOCAL_NODE, Some("tenant-a")).await;

        assert!(has_no_host_figures(&metrics));
        assert!(metrics.components.is_some());
        assert!(metrics.timestamp.is_some());
    }

    #[tokio::test]
    async fn a_remote_node_never_shows_this_machines_host_values() {
        let service = dashboard_of_a_node_with_a_peer(true).await;

        let metrics = system_metrics_of(&service, PEER_NODE, None).await;

        assert!(has_no_host_figures(&metrics));
        assert!(metrics.components.is_some());
    }

    #[tokio::test]
    async fn a_tenant_asking_for_a_remote_node_gets_no_host_values_either() {
        let service = dashboard_of_a_node_with_a_peer(false).await;

        let metrics = system_metrics_of(&service, PEER_NODE, Some("tenant-a")).await;

        assert!(has_no_host_figures(&metrics));
        assert!(metrics.components.is_some());
    }

    /// A dashboard with the node-wide samplers of a test node and no health detail.
    fn plain_dashboard(
        locator: Arc<dyn ServiceLocatorTrait>,
        workflow_storage: Option<Arc<dyn WorkflowStorage>>,
        started_at: tokio::time::Instant,
    ) -> DashboardServiceImpl {
        dashboard_exposing(locator, workflow_storage, started_at, "")
    }

    /// [`plain_dashboard`] whose metrics service exposes `exposition`.
    fn dashboard_exposing(
        locator: Arc<dyn ServiceLocatorTrait>,
        workflow_storage: Option<Arc<dyn WorkflowStorage>>,
        started_at: tokio::time::Instant,
        exposition: &'static str,
    ) -> DashboardServiceImpl {
        let (host_metrics, process_sampler) = crate::node_service::tests::test_samplers();
        DashboardServiceImpl::with_health_reporter(
            locator,
            Arc::new(NoHealth),
            host_metrics,
            process_sampler,
            workflow_storage,
            started_at,
            Arc::new(plexspaces_actor::FixedMetricsText(exposition)),
        )
    }

    struct NoHealth;

    #[async_trait::async_trait]
    impl super::service::HealthReporterAccess for NoHealth {
        async fn get_detailed_health(
            &self,
            _include_non_critical: bool,
        ) -> plexspaces_proto::system::v1::DetailedHealthCheck {
            plexspaces_proto::system::v1::DetailedHealthCheck::default()
        }
    }

    #[test]
    fn dashboard_and_system_service_share_the_injected_sampler() {
        let sampler = Arc::new(crate::host_metrics::HostMetricsSampler::default());
        let locator: Arc<dyn ServiceLocatorTrait> =
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new());
        let dashboard = DashboardServiceImpl::with_health_reporter(
            locator,
            Arc::new(NoHealth),
            sampler.clone(),
            crate::node_service::tests::test_samplers().1,
            None,
            tokio::time::Instant::now(), std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
        );
        let (reporter, _) = plexspaces_actor::PlexSpacesHealthReporter::with_config(
            plexspaces_proto::system::v1::HealthProbeConfig::default(),
        );
        let system = crate::system_service::SystemServiceImpl::new(
            Arc::new(reporter),
            sampler.clone(),
            crate::system_service::tests::shutdown_recorder(),
        );

        assert!(Arc::ptr_eq(&dashboard.host_metrics, &sampler));
        assert!(Arc::ptr_eq(&system.host_metrics, &sampler));
    }

    // ---- Namespace authorization of the dashboard views ----
    //
    // Callers {restricted, wildcard, tenant admin, no claim, delegated} x {own, other, empty}
    // through the real service entry points (the system scope is the open-node tests above).

    use plexspaces_actor::namespace_test_callers::{
        assert_outcome, request, request_in, Caller, Case, CALLERS,
    };
    use plexspaces_proto::dashboard::v1::{
        GetActorsRequest, GetApplicationsRequest, GetBlobPresignedUrlRequest, GetBlobsRequest,
        GetKeyValuesRequest, GetObjectsRequest, GetTupleSpacesRequest,
    };
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use tonic::Code;

    /// A dashboard over an authenticating node whose object registry holds four applications:
    /// `billing` in `ns-a`, one NAMED `ns-a` that is registered in `ns-b` (the name is not the
    /// namespace), `ledger` in `ns-b`, and one of another tenant in `ns-a`.
    async fn dashboard_with_applications() -> DashboardServiceImpl {
        dashboard_over_applications(false).await
    }

    /// The same registry on a node whose authentication switch is frozen to `auth_disabled`.
    async fn dashboard_over_applications(auth_disabled: bool) -> DashboardServiceImpl {
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(auth_disabled).unwrap();
        let registry = plexspaces_actor::in_memory_object_registry().await;
        for (name, tenant, namespace) in [
            ("billing", "t1", "ns-a"),
            ("ns-a", "t1", "ns-b"),
            ("ledger", "t1", "ns-b"),
            ("stranger", "t2", "ns-a"),
        ] {
            let scope = plexspaces_actor::RequestContext::new_without_auth(
                tenant.to_string(),
                namespace.to_string(),
            );
            registry
                .register(
                    &scope,
                    ObjectRegistration {
                        object_type: ObjectType::ObjectTypeApplication as i32,
                        object_id: format!("{name}@node-1"),
                        object_name: name.to_string(),
                        version: "1".to_string(),
                        tenant_id: tenant.to_string(),
                        namespace: namespace.to_string(),
                        node_id: "node-1".to_string(),
                        grpc_address: "http://node-1:9000".to_string(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        locator.register_object_registry(registry).await;
        plain_dashboard(
            locator as Arc<dyn ServiceLocatorTrait>,
            None,
            tokio::time::Instant::now(),
        )
    }

    /// The registered `(application name, namespace)` of the tenant `t1` in
    /// `dashboard_over_applications`.
    const TENANT_APPLICATIONS: [(&str, &str); 3] =
        [("billing", "ns-a"), ("ns-a", "ns-b"), ("ledger", "ns-b")];

    /// The application names `caller` sees, sorted, from the shared table of what each caller
    /// sees of a namespace (`Caller::visible`), never from a table of its own.
    fn visible_names(caller: &Caller) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = TENANT_APPLICATIONS
            .iter()
            .filter(|(_, namespace)| !caller.visible(&[*namespace]).is_empty())
            .map(|(name, _)| *name)
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn applications_are_filtered_by_the_registered_namespace_for_every_caller() {
        let service = dashboard_with_applications().await;
        for caller in &CALLERS {
            let listed = service
                .get_applications(request(caller, Case::Empty, GetApplicationsRequest::default()))
                .await
                .unwrap_or_else(|status| panic!("{}: {status}", caller.name))
                .into_inner();
            let names: Vec<_> = listed.applications.iter().map(|a| a.name.as_str()).collect();
            assert_eq!(names, visible_names(caller), "{}", caller.name);
            // The row carries the REGISTERED namespace, and the page counts visible rows only.
            for app in &listed.applications {
                let expected = if app.name == "billing" { "ns-a" } else { "ns-b" };
                assert_eq!(app.namespace, expected, "{}", caller.name);
                assert_eq!(app.tenant_id, "t1", "{}: another tenant's row leaked", caller.name);
            }
            assert_eq!(
                listed.page.unwrap().total_size as usize,
                visible_names(caller).len(),
                "{}",
                caller.name
            );
        }
    }

    #[tokio::test]
    async fn a_requested_application_namespace_is_authorized_not_answered_empty() {
        let service = dashboard_with_applications().await;
        for caller in &CALLERS {
            for case in Case::ALL {
                let message = GetApplicationsRequest {
                    namespace: case.body().to_string(),
                    ..Default::default()
                };
                let result = service.get_applications(request(caller, case, message)).await;
                // An empty namespace names nothing: the list filters instead of refusing.
                let denied = !case.body().is_empty() && caller.is_denied(case);
                assert_outcome(&format!("{} {case:?}", caller.name), result, denied, &[Code::Ok]);
            }
        }
    }

    #[tokio::test]
    async fn objects_are_filtered_in_the_registry_query_for_every_caller() {
        let service = dashboard_with_applications().await;
        for caller in &CALLERS {
            let listed = service
                .get_objects(request(caller, Case::Empty, GetObjectsRequest::default()))
                .await
                .unwrap_or_else(|status| panic!("{}: {status}", caller.name))
                .into_inner();
            let mut ids: Vec<_> = listed.objects.iter().map(|o| o.object_name.as_str()).collect();
            ids.sort();
            assert_eq!(ids, visible_names(caller), "{}", caller.name);
            let page = listed.page.unwrap();
            assert!(!page.has_next, "{}", caller.name);
            assert!(!page.total_size_known, "a registry listing does not count its rows");
        }
        for caller in &CALLERS {
            for case in Case::ALL {
                let message = GetObjectsRequest {
                    namespace: case.body().to_string(),
                    ..Default::default()
                };
                let result = service.get_objects(request(caller, case, message)).await;
                let denied = !case.body().is_empty() && caller.is_denied(case);
                assert_outcome(&format!("{} {case:?}", caller.name), result, denied, &[Code::Ok]);
            }
        }
    }

    #[tokio::test]
    async fn the_system_scope_of_an_open_node_lists_every_namespace_and_tenant() {
        let service = dashboard_over_applications(true).await;

        // No marker and no identity: on a node without authentication nothing needs proving,
        // and the caller is the operator (the system scope), so the list filters nothing.
        let listed = service
            .get_objects(tonic::Request::new(GetObjectsRequest::default()))
            .await
            .unwrap()
            .into_inner();

        let mut names: Vec<_> = listed.objects.iter().map(|o| o.object_name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["billing", "ledger", "ns-a", "stranger"]);
    }

    #[tokio::test]
    async fn service_links_come_from_the_live_catalog_only() {
        use plexspaces_proto::dashboard::v1::GetServiceLinksRequest;
        use plexspaces_proto::node::v1::{RuntimeConfig, ServiceLinkConfig};
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(true).unwrap();
        locator
            .register_runtime_config(RuntimeConfig {
                service_links: vec![ServiceLinkConfig {
                    name: "payments".to_string(),
                    base_url: "https://payments.example.com".to_string(),
                    api_key_env_var: Some("PAYMENTS_API_KEY".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .await;
        let service = plain_dashboard(
            locator as Arc<dyn ServiceLocatorTrait>,
            None,
            tokio::time::Instant::now(),
        );

        let shown = service
            .get_service_links(tonic::Request::new(GetServiceLinksRequest::default()))
            .await
            .unwrap()
            .into_inner();

        assert!(shown.service_links.is_empty(), "the static configuration is not a source");
    }

    /// A dashboard over an authenticating node with nothing registered: every view that is not
    /// refused for the namespace ends in one of the "not available" statuses.
    fn bare_dashboard() -> DashboardServiceImpl {
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(false).unwrap();
        plain_dashboard(
            locator as Arc<dyn ServiceLocatorTrait>,
            None,
            tokio::time::Instant::now(),
        )
    }

    #[tokio::test]
    async fn point_views_refuse_a_namespace_the_caller_does_not_hold_before_reading_anything() {
        let service = bare_dashboard();
        for caller in &CALLERS {
            for case in Case::ALL {
                let label = format!("{} {case:?}", caller.name);
                // Body namespace beats the header (header is `ns-a` for Own and Other).
                let key_values = service
                    .get_key_values(request(
                        caller,
                        case,
                        GetKeyValuesRequest {
                            namespace: case.body().to_string(),
                            ..Default::default()
                        },
                    ))
                    .await;
                assert_outcome(&format!("kv {label}"), key_values, caller.is_denied(case), &[Code::Unavailable]);

                // The tuple space falls back to `default` when neither names one; that one is
                // authorized like any other.
                let tuples = service
                    .get_tuple_spaces(request(
                        caller,
                        case,
                        GetTupleSpacesRequest {
                            namespace: case.body().to_string(),
                            ..Default::default()
                        },
                    ))
                    .await;
                assert_outcome(&format!("tuples {label}"), tuples, caller.is_denied(case), &[Code::Unavailable]);

                // Blobs and workflows take their namespace from the header only.
                let blobs = service
                    .get_blobs(request_in(caller, case.body(), GetBlobsRequest::default()))
                    .await;
                assert_outcome(&format!("blobs {label}"), blobs, caller.is_denied(case), &[Code::Unavailable]);
                let presigned = service
                    .get_blob_presigned_url(request_in(
                        caller,
                        case.body(),
                        GetBlobPresignedUrlRequest::default(),
                    ))
                    .await;
                assert_outcome(&format!("presigned {label}"), presigned, caller.is_denied(case), &[Code::Unavailable]);
                let workflows = service
                    .get_workflows(request_in(caller, case.body(), GetWorkflowsRequest::default()))
                    .await;
                assert_outcome(
                    &format!("workflows {label}"),
                    workflows,
                    caller.is_denied(case),
                    &[Code::FailedPrecondition],
                );
            }
        }
    }

    #[tokio::test]
    async fn the_actor_list_refuses_a_requested_namespace_the_caller_does_not_hold() {
        let service = bare_dashboard();
        for caller in &CALLERS {
            for case in Case::ALL {
                let message = GetActorsRequest {
                    namespace: case.body().to_string(),
                    ..Default::default()
                };
                let result = service.get_actors(request(caller, case, message)).await;
                // No actor registry on this node: a request that passes the namespace check
                // reaches that error.
                let denied = !case.body().is_empty() && caller.is_denied(case);
                assert_outcome(&format!("{} {case:?}", caller.name), result, denied, &[Code::Internal]);
            }
        }
    }

    #[tokio::test]
    async fn a_request_that_skipped_the_authentication_layer_is_unauthenticated() {
        let service = bare_dashboard();
        // Marker absent on a node that authenticates.
        let mut skipped = request(&CALLERS[0], Case::Own, GetApplicationsRequest::default());
        skipped.extensions_mut().remove::<plexspaces_actor::AuthLayerApplied>();
        assert_eq!(service.get_applications(skipped).await.unwrap_err().code(), Code::Unauthenticated);

        // A marker that says the layer was off cannot weaken a node that authenticates: the
        // stricter of the two wins, so a request without a tenant is still refused.
        let mut open = Request::new(GetApplicationsRequest::default());
        open.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(false));
        assert_eq!(service.get_applications(open).await.unwrap_err().code(), Code::Unauthenticated);
    }

    #[test]
    fn actor_counts_follow_the_namespaces_the_caller_may_see() {
        use super::counts::TenantVisibility;
        let restricted = granted_scope("t1", "ns-a");
        let visibility = TenantVisibility {
            system_scope: false,
            tenant_id: Some("t1"),
            caller: &restricted,
        };
        assert!(visibility.counts("t1", "ns-a"));
        assert!(!visibility.counts("t1", "ns-b"), "another namespace");
        assert!(!visibility.counts("t2", "ns-a"), "another tenant");
        assert!(!visibility.counts("t1", ""), "the empty namespace needs a wildcard");

        let open = plexspaces_actor::RequestContext::system_admin();
        let everything = TenantVisibility {
            system_scope: true,
            tenant_id: None,
            caller: &open,
        };
        assert!(everything.counts("t2", "ns-b"));
        assert!(everything.counts("t2", ""));
    }

    /// Sender of a registered test actor; registration only reads its tenant.
    struct IdleSender(String);

    #[async_trait::async_trait]
    impl plexspaces_actor::MessageSender for IdleSender {
        async fn tell(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            _message: plexspaces_proto::common::v1::Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }

        fn tenant_id(&self) -> Option<&str> {
            Some(&self.0)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Registers `count` actors of `actor_type` in `(tenant, namespace)` of `registry`.
    async fn register_typed_actors(
        registry: &plexspaces_actor::ActorRegistry,
        (tenant, namespace, actor_type): (&str, &str, &str),
        count: usize,
    ) {
        let ctx = plexspaces_actor::RequestContext::new_without_auth(
            tenant.to_string(),
            namespace.to_string(),
        );
        for index in 0..count {
            let actor_id =
                ActorId::from_canonical(&format!("actor//{actor_type}-{index}::{namespace}@n1"))
                    .expect("canonical actor id");
            registry
                .register_actor(
                    &ctx,
                    plexspaces_actor::ActorRegistrationParams {
                        actor_id,
                        sender: Arc::new(IdleSender(tenant.to_string())),
                        actor_type: actor_type.to_string(),
                        config: None,
                        instance: None,
                        behavior_kind: None,
                    },
                )
                .await.unwrap();
        }
    }

    #[tokio::test]
    async fn actors_are_counted_per_type_for_the_tenant_and_namespaces_the_caller_sees() {
        use super::counts::{count_actors_by_type, TenantVisibility};
        let registry = plexspaces_actor::ActorRegistry::new(
            "n1".to_string(),
            plexspaces_actor::in_memory_object_registry().await,
            Arc::new(plexspaces_actor::NoMetricScopes),
        );
        for (scope, count) in [
            (("t1", "ns-a", "worker"), 2),
            (("t1", "ns-b", "worker"), 1),
            (("t1", "ns-a", "cache"), 1),
            (("t2", "ns-a", "worker"), 4),
        ] {
            register_typed_actors(&registry, scope, count).await;
        }

        let restricted = granted_scope("t1", "ns-a");
        let own = TenantVisibility {
            system_scope: false,
            tenant_id: Some("t1"),
            caller: &restricted,
        };
        let counted = count_actors_by_type(&registry, |tenant, namespace| own.counts(tenant, namespace)).await;
        assert_eq!(counted, HashMap::from([("worker".to_string(), 2), ("cache".to_string(), 1)]));

        let wildcard = granted_scope("t1", "*");
        let tenant_wide = TenantVisibility {
            system_scope: false,
            tenant_id: Some("t1"),
            caller: &wildcard,
        };
        let counted =
            count_actors_by_type(&registry, |tenant, namespace| tenant_wide.counts(tenant, namespace)).await;
        assert_eq!(counted, HashMap::from([("worker".to_string(), 3), ("cache".to_string(), 1)]));

        let operator = plexspaces_actor::RequestContext::system_admin();
        let everything = TenantVisibility {
            system_scope: true,
            tenant_id: None,
            caller: &operator,
        };
        let counted =
            count_actors_by_type(&registry, |tenant, namespace| everything.counts(tenant, namespace)).await;
        assert_eq!(counted, HashMap::from([("worker".to_string(), 7), ("cache".to_string(), 1)]));
    }

    // ---- Metrics ----

    const NAMESPACED_EXPOSITION: &str = "node_up 1\n\
        work_total{tenant_id=\"t1\",namespace=\"ns-a\"} 1\n\
        work_total{tenant_id=\"t1\",namespace=\"ns-b\"} 2\n\
        work_total{tenant_id=\"t2\",namespace=\"ns-a\"} 4\n\
        plexspaces_user_hits{tenant_id=\"t1\"} 8\n\
        agg_total{tenant_id=\"t1\"} 16\n";

    async fn dashboard_with_namespaced_series() -> DashboardServiceImpl {
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(false).unwrap();
        dashboard_exposing(
            locator as Arc<dyn ServiceLocatorTrait>,
            None,
            tokio::time::Instant::now(),
            NAMESPACED_EXPOSITION,
        )
    }

    /// `name{namespace}` of every sample, sorted.
    fn series_of(response: &plexspaces_proto::dashboard::v1::GetDashboardMetricsResponse) -> Vec<String> {
        let mut series: Vec<String> = response
            .metrics
            .iter()
            .map(|m| format!("{}/{}", m.name, m.labels.get("namespace").map_or("-", String::as_str)))
            .collect();
        series.sort();
        series
    }

    #[tokio::test]
    async fn dashboard_metrics_follow_the_namespaces_the_caller_may_see() {
        let service = dashboard_with_namespaced_series().await;
        for caller in &CALLERS {
            for case in Case::ALL {
                let message = GetDashboardMetricsRequest {
                    namespace: case.body().to_string(),
                    include_prometheus_text: true,
                    ..Default::default()
                };
                let result = service.get_dashboard_metrics(request(caller, case, message)).await;
                let denied = !case.body().is_empty() && caller.is_denied(case);
                let label = format!("{} {case:?}", caller.name);
                if denied {
                    assert_outcome(&label, result, true, &[]);
                    continue;
                }
                let response = result.unwrap_or_else(|status| panic!("{label}: {status}")).into_inner();
                let series = series_of(&response);
                let text = &response.prometheus_text;
                // Another tenant's series and the node-level ones never reach a caller.
                for hidden in ["t2", "node_up"] {
                    assert!(!text.contains(hidden), "{label}: {hidden} in {text}");
                }
                let tenant_wide = ["agg_total/-", "plexspaces_user_hits/-", "work_total/ns-a", "work_total/ns-b"];
                let expected: Vec<&str> = match (caller.name, case) {
                    ("restricted", Case::Own) => vec!["work_total/ns-a"],
                    // No namespace named: the namespaces it holds plus the tenant's user series.
                    ("restricted", _) => vec!["plexspaces_user_hits/-", "work_total/ns-a"],
                    ("no claim", _) => vec!["plexspaces_user_hits/-"],
                    (_, Case::Own) => vec!["work_total/ns-a"],
                    (_, Case::Other) => vec!["work_total/ns-b"],
                    _ => tenant_wide.to_vec(),
                };
                assert_eq!(series, expected, "{label}");
            }
        }
    }

    #[tokio::test]
    async fn the_peer_metrics_table_shows_a_restricted_caller_its_namespaces_only() {
        use crate::metrics_service::{
            install_metrics_recorder, MetricsServiceImpl, MetricsVisibility,
        };
        use plexspaces_proto::metrics::v1::{metrics_service_server::MetricsService, GetMetricsRequest};

        // The peer: a metrics service holding series of two namespaces of one tenant.
        let peer = MetricsServiceImpl::new(install_metrics_recorder(&Default::default()));
        for namespace in ["ns-a", "ns-b"] {
            metrics::counter!(
                "plexspaces_isolation_peer_total",
                "tenant_id" => "t1",
                "namespace" => namespace
            )
            .increment(1);
        }
        // What the dashboard sends the peer is a delegated call (wildcard grant) ...
        let mut delegated = Request::new(GetMetricsRequest {
            name_pattern: "plexspaces_isolation_peer*".to_string(),
            ..Default::default()
        });
        delegated.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        delegated.extensions_mut().insert(plexspaces_actor::AuthenticatedNodeCall::new(
            "node:dashboard",
            plexspaces_actor::NodeCallKind::Delegated,
        ));
        delegated.metadata_mut().insert("x-tenant-id", "t1".parse().unwrap());
        delegated.metadata_mut().insert("x-allowed-namespaces", "*".parse().unwrap());
        let answer = peer.get_metrics(delegated).await.unwrap().into_inner().metrics;
        assert_eq!(answer.len(), 2, "the peer answers with the whole tenant");

        // ... and the table the dashboard builds from that answer holds the rows of its own
        // restricted caller (a token holding `ns-a`, built from the headers the layer stamps).
        let visibility = MetricsVisibility::of_caller(&granted_scope("t1", "ns-a"));
        let table = super::metrics::peer_metrics_table(&visibility, "r1".to_string(), answer);
        let namespaces: Vec<_> = table.metrics.iter().map(|m| m.labels["namespace"].as_str()).collect();
        assert_eq!(namespaces, ["ns-a"]);
        assert_eq!(table.request_id, "r1");
    }

    // ---- Forwarded identity, service links, totals, open-node point views ----

    #[tokio::test]
    async fn what_a_peer_receives_is_a_delegated_call_for_the_callers_tenant_and_never_its_grant() {
        use plexspaces_actor::{NodeCallKind, NODE_CALL_KIND_HEADER};
        let service = bare_dashboard();
        for caller in &CALLERS {
            // A token without a grant cannot work in `ns-a` (building its caller already refuses
            // the header), so it names no namespace.
            let case = if caller.is_denied(Case::Own) { Case::Empty } else { Case::Own };
            let request = request(caller, case, GetApplicationsRequest::default());
            let (metadata, extensions, _) = request.into_parts();
            let built = service.dashboard_caller(&metadata, &extensions).await.unwrap();

            let outbound = DashboardServiceImpl::remote_metadata(&built);

            let label = caller.name;
            let kind = outbound.get(NODE_CALL_KIND_HEADER).and_then(|v| v.to_str().ok());
            assert_eq!(kind.and_then(NodeCallKind::parse), Some(NodeCallKind::Delegated), "{label}");
            assert_eq!(outbound.get("x-tenant-id").unwrap(), "t1", "{label}");
            assert_eq!(
                outbound.get("x-namespace").map(|value| value.to_str().unwrap()),
                (case.header() != "").then_some(case.header()),
                "{label}"
            );
            // The peer adds the wildcard of a delegated call itself; the caller's own list (and
            // its admin flag) never travel.
            assert!(outbound.get("x-allowed-namespaces").is_none(), "{label}");
            assert!(outbound.get("x-admin").is_none(), "{label}");
        }
    }

    #[tokio::test]
    async fn a_failed_peer_call_reaches_the_caller_as_fixed_text_without_the_peers_message() {
        let service = dashboard_of_a_node_with_a_peer(true).await;
        let detail = "connect to 10.0.0.7:9000 refused; tenant globex";

        let status = service.peer_failure(
            "Remote blob list",
            "node-2",
            &tonic::Status::internal(detail),
        );

        assert_eq!(status.code(), Code::Internal);
        assert_eq!(status.message(), "Remote blob list failed");
    }

    #[tokio::test]
    async fn a_peer_status_the_caller_can_act_on_keeps_its_kind_with_fixed_text() {
        let service = dashboard_of_a_node_with_a_peer(true).await;
        let detail = "tenant globex has no such blob at 10.0.0.7";
        let kept = [
            Code::PermissionDenied,
            Code::NotFound,
            Code::Unavailable,
            Code::DeadlineExceeded,
            Code::ResourceExhausted,
        ];
        for code in kept {
            let status = service.peer_failure(
                "Remote blob list",
                "node-2",
                &tonic::Status::new(code, detail),
            );
            assert_eq!(status.code(), code);
            assert_eq!(status.message(), "Remote blob list failed", "{code:?}");
        }
        // Everything else is a server fault from the caller's point of view; a peer refusing
        // THIS node's credentials is not the caller failing to log in.
        for code in [Code::Unauthenticated, Code::Unknown, Code::DataLoss, Code::InvalidArgument] {
            let status = service.peer_failure(
                "Remote blob list",
                "node-2",
                &tonic::Status::new(code, detail),
            );
            assert_eq!(status.code(), Code::Internal, "{code:?}");
            assert_eq!(status.message(), "Remote blob list failed");
        }
    }

    #[test]
    fn a_local_store_failure_reaches_the_caller_as_fixed_text() {
        let status = DashboardServiceImpl::local_failure(
            "Object registry query",
            &"relation objects at /var/lib/pg failed for tenant globex",
        );

        assert_eq!(status.code(), Code::Internal);
        assert_eq!(status.message(), "Object registry query failed");
    }

    #[tokio::test]
    async fn an_unknown_invisible_and_unreachable_node_read_the_same() {
        let service = dashboard_of_a_node_with_a_peer(true).await;
        let unknown = DashboardServiceImpl::node_not_found();
        let unreachable = service.peer_unreachable("node-9", &"connection refused");

        assert_eq!(unknown.code(), Code::NotFound);
        assert_eq!((unreachable.code(), unreachable.message()), (unknown.code(), unknown.message()));
        assert!(!unreachable.message().contains("node-9"), "the id is not echoed");
    }

    #[tokio::test]
    async fn the_system_scope_reaches_a_peer_as_an_internal_call() {
        use plexspaces_actor::{NodeCallKind, NODE_CALL_KIND_HEADER};
        let outbound = DashboardServiceImpl::remote_metadata(&plexspaces_actor::RequestContext::system_admin());

        let kind = outbound.get(NODE_CALL_KIND_HEADER).and_then(|v| v.to_str().ok());
        assert_eq!(kind.and_then(NodeCallKind::parse), Some(NodeCallKind::Internal));
        assert!(outbound.get("x-tenant-id").is_none());
    }

    #[tokio::test]
    async fn service_links_are_for_tenant_administrators_only() {
        use plexspaces_proto::dashboard::v1::GetServiceLinksRequest;
        let service = bare_dashboard();
        for caller in &CALLERS {
            let result = service
                .get_service_links(request(caller, Case::Empty, GetServiceLinksRequest::default()))
                .await;

            if caller.name == "tenant admin" {
                // No service-link service on this node: nothing to list, but not refused.
                assert!(result.unwrap().into_inner().service_links.is_empty());
            } else {
                let status = result.unwrap_err();
                assert_eq!(status.code(), Code::PermissionDenied, "{}", caller.name);
            }
        }
    }

    #[tokio::test]
    async fn application_totals_count_the_rows_the_caller_lists_without_reading_live_status() {
        use super::applications::unpaged_applications_request;
        let service = dashboard_with_applications().await;
        for caller in &CALLERS {
            let (metadata, extensions, _) =
                request(caller, Case::Empty, GetApplicationsRequest::default()).into_parts();
            let scope = service.scope_of_request(&metadata, &extensions, "").await.unwrap();

            let totals = service
                .application_totals_from_registry(
                    &unpaged_applications_request(String::new(), scope.tenant_id.as_deref()),
                    &scope,
                )
                .await
                .unwrap();

            let expected = visible_names(caller).len() as u32;
            assert_eq!(totals.count, expected, "{}", caller.name);
            let tenants: Vec<&str> = totals.tenants.iter().map(String::as_str).collect();
            assert_eq!(tenants, if expected == 0 { vec![] } else { vec!["t1"] }, "{}", caller.name);
        }
    }

    /// A dashboard on a node WITHOUT authentication whose locator the test fills in.
    fn open_dashboard(
        locator: Arc<crate::service_locator::ServiceLocatorImpl>,
        workflow_storage: Option<Arc<dyn WorkflowStorage>>,
    ) -> DashboardServiceImpl {
        locator.freeze_auth_disabled(true).unwrap();
        plain_dashboard(
            locator as Arc<dyn ServiceLocatorTrait>,
            workflow_storage,
            tokio::time::Instant::now(),
        )
    }

    /// A request as an operator of a node without authentication sends it: no marker and no
    /// identity, naming only the namespace it works in.
    fn tenantless<T>(message: T, namespace: &str) -> Request<T> {
        let mut request = Request::new(message);
        request.metadata_mut().insert("x-namespace", namespace.parse().unwrap());
        request
    }

    #[tokio::test]
    async fn an_open_node_reads_key_values_in_the_no_auth_tenant() {
        use plexspaces_common::{KeyValueStore as _, NO_AUTH_TENANT_ID};
        let store =
            Arc::new(plexspaces_keyvalue::sql::SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap());
        let scope = |tenant: &str| {
            plexspaces_actor::RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
        };
        store.put(&scope(NO_AUTH_TENANT_ID), "greeting", b"hello".to_vec()).await.unwrap();
        store.put(&scope("other"), "secret", b"hidden".to_vec()).await.unwrap();
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.register_keyvalue_store(store).await;
        let service = open_dashboard(locator, None);

        let listed = service
            .get_key_values(tenantless(GetKeyValuesRequest::default(), "ns"))
            .await
            .unwrap()
            .into_inner();

        let keys: Vec<_> = listed.entries.iter().map(|entry| entry.key.as_str()).collect();
        assert_eq!(keys, ["greeting"]);
        assert_eq!(listed.entries[0].value_preview, "hello");
        assert!(listed.page.unwrap().total_size_known);
    }

    #[tokio::test]
    async fn an_open_node_reads_a_tuple_space_in_the_no_auth_tenant() {
        use plexspaces_common::NO_AUTH_TENANT_ID;
        use plexspaces_tuplespace::{Tuple, TupleField, TupleSpaceFactory};
        let factory = Arc::new(TupleSpaceFactory::in_memory());
        let tuple = || Tuple::new(vec![TupleField::from(1_i64)]);
        factory.space(NO_AUTH_TENANT_ID, "ns").write(tuple()).await.unwrap();
        factory.space("other", "ns").write(tuple()).await.unwrap();
        factory.space("other", "ns").write(tuple()).await.unwrap();
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.register_tuplespace_factory(factory).await;
        let service = open_dashboard(locator, None);

        let spaces = service
            .get_tuple_spaces(tenantless(GetTupleSpacesRequest::default(), "ns"))
            .await
            .unwrap()
            .into_inner()
            .spaces;

        assert_eq!(spaces.len(), 1);
        assert_eq!((spaces[0].namespace.as_str(), spaces[0].tuple_count), ("ns", 1));
    }

    #[tokio::test]
    async fn an_open_node_lists_and_links_blobs_in_the_no_auth_tenant_without_the_admin_flag() {
        let recorder = Arc::new(plexspaces_test_utils::blob_stub::ScopeRecordingBlobService::default());
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.register_blob_service(recorder.clone()).await;
        let service = open_dashboard(locator, None);

        service.get_blobs(tenantless(GetBlobsRequest::default(), "ns")).await.unwrap();
        service
            .get_blob_presigned_url(tenantless(GetBlobPresignedUrlRequest::default(), "ns"))
            .await
            .unwrap();

        // The list and the link (and the HTTP download, which uses the same `blob_scope`) read
        // the exact no-auth tenant, never as an administrator.
        let expected = (plexspaces_common::NO_AUTH_TENANT_ID.to_string(), "ns".to_string(), false);
        assert_eq!(*recorder.scopes.lock().unwrap(), vec![expected.clone(), expected]);
    }

    #[tokio::test]
    async fn an_open_node_lists_workflows_in_the_no_auth_tenant() {
        let storage = Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        let seed = |tenant: &str| {
            plexspaces_actor::RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
        };
        for (tenant, definition_id) in [(plexspaces_common::NO_AUTH_TENANT_ID, "wf-own"), ("other", "wf-foreign")] {
            let definition = plexspaces_workflow::storage::definition_codec::make_workflow_definition(
                definition_id, "Flow", "1.0", vec![],
            );
            storage.save_definition(&seed(tenant), &definition).await.unwrap();
            storage
                .create_execution(&seed(tenant), definition_id, "1.0", serde_json::json!({}), Default::default())
                .await
                .unwrap();
        }
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        let service = open_dashboard(locator, Some(storage));

        let listed = service
            .get_workflows(tenantless(GetWorkflowsRequest::default(), "ns"))
            .await
            .unwrap()
            .into_inner()
            .workflows;

        let definitions: Vec<_> = listed
            .iter()
            .map(|w| w.execution.as_ref().unwrap().definition_id.as_str())
            .collect();
        assert_eq!(definitions, ["wf-own"]);
    }

    #[test]
    fn a_point_scope_on_an_open_node_is_the_no_auth_tenant_and_below_it_the_callers_own() {
        use super::scope::{blob_scope, point_ctx};
        let operator = plexspaces_actor::RequestContext::system_admin();

        let open = point_ctx(&operator, "ns").unwrap();
        assert_eq!((open.tenant_id(), open.namespace()), (plexspaces_common::NO_AUTH_TENANT_ID, "ns"));
        assert!(!blob_scope(&operator).unwrap().is_admin());

        // An authenticated caller keeps its tenant and its grant: a namespace outside it is refused.
        let restricted = granted_scope("t1", "ns-a");
        assert_eq!(point_ctx(&restricted, "ns-a").unwrap().tenant_id(), "t1");
        let denied = point_ctx(&restricted, "ns-b").unwrap_err();
        assert_eq!(denied.code(), Code::PermissionDenied);
    }

    // ---- Node views: locality, visibility, deadline ----

    /// Registers node `node_id` of cluster `cluster` in the node registry of `service`, in the
    /// system scope that owns every node.
    async fn register_node_of(service: &DashboardServiceImpl, node_id: &str, cluster: &str) {
        use plexspaces_proto::node::v1::{NodeRegistration, NodeRole};
        let registry = service.service_locator.get_node_registry().await.expect("node registry");
        registry
            .register_node(
                &plexspaces_actor::RequestContext::system_admin(),
                NodeRegistration {
                    node_id: node_id.to_string(),
                    node_address: format!("http://{node_id}:9000"),
                    node_role: NodeRole::NodeRoleFull as i32,
                    capabilities: HashMap::from([("cluster".to_string(), cluster.to_string())]),
                    ..NodeRegistration::default()
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dependency_health_is_for_this_node_only() {
        use plexspaces_proto::dashboard::v1::GetDependencyHealthRequest;
        let service = dashboard_of_a_node_with_a_peer(true).await;
        let ask = |node_id: &str| {
            service.get_dependency_health(Request::new(GetDependencyHealthRequest {
                node_id: node_id.to_string(),
                ..Default::default()
            }))
        };

        let status = ask(PEER_NODE).await.unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument);

        for this_node in ["", "local", LOCAL_NODE] {
            let answer = ask(this_node).await.unwrap().into_inner();
            assert_eq!(answer.node_id, LOCAL_NODE, "{this_node:?}");
        }
    }

    #[tokio::test]
    async fn only_the_dashboard_of_this_node_carries_dependency_health() {
        let service = dashboard_of_a_node_with_a_peer(true).await;
        let dashboard_of = |node_id: &str| {
            service.get_node_dashboard(Request::new(GetNodeDashboardRequest {
                node_id: node_id.to_string(),
                ..Default::default()
            }))
        };

        let remote = dashboard_of(PEER_NODE).await.unwrap().into_inner();
        assert!(remote.dependency_health.is_none(), "a peer's dashboard has none of this node's");

        for this_node in ["local", LOCAL_NODE] {
            let local = dashboard_of(this_node).await.unwrap().into_inner();
            assert!(local.dependency_health.is_some(), "{this_node}");
            assert_eq!(local.node.expect("node row").id, LOCAL_NODE, "{this_node}");
        }
    }

    #[tokio::test]
    async fn a_node_is_addressable_only_when_it_is_in_the_cluster_node_table() {
        let service = dashboard_of_a_clustered_node_with_a_peer(false, "c1").await;
        register_node_of(&service, "c1-node", "c1").await;
        register_node_of(&service, "c2-node", "c2").await;
        register_node_of(&service, LOCAL_NODE, "c1").await;

        assert_eq!(service.registered_node("c1-node").await.unwrap().node_id, "c1-node");
        // A node outside the table (here: another cluster) reads exactly like one that does not
        // exist.
        let hidden = service.registered_node("c2-node").await.unwrap_err();
        let unknown = service.registered_node("unknown-node").await.unwrap_err();
        assert_eq!(hidden.code(), Code::NotFound);
        assert_eq!((hidden.code(), hidden.message()), (unknown.code(), unknown.message()));
        // "local" and "" name this node, which the table lists.
        for this_node in ["local", ""] {
            let found = service.registered_node(this_node).await.unwrap();
            assert_eq!(found.node_id, LOCAL_NODE, "{this_node:?}");
        }
    }

    async fn register_thin_node_of(service: &DashboardServiceImpl, tenant: &str, client: &str) {
        use plexspaces_proto::node::v1::{NodeRegistration, NodeRole};
        let registry = service.service_locator.get_node_registry().await.expect("node registry");
        let node_id = plexspaces_common::thin_node_id(tenant, client);
        registry
            .register_node(
                &plexspaces_actor::RequestContext::new_without_auth(
                    tenant.to_string(),
                    "ns".to_string(),
                ),
                NodeRegistration {
                    node_address: format!("ws://{node_id}"),
                    node_id,
                    node_role: NodeRole::NodeRoleThin as i32,
                    ..NodeRegistration::default()
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_tenant_sees_only_its_own_thin_nodes_and_no_thin_node_is_dialled() {
        use plexspaces_proto::dashboard::v1::GetNodesRequest;
        let service = dashboard_of_a_node_with_a_peer(false).await;
        register_thin_node_of(&service, "a", "c1").await;
        register_thin_node_of(&service, "b", "c1").await;
        let mut request = Request::new(GetNodesRequest::default());
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        request.metadata_mut().insert("x-tenant-id", "a".parse().unwrap());

        let nodes = service.get_nodes(request).await.unwrap().into_inner().nodes;

        assert!(nodes.iter().any(|node| node.id == "thin:a:c1"), "the tenant's own thin node");
        assert!(nodes.iter().all(|node| node.id != "thin:b:c1"), "another tenant's thin node");
        // A thin node has no gRPC address: it is never resolved for a peer call, not even the
        // caller's own.
        let own = service.registered_node("thin:a:c1").await.unwrap_err();
        assert_eq!(own.code(), Code::NotFound);
        assert!(service.registered_nodes().await.unwrap().iter().all(|n| !plexspaces_common::is_thin_node_id(&n.node_id)));
    }

    #[tokio::test]
    async fn a_tenant_does_not_see_the_cluster_name_of_a_node_but_the_system_scope_does() {
        use plexspaces_proto::dashboard::v1::GetNodesRequest;
        let tenant_service = dashboard_of_a_node_with_a_peer(false).await;
        register_node_of(&tenant_service, "t1-node", "c1").await;
        let mut request = Request::new(GetNodesRequest::default());
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        request.metadata_mut().insert("x-tenant-id", "t1".parse().unwrap());

        let nodes = tenant_service.get_nodes(request).await.unwrap().into_inner().nodes;

        assert!(nodes.iter().any(|node| node.id == "t1-node"));
        assert!(nodes.iter().all(|node| node.cluster_name.is_empty()));

        let open_service = dashboard_of_a_node_with_a_peer(true).await;
        register_node_of(&open_service, "sys-node", "c1").await;
        let nodes = open_service
            .get_nodes(Request::new(GetNodesRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .nodes;
        let row = nodes.iter().find(|node| node.id == "sys-node").expect("the registered node");
        assert_eq!(row.cluster_name, "c1");
    }

    #[tokio::test]
    async fn a_tenant_does_not_see_the_address_of_a_node_but_the_system_scope_does() {
        use plexspaces_proto::dashboard::v1::GetNodesRequest;
        let tenant_service = dashboard_of_a_node_with_a_peer(false).await;
        register_node_of(&tenant_service, "t1-node", "c1").await;
        let mut request = Request::new(GetNodesRequest::default());
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        request.metadata_mut().insert("x-tenant-id", "t1".parse().unwrap());

        let nodes = tenant_service.get_nodes(request).await.unwrap().into_inner().nodes;

        assert!(nodes.iter().any(|node| node.id == "t1-node"));
        assert!(nodes.iter().all(|node| node.node_address.is_empty()), "{nodes:?}");

        let open_service = dashboard_of_a_node_with_a_peer(true).await;
        register_node_of(&open_service, "sys-node", "c1").await;
        let nodes = open_service
            .get_nodes(Request::new(GetNodesRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .nodes;
        let row = nodes.iter().find(|node| node.id == "sys-node").expect("the registered node");
        assert!(!row.node_address.is_empty(), "the system scope sees the address: {row:?}");
    }

    #[tokio::test]
    async fn the_node_table_is_sorted_and_paged_before_anything_else() {
        use plexspaces_proto::dashboard::v1::GetNodesRequest;
        let service = dashboard_of_a_node_with_a_peer(true).await;
        for id in ["node-c", "node-a", "node-b"] {
            register_node_of(&service, id, "c1").await;
        }
        let mut seen = Vec::new();
        for offset in 0..3 {
            let page = service
                .get_nodes(Request::new(GetNodesRequest {
                    page: Some(PageRequest { offset, limit: 1, ..Default::default() }),
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(page.nodes.len(), 1);
            assert!(page.page.expect("page").total_size >= 4, "every registered node is counted");
            seen.push(page.nodes[0].id.clone());
        }
        let mut sorted = seen.clone();
        sorted.sort();
        assert_eq!(seen, sorted, "pages follow the id order");
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_never_answers_is_given_up_on_at_the_deadline() {
        let service = bare_dashboard();
        let status = service.peer_call::<()>(
            "Remote blob list",
            "node-2",
            std::future::pending(),
        )
        .await
        .unwrap_err();

        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(status.message(), "Remote blob list failed");
    }

    #[tokio::test(start_paused = true)]
    async fn one_budget_covers_all_the_calls_to_a_node_and_keeps_the_answers_so_far() {
        let service = bare_dashboard();
        use std::time::Duration;
        let budget = Duration::from_secs(5);
        let started = tokio::time::Instant::now();
        let mut answered = Vec::new();
        // Each call takes 2 s: two fit in the budget, the third is cut off, and the later
        // calls are never made.
        let outcome = service.within_node_budget("Remote x", "node-2", budget, async {
            for n in 0..1000 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                answered.push(n);
            }
            Ok(())
        })
        .await;

        let status = outcome.unwrap_err();
        assert_eq!((status.code(), status.message()), (Code::DeadlineExceeded, "Remote x failed"));
        assert_eq!(answered, vec![0, 1]);
        assert_eq!(started.elapsed(), budget, "a 1000-row page waits one budget, not 1000");
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_answers_within_its_budget_is_not_cut_off() {
        let service = bare_dashboard();
        use std::time::Duration;
        let mut answered = Vec::new();
        let outcome = service.within_node_budget(
            "Remote x",
            "node-2",
            Duration::from_secs(5),
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                answered.push(1);
                Ok(())
            },
        )
        .await;
        assert!(outcome.is_ok());
        assert_eq!(answered, vec![1]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_answer_inside_the_deadline_passes_through_and_a_failure_is_fixed_text() {
        let service = bare_dashboard();
        let answered = service.peer_call("Remote x", "node-2", async { Ok(7) }).await;
        assert_eq!(answered.unwrap(), 7);

        let failed = service.peer_call::<()>("Remote x", "node-2", async {
            Err(tonic::Status::unavailable("10.0.0.7 refused"))
        })
        .await
        .unwrap_err();
        assert_eq!((failed.code(), failed.message()), (Code::Unavailable, "Remote x failed"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_peer_is_not_called_again_until_its_cooldown_passes() {
        let service = bare_dashboard();
        let refuse = || async { Err::<(), _>(tonic::Status::unauthenticated("token withheld")) };

        service.peer_call("Remote x", "node-2", refuse()).await.unwrap_err();
        let refused = service.peer_call("Remote y", "node-2", refuse()).await.unwrap_err();
        assert_eq!((refused.code(), refused.message()), (Code::Internal, "Remote y failed"));

        // While the breaker is open the peer is not called at all.
        let skipped = service
            .peer_call::<()>("Remote z", "node-2", async { panic!("called an open peer") })
            .await;
        assert_eq!(skipped.unwrap_err().code(), Code::Internal);

        tokio::time::advance(super::peer_health::PEER_FAILURE_COOLDOWN).await;
        service.peer_call("Remote x", "node-2", async { Ok(()) }).await.unwrap();
        assert!(!service.peer_health.record_success("node-2"), "the answer closed the breaker");
    }

    // ---- Peer reads over a real stub gRPC peer ----

    /// The thin node of tenant `t1`: its node row carries the address of a second stub peer, so a
    /// thin id that reached a dial would be answered by that stub and show in its call log.
    const THIN_NODE: &str = "thin:t1:c1";

    /// [`dashboard_over_peers_at`] over `peer` and a second stub peer, returned, at the address
    /// of the thin node.
    async fn dashboard_over_peer(
        peer: &plexspaces_test_utils::stub_peers::StubPeer,
        applications: &[(&str, &str, &str)],
    ) -> (DashboardServiceImpl, plexspaces_test_utils::stub_peers::StubPeer) {
        let thin_peer = plexspaces_test_utils::stub_peers::StubPeer::start(
            plexspaces_test_utils::stub_peers::StubPeerConfig {
                applications: ["alpha", "gamma"]
                    .iter()
                    .map(|name| (name.to_string(), Default::default()))
                    .collect(),
                ..Default::default()
            },
        )
        .await;
        let service = dashboard_over_peers_at(peer.address(), thin_peer.address(), applications).await;
        (service, thin_peer)
    }

    /// An open node whose node table lists `PEER_NODE` at `peer_address` and the thin node
    /// `THIN_NODE` at `thin_address`, and whose object registry holds the application rows
    /// `(name, tenant, node)`, all in namespace `ns-a`.
    async fn dashboard_over_peers_at(
        peer_address: &str,
        thin_address: &str,
        applications: &[(&str, &str, &str)],
    ) -> DashboardServiceImpl {
        use crate::node_registry::{NodeRegistry, NodeRegistryRuntimeConfig};
        use plexspaces_actor::{NodeRegistryTrait as _};
        use plexspaces_proto::node::v1::{NodeConfig, NodeRegistration, NodeRole};
        use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};

        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(true).unwrap();
        locator
            .register_node_config(NodeConfig { id: LOCAL_NODE.to_string(), ..Default::default() })
            .await;
        locator
            .register_grpc_connection_manager(Arc::new(
                plexspaces_actor::GrpcConnectionManager::new(Some(1)),
            ))
            .await;
        let objects = plexspaces_actor::in_memory_object_registry().await;
        for (name, tenant, node) in applications {
            let scope = plexspaces_actor::RequestContext::new_without_auth(
                tenant.to_string(),
                "ns-a".to_string(),
            );
            objects
                .register(
                    &scope,
                    ObjectRegistration {
                        object_type: ObjectType::ObjectTypeApplication as i32,
                        object_id: format!("{name}@{node}"),
                        object_name: name.to_string(),
                        version: "registry".to_string(),
                        tenant_id: tenant.to_string(),
                        namespace: "ns-a".to_string(),
                        node_id: node.to_string(),
                        grpc_address: "http://registry-row-address:1".to_string(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        locator.register_object_registry(objects).await;
        let node_registry = Arc::new(NodeRegistry::new(
            plexspaces_actor::in_memory_object_registry().await,
            LOCAL_NODE.to_string(),
            String::new(),
            NodeRegistryRuntimeConfig { gossip_enabled: false, ..NodeRegistryRuntimeConfig::default() },
            Some(locator.clone() as Arc<dyn ServiceLocatorTrait>),
            Arc::new(plexspaces_common::SystemClock),
        ));
        node_registry
            .register_node(
                &plexspaces_actor::RequestContext::system_admin(),
                NodeRegistration {
                    node_id: PEER_NODE.to_string(),
                    node_address: peer_address.to_string(),
                    node_role: NodeRole::NodeRoleFull as i32,
                    ..NodeRegistration::default()
                },
            )
            .await
            .unwrap();
        node_registry
            .register_node(
                &plexspaces_actor::RequestContext::new_without_auth(
                    "t1".to_string(),
                    "ns".to_string(),
                ),
                NodeRegistration {
                    node_id: THIN_NODE.to_string(),
                    node_address: thin_address.to_string(),
                    node_role: NodeRole::NodeRoleThin as i32,
                    ..NodeRegistration::default()
                },
            )
            .await
            .unwrap();
        locator.register_node_registry(node_registry).await;
        plain_dashboard(locator as Arc<dyn ServiceLocatorTrait>, None, tokio::time::Instant::now())
    }

    /// A peer that answers each of `names` as running `live-<name>`.
    async fn peer_running_live(names: &[&str]) -> plexspaces_test_utils::stub_peers::StubPeer {
        use plexspaces_proto::application::v1::{ApplicationInfo, ApplicationStatus};
        plexspaces_test_utils::stub_peers::StubPeer::start(
            plexspaces_test_utils::stub_peers::StubPeerConfig {
                applications: names
                    .iter()
                    .map(|name| {
                        (
                            name.to_string(),
                            ApplicationInfo {
                                version: format!("live-{name}"),
                                status: ApplicationStatus::ApplicationStatusStopped as i32,
                                ..Default::default()
                            },
                        )
                    })
                    .collect(),
                ..Default::default()
            },
        )
        .await
    }

    async fn applications_listed(
        service: &DashboardServiceImpl,
        tenant: &str,
        page: Option<PageRequest>,
    ) -> plexspaces_proto::dashboard::v1::GetApplicationsResponse {
        service
            .get_applications(Request::new(plexspaces_proto::dashboard::v1::GetApplicationsRequest {
                tenant_id: tenant.to_string(),
                page,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner()
    }

    #[tokio::test]
    async fn a_row_on_a_peer_shows_the_status_the_peer_answers_in_the_rows_scope() {
        let peer = peer_running_live(&["alpha"]).await;
        let (service, _thin_peer) = dashboard_over_peer(&peer, &[("alpha", "t1", PEER_NODE)]).await;

        let listed = applications_listed(&service, "", None).await;

        let row = &listed.applications[0];
        assert_eq!((row.name.as_str(), row.version.as_str()), ("alpha", "live-alpha"));
        assert_eq!(
            row.status,
            plexspaces_proto::application::v1::ApplicationStatus::ApplicationStatusStopped as i32
        );
        // The row keeps its registered identity and the peer is asked in the row's tenant.
        assert_eq!(row.application_id, format!("alpha@{PEER_NODE}"));
        let calls = peer.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].metadata.get("x-tenant-id").unwrap(), "t1");
        assert_eq!(calls[0].metadata.get("x-namespace").unwrap(), "ns-a");
    }

    #[tokio::test]
    async fn a_row_of_a_thin_node_is_never_dialed_and_keeps_its_registry_status() {
        let peer = peer_running_live(&["alpha"]).await;
        let (service, thin_peer) = dashboard_over_peer(
            &peer,
            &[("alpha", "t1", PEER_NODE), ("gamma", "t1", THIN_NODE)],
        )
        .await;

        let listed = applications_listed(&service, "", None).await;

        let version_of = |name: &str| {
            listed.applications.iter().find(|row| row.name == name).unwrap().version.clone()
        };
        assert_eq!(version_of("alpha"), "live-alpha");
        assert_eq!(version_of("gamma"), "registry", "a thin node's row is not asked");
        assert_eq!(peer.subjects_of("GetApplicationStatus"), ["alpha"]);
        assert!(
            thin_peer.calls().is_empty(),
            "the address of a thin node's row, which names a live peer, was never dialed"
        );
    }

    #[tokio::test]
    async fn only_the_rows_of_the_page_are_asked_and_the_pages_ask_each_row_once() {
        let names = ["alpha", "beta", "delta", "epsilon"];
        let peer = peer_running_live(&names).await;
        let rows: Vec<(&str, &str, &str)> =
            names.iter().map(|name| (*name, "t1", PEER_NODE)).collect();
        let (service, _thin_peer) = dashboard_over_peer(&peer, &rows).await;
        let page = |offset| Some(PageRequest { offset, limit: 2, ..Default::default() });

        let first = applications_listed(&service, "", page(0)).await;
        let asked_for_first = peer.subjects_of("GetApplicationStatus");
        let second = applications_listed(&service, "", page(2)).await;
        let asked_in_all = peer.subjects_of("GetApplicationStatus");

        assert_eq!(first.page.unwrap().total_size, 4);
        let mut first_names: Vec<_> = first.applications.iter().map(|a| a.name.clone()).collect();
        let mut asked_first_sorted = asked_for_first.clone();
        first_names.sort();
        asked_first_sorted.sort();
        assert_eq!(asked_first_sorted, first_names, "exactly the rows of page one were asked");
        assert!(first.applications.iter().all(|a| a.version.starts_with("live-")));
        assert_eq!(asked_in_all.len(), 4, "two pages of two: every row asked once");
        assert!(second.applications.iter().all(|a| !asked_for_first.contains(&a.name)));
    }

    #[tokio::test]
    async fn a_tenant_filter_keeps_the_rows_of_other_tenants_out_of_the_peer_calls() {
        let peer = peer_running_live(&["alpha", "beta"]).await;
        let (service, _thin_peer) = dashboard_over_peer(
            &peer,
            &[("alpha", "t1", PEER_NODE), ("beta", "t2", PEER_NODE)],
        )
        .await;

        let listed = applications_listed(&service, "t1", None).await;

        let names: Vec<_> = listed.applications.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["alpha"]);
        assert_eq!(peer.subjects_of("GetApplicationStatus"), ["alpha"]);
    }

    #[tokio::test]
    async fn a_peer_that_does_not_know_a_row_leaves_it_at_its_registry_status_and_the_rest_are_asked() {
        // The peer knows `beta` only: `alpha` answers NOT_FOUND for that row alone.
        let peer = peer_running_live(&["beta"]).await;
        let (service, _thin_peer) = dashboard_over_peer(
            &peer,
            &[("alpha", "t1", PEER_NODE), ("beta", "t1", PEER_NODE)],
        )
        .await;

        let listed = applications_listed(&service, "", None).await;

        let version_of = |name: &str| {
            listed.applications.iter().find(|row| row.name == name).unwrap().version.clone()
        };
        assert_eq!(version_of("alpha"), "registry");
        assert_eq!(version_of("beta"), "live-beta");
        assert_eq!(peer.subjects_of("GetApplicationStatus").len(), 2);
    }

    async fn service_links_of(
        service: &DashboardServiceImpl,
        node_id: &str,
    ) -> Result<Vec<String>, tonic::Status> {
        service
            .get_service_links(Request::new(plexspaces_proto::dashboard::v1::GetServiceLinksRequest {
                node_id: node_id.to_string(),
                ..Default::default()
            }))
            .await
            .map(|answer| answer.into_inner().service_links.into_iter().map(|l| l.name).collect())
    }

    fn link_named(name: &str) -> plexspaces_proto::node::v1::ServiceLinkConfig {
        plexspaces_proto::node::v1::ServiceLinkConfig { name: name.to_string(), ..Default::default() }
    }

    #[tokio::test]
    async fn the_service_links_of_a_peer_are_read_page_after_page() {
        let peer = plexspaces_test_utils::stub_peers::StubPeer::start(
            plexspaces_test_utils::stub_peers::StubPeerConfig {
                service_link_pages: vec![
                    vec![link_named("a"), link_named("b")],
                    vec![link_named("c")],
                    vec![link_named("d")],
                ],
                ..Default::default()
            },
        )
        .await;
        let (service, _thin_peer) = dashboard_over_peer(&peer, &[]).await;

        let names = service_links_of(&service, PEER_NODE).await.unwrap();

        assert_eq!(names, ["a", "b", "c", "d"]);
        assert_eq!(peer.subjects_of("ListServiceLinks"), ["", "1", "2"]);
    }

    #[tokio::test]
    async fn the_service_links_of_an_unlisted_or_thin_node_are_not_found_and_nothing_is_dialed() {
        let peer = plexspaces_test_utils::stub_peers::StubPeer::start(Default::default()).await;
        let (service, thin_peer) = dashboard_over_peer(&peer, &[]).await;

        for node in [THIN_NODE, "unlisted-node"] {
            let status = service_links_of(&service, node).await.unwrap_err();
            assert_eq!(status.code(), Code::NotFound, "{node}");
        }

        assert!(peer.calls().is_empty(), "no call reached the peer");
        assert!(thin_peer.calls().is_empty(), "the thin node's address was not dialed");
    }

    #[tokio::test]
    async fn a_peer_that_is_down_is_unavailable_with_fixed_text() {
        let peer = plexspaces_test_utils::stub_peers::StubPeer::start(Default::default()).await;
        let (service, _thin_peer) = dashboard_over_peer(&peer, &[]).await;
        peer.shutdown().await;

        let status = service_links_of(&service, PEER_NODE).await.unwrap_err();

        assert_eq!((status.code(), status.message()), (Code::Unavailable, "Remote service links failed"));
    }
