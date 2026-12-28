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

//! HTTP Gateway Module
//!
//! Provides HTTP gateway functionality for PlexSpaces node, including:
//! - Actor ask/tell handling via HTTP (REST-like API)
//! - WASM application deployment via HTTP multipart
//! - Dashboard routes (if enabled)
//! - JWT authentication middleware
//!
//! ## Design
//! This module extracts HTTP gateway setup from `Node::start()` into reusable
//! components. It defines shared types, helpers, and middleware that can be
//! used to build the HTTP gateway router.

use plexspaces_grpc_middleware::JwtClaimsExt as _;
use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::Query,
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{Json, Response},
};
use serde_json::Value;

use plexspaces_actor::{AuthLayerApplied, RequestContextExt};
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::dashboard_service::DashboardServiceImpl;

use crate::http_jwt::JwtClaims;
use crate::http_routes::policy_gate;
use plexspaces_common::{AuthDecision, CountedAuthFailure, RouteAccess, RouteDecl};
use plexspaces_grpc_middleware::jwt::{forward_identity, RejectionKind};

/// Maximum body size for HTTP requests (100MB for WASM uploads)
pub const MAX_BODY_SIZE: usize = 100 * 1024 * 1024;

/// Maximum WASM file size (100MB)
pub const MAX_WASM_FILE_SIZE: usize = 100 * 1024 * 1024;

/// Largest `Authorization` header (or session cookie token) any authenticated surface, HTTP or
/// gRPC, accepts. Real tokens are a few hundred bytes.
pub(crate) const MAX_AUTHORIZATION_BYTES: usize = 8 * 1024;

/// HTTP Gateway state type
///
/// ## Components
/// - `ActorServiceImpl`: For actor ask/tell handling
/// - `bool`: auth_disabled flag
/// - `Option<Arc<JwtKeyPair>>`: JWT key pair for signing/verification (None if not configured)
/// - `Arc<dyn ServiceLocator>`: Service locator for config access
/// - `Option<DashboardServiceImpl>`: Dashboard service (if enabled)
pub type HttpGatewayState = (
    Arc<ActorServiceImpl>,
    bool,                                                // auth_disabled
    Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>, // jwt_key_pair
    Arc<dyn plexspaces_actor::ServiceLocator>,
    Option<Arc<DashboardServiceImpl>>,
    Option<Arc<dyn plexspaces_services::user_service::ApiTokenRepository>>, // token revocation
);

/// Resolve the tenant of an HTTP request from the claims the auth middleware verified, with the
/// `x-tenant-id` header for local testing when auth is disabled.
///
/// - Claims present: their `tenant_id`.
/// - Auth disabled: the `x-tenant-id` header (empty when absent, anonymous).
/// - Auth enabled and no claims: an error.
///
/// Decision: with auth on and no claims the middleware was bypassed, so the request fails closed
/// (401, or 503 when no JWT key is configured) like deploy and `/ws`. It does not validate the
/// raw `Authorization` header itself, which carries no revocation check. Rejected alternative:
/// re-validating the header here, which would need the revocation repository too.
///
/// ## Errors
/// 503 when auth is on without a key, 401 when auth is on without verified claims.
pub fn effective_tenant_id_from_jwt_or_headers(
    jwt: &Option<axum::extract::Extension<JwtClaims>>,
    auth_disabled: bool,
    jwt_key_pair: Option<&plexspaces_grpc_middleware::JwtKeyPair>,
    headers: &HeaderMap,
) -> Result<String, (StatusCode, Json<Value>)> {
    if let Some(ext) = jwt {
        return Ok(ext.tenant_id.clone());
    }
    if auth_disabled {
        return Ok(headers
            .get(plexspaces_common::TENANT_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string());
    }
    let (status, message) = if jwt_key_pair.is_none() {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "Auth enabled but JWT key not configured",
        )
    } else {
        (StatusCode::UNAUTHORIZED, "Valid JWT required")
    };
    Err((status, Json(serde_json::json!({ "error": message }))))
}

/// The verified identity headers to forward for `claims` (see [`scoped_grpc_request`]); empty
/// when there are no claims, i.e. without authentication.
pub(crate) fn identity_of(claims: Option<&JwtClaims>) -> HeaderMap {
    claims.map(JwtClaims::identity_headers).unwrap_or_default()
}

const APP_CONTENT: RouteAccess = RouteAccess::Public {
    reason: "application content; per-application auth is not built",
};

const fn node_public_route(
    method: Method,
    path: &'static str,
    reason: &'static str,
    handler: &'static str,
    source: &'static str,
) -> RouteDecl {
    RouteDecl {
        method,
        path,
        access: RouteAccess::Public { reason },
        handler,
        source,
    }
}

/// The public routes this crate registers. The other routes of the node are not declared yet:
/// they are listed in `http_routes::policy_gate` and every one not listed here needs a token.
/// The dashboard crate declares its own routes in `DASHBOARD_HTTP_ROUTES`.
///
/// Decision: a route is public by a row (method, registered pattern, reason), matched exactly
/// and never by prefix, so a route or method added later is protected until declared
/// (docs/security.md, "Route tables" and "HTTP gateway").
pub(crate) static NODE_PUBLIC_ROUTES: [RouteDecl; 7] = [
    node_public_route(
        Method::GET,
        policy_gate::JWKS.path,
        "public verification keys",
        "jwks_endpoint",
        "node/src/http_routes/auth_routes.rs",
    ),
    node_public_route(
        Method::POST,
        policy_gate::AUTH_LOGOUT.path,
        "clears the session cookie",
        "logout",
        "node/src/http_routes/auth_routes.rs",
    ),
    node_public_route(
        Method::GET,
        policy_gate::OIDC_LOGIN.path,
        "starts the sign-in",
        "oidc_login",
        "node/src/http_routes/auth_routes.rs",
    ),
    node_public_route(
        Method::GET,
        policy_gate::OIDC_CALLBACK.path,
        "completes the sign-in",
        "oidc_callback",
        "node/src/http_routes/auth_routes.rs",
    ),
    RouteDecl {
        method: Method::GET,
        path: policy_gate::APPS_REDIRECT.path,
        access: APP_CONTENT,
        handler: "redirect_to_slash",
        source: "node/src/http_routes/mod.rs",
    },
    RouteDecl {
        method: Method::GET,
        path: policy_gate::APPS_INDEX.path,
        access: APP_CONTENT,
        handler: "serve_index",
        source: "node/src/http_routes/mod.rs",
    },
    RouteDecl {
        method: Method::GET,
        path: policy_gate::APPS_FILE.path,
        access: APP_CONTENT,
        handler: "serve_static",
        source: "node/src/http_routes/mod.rs",
    },
];

/// Every route that needs no credentials: the node's own and the dashboard's. Everything else
/// registered with the router is authenticated (default deny), whatever its path.
pub(crate) fn public_routes() -> impl Iterator<Item = &'static RouteDecl> {
    let routes = NODE_PUBLIC_ROUTES.iter();
    #[cfg(feature = "dashboard")]
    let routes = routes.chain(plexspaces_dashboard::DASHBOARD_HTTP_ROUTES.iter());
    routes.filter(|route| !route.requires_token())
}

/// Whether `method` on `pattern` is public. A `HEAD` request is the `GET` of the same route.
fn is_public_route(method: &Method, pattern: &str) -> bool {
    public_routes().any(|route| route.is_public_for(method, pattern))
}

/// Logs each public route with its reason; the gateway calls this once when it is assembled.
pub(crate) fn log_public_routes() {
    for route in public_routes() {
        if let RouteAccess::Public { reason } = route.access {
            tracing::info!(
                method = %route.method,
                pattern = route.path,
                reason = reason,
                "HTTP route is public (no credentials required)"
            );
        }
    }
}

/// JWT auth middleware for HTTP gateway
///
/// When auth is enabled, validates Bearer token from Authorization header
/// and sets `Extension(JwtClaims)` for downstream handlers.
///
/// ## Behavior
/// - Skips validation for the `Public` rows of the route tables (`public_routes`, matched by
///   registered pattern)
/// - Lets a URL no route matches fall through to the router's 404
/// - Skips validation when auth_disabled is true
/// - Returns 503 if no JWT key is configured
/// - Returns 401 if token validation fails
/// - Sets JwtClaims extension on success
pub async fn http_auth_middleware(
    axum::extract::State((_svc, auth_disabled, jwt_key_pair, _sl, _ds, token_repo)): axum::extract::State<
        HttpGatewayState,
    >,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();

    // A URL no route matches has no pattern: the router's own 404 answers it, so an unknown path
    // never tells a caller whether a credential would have been accepted.
    let Some(pattern) = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|matched| matched.as_str().to_string())
    else {
        AuthDecision::report(req.extensions(), false);
        // Authentication does not run here, so no identity header is trusted.
        if auth_disabled {
            crate::grpc_auth::strip_privileged_headers(req.headers_mut());
        } else {
            crate::grpc_auth::strip_identity_headers(req.headers_mut());
        }
        return next.run(req).await;
    };

    // Default deny: only the `Public` rows of the route tables skip authentication. The dashboard
    // pages are static HTML; their data calls under /api/ carry the session cookie.
    if is_public_route(req.method(), &pattern) {
        AuthDecision::report(req.extensions(), false);
        // No verification stamps the identity headers on a public route, so none is trusted.
        crate::grpc_auth::strip_identity_headers(req.headers_mut());
        return next.run(req).await;
    }

    if auth_disabled {
        AuthDecision::report(req.extensions(), false);
        crate::grpc_auth::strip_privileged_headers(req.headers_mut());
        return next.run(req).await;
    }

    let is_ws_upgrade = path == crate::http_routes::ws_routes::WS_UPGRADE_PATH;

    let verified = if is_ws_upgrade {
        // Decision: verified here like every route; `?token=` is accepted (browsers set no
        // WebSocket headers) but a cookie is not (cross-site hijack). Rejected: the handler
        // validating the token itself. docs/security.md, "Thin node registration".
        let headers = ws_upgrade_headers(req.headers(), req.uri());
        authenticate_claims(
            &headers,
            &path,
            &jwt_key_pair,
            &token_repo,
            Credentials::BearerOnly,
        )
        .await
        .and_then(claims_with_claimable_tenant)
        .map_err(auth_failure_response)
    } else {
        verify_request_claims(req.headers(), &path, &jwt_key_pair, &token_repo).await
    };
    // The limiter's open-request slot is released here, not when the response ends.
    AuthDecision::report(
        req.extensions(),
        verified
            .as_ref()
            .err()
            .is_some_and(|response| response.extensions().get::<CountedAuthFailure>().is_some()),
    );
    match verified {
        Ok(claims) => {
            if let Err(response) = check_request_namespaces(&claims, &path, req.headers()) {
                return response;
            }
            // The call-kind marker is not an identity header, so a client's value goes too.
            crate::grpc_auth::strip_identity_headers(req.headers_mut());
            claims.stamp_identity_headers(req.headers_mut());
            req.extensions_mut().insert(claims);
            next.run(req).await
        }
        Err(response) => response,
    }
}

