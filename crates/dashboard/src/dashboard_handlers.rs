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

//! Dashboard HTTP Handlers
//!
//! Routes:
//! - GET / → Home page
//! - GET /dashboard/node/{node_id} → Node detail page
//! - GET /static/* → Static assets (JS, CSS)
//! - GET /api/v1/dashboard/* → Dashboard API endpoints (UI; not a substitute for ApplicationService HTTP)
//!
//! ## Layout
//! This file only declares the shared gateway state type and the route table; the handlers
//! live in one module per resource area so each stays small and testable on its own:
//! `pages` (HTML/static), `nodes`, `applications`, `tenants`, `actors`, `registry`
//! (objects/key-value/tuplespaces), `blobs`, `metrics`, `system`, plus `request` for the
//! helpers they share.

use axum::{
    http::Method,
    routing::{get, post},
    Router,
};
use std::sync::Arc;

use plexspaces_actor::ServiceLocator;
use plexspaces_common::{RouteAccess, RouteDecl};
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::dashboard_service::DashboardServiceImpl;

mod actors;
mod applications;
mod blobs;
mod metrics;
mod nodes;
mod pages;
mod registry;
mod request;
mod system;
mod tenants;

/// Shared HTTP gateway state type (must match node's HttpGatewayState for router merge).
pub type HttpGatewayState = (
    Arc<ActorServiceImpl>,
    bool,
    Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
    Arc<dyn ServiceLocator>,
    Option<Arc<DashboardServiceImpl>>,
    Option<Arc<dyn plexspaces_services::user_service::ApiTokenRepository>>,
);

const PAGE: RouteAccess = RouteAccess::Public {
    reason: "static page; its data calls carry the session",
};
const ASSET: RouteAccess = RouteAccess::Public {
    reason: "dashboard asset",
};

const fn dashboard_route(
    method: Method,
    path: &'static str,
    access: RouteAccess,
    handler: &'static str,
) -> RouteDecl {
    RouteDecl {
        method,
        path,
        access,
        handler,
        source: "dashboard/src/dashboard_handlers.rs",
    }
}

/// Every route of [`create_dashboard_router`].
///
/// Decision: the pages and assets are public because they are static HTML and JS; their data
/// calls are the `/api/v1/dashboard/*` rows, which need a token. A test compares this table with
/// the registrations above in both directions (docs/security.md, "Route tables").
pub static DASHBOARD_HTTP_ROUTES: [RouteDecl; 31] = [
    dashboard_route(Method::GET, "/", PAGE, "home_page"),
    dashboard_route(Method::GET, "/dashboard", PAGE, "home_page"),
    dashboard_route(Method::GET, "/dashboard/node/{node_id}", PAGE, "node_page"),
    dashboard_route(
        Method::GET,
        "/dashboard/metrics",
        PAGE,
        "metrics_page_local",
    ),
    dashboard_route(
        Method::GET,
        "/dashboard/metrics/{node_id}",
        PAGE,
        "metrics_page",
    ),
    dashboard_route(
        Method::GET,
        "/dashboard/application/{name}",
        PAGE,
        "application_page",
    ),
    dashboard_route(
        Method::GET,
        "/dashboard/tenant/{tenant_id}",
        PAGE,
        "tenant_page",
    ),
    dashboard_route(Method::GET, "/dashboard/users", PAGE, "users_page"),
    dashboard_route(Method::GET, "/dashboard/tokens", PAGE, "tokens_page"),
    dashboard_route(Method::GET, "/static/dashboard.css", ASSET, "serve_css"),
    dashboard_route(
        Method::GET,
        "/static/dashboard/layout.js",
        ASSET,
        "serve_layout_js",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/summary",
        RouteAccess::Authenticated,
        "api_summary",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/nodes",
        RouteAccess::Authenticated,
        "api_nodes",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/node/{node_id}",
        RouteAccess::Authenticated,
        "api_node_dashboard",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/local-recorder-summary",
        RouteAccess::Authenticated,
        "api_local_recorder_summary",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/applications",
        RouteAccess::Authenticated,
        "api_applications",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/tenants",
        RouteAccess::Authenticated,
        "api_tenants",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/application/{name}",
        RouteAccess::Authenticated,
        "api_application_detail",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/actors",
        RouteAccess::Authenticated,
        "api_actors",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/actor/{actor_id}",
        RouteAccess::Authenticated,
        "api_actor_detail",
    ),
    dashboard_route(
        Method::POST,
        "/api/v1/dashboard/actor/{actor_id}/stop",
        RouteAccess::Authenticated,
        "api_actor_stop",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/dependencies",
        RouteAccess::Authenticated,
        "api_dependencies",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/system-info",
        RouteAccess::Authenticated,
        "api_system_info",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/objects",
        RouteAccess::Authenticated,
        "api_objects",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/keyvalue",
        RouteAccess::Authenticated,
        "api_keyvalues",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/tuplespace",
        RouteAccess::Authenticated,
        "api_tuplespaces",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/blobs",
        RouteAccess::Authenticated,
        "api_blobs",
    ),
    dashboard_route(
        Method::POST,
        "/api/v1/dashboard/blob/{blob_id}/presigned-url",
        RouteAccess::Authenticated,
        "api_blob_presigned_url",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/blob/{blob_id}/download",
        RouteAccess::Authenticated,
        "api_blob_download",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/service-links",
        RouteAccess::Authenticated,
        "api_service_links",
    ),
    dashboard_route(
        Method::GET,
        "/api/v1/dashboard/metrics-table",
        RouteAccess::Authenticated,
        "api_metrics_table",
    ),
];

