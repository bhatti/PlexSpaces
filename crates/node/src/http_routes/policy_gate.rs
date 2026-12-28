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

//! The one gate that makes an HTTP route obey the gRPC method policy, and the table of every
//! HTTP route of the node's main router (`all_http_routes`) with the gRPC method it stands for.
//! The blob REST routes run on their own server and are covered by
//! `blob_http_router::authenticate` (all `Member` rows), not by this table; the dashboard routes
//! are covered below.
//!
//! An HTTP route that does what a gRPC method does must admit the same callers as that method's
//! row in the policy table (`grpc_auth::policy_for`). Each handler of a route with a non-`Member`
//! row calls [`authorize_caller`] with the gRPC method named by its [`GatedRoute`], so the two
//! entry points cannot drift.
//!
//! ## Decisions (rejected alternatives: docs/security.md, "Rejected alternatives behind the code
//! comments")
//! - **One gate, one table.** Every route path is a constant of this module ([`GatedRoute`],
//!   [`OpenRoute`]) and the unit tests keep a row per route; a route without a row fails.
//! - **`SystemOnly` means no user token**: a JWT user, a tenant admin included, gets 403.
//! - **The gate's 403 body is generic**; a route may word its own (`GET /api/v1/nodes`).
//! - **Fail closed.** No verified claims with authentication on is 401; a method missing from
//!   the table is 403.
//!
//! The dashboard routes live in the dashboard crate and stand for `DashboardService`; the ones
//! whose row is stricter than `Member` are in [`DASHBOARD_GATES`].

use axum::http::StatusCode;

use crate::grpc_auth::AccessPolicies;
use crate::http_jwt::JwtClaims;

/// An HTTP route whose gRPC counterpart has a non-`Member` policy row; its handler must call
/// [`authorize_caller`] with `grpc_method`.
pub(crate) struct GatedRoute {
    /// The path the router registers.
    pub(crate) path: &'static str,
    /// The gRPC method (`/package.Service/Method`) whose policy row decides who may call.
    pub(crate) grpc_method: &'static str,
}

/// An HTTP route that needs no policy gate beyond the authentication middleware.
pub(crate) struct OpenRoute {
    /// The path the router registers.
    pub(crate) path: &'static str,
}

/// `POST` deploy of an application.
pub(crate) const DEPLOY: GatedRoute = GatedRoute {
    path: "/api/v1/applications/deploy",
    grpc_method: "/plexspaces.application.v1.ApplicationDeployService/DeployApplication",
};
/// `DELETE` undeploy of an application.
pub(crate) const UNDEPLOY: GatedRoute = GatedRoute {
    path: "/api/v1/applications/{application_id}",
    grpc_method: "/plexspaces.application.v1.ApplicationService/UndeployApplication",
};
/// `POST` enable tracing.
pub(crate) const TRACING_ENABLE: GatedRoute = GatedRoute {
    path: "/api/v1/admin/tracing/enable",
    grpc_method: "/plexspaces.admin.v1.TracingControlService/EnableTracing",
};
/// `POST` disable tracing.
pub(crate) const TRACING_DISABLE: GatedRoute = GatedRoute {
    path: "/api/v1/admin/tracing/disable",
    grpc_method: "/plexspaces.admin.v1.TracingControlService/DisableTracing",
};
/// `GET` tracing status.
pub(crate) const TRACING_STATUS: GatedRoute = GatedRoute {
    path: "/api/v1/admin/tracing/status",
    grpc_method: "/plexspaces.admin.v1.TracingControlService/GetTracingStatus",
};
/// `GET` the users of the caller's tenant.
pub(crate) const AUTH_USERS: GatedRoute = GatedRoute {
    path: "/api/v1/auth/users",
    grpc_method: "/plexspaces.security.v1.UserService/ListUsers",
};
/// `GET` the tenants.
pub(crate) const AUTH_TENANTS: GatedRoute = GatedRoute {
    path: "/api/v1/auth/tenants",
    grpc_method: "/plexspaces.security.v1.UserService/ListTenants",
};
/// `GET` the nodes connected to this node.
pub(crate) const NODES: GatedRoute = GatedRoute {
    path: "/api/v1/nodes",
    grpc_method: "/plexspaces.node.v1.NodeService/ListConnectedNodes",
};

/// Every gated route of the node crate.
#[cfg(test)]
pub(crate) const GATED_ROUTES: [GatedRoute; 8] = [
    DEPLOY,
    UNDEPLOY,
    TRACING_ENABLE,
    TRACING_DISABLE,
    TRACING_STATUS,
    AUTH_USERS,
    AUTH_TENANTS,
    NODES,
];

