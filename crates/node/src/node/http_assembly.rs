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
use crate::ws_transport_client::PendingAsks;
use plexspaces_actor::ServiceLocator as _;
use plexspaces_grpc_middleware::JwtKeyPair;
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::tracing_control_service::TracingControlServiceImpl;
use plexspaces_services::user_service::ApiTokenRepository;
use std::sync::Arc;

/// Everything the HTTP routes are built from.
pub(super) struct HttpGatewayInputs {
    pub(super) actor_service: Arc<ActorServiceImpl>,
    pub(super) node_connectivity: Arc<dyn plexspaces_actor::NodeConnectivity>,
    pub(super) node_service: Arc<plexspaces_services::node_service::NodeServiceImpl>,
    pub(super) auth_disabled: bool,
    pub(super) jwt_key_pair: Option<Arc<JwtKeyPair>>,
    pub(super) auth_route_state: Option<AuthRouteState>,
    pub(super) token_repo: Option<Arc<dyn ApiTokenRepository>>,
    pub(super) tracing_control: Arc<TracingControlServiceImpl>,
    pub(super) dashboard_http:
        Option<Arc<plexspaces_services::dashboard_service::DashboardServiceImpl>>,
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
        let ws_registry = self.create_ws_registry();
        let pending_asks = Arc::new(PendingAsks::new());
        let ws_state = self
            .create_ws_route_state(&inputs, ws_registry.clone(), pending_asks.clone())
            .await;
        self.register_ws_transport_clients(ws_registry, pending_asks, inputs.auth_disabled)
            .await?;

