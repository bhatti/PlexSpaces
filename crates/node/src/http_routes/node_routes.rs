// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! HTTP REST bridge for NodeService.
//!
//! `GET /api/v1/nodes` delegates to `NodeServiceImpl::list_connected_nodes` (only on a node
//! without authentication; see the handler) and `GET /metrics` serves the Prometheus exposition.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Extension, Query, State},
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::get,
    Router,
};
use plexspaces_actor::ServiceLocator;
use plexspaces_proto::node::v1::node_service_server::NodeService as NodeServiceTrait;
use plexspaces_proto::node::v1::ListConnectedNodesRequest;
use plexspaces_services::metrics_service::MetricsVisibility;
use plexspaces_services::node_service::NodeServiceImpl;

use crate::http_gateway::{
    effective_tenant_id_from_jwt_or_headers, identity_of, scoped_grpc_request,
};
use crate::http_jwt::JwtClaims;
use crate::http_routes::policy_gate::{self, authorize_caller};
use serde_json::Value;

/// State shared across node HTTP route handlers.
#[derive(Clone)]
pub struct NodeRouteState {
    /// The node's own node service (its start instant and samplers), shared with gRPC.
    pub node_service: Arc<NodeServiceImpl>,
    /// Service locator for accessing node-wide services.
    pub service_locator: Arc<dyn ServiceLocator>,
    /// The node's metrics service, the source of the `/metrics` text.
    pub metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    /// When true, authentication checks are skipped.
    pub auth_disabled: bool,
    /// JWT key pair for verifying bearer tokens. None when auth is disabled.
    pub jwt_key_pair: Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
}

/// Build the node HTTP bridge router.
pub fn node_router(
    node_service: Arc<NodeServiceImpl>,
    service_locator: Arc<dyn ServiceLocator>,
    metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    auth_disabled: bool,
    jwt_key_pair: Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
) -> Router {
    let state = NodeRouteState {
        node_service,
        service_locator,
        metrics,
        auth_disabled,
        jwt_key_pair,
    };
    Router::new()
        .route(policy_gate::NODES.path, get(list_connected_nodes))
        .route(policy_gate::METRICS.path, get(prometheus_metrics))
        .with_state(state)
}

/// The gRPC request for the query parameters `cluster`, `page_size` (the common rule of
/// `plexspaces_common::requested_page_size`; a value that is not an integer is an error) and
/// `page_token`.
fn list_nodes_request(
    params: &HashMap<String, String>,
) -> Result<ListConnectedNodesRequest, String> {
    let requested = params
        .get("page_size")
        .map(|v| {
            v.parse::<i32>()
                .map_err(|_| format!("page_size is not an integer: {v}"))
        })
        .transpose()?;
    let page_size = plexspaces_common::requested_page_size(requested).map_err(|e| e.to_string())?;
    Ok(ListConnectedNodesRequest {
        request_id: ulid::Ulid::new().to_string(),
        cluster: params.get("cluster").cloned().unwrap_or_default(),
        page_size: page_size as i32,
        page_token: params.get("page_token").cloned().unwrap_or_default(),
        include_health: false,
    })
}

/// The 403 body of `GET /api/v1/nodes`.
const NODES_FORBIDDEN_MESSAGE: &str = "listing cluster nodes is not available to user tokens";

/// The HTTP answer for a failed node listing: the shared status table, the message of a client
/// error, and a generic body with the cause in the log for a server error (storage errors can
/// carry host and query details).
fn list_nodes_failure(status: &tonic::Status) -> (StatusCode, String) {
    let http = plexspaces_grpc_middleware::http_status::http_status_of_code(status.code());
    if http.is_server_error() {
        tracing::error!(code = ?status.code(), error = %status.message(), "node listing failed");
        (http, "internal error".to_string())
    } else {
        (http, status.message().to_string())
    }
}

/// The JSON shape of one listed node.
fn connected_node_json(n: &plexspaces_proto::node::v1::NodeRegistration) -> Value {
    serde_json::json!({
        "node_id": n.node_id,
        "node_address": n.node_address,
        "capabilities": n.capabilities,
        "status": n.status,
        "actor_count": n.actor_count,
        "message_count": n.message_count,
        "error_count": n.error_count,
    })
}