/// `GET`/`POST`/`PUT` ask and tell, `DELETE` stop, of an actor.
pub(crate) const ACTORS: OpenRoute = OpenRoute {
    path: "/api/v1/actors/{namespace}/{actor_type}",
};
/// Ask and tell of an actor with the explicit `/ask` suffix.
pub(crate) const ACTORS_ASK: OpenRoute = OpenRoute {
    path: "/api/v1/actors/{namespace}/{actor_type}/ask",
};
/// The Prometheus exposition.
pub(crate) const METRICS: OpenRoute = OpenRoute { path: "/metrics" };
/// The WebSocket thin-client transport.
pub(crate) const WS: OpenRoute = OpenRoute {
    path: crate::http_routes::ws_routes::WS_UPGRADE_PATH,
};
/// The caller's own session information.
pub(crate) const AUTH_ME: OpenRoute = OpenRoute {
    path: "/api/v1/auth/me",
};
/// Logout (clears the session cookie).
pub(crate) const AUTH_LOGOUT: OpenRoute = OpenRoute {
    path: "/api/v1/auth/logout",
};
/// The caller's own API tokens: list and create.
pub(crate) const AUTH_TOKENS: OpenRoute = OpenRoute {
    path: "/api/v1/auth/tokens",
};
/// Revocation of one of the caller's API tokens.
pub(crate) const AUTH_TOKEN: OpenRoute = OpenRoute {
    path: "/api/v1/auth/tokens/{token_id}",
};
/// The public verification keys.
pub(crate) const JWKS: OpenRoute = OpenRoute {
    path: "/.well-known/jwks.json",
};
/// OIDC login redirect.
pub(crate) const OIDC_LOGIN: OpenRoute = OpenRoute {
    path: "/api/v1/auth/oidc/login",
};
/// OIDC callback.
pub(crate) const OIDC_CALLBACK: OpenRoute = OpenRoute {
    path: "/api/v1/auth/oidc/callback",
};
/// Redirect of `/apps/{tenant_id}/{app_id}` to its slash form.
pub(crate) const APPS_REDIRECT: OpenRoute = OpenRoute {
    path: "/apps/{tenant_id}/{app_id}",
};
/// `index.html` of a deployed application.
pub(crate) const APPS_INDEX: OpenRoute = OpenRoute {
    path: "/apps/{tenant_id}/{app_id}/",
};
/// A static file of a deployed application.
pub(crate) const APPS_FILE: OpenRoute = OpenRoute {
    path: "/apps/{tenant_id}/{app_id}/{*filepath}",
};

/// Every ungated route of the node crate.
#[cfg(test)]
pub(crate) const OPEN_ROUTES: [OpenRoute; 14] = [
    ACTORS,
    ACTORS_ASK,
    METRICS,
    WS,
    AUTH_ME,
    AUTH_LOGOUT,
    AUTH_TOKENS,
    AUTH_TOKEN,
    JWKS,
    OIDC_LOGIN,
    OIDC_CALLBACK,
    APPS_REDIRECT,
    APPS_INDEX,
    APPS_FILE,
];

/// Lets the caller of the HTTP route standing for `grpc_method` through when that method's
/// policy row admits it.
///
/// With authentication on it takes the claims the HTTP auth middleware verified (signature,
/// expiry, revocation); the check costs one table lookup and no allocation on success.
///
/// # Errors
/// 503 when authentication is on without a JWT key, 401 without verified claims (the middleware
/// was bypassed, so fail closed), 403 when the method is not in the policy table or its row
/// does not admit the caller. With authentication off every caller passes, unscoped.
pub(crate) fn authorize_caller(
    auth_disabled: bool,
    key_configured: bool,
    claims: Option<&JwtClaims>,
    grpc_method: &str,
) -> Result<(), (StatusCode, String)> {
    authorize_in(
        &AccessPolicies::default(),
        auth_disabled,
        key_configured,
        claims,
        grpc_method,
    )
}

/// [`authorize_caller`] over a node's own policies, which include its embedder's methods: the
/// one gate body for built-in and embedder routes.
pub(crate) fn authorize_in(
    policies: &AccessPolicies,
    auth_disabled: bool,
    key_configured: bool,
    claims: Option<&JwtClaims>,
    grpc_method: &str,
) -> Result<(), (StatusCode, String)> {
    if auth_disabled {
        return Ok(());
    }
    if !key_configured {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Auth enabled but JWT key not configured".to_string(),
        ));
    }
    let claims =
        claims.ok_or_else(|| (StatusCode::UNAUTHORIZED, "Valid JWT required".to_string()))?;
    let policy = policies.lookup(grpc_method).ok_or_else(|| {
        (
            StatusCode::FORBIDDEN,
            "this method is not available to your role".to_string(),
        )
    })?;
    crate::grpc_auth::check_user_class(policy, claims)
        .map_err(|(_, message)| (StatusCode::FORBIDDEN, message))
}