        let static_registry: crate::http_routes::StaticRegistry =
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));

        let http_routes = crate::http_routes::all_http_routes(
            inputs.actor_service.clone(),
            self.service_locator.clone(),
            inputs.node_service,
            inputs.node_connectivity,
            inputs.auth_disabled,
            inputs.jwt_key_pair.clone(),
            inputs.auth_route_state,
            ws_state,
            static_registry,
            Some(inputs.tracing_control),
        );
        let gateway_state: crate::http_gateway::HttpGatewayState = (
            inputs.actor_service,
            inputs.auth_disabled,
            inputs.jwt_key_pair,
            self.service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>,
            inputs.dashboard_http,
            inputs.token_repo,
        );
        Ok(Self::with_gateway_auth(http_routes, gateway_state))
    }

    /// Construct WS registry for WebSocket thin-client support, with a stale-session reaper
    /// that uses 3× the heartbeat interval as the staleness threshold.
    fn create_ws_registry(&self) -> Arc<WsRegistry> {
        let ws_registry = Arc::new(WsRegistry::new());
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
        pending_asks: Arc<PendingAsks>,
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
        }
    }

    /// Register WS transport clients in ServiceLocator for outbound WS routing.
    async fn register_ws_transport_clients(
        &self,
        ws_registry: Arc<WsRegistry>,
        pending_asks: Arc<PendingAsks>,
        auth_disabled: bool,
    ) -> Result<(), NodeError> {
        use crate::ws_transport_client::{WsActorTransportClient, WsNodeTransportClient};
        use plexspaces_actor::InitializableServiceLocator;

        let (grpc_actor, grpc_node) = self
            .service_locator
            .grpc_transport_clients()
            .await
            .map_err(NodeError::ConfigError)?;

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

        self.service_locator
            .register_actor_transport_client(
                ws_actor as std::sync::Arc<dyn plexspaces_service_traits::ActorTransportClient>,
            )
            .await;
        self.service_locator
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
    ) -> axum::Router {
        use plexspaces_dashboard::create_dashboard_router;
        crate::http_gateway::log_public_routes();
        let merged = http_routes.merge(create_dashboard_router().with_state(gateway_state.clone()));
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
    use crate::http_gateway::test_support::{bearer, gateway_state, request, test_key};
    use crate::http_routes::ws_routes::CachedSysinfo;
    use crate::http_routes::{policy_gate, WsRouteState};
    use axum::http::{HeaderMap, StatusCode};
    use tower::ServiceExt;

    const PROBE_PATH: &str = "/api/v1/dashboard/probe";

    struct NoConnectivity;

    #[async_trait::async_trait]
    impl plexspaces_actor::NodeConnectivity for NoConnectivity {
        async fn connect_to_nodes(
            &self,
            _: Vec<String>,
            _: Option<u64>,
        ) -> Result<plexspaces_actor::ConnectNodesResult, String> {
            Err("not connected in this test".to_string())
        }
    }

    /// The identity headers the handler sees, as `tenant|admin`.
    async fn echo_identity(headers: HeaderMap) -> String {
        let value = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("-").to_string();
        format!("{}|{}", value("x-tenant-id"), value("x-admin"))
    }

    /// The node's routes plus the probe, inside `with_gateway_auth`, authentication on.
    fn assembled(key: &Arc<JwtKeyPair>) -> axum::Router {
        let state = gateway_state(Some(key.clone()), Ok(false));
        let (actor_service, auth_disabled, jwt_key_pair, locator, _, token_repo) = state.clone();
        let ws_state = WsRouteState {
            actor_service: actor_service.clone(),
            ws_registry: Arc::new(WsRegistry::new()),
            pending_asks: Arc::new(PendingAsks::new()),
            service_locator: locator.clone(),
            node_registry: None,
            auth_disabled,
            jwt_key_pair: jwt_key_pair.clone(),
            sysinfo_cache: Arc::new(tokio::sync::RwLock::new(CachedSysinfo::new())),
            token_repo,
            clock: Arc::new(plexspaces_common::SystemClock),
        };
        let node_service = Arc::new(plexspaces_services::node_service::NodeServiceImpl::new(
            locator.clone(),
            "test-node".to_string(),
            tokio::time::Instant::now(),
            Arc::new(plexspaces_services::host_metrics::HostMetricsSampler::new()),
            Arc::new(std::sync::Mutex::new(
                plexspaces_actor::ProcessResourceSampler::new().expect("current process"),
            )),
        ));
        let routes = crate::http_routes::all_http_routes(
            actor_service,
            locator,
            node_service,
            Arc::new(NoConnectivity),
            auth_disabled,
            jwt_key_pair,
            None,
            ws_state,
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            None,
        );
        let probe = axum::Router::new().route(PROBE_PATH, axum::routing::get(echo_identity));
        Node::with_gateway_auth(routes.merge(probe), state)
    }

    async fn answer(router: &axum::Router, req: axum::extract::Request) -> (StatusCode, String) {
        let response = router.clone().oneshot(req).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn the_assembly_refuses_a_request_without_a_token_on_every_kind_of_route() {
        let router = assembled(&test_key());
        let undeploy = policy_gate::UNDEPLOY.path.replace(":application_id", "x");
        for (method, uri) in [
            ("DELETE", undeploy.as_str()),
            ("GET", "/api/v1/dashboard/summary"),
            ("GET", policy_gate::METRICS.path),
            ("GET", PROBE_PATH),
        ] {
            let (status, _) = answer(&router, request(method, uri, None, None)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    /// The string literals that follow `marker` in `source`.
    fn literals_after(source: &str, marker: &str) -> Vec<String> {
        source
            .split(marker)
            .skip(1)
            .filter_map(|rest| rest.trim_start().strip_prefix('"'))
            .filter_map(|rest| rest.split('"').next())
            .filter(|literal| literal.starts_with('/'))
            .map(str::to_string)
            .collect()
    }

    /// A request path that matches the route `pattern`.
    fn path_matching(pattern: &str) -> String {
        pattern
            .split('/')
            .map(|segment| match segment.chars().next() {
                Some(':') => "x".to_string(),
                Some('*') => "x/y".to_string(),
                _ => segment.to_string(),
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Whether the route is registered only by a node with a tracing control or user service.
    fn conditional_group(pattern: &str) -> bool {
        pattern.starts_with("/api/v1/admin/tracing/") || pattern.starts_with("/api/v1/auth/")
    }

    /// Every route the node registers is public (listed in `PUBLIC_ROUTES`) or answers 401
    /// without a token. The patterns are read from the sources that register them: the route
    /// table of `policy_gate` and the dashboard router.
    #[tokio::test]
    async fn every_registered_route_is_listed_as_public_or_refuses_a_request_without_a_token() {
        let mut patterns = literals_after(include_str!("../http_routes/policy_gate.rs"), "path:");
        #[cfg(feature = "dashboard")]
        patterns.extend(literals_after(
            include_str!("../../../dashboard/src/dashboard_handlers.rs"),
            ".route(",
        ));
        assert!(patterns.len() > 25, "the route sources were not read: {patterns:?}");
        let router = assembled(&test_key());

        for pattern in &patterns {
            let uri = path_matching(pattern);
            let (status, _) = answer(&router, request("GET", &uri, None, None)).await;
            let public = crate::http_gateway::PUBLIC_ROUTES.iter().any(|route| {
                route.pattern == pattern && route.method == axum::http::Method::GET
            });
            if public {
                assert_ne!(status, StatusCode::UNAUTHORIZED, "{pattern} is public");
            } else if conditional_group(pattern) {
                // Registered only when the node has a tracing control service or a user
                // service, which this assembly has not.
                assert!(
                    [StatusCode::UNAUTHORIZED, StatusCode::NOT_FOUND].contains(&status),
                    "{pattern}: {status}"
                );
            } else {
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{pattern} is not listed as public");
            }
        }
        // Every listed public route is a registered one.
        for route in crate::http_gateway::PUBLIC_ROUTES.iter() {
            let registered = patterns.iter().any(|pattern| pattern == route.pattern)
                || route.pattern.starts_with("/apps/");
            assert!(registered || !cfg!(feature = "dashboard"), "{} is not registered", route.pattern);
        }
    }

    /// `all_http_routes` registers no fallback: an unknown URL is the router's 404 here, so in
    /// the real server (where tonic's fallback is merged) it is tonic's guard that answers it
    /// (see `an_unknown_path_is_answered_by_the_grpc_guard_not_by_a_router_404`).
    #[tokio::test]
    async fn the_http_routes_register_no_fallback() {
        let router = assembled(&test_key());

        let (status, _) = answer(&router, request("GET", "/no/such/route", None, None)).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_assembly_refuses_a_member_on_a_tenant_admin_route() {
        let key = test_key();
        let router = assembled(&key);
        let member = bearer(&key, false);
        let uri = policy_gate::UNDEPLOY.path.replace(":application_id", "x");
        let (status, _) = answer(&router, request("DELETE", &uri, Some(&member), None)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[cfg(feature = "dashboard")]
    #[tokio::test]
    async fn the_assembly_lets_a_member_reach_the_dashboard_handlers() {
        let key = test_key();
        let router = assembled(&key);
        let member = bearer(&key, false);
        let req = request("GET", "/api/v1/dashboard/summary", Some(&member), None);
        let (status, _) = answer(&router, req).await;
        // Past the middleware, the handler finds no dashboard service in this unit test.
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn the_assembly_replaces_forged_identity_headers_with_the_claims() {
        let key = test_key();
        let router = assembled(&key);
        let member = bearer(&key, false);
        let mut req = request("GET", PROBE_PATH, Some(&member), None);
        req.headers_mut().insert("x-tenant-id", "tenant-evil".parse().unwrap());
        req.headers_mut().insert("x-admin", "true".parse().unwrap());
        let (status, body) = answer(&router, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "tenant-a|false");
    }
}