/// Refuses (403) a request that names a namespace the verified token does not reach, in its
/// `x-namespace` header or in the `/api/v1/actors/{namespace}/{type}` path.
///
/// Decision: tier 1 of the namespace check, run by the auth layers before any handler, from the
/// token and the name alone so a refusal never tells a missing resource from an existing one.
/// Rejected: per-handler checks only (a forgotten route is open). Non-text headers and
/// percent-encoded names are refused; the services check body names. docs/security.md.
pub(crate) fn check_request_namespaces(
    claims: &JwtClaims,
    path: &str,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let header_denied = headers
        .get_all(plexspaces_common::NAMESPACE_HEADER)
        .iter()
        .any(|value| {
            value
                .to_str()
                .map_or(true, |ns| !claims.reaches_named_namespace(ns))
        });
    // A path that does not parse may still match a route (`/b/ask` is type `ask` of `b`), so
    // it is judged by its first segment rather than skipped.
    let path_denied = path.strip_prefix(ACTOR_PATH_PREFIX).is_some_and(|rest| {
        let namespace = match parse_actor_path(path) {
            Ok(target) => target.namespace,
            Err(_) => rest.split('/').next().unwrap_or_default().to_string(),
        };
        !claims.reaches_named_namespace(&namespace)
    });
    if !(header_denied || path_denied) {
        return Ok(());
    }
    metrics::counter!("plexspaces_http_namespace_denials_total").increment(1);
    tracing::debug!(path = %path, "Auth: namespace refused (403)");
    let message = plexspaces_common::RequestContextError::NamespaceNotAllowed.to_string();
    Err(json_error(
        StatusCode::FORBIDDEN,
        serde_json::json!({ "code": 403, "message": message }),
    ))
}

/// Where a caller may present its token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Credentials {
    /// `Authorization: Bearer`, falling back to the `plexspaces_token` session cookie (browsers).
    BearerOrCookie,
    /// `Authorization: Bearer` only (gRPC: a cookie must not authenticate an RPC).
    BearerOnly,
}

/// Why a caller's credentials were not accepted, with the HTTP status that describes it.
///
/// Shared by the HTTP surfaces (rendered as a JSON error) and the gRPC layer (rendered as a
/// gRPC status), so both reject the same requests for the same reasons.
#[derive(Debug)]
pub(crate) struct AuthFailure {
    /// 503 when auth is enabled but no JWT key is configured or revocation cannot be checked,
    /// 401 for any bad credential.
    pub status: StatusCode,
    /// Safe to return to the caller; never contains the token.
    pub message: String,
    /// Whether the failure counts toward the failed-auth limiter: a bad-signature, bad-format
    /// or revoked token. Expired, missing and unavailable are not guesses.
    pub counts_against_limiter: bool,
}

/// The configured JWT key, or a 503: with auth enabled and no key the server cannot verify
/// anyone, which is not the caller's fault.
fn require_key_pair<'a>(
    jwt_key_pair: &'a Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
    path: &str,
) -> Result<&'a Arc<plexspaces_grpc_middleware::JwtKeyPair>, AuthFailure> {
    jwt_key_pair.as_ref().ok_or_else(|| {
        tracing::warn!(path = %path, "Auth: JWT key not configured (returning 503)");
        AuthFailure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "Auth enabled but JWT key not configured. Set PLEXSPACES_JWT_PRIVATE_KEY_FILE. For local testing, set PLEXSPACES_DISABLE_AUTH=1.".to_string(),
            counts_against_limiter: false,
        }
    })
}

/// The credential to validate as an `Authorization` value, whether the request carried a
/// `Bearer` header, and whether the credential came from the cookie. With
/// [`Credentials::BearerOrCookie`] a missing or non-bearer header falls back to the
/// `plexspaces_token` session cookie.
fn bearer_or_cookie_credential(
    headers: &HeaderMap,
    credentials: Credentials,
) -> (Option<String>, bool, bool) {
    let auth_header = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let has_bearer = auth_header
        .as_ref()
        .map(|h| h.starts_with("Bearer "))
        .unwrap_or(false);

    if credentials != Credentials::BearerOrCookie || (auth_header.is_some() && has_bearer) {
        return (auth_header, has_bearer, false);
    }
    let from_cookie = headers
        .get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(';'))
        .find_map(|c| {
            let c = c.trim();
            c.strip_prefix("plexspaces_token=")
                .map(|token| format!("Bearer {}", token))
        });
    let used_cookie = from_cookie.is_some();
    (from_cookie.or(auth_header), has_bearer, used_cookie)
}

/// Validate the caller's Bearer token (falling back to the `plexspaces_token` session cookie)
/// against `jwt_key_pair` and reject revoked API tokens.
///
/// ## Errors
/// [`AuthFailure`]: 503 when no JWT key is configured or when an API token's revocation status
/// cannot be determined (no repository, lookup error), 401 when the token is missing, invalid,
/// expired, revoked or has no tenant claim.
pub(crate) async fn authenticate_claims(
    headers: &HeaderMap,
    path: &str,
    jwt_key_pair: &Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
    token_repo: &Option<Arc<dyn plexspaces_services::user_service::ApiTokenRepository>>,
    credentials: Credentials,
) -> Result<JwtClaims, AuthFailure> {
    let kp = require_key_pair(jwt_key_pair, path)?;
    let (auth_header, has_bearer, from_cookie) = bearer_or_cookie_credential(headers, credentials);
    // Decision: a failure of the session cookie is never counted. A browser resends it on its
    // own, and it goes stale when the signing key rotates; it is not a guess. Rejected: counting
    // it (a rotation would lock out every browser behind one NAT). docs/security.md,
    // "Failed-auth limiter".
    let counts = |failure: bool| failure && !from_cookie;

    // Bound the work an unauthenticated caller can make us do (signature parsing, base64) with
    // an oversized credential. The token may also come from the cookie, so check what was
    // finally chosen rather than the Authorization header alone.
    if auth_header
        .as_ref()
        .is_some_and(|h| h.len() > MAX_AUTHORIZATION_BYTES)
    {
        metrics::counter!("plexspaces_auth_token_rejections_total").increment(1);
        return Err(AuthFailure {
            status: StatusCode::UNAUTHORIZED,
            message: "authorization header too large".to_string(),
            counts_against_limiter: false,
        });
    }

    match crate::http_jwt::validate_bearer_token_with_keypair(kp, auth_header.as_deref()) {
        Ok(claims) => {
            if let Some(jti) = &claims.jti {
                reject_if_revoked(jti, token_repo, path)
                    .await
                    .map_err(|mut failure| {
                        failure.counts_against_limiter = counts(failure.counts_against_limiter);
                        failure
                    })?;
            }
            Ok(claims)
        }
        Err(e) => {
            // What came in is a bearer header or a cookie; only that a credential was sent is logged.
            let credential_sent = auth_header.as_ref().map_or(false, |h| h.len() > 7);
            // Debug level: an unauthenticated caller controls how often this happens.
            metrics::counter!("plexspaces_auth_token_rejections_total").increment(1);
            tracing::debug!(
                path = %path,
                has_bearer = %has_bearer,
                credential_sent = %credential_sent,
                error = %e,
                "Auth: JWT validation failed (401)"
            );
            Err(AuthFailure {
                status: StatusCode::UNAUTHORIZED,
                message: e.to_string(),
                counts_against_limiter: counts(e.kind() == RejectionKind::BadToken),
            })
        }
    }
}

/// Checks the revocation status of an API token (`jti`), failing closed.
///
/// A token that cannot be proved unrevoked is refused: with no revocation repository (the user
/// database was unreachable at startup) or when the lookup fails, the answer is 503, never
/// acceptance. Accepting on error would let a revoked token work for as long as the database is down.
///
/// An unrevoked token also has its use recorded (`last_used_at`), best effort: a failure is
/// logged and never fails the request.
async fn reject_if_revoked(
    jti: &str,
    token_repo: &Option<Arc<dyn plexspaces_services::user_service::ApiTokenRepository>>,
    path: &str,
) -> Result<(), AuthFailure> {
    let unavailable = |cause: &'static str| {
        metrics::counter!("plexspaces_auth_revocation_unavailable_total", "cause" => cause)
            .increment(1);
        AuthFailure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "Token revocation status is unavailable; try again later".to_string(),
            counts_against_limiter: false,
        }
    };
    let Some(repo) = token_repo else {
        tracing::error!(path = %path, "Auth: API token presented but no revocation repository is available (503)");
        return Err(unavailable("no_repository"));
    };
    match repo.is_revoked(jti).await {
        Ok(false) => {
            // Best effort: "last used" is informational and must never fail a valid request.
            if let Err(e) = repo.record_use(jti).await {
                tracing::warn!(token_id = %jti, error = %e, "auth.api_token.record_use_failed");
            }
            Ok(())
        }
        Ok(true) => Err(AuthFailure {
            status: StatusCode::UNAUTHORIZED,
            message: "Token has been revoked".to_string(),
            counts_against_limiter: true,
        }),
        Err(e) => {
            tracing::error!(path = %path, error = %e, "Auth: revocation lookup failed (503)");
            Err(unavailable("lookup_failed"))
        }
    }
}

/// Verify the caller's credentials for an authenticated HTTP route (see
/// [`authenticate_claims`]). Shared by [`http_auth_middleware`] and the blob REST server so
/// that every HTTP surface derives the tenant from the same verified claims.
///
/// ## Errors
/// The ready-to-send JSON response for an [`AuthFailure`].
pub(crate) async fn verify_request_claims(
    headers: &HeaderMap,
    path: &str,
    jwt_key_pair: &Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
    token_repo: &Option<Arc<dyn plexspaces_services::user_service::ApiTokenRepository>>,
) -> Result<JwtClaims, Response> {
    authenticate_claims(
        headers,
        path,
        jwt_key_pair,
        token_repo,
        Credentials::BearerOrCookie,
    )
    .await
    .and_then(claims_with_claimable_tenant)
    .map_err(auth_failure_response)
}

/// Refuses (401) verified claims whose tenant is a name the platform reserves or that is not a
/// valid tenant name, exactly as the gRPC auth layer does (`validate_tenant_name`).
///
/// Decision: the HTTP surfaces check the claimed tenant with the same rule as gRPC, so a token
/// naming a reserved tenant (such as the internal publication tenant) works on neither door.
/// The gRPC layer keeps its own call because it maps the failure to `InvalidArgument`. Rejected
/// alternative: checking inside `authenticate_claims` (it would change the gRPC status).
pub(crate) fn claims_with_claimable_tenant(claims: JwtClaims) -> Result<JwtClaims, AuthFailure> {
    plexspaces_common::validate_tenant_name(&claims.tenant_id, true).map_err(|e| AuthFailure {
        status: StatusCode::UNAUTHORIZED,
        message: format!("token tenant: {e}"),
        counts_against_limiter: false,
    })?;
    Ok(claims)
}

/// The ready-to-send JSON response for an [`AuthFailure`].
fn auth_failure_response(f: AuthFailure) -> Response {
    let mut response = json_error(
        f.status,
        serde_json::json!({ "code": f.status.as_u16(), "message": f.message }),
    );
    if f.counts_against_limiter {
        response.extensions_mut().insert(CountedAuthFailure);
    }
    response
}

/// The headers to authenticate a WebSocket upgrade with: `headers`, with the `?token=` query
/// parameter (when present) taking over the `Authorization` header. A token that cannot be a
/// header value leaves the headers as they were, so the upgrade is then judged on the header
/// alone and is refused when that carries nothing valid.
fn ws_upgrade_headers(headers: &HeaderMap, uri: &axum::http::Uri) -> HeaderMap {
    let mut effective = headers.clone();
    let token = Query::<HashMap<String, String>>::try_from_uri(uri)
        .ok()
        .and_then(|Query(mut params)| params.remove("token"));
    if let Some(value) =
        token.and_then(|t| axum::http::HeaderValue::try_from(format!("Bearer {t}")).ok())
    {
        effective.insert(axum::http::header::AUTHORIZATION, value);
    }
    effective
}

fn json_error(status: StatusCode, body: Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("static status and header are valid")
}

