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

//! Assembly of the node's HTTP side: REST routes, the WebSocket thin-client transport and the
//! authentication middleware that guards all of it.
//!
//! The routes share the TCP port with gRPC (see [`super::grpc_server`]). The WebSocket transport
//! clients are registered in the `ServiceLocator` here so that outbound routing prefers an open
//! WebSocket session and falls back to gRPC.

use super::config::heartbeat_interval_ms;
use super::definition::Node;
use super::error::NodeError;
use crate::http_routes::AuthRouteState;
use crate::ws_registry::WsRegistry;
use crate::ws_transport_client::WsPendingAsks;
use plexspaces_actor::ServiceLocator as _;
use plexspaces_grpc_middleware::JwtKeyPair;
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::tracing_control_service::TracingControlServiceImpl;
use plexspaces_services::user_service::ApiTokenRepository;
use std::sync::Arc;

/// Everything the HTTP routes are built from.
pub(super) struct HttpGatewayInputs {
    pub(super) actor_service: Arc<ActorServiceImpl>,
    /// The instance the gRPC server hosts, so both transports share one metric-label bound.
    pub(super) application: Arc<plexspaces_services::application_service::ApplicationServiceImpl>,
    pub(super) node_service: Arc<plexspaces_services::node_service::NodeServiceImpl>,
    pub(super) metrics: Arc<plexspaces_services::metrics_service::MetricsServiceImpl>,
    pub(super) auth_disabled: bool,
    pub(super) jwt_key_pair: Option<Arc<JwtKeyPair>>,
    pub(super) auth_route_state: Option<AuthRouteState>,
    pub(super) token_repo: Option<Arc<dyn ApiTokenRepository>>,
    pub(super) tracing_control: Arc<TracingControlServiceImpl>,
    pub(super) dashboard_http:
        Option<Arc<plexspaces_services::dashboard_service::DashboardServiceImpl>>,
    /// Policies of every method, the embedder's included.
    pub(super) policies: crate::grpc_auth::AccessPolicies,
    /// The embedder's routes, each with the gRPC method whose declared access it stands for.
    pub(super) embedder_routes: Vec<(String, axum::Router)>,
}

