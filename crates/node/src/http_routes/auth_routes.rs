// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! HTTP REST routes for authentication: OIDC login/callback, user/tenant listing.
//!
//! ## Design
//! Follows the same pattern as `actor_routes.rs` and `node_routes.rs`:
//! - `AuthRouteState` carries all service dependencies.
//! - `auth_router(state)` composes the routes; the caller (`all_http_routes`)
//!   merges it into the overall router.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::{delete, get},
    Router,
};
use serde::Deserialize;
use serde_json::Value;

use plexspaces_actor::ServiceLocator;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::security::v1::ApiToken;
use plexspaces_services::user_service::token_request::{self, TokenRequestError};
use plexspaces_services::user_service::{
    resolve_tenant_filter, ApiTokenRepository, ApiTokenRepositoryError, TenantRepository,
    TenantScopeViolation, UserRepository,
};

use crate::http_jwt::JwtClaims;
use crate::http_routes::policy_gate;

// ─── State ───────────────────────────────────────────────────────────────────

/// All service dependencies needed by auth HTTP handlers.
///
/// Built once at node startup and shared across all auth route handlers.
/// Uses the same Arc-based DI pattern as `ActorRouteState`.
#[derive(Clone)]
pub struct AuthRouteState {
    /// User repository for credential and profile lookups.
    pub user_repo: Arc<dyn UserRepository>,
    /// Tenant repository for tenant resolution and validation.
    pub tenant_repo: Arc<dyn TenantRepository>,
    /// API token repository for token issuance and validation.
    pub token_repo: Arc<dyn ApiTokenRepository>,
    /// Service locator for accessing node-wide services.
    pub service_locator: Arc<dyn ServiceLocator>,
    /// OIDC state. None when OIDC is not configured (auth_disabled or no oidc config).
    pub oidc: Option<Arc<plexspaces_services::user_service::oidc::OidcState>>,
    /// JWT key pair for signing JWTs and serving JWKS.
    pub jwt_key_pair: Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
}

impl AuthRouteState {
    /// Returns true when auth is disabled, reading from the single source of truth
    /// (ServiceLocator → release config). Sync call — the value is cached in-process.
    pub async fn auth_disabled(&self) -> bool {
        self.service_locator.is_auth_disabled().await
    }
}

// ─── Router ──────────────────────────────────────────────────────────────────

/// Build the auth route tree.
///
/// Mounts:
/// - `/api/v1/auth/users`              GET    – list users (tenant admin: own tenant; auth off = any tenant)
/// - `/api/v1/auth/tenants`            GET    – list tenants (tenant admin: own tenant; auth off = all)
/// - `/api/v1/auth/tokens`             GET    – list API tokens for current user
/// - `/api/v1/auth/tokens`             POST   – create API token
/// - `/api/v1/auth/tokens/{token_id}`   DELETE – revoke API token
/// - `/api/v1/auth/oidc/login`         GET    – OIDC login redirect (only when OIDC configured)
/// - `/api/v1/auth/oidc/callback`      GET    – OIDC callback (only when OIDC configured)
pub fn auth_router(state: AuthRouteState) -> Router {
    let mut router = Router::new()
        .route(policy_gate::AUTH_ME.path, get(get_current_user))
        .route(policy_gate::AUTH_LOGOUT.path, axum::routing::post(logout))
        .route(policy_gate::AUTH_USERS.path, get(list_users))
        .route(policy_gate::AUTH_TENANTS.path, get(list_tenants))
        .route(
            policy_gate::AUTH_TOKENS.path,
            get(list_api_tokens).post(create_api_token),
        )
        .route(policy_gate::AUTH_TOKEN.path, delete(delete_api_token))
        .route(policy_gate::JWKS.path, get(jwks_endpoint));

    // Mount OIDC routes only when OIDC is configured.
    if state.oidc.is_some() {
        router = router
            .route(policy_gate::OIDC_LOGIN.path, get(oidc_login))
            .route(policy_gate::OIDC_CALLBACK.path, get(oidc_callback));
    }

    router.with_state(state)
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Synthetic superadmin claims used when auth is disabled.
///
/// When `auth_disabled = true` the JWT middleware never runs, so no `JwtClaims`
/// extension is set. These synthetic claims give handlers a consistent interface
/// without needing an `if auth_disabled` branch in every handler.
fn superadmin_claims() -> JwtClaims {
    JwtClaims {
        sub: "system".into(),
        exp: i64::MAX,
        iat: 0,
        iss: String::new(),
        aud: vec![],
        tenant_id: String::new(), // empty = all tenants
        roles: vec!["admin".into()],
        groups: vec![],
        is_admin: true,
        ..Default::default()
    }
}

/// Request context of an authenticated HTTP caller.
///
/// A validated token always carries a tenant, so its admin flag makes the caller an admin of
/// that tenant only. The cross-tenant system scope is held by the synthetic claims of a node
/// without authentication (empty tenant, see [`superadmin_claims`]) and by nothing a client
/// can send.
fn caller_context(claims: &JwtClaims) -> RequestContext {
    let ctx = if claims.tenant_id.is_empty() && claims.is_admin {
        // system-scope: only the synthetic claims of a node without authentication have an
        // empty tenant, and that node serves every tenant.
        RequestContext::system_admin()
    } else {
        // tenant-source: the verified claims' tenant. Accounts and tokens belong to a tenant,
        // not to a namespace, so the namespace stays empty.
        RequestContext::new_without_auth(claims.tenant_id.clone(), String::new())
            .with_admin(claims.is_admin)
    };
    ctx.with_user_id(claims.sub.clone())
}

/// JSON error body in the shape the auth routes return.
fn http_error(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(serde_json::json!({ "code": status.as_u16(), "message": message.into() })),
    )
}