/// HTTP handler for AskReply and SendMessage actor routes.
///
/// Handles actor ask/tell requests via HTTP, translating to ActorService calls.
///
/// ## URL format
/// ```text
/// POST /api/v1/actors/{namespace}/{instance_name}:{actor_type}/ask
/// ```
/// The `{instance_name}:{actor_type}` segment uses **name-first, type-second** order.
/// For example: `vu0:gen_server` means instance name "vu0", actor type "gen_server".
///
/// This is the canonical PlexSpaces addressing convention:
/// - Regular actors: `vu0:gen_server` — routes directly to the pre-warmed instance.
/// - Virtual actors: `virtual-vu1:gen_server` — triggers on-demand activation if the
///   instance is not already live (requires the type to be registered as a virtual actor).
pub(crate) async fn actor_http_request(
    effective_tenant_id: String,
    method: axum::http::Method,
    target: ActorTarget,
    query: Option<Query<HashMap<String, String>>>,
    body: Option<axum::body::Bytes>,
    headers: HeaderMap,
    auth_enabled: bool,
    actor_service: Arc<ActorServiceImpl>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let path = target.path();
    let ActorTarget {
        namespace,
        actor_type,
        ask: ask_suffix,
    } = target;
    let query_params: HashMap<String, String> = query.map(|q| q.0).unwrap_or_default();
    let method_upper = method.as_str().to_uppercase();
    let is_ask = ask_suffix || method_upper == "GET";

    if method_upper == "DELETE" {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(serde_json::json!({
                "code": 405,
                "message": "DELETE is not supported for actor ask/tell endpoints"
            })),
        ));
    }

    let timeout_duration = query_params
        .get("timeout")
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&secs| secs > 0 && secs <= 3600)
        .map(|secs| prost_types::Duration {
            seconds: secs,
            nanos: 0,
        });

    let call = ActorHttpCall {
        effective_tenant_id,
        namespace,
        actor_type,
        http_method: method.as_str().to_string(),
        payload: body.map(|b| b.to_vec()).unwrap_or_default(),
        headers: request_header_map(&headers),
        identity: headers,
        auth_enabled,
        query_params,
        path,
    };
    if is_ask {
        ask_actor(call, timeout_duration, &actor_service).await
    } else {
        tell_actor(call, &actor_service).await
    }
}

/// The request headers as the actor service receives them. Credentials and identity headers
/// are removed by the service itself (`ActorServiceImpl::build_message_metadata`), the one
/// place every entry path passes through. Values that are not valid UTF-8 are skipped.
fn request_header_map(headers: &HeaderMap) -> HashMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            Some((name.as_str().to_string(), value.to_str().ok()?.to_string()))
        })
        .collect()
}

/// The error body and HTTP status for a failed actor gRPC call, the status taken from the one
/// shared table ([`plexspaces_grpc_middleware::http_status::http_status_of_code`]).
fn actor_call_failure(status: tonic::Status) -> (StatusCode, Json<Value>) {
    let http_status = plexspaces_grpc_middleware::http_status::http_status_of_code(status.code());
    let err_json = serde_json::json!({
        "code": status.code() as u16,
        "message": status.message()
    });
    (http_status, Json(err_json))
}

/// The actor an HTTP request addresses, extracted once from the URL.
pub(crate) struct ActorTarget {
    /// Namespace segment of the URL.
    pub namespace: String,
    /// Actor type (or `name:type`, or canonical id) segment of the URL.
    pub actor_type: String,
    /// Whether the `/ask` suffix is present.
    pub ask: bool,
}

impl ActorTarget {
    /// The target of the segments the router extracted (percent-decoded), `ask` when the route
    /// carries the `/ask` suffix.
    ///
    /// A decoded segment that contains `/` is refused (400): `x%2F%2Ftype::b@n1` would otherwise
    /// reach the actor service as a canonical actor id of another namespace than the one the
    /// path (and the auth middleware, which sees the raw path) names.
    pub fn from_segments(
        namespace: String,
        actor_type: String,
        ask: bool,
    ) -> Result<Self, (StatusCode, Json<Value>)> {
        if namespace.contains('/') || actor_type.contains('/') {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "code": 400,
                    "message": "Actor path segments must not contain '/'"
                })),
            ));
        }
        Ok(Self {
            namespace,
            actor_type,
            ask,
        })
    }

    /// The URL path of this target, as forwarded to the actor in the message.
    fn path(&self) -> String {
        let suffix = if self.ask { "/ask" } else { "" };
        format!(
            "/api/v1/actors/{}/{}{}",
            self.namespace, self.actor_type, suffix
        )
    }
}

/// The path prefix of the actor HTTP routes.
const ACTOR_PATH_PREFIX: &str = "/api/v1/actors/";

/// Splits `/api/v1/actors/{[tenant/]namespace}/{actor_type}[/ask]` (the raw path, as sent) into
/// namespace, actor type and whether the `/ask` suffix is present. A leading tenant segment is
/// accepted but ignored: the tenant comes from the verified identity. Used by the auth
/// middleware for the tier-1 namespace check.
fn parse_actor_path(path: &str) -> Result<ActorTarget, (StatusCode, Json<Value>)> {
    let path_parts: Vec<&str> = path
        .strip_prefix(ACTOR_PATH_PREFIX)
        .unwrap_or("")
        .split('/')
        .collect();

    if path_parts.len() < 2 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "code": 400,
                "message": "Invalid path format. Expected /api/v1/actors/{namespace}/{actor_type}[/ask]"
            })),
        ));
    }

    let ask_suffix = path_parts.last().copied() == Some("ask");
    let core_len = if ask_suffix {
        path_parts.len().saturating_sub(1)
    } else {
        path_parts.len()
    };
    let (namespace, actor_type) = match core_len {
        2 => (path_parts[0], path_parts[1]),
        3 => (path_parts[1], path_parts[2]),
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "code": 400,
                    "message": "Invalid actor path"
                })),
            ))
        }
    };
    Ok(ActorTarget {
        namespace: namespace.to_string(),
        actor_type: actor_type.to_string(),
        ask: ask_suffix,
    })
}

/// One HTTP request to an actor endpoint, ready to be turned into a gRPC request.
struct ActorHttpCall {
    effective_tenant_id: String,
    namespace: String,
    actor_type: String,
    http_method: String,
    payload: Vec<u8>,
    headers: HashMap<String, String>,
    /// The request headers; their stamped identity is forwarded to the actor service.
    identity: HeaderMap,
    /// Whether the node authenticates (what the HTTP auth middleware did for this request).
    auth_enabled: bool,
    query_params: HashMap<String, String>,
    path: String,
}

/// `message` carrying the tenant and, when given, the namespace as gRPC metadata. The one
/// builder of the scope headers for every HTTP-to-gRPC bridge (actors, deploy, nodes, WebSocket).
///
/// Decision: a value that cannot be a header (non-ASCII, control characters) is an
/// `InvalidArgument` error, never an empty or missing header. Reason: the services read a
/// missing or empty `x-tenant-id` as "unscoped", so silently dropping a bad value would widen
/// the request's scope. Rejected alternative: substitute an empty value.
///
/// A valid but empty value is sent as given: an empty tenant is the auth-disabled unscoped
/// case, and an empty namespace is an empty `x-namespace` header, which the services read as
/// "any namespace". It is not skipped, because an absent `x-namespace` header falls back to the
/// request's `namespace` label (`request_context_from_grpc_metadata`) and an empty one does not.
///
/// `identity` holds the verified identity headers of the HTTP caller (the stamped request headers,
/// or `JwtClaims::identity_headers`; empty without authentication). They are forwarded by
/// [`forward_identity`], the one helper both bridges share, because these in-process calls skip
/// the gRPC auth layer: without them the services would see no namespace grant and refuse every
/// namespace. The explicit `tenant_id` then replaces the forwarded tenant.
///
/// The request carries the [`AuthLayerApplied`] marker the gRPC auth layer would have stamped:
/// the HTTP auth middleware has processed the request by the time a bridge runs, and
/// `auth_enabled` says what it did (verified the token, or was switched off). Decision: the
/// bridge states it explicitly instead of the services inferring it from the identity headers
/// (with authentication off a client may send any of them).
///
/// # Errors
/// `InvalidArgument` naming which of the two values is unusable (never the value itself).
pub(crate) fn scoped_grpc_request<T>(
    message: T,
    tenant_id: &str,
    namespace: Option<&str>,
    identity: &HeaderMap,
    auth_enabled: bool,
) -> Result<tonic::Request<T>, tonic::Status> {
    use tonic::metadata::{Ascii, MetadataValue};

    // `MetadataValue::try_from` accepts bytes above 0x7f, which the services then fail to read
    // back as text (and treat as unscoped), so non-ASCII is refused here.
    let header = |what: &str, value: &str| -> Result<MetadataValue<Ascii>, tonic::Status> {
        value
            .is_ascii()
            .then(|| MetadataValue::try_from(value).ok())
            .flatten()
            .ok_or_else(|| {
                tonic::Status::invalid_argument(format!("{what} is not a valid header value"))
            })
    };
    let mut grpc_req = tonic::Request::new(message);
    grpc_req
        .extensions_mut()
        .insert(AuthLayerApplied::new(auth_enabled));
    forward_identity(identity, grpc_req.metadata_mut());
    grpc_req.metadata_mut().insert(
        plexspaces_common::TENANT_HEADER,
        header("tenant", tenant_id)?,
    );
    if let Some(namespace) = namespace {
        grpc_req.metadata_mut().insert(
            plexspaces_common::NAMESPACE_HEADER,
            header("namespace", namespace)?,
        );
    }
    Ok(grpc_req)
}

/// The error body and HTTP status for a failed request-context step: 403 for a namespace the
/// token does not reach, 401 for a missing tenant.
fn context_failure(error: &plexspaces_common::RequestContextError) -> (StatusCode, Json<Value>) {
    let status = plexspaces_actor::request_context_status(
        error,
        plexspaces_actor::FallbackStatus::Unauthenticated,
        "",
    );
    actor_call_failure(status)
}

/// The context of an HTTP caller working in `namespace` of `tenant_id`: built from the verified
/// identity headers exactly as the gRPC services build theirs, then derived for `namespace` with
/// `derive_in_namespace`, so it keeps the caller's grant instead of being unrestricted.
///
/// # Errors
/// 403 when the token does not reach `namespace`, 401 without a usable tenant, 400 for a value
/// that cannot be a header.
fn namespace_context(
    tenant_id: &str,
    namespace: &str,
    identity: &HeaderMap,
    auth_enabled: bool,
) -> Result<plexspaces_actor::RequestContext, (StatusCode, Json<Value>)> {
    let request = scoped_grpc_request((), tenant_id, None, identity, auth_enabled)
        .map_err(actor_call_failure)?;
    plexspaces_actor::request_context_from_grpc_metadata(
        request.metadata(),
        &HashMap::new(),
        auth_enabled,
    )
    .and_then(|ctx| ctx.derive_in_namespace(namespace))
    .map_err(|error| context_failure(&error))
}

/// Request-reply: asks the actor and returns its reply payload (JSON when it parses, else the
/// text, else base64).
async fn ask_actor(
    call: ActorHttpCall,
    timeout: Option<prost_types::Duration>,
    actor_service: &ActorServiceImpl,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    use plexspaces_proto::actor::v1::actor_service_server::ActorService as ActorServiceTrait;
    use plexspaces_proto::actor::v1::AskReplyRequest;

    let grpc_req = scoped_grpc_request(
        AskReplyRequest {
            request_id: ulid::Ulid::new().to_string(),
            namespace: call.namespace.clone(),
            actor_type: call.actor_type,
            actor_name: String::new(),
            http_method: call.http_method,
            payload: call.payload,
            headers: call.headers,
            query_params: call.query_params,
            path: call.path,
            subpath: String::new(),
            sender_id: String::new(),
            message_type: "call".to_string(),
            correlation_id: String::new(),
            reply_to: String::new(),
            message_id: String::new(),
            timeout,
        },
        &call.effective_tenant_id,
        Some(&call.namespace),
        &call.identity,
        call.auth_enabled,
    )
    .map_err(actor_call_failure)?;

    match ActorServiceTrait::ask_reply(actor_service, grpc_req).await {
        Ok(grpc_resp) => {
            let resp_inner = grpc_resp.into_inner();
            use base64::{engine::general_purpose, Engine as _};
            let payload_json = if resp_inner.payload.is_empty() {
                serde_json::Value::Null
            } else {
                match String::from_utf8(resp_inner.payload.clone()) {
                    Ok(s) => serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s)),
                    Err(_) => serde_json::Value::String(
                        general_purpose::STANDARD.encode(&resp_inner.payload),
                    ),
                }
            };

            Ok(Json(serde_json::json!({
                "success": resp_inner.success,
                "payload": payload_json,
                "headers": resp_inner.headers,
                "actor_id": resp_inner.actor_id,
                "error_message": resp_inner.error_message,
            })))
        }
        Err(status) => Err(actor_call_failure(status)),
    }
}

