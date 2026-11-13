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
//! ## Purpose
//! Serves dashboard HTML pages and handles dashboard API requests.
//! Routes:
//! - GET / → Home page
//! - GET /node/{node_id} → Node detail page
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
    routing::{get, post},
    Router,
};
use std::sync::Arc;

use plexspaces_actor::ServiceLocator;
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

/// Create dashboard router with unified gateway state type so node can merge it.
/// Node calls .with_state(gateway_state) once after merging to get Router<()> for serve.
pub fn create_dashboard_router() -> Router<HttpGatewayState> {
    Router::new()
        .route("/", get(pages::home_page))
        .route("/dashboard", get(pages::home_page)) // Alias for home
        .route("/dashboard/node/:node_id", get(pages::node_page))
        .route("/dashboard/metrics", get(pages::metrics_page_local))
        .route("/dashboard/metrics/:node_id", get(pages::metrics_page))
        .route("/dashboard/application/:name", get(pages::application_page))
        .route("/dashboard/tenant/:tenant_id", get(pages::tenant_page))
        .route("/dashboard/users", get(pages::users_page))
        .route("/dashboard/tokens", get(pages::tokens_page))
        .route("/static/dashboard.css", get(pages::serve_css))
        .route("/static/dashboard.js", get(pages::serve_js))
        .route("/static/dashboard/layout.js", get(pages::serve_layout_js))
        .route("/api/v1/dashboard/summary", get(nodes::api_summary))
        .route("/api/v1/dashboard/nodes", get(nodes::api_nodes))
        .route(
            "/api/v1/dashboard/node/:node_id",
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
            "/api/v1/dashboard/application/:name",
            get(applications::api_application_detail),
        )
        .route("/api/v1/dashboard/actors", get(actors::api_actors))
        .route(
            "/api/v1/dashboard/actor/:actor_id",
            get(actors::api_actor_detail),
        )
        .route(
            "/api/v1/dashboard/actor/:actor_id/stop",
            post(actors::api_actor_stop),
        )
        .route(
            "/api/v1/dashboard/dependencies",
            get(system::api_dependencies),
        )
        .route("/api/v1/dashboard/system-info", get(system::api_system_info))
        .route("/api/v1/dashboard/objects", get(registry::api_objects))
        .route("/api/v1/dashboard/keyvalue", get(registry::api_keyvalues))
        .route(
            "/api/v1/dashboard/tuplespace",
            get(registry::api_tuplespaces),
        )
        .route("/api/v1/dashboard/blobs", get(blobs::api_blobs))
        .route(
            "/api/v1/dashboard/blob/:blob_id/presigned-url",
            post(blobs::api_blob_presigned_url),
        )
        .route(
            "/api/v1/dashboard/blob/:blob_id/download",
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
            "/static/dashboard.js",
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
}