/// A dashboard HTTP route whose rpc is stricter than `Member`: the dashboard handlers call the
/// service in process, so the auth layer never sees the rpc and this table gives the route the
/// rpc's declared policy.
pub(crate) struct DashboardGate {
    /// The path the dashboard router registers.
    pub(crate) path: &'static str,
    /// The rpc whose `plexspaces.security.v1.access` row decides who may call.
    pub(crate) grpc_method: &'static str,
}

/// The gated dashboard routes; a test keeps it equal to the non-`Member` `DashboardService` rows.
pub(crate) const DASHBOARD_GATES: [DashboardGate; 1] = [DashboardGate {
    path: "/api/v1/dashboard/service-links",
    grpc_method: "/plexspaces.dashboard.v1.DashboardService/GetServiceLinks",
}];

/// What a [`gate`] protects.
enum Scope {
    /// Every route of the router stands for one rpc.
    Router(String),
    /// Only the listed paths are gated; the rest pass.
    Paths(&'static [DashboardGate]),
}

/// Puts [`authorize_in`] in front of the routes of `router` named by `scope`. Apply it inside the
/// HTTP authentication middleware, which supplies the verified claims.
fn gate(
    router: axum::Router,
    policies: AccessPolicies,
    auth_disabled: bool,
    key_configured: bool,
    scope: Scope,
) -> axum::Router {
    use axum::extract::{Request, State};
    use axum::middleware::{from_fn_with_state, Next};
    use axum::response::{IntoResponse as _, Response};
    use std::sync::Arc;

    struct Gate {
        policies: AccessPolicies,
        auth_disabled: bool,
        key_configured: bool,
        scope: Scope,
    }
    async fn check(State(gate): State<Arc<Gate>>, request: Request, next: Next) -> Response {
        let grpc_method = match &gate.scope {
            Scope::Router(method) => method.as_str(),
            Scope::Paths(routes) => {
                match routes.iter().find(|r| r.path == request.uri().path()) {
                    Some(route) => route.grpc_method,
                    None => return next.run(request).await,
                }
            }
        };
        match authorize_in(
            &gate.policies,
            gate.auth_disabled,
            gate.key_configured,
            request.extensions().get::<JwtClaims>(),
            grpc_method,
        ) {
            Ok(()) => next.run(request).await,
            Err((status, message)) => (status, message).into_response(),
        }
    }
    router.layer(from_fn_with_state(
        Arc::new(Gate {
            policies,
            auth_disabled,
            key_configured,
            scope,
        }),
        check,
    ))
}

/// [`gate`] over every route of `router`, which stands for `grpc_method`.
pub(crate) fn gate_route(
    router: axum::Router,
    policies: AccessPolicies,
    auth_disabled: bool,
    key_configured: bool,
    grpc_method: String,
) -> axum::Router {
    gate(
        router,
        policies,
        auth_disabled,
        key_configured,
        Scope::Router(grpc_method),
    )
}

/// [`gate`] over the [`DASHBOARD_GATES`] paths of the dashboard router.
#[cfg(feature = "dashboard")]
pub(crate) fn gate_dashboard(
    router: axum::Router,
    policies: AccessPolicies,
    auth_disabled: bool,
    key_configured: bool,
) -> axum::Router {
    gate(
        router,
        policies,
        auth_disabled,
        key_configured,
        Scope::Paths(&DASHBOARD_GATES),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grpc_auth::{policy_for, UserAccess};
    use plexspaces_test_utils::route_scan::{RoutePath, RouteScan};
    use plexspaces_test_utils::source_scan::{
        crates_dir, is_test_only, parse_file_at, parse_source, rust_files_under,
    };

    /// Where a route gets the namespace it acts in; the HTTP counterpart of
    /// `namespace_gate::NsSource`, compared with the gRPC table below.
    #[derive(Clone, Copy)]
    enum HttpNs {
        /// The route reaches the service through the in-process gRPC bridge
        /// (`http_gateway::scoped_grpc_request`), so these gRPC methods authorize the namespace;
        /// each must be an `Authorized` row.
        Grpc(&'static [&'static str]),
        /// The response is filtered by the caller's namespace grant.
        RowFilter,
        /// No namespace dimension; the reason.
        Exempt(&'static str),
    }

    /// What an ungated route stands for in the gRPC policy table.
    enum Counterpart {
        /// The gRPC methods it stands for; each row is `Member` or `Public`.
        Rows(&'static [&'static str]),
        /// No gRPC method of the same meaning, or a deliberate difference; the reason.
        Exempt(&'static str),
    }

    /// The declaration of one route: what it stands for (ungated routes only; a gated route
    /// names its method in its constant) and where its namespace is authorized.
    struct Row {
        path: &'static str,
        counterpart: Option<Counterpart>,
        namespace: HttpNs,
    }

    const TENANT_ACCOUNTS: HttpNs =
        HttpNs::Exempt("accounts and tokens belong to a tenant, not to a namespace");
    const NODE_WIDE: HttpNs = HttpNs::Exempt("node-wide, no namespace");
    const PUBLIC: HttpNs = HttpNs::Exempt("public, no tenant data");
    const STATIC_FILES: Counterpart =
        Counterpart::Exempt("static files of a deployed application, public; no gRPC method");
    const ASK_ROWS: &[&str] = &[
        "/plexspaces.actor.v1.ActorService/AskReply",
        "/plexspaces.actor.v1.ActorService/SendMessage",
    ];
    const ACTOR_ROWS: &[&str] = &[
        "/plexspaces.actor.v1.ActorService/AskReply",
        "/plexspaces.actor.v1.ActorService/SendMessage",
        "/plexspaces.actor.v1.ActorService/DeleteActor",
    ];

    fn gated(route: &GatedRoute, namespace: HttpNs) -> Row {
        Row {
            path: route.path,
            counterpart: None,
            namespace,
        }
    }

    fn open(route: &OpenRoute, counterpart: Counterpart, namespace: HttpNs) -> Row {
        Row {
            path: route.path,
            counterpart: Some(counterpart),
            namespace,
        }
    }

    /// One row per route of `GATED_ROUTES` and `OPEN_ROUTES`, keyed by path.
    fn route_table() -> Vec<Row> {
        use HttpNs::{Grpc, RowFilter};
        let token_rows = Counterpart::Rows(&[
            "/plexspaces.security.v1.UserService/ListApiTokens",
            "/plexspaces.security.v1.UserService/CreateApiToken",
        ]);
        vec![
            gated(
                &DEPLOY,
                Grpc(&["/plexspaces.application.v1.ApplicationDeployService/DeployApplication"]),
            ),
            gated(
                &UNDEPLOY,
                Grpc(&["/plexspaces.application.v1.ApplicationService/UndeployApplication"]),
            ),
            gated(&TRACING_ENABLE, NODE_WIDE),
            gated(&TRACING_DISABLE, NODE_WIDE),
            gated(&TRACING_STATUS, NODE_WIDE),
            gated(&AUTH_USERS, TENANT_ACCOUNTS),
            gated(&AUTH_TENANTS, TENANT_ACCOUNTS),
            gated(&NODES, NODE_WIDE),
            open(&ACTORS, Counterpart::Rows(ACTOR_ROWS), Grpc(ACTOR_ROWS)),
            open(&ACTORS_ASK, Counterpart::Rows(ASK_ROWS), Grpc(ASK_ROWS)),
            open(
                &METRICS,
                Counterpart::Exempt(
                    "serves only the series labelled with the caller's tenant; the SystemOnly \
                     gRPC GetMetrics serves every series",
                ),
                RowFilter,
            ),
            open(
                &WS,
                Counterpart::Exempt(
                    "authenticated at the upgrade; each frame acts as the session's tenant on \
                     Member-class actor methods",
                ),
                Grpc(ASK_ROWS),
            ),
            open(
                &AUTH_ME,
                Counterpart::Exempt("the caller's own token claims; no gRPC method"),
                TENANT_ACCOUNTS,
            ),
            open(
                &AUTH_LOGOUT,
                Counterpart::Exempt("public; clears a cookie; no gRPC method"),
                PUBLIC,
            ),
            open(&AUTH_TOKENS, token_rows, TENANT_ACCOUNTS),
            open(
                &AUTH_TOKEN,
                Counterpart::Rows(&["/plexspaces.security.v1.UserService/DeleteApiToken"]),
                TENANT_ACCOUNTS,
            ),
            open(
                &JWKS,
                Counterpart::Exempt("public keys; no gRPC method"),
                PUBLIC,
            ),
            open(
                &OIDC_LOGIN,
                Counterpart::Exempt("login flow, public by nature; no gRPC method"),
                PUBLIC,
            ),
            open(
                &OIDC_CALLBACK,
                Counterpart::Exempt("login flow, public by nature; no gRPC method"),
                PUBLIC,
            ),
            open(&APPS_REDIRECT, STATIC_FILES, PUBLIC),
            open(&APPS_INDEX, STATIC_FILES, PUBLIC),
            open(&APPS_FILE, STATIC_FILES, PUBLIC),
        ]
    }

    fn row_of<'a>(table: &'a [Row], path: &str) -> &'a Row {
        table
            .iter()
            .find(|row| row.path == path)
            .unwrap_or_else(|| panic!("{path} has no row"))
    }

