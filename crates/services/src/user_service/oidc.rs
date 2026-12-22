// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! OIDC authentication logic for dashboard OAuth login.
//!
//! ## Flow
//! 1. GET /api/v1/auth/oidc/login → redirect to OIDC provider
//! 2. GET /api/v1/auth/oidc/callback?code=...&state=... → exchange code, get user, issue JWT
//!
//! ## Design
//! All OIDC logic lives here as plain async functions that operate on `Arc<OidcState>`.
//! Route mounting is handled by the `auth_routes` module in the node crate — this module
//! has no dependency on axum routing primitives (no `Router`, no `with_state`).
//! This keeps the service layer independent of the HTTP framework's routing DSL.

use axum::response::{IntoResponse, Redirect, Response};
use plexspaces_proto::security::v1::{GetOrCreateByEmailRequest, OidcConfig};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::repository::UserRepository;
use super::tenant_repository::TenantRepository;

// ─── Internal data structures ─────────────────────────────────────────────────

/// OIDC discovery document (subset of fields we need).
#[derive(Debug, Clone, Deserialize)]
struct OidcDiscovery {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    userinfo_endpoint: String,
    issuer: String,
}

/// Token response from OIDC provider.
#[derive(Debug, Deserialize)]
// Only `access_token` is read (to call userinfo); `id_token` and `token_type` document the
// provider's response shape and are never consulted.
#[allow(dead_code)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    token_type: String,
}

/// UserInfo response (standard OIDC claims).
#[derive(Debug, Deserialize)]
struct UserInfo {
    sub: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    picture: String,
    #[serde(flatten)]
    extra: std::collections::HashMap<String, serde_json::Value>,
}

// ─── Public state ─────────────────────────────────────────────────────────────

/// Shared state for OIDC flows. Constructed once at node startup by `build_oidc_state`.
pub struct OidcState {
    discovery: OidcDiscovery,
    http_client: reqwest::Client,
    /// The operator's OIDC settings.
    pub config: OidcConfig,
    user_repo: Arc<dyn UserRepository>,
    tenant_repo: Arc<dyn TenantRepository>,
    jwt_key_pair: Arc<plexspaces_grpc_middleware::JwtKeyPair>,
    /// CSRF state tokens pending callback validation. Maps state → creation time (for TTL).
    pending_states: Arc<RwLock<std::collections::HashMap<String, u64>>>,
}

/// Construct an `OidcState` from configuration, performing the OIDC discovery fetch.
///
/// Returns `Err(OidcError::NotConfigured)` when OIDC is disabled or incompletely configured.
/// Returns `Err(OidcError::Discovery)` when the discovery URL cannot be fetched.
pub async fn build_oidc_state(
    config: &OidcConfig,
    user_repo: Arc<dyn UserRepository>,
    tenant_repo: Arc<dyn TenantRepository>,
    jwt_key_pair: Arc<plexspaces_grpc_middleware::JwtKeyPair>,
) -> Result<Arc<OidcState>, OidcError> {
    if !config.enabled || config.discovery_url.is_empty() || config.client_id.is_empty() {
        return Err(OidcError::NotConfigured);
    }

    let http_client = reqwest::ClientBuilder::new()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| OidcError::Configuration(format!("HTTP client build failed: {}", e)))?;

    let discovery: OidcDiscovery = http_client
        .get(&config.discovery_url)
        .send()
        .await
        .map_err(|e| OidcError::Discovery(format!("Discovery fetch failed: {}", e)))?
        .json()
        .await
        .map_err(|e| OidcError::Discovery(format!("Discovery parse failed: {}", e)))?;

    Ok(Arc::new(OidcState {
        discovery,
        http_client,
        config: config.clone(),
        user_repo,
        tenant_repo,
        jwt_key_pair,
        pending_states: Arc::new(RwLock::new(std::collections::HashMap::new())),
    }))
}

// ─── Public request params ────────────────────────────────────────────────────