/// A storage failure as a 500: the cause goes to the log, never to the client, because a
/// storage error can carry SQL, table names and file paths.
fn internal_error(operation: &str, error: &dyn std::error::Error) -> (StatusCode, Json<Value>) {
    tracing::error!(%error, operation, "auth request failed");
    http_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

/// A request that names a tenant other than the caller's.
fn forbidden(e: TenantScopeViolation) -> (StatusCode, Json<Value>) {
    http_error(StatusCode::FORBIDDEN, e.to_string())
}

/// Extract `JwtClaims` from an `Option<Extension<JwtClaims>>` axum extractor.
///
/// - When `auth_disabled` is true, returns synthetic superadmin claims so all
///   downstream handlers work without a JWT.
/// - When auth is enabled and no claims are present, returns 401.
fn extract_claims_from_opt(
    opt: Option<axum::extract::Extension<JwtClaims>>,
    auth_disabled: bool,
) -> Result<JwtClaims, (StatusCode, Json<Value>)> {
    if auth_disabled {
        return Ok(superadmin_claims());
    }
    opt.map(|ext| ext.0).ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "code": 401, "message": "Authentication required" })),
        )
    })
}

/// The claims of the caller of `route` once the shared policy gate admits it (synthetic
/// superadmin claims when authentication is off).
///
/// Decision: `ListUsers` and `ListTenants` are `TenantAdmin` over gRPC, so the HTTP routes ask
/// the same gate; a member gets 403 instead of its own tenant's list. Rejected alternative: the
/// handler narrowing a member's answer to its own tenant, which keeps two rules for one method.
async fn gated_claims(
    state: &AuthRouteState,
    claims_opt: Option<axum::extract::Extension<JwtClaims>>,
    route: &policy_gate::GatedRoute,
) -> Result<JwtClaims, (StatusCode, Json<Value>)> {
    let auth_disabled = state.auth_disabled().await;
    let claims = claims_opt.map(|ext| ext.0);
    policy_gate::authorize_caller(
        auth_disabled,
        state.jwt_key_pair.is_some(),
        claims.as_ref(),
        route.grpc_method,
    )
    .map_err(|(status, message)| http_error(status, message))?;
    extract_claims_from_opt(claims.map(axum::extract::Extension), auth_disabled)
}

// ─── Current user (session info) ─────────────────────────────────────────────

async fn get_current_user(
    State(state): State<AuthRouteState>,
    claims_opt: Option<axum::extract::Extension<JwtClaims>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let claims = extract_claims_from_opt(claims_opt, state.auth_disabled().await)?;

    // Look up the full user record for display_name/email.
    let user = state.user_repo.find_by_id(&claims.sub).await.ok().flatten();

    Ok(Json(serde_json::json!({
        "user_id": claims.sub,
        "tenant_id": claims.tenant_id,
        "email": user.as_ref().map(|u| u.email.as_str()).unwrap_or(&claims.sub),
        "display_name": user.as_ref().map(|u| u.display_name.as_str()).unwrap_or(""),
        "is_admin": claims.is_admin,
        "roles": claims.roles,
        "groups": claims.groups,
    })))
}

// ─── Logout ─────────────────────────────────────────────────────────────────

async fn logout() -> impl IntoResponse {
    (
        StatusCode::SEE_OTHER,
        [
            ("location", "/dashboard"),
            (
                "set-cookie",
                "plexspaces_token=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0",
            ),
        ],
    )
}

// ─── JWKS endpoint ──────────────────────────────────────────────────────────

async fn jwks_endpoint(State(state): State<AuthRouteState>) -> Json<Value> {
    match &state.jwt_key_pair {
        Some(kp) => Json(kp.jwks_json()),
        None => Json(serde_json::json!({ "keys": [] })),
    }
}

// ─── User handlers ────────────────────────────────────────────────────────────

/// The `limit` of a list route by the common rule (`plexspaces_common::requested_page_size`):
/// unset or 0 is the default, above the maximum is capped, negative is a 400.
fn page_limit(requested: Option<i32>) -> Result<i32, (StatusCode, Json<Value>)> {
    plexspaces_common::requested_page_size(requested)
        .map(|limit| limit as i32)
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "code": 400, "message": e.to_string() })),
            )
        })
}

#[derive(Deserialize)]
struct ListUsersParams {
    offset: Option<i32>,
    limit: Option<i32>,
    tenant_id: Option<String>,
    /// Exact email match.
    email: Option<String>,
}