    #[test]
    fn every_route_has_exactly_one_row_and_every_row_has_a_route() {
        let table = route_table();
        let mut paths: Vec<&str> = GATED_ROUTES.iter().map(|route| route.path).collect();
        paths.extend(OPEN_ROUTES.iter().map(|route| route.path));
        let mut rows: Vec<&str> = table.iter().map(|row| row.path).collect();
        paths.sort_unstable();
        rows.sort_unstable();
        assert_eq!(
            rows, paths,
            "the route table and GATED_ROUTES/OPEN_ROUTES differ"
        );
        assert!(
            rows.windows(2).all(|pair| pair[0] != pair[1]),
            "a route has two rows"
        );
        for row in &table {
            assert_eq!(
                row.counterpart.is_none(),
                GATED_ROUTES.iter().any(|route| route.path == row.path),
                "{}: a gated route has no counterpart row; an open route has one",
                row.path
            );
        }
    }

    fn claims(is_admin: bool) -> JwtClaims {
        crate::http_gateway::test_support::claims("tenant-a", is_admin)
    }

    fn status_of(result: Result<(), (StatusCode, String)>) -> Option<StatusCode> {
        result.err().map(|(status, _)| status)
    }

    #[test]
    fn a_gated_route_admits_exactly_the_callers_of_its_policy_row() {
        for route in GATED_ROUTES {
            let method = route.grpc_method;
            let policy = policy_for(method).unwrap_or_else(|| panic!("{method} is not classified"));
            assert!(
                matches!(
                    policy.user,
                    UserAccess::TenantAdmin | UserAccess::SystemOnly
                ),
                "{method} has a Member or Public row and needs no gate"
            );
            let admin_passes = policy.user == UserAccess::TenantAdmin;

            assert_eq!(
                status_of(authorize_caller(false, true, None, method)),
                Some(StatusCode::UNAUTHORIZED),
                "{method}"
            );
            assert_eq!(
                status_of(authorize_caller(false, true, Some(&claims(false)), method)),
                Some(StatusCode::FORBIDDEN),
                "{method}"
            );
            assert_eq!(
                status_of(authorize_caller(false, true, Some(&claims(true)), method)),
                (!admin_passes).then_some(StatusCode::FORBIDDEN),
                "{method}"
            );
            assert_eq!(
                status_of(authorize_caller(false, false, Some(&claims(true)), method)),
                Some(StatusCode::SERVICE_UNAVAILABLE),
                "{method}"
            );
            assert_eq!(
                status_of(authorize_caller(true, false, None, method)),
                None,
                "{method}"
            );
        }
    }