/// Query parameters for the OIDC callback.
#[derive(Debug, Deserialize)]
pub struct OidcCallbackParams {
    /// One-time authorization code from the identity provider.
    pub code: String,
    /// CSRF state echoed back; must match one issued by the login redirect.
    pub state: String,
}

// ─── Public request handlers ─────────────────────────────────────────────────

/// Handle `GET /api/v1/auth/oidc/login` — generate CSRF state and redirect to OIDC provider.
pub async fn handle_login(oidc: Arc<OidcState>) -> Response {
    let csrf_state = ulid::Ulid::new().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    {
        let mut states = oidc.pending_states.write().await;
        // Evict states older than 5 minutes + cap at 1000 to prevent memory DoS.
        states.retain(|_, created_at| now.saturating_sub(*created_at) < 300);
        if states.len() > 1000 {
            states.clear();
        }
        states.insert(csrf_state.clone(), now);
    }

    let scopes = if oidc.config.scopes.is_empty() {
        "openid email profile".to_string()
    } else {
        oidc.config.scopes.join(" ")
    };

    let redirect_uri = if oidc.config.redirect_uri.is_empty() {
        "/api/v1/auth/oidc/callback".to_string()
    } else {
        oidc.config.redirect_uri.clone()
    };

    let auth_url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}",
        oidc.discovery.authorization_endpoint,
        urlencoding::encode(&oidc.config.client_id),
        urlencoding::encode(&redirect_uri),
        urlencoding::encode(&scopes),
        urlencoding::encode(&csrf_state),
    );

    Redirect::temporary(&auth_url).into_response()
}

/// Handle `GET /api/v1/auth/oidc/callback` — exchange code, persist user, issue session JWT.
pub async fn handle_callback(oidc: Arc<OidcState>, params: OidcCallbackParams) -> Response {
    match do_callback(oidc, params).await {
        Ok(response) => response,
        Err(e) => e.into_response(),
    }
}

// ─── Callback implementation ─────────────────────────────────────────────────

async fn do_callback(
    oidc: Arc<OidcState>,
    params: OidcCallbackParams,
) -> Result<Response, OidcCallbackError> {
    // Validate CSRF state — prevents cross-site request forgery on callback.
    oidc.pending_states
        .write()
        .await
        .remove(&params.state)
        .ok_or(OidcCallbackError::InvalidState)?;

    let token_response = exchange_code_for_token(&oidc, &params.code).await?;
    let user_info = fetch_user_info(&oidc, &token_response.access_token).await?;

    if user_info.email.is_empty() {
        return Err(OidcCallbackError::MissingEmail);
    }

    let (tenant_id, user) = provision_user(&oidc, &user_info).await?;

    let is_admin = user.admin
        || (!oidc.config.admin_groups.is_empty()
            && user
                .groups
                .iter()
                .any(|g| oidc.config.admin_groups.contains(g)));

    let jwt_claims = plexspaces_grpc_middleware::JwtClaims {
        sub: user.user_id.clone(),
        exp: chrono::Utc::now().timestamp() + 3600,
        iat: chrono::Utc::now().timestamp(),
        iss: "plexspaces".to_string(),
        aud: vec![],
        tenant_id: tenant_id.to_string(),
        roles: user.roles.clone(),
        groups: user.groups.clone(),
        is_admin,
        namespaces: login_namespaces(&oidc.config, &user),
        ..Default::default()
    };

    let token = plexspaces_grpc_middleware::sign_jwt_with_keypair(&oidc.jwt_key_pair, &jwt_claims)
        .map_err(|e| OidcCallbackError::JwtCreation(e.to_string()))?;

    metrics::counter!("plexspaces_auth_logins_total", "status" => "oidc_success").increment(1);
    tracing::info!(
        email = %user_info.email,
        tenant_id = %tenant_id,
        admin = %is_admin,
        "auth.oidc.login.success"
    );

    Ok(session_redirect(&oidc, &token))
}