async fn list_users(
    State(state): State<AuthRouteState>,
    claims_opt: Option<axum::extract::Extension<JwtClaims>>,
    Query(params): Query<ListUsersParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let claims = gated_claims(&state, claims_opt, &policy_gate::AUTH_USERS).await?;
    let offset = params.offset.unwrap_or(0).max(0);
    let limit = page_limit(params.limit)?;

    // Only the system scope may pass ?tenant_id= for another tenant or span all of them.
    let tenant_filter = resolve_tenant_filter(
        &caller_context(&claims),
        params.tenant_id.as_deref().unwrap_or_default(),
    )
    .map_err(forbidden)?;

    let (users, total) = state
        .user_repo
        .list_users(
            tenant_filter.as_deref(),
            params.email.as_deref().filter(|email| !email.is_empty()),
            offset,
            limit,
        )
        .await
        .map_err(|e| internal_error("auth storage", &e))?;

    let users_json: Vec<Value> = users
        .iter()
        .map(|u| {
            serde_json::json!({
                "user_id": u.user_id,
                "email": u.email,
                "tenant_id": u.tenant_id,
                "display_name": u.display_name,
                "admin": u.admin,
                "roles": u.roles,
                "groups": u.groups,
                "avatar_url": u.avatar_url,
                "provider": u.provider,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "users": users_json,
        "page": { "total_size": total, "offset": offset, "limit": limit, "has_next": offset + limit < total }
    })))
}

// ─── Tenant handlers ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ListTenantsParams {
    offset: Option<i32>,
    limit: Option<i32>,
}

async fn list_tenants(
    State(state): State<AuthRouteState>,
    claims_opt: Option<axum::extract::Extension<JwtClaims>>,
    Query(params): Query<ListTenantsParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let claims = gated_claims(&state, claims_opt, &policy_gate::AUTH_TENANTS).await?;
    let offset = params.offset.unwrap_or(0).max(0);
    let limit = page_limit(params.limit)?;

    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
            is_admin = %claims.is_admin,
            tenant_id = %claims.tenant_id,
            sub = %claims.sub,
            "list_tenants called"
        );
    }

    let (tenants, total) = if caller_context(&claims).is_system_admin() {
        state
            .tenant_repo
            .list_tenants(offset, limit)
            .await
            .map_err(|e| internal_error("auth storage", &e))?
    } else {
        // A tenant admin (the gate admits no other user): single-item list of its own tenant.
        let tenant = state
            .tenant_repo
            .get_tenant(&claims.tenant_id)
            .await
            .map_err(|e| internal_error("auth storage", &e))?;
        let list: Vec<_> = tenant.into_iter().collect();
        let count = list.len() as i32;
        (list, count)
    };

    let tenants_json: Vec<Value> = tenants
        .iter()
        .map(|t| {
            serde_json::json!({
                "tenant_id": t.tenant_id,
                "slug": t.slug,
                "display_name": t.display_name,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "tenants": tenants_json,
        "page": { "total_size": total, "offset": offset, "limit": limit, "has_next": offset + limit < total }
    })))
}

// ─── OIDC handlers ────────────────────────────────────────────────────────────

async fn oidc_login(State(state): State<AuthRouteState>) -> Response {
    let Some(oidc) = state.oidc else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    };
    plexspaces_services::user_service::oidc::handle_login(oidc).await
}

#[derive(Deserialize)]
struct OidcCallbackParams {
    code: String,
    state: String,
}

async fn oidc_callback(
    State(route_state): State<AuthRouteState>,
    Query(params): Query<OidcCallbackParams>,
) -> Response {
    let Some(oidc) = route_state.oidc else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    };
    plexspaces_services::user_service::oidc::handle_callback(
        oidc,
        plexspaces_services::user_service::oidc::OidcCallbackParams {
            code: params.code,
            state: params.state,
        },
    )
    .await
}

// ─── API Token handlers ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ListTokensParams {
    offset: Option<i32>,
    limit: Option<i32>,
    /// Another user of the caller's tenant (admin only).
    user_id: Option<String>,
}

async fn list_api_tokens(
    State(state): State<AuthRouteState>,
    claims_opt: Option<axum::extract::Extension<JwtClaims>>,
    Query(params): Query<ListTokensParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let claims = extract_claims_from_opt(claims_opt, state.auth_disabled().await)?;
    let offset = params.offset.unwrap_or(0).max(0);
    let limit = page_limit(params.limit)?;

    let owner = token_request::token_list_owner(
        state.user_repo.as_ref(),
        &caller_context(&claims),
        &claims.sub,
        params.user_id.as_deref().unwrap_or_default(),
    )
    .await
    .map_err(|e| match e {
        token_request::TokenOwnerError::AdminOnly => http_error(StatusCode::FORBIDDEN, e.to_string()),
        token_request::TokenOwnerError::NotFound => http_error(StatusCode::NOT_FOUND, e.to_string()),
        token_request::TokenOwnerError::Storage(_) => internal_error("auth storage", &e),
    })?;

    let (tokens, total) = state
        .token_repo
        .list_for_user(&owner, offset, limit)
        .await
        .map_err(|e| internal_error("auth storage", &e))?;

    let tokens_json: Vec<Value> = tokens
        .iter()
        .map(|t| {
            serde_json::json!({
                "token_id": t.token_id,
                "name": t.name,
                "prefix": t.prefix,
                "scopes": t.scopes,
                "namespaces": t.namespaces,
                "roles": t.roles,
                "is_admin": t.is_admin,
                "created_at": t.created_at.as_ref().map(|ts| ts.seconds),
                "expires_at": t.expires_at.as_ref().map(|ts| ts.seconds),
                "last_used_at": t.last_used_at.as_ref().map(|ts| ts.seconds),
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "tokens": tokens_json,
        "page": { "total_size": total, "offset": offset, "limit": limit, "has_next": offset + limit < total }
    })))
}