async fn list_connected_nodes(
    State(s): State<NodeRouteState>,
    claims: Option<Extension<JwtClaims>>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    // The cluster's node list is infrastructure, not tenant data, and the gRPC method is
    // `SystemOnly` (no user token may call it). The shared gate enforces the same rule: with
    // authentication on, no JWT user, admin or not, may list the nodes. The gate's 403 body is
    // replaced by this route's own wording (see the decision in `policy_gate`).
    authorize_caller(
        s.auth_disabled,
        s.jwt_key_pair.is_some(),
        claims.as_ref().map(|Extension(claims)| claims),
        policy_gate::NODES.grpc_method,
    )
    .map_err(|(status, message)| match status {
        StatusCode::FORBIDDEN => (status, NODES_FORBIDDEN_MESSAGE.to_string()),
        _ => (status, message),
    })?;

    let request = list_nodes_request(&params).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let tenant_id = effective_tenant_id_from_jwt_or_headers(
        &claims,
        s.auth_disabled,
        s.jwt_key_pair.as_deref(),
        &headers,
    )
    .map_err(|(status, Json(body))| {
        (
            status,
            body["error"].as_str().unwrap_or_default().to_string(),
        )
    })?;

    let node_service = s.node_service;
    let identity = identity_of(claims.as_ref().map(|Extension(claims)| claims));
    let grpc_request = scoped_grpc_request(request, &tenant_id, None, &identity, !s.auth_disabled)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.message().to_string()))?;
    let resp = node_service
        .list_connected_nodes(grpc_request)
        .await
        .map_err(|status| list_nodes_failure(&status))?
        .into_inner();

    let nodes: Vec<Value> = resp.nodes.iter().map(connected_node_json).collect();

    Ok(Json(serde_json::json!({
        "nodes": nodes,
        "next_page_token": resp.next_page_token,
        "total_count": resp.total_count,
    })))
}