/// Create dashboard router with unified gateway state type so node can merge it.
/// Node calls .with_state(gateway_state) once after merging to get Router<()> for serve.
pub fn create_dashboard_router() -> Router<HttpGatewayState> {
    Router::new()
        .route("/", get(pages::home_page))
        .route("/dashboard", get(pages::home_page)) // Alias for home
        .route("/dashboard/node/{node_id}", get(pages::node_page))
        .route("/dashboard/metrics", get(pages::metrics_page_local))
        .route("/dashboard/metrics/{node_id}", get(pages::metrics_page))
        .route(
            "/dashboard/application/{name}",
            get(pages::application_page),
        )
        .route("/dashboard/tenant/{tenant_id}", get(pages::tenant_page))
        .route("/dashboard/users", get(pages::users_page))
        .route("/dashboard/tokens", get(pages::tokens_page))
        .route("/static/dashboard.css", get(pages::serve_css))
        .route("/static/dashboard/layout.js", get(pages::serve_layout_js))
        .route("/api/v1/dashboard/summary", get(nodes::api_summary))
        .route("/api/v1/dashboard/nodes", get(nodes::api_nodes))
        .route(
            "/api/v1/dashboard/node/{node_id}",
            get(nodes::api_node_dashboard),
        )
        .route(
            "/api/v1/dashboard/local-recorder-summary",
            get(metrics::api_local_recorder_summary),
        )
        .route(
            "/api/v1/dashboard/applications",
            get(applications::api_applications),
        )
        .route("/api/v1/dashboard/tenants", get(tenants::api_tenants))
        .route(
            "/api/v1/dashboard/application/{name}",
            get(applications::api_application_detail),
        )
        .route("/api/v1/dashboard/actors", get(actors::api_actors))
        .route(
            "/api/v1/dashboard/actor/{actor_id}",
            get(actors::api_actor_detail),
        )
        .route(
            "/api/v1/dashboard/actor/{actor_id}/stop",
            post(actors::api_actor_stop),
        )
        .route(
            "/api/v1/dashboard/dependencies",
            get(system::api_dependencies),
        )
        .route(
            "/api/v1/dashboard/system-info",
            get(system::api_system_info),
        )
        .route("/api/v1/dashboard/objects", get(registry::api_objects))
        .route("/api/v1/dashboard/keyvalue", get(registry::api_keyvalues))
        .route(
            "/api/v1/dashboard/tuplespace",
            get(registry::api_tuplespaces),
        )
        .route("/api/v1/dashboard/blobs", get(blobs::api_blobs))
        .route(
            "/api/v1/dashboard/blob/{blob_id}/presigned-url",
            post(blobs::api_blob_presigned_url),
        )
        .route(
            "/api/v1/dashboard/blob/{blob_id}/download",
            get(blobs::api_blob_download),
        )
        .route(
            "/api/v1/dashboard/service-links",
            get(system::api_service_links),
        )
        .route(
            "/api/v1/dashboard/metrics-table",
            get(metrics::api_metrics_table),
        )
        .layer(axum::middleware::map_response(pages::security_headers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn router() -> Router {
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let actor_service = Arc::new(ActorServiceImpl::new(locator.clone(), "node-1".to_string()));
        create_dashboard_router().with_state((actor_service, true, None, locator, None, None))
    }

    #[tokio::test]
    async fn pages_and_assets_carry_the_security_headers() {
        for uri in [
            "/",
            "/dashboard",
            "/dashboard/node/n1",
            "/static/dashboard.css",
            "/static/dashboard/layout.js",
        ] {
            let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let response = router().oneshot(request).await.unwrap();

            assert_eq!(response.status(), axum::http::StatusCode::OK, "{uri}");
            let header = |name: &str| response.headers()[name].to_str().unwrap().to_string();
            assert_eq!(header("x-content-type-options"), "nosniff", "{uri}");
            assert_eq!(header("referrer-policy"), "no-referrer", "{uri}");
            assert_eq!(
                header("content-security-policy"),
                "frame-ancestors 'none'; base-uri 'none'; object-src 'none'",
                "{uri}"
            );
        }
    }

    mod route_table {
        use super::super::*;
        use plexspaces_test_utils::route_scan::{names_used_by_fn, RegistrationKind, RouteScan};
        use plexspaces_test_utils::source_scan::parse_source;

        const SOURCE: &str = "dashboard/src/dashboard_handlers.rs";

        /// `(method, path, handler)` of every route the source registers.
        fn registered() -> Vec<(String, String, String)> {
            let scan = RouteScan::of_file(&parse_source(SOURCE));
            assert!(
                scan.unreadable_macros.is_empty(),
                "{SOURCE}: unreadable macro registers a route"
            );
            assert_eq!(
                scan.dynamic_paths().count(),
                0,
                "{SOURCE}: a route path is not a literal"
            );
            let other: Vec<_> = scan
                .outside(&[RegistrationKind::Route])
                .map(|r| r.kind)
                .collect();
            assert!(
                other.is_empty(),
                "{SOURCE}: registrations the table cannot list: {other:?}"
            );
            let mut rows = Vec::new();
            for route in scan.routes() {
                let path = route
                    .path
                    .as_ref()
                    .and_then(|p| p.literal())
                    .expect("a literal path");
                for handler in &route.handlers {
                    let method = handler.method.clone().expect("a known method");
                    rows.push((method, path.to_string(), handler.handler.clone()));
                }
            }
            rows.sort();
            rows
        }

        fn declared() -> Vec<(String, String, String)> {
            let mut rows: Vec<_> = DASHBOARD_HTTP_ROUTES
                .iter()
                .map(|r| {
                    (
                        r.method.to_string(),
                        r.path.to_string(),
                        r.handler.to_string(),
                    )
                })
                .collect();
            rows.sort();
            rows
        }

        #[test]
        fn the_table_lists_exactly_the_registered_routes() {
            let (registered, declared) = (registered(), declared());
            let missing: Vec<_> = registered
                .iter()
                .filter(|r| !declared.contains(r))
                .collect();
            let stale: Vec<_> = declared
                .iter()
                .filter(|r| !registered.contains(r))
                .collect();
            assert!(
                missing.is_empty(),
                "registered but not in the table: {missing:?}"
            );
            assert!(
                stale.is_empty(),
                "in the table but not registered: {stale:?}"
            );
        }

        #[test]
        fn no_route_is_declared_twice_and_every_row_names_this_source() {
            plexspaces_common::assert_unique(&DASHBOARD_HTTP_ROUTES);
            assert!(DASHBOARD_HTTP_ROUTES.iter().all(|r| r.source == SOURCE));
        }

        #[test]
        fn only_the_pages_and_assets_are_public_and_the_data_routes_need_a_token() {
            for route in &DASHBOARD_HTTP_ROUTES {
                if route.requires_token() {
                    assert!(
                        route.path.starts_with("/api/"),
                        "{} needs a token",
                        route.path
                    );
                } else {
                    assert!(!route.path.starts_with("/api/"), "{} is public", route.path);
                }
            }
        }

        /// A public handler serves static content and reads nothing of the request, so it
        /// cannot leak what a caller's identity would reveal. Secondary lint: a helper a handler
        /// calls is not followed; the guarantee is the live-router test in the node crate.
        #[test]
        fn a_public_handler_reads_no_state_headers_or_identity() {
            let pages = parse_source("dashboard/src/dashboard_handlers/pages.rs");
            let needles = [
                "State",
                "HeaderMap",
                "Extension",
                "dashboard_request",
                "caller_of",
            ];
            for route in DASHBOARD_HTTP_ROUTES.iter().filter(|r| !r.requires_token()) {
                let used = names_used_by_fn(&pages, route.handler, &needles)
                    .unwrap_or_else(|| panic!("{} is not a function of pages.rs", route.handler));
                assert!(used.is_empty(), "{} (public) uses {used:?}", route.handler);
            }
        }
    }
}