#[derive(Deserialize)]
struct CreateTokenRequest {
    name: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    ttl_seconds: Option<i64>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    tenant_id: Option<String>,
    /// Namespaces the token may reach; none (fail closed) when absent.
    #[serde(default)]
    namespaces: Vec<String>,
    /// Roles the token carries (e.g. `admin`); none (a regular token) when absent.
    #[serde(default)]
    roles: Vec<String>,
}

/// Who a token is minted for: its user, tenant, admin flag and, when the user is not the
/// caller, that user's stored namespaces and admin flag (which cap the token's namespaces).
#[derive(Debug, PartialEq, Eq)]
struct TokenSubject {
    user_id: String,
    tenant_id: String,
    is_admin: bool,
    /// `(allowed_namespaces, admin)` of the target; `None` when minting for the caller.
    target_grant: Option<(Vec<String>, bool)>,
}

/// User, tenant and admin flag of a token a caller asks to create.
///
/// Only the system scope may mint for another tenant. An admin may mint for another user of its
/// own tenant, and a token never carries more privilege than the user it is minted for holds
/// (and never more than the caller's), so a tenant admin cannot create an admin token elsewhere.
async fn token_subject(
    user_repo: &dyn UserRepository,
    claims: &JwtClaims,
    requested_user: Option<&str>,
    requested_tenant: Option<&str>,
) -> Result<TokenSubject, (StatusCode, Json<Value>)> {
    let requested_tenant = resolve_tenant_filter(
        &caller_context(claims),
        requested_tenant.unwrap_or_default(),
    )
    .map_err(forbidden)?;
    let Some(other) = requested_user.filter(|user| *user != claims.sub) else {
        return Ok(TokenSubject {
            user_id: claims.sub.clone(),
            tenant_id: requested_tenant.unwrap_or_else(|| claims.tenant_id.clone()),
            is_admin: claims.is_admin,
            target_grant: None,
        });
    };
    if !claims.is_admin {
        return Err(http_error(
            StatusCode::FORBIDDEN,
            "only an admin may create a token for another user",
        ));
    }
    let target = user_repo
        .find_by_id(other)
        .await
        .map_err(|e| internal_error("auth storage", &e))?
        .filter(|user| {
            requested_tenant
                .as_deref()
                .is_none_or(|tenant| tenant == user.tenant_id)
        })
        .ok_or_else(|| http_error(StatusCode::NOT_FOUND, "user not found"))?;
    Ok(TokenSubject {
        user_id: target.user_id,
        tenant_id: target.tenant_id,
        is_admin: target.admin,
        target_grant: Some((target.allowed_namespaces, target.admin)),
    })
}

/// A refused token request as the HTTP answer: 400 with the rule that was broken.
fn token_request_refused(error: TokenRequestError) -> (StatusCode, Json<Value>) {
    http_error(StatusCode::BAD_REQUEST, error.to_string())
}

async fn create_api_token(
    State(state): State<AuthRouteState>,
    claims_opt: Option<axum::extract::Extension<JwtClaims>>,
    axum::extract::Json(body): axum::extract::Json<CreateTokenRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let claims = extract_claims_from_opt(claims_opt, state.auth_disabled().await)?;
    let request = validate_token_request(&state, &body)?;
    mint_api_token(&state, &claims, &body, request).await
}

/// A token request that passed validation: the signing key, the scopes to grant and the
/// lifetime.
struct ValidatedTokenRequest<'a> {
    jwt_key_pair: &'a plexspaces_grpc_middleware::JwtKeyPair,
    scopes: Vec<String>,
    ttl_secs: i64,
}

/// Checks, in this order, that the request has a name, that signing is configured, that the
/// lifetime is in range and that the namespace entries are valid; empty scopes default to
/// `read` and `write`.
fn validate_token_request<'a>(
    state: &'a AuthRouteState,
    body: &CreateTokenRequest,
) -> Result<ValidatedTokenRequest<'a>, (StatusCode, Json<Value>)> {
    // The limits both doors share (gRPC `CreateApiToken` calls the same function).
    let checked = token_request::validate_token_request(&body.name, &body.scopes, body.ttl_seconds)
        .map_err(token_request_refused)?;
    let jwt_key_pair = state.jwt_key_pair.as_deref().ok_or_else(|| {
        http_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "JWT signing not configured",
        )
    })?;
    plexspaces_common::validate_namespace_entries(&body.namespaces)
        .map_err(|e| http_error(StatusCode::BAD_REQUEST, e.to_string()))?;
    token_request::validate_roles(&body.roles).map_err(token_request_refused)?;
    Ok(ValidatedTokenRequest {
        jwt_key_pair,
        scopes: checked.scopes,
        ttl_secs: checked.ttl_secs,
    })
}