/// Namespaces of a login token: the user's `allowed_namespaces` united with the namespaces
/// mapped from each of the user's groups by `group_namespaces`, sorted and deduplicated.
///
/// Design decision: computed at every login and never stored, so removing a group mapping or a
/// user's group takes effect at the next login and the user row stays the only persisted
/// grant. Rejected alternative: persisting the union on the user row, which would make a
/// revoked mapping outlive its config entry.
fn login_namespaces(
    config: &OidcConfig,
    user: &plexspaces_proto::security::v1::User,
) -> Vec<String> {
    let mut union: std::collections::BTreeSet<String> =
        user.allowed_namespaces.iter().cloned().collect();
    for group in &user.groups {
        if let Some(mapped) = config.group_namespaces.get(group) {
            union.extend(mapped.namespaces.iter().cloned());
        }
    }
    union.into_iter().collect()
}

/// Exchanges the authorization code for the provider's tokens.
async fn exchange_code_for_token(
    oidc: &OidcState,
    code: &str,
) -> Result<TokenResponse, OidcCallbackError> {
    let client_secret = if oidc.config.client_secret.is_empty() {
        std::env::var("PLEXSPACES_OIDC_CLIENT_SECRET").map_err(|_| {
            OidcCallbackError::TokenExchange("OIDC client secret not configured".into())
        })?
    } else {
        oidc.config.client_secret.clone()
    };

    let redirect_uri = if oidc.config.redirect_uri.is_empty() {
        "/api/v1/auth/oidc/callback".to_string()
    } else {
        oidc.config.redirect_uri.clone()
    };

    let token_http_response = oidc
        .http_client
        .post(&oidc.discovery.token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", &oidc.config.client_id),
            ("client_secret", &client_secret),
            ("redirect_uri", &redirect_uri),
        ])
        .send()
        .await
        .map_err(|e| OidcCallbackError::TokenExchange(e.to_string()))?;

    let status = token_http_response.status();
    let body_text = token_http_response
        .text()
        .await
        .map_err(|e| OidcCallbackError::TokenExchange(e.to_string()))?;

    if !status.is_success() {
        return Err(OidcCallbackError::TokenExchange(format!(
            "provider returned HTTP {}: {}",
            status.as_u16(),
            body_text
        )));
    }

    serde_json::from_str(&body_text)
        .map_err(|e| OidcCallbackError::TokenExchange(format!("{}: {}", e, body_text)))
}

async fn fetch_user_info(
    oidc: &OidcState,
    access_token: &str,
) -> Result<UserInfo, OidcCallbackError> {
    oidc.http_client
        .get(&oidc.discovery.userinfo_endpoint)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| OidcCallbackError::ClaimVerification(e.to_string()))?
        .json()
        .await
        .map_err(|e| OidcCallbackError::ClaimVerification(e.to_string()))
}

/// Creates the tenant and user records on first login and returns the tenant id and the user.
async fn provision_user(
    oidc: &OidcState,
    user_info: &UserInfo,
) -> Result<(String, plexspaces_proto::security::v1::User), OidcCallbackError> {
    // Resolve the tenant slug from OIDC claims (or fall back to config default).
    let tenant_slug = if !oidc.config.tenant_claim.is_empty() {
        user_info
            .extra
            .get(&oidc.config.tenant_claim)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&oidc.config.default_tenant_id)
            .to_string()
    } else {
        oidc.config.default_tenant_id.clone()
    };

    // Ensure the tenant record exists before creating the user (tenant is the parent).
    let (tenant, _) = oidc
        .tenant_repo
        .get_or_create_by_slug(&tenant_slug, &tenant_slug)
        .await
        .map_err(|e| OidcCallbackError::UserCreation(format!("tenant create failed: {e}")))?;

    let tenant_id = tenant.tenant_id;

    let (user, _created) = oidc
        .user_repo
        .get_or_create_by_email(&GetOrCreateByEmailRequest {
            request_id: ulid::Ulid::new().to_string(),
            email: user_info.email.clone(),
            tenant_id: tenant_id.clone(),
            display_name: user_info.name.clone(),
            avatar_url: user_info.picture.clone(),
            provider: oidc.discovery.issuer.clone(),
            provider_sub: user_info.sub.clone(),
            roles: vec![],
            groups: vec![],
            allowed_namespaces: vec![],
        })
        .await
        .map_err(|e| OidcCallbackError::UserCreation(e.to_string()))?;

    Ok((tenant_id, user))
}