impl Node {
    /// Builds the HTTP routes of the node, including the WebSocket transport and the
    /// authentication middleware.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when the gRPC transport clients (the WebSocket fallback) are
    /// not available.
    pub(super) async fn assemble_http_routes(
        &self,
        inputs: HttpGatewayInputs,
    ) -> Result<axum::Router, NodeError> {
        let (ws_registry, pending_asks) = self
            .start_ws_transport(&inputs.actor_service, inputs.auth_disabled)
            .await?;
        // The workers' pushed series join this node's own on `/metrics`.
        let metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess> = Arc::new(
            crate::ws_worker_metrics::WithWorkerMetrics::new(
                inputs.metrics.clone(),
                ws_registry.clone(),
            ),
        );
        let ws_state = self
            .create_ws_route_state(&inputs, ws_registry, pending_asks)
            .await;

        let static_registry: crate::http_routes::StaticRegistry =
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));

        let http_routes = crate::http_routes::all_http_routes(
            inputs.actor_service.clone(),
            self.service_locator.clone(),
            inputs.node_service,
            metrics,
            &inputs.application,
            inputs.auth_disabled,
            inputs.jwt_key_pair.clone(),
            inputs.auth_route_state,
            ws_state,
            static_registry,
            Some(inputs.tracing_control),
        );
        // Merged before the authentication middleware goes around everything, so an embedder
        // route is authenticated like a built-in one and then gated by its method's declaration.
        let key_configured = inputs.jwt_key_pair.is_some();
        let http_routes = inputs.embedder_routes.into_iter().fold(
            http_routes,
            |routes, (grpc_method, router)| {
                routes.merge(crate::http_routes::policy_gate::gate_route(
                    router,
                    inputs.policies.clone(),
                    inputs.auth_disabled,
                    key_configured,
                    grpc_method,
                ))
            },
        );
        let gateway_state: crate::http_gateway::HttpGatewayState = (
            inputs.actor_service,
            inputs.auth_disabled,
            inputs.jwt_key_pair,
            self.service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>,
            inputs.dashboard_http,
            inputs.token_repo,
        );
        Ok(crate::http_serve::limit_body_idle(
            Self::with_gateway_auth(http_routes, gateway_state, inputs.policies),
            crate::http_serve::REST_BODY_IDLE_TIMEOUT,
        ))
    }

    /// Starts what a node needs to send and receive over WebSocket sessions, with or without a
    /// listener: the session registry, the ask correlation, the transport clients, and the
    /// outbound session to the leader when `runtime.gateway` is set. Returns the registry and the
    /// correlation the leader's route handlers share.
    pub(super) async fn start_ws_transport(
        &self,
        actor_service: &Arc<ActorServiceImpl>,
        auth_disabled: bool,
    ) -> Result<(Arc<WsRegistry>, Arc<WsPendingAsks>), NodeError> {
        let ws_registry = self.create_ws_registry();
        let pending_asks = Arc::new(WsPendingAsks::new());
        self.register_ws_transport_clients(ws_registry.clone(), pending_asks.clone(), auth_disabled)
            .await?;
        self.spawn_gateway_session(actor_service, ws_registry.clone(), pending_asks.clone())
            .await?;
        Ok((ws_registry, pending_asks))
    }

    /// Construct WS registry for WebSocket thin-client support, with a stale-session reaper
    /// that uses 3× the heartbeat interval as the staleness threshold.
    fn create_ws_registry(&self) -> Arc<WsRegistry> {
        let ws_registry = Arc::new(WsRegistry::with_limits(
            crate::ws_registry::SessionLimits::from_config(
                self.config.max_thin_sessions_per_tenant,
                self.config.max_thin_sessions,
            ),
        ));
        ws_registry.set_reachability(plexspaces_common::reachability::ReachabilitySink::spawn(
            self.service_locator.event_bus(),
        ));
        WsRegistry::spawn_reaper(
            ws_registry.clone(),
            std::time::Duration::from_millis(heartbeat_interval_ms(&self.config) * 3),
        );
        ws_registry
    }

    async fn create_ws_route_state(
        &self,
        inputs: &HttpGatewayInputs,
        ws_registry: Arc<WsRegistry>,
        pending_asks: Arc<WsPendingAsks>,
    ) -> crate::http_routes::WsRouteState {
        let ws_node_registry = self.service_locator.get_node_registry().await;
        crate::http_routes::WsRouteState {
            actor_service: inputs.actor_service.clone(),
            ws_registry,
            pending_asks,
            service_locator: self.service_locator.clone(),
            node_registry: ws_node_registry,
            auth_disabled: inputs.auth_disabled,
            jwt_key_pair: inputs.jwt_key_pair.clone(),
            sysinfo_cache: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::http_routes::ws_routes::CachedSysinfo::new(),
            )),
            token_repo: inputs.token_repo.clone(),
            clock: self.service_locator.clock(),
            cors_allowed_origins: self.cors_allowed_origins().await.into(),
            served_hosts: self.served_hosts().await.into(),
            loopback_bind: super::auth::bind_is_loopback(&self.config.listen_addr),
        }
    }

    /// The `runtime.gateway` of the release: set on a thin worker, which dials out to its leader.
    pub(super) async fn gateway_config(&self) -> Option<plexspaces_proto::node::v1::GatewayConfig> {
        self.release_spec
            .read()
            .await
            .as_ref()
            .and_then(|spec| spec.runtime.as_ref())
            .and_then(|runtime| runtime.gateway.clone())
    }

    /// Dials the leader when `runtime.gateway` is set (a thin node); see `ws_gateway`.
    async fn spawn_gateway_session(
        &self,
        actor_service: &Arc<ActorServiceImpl>,
        ws_registry: Arc<WsRegistry>,
        pending_asks: Arc<WsPendingAsks>,
    ) -> Result<(), NodeError> {
        if let Some(gateway) = self.gateway_config().await {
            // The leader names the session `thin:{tenant}:{id}`; a node under another id could
            // never be addressed, so refuse it here instead of redialling forever.
            let thin_prefix = plexspaces_common::thin_node_id(&gateway.tenant_id, "");
            if !self.id.as_str().starts_with(&thin_prefix) {
                return Err(NodeError::ConfigError(format!(
                    "runtime.gateway needs the node id to start with {thin_prefix}; build the node with NodeBuilder so it derives it"
                )));
            }
            ws_registry.expect_upstream();
            self.start_gateway(
                gateway,
                crate::ws_gateway::GatewayDeps {
                    node_id: self.id.as_str().to_string(),
                    actor_service: actor_service.clone(),
                    ws_registry,
                    pending_asks,
                    outbox: self.service_locator.get_outbox_service().await,
                    metrics: self
                        .service_locator
                        .metrics_service()
                        .await
                        .map(|m| m as Arc<dyn plexspaces_actor::MetricsServiceAccess>),
                },
            );
        }
        Ok(())
    }

    /// Register WS transport clients in ServiceLocator for outbound WS routing.
    async fn register_ws_transport_clients(
        &self,
        ws_registry: Arc<WsRegistry>,
        pending_asks: Arc<WsPendingAsks>,
        auth_disabled: bool,
    ) -> Result<(), NodeError> {
        use crate::ws_transport_client::{WsActorTransportClient, WsNodeTransportClient};

        let clients = self
            .service_locator
            .get_clients_manager()
            .await
            .ok_or_else(|| {
                NodeError::ConfigError("ClientsManager is not initialized".to_string())
            })?;
        let (grpc_actor, grpc_node) = clients.grpc_transport_clients();

        let ws_actor = std::sync::Arc::new(WsActorTransportClient::new(
            ws_registry.clone(),
            pending_asks.clone(),
            grpc_actor as std::sync::Arc<dyn plexspaces_service_traits::ActorTransportClient>,
            auth_disabled,
        ));
        let ws_node = std::sync::Arc::new(WsNodeTransportClient::new(
            ws_registry.clone(),
            pending_asks.clone(),
            grpc_node as std::sync::Arc<dyn plexspaces_service_traits::NodeTransportClient>,
        ));

        clients
            .register_actor_transport_client(
                ws_actor as std::sync::Arc<dyn plexspaces_service_traits::ActorTransportClient>,
            )
            .await;
        clients
            .register_node_transport_client(
                ws_node as std::sync::Arc<dyn plexspaces_service_traits::NodeTransportClient>,
            )
            .await;
        let ws_reg_trait: std::sync::Arc<dyn plexspaces_actor::WsRegistryTrait> = ws_registry;
        self.service_locator
            .register_ws_registry(ws_reg_trait)
            .await;
        Ok(())
    }

    /// Mounts the dashboard router and puts the HTTP authentication middleware around all routes.
    #[cfg(feature = "dashboard")]
    fn with_gateway_auth(
        http_routes: axum::Router,
        gateway_state: crate::http_gateway::HttpGatewayState,
        policies: crate::grpc_auth::AccessPolicies,
    ) -> axum::Router {
        use plexspaces_dashboard::create_dashboard_router;
        crate::http_gateway::log_public_routes();
        let dashboard = crate::http_routes::policy_gate::gate_dashboard(
            create_dashboard_router().with_state(gateway_state.clone()),
            policies,
            gateway_state.1,
            gateway_state.2.is_some(),
        );
        let merged = http_routes.merge(dashboard);
        merged.layer(axum::middleware::from_fn_with_state(
            gateway_state,
            crate::http_gateway::http_auth_middleware,
        ))
    }

    /// Puts the HTTP authentication middleware around all routes.
    #[cfg(not(feature = "dashboard"))]
    fn with_gateway_auth(
        http_routes: axum::Router,
        gateway_state: crate::http_gateway::HttpGatewayState,
        _policies: crate::grpc_auth::AccessPolicies,
    ) -> axum::Router {
        crate::http_gateway::log_public_routes();
        http_routes.layer(axum::middleware::from_fn_with_state(
            gateway_state,
            crate::http_gateway::http_auth_middleware,
        ))
    }
}