/// Namespaces the new token may carry: every requested entry must be allowed by the caller and,
/// when minting for another user, by that user (403 otherwise; see
/// [`plexspaces_grpc_middleware::cap_requested_namespaces`]).
fn granted_namespaces(
    claims: &JwtClaims,
    subject: &TokenSubject,
    requested: &[String],
) -> Result<Vec<String>, (StatusCode, Json<Value>)> {
    let target = subject
        .target_grant
        .as_ref()
        .map(|(held, admin)| (held.as_slice(), *admin));
    plexspaces_grpc_middleware::cap_requested_namespaces(
        claims,
        &subject.tenant_id,
        target,
        requested,
    )
    .map_err(|e| http_error(StatusCode::FORBIDDEN, e.to_string()))
}

/// Persists the token row, then signs it. The row is created before signing so a signed JWT
/// always has a revocable record; a signing failure leaves an unused row rather than an
/// unrevocable token.
async fn mint_api_token(
    state: &AuthRouteState,
    claims: &JwtClaims,
    body: &CreateTokenRequest,
    request: ValidatedTokenRequest<'_>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let ValidatedTokenRequest {
        jwt_key_pair,
        scopes,
        ttl_secs,
    } = request;
    let expires_at = chrono::Utc::now().timestamp().checked_add(ttl_secs);

    let subject = token_subject(
        state.user_repo.as_ref(),
        claims,
        body.user_id.as_deref(),
        body.tenant_id.as_deref(),
    )
    .await?;
    let namespaces = granted_namespaces(claims, &subject, &body.namespaces)?;
    let roles = token_request::grant_token_roles(&body.roles, &claims.roles, claims.is_admin)
        .map_err(|e| http_error(StatusCode::FORBIDDEN, e.to_string()))?;
    let is_admin = token_request::roles_make_admin(&roles);
    if is_admin && !subject.is_admin {
        return Err(http_error(
            StatusCode::FORBIDDEN,
            "a token is never more privileged than the user it is minted for",
        ));
    }
    let record = ApiToken {
        token_id: ulid::Ulid::new().to_string(),
        user_id: subject.user_id,
        tenant_id: subject.tenant_id,
        name: body.name.clone(),
        scopes,
        namespaces,
        expires_at: expires_at.map(|seconds| prost_types::Timestamp { seconds, nanos: 0 }),
        is_admin,
        roles,
        ..Default::default()
    };

    let token = state
        .token_repo
        .create(&record)
        .await
        .map_err(|e| internal_error("auth storage", &e))?;

    // Who minted what, never the token: key-file minting arrives as one shared subject.
    tracing::info!(
        minted_by = %claims.sub,
        owner = %token.user_id,
        token_id = %token.token_id,
        roles = ?token.roles,
        "API token created"
    );

    let jwt = jwt_key_pair
        .sign_api_token(&record, ttl_secs as u64)
        .map_err(|e| {
            http_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("JWT signing failed: {}", e),
            )
        })?;

    Ok(Json(serde_json::json!({
        "token_id": token.token_id,
        "name": token.name,
        "scopes": token.scopes,
        "namespaces": token.namespaces,
        "roles": token.roles,
        "is_admin": token.is_admin,
        "token": jwt,
        "expires_at": token.expires_at.as_ref().map(|ts| ts.seconds),
    })))
}