    #[test]
    fn an_ungated_route_stands_for_member_or_public_rows_only() {
        for row in route_table() {
            if let Some(Counterpart::Rows(methods)) = row.counterpart {
                for method in methods {
                    let policy =
                        policy_for(method).unwrap_or_else(|| panic!("{method} is not classified"));
                    assert!(
                        matches!(policy.user, UserAccess::Member | UserAccess::Public),
                        "{} stands for {method}, whose row needs a gate",
                        row.path
                    );
                }
            }
        }
    }

    #[test]
    fn every_exemption_gives_a_reason() {
        // A path that is both gated and open is a duplicate row, which the first test rejects.
        for row in route_table() {
            if let Some(Counterpart::Exempt(reason)) = row.counterpart {
                assert!(!reason.is_empty(), "{}", row.path);
            }
        }
    }

    #[test]
    fn a_route_that_reaches_a_service_names_authorized_grpc_rows() {
        use crate::namespace_gate::{namespace_sources, NsSource};
        let rows = namespace_sources();
        for Row {
            path, namespace, ..
        } in route_table()
        {
            let HttpNs::Grpc(methods) = namespace else {
                continue;
            };
            assert!(!methods.is_empty(), "{path} names no gRPC row");
            for method in methods {
                let source = rows.iter().find(|(row, _)| row == method).map(|(_, s)| s);
                assert!(
                    matches!(source, Some(NsSource::Authorized(..))),
                    "{path} relies on {method}, whose namespace row is {source:?}"
                );
            }
        }
    }

    #[test]
    fn a_route_without_a_service_gives_a_reason_and_open_routes_stay_consistent() {
        for row in route_table() {
            if let HttpNs::Exempt(reason) = row.namespace {
                assert!(!reason.is_empty(), "{}", row.path);
            }
            // A route that stands for gRPC rows reaches those services, so it declares them.
            if let (Some(Counterpart::Rows(rows)), HttpNs::Grpc(methods)) =
                (&row.counterpart, &row.namespace)
            {
                let declared = methods.iter().all(|method| rows.contains(method));
                assert!(
                    declared,
                    "{} reaches rows its counterpart does not list",
                    row.path
                );
            }
        }
    }