/// Tests of the assembled HTTP side: the node's real `all_http_routes` (and the dashboard router)
/// inside the real `with_gateway_auth`, with authentication on and an ES256 key.
///
/// Every refusal asserted here is the middleware's: without the `.layer(...)` of
/// `with_gateway_auth` the gated route answers 401 instead of 403 for a member (the handler's gate
/// finds no claims), the dashboard summary answers 503 instead of 401 (its handler finds no
/// dashboard service), and the probe echoes the forged headers.
///
/// Limit: the dashboard handlers need a `DashboardServiceImpl` that a unit test cannot build, so
/// the stamping of the identity headers is observed on a probe route registered under the dashboard
/// API prefix, added only here, inside the same assembly.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_gateway::test_support::{
        auth_route_state, bearer, gateway_state, request, test_key,
    };
    use crate::http_routes::ws_routes::CachedSysinfo;
    use crate::http_routes::{policy_gate, WsRouteState};
    use axum::http::{HeaderMap, StatusCode};
    use tower::ServiceExt;

    const PROBE_PATH: &str = "/api/v1/dashboard/probe";

    /// The identity headers the handler sees, as `tenant|admin`.
    async fn echo_identity(headers: HeaderMap) -> String {
        let value = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-")
                .to_string()
        };
        format!("{}|{}", value("x-tenant-id"), value("x-admin"))
    }

    /// The node's routes (with the user-service routes and the tracing control, as a node that
    /// has both) plus the probe, inside `with_gateway_auth`, authentication on.
    async fn assembled(key: &Arc<JwtKeyPair>) -> axum::Router {
        let state = gateway_state(Some(key.clone()), Ok(false));
        let (actor_service, auth_disabled, jwt_key_pair, locator, _, token_repo) = state.clone();
        let ws_state = WsRouteState {
            actor_service: actor_service.clone(),
            ws_registry: Arc::new(WsRegistry::new()),
            pending_asks: Arc::new(WsPendingAsks::new()),
            service_locator: locator.clone(),
            node_registry: None,
            auth_disabled,
            jwt_key_pair: jwt_key_pair.clone(),
            sysinfo_cache: Arc::new(tokio::sync::RwLock::new(CachedSysinfo::new())),
            token_repo,
            clock: Arc::new(plexspaces_common::SystemClock),
            cors_allowed_origins: Arc::from(vec![LISTED_ORIGIN.to_string()]),
            served_hosts: Arc::default(),
            loopback_bind: false,
        };
        let (host_metrics, process_sampler) = plexspaces_services::host_metrics::test_samplers();
        let node_service = Arc::new(plexspaces_services::node_service::NodeServiceImpl::new(
            locator.clone(),
            "test-node".to_string(),
            tokio::time::Instant::now(),
            host_metrics,
            process_sampler,
            std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
        ));
        let application = plexspaces_services::application_service::ApplicationServiceImpl::new(
            locator.clone(),
            None,
            std::time::Duration::from_secs(25),
            Arc::new(plexspaces_actor::NoMetricScopes),
        );
        let routes = crate::http_routes::all_http_routes(
            actor_service,
            locator,
            node_service,
            Arc::new(plexspaces_actor::FixedMetricsText("")),
            &application,
            auth_disabled,
            jwt_key_pair,
            Some(auth_route_state(key).await),
            ws_state,
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            Some(Arc::new(TracingControlServiceImpl::new())),
        );
        let probe = axum::Router::new().route(PROBE_PATH, axum::routing::get(echo_identity));
        Node::with_gateway_auth(
            routes.merge(probe),
            state,
            crate::grpc_auth::AccessPolicies::default(),
        )
    }

    async fn answer(router: &axum::Router, req: axum::extract::Request) -> (StatusCode, String) {
        let response = router.clone().oneshot(req).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn the_assembly_refuses_a_request_without_a_token_on_every_kind_of_route() {
        let router = assembled(&test_key()).await;
        let undeploy = policy_gate::UNDEPLOY.path.replace("{application_id}", "x");
        let mut requests = vec![
            ("DELETE", undeploy.as_str()),
            ("GET", policy_gate::METRICS.path),
            ("GET", PROBE_PATH),
        ];
        #[cfg(feature = "dashboard")]
        requests.push(("GET", "/api/v1/dashboard/summary"));
        for (method, uri) in requests {
            let (status, _) = answer(&router, request(method, uri, None, None)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    /// A request path that matches the route `pattern`.
    fn path_matching(pattern: &str) -> String {
        pattern
            .split('/')
            .map(|segment| match segment {
                s if s.starts_with("{*") => "x/y".to_string(),
                s if s.starts_with('{') => "x".to_string(),
                s => s.to_string(),
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Every route the node and the dashboard declare, through the real `all_http_routes` and
    /// dashboard router with authentication on: a pattern is public (a `Public` row) and answers
    /// without a token, or answers 401 without one, and each public row answers by its own
    /// method. The OIDC rows are registered only for a node with OIDC configured, which this
    /// assembly has not: they reach the router's 404, not the gateway's 401.
    #[tokio::test]
    async fn every_declared_route_is_public_or_refuses_a_request_without_a_token() {
        use crate::http_routes::policy_gate::{GATED_ROUTES, OPEN_ROUTES};
        let router = assembled(&test_key()).await;
        let mut patterns: std::collections::BTreeSet<&str> = GATED_ROUTES
            .iter()
            .map(|route| route.path)
            .chain(OPEN_ROUTES.iter().map(|route| route.path))
            .collect();
        #[cfg(feature = "dashboard")]
        patterns.extend(
            plexspaces_dashboard::DASHBOARD_HTTP_ROUTES
                .iter()
                .map(|r| r.path),
        );
        assert!(
            patterns.contains(policy_gate::WS.path),
            "the WebSocket route is probed"
        );

        for pattern in patterns {
            let uri = path_matching(pattern);
            let (status, _) = answer(&router, request("GET", &uri, None, None)).await;
            let public = crate::http_gateway::public_routes()
                .any(|route| route.is_public_for(&axum::http::Method::GET, pattern));
            if public {
                assert_ne!(status, StatusCode::UNAUTHORIZED, "GET {pattern} is public");
            } else {
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "GET {pattern} is not public"
                );
            }
        }
        for route in crate::http_gateway::public_routes() {
            let uri = path_matching(route.path);
            let req = request(route.method.as_str(), &uri, None, None);
            let (status, _) = answer(&router, req).await;
            assert_ne!(
                status,
                StatusCode::UNAUTHORIZED,
                "{} {} is public",
                route.method,
                uri
            );
        }
    }

    /// `all_http_routes` registers no fallback: the sealed server answers an unknown plain HTTP
    /// URL with a 404 and sends only gRPC requests to the gRPC guard (see
    /// `an_unknown_path_is_a_404_for_http_and_the_grpc_guard_for_grpc`).
    #[tokio::test]
    async fn the_http_routes_register_no_fallback() {
        let router = assembled(&test_key()).await;

        let (status, _) = answer(&router, request("GET", "/no/such/route", None, None)).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_assembly_refuses_a_member_on_a_tenant_admin_route() {
        let key = test_key();
        let router = assembled(&key).await;
        let member = bearer(&key, false);
        let uri = policy_gate::UNDEPLOY.path.replace("{application_id}", "x");
        let (status, _) = answer(&router, request("DELETE", &uri, Some(&member), None)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[cfg(feature = "dashboard")]
    #[tokio::test]
    async fn the_assembly_lets_a_member_reach_the_dashboard_handlers() {
        let key = test_key();
        let router = assembled(&key).await;
        let member = bearer(&key, false);
        let req = request("GET", "/api/v1/dashboard/summary", Some(&member), None);
        let (status, _) = answer(&router, req).await;
        // Past the middleware, the handler finds no dashboard service in this unit test.
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// The browser origin the assembled node lists in `cors_allowed_origins`.
    const LISTED_ORIGIN: &str = "https://console.example.com";

    fn ws_request(authorization: Option<&str>, origin: &str) -> axum::extract::Request {
        let mut req = request("GET", "/ws", authorization, None);
        req.headers_mut().insert("origin", origin.parse().unwrap());
        req
    }

    #[tokio::test]
    async fn the_assembly_judges_the_origin_of_a_ws_upgrade_after_the_token() {
        let key = test_key();
        let router = assembled(&key).await;
        let member = bearer(&key, false);

        let (status, body) =
            answer(&router, ws_request(Some(&member), "https://evil.example")).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::FORBIDDEN, r#"{"error":"origin not allowed"}"#)
        );

        // Without a token the caller gets the authentication answer, whatever the origin.
        let (status, _) = answer(&router, ws_request(None, "https://evil.example")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // A listed origin gets past the layer; the handler then refuses the plain GET.
        let (status, _) = answer(&router, ws_request(Some(&member), LISTED_ORIGIN)).await;
        assert_ne!(status, StatusCode::FORBIDDEN);
        assert_ne!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_assembly_replaces_forged_identity_headers_with_the_claims() {
        let key = test_key();
        let router = assembled(&key).await;
        let member = bearer(&key, false);
        let mut req = request("GET", PROBE_PATH, Some(&member), None);
        req.headers_mut()
            .insert("x-tenant-id", "tenant-evil".parse().unwrap());
        req.headers_mut().insert("x-admin", "true".parse().unwrap());
        let (status, body) = answer(&router, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "tenant-a|false");
    }
}