/// Redirects to the dashboard with the session JWT in a cookie.
fn session_redirect(oidc: &OidcState, token: &str) -> Response {
    // Set JWT as HttpOnly+SameSite cookie to prevent token leakage.
    // Include Secure flag only when redirect_uri uses HTTPS (not localhost dev).
    let is_secure = oidc.config.redirect_uri.starts_with("https://");
    let secure_flag = if is_secure { "; Secure" } else { "" };
    let samesite = if is_secure { "Strict" } else { "Lax" };
    let cookie = format!(
        "plexspaces_token={}; Path=/; HttpOnly; SameSite={}; Max-Age=3600{}",
        token, samesite, secure_flag
    );
    redirect_to_dashboard_with_cookie(cookie)
}

/// The redirect response; a cookie that is not a valid header value (a token with a control
/// character) is a 500, not a panic in the request task.
fn redirect_to_dashboard_with_cookie(cookie: String) -> Response {
    Response::builder()
        .status(axum::http::StatusCode::FOUND)
        .header(axum::http::header::LOCATION, "/dashboard")
        .header(axum::http::header::SET_COOKIE, cookie)
        .body(axum::body::Body::empty())
        .unwrap_or_else(|_| {
            tracing::error!("session cookie is not a valid header value");
            axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })
}

// ─── Error types ──────────────────────────────────────────────────────────────

/// Failure while setting up OIDC at node start.
#[derive(Debug, thiserror::Error)]
pub enum OidcError {
    /// No OIDC settings were provided.
    #[error("OIDC not configured")]
    NotConfigured,
    /// The settings are invalid.
    #[error("Configuration error: {0}")]
    Configuration(String),
    /// Fetching or reading the provider's discovery document failed.
    #[error("Discovery error: {0}")]
    Discovery(String),
}

impl std::fmt::Display for OidcCallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidState => write!(f, "Invalid CSRF state"),
            Self::TokenExchange(e) => write!(f, "Token exchange failed: {e}"),
            Self::ClaimVerification(e) => write!(f, "Claim verification failed: {e}"),
            Self::MissingEmail => write!(f, "Email claim missing from OIDC token"),
            Self::UserCreation(e) => write!(f, "User creation failed: {e}"),
            Self::JwtCreation(e) => write!(f, "JWT creation failed: {e}"),
        }
    }
}

/// Failure while handling the OIDC callback; each maps to an HTTP error response.
#[derive(Debug)]
pub enum OidcCallbackError {
    /// The CSRF state is unknown or expired.
    InvalidState,
    /// The provider's token endpoint rejected the code.
    TokenExchange(String),
    /// The ID token's signature or claims did not verify.
    ClaimVerification(String),
    /// The ID token carries no email claim.
    MissingEmail,
    /// Creating or loading the local user or tenant failed.
    UserCreation(String),
    /// Signing the PlexSpaces session JWT failed.
    JwtCreation(String),
}