/// Fire-and-forget: casts the message to the actor and returns the delivery receipt.
async fn tell_actor(
    call: ActorHttpCall,
    actor_service: &ActorServiceImpl,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    use plexspaces_proto::actor::v1::actor_service_server::ActorService as ActorServiceTrait;
    use plexspaces_proto::actor::v1::SendMessageRequest;

    let grpc_req = scoped_grpc_request(
        SendMessageRequest {
            request_id: ulid::Ulid::new().to_string(),
            namespace: call.namespace.clone(),
            actor_type: call.actor_type,
            actor_name: String::new(),
            http_method: call.http_method,
            payload: call.payload,
            headers: call.headers,
            query_params: call.query_params,
            path: call.path,
            subpath: String::new(),
            sender_id: String::new(),
            message_type: "cast".to_string(),
            correlation_id: String::new(),
            reply_to: String::new(),
            message_id: String::new(),
        },
        &call.effective_tenant_id,
        Some(&call.namespace),
        &call.identity,
        call.auth_enabled,
    )
    .map_err(actor_call_failure)?;

    match ActorServiceTrait::send_message(actor_service, grpc_req).await {
        Ok(grpc_resp) => {
            let resp_inner = grpc_resp.into_inner();
            Ok(Json(serde_json::json!({
                "success": resp_inner.success,
                "message_id": resp_inner.message_id,
                "actor_id": resp_inner.actor_id,
                "error_message": resp_inner.error_message,
            })))
        }
        Err(status) => Err(actor_call_failure(status)),
    }
}

/// HTTP DELETE handler: stop a virtual actor by canonical or `name:id` address.
///
/// Resolves the client-facing target to a canonical actor ID (running
/// `prime_instance_from_definition` as a side-effect so any subsequent
/// reactivation re-derives `wasm_init_payload` from definition args), then
/// calls `ActorFactory::stop_actor`.
///
/// `identity` holds the stamped identity headers of the request and `auth_enabled` says whether
/// the node authenticates: the stop runs in the caller's context derived for `namespace`
/// (`derive_in_namespace`), so it stays restricted to what the token reaches, and an actor id
/// that names another namespace than the request is refused (403, the same answer for an
/// existing and a missing actor).
pub(crate) async fn stop_actor_http_request(
    effective_tenant_id: String,
    namespace: String,
    actor_target: String,
    identity: &HeaderMap,
    auth_enabled: bool,
    actor_service: Arc<ActorServiceImpl>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let ctx = namespace_context(&effective_tenant_id, &namespace, identity, auth_enabled)?;
    let canonical_id = actor_service
        .canonical_actor_id_from_client_target(&ctx, &actor_target)
        .await
        .unwrap_or_else(|| actor_target.clone());
    let actor_id = plexspaces_actor::ActorId::from_canonical(&canonical_id).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "success": false,
                "error_message": format!("Invalid actor id '{}': {}", actor_target, e)
            })),
        )
    })?;
    if actor_id.namespace() != namespace {
        return Err(context_failure(
            &plexspaces_common::RequestContextError::NamespaceNotAllowed,
        ));
    }
    let factory = actor_service
        .service_locator()
        .get_actor_factory()
        .await
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "success": false,
                    "error_message": "ActorFactory not available"
                })),
            )
        })?;
    factory.stop_actor(&ctx, &actor_id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "error_message": format!("Failed to stop actor: {}", e)
            })),
        )
    })?;
    Ok(Json(serde_json::json!({
        "success": true,
        "actor_id": canonical_id
    })))
}

/// Fakes shared by the authentication tests of the HTTP and gRPC surfaces.
#[cfg(test)]
pub(crate) mod test_support {
    use async_trait::async_trait;
    use plexspaces_common::RequestContext;
    use plexspaces_proto::security::v1::ApiToken;
    use plexspaces_services::user_service::{ApiTokenRepository, ApiTokenRepositoryError};

    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use plexspaces_grpc_middleware::JwtKeyPair;
    use tower::ServiceExt;

    use super::{http_auth_middleware, HttpGatewayState};
    use crate::http_jwt::JwtClaims;

    /// Verified claims of a user of `tenant`.
    pub(crate) fn claims(tenant: &str, is_admin: bool) -> JwtClaims {
        JwtClaims {
            sub: "user-1".to_string(),
            exp: 0,
            iat: 0,
            iss: "test".to_string(),
            aud: vec![],
            tenant_id: tenant.to_string(),
            roles: vec![],
            groups: vec![],
            is_admin,
            ..Default::default()
        }
    }

    /// A fresh ES256 key pair.
    pub(crate) fn test_key() -> Arc<JwtKeyPair> {
        Arc::new(JwtKeyPair::generate_es256().unwrap())
    }