/// GET /metrics — Prometheus text exposition.
///
/// The in-process registry mixes every tenant's series with node-level ones, so with
/// authentication on the endpoint needs a bearer token (the HTTP auth middleware verifies it,
/// and a scraper can use a long-lived API token) and returns only the series labelled with the
/// caller's tenant, and for a token whose grant lists only some namespaces only those labelled
/// with one of them (plus the tenant's user series). Without authentication the whole registry
/// is served, like `MetricsService.GetMetrics` and the dashboard on such a node. Node-level
/// series are not reachable over HTTP with authentication on: there is no platform-operator
/// role yet.
async fn prometheus_metrics(
    State(s): State<NodeRouteState>,
    claims: Option<Extension<JwtClaims>>,
) -> Response {
    let visibility = match (s.auth_disabled, claims) {
        (true, _) => MetricsVisibility::All,
        // The same rule as `MetricsService.GetMetrics` and the dashboard: the caller's tenant,
        // narrowed to the namespaces its token lists. A token without a tenant has no series
        // to read, so it is refused like a request without claims.
        (false, Some(Extension(claims))) => {
            let grant =
                MetricsVisibility::of_grant(&claims.tenant_id, &claims.namespaces, claims.is_admin);
            match grant {
                Some(visibility) => visibility,
                None => return StatusCode::UNAUTHORIZED.into_response(),
            }
        }
        // The middleware rejects unauthenticated requests before this handler runs; getting
        // here without claims means it was bypassed, so fail closed.
        (false, None) => return StatusCode::UNAUTHORIZED.into_response(),
    };
    if !s.metrics.has_builtin_recorder() {
        return (
            StatusCode::NOT_FOUND,
            plexspaces_services::metrics_service::NO_BUILTIN_RECORDER,
        )
            .into_response();
    }
    let rendered = s.metrics.export_prometheus_text().await;
    let text = visibility.filter_text(&rendered).into_owned();
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_gateway::test_support::{
        bearer, behind_auth, gateway_state, request, status_of, test_key,
    };

    /// A node service over `locator` with its own start instant and samplers.
    fn node_service_over(locator: &Arc<dyn ServiceLocator>) -> Arc<NodeServiceImpl> {
        let (host_metrics, process_sampler) = plexspaces_services::host_metrics::test_samplers();
        Arc::new(NodeServiceImpl::new(
            locator.clone(),
            "test-node".to_string(),
            tokio::time::Instant::now(),
            host_metrics,
            process_sampler,
            std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
        ))
    }

    fn nodes_router(key: &Arc<plexspaces_grpc_middleware::JwtKeyPair>) -> Router {
        let locator: Arc<dyn ServiceLocator> =
            Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        behind_auth(
            node_router(
                node_service_over(&locator),
                locator,
                Arc::new(plexspaces_actor::FixedMetricsText("")),
                false,
                Some(key.clone()),
            ),
            gateway_state(Some(key.clone()), Ok(false)),
        )
    }

    fn params(page_size: &str) -> HashMap<String, String> {
        HashMap::from([("page_size".to_string(), page_size.to_string())])
    }

    #[test]
    fn the_node_list_page_size_follows_the_common_rule() {
        let size =
            |params: &HashMap<String, String>| list_nodes_request(params).map(|r| r.page_size);
        let default = plexspaces_common::DEFAULT_PAGE_SIZE as i32;
        let max = plexspaces_common::MAX_PAGE_SIZE as i32;
        assert_eq!(size(&HashMap::new()), Ok(default));
        assert_eq!(size(&params("0")), Ok(default));
        assert_eq!(size(&params("5")), Ok(5));
        assert_eq!(size(&params(&(max + 1).to_string())), Ok(max));
        assert!(size(&params("-1")).unwrap_err().contains("negative"));
        assert!(size(&params("many"))
            .unwrap_err()
            .contains("not an integer"));
    }

    #[tokio::test]
    async fn the_node_list_is_closed_to_every_user_token_behind_the_middleware() {
        let key = test_key();
        let router = nodes_router(&key);
        let no_token = request("GET", policy_gate::NODES.path, None, None);
        assert_eq!(
            status_of(router.clone(), no_token).await,
            StatusCode::UNAUTHORIZED
        );
        for is_admin in [false, true] {
            let token = bearer(&key, is_admin);
            let req = request("GET", policy_gate::NODES.path, Some(&token), None);
            assert_eq!(
                status_of(router.clone(), req).await,
                StatusCode::FORBIDDEN,
                "admin={is_admin}"
            );
        }
    }

    #[tokio::test]
    async fn the_forbidden_node_list_keeps_its_own_body() {
        use tower::ServiceExt;
        let key = test_key();
        let token = bearer(&key, true);
        let req = request("GET", policy_gate::NODES.path, Some(&token), None);
        let response = nodes_router(&key).oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), NODES_FORBIDDEN_MESSAGE.as_bytes());
    }

    const EXPOSITION: &str = "node_up 1\n\
        work_total{tenant_id=\"tenant-a\",namespace=\"ns-a\"} 1\n\
        work_total{tenant_id=\"tenant-a\",namespace=\"ns-b\"} 2\n\
        work_total{tenant_id=\"tenant-b\",namespace=\"ns-a\"} 4\n\
        plexspaces_user_hits{tenant_id=\"tenant-a\"} 8\n";

    /// The `/metrics` body a token of `tenant-a` holding exactly `namespaces` receives.
    async fn metrics_body_for(namespaces: &[&str]) -> String {
        use crate::http_gateway::test_support::signed_api_token_for;
        let key = test_key();
        let locator: Arc<dyn ServiceLocator> =
            Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let metrics = Arc::new(plexspaces_actor::FixedMetricsText(EXPOSITION));
        let router = behind_auth(
            node_router(
                node_service_over(&locator),
                locator,
                metrics,
                false,
                Some(key.clone()),
            ),
            gateway_state(Some(key.clone()), Ok(false)),
        );
        let token = format!(
            "Bearer {}",
            signed_api_token_for(&key, "tenant-a", false, namespaces)
        );
        let req = request("GET", policy_gate::METRICS.path, Some(&token), None);
        let response = tower::ServiceExt::oneshot(router, req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn metrics_of_a_token_are_limited_to_its_tenant_and_the_namespaces_it_holds() {
        // A restricted token: its namespace and the tenant's user series, nothing else.
        let restricted = metrics_body_for(&["ns-a"]).await;
        assert!(
            restricted.contains("work_total{tenant_id=\"tenant-a\",namespace=\"ns-a\"} 1"),
            "{restricted}"
        );
        assert!(restricted.contains("plexspaces_user_hits"), "{restricted}");
        for hidden in ["ns-b", "tenant-b", "node_up"] {
            assert!(!restricted.contains(hidden), "{hidden} in {restricted}");
        }

        // A token without a grant sees only the user series.
        let none = metrics_body_for(&[]).await;
        assert!(
            none.contains("plexspaces_user_hits") && !none.contains("work_total"),
            "{none}"
        );

        // A wildcard token sees every namespace of its own tenant, and still nothing else.
        let wildcard = metrics_body_for(&["*"]).await;
        assert!(
            wildcard.contains("ns-a") && wildcard.contains("ns-b"),
            "{wildcard}"
        );
        assert!(
            !wildcard.contains("tenant-b") && !wildcard.contains("node_up"),
            "{wildcard}"
        );
    }

    #[test]
    fn a_server_error_of_the_node_list_hides_its_cause() {
        let internal = list_nodes_failure(&tonic::Status::internal("postgres://user:secret@db"));
        assert_eq!(
            internal,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error".to_string()
            )
        );
        let refused = list_nodes_failure(&tonic::Status::invalid_argument(
            "page size must not be negative",
        ));
        assert_eq!(
            refused,
            (
                StatusCode::BAD_REQUEST,
                "page size must not be negative".to_string()
            )
        );
    }

    /// The node ids `GET /api/v1/nodes?<query>` lists on a node without authentication whose
    /// registry holds the full nodes `full-1`, `full-2`, `full-3` and the thin nodes of tenants
    /// `a` and `b`, asked as the tenant `tenant` (no header when empty).
    async fn listed_node_ids(query: &str, tenant: &str) -> (StatusCode, Vec<String>, Value) {
        use plexspaces_actor::{NodeRegistryTrait as _, RequestContextExt as _};
        use plexspaces_proto::node::v1::{NodeConfig, NodeRegistration, NodeRole};
        use plexspaces_services::node_registry::{NodeRegistry, NodeRegistryRuntimeConfig};
        use tower::ServiceExt;

        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(true).unwrap();
        locator
            .register_node_config(NodeConfig {
                id: "test-node".to_string(),
                ..Default::default()
            })
            .await;
        locator
            .register_object_registry(plexspaces_actor::in_memory_object_registry().await)
            .await;
        let registry = Arc::new(NodeRegistry::new(
            plexspaces_actor::in_memory_object_registry().await,
            "test-node".to_string(),
            String::new(),
            NodeRegistryRuntimeConfig {
                gossip_enabled: false,
                ..NodeRegistryRuntimeConfig::default()
            },
            Some(locator.clone() as Arc<dyn ServiceLocator>),
            Arc::new(plexspaces_common::SystemClock),
        ));
        let system = plexspaces_actor::RequestContext::system_admin();
        for id in ["full-1", "full-2", "full-3"] {
            let registration = NodeRegistration {
                node_id: id.to_string(),
                node_address: format!("http://{id}:9000"),
                node_role: NodeRole::NodeRoleFull as i32,
                ..NodeRegistration::default()
            };
            registry.register_node(&system, registration).await.unwrap();
        }
        for owner in ["a", "b"] {
            let id = plexspaces_common::thin_node_id(owner, "c1");
            let ctx = plexspaces_actor::RequestContext::new_without_auth(
                owner.to_string(),
                "ns".to_string(),
            );
            let registration = NodeRegistration {
                node_address: format!("ws://{id}"),
                node_id: id,
                node_role: NodeRole::NodeRoleThin as i32,
                ..NodeRegistration::default()
            };
            registry.register_node(&ctx, registration).await.unwrap();
        }
        locator.register_node_registry(registry).await;
        let locator: Arc<dyn ServiceLocator> = locator;
        let router = node_router(
            node_service_over(&locator),
            locator,
            Arc::new(plexspaces_actor::FixedMetricsText("")),
            true,
            None,
        );

        let mut builder = axum::http::Request::builder()
            .method("GET")
            .uri(format!("{}?{query}", policy_gate::NODES.path));
        if !tenant.is_empty() {
            builder = builder.header("x-tenant-id", tenant);
        }
        let response = router
            .oneshot(builder.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        let ids = body["nodes"]
            .as_array()
            .map(|nodes| {
                nodes
                    .iter()
                    .map(|n| n["node_id"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default();
        (status, ids, body)
    }

    #[tokio::test]
    async fn the_node_list_of_an_open_node_pages_by_node_id_and_a_tenant_sees_only_its_own_thin_nodes(
    ) {
        // Pages follow the id order and the token is the last id of the previous page.
        let (status, first, body) = listed_node_ids("page_size=2", "a").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(first.len(), 2, "{body}");
        let token = body["next_page_token"].as_str().unwrap();
        assert_eq!(token, first[1], "{body}");
        let (_, rest, body) =
            listed_node_ids(&format!("page_size=100&page_token={token}"), "a").await;
        assert!(rest.iter().all(|id| id.as_str() > token), "{rest:?}");
        assert_eq!(body["next_page_token"], "");

        // Over every page: the full nodes, the thin node of the asking tenant, no other thin node.
        let (_, all, _) = listed_node_ids("page_size=100", "a").await;
        for full in ["full-1", "full-2", "full-3"] {
            assert!(all.iter().any(|id| id == full), "{full} in {all:?}");
        }
        assert!(
            all.iter().any(|id| id == "thin:a:c1"),
            "own thin node in {all:?}"
        );
        assert!(
            all.iter().all(|id| id != "thin:b:c1"),
            "another tenant's thin node in {all:?}"
        );
    }

    #[tokio::test]
    async fn the_node_list_refuses_a_negative_page_size_with_the_reason() {
        let (status, _, body) = listed_node_ids("page_size=-1", "a").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.as_str().unwrap().contains("negative"), "{body}");
    }

    #[tokio::test]
    async fn without_the_layer_the_node_list_fails_closed() {
        let key = test_key();
        let locator: Arc<dyn ServiceLocator> =
            Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let router = node_router(
            node_service_over(&locator),
            locator,
            Arc::new(plexspaces_actor::FixedMetricsText("")),
            false,
            Some(key.clone()),
        );
        let token = bearer(&key, true);
        let req = request("GET", policy_gate::NODES.path, Some(&token), None);
        assert_eq!(status_of(router, req).await, StatusCode::UNAUTHORIZED);
    }
}