impl IntoResponse for OidcCallbackError {
    fn into_response(self) -> axum::response::Response {
        metrics::counter!("plexspaces_auth_logins_total", "status" => "oidc_failed").increment(1);
        tracing::warn!(error = %self, "auth.oidc.login.failed");

        match &self {
            Self::InvalidState | Self::TokenExchange(_) => {
                // Stale/replayed authorization codes or CSRF mismatch — redirect back to
                // login so the user gets a fresh flow instead of seeing a bare error page.
                // Decision: these two are made by the caller's `state` and `code`, so they count
                // toward the failed-auth limiter; provider and server faults do not.
                // docs/security.md, "Failed-auth limiter".
                let mut response = Redirect::temporary("/api/v1/auth/oidc/login").into_response();
                response
                    .extensions_mut()
                    .insert(plexspaces_common::CountedAuthFailure);
                response
            }
            Self::ClaimVerification(_) => (
                axum::http::StatusCode::UNAUTHORIZED,
                "Token verification failed",
            )
                .into_response(),
            Self::MissingEmail => (
                axum::http::StatusCode::BAD_REQUEST,
                "Email claim missing from token",
            )
                .into_response(),
            Self::UserCreation(_) => (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "User creation failed",
            )
                .into_response(),
            Self::JwtCreation(_) => (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "JWT creation failed",
            )
                .into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::security::v1::{NamespaceList, User};

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    fn config_with(mappings: &[(&str, &[&str])]) -> OidcConfig {
        OidcConfig {
            group_namespaces: mappings
                .iter()
                .map(|(group, namespaces)| {
                    (
                        group.to_string(),
                        NamespaceList {
                            namespaces: strings(namespaces),
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    fn user(groups: &[&str], allowed: &[&str]) -> User {
        User {
            groups: strings(groups),
            allowed_namespaces: strings(allowed),
            ..Default::default()
        }
    }

    #[test]
    fn a_valid_cookie_redirects_to_the_dashboard() {
        let response =
            redirect_to_dashboard_with_cookie("plexspaces_token=abc; Path=/".to_string());
        assert_eq!(response.status(), axum::http::StatusCode::FOUND);
        assert_eq!(
            response.headers()[axum::http::header::LOCATION],
            "/dashboard"
        );
    }

    #[test]
    fn a_cookie_that_is_not_a_valid_header_value_is_a_server_error_not_a_panic() {
        let response = redirect_to_dashboard_with_cookie("plexspaces_token=a\nb".to_string());
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn login_namespaces_unite_user_row_and_group_mappings_sorted_and_deduplicated() {
        let config = config_with(&[
            ("devs", &["b", "a"]),
            ("ops", &["c", "a"]),
            ("other", &["z"]),
        ]);
        let got = login_namespaces(&config, &user(&["ops", "devs"], &["d", "a"]));
        assert_eq!(got, strings(&["a", "b", "c", "d"]));
    }

    #[test]
    fn login_namespaces_are_empty_without_row_grant_or_mapped_group() {
        let config = config_with(&[("devs", &["a"])]);
        assert!(login_namespaces(&config, &user(&["unmapped"], &[])).is_empty());
        assert!(login_namespaces(&OidcConfig::default(), &user(&["devs"], &[])).is_empty());
    }

    #[test]
    fn only_failures_made_by_the_callers_state_and_code_count_against_the_limiter() {
        use plexspaces_common::CountedAuthFailure;
        let counted = |error: OidcCallbackError| {
            error
                .into_response()
                .extensions()
                .get::<CountedAuthFailure>()
                .is_some()
        };
        assert!(counted(OidcCallbackError::InvalidState));
        assert!(counted(OidcCallbackError::TokenExchange("bad code".into())));
        assert!(!counted(OidcCallbackError::ClaimVerification("x".into())));
        assert!(!counted(OidcCallbackError::MissingEmail));
        assert!(!counted(OidcCallbackError::UserCreation("x".into())));
        assert!(!counted(OidcCallbackError::JwtCreation("x".into())));
    }

    #[test]
    fn a_mapped_wildcard_is_kept_as_an_entry() {
        let config = config_with(&[("admins", &["*"])]);
        assert_eq!(
            login_namespaces(&config, &user(&["admins"], &["a"])),
            strings(&["*", "a"])
        );
    }
}