    #[test]
    fn a_method_missing_from_the_policy_table_is_forbidden() {
        let result = authorize_caller(false, true, Some(&claims(true)), "/no.such.Service/Method");
        assert_eq!(status_of(result), Some(StatusCode::FORBIDDEN));
    }

    /// Source files outside the service itself that may use the application service, and the
    /// authorization each relies on. The service has no admin check of its own by design (see
    /// docs/security.md "Application service authorization"): a new user of it must be added
    /// here only after its caller is gated by the policy table or this gate.
    const APPLICATION_SERVICE_USERS: [(&str, &str); 7] = [
        (
            "node/src/http_routes/mod.rs",
            "HTTP: hands the node's instance to the deploy router, calls nothing",
        ),
        (
            "node/src/node/http_assembly.rs",
            "HTTP: carries the node's instance to the router assembly, calls nothing",
        ),
        (
            "node/src/node/grpc_services.rs",
            "gRPC: tower layer + policy table",
        ),
        (
            "node/src/node/grpc_server.rs",
            "gRPC: mounts the server behind the tower layer + policy table",
        ),
        (
            "node/src/http_routes/deploy_routes.rs",
            "HTTP: policy_gate (DeployApplication, UndeployApplication)",
        ),
        (
            "node/src/wasm_apps_loader.rs",
            "boot: system loader, no external caller",
        ),
        (
            "test-utils/src/stub_peers.rs",
            "test stub: serves a fake ApplicationService (not the real impl) for peer tests",
        ),
    ];