async fn delete_api_token(
    State(state): State<AuthRouteState>,
    claims_opt: Option<axum::extract::Extension<JwtClaims>>,
    Path(token_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let claims = extract_claims_from_opt(claims_opt, state.auth_disabled().await)?;

    state
        .token_repo
        .revoke(&caller_context(&claims), &token_id)
        .await
        .map_err(|e| {
            let status = match &e {
                ApiTokenRepositoryError::NotFound(_) => StatusCode::NOT_FOUND,
                ApiTokenRepositoryError::PermissionDenied(_) => StatusCode::FORBIDDEN,
                ApiTokenRepositoryError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            // A database failure keeps its text in the log; NotFound and PermissionDenied are
            // the caller's own business and are safe to say.
            let message = match &e {
                ApiTokenRepositoryError::Database(_) => {
                    tracing::error!(error = %e, "api token request failed");
                    "internal error".to_string()
                }
                other => other.to_string(),
            };
            (
                status,
                Json(serde_json::json!({ "code": status.as_u16(), "message": message })),
            )
        })?;

    Ok(Json(serde_json::json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_gateway::test_support::auth_route_state;
    use plexspaces_proto::security::v1::GetOrCreateByEmailRequest;
    use plexspaces_services::user_service::token_request::{
        DEFAULT_TOKEN_TTL_SECS, MAX_TOKEN_TTL_SECS,
    };
    use plexspaces_services::user_service::SqlUserRepository;
    use sqlx::sqlite::SqlitePoolOptions;

    #[test]
    fn a_list_limit_follows_the_common_rule_and_a_negative_one_is_a_400() {
        let default = plexspaces_common::DEFAULT_PAGE_SIZE as i32;
        let max = plexspaces_common::MAX_PAGE_SIZE as i32;
        assert_eq!(page_limit(None).unwrap(), default);
        assert_eq!(page_limit(Some(0)).unwrap(), default);
        assert_eq!(page_limit(Some(3)).unwrap(), 3);
        assert_eq!(page_limit(Some(max + 1)).unwrap(), max);
        let (status, _) = page_limit(Some(-1)).unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn token_lifetime_defaults_and_is_bounded() {
        let ttl = |requested| {
            token_request::validate_token_request("n", &[], requested).map(|ok| ok.ttl_secs)
        };
        assert_eq!(ttl(None).unwrap(), DEFAULT_TOKEN_TTL_SECS);
        assert_eq!(ttl(Some(1)).unwrap(), 1);
        assert_eq!(ttl(Some(MAX_TOKEN_TTL_SECS)).unwrap(), MAX_TOKEN_TTL_SECS);
        for bad in [0, -1, MAX_TOKEN_TTL_SECS + 1, i64::MAX, i64::MIN] {
            let (status, body) = token_request_refused(ttl(Some(bad)).unwrap_err());
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert_eq!(body.0["code"], 400);
        }
    }

    fn claims(tenant: &str, sub: &str, admin: bool) -> JwtClaims {
        JwtClaims {
            tenant_id: tenant.to_string(),
            is_admin: admin,
            ..JwtClaims {
                sub: sub.to_string(),
                ..superadmin_claims()
            }
        }
    }

    async fn repo_with_user_in(tenant: &str) -> (SqlUserRepository, String) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../../db/migrations/sqlite/016_users.up.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let repo = SqlUserRepository::new(pool);
        // The first user of a tenant is its admin; the user returned is a member after it.
        for email in ["first@example.com", "u@example.com"] {
            repo.get_or_create_by_email(&GetOrCreateByEmailRequest {
                email: email.to_string(),
                tenant_id: tenant.to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        }
        let (user, _) = repo
            .get_or_create_by_email(&GetOrCreateByEmailRequest {
                email: "u@example.com".to_string(),
                tenant_id: tenant.to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        (repo, user.user_id)
    }

    #[test]
    fn only_the_synthetic_claims_are_the_system_scope() {
        assert!(caller_context(&superadmin_claims()).is_system_admin());
        let tenant_admin = caller_context(&claims("t1", "admin", true));
        assert!(tenant_admin.is_admin() && !tenant_admin.is_system_admin());
    }

    #[tokio::test]
    async fn a_tenant_admin_cannot_mint_for_another_tenant() {
        let (repo, user_b) = repo_with_user_in("tenant-b").await;
        let admin_a = claims("tenant-a", "admin-a", true);

        let by_tenant = token_subject(&repo, &admin_a, None, Some("tenant-b")).await;
        assert_eq!(by_tenant.unwrap_err().0, StatusCode::FORBIDDEN);

        let by_user = token_subject(&repo, &admin_a, Some(&user_b), None).await;
        assert_eq!(by_user.unwrap_err().0, StatusCode::NOT_FOUND);

        let by_both = token_subject(&repo, &admin_a, Some(&user_b), Some("tenant-b")).await;
        assert_eq!(by_both.unwrap_err().0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_non_admin_can_only_mint_for_itself() {
        let (repo, user_a) = repo_with_user_in("tenant-a").await;
        let member = claims("tenant-a", "member", false);

        let other = token_subject(&repo, &member, Some(&user_a), None).await;
        assert_eq!(other.unwrap_err().0, StatusCode::FORBIDDEN);

        let own = token_subject(&repo, &member, None, None).await.unwrap();
        assert_eq!(
            own,
            TokenSubject {
                user_id: "member".to_string(),
                tenant_id: "tenant-a".to_string(),
                is_admin: false,
                target_grant: None,
            }
        );
    }

    #[tokio::test]
    async fn a_tenant_admin_mints_for_a_user_of_its_tenant_with_that_users_privilege() {
        let (repo, user_a) = repo_with_user_in("tenant-a").await;
        let admin_a = claims("tenant-a", "admin-a", true);

        let subject = token_subject(&repo, &admin_a, Some(&user_a), None)
            .await
            .unwrap();
        assert_eq!(
            (subject.user_id, subject.tenant_id),
            (user_a, "tenant-a".to_string())
        );
        assert!(
            !subject.is_admin,
            "the token is not more privileged than its (non-admin) user"
        );
        assert_eq!(subject.target_grant, Some((vec![], false)));
    }

    #[tokio::test]
    async fn the_system_scope_mints_for_any_tenant() {
        let (repo, user_b) = repo_with_user_in("tenant-b").await;

        let subject = token_subject(&repo, &superadmin_claims(), Some(&user_b), None)
            .await
            .unwrap();
        assert_eq!(
            (subject.user_id, subject.tenant_id),
            (user_b, "tenant-b".to_string())
        );
    }

    async fn user_with(state: &AuthRouteState, email: &str, allowed: &[&str]) -> String {
        let (user, _) = state
            .user_repo
            .get_or_create_by_email(&GetOrCreateByEmailRequest {
                email: email.to_string(),
                tenant_id: "tenant-a".to_string(),
                allowed_namespaces: allowed.iter().map(|n| n.to_string()).collect(),
                ..Default::default()
            })
            .await
            .unwrap();
        user.user_id
    }

    fn minter(sub: &str, admin: bool, namespaces: &[&str]) -> JwtClaims {
        JwtClaims {
            namespaces: namespaces.iter().map(|n| n.to_string()).collect(),
            ..claims("tenant-a", sub, admin)
        }
    }

    /// Mints through the same validation and minting steps the POST handler runs.
    async fn mint(
        state: &AuthRouteState,
        caller: &JwtClaims,
        body: Value,
    ) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
        let body: CreateTokenRequest = serde_json::from_value(body).unwrap();
        let request = validate_token_request(state, &body)?;
        mint_api_token(state, caller, &body, request).await
    }

    fn signed_namespaces(
        key: &plexspaces_grpc_middleware::JwtKeyPair,
        minted: &Value,
    ) -> Vec<String> {
        let token = minted["token"].as_str().unwrap();
        plexspaces_grpc_middleware::validate_jwt_token_with_keypair(key, token)
            .unwrap()
            .namespaces
    }

    #[tokio::test]
    async fn a_minted_token_stores_and_signs_the_requested_namespaces_sorted() {
        let key = crate::http_gateway::test_support::test_key();
        let state = auth_route_state(&key).await;
        let sub = user_with(&state, "m@example.com", &[]).await;

        let Json(minted) = mint(
            &state,
            &minter(&sub, false, &["a", "b", "c"]),
            serde_json::json!({ "name": "ci", "namespaces": ["b", "a", "b"] }),
        )
        .await
        .unwrap();

        assert_eq!(minted["namespaces"], serde_json::json!(["a", "b"]));
        assert_eq!(
            signed_namespaces(&key, &minted),
            vec!["a".to_string(), "b".to_string()]
        );
        let (stored, _) = state.token_repo.list_for_user(&sub, 0, 10).await.unwrap();
        assert_eq!(stored[0].namespaces, vec!["a".to_string(), "b".to_string()]);
    }

    #[tokio::test]
    async fn a_token_requesting_no_namespaces_reaches_none() {
        let key = crate::http_gateway::test_support::test_key();
        let state = auth_route_state(&key).await;
        let sub = user_with(&state, "m@example.com", &[]).await;

        let Json(minted) = mint(
            &state,
            &minter(&sub, false, &["a"]),
            serde_json::json!({ "name": "ci" }),
        )
        .await
        .unwrap();

        assert!(signed_namespaces(&key, &minted).is_empty());
    }

    #[tokio::test]
    async fn minting_more_namespaces_than_the_caller_holds_is_forbidden() {
        let key = crate::http_gateway::test_support::test_key();
        let state = auth_route_state(&key).await;
        let sub = user_with(&state, "m@example.com", &[]).await;
        let caller = minter(&sub, false, &["a"]);

        for requested in [serde_json::json!(["b"]), serde_json::json!(["a", "*"])] {
            let denied = mint(
                &state,
                &caller,
                serde_json::json!({ "name": "ci", "namespaces": requested }),
            )
            .await
            .unwrap_err();
            assert_eq!(denied.0, StatusCode::FORBIDDEN, "{requested}");
        }
        let (stored, _) = state.token_repo.list_for_user(&sub, 0, 10).await.unwrap();
        assert!(stored.is_empty(), "a refused request leaves no token row");
    }

    #[tokio::test]
    async fn malformed_namespace_entries_are_a_bad_request() {
        let key = crate::http_gateway::test_support::test_key();
        let state = auth_route_state(&key).await;
        let sub = user_with(&state, "m@example.com", &[]).await;

        for bad in ["a/b", ""] {
            let rejected = mint(
                &state,
                &minter(&sub, true, &[]),
                serde_json::json!({ "name": "ci", "namespaces": [bad] }),
            )
            .await
            .unwrap_err();
            assert_eq!(rejected.0, StatusCode::BAD_REQUEST, "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_tenant_admin_may_mint_the_wildcard_and_a_wildcard_holder_too() {
        let key = crate::http_gateway::test_support::test_key();
        let state = auth_route_state(&key).await;
        let sub = user_with(&state, "m@example.com", &[]).await;

        for caller in [minter(&sub, true, &[]), minter(&sub, false, &["*"])] {
            let Json(minted) = mint(
                &state,
                &caller,
                serde_json::json!({ "name": "ci", "namespaces": ["*"] }),
            )
            .await
            .unwrap();
            assert_eq!(signed_namespaces(&key, &minted), vec!["*".to_string()]);
        }
    }

    #[tokio::test]
    async fn a_token_minted_for_another_user_is_capped_by_that_users_namespaces() {
        let key = crate::http_gateway::test_support::test_key();
        let state = auth_route_state(&key).await;
        let admin = user_with(&state, "admin@example.com", &[]).await;
        let target = user_with(&state, "t@example.com", &["a"]).await;
        let caller = minter(&admin, true, &[]);

        let over = mint(
            &state,
            &caller,
            serde_json::json!({ "name": "ci", "user_id": target, "namespaces": ["b"] }),
        )
        .await
        .unwrap_err();
        assert_eq!(over.0, StatusCode::FORBIDDEN);

        let Json(minted) = mint(
            &state,
            &caller,
            serde_json::json!({ "name": "ci", "user_id": target, "namespaces": ["a"] }),
        )
        .await
        .unwrap();
        assert_eq!(signed_namespaces(&key, &minted), vec!["a".to_string()]);
    }

    /// The auth routes behind the auth middleware with authentication on (the stub locator
    /// reports it on), over in-memory user and tenant tables.
    async fn guarded_auth_router(
        key: &Arc<plexspaces_grpc_middleware::JwtKeyPair>,
        with_layer: bool,
    ) -> Router {
        use crate::http_gateway::test_support::{behind_auth, gateway_state, FixedRevocation};
        use plexspaces_services::user_service::SqlTenantRepository;

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for migration in [
            include_str!("../../../../db/migrations/sqlite/016_users.up.sql"),
            include_str!("../../../../db/migrations/sqlite/017_tenants.up.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        let router = auth_router(AuthRouteState {
            user_repo: Arc::new(SqlUserRepository::new(pool.clone())),
            tenant_repo: Arc::new(SqlTenantRepository::new(pool, true)),
            token_repo: Arc::new(FixedRevocation(Ok(false))),
            service_locator: Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            oidc: None,
            jwt_key_pair: Some(key.clone()),
        });
        if with_layer {
            behind_auth(router, gateway_state(Some(key.clone()), Ok(false)))
        } else {
            router
        }
    }

    /// Statuses of the users and tenants routes for the `Authorization` value `authorization`.
    async fn directory_statuses(router: &Router, authorization: Option<&str>) -> Vec<StatusCode> {
        use crate::http_gateway::test_support::{request, status_of};
        let mut statuses = Vec::new();
        for route in [policy_gate::AUTH_USERS.path, policy_gate::AUTH_TENANTS.path] {
            statuses
                .push(status_of(router.clone(), request("GET", route, authorization, None)).await);
        }
        statuses
    }

    #[tokio::test]
    async fn the_users_and_tenants_routes_follow_their_tenant_admin_rows() {
        use crate::http_gateway::test_support::{bearer, test_key};
        let key = test_key();
        let router = guarded_auth_router(&key, true).await;

        assert_eq!(
            directory_statuses(&router, None).await,
            vec![StatusCode::UNAUTHORIZED; 2]
        );
        let member = bearer(&key, false);
        assert_eq!(
            directory_statuses(&router, Some(&member)).await,
            vec![StatusCode::FORBIDDEN; 2]
        );
        let admin = bearer(&key, true);
        assert_eq!(
            directory_statuses(&router, Some(&admin)).await,
            vec![StatusCode::OK; 2]
        );
    }

    #[tokio::test]
    async fn logout_through_the_assembled_router_clears_the_cookie_with_or_without_a_token() {
        use crate::http_gateway::test_support::{bearer, request, test_key};
        use tower::ServiceExt;
        let key = test_key();
        let router = guarded_auth_router(&key, true).await;
        let valid = bearer(&key, false);
        for authorization in [None, Some("Bearer not-a-token"), Some(valid.as_str())] {
            let req = request("POST", policy_gate::AUTH_LOGOUT.path, authorization, None);
            let response = router.clone().oneshot(req).await.unwrap();

            assert_eq!(
                response.status(),
                StatusCode::SEE_OTHER,
                "{authorization:?}"
            );
            assert_eq!(
                response.headers()["location"],
                "/dashboard",
                "{authorization:?}"
            );
            let cookie = response.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .to_string();
            assert!(cookie.starts_with("plexspaces_token=;"), "{cookie}");
            assert!(
                cookie.contains("Max-Age=0") && cookie.contains("HttpOnly"),
                "{cookie}"
            );
        }
        // Only the POST is public: a GET needs a token like any other route, and with one it
        // finds no GET handler.
        let get = request("GET", policy_gate::AUTH_LOGOUT.path, None, None);
        assert_eq!(
            router.clone().oneshot(get).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let get = request("GET", policy_gate::AUTH_LOGOUT.path, Some(&valid), None);
        assert_eq!(
            router.oneshot(get).await.unwrap().status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[tokio::test]
    async fn without_the_layer_the_directory_routes_fail_closed() {
        use crate::http_gateway::test_support::{bearer, test_key};
        let key = test_key();
        let router = guarded_auth_router(&key, false).await;
        let admin = bearer(&key, true);

        assert_eq!(
            directory_statuses(&router, Some(&admin)).await,
            vec![StatusCode::UNAUTHORIZED; 2]
        );
    }
}