    /// Auth route state over in-memory user, tenant and API token tables, signing with `key`.
    pub(crate) async fn auth_route_state(
        key: &Arc<JwtKeyPair>,
    ) -> crate::http_routes::AuthRouteState {
        use plexspaces_services::user_service::{
            SqlApiTokenRepository, SqlTenantRepository, SqlUserRepository,
        };
        use sqlx::sqlite::SqlitePoolOptions;

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for migration in [
            include_str!("../../../db/migrations/sqlite/016_users.up.sql"),
            include_str!("../../../db/migrations/sqlite/017_tenants.up.sql"),
            include_str!("../../../db/migrations/sqlite/018_api_tokens.up.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        crate::http_routes::AuthRouteState {
            user_repo: Arc::new(SqlUserRepository::new(pool.clone())),
            tenant_repo: Arc::new(SqlTenantRepository::new(pool.clone(), true)),
            token_repo: Arc::new(SqlApiTokenRepository::new(pool)),
            service_locator: Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            oidc: None,
            jwt_key_pair: Some(key.clone()),
        }
    }

    /// The JWT of an API token of `tenant` (user `user-1`, id `token-1`) that reaches every
    /// namespace of its tenant (`"*"`), signed by `key`, valid for 600 seconds.
    pub(crate) fn signed_api_token(key: &JwtKeyPair, tenant: &str, is_admin: bool) -> String {
        signed_api_token_for(key, tenant, is_admin, &["*"])
    }

    /// Like [`signed_api_token`] for a token holding exactly `namespaces` (empty: none).
    pub(crate) fn signed_api_token_for(
        key: &JwtKeyPair,
        tenant: &str,
        is_admin: bool,
        namespaces: &[&str],
    ) -> String {
        key.sign_api_token(
            &ApiToken {
                token_id: "token-1".to_string(),
                user_id: "user-1".to_string(),
                tenant_id: tenant.to_string(),
                is_admin,
                namespaces: namespaces.iter().map(|ns| ns.to_string()).collect(),
                ..Default::default()
            },
            600,
        )
        .unwrap()
    }

    /// The `Authorization` value of an API token of `tenant-a` signed by `key`.
    pub(crate) fn bearer(key: &JwtKeyPair, is_admin: bool) -> String {
        format!("Bearer {}", signed_api_token(key, "tenant-a", is_admin))
    }

    /// The state of the HTTP auth middleware: authentication on with `key`, and a revocation
    /// list that answers every lookup with `revocation`.
    pub(crate) fn gateway_state(
        key: Option<Arc<JwtKeyPair>>,
        revocation: Result<bool, &'static str>,
    ) -> HttpGatewayState {
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let actor_service = Arc::new(plexspaces_services::actor_service::ActorServiceImpl::new(
            locator.clone(),
            "node-1".to_string(),
        ));
        let repository: Arc<dyn ApiTokenRepository> = Arc::new(FixedRevocation(revocation));
        (actor_service, false, key, locator, None, Some(repository))
    }

    /// `router` behind the HTTP auth middleware, as the node assembles it.
    pub(crate) fn behind_auth(router: Router, state: HttpGatewayState) -> Router {
        router.layer(axum::middleware::from_fn_with_state(
            state,
            http_auth_middleware,
        ))
    }

    /// A request with an optional `Authorization` value and an optional content type.
    pub(crate) fn request(
        method: &str,
        uri: &str,
        authorization: Option<&str>,
        content_type: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(value) = authorization {
            builder = builder.header("authorization", value);
        }
        if let Some(value) = content_type {
            builder = builder.header("content-type", value);
        }
        builder.body(Body::empty()).unwrap()
    }

    /// The status `router` answers `request` with.
    pub(crate) async fn status_of(router: Router, request: Request<Body>) -> StatusCode {
        router.oneshot(request).await.unwrap().status()
    }

    /// A revocation list that answers every lookup with a fixed result (`Err`: database down).
    pub(crate) struct FixedRevocation(pub(crate) Result<bool, &'static str>);

    #[async_trait]
    impl ApiTokenRepository for FixedRevocation {
        async fn create(&self, _: &ApiToken) -> Result<ApiToken, ApiTokenRepositoryError> {
            unreachable!("not used by authentication")
        }

        async fn is_revoked(&self, _: &str) -> Result<bool, ApiTokenRepositoryError> {
            self.0
                .map_err(|e| ApiTokenRepositoryError::Database(e.into()))
        }

        async fn record_use(&self, _: &str) -> Result<(), ApiTokenRepositoryError> {
            Ok(())
        }

        async fn revoke(&self, _: &RequestContext, _: &str) -> Result<(), ApiTokenRepositoryError> {
            unreachable!("not used by authentication")
        }

        async fn list_for_user(
            &self,
            _: &str,
            _: i32,
            _: i32,
        ) -> Result<(Vec<ApiToken>, i32), ApiTokenRepositoryError> {
            unreachable!("not used by authentication")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_max_body_size() {
        assert_eq!(MAX_BODY_SIZE, 100 * 1024 * 1024);
    }

    #[test]
    fn test_max_wasm_file_size() {
        assert_eq!(MAX_WASM_FILE_SIZE, 100 * 1024 * 1024);
    }

    /// Tests of the default-deny gateway: a registered route is public only when a `Public` row
    /// of a route table names its method and pattern.
    mod default_deny {
        use super::super::test_support::{bearer, behind_auth, gateway_state, request, test_key};
        use super::super::*;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt;

        async fn ok() -> &'static str {
            "ok"
        }

        async fn status(router: &Router, uri: &str, authorization: Option<&str>) -> StatusCode {
            router
                .clone()
                .oneshot(request("GET", uri, authorization, None))
                .await
                .unwrap()
                .status()
        }

        /// The request path that matches the route `pattern`.
        fn concrete(pattern: &str) -> String {
            pattern
                .replace("/{*filepath}", "/a/b")
                .replace("{app_id}", "app")
                .replace("{node_id}", "n1")
                .replace("{name}", "app")
                .replace("{tenant_id}", "t1")
        }

        #[tokio::test]
        async fn matched_path_is_populated_for_a_layer_applied_after_merge() {
            async fn record(req: axum::extract::Request, next: Next) -> Response {
                let pattern = req
                    .extensions()
                    .get::<axum::extract::MatchedPath>()
                    .map(|matched| matched.as_str().to_string())
                    .unwrap_or_default();
                let mut response = next.run(req).await;
                response
                    .headers_mut()
                    .insert("x-pattern", pattern.parse().unwrap());
                response
            }
            let first = Router::new().route("/a/{id}", get(ok));
            let second = Router::new().route("/b/{*rest}", get(ok));
            let router = first.merge(second).layer(axum::middleware::from_fn(record));

            let pattern = |uri: &'static str| {
                let router = router.clone();
                async move {
                    let response = router
                        .oneshot(request("GET", uri, None, None))
                        .await
                        .unwrap();
                    let seen = response.headers()["x-pattern"]
                        .to_str()
                        .unwrap()
                        .to_string();
                    (response.status(), seen)
                }
            };
            assert_eq!(
                pattern("/a/1").await,
                (StatusCode::OK, "/a/{id}".to_string())
            );
            assert_eq!(
                pattern("/b/x/y").await,
                (StatusCode::OK, "/b/{*rest}".to_string())
            );
            // A URL no route matches has no pattern and is the router's own 404.
            assert_eq!(pattern("/c").await, (StatusCode::NOT_FOUND, String::new()));
        }

        #[tokio::test]
        async fn a_route_outside_the_allow_list_needs_a_valid_token_with_auth_on() {
            let key = test_key();
            let router = behind_auth(
                Router::new().route("/internal/probe", get(ok)),
                gateway_state(Some(key.clone()), Ok(false)),
            );

            assert_eq!(
                status(&router, "/internal/probe", None).await,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                status(&router, "/internal/probe", Some("Bearer not-a-token")).await,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                status(&router, "/internal/probe", Some(&bearer(&key, false))).await,
                StatusCode::OK
            );
        }

        #[tokio::test]
        async fn metrics_and_the_websocket_upgrade_need_a_token() {
            let router = behind_auth(
                Router::new()
                    .route("/metrics", get(ok))
                    .route(crate::http_routes::ws_routes::WS_UPGRADE_PATH, get(ok)),
                gateway_state(Some(test_key()), Ok(false)),
            );

            for path in ["/metrics", crate::http_routes::ws_routes::WS_UPGRADE_PATH] {
                assert_eq!(
                    status(&router, path, None).await,
                    StatusCode::UNAUTHORIZED,
                    "{path}"
                );
            }
        }

        #[tokio::test]
        async fn without_authentication_every_route_is_open() {
            let mut state = gateway_state(None, Ok(false));
            state.1 = true;
            let router = behind_auth(Router::new().route("/internal/probe", get(ok)), state);

            assert_eq!(
                status(&router, "/internal/probe", None).await,
                StatusCode::OK
            );
        }

        async fn status_as(router: &Router, method: &str, uri: &str) -> StatusCode {
            router
                .clone()
                .oneshot(request(method, uri, None, None))
                .await
                .unwrap()
                .status()
        }

        #[tokio::test]
        async fn every_allow_listed_route_answers_without_a_token_by_its_method_only() {
            for route in public_routes() {
                let router = behind_auth(
                    Router::new().route(route.path, axum::routing::any(ok)),
                    gateway_state(Some(test_key()), Ok(false)),
                );
                let uri = concrete(route.path);
                let own = status_as(&router, route.method.as_str(), &uri).await;
                assert_eq!(own, StatusCode::OK, "{}", route.path);
                let RouteAccess::Public { reason } = route.access else {
                    unreachable!()
                };
                assert!(!reason.is_empty(), "{} names no reason", route.path);
                // Any other method of the same pattern is authenticated.
                for other in ["GET", "POST", "PUT", "DELETE", "PATCH"] {
                    if other != route.method.as_str() {
                        let status = status_as(&router, other, &uri).await;
                        assert_eq!(status, StatusCode::UNAUTHORIZED, "{other} {}", route.path);
                    }
                }
            }
        }

        #[tokio::test]
        async fn logout_is_public_as_a_post_only() {
            let router = behind_auth(
                Router::new().route("/api/v1/auth/logout", axum::routing::any(ok)),
                gateway_state(Some(test_key()), Ok(false)),
            );

            assert_eq!(
                status_as(&router, "POST", "/api/v1/auth/logout").await,
                StatusCode::OK
            );
            let get = status_as(&router, "GET", "/api/v1/auth/logout").await;
            assert_eq!(get, StatusCode::UNAUTHORIZED);
        }

        // `/dashboard` is a public route only when the dashboard is built.
        #[cfg(feature = "dashboard")]
        #[tokio::test]
        async fn a_head_request_is_public_where_the_get_is() {
            let router = behind_auth(
                Router::new().route("/dashboard", get(ok)),
                gateway_state(Some(test_key()), Ok(false)),
            );

            assert_eq!(
                status_as(&router, "HEAD", "/dashboard").await,
                StatusCode::OK
            );
        }

        #[cfg(feature = "dashboard")]
        #[tokio::test]
        async fn a_public_route_never_sees_client_supplied_identity_headers() {
            use plexspaces_grpc_middleware::jwt::IDENTITY_HEADERS;
            async fn echo(headers: HeaderMap) -> String {
                IDENTITY_HEADERS
                    .iter()
                    .chain([&plexspaces_actor::NODE_CALL_KIND_HEADER])
                    .filter(|name| headers.contains_key(**name))
                    .map(|name| name.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            }
            let router = behind_auth(
                Router::new().route("/dashboard", get(echo)),
                gateway_state(Some(test_key()), Ok(false)),
            );
            let mut forged = request("GET", "/dashboard", None, None);
            let forgeable = IDENTITY_HEADERS
                .iter()
                .chain([&plexspaces_actor::NODE_CALL_KIND_HEADER]);
            for name in forgeable {
                forged
                    .headers_mut()
                    .insert(*name, "forged".parse().unwrap());
            }
            forged
                .headers_mut()
                .insert("x-namespace", "kept".parse().unwrap());

            let response = router.oneshot(forged).await.unwrap();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();

            assert_eq!(
                body.as_ref(),
                b"",
                "the forged identity headers reached the handler"
            );
        }

        #[tokio::test]
        async fn an_authenticated_route_never_sees_a_client_supplied_call_kind() {
            async fn call_kind(headers: HeaderMap) -> String {
                let kind = headers.get(plexspaces_actor::NODE_CALL_KIND_HEADER);
                kind.map(|value| value.to_str().unwrap().to_string())
                    .unwrap_or_default()
            }
            let key = test_key();
            let router = behind_auth(
                Router::new().route("/api/v1/probe", get(call_kind)),
                gateway_state(Some(key.clone()), Ok(false)),
            );
            let mut forged = request("GET", "/api/v1/probe", Some(&bearer(&key, false)), None);
            forged.headers_mut().insert(
                plexspaces_actor::NODE_CALL_KIND_HEADER,
                "internal".parse().unwrap(),
            );

            let response = router.oneshot(forged).await.unwrap();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();

            assert_eq!(
                body.as_ref(),
                b"",
                "the forged call kind reached the handler"
            );
        }

        #[tokio::test]
        async fn routes_that_only_look_like_allow_listed_ones_are_protected() {
            let probes = [
                "/dashboard-admin",
                "/dashboards/x",
                "/apps",
                "/api/v1/auth/logout/all",
                "/api/v1/dashboard/summary",
                "/health",
                "/ready",
                "/favicon.ico",
            ];
            let mut routes = Router::new();
            for probe in probes {
                routes = routes.route(probe, get(ok));
            }
            let router = behind_auth(routes, gateway_state(Some(test_key()), Ok(false)));

            for probe in probes {
                assert_eq!(
                    status(&router, probe, None).await,
                    StatusCode::UNAUTHORIZED,
                    "{probe}"
                );
            }
        }

        #[tokio::test]
        async fn an_unmatched_url_is_a_404_whatever_the_credentials() {
            let key = test_key();
            let router = behind_auth(
                Router::new().route("/internal/probe", get(ok)),
                gateway_state(Some(key.clone()), Ok(false)),
            );

            for authorization in [None, Some("Bearer not-a-token")] {
                assert_eq!(
                    status(&router, "/api/v1/nothing-here", authorization).await,
                    StatusCode::NOT_FOUND
                );
            }
        }

        async fn headers_reaching(router: Router, uri: &str) -> String {
            use plexspaces_grpc_middleware::jwt::IDENTITY_HEADERS;
            let mut forged = request("GET", uri, None, None);
            for name in IDENTITY_HEADERS
                .iter()
                .chain([&plexspaces_actor::NODE_CALL_KIND_HEADER])
            {
                forged
                    .headers_mut()
                    .insert(*name, "forged".parse().unwrap());
            }
            let response = router.oneshot(forged).await.unwrap();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(body.to_vec()).unwrap()
        }

        async fn echo_identity(headers: HeaderMap) -> String {
            use plexspaces_grpc_middleware::jwt::IDENTITY_HEADERS;
            let mut seen: Vec<&str> = IDENTITY_HEADERS
                .iter()
                .chain([&plexspaces_actor::NODE_CALL_KIND_HEADER])
                .filter(|name| headers.contains_key(**name))
                .copied()
                .collect();
            seen.sort_unstable();
            seen.join(",")
        }

        #[tokio::test]
        async fn without_authentication_only_the_tenant_and_user_headers_reach_a_route() {
            let mut state = gateway_state(None, Ok(false));
            state.1 = true;
            let router = behind_auth(
                Router::new().route("/api/v1/probe", get(echo_identity)),
                state,
            );

            assert_eq!(
                headers_reaching(router, "/api/v1/probe").await,
                "x-tenant-id,x-user-id"
            );
        }

        #[tokio::test]
        async fn an_unmatched_url_reaches_a_fallback_without_identity_headers() {
            for auth_off in [false, true] {
                let mut state = gateway_state(Some(test_key()), Ok(false));
                state.1 = auth_off;
                let router = behind_auth(Router::new().fallback(echo_identity), state);

                let seen = headers_reaching(router, "/nothing-here").await;

                let expected = if auth_off {
                    "x-tenant-id,x-user-id"
                } else {
                    ""
                };
                assert_eq!(seen, expected, "auth off: {auth_off}");
            }
        }
    }

    #[test]
    fn test_effective_tenant_id_from_header_when_auth_disabled() {
        let mut headers = HeaderMap::new();
        headers.insert("x-tenant-id", "test-tenant".parse().unwrap());

        let result = effective_tenant_id_from_jwt_or_headers(&None, true, None, &headers);
        assert_eq!(result.unwrap(), "test-tenant");
    }

    #[test]
    fn test_effective_tenant_id_empty_when_auth_disabled() {
        let headers = HeaderMap::new();
        let result = effective_tenant_id_from_jwt_or_headers(&None, true, None, &headers);
        assert_eq!(result.unwrap(), "");
    }

    #[test]
    fn test_effective_tenant_id_ignores_header_when_auth_enabled() {
        let mut headers = HeaderMap::new();
        headers.insert("x-tenant-id", "test-tenant".parse().unwrap());

        let kp = plexspaces_grpc_middleware::JwtKeyPair::generate_es256().unwrap();
        let (status, _) =
            effective_tenant_id_from_jwt_or_headers(&None, false, Some(&kp), &headers).unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_valid_bearer_header_without_verified_claims_is_not_accepted() {
        let kp = plexspaces_grpc_middleware::JwtKeyPair::generate_es256().unwrap();
        let token = test_support::signed_api_token(&kp, "tenant-a", false);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());

        let (status, _) =
            effective_tenant_id_from_jwt_or_headers(&None, false, Some(&kp), &headers).unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn verified_claims_name_the_tenant_and_a_missing_key_is_unavailable() {
        let claims = Some(axum::extract::Extension(test_support::claims(
            "tenant-a", false,
        )));
        let tenant =
            effective_tenant_id_from_jwt_or_headers(&claims, false, None, &HeaderMap::new());
        assert_eq!(tenant.unwrap(), "tenant-a");

        let (status, _) =
            effective_tenant_id_from_jwt_or_headers(&None, false, None, &HeaderMap::new())
                .unwrap_err();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn an_oversized_credential_is_rejected_before_it_is_parsed() {
        let key = Some(Arc::new(
            plexspaces_grpc_middleware::JwtKeyPair::generate_es256().unwrap(),
        ));
        let huge = "a".repeat(MAX_AUTHORIZATION_BYTES);
        let mut bearer = HeaderMap::new();
        bearer.insert("authorization", format!("Bearer {huge}").parse().unwrap());
        let mut cookie = HeaderMap::new();
        cookie.insert(
            "cookie",
            format!("plexspaces_token={huge}").parse().unwrap(),
        );
        for headers in [bearer, cookie] {
            let failure = authenticate_claims(
                &headers,
                "/api/v1/x",
                &key,
                &None,
                Credentials::BearerOrCookie,
            )
            .await
            .unwrap_err();
            assert_eq!(failure.status, StatusCode::UNAUTHORIZED);
            assert!(failure.message.contains("too large"), "{}", failure.message);
        }
    }

    mod ws_upgrade {
        use super::super::test_support::FixedRevocation;
        use super::super::*;
        use plexspaces_services::user_service::ApiTokenRepository;

        fn key() -> Arc<plexspaces_grpc_middleware::JwtKeyPair> {
            Arc::new(plexspaces_grpc_middleware::JwtKeyPair::generate_es256().unwrap())
        }

        fn api_token(key: &plexspaces_grpc_middleware::JwtKeyPair) -> String {
            super::super::test_support::signed_api_token(key, "tenant-a", false)
        }

        /// The outcome of an upgrade request for `uri` carrying `headers`, against a revocation
        /// list that answers `revocation`.
        async fn authenticate_upgrade(
            key: &Arc<plexspaces_grpc_middleware::JwtKeyPair>,
            uri: &str,
            headers: &HeaderMap,
            revocation: Result<bool, &'static str>,
        ) -> Result<JwtClaims, AuthFailure> {
            let headers = ws_upgrade_headers(headers, &uri.parse().unwrap());
            let repository: Option<Arc<dyn ApiTokenRepository>> =
                Some(Arc::new(FixedRevocation(revocation)));
            authenticate_claims(
                &headers,
                "/ws",
                &Some(key.clone()),
                &repository,
                Credentials::BearerOnly,
            )
            .await
        }

        #[tokio::test]
        async fn an_unrevoked_query_token_opens_a_session_in_its_tenant() {
            let key = key();
            let uri = format!("/ws?token={}", api_token(&key));
            let claims = authenticate_upgrade(&key, &uri, &HeaderMap::new(), Ok(false))
                .await
                .unwrap();
            assert_eq!(claims.tenant_id, "tenant-a");
        }

        #[tokio::test]
        async fn a_revoked_query_token_is_unauthorized() {
            let key = key();
            let uri = format!("/ws?token={}", api_token(&key));
            let failure = authenticate_upgrade(&key, &uri, &HeaderMap::new(), Ok(true))
                .await
                .unwrap_err();
            assert_eq!(failure.status, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn a_revocation_lookup_failure_is_unavailable_not_accepted() {
            let key = key();
            let uri = format!("/ws?token={}", api_token(&key));
            let failure = authenticate_upgrade(&key, &uri, &HeaderMap::new(), Err("db down"))
                .await
                .unwrap_err();
            assert_eq!(failure.status, StatusCode::SERVICE_UNAVAILABLE);
        }

        #[tokio::test]
        async fn an_oversized_query_token_is_unauthorized() {
            let key = key();
            let uri = format!("/ws?token={}", "a".repeat(MAX_AUTHORIZATION_BYTES));
            let failure = authenticate_upgrade(&key, &uri, &HeaderMap::new(), Ok(false))
                .await
                .unwrap_err();
            assert_eq!(failure.status, StatusCode::UNAUTHORIZED);
            assert!(failure.message.contains("too large"), "{}", failure.message);
        }

        #[tokio::test]
        async fn the_query_token_takes_over_the_authorization_header() {
            let key = key();
            let mut headers = HeaderMap::new();
            headers.insert("authorization", "Bearer not-a-token".parse().unwrap());
            let uri = format!("/ws?token={}", api_token(&key));
            assert!(authenticate_upgrade(&key, &uri, &headers, Ok(false))
                .await
                .is_ok());
        }

        #[tokio::test]
        async fn a_session_cookie_cannot_open_a_websocket() {
            let key = key();
            let mut headers = HeaderMap::new();
            headers.insert(
                "cookie",
                format!("plexspaces_token={}", api_token(&key))
                    .parse()
                    .unwrap(),
            );
            let failure = authenticate_upgrade(&key, "/ws", &headers, Ok(false))
                .await
                .unwrap_err();
            assert_eq!(failure.status, StatusCode::UNAUTHORIZED);
        }
    }

    /// Tier 1 of the namespace check: the HTTP middleware refuses a header or path namespace
    /// the token does not reach, and stamps the grant of the claims for the services.
    mod namespace_authorization {
        use super::super::test_support::{
            behind_auth, gateway_state, signed_api_token_for, test_key,
        };
        use super::super::*;
        use axum::body::Body;
        use axum::http::Request;
        use axum::Router;
        use tower::ServiceExt;

        /// A handler that reports the request headers it was given as a JSON object.
        async fn echo(req: axum::extract::Request) -> Json<HashMap<String, String>> {
            Json(
                req.headers()
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
                    .collect(),
            )
        }

        /// One route that every path matches, so the middleware sees a registered route.
        fn any_path() -> Router {
            Router::new().route("/{*rest}", axum::routing::get(echo))
        }

        struct Reply {
            status: StatusCode,
            body: String,
            seen: HashMap<String, String>,
        }

        /// `GET uri` as a caller holding `namespaces` (admin or not) with the extra `headers`.
        async fn call(
            admin: bool,
            namespaces: &[&str],
            uri: &str,
            headers: &[(&str, &str)],
        ) -> Reply {
            let key = test_key();
            let token = signed_api_token_for(&key, "tenant-a", admin, namespaces);
            let router = behind_auth(any_path(), gateway_state(Some(key), Ok(false)));
            let mut request = Request::builder()
                .uri(uri)
                .header("authorization", format!("Bearer {token}"));
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let response = router
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&bytes).to_string();
            let seen = serde_json::from_slice(&bytes).unwrap_or_default();
            Reply { status, body, seen }
        }

        const OK: StatusCode = StatusCode::OK;
        const DENIED: StatusCode = StatusCode::FORBIDDEN;

        /// (caller, grant, admin, expected status for a name inside `a`, expected for `zzz`)
        const CALLERS: [(&str, &[&str], bool, StatusCode, StatusCode); 4] = [
            ("restricted", &["a"], false, OK, DENIED),
            ("wildcard", &["*"], false, OK, OK),
            ("tenant admin", &[], true, OK, OK),
            ("no claim", &[], false, DENIED, DENIED),
        ];

        #[tokio::test]
        async fn matrix_header_and_path_sources() {
            for (name, grant, admin, inside, outside) in CALLERS {
                for (ns, expected) in [("a", inside), ("zzz", outside)] {
                    let via_header = call(admin, grant, "/api/v1/x", &[("x-namespace", ns)]).await;
                    assert_eq!(via_header.status, expected, "{name} header {ns}");
                    let path = format!("/api/v1/actors/{ns}/counter");
                    assert_eq!(
                        call(admin, grant, &path, &[]).await.status,
                        expected,
                        "{name} path {ns}"
                    );
                    let with_ask = format!("/api/v1/actors/{ns}/counter/ask");
                    assert_eq!(
                        call(admin, grant, &with_ask, &[]).await.status,
                        expected,
                        "{name} ask {ns}"
                    );
                }
            }
        }

        #[tokio::test]
        async fn an_actor_path_that_does_not_parse_is_judged_by_its_first_segment() {
            // `/b/ask` reads as the namespace plus the `/ask` suffix, so it names no target, yet
            // the router may serve it as namespace `b`: the check must not be skipped.
            for (name, grant, admin, inside, outside) in CALLERS {
                for (ns, expected) in [("a", inside), ("zzz", outside)] {
                    for shape in [format!("{ns}/ask"), ns.to_string(), format!("{ns}/t/u/v/w")] {
                        let path = format!("/api/v1/actors/{shape}");
                        let reply = call(admin, grant, &path, &[]).await;
                        assert_eq!(reply.status, expected, "{name} {path}");
                    }
                }
            }
        }

        #[tokio::test]
        async fn an_empty_or_absent_namespace_passes_the_layer() {
            // Methods that name no namespace are checked by the services (authorize_namespace).
            for (name, grant, admin, _, _) in CALLERS {
                assert_eq!(
                    call(admin, grant, "/api/v1/x", &[]).await.status,
                    OK,
                    "{name} absent"
                );
                let empty = call(admin, grant, "/api/v1/x", &[("x-namespace", "")]).await;
                assert_eq!(empty.status, OK, "{name} empty");
                // An empty path namespace names nothing either.
                let empty_path = call(admin, grant, "/api/v1/actors//counter", &[]).await;
                assert_eq!(empty_path.status, OK, "{name} empty path namespace");
            }
        }

        #[tokio::test]
        async fn the_tenant_prefixed_actor_path_checks_the_namespace_segment() {
            // `/api/v1/actors/{tenant}/{namespace}/{type}`: the tenant segment is ignored (the
            // tenant comes from the token), the namespace is the second one.
            for (name, grant, admin, inside, outside) in CALLERS {
                let own = call(admin, grant, "/api/v1/actors/tenant-a/a/counter", &[]).await;
                assert_eq!(own.status, inside, "{name} inside");
                let other = call(admin, grant, "/api/v1/actors/tenant-a/zzz/counter", &[]).await;
                assert_eq!(other.status, outside, "{name} outside");
                // A tenant segment that is an allowed name does not make the namespace allowed.
                let spoofed = call(admin, grant, "/api/v1/actors/a/zzz/counter", &[]).await;
                assert_eq!(spoofed.status, outside, "{name} spoofed tenant segment");
            }
        }

        #[tokio::test]
        async fn the_websocket_upgrade_is_checked_like_every_other_route() {
            for (name, grant, admin, inside, outside) in CALLERS {
                let own = call(admin, grant, "/ws", &[("x-namespace", "a")]).await;
                assert_eq!(own.status, inside, "{name} /ws inside");
                let other = call(admin, grant, "/ws", &[("x-namespace", "zzz")]).await;
                assert_eq!(other.status, outside, "{name} /ws outside");
                assert_eq!(
                    call(admin, grant, "/ws", &[]).await.status,
                    OK,
                    "{name} /ws unnamed"
                );
            }
        }

        #[tokio::test]
        async fn a_second_or_non_text_namespace_value_is_refused() {
            let key = test_key();
            let token = signed_api_token_for(&key, "tenant-a", false, &["a"]);
            let router = behind_auth(any_path(), gateway_state(Some(key), Ok(false)));
            let request = Request::builder()
                .uri("/api/v1/x")
                .header("authorization", format!("Bearer {token}"))
                .header("x-namespace", "a")
                .header("x-namespace", "zzz")
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                router.clone().oneshot(request).await.unwrap().status(),
                DENIED
            );
            let request = Request::builder()
                .uri("/api/v1/x")
                .header("authorization", format!("Bearer {token}"))
                .header(
                    "x-namespace",
                    axum::http::HeaderValue::from_bytes(&[0xff]).unwrap(),
                )
                .body(Body::empty())
                .unwrap();
            assert_eq!(router.oneshot(request).await.unwrap().status(), DENIED);
        }

        #[tokio::test]
        async fn the_stamped_grant_replaces_a_forged_one() {
            let forged = [("x-allowed-namespaces", "*"), ("x-admin", "true")];
            let restricted = call(false, &["a", "b"], "/api/v1/x", &forged).await;
            assert_eq!(restricted.seen["x-allowed-namespaces"], "a,b");
            assert_eq!(restricted.seen["x-admin"], "false");
            // A token without namespaces stamps no grant, and the forged one is removed.
            let none = call(false, &[], "/api/v1/x", &forged).await;
            assert!(!none.seen.contains_key("x-allowed-namespaces"));
            let wildcard = call(false, &["a", "*"], "/api/v1/x", &[]).await;
            assert_eq!(wildcard.seen["x-allowed-namespaces"], "*");
            let admin = call(true, &[], "/api/v1/x", &[]).await;
            assert_eq!(admin.seen["x-allowed-namespaces"], "*");
        }

        #[tokio::test]
        async fn a_denial_is_the_same_for_every_name_and_never_lists_the_grant() {
            let missing = call(
                false,
                &["secret-ns"],
                "/api/v1/x",
                &[("x-namespace", "nope")],
            )
            .await;
            let existing = call(
                false,
                &["secret-ns"],
                "/api/v1/x",
                &[("x-namespace", "other")],
            )
            .await;
            assert_eq!(missing.status, DENIED);
            assert_eq!(missing.body, existing.body, "no existence oracle");
            assert!(!missing.body.contains("secret-ns"), "{}", missing.body);
        }
    }

    mod scoped_requests {
        use super::super::*;

        #[test]
        fn a_valid_scope_is_stamped_and_the_namespace_is_optional() {
            let none = HeaderMap::new();
            let both = scoped_grpc_request((), "tenant-a", Some("ns"), &none, true).unwrap();
            assert_eq!(both.metadata().get("x-tenant-id").unwrap(), "tenant-a");
            assert_eq!(both.metadata().get("x-namespace").unwrap(), "ns");
            let tenant_only = scoped_grpc_request((), "tenant-a", None, &none, true).unwrap();
            assert!(tenant_only.metadata().get("x-namespace").is_none());
        }

        #[test]
        fn a_bridged_request_carries_the_marker_of_what_the_http_layer_did() {
            let none = HeaderMap::new();
            for auth_enabled in [true, false] {
                let request =
                    scoped_grpc_request((), "tenant-a", None, &none, auth_enabled).unwrap();
                assert_eq!(
                    AuthLayerApplied::of(request.extensions()),
                    Some(AuthLayerApplied::new(auth_enabled))
                );
            }
        }

        #[test]
        fn the_verified_identity_is_forwarded_and_the_explicit_tenant_wins() {
            let mut claims = super::super::test_support::claims("tenant-a", false);
            claims.namespaces = vec!["ns".to_string()];
            claims.roles = vec!["operator".to_string()];
            let mut identity = claims.identity_headers();
            // Whatever else the request carried is not forwarded.
            identity.insert("x-user-groups", "ops".parse().unwrap());
            let request = scoped_grpc_request((), "tenant-b", Some("ns"), &identity, true).unwrap();
            let md = request.metadata();
            assert_eq!(md.get("x-tenant-id").unwrap(), "tenant-b");
            assert_eq!(md.get("x-user-id").unwrap(), "user-1");
            assert_eq!(md.get("x-admin").unwrap(), "false");
            assert_eq!(md.get("x-allowed-namespaces").unwrap(), "ns");
            assert_eq!(md.get("x-user-roles").unwrap(), "operator");
            assert!(md.get("x-user-groups").is_none());
        }

        #[test]
        fn the_namespace_of_the_identity_is_forwarded_and_an_explicit_one_wins() {
            let mut identity =
                super::super::test_support::claims("tenant-a", false).identity_headers();
            identity.insert("x-namespace", "from-request".parse().unwrap());
            let inherited = scoped_grpc_request((), "tenant-a", None, &identity, true).unwrap();
            assert_eq!(
                inherited.metadata().get("x-namespace").unwrap(),
                "from-request"
            );
            let explicit =
                scoped_grpc_request((), "tenant-a", Some("ns"), &identity, true).unwrap();
            assert_eq!(explicit.metadata().get("x-namespace").unwrap(), "ns");
        }

        /// The identity headers the auth middleware stamps for a token holding `namespaces`.
        fn identity_holding(admin: bool, namespaces: &[&str]) -> HeaderMap {
            let mut claims = super::super::test_support::claims("tenant-a", admin);
            claims.namespaces = namespaces.iter().map(|n| n.to_string()).collect();
            claims.identity_headers()
        }

        fn kind_of(
            result: Result<plexspaces_actor::RequestContext, (StatusCode, Json<Value>)>,
        ) -> Result<(), StatusCode> {
            result.map(|_| ()).map_err(|(status, _)| status)
        }

        #[test]
        fn the_http_caller_context_is_derived_for_the_namespace_and_stays_restricted() {
            let restricted = identity_holding(false, &["a"]);
            let ctx = namespace_context("tenant-a", "a", &restricted, true).unwrap();
            assert_eq!((ctx.tenant_id(), ctx.namespace()), ("tenant-a", "a"));
            assert!(ctx.auth_enabled, "the derived context keeps authentication");
            assert_eq!(ctx.allowed_namespaces, vec!["a".to_string()]);
            // Another namespace and the unnamed one are 403, identically.
            assert_eq!(
                kind_of(namespace_context("tenant-a", "b", &restricted, true)),
                Err(StatusCode::FORBIDDEN)
            );
            assert_eq!(
                kind_of(namespace_context("tenant-a", "", &restricted, true)),
                Err(StatusCode::FORBIDDEN)
            );
            // No claim (no stamped grant) reaches nothing.
            let none = identity_holding(false, &[]);
            assert_eq!(
                kind_of(namespace_context("tenant-a", "a", &none, true)),
                Err(StatusCode::FORBIDDEN)
            );
            // Wildcard, tenant admin and the unauthenticated node reach any namespace.
            let wildcard = identity_holding(false, &["*"]);
            assert!(namespace_context("tenant-a", "zzz", &wildcard, true).is_ok());
            assert!(namespace_context("tenant-a", "", &wildcard, true).is_ok());
            assert!(
                namespace_context("tenant-a", "zzz", &identity_holding(true, &[]), true).is_ok()
            );
            assert!(namespace_context("tenant-a", "zzz", &HeaderMap::new(), false).is_ok());
        }

        #[test]
        fn the_http_caller_context_needs_a_tenant_when_authentication_is_on() {
            let restricted = identity_holding(false, &["a"]);
            assert_eq!(
                kind_of(namespace_context("", "a", &restricted, true)),
                Err(StatusCode::UNAUTHORIZED)
            );
        }

        #[test]
        fn an_invalid_tenant_or_namespace_is_invalid_argument_never_an_empty_header() {
            for (tenant, namespace, which) in [
                ("bad\nvalue", Some("ns"), "tenant"),
                ("caf\u{e9}", None, "tenant"),
                ("tenant-a", Some("bad\u{1}ns"), "namespace"),
            ] {
                let status = scoped_grpc_request((), tenant, namespace, &HeaderMap::new(), true)
                    .unwrap_err();
                assert_eq!(status.code(), tonic::Code::InvalidArgument, "{tenant:?}");
                assert!(status.message().starts_with(which), "{}", status.message());
            }
        }
    }

    mod revocation {
        use super::super::test_support::FixedRevocation;
        use super::super::*;
        use plexspaces_proto::security::v1::ApiToken;
        use plexspaces_services::user_service::{ApiTokenRepository, ApiTokenRepositoryError};

        fn repo(result: Result<bool, &'static str>) -> Option<Arc<dyn ApiTokenRepository>> {
            Some(Arc::new(FixedRevocation(result)))
        }

        fn api_token_request(key: &plexspaces_grpc_middleware::JwtKeyPair) -> HeaderMap {
            let token = super::super::test_support::signed_api_token(key, "tenant-a", false);
            let mut headers = HeaderMap::new();
            headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
            headers
        }

        async fn authenticate(
            key: &Arc<plexspaces_grpc_middleware::JwtKeyPair>,
            repository: Option<Arc<dyn ApiTokenRepository>>,
        ) -> Result<JwtClaims, AuthFailure> {
            authenticate_claims(
                &api_token_request(key),
                "/api/v1/x",
                &Some(key.clone()),
                &repository,
                Credentials::BearerOnly,
            )
            .await
        }

        fn key() -> Arc<plexspaces_grpc_middleware::JwtKeyPair> {
            Arc::new(plexspaces_grpc_middleware::JwtKeyPair::generate_es256().unwrap())
        }

        #[tokio::test]
        async fn an_unrevoked_api_token_is_accepted() {
            let claims = authenticate(&key(), repo(Ok(false))).await.unwrap();
            assert_eq!(claims.jti.as_deref(), Some("token-1"));
        }

        #[tokio::test]
        async fn a_revoked_api_token_is_unauthorized() {
            let failure = authenticate(&key(), repo(Ok(true))).await.unwrap_err();
            assert_eq!(failure.status, StatusCode::UNAUTHORIZED);
        }

        /// Reports a fixed revocation answer and records the tokens whose use was recorded.
        struct UseRecorder {
            revoked: bool,
            record_fails: bool,
            used: std::sync::Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl ApiTokenRepository for UseRecorder {
            async fn create(&self, _: &ApiToken) -> Result<ApiToken, ApiTokenRepositoryError> {
                unreachable!("not used by authentication")
            }

            async fn is_revoked(&self, _: &str) -> Result<bool, ApiTokenRepositoryError> {
                Ok(self.revoked)
            }

            async fn record_use(&self, token_id: &str) -> Result<(), ApiTokenRepositoryError> {
                self.used.lock().unwrap().push(token_id.to_string());
                if self.record_fails {
                    return Err(ApiTokenRepositoryError::Database("down".into()));
                }
                Ok(())
            }

            async fn revoke(
                &self,
                _: &plexspaces_common::RequestContext,
                _: &str,
            ) -> Result<(), ApiTokenRepositoryError> {
                unreachable!("not used by authentication")
            }

            async fn list_for_user(
                &self,
                _: &str,
                _: i32,
                _: i32,
            ) -> Result<(Vec<ApiToken>, i32), ApiTokenRepositoryError> {
                unreachable!("not used by authentication")
            }
        }

        async fn authenticate_with(recorder: &Arc<UseRecorder>) -> Result<JwtClaims, AuthFailure> {
            let repository: Arc<dyn ApiTokenRepository> = recorder.clone();
            authenticate(&key(), Some(repository)).await
        }

        fn recorder(revoked: bool, record_fails: bool) -> Arc<UseRecorder> {
            Arc::new(UseRecorder {
                revoked,
                record_fails,
                used: Default::default(),
            })
        }

        #[tokio::test]
        async fn an_accepted_api_token_has_its_use_recorded() {
            let recorder = recorder(false, false);
            authenticate_with(&recorder).await.unwrap();
            assert_eq!(*recorder.used.lock().unwrap(), vec!["token-1".to_string()]);
        }

        #[tokio::test]
        async fn a_revoked_api_token_has_no_use_recorded() {
            let recorder = recorder(true, false);
            authenticate_with(&recorder).await.unwrap_err();
            assert!(recorder.used.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_failed_use_record_does_not_fail_the_request() {
            let recorder = recorder(false, true);
            authenticate_with(&recorder).await.unwrap();
            assert_eq!(recorder.used.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_repository_error_rejects_the_token_as_unavailable() {
            let failure = authenticate(&key(), repo(Err("db down")))
                .await
                .unwrap_err();
            assert_eq!(failure.status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(
                !failure.message.contains("db down"),
                "internals are not echoed"
            );
        }

        #[tokio::test]
        async fn an_api_token_is_rejected_when_the_node_has_no_revocation_repository() {
            let failure = authenticate(&key(), None).await.unwrap_err();
            assert_eq!(failure.status, StatusCode::SERVICE_UNAVAILABLE);
        }

        #[tokio::test]
        async fn a_session_token_without_a_jti_does_not_need_the_repository() {
            let key = key();
            let now = chrono::Utc::now().timestamp();
            let token = plexspaces_grpc_middleware::sign_jwt_with_keypair(
                &key,
                &plexspaces_grpc_middleware::JwtClaims {
                    sub: "user-1".into(),
                    exp: now + 600,
                    iat: now,
                    iss: "plexspaces".into(),
                    aud: vec![],
                    tenant_id: "tenant-a".into(),
                    roles: vec![],
                    groups: vec![],
                    is_admin: false,
                    ..Default::default()
                },
            )
            .unwrap();
            let mut headers = HeaderMap::new();
            headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
            let claims = authenticate_claims(
                &headers,
                "/api/v1/x",
                &Some(key),
                &None,
                Credentials::BearerOnly,
            )
            .await;
            assert!(claims.is_ok());
        }
    }

    /// The `/ws` route behind the auth middleware, as the node assembles it. A plain `GET /ws`
    /// carries no upgrade headers, so no socket is needed: the middleware either refuses it
    /// or lets it reach the handler, whose upgrade extractor then refuses it with another status.
    mod ws_stack {
        use super::super::test_support::{
            bearer, behind_auth, gateway_state, request, status_of, test_key,
        };
        use super::super::*;
        use crate::http_routes::ws_routes::{ws_router, CachedSysinfo, WsRouteState};
        use axum::Router;

        fn ws_routes(state: &HttpGatewayState) -> Router {
            ws_routes_listing(state, &[])
        }

        fn ws_routes_listing(state: &HttpGatewayState, origins: &[&str]) -> Router {
            ws_routes_serving(state, origins, &[], false)
        }

        fn ws_routes_serving(
            state: &HttpGatewayState,
            origins: &[&str],
            served_hosts: &[&str],
            loopback_bind: bool,
        ) -> Router {
            let (actor_service, auth_disabled, key, locator, _, token_repo) = state.clone();
            ws_router(WsRouteState {
                actor_service,
                ws_registry: Arc::new(crate::ws_registry::WsRegistry::new()),
                pending_asks: Arc::new(crate::ws_transport_client::WsPendingAsks::new()),
                service_locator: locator,
                node_registry: None,
                auth_disabled,
                jwt_key_pair: key,
                sysinfo_cache: Arc::new(tokio::sync::RwLock::new(CachedSysinfo::new())),
                token_repo,
                clock: Arc::new(plexspaces_common::SystemClock),
                cors_allowed_origins: origins.iter().map(|origin| origin.to_string()).collect(),
                served_hosts: served_hosts.iter().map(|host| host.to_string()).collect(),
                loopback_bind,
            })
        }

        fn token_uri(key: &plexspaces_grpc_middleware::JwtKeyPair) -> String {
            format!(
                "/ws?token={}",
                bearer(key, false).trim_start_matches("Bearer ")
            )
        }

        #[tokio::test]
        async fn an_upgrade_without_a_token_is_unauthorized() {
            let state = gateway_state(Some(test_key()), Ok(false));
            let status = status_of(
                behind_auth(ws_routes(&state), state),
                request("GET", "/ws", None, None),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn a_revoked_query_token_is_unauthorized_at_the_route() {
            let state = gateway_state(Some(test_key()), Ok(true));
            let uri = token_uri(state.2.as_ref().unwrap());
            let status = status_of(
                behind_auth(ws_routes(&state), state),
                request("GET", &uri, None, None),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn a_revocation_lookup_error_is_unavailable_at_the_route() {
            let state = gateway_state(Some(test_key()), Err("db down"));
            let uri = token_uri(state.2.as_ref().unwrap());
            let status = status_of(
                behind_auth(ws_routes(&state), state),
                request("GET", &uri, None, None),
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }

        #[tokio::test]
        async fn a_session_cookie_alone_is_unauthorized_at_the_route() {
            let state = gateway_state(Some(test_key()), Ok(false));
            let cookie = format!(
                "plexspaces_token={}",
                bearer(state.2.as_ref().unwrap(), false).trim_start_matches("Bearer ")
            );
            let mut req = request("GET", "/ws", None, None);
            req.headers_mut().insert("cookie", cookie.parse().unwrap());
            let status = status_of(behind_auth(ws_routes(&state), state), req).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn an_unrevoked_query_token_passes_the_middleware_and_reaches_the_handler() {
            let state = gateway_state(Some(test_key()), Ok(false));
            let uri = token_uri(state.2.as_ref().unwrap());
            let status = status_of(
                behind_auth(ws_routes(&state), state),
                request("GET", &uri, None, None),
            )
            .await;
            // The handler's upgrade extractor refuses a request that is not an upgrade.
            assert_ne!(status, StatusCode::UNAUTHORIZED);
            assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE);
        }

        const LISTED: &str = "https://console.example.com";
        const FOREIGN: &str = "https://evil.example";

        /// The status of an upgrade attempt with a valid token, the given `Origin` and `Host`
        /// headers, on a node listing only `LISTED` (or nothing) and serving `node.example:8080`.
        async fn upgrade_status(
            origin: Option<&str>,
            host: Option<&str>,
            list: bool,
        ) -> StatusCode {
            let origins: &[&str] = if list { &[LISTED] } else { &[] };
            upgrade_status_serving(origin, host, origins, &["node.example:8080"], false).await
        }

        /// The status of an upgrade attempt with a valid token on a node with the given lists
        /// and bind.
        async fn upgrade_status_serving(
            origin: Option<&str>,
            host: Option<&str>,
            origins: &[&str],
            served_hosts: &[&str],
            loopback_bind: bool,
        ) -> StatusCode {
            let state = gateway_state(Some(test_key()), Ok(false));
            let uri = token_uri(state.2.as_ref().unwrap());
            let mut req = request("GET", &uri, None, None);
            for (name, value) in [("origin", origin), ("host", host)] {
                if let Some(value) = value {
                    req.headers_mut().insert(name, value.parse().unwrap());
                }
            }
            let routes = ws_routes_serving(&state, origins, served_hosts, loopback_bind);
            status_of(behind_auth(routes, state), req).await
        }

        /// DNS rebinding: the attacker page is both Origin and Host, so only a configured host
        /// or a loopback host on a loopback bind may take the same-authority shortcut.
        #[tokio::test]
        async fn a_rebinding_origin_equal_to_an_unlisted_host_is_forbidden() {
            for (served, loopback_bind) in [
                (&[][..], false),
                (&[][..], true),
                (&["node.example"][..], false),
            ] {
                let status = upgrade_status_serving(
                    Some("http://evil.example"),
                    Some("evil.example"),
                    &[],
                    served,
                    loopback_bind,
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{served:?} {loopback_bind}");
            }
        }

        #[tokio::test]
        async fn a_served_host_passes_with_its_port_and_ignoring_case() {
            for (origin, host) in [
                ("http://node.example:8080", "node.example:8080"),
                ("http://NODE.example:8080", "Node.Example:8080"),
            ] {
                let status = upgrade_status_serving(
                    Some(origin),
                    Some(host),
                    &[],
                    &["node.example:8080"],
                    false,
                )
                .await;
                assert_ne!(status, StatusCode::FORBIDDEN, "{origin}");
            }
            let wrong_port = upgrade_status_serving(
                Some("http://node.example:9090"),
                Some("node.example:9090"),
                &[],
                &["node.example:8080"],
                false,
            )
            .await;
            assert_eq!(wrong_port, StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn a_loopback_host_passes_only_on_a_loopback_bind() {
            for loopback_bind in [true, false] {
                let status = upgrade_status_serving(
                    Some("http://localhost:8000"),
                    Some("localhost:8000"),
                    &[],
                    &[],
                    loopback_bind,
                )
                .await;
                assert_eq!(status == StatusCode::FORBIDDEN, !loopback_bind, "{status}");
            }
        }

        #[tokio::test]
        async fn a_null_origin_is_forbidden_even_on_a_loopback_bind() {
            let status =
                upgrade_status_serving(Some("null"), Some("localhost:8000"), &["null"], &[], true)
                    .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn a_listed_cors_origin_passes_whatever_the_host() {
            let status =
                upgrade_status_serving(Some(LISTED), Some("evil.example"), &[LISTED], &[], false)
                    .await;
            assert_ne!(status, StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn a_foreign_origin_with_a_valid_token_is_forbidden() {
            for list in [true, false] {
                let status = upgrade_status(Some(FOREIGN), Some("node.example:8080"), list).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "list {list}");
            }
        }

        #[tokio::test]
        async fn an_empty_list_refuses_every_foreign_origin() {
            assert_eq!(
                upgrade_status(Some(LISTED), None, false).await,
                StatusCode::FORBIDDEN
            );
        }

        #[tokio::test]
        async fn a_foreign_origin_without_a_token_is_unauthorized_not_forbidden() {
            let state = gateway_state(Some(test_key()), Ok(false));
            let mut req = request("GET", "/ws", None, None);
            req.headers_mut().insert("origin", FOREIGN.parse().unwrap());
            let status = status_of(behind_auth(ws_routes(&state), state), req).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        /// The handler's upgrade extractor then refuses the plain GET, with neither status.
        #[tokio::test]
        async fn a_listed_origin_the_nodes_own_host_and_no_origin_pass_the_origin_check() {
            for (origin, host, list) in [
                (Some(LISTED), Some("node.example:8080"), true),
                (
                    Some("http://node.example:8080"),
                    Some("node.example:8080"),
                    false,
                ),
                (None, Some("node.example:8080"), false),
                (None, None, true),
            ] {
                let status = upgrade_status(origin, host, list).await;
                assert_ne!(status, StatusCode::FORBIDDEN, "{origin:?} {host:?} {list}");
                assert_ne!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "{origin:?} {host:?} {list}"
                );
            }
        }

        /// Without the middleware layer nothing in front of the route authenticates the request,
        /// so it is not turned away as unauthorized. This only shows that the layered tests
        /// above depend on the layer; it does not prove that the node's assembly adds it. The
        /// tests of `node::http_assembly` do (they run the node's real `with_gateway_auth`).
        #[tokio::test]
        async fn without_the_layer_a_missing_token_is_not_refused_as_unauthorized() {
            let state = gateway_state(Some(test_key()), Ok(false));
            let status = status_of(ws_routes(&state), request("GET", "/ws", None, None)).await;
            assert_ne!(status, StatusCode::UNAUTHORIZED);
        }
    }

    #[test]
    fn claims_naming_a_reserved_or_invalid_tenant_are_refused_on_the_http_surfaces() {
        let claims = |tenant: &str| JwtClaims {
            tenant_id: tenant.to_string(),
            ..Default::default()
        };
        for reserved in plexspaces_common::RESERVED_TENANT_NAMES {
            let failure = claims_with_claimable_tenant(claims(reserved)).unwrap_err();
            assert_eq!(failure.status, StatusCode::UNAUTHORIZED, "{reserved}");
        }
        for invalid in ["", "a/b", "default"] {
            let failure = claims_with_claimable_tenant(claims(invalid)).unwrap_err();
            assert_eq!(failure.status, StatusCode::UNAUTHORIZED, "{invalid:?}");
        }
        assert_eq!(
            claims_with_claimable_tenant(claims("tenant-a"))
                .unwrap()
                .tenant_id,
            "tenant-a"
        );
    }
}