    /// Whether the non-test code of a file names one of `needles` as an identifier (a use, a
    /// path or a type; comments and strings are not code).
    struct NamesIdent<'a> {
        needles: &'a [&'a str],
        found: bool,
    }

    impl<'ast> syn::visit::Visit<'ast> for NamesIdent<'_> {
        plexspaces_test_utils::skip_test_only_items!();

        fn visit_ident(&mut self, ident: &'ast syn::Ident) {
            self.found |= self.needles.iter().any(|needle| ident == needle);
        }

        // Macro bodies are token streams the visitor does not enter; a name inside one counts
        // (a string that merely mentions it counts too: the check fails closed).
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let body = mac.tokens.to_string();
            let words = body.split(|c: char| !c.is_alphanumeric() && c != '_');
            self.found |= words.into_iter().any(|word| self.needles.contains(&word));
            syn::visit::visit_macro(self, mac);
        }
    }

    #[test]
    fn only_the_gated_edges_use_the_application_service() {
        use syn::visit::Visit;
        let crates_dir = crates_dir();
        let mut files = Vec::new();
        for krate in std::fs::read_dir(&crates_dir).expect("crates directory is readable") {
            let src = krate.expect("crate entry is readable").path().join("src");
            if src.is_dir() {
                files.extend(rust_files_under(&src));
            }
        }

        // The type itself, and the generated gRPC server that mounts it (a file can mount the
        // service from a field without ever naming the type).
        let needles = [
            "ApplicationServiceImpl",
            "ApplicationServiceServer",
            "ApplicationDeployServiceImpl",
            "ApplicationDeployServiceServer",
        ];
        let mut users: Vec<String> = files
            .iter()
            .filter(|path| {
                let relative = path.strip_prefix(&crates_dir).expect("under crates");
                let relative = relative.to_string_lossy().replace('\\', "/");
                !relative.starts_with("services/src/application_service/")
                    && !relative.starts_with("proto/src/generated/")
                    && relative != "node/src/http_routes/policy_gate.rs"
            })
            .filter(|path| {
                let mut names = NamesIdent {
                    needles: &needles,
                    found: false,
                };
                names.visit_file(&parse_file_at(path));
                names.found
            })
            .map(|path| {
                let relative = path.strip_prefix(&crates_dir).expect("under crates");
                relative.to_string_lossy().replace('\\', "/")
            })
            .collect();
        users.sort();

        let mut allowed: Vec<&str> = APPLICATION_SERVICE_USERS
            .iter()
            .map(|(path, _)| *path)
            .collect();
        allowed.sort_unstable();
        assert_eq!(
            users, allowed,
            "the application service has no admin check of its own: every user must be listed in \
             APPLICATION_SERVICE_USERS together with the gate that protects its callers"
        );
    }

    /// Counts `.grpc_service(..)` calls in code that is not test-only. A macro body is a token
    /// stream the visitor does not enter, so `add_service!` and its uses are not counted.
    #[derive(Default)]
    struct DirectRegistrations {
        count: usize,
    }

    impl<'ast> syn::visit::Visit<'ast> for DirectRegistrations {
        plexspaces_test_utils::skip_test_only_items!();

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            self.count += usize::from(call.method == "grpc_service");
            syn::visit::visit_expr_method_call(self, call);
        }
    }

    /// Every gRPC server is mounted through `add_service!`, which sets the node-wide compression
    /// and the per-service message limit; a direct `grpc_service` call would take the transport
    /// default and skip the limit. The one direct call is the standard health service, which has
    /// no request body worth bounding, and the embedder mount (`ServiceMount::service`), whose
    /// services are not the node's: their request size is bounded by the policy row the auth
    /// layer reads, and an embedder sets compression on its own generated server. Rejected: a
    /// typed builder wrapper, since the macro is the single place that already names each
    /// generated server's size methods.
    #[test]
    fn no_grpc_server_is_mounted_directly_except_the_standard_health() {
        use syn::visit::Visit;
        let src = crates_dir().join("node/src");
        let mut direct = Vec::new();
        for path in rust_files_under(&src) {
            let mut scan = DirectRegistrations::default();
            scan.visit_file(&parse_file_at(&path));
            if scan.count > 0 {
                let relative = path.strip_prefix(&src).expect("under node/src");
                direct.push((relative.to_string_lossy().replace('\\', "/"), scan.count));
            }
        }
        assert_eq!(
            direct,
            [
                ("embedder.rs".to_string(), 1),
                ("node/grpc_server.rs".to_string(), 1)
            ],
            "mount a gRPC server with add_service!, not grpc_service"
        );
    }

    /// The public inherent methods of the service. A new one is a new entry point, which needs a
    /// gated edge before it is listed here. The gRPC trait methods (deploy, undeploy, list,
    /// status) are not `pub` and are covered by the policy-table tests.
    /// `count_wasm_loader_outcome` only increments a metric for the boot loader. `new` and
    /// the `with_*` builders (durability, WASM runtime, application manager) only configure the
    /// service at construction.
    const APPLICATION_SERVICE_ENTRY_POINTS: [&str; 8] = [
        "new",
        "with_durability",
        "with_wasm_runtime",
        "with_application_manager",
        "register_wasm_deployment",
        "start_registered",
        "is_registered",
        "count_wasm_loader_outcome",
    ];

    #[test]
    fn the_application_service_has_no_unlisted_entry_point() {
        let dir = crates_dir().join("services/src/application_service");
        let files = rust_files_under(&dir);

        // The methods of the inherent impls of a file's production code: free functions are not
        // entry points. `pub` and `pub(crate)` count (reachable from other modules and crates);
        // `pub(super)` and private helpers are internal to the service module.
        let mut found = std::collections::BTreeSet::new();
        for file in files {
            for item in parse_file_at(&file).items {
                let syn::Item::Impl(item) = item else {
                    continue;
                };
                if item.trait_.is_some() || is_test_only(&item.attrs) {
                    continue;
                }
                for member in item.items {
                    let syn::ImplItem::Fn(method) = member else {
                        continue;
                    };
                    let reachable = match &method.vis {
                        syn::Visibility::Public(_) => true,
                        syn::Visibility::Restricted(r) => r.path.is_ident("crate"),
                        syn::Visibility::Inherited => false,
                    };
                    if reachable {
                        found.insert(method.sig.ident.to_string());
                    }
                }
            }
        }
        let listed: std::collections::BTreeSet<String> = APPLICATION_SERVICE_ENTRY_POINTS
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(
            found, listed,
            "a public method was added to or removed from the application service: give it a \
             gated edge, then list it"
        );
    }

    #[test]
    fn a_gated_route_that_reaches_a_service_names_its_own_method_among_the_rows() {
        let table = route_table();
        for route in GATED_ROUTES {
            if let HttpNs::Grpc(rows) = row_of(&table, route.path).namespace {
                assert!(
                    rows.contains(&route.grpc_method),
                    "{} is gated by {} but its namespace rows are {rows:?}",
                    route.path,
                    route.grpc_method
                );
            }
        }
    }

    /// The identifiers listed in the array constant `array` of this file's source.
    fn listed_in(file: &syn::File, array: &str) -> std::collections::BTreeSet<String> {
        let item = file
            .items
            .iter()
            .find_map(|item| match item {
                syn::Item::Const(c) if c.ident == array => Some(c),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{array} is declared"));
        let syn::Expr::Array(elements) = &*item.expr else {
            panic!("{array} is an array")
        };
        elements
            .elems
            .iter()
            .filter_map(|e| match e {
                syn::Expr::Path(p) => p.path.get_ident().map(|i| i.to_string()),
                _ => None,
            })
            .collect()
    }

    /// The route constants (`GatedRoute` / `OpenRoute`) this file declares.
    fn declared_routes(file: &syn::File) -> std::collections::BTreeSet<String> {
        file.items
            .iter()
            .filter_map(|item| match item {
                syn::Item::Const(c) => match &*c.ty {
                    syn::Type::Path(t)
                        if t.path.is_ident("GatedRoute") || t.path.is_ident("OpenRoute") =>
                    {
                        Some(c.ident.to_string())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_application_service_scan_enters_macro_bodies() {
        use syn::visit::Visit;
        let file = syn::parse_str::<syn::File>(
            "fn f() { mount!(app.route(policy_gate::DEPLOY.path, h), ApplicationServiceImpl::new()); }",
        )
        .unwrap();
        let mut names = NamesIdent {
            needles: &["ApplicationServiceImpl"],
            found: false,
        };
        names.visit_file(&file);
        assert!(names.found);
    }

    #[test]
    fn every_registered_route_path_is_declared_in_the_gated_or_open_table() {
        let gate = parse_source("node/src/http_routes/policy_gate.rs");
        let declared = declared_routes(&gate);
        let mut tabled = listed_in(&gate, "GATED_ROUTES");
        tabled.extend(listed_in(&gate, "OPEN_ROUTES"));
        assert_eq!(
            declared, tabled,
            "a route constant is missing from GATED_ROUTES/OPEN_ROUTES"
        );

        let mut scan = RouteScan::default();
        for file in rust_files_under(&crates_dir().join("node/src")) {
            scan.extend(RouteScan::of_path(&file));
        }
        assert!(
            scan.unreadable_macros.is_empty(),
            "a macro registers a route the scan cannot read: {:?}",
            scan.unreadable_macros
        );
        let unnamed: Vec<_> = scan
            .routes()
            .filter(|route| !matches!(route.path, Some(RoutePath::Const(_))))
            .map(|route| &route.path)
            .collect();
        assert!(
            unnamed.is_empty(),
            "node routes must use a table constant as path: {unnamed:?}"
        );
        let used: std::collections::BTreeSet<String> = scan
            .routes()
            .filter_map(|route| match &route.path {
                Some(RoutePath::Const(name)) => Some(name.clone()),
                Some(RoutePath::Literal(_) | RoutePath::Dynamic(_)) | None => None,
            })
            .collect();
        assert!(!used.is_empty(), "the scan found no registered route");
        let unknown: Vec<_> = used.difference(&tabled).collect();
        assert!(
            unknown.is_empty(),
            "routes registered without a table row: {unknown:?}"
        );
    }

    // The dashboard handlers run in process, so only this table gives their routes the rpc's
    // policy: it must list every `DashboardService` rpc stricter than `Member`.
    #[test]
    fn the_dashboard_gates_cover_every_dashboard_rpc_stricter_than_member() {
        let stricter: std::collections::BTreeSet<String> = crate::grpc_auth::classified_paths()
            .filter(|p| p.starts_with("/plexspaces.dashboard.v1.DashboardService/"))
            .filter(|p| policy_for(p).unwrap().user != UserAccess::Member)
            .map(str::to_string)
            .collect();
        let gated: std::collections::BTreeSet<String> = DASHBOARD_GATES
            .iter()
            .map(|g| g.grpc_method.to_string())
            .collect();
        assert_eq!(gated, stricter);
    }

    #[cfg(feature = "dashboard")]
    #[test]
    fn every_dashboard_gate_names_a_registered_dashboard_route() {
        for gate in &DASHBOARD_GATES {
            assert!(
                plexspaces_dashboard::DASHBOARD_HTTP_ROUTES
                    .iter()
                    .any(|route| route.path == gate.path),
                "{}",
                gate.path
            );
        }
    }

    #[tokio::test]
    async fn a_gated_dashboard_path_refuses_a_member_and_other_paths_pass() {
        use tower::ServiceExt as _;
        let router = axum::Router::new()
            .route("/api/v1/dashboard/service-links", axum::routing::get(|| async { "ok" }))
            .route("/api/v1/dashboard/summary", axum::routing::get(|| async { "ok" }));
        let gated = gate(
            router,
            AccessPolicies::default(),
            false,
            true,
            Scope::Paths(&DASHBOARD_GATES),
        );
        let status = |path: &'static str, admin: bool| {
            let gated = gated.clone();
            async move {
                let mut request = axum::http::Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap();
                request.extensions_mut().insert(claims(admin));
                gated.oneshot(request).await.unwrap().status()
            }
        };
        assert_eq!(status("/api/v1/dashboard/service-links", false).await, StatusCode::FORBIDDEN);
        assert_eq!(status("/api/v1/dashboard/service-links", true).await, StatusCode::OK);
        assert_eq!(status("/api/v1/dashboard/summary", false).await, StatusCode::OK);
    }
}
