// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! # AuthInterceptor - JWT Authentication & RBAC
//!
//! ## Purpose
//! Validates JWT tokens and enforces RBAC policies for gRPC requests.
//!
//! Library building block: the node does not wire this interceptor (its gRPC auth is
//! `plexspaces_node::grpc_auth`, ES256 user tokens plus node tokens).
//!
//! ## Features
//! - JWT token validation (ES256 only, the same rules as the node's user tokens)
//! - Role-Based Access Control (RBAC)
//! - Service/method-level permissions
//! - Optional permissive mode (allow unauthenticated)
//!
//! ## Configuration
//! Uses proto `AuthMiddlewareConfig`:
//! - `jwt_key`: ES256 public key, either inline PEM or the path of a PEM file
//! - `rbac`: Role definitions and user assignments
//! - `allow_unauthenticated`: Permissive mode flag

use crate::chain::{Interceptor, InterceptorError};
use crate::jwt::{validate_es256_token, JwtClaims, IDENTITY_HEADERS};
use async_trait::async_trait;
use jsonwebtoken::DecodingKey;
use plexspaces_proto::grpc::v1::{
    AuthMethod, AuthMiddlewareConfig, InterceptorDecision, InterceptorRequest, InterceptorResponse,
    InterceptorResult,
};
use std::fs;

/// Headers a client could use to claim a peer identity. Identity comes only from the
/// verified certificate in `InterceptorRequest.peer_certificate`, so these are always removed.
const PEER_IDENTITY_HEADERS: [&str; 4] = [
    "x-peer-service-id",
    "x-peer-certificate",
    "x-forwarded-client-cert",
    "x-client-cert",
];

/// Marks every client-supplied peer identity header for removal (empty value = remove).
fn strip_peer_headers(mut result: InterceptorResult) -> InterceptorResult {
    for name in PEER_IDENTITY_HEADERS {
        result
            .modified_headers
            .entry(name.to_string())
            .or_default();
    }
    result
}

/// JWT Authentication Interceptor
///
/// ## Purpose
/// Validates JWT tokens from `authorization` header and enforces RBAC policies.
///
/// ## Design
/// - Extracts JWT from "Bearer <token>" header
/// - Verifies the ES256 signature with the configured public key
/// - Checks expiration (exp claim)
/// - Enforces RBAC if configured
///
/// ## Proto Integration
/// - Config: `AuthMiddlewareConfig` from proto
/// - RBAC: Uses proto `RbacConfig`
pub struct AuthInterceptor {
    config: AuthMiddlewareConfig,
    /// ES256 public key; present exactly when the method is JWT.
    decoding_key: Option<DecodingKey>,
    mtls_trusted_services: std::collections::HashSet<String>,
}

impl AuthInterceptor {
    /// Create AuthInterceptor from proto config
    ///
    /// ## Arguments
    /// * `config` - Proto `AuthMiddlewareConfig` with JWT key and RBAC rules
    ///
    /// ## Returns
    /// Configured interceptor ready to validate requests
    ///
    /// ## Errors
    /// - Invalid JWT key format
    /// - Unreadable public key file
    pub fn new(config: AuthMiddlewareConfig) -> Result<Self, InterceptorError> {
        let decoding_key = if config.method == AuthMethod::AuthMethodJwt as i32 {
            Some(Self::load_decoding_key(&config.jwt_key)?)
        } else {
            None
        };

        // Build trusted services set for mTLS
        let mtls_trusted_services: std::collections::HashSet<String> =
            config.mtls_trusted_services.iter().cloned().collect();

        Ok(Self {
            config,
            decoding_key,
            mtls_trusted_services,
        })
    }

    /// Load the ES256 public key named by `AuthMiddlewareConfig.jwt_key`.
    ///
    /// ## Arguments
    /// * `key_str` - Inline PEM (starts with `-----BEGIN`) or the path of a PEM file
    ///
    /// ## Errors
    /// An empty value, an unreadable file, or a PEM that is not an EC public key.
    fn load_decoding_key(key_str: &str) -> Result<DecodingKey, InterceptorError> {
        let invalid = |reason: String| InterceptorError::AuthenticationFailed(reason);
        let key_str = key_str.trim();
        if key_str.is_empty() {
            return Err(invalid(
                "jwt_key is required for the JWT method (ES256 public key PEM or file path)"
                    .to_string(),
            ));
        }
        let pem = if key_str.starts_with("-----BEGIN") {
            key_str.as_bytes().to_vec()
        } else {
            fs::read(key_str)
                .map_err(|e| invalid(format!("Failed to read public key file {key_str}: {e}")))?
        };
        DecodingKey::from_ec_pem(&pem)
            .map_err(|e| invalid(format!("Invalid ES256 public key: {e}")))
    }

    /// Extract JWT token from authorization header
    ///
    /// ## Arguments
    /// * `headers` - Request headers map
    ///
    /// ## Returns
    /// JWT token string (without "Bearer " prefix)
    ///
    /// ## Header Format
    /// `authorization: Bearer <token>`
    fn extract_token(headers: &std::collections::HashMap<String, String>) -> Option<String> {
        headers
            .get("authorization")
            .and_then(|auth| auth.strip_prefix("Bearer ").map(|s| s.to_string()))
    }

    /// Validate JWT token
    ///
    /// ## Arguments
    /// * `token` - JWT token string
    ///
    /// ## Returns
    /// Validated JWT claims
    ///
    /// ## Validates
    /// - Signature (ES256, algorithm fixed by the validator)
    /// - Expiration (exp claim)
    /// - Node tokens, an empty `tenant_id` and a reserved or malformed `tenant_id` are rejected
    ///   (same rules as the node's validators)
    fn validate_jwt(&self, token: &str) -> Result<JwtClaims, InterceptorError> {
        let decoding_key = self.decoding_key.as_ref().ok_or_else(|| {
            InterceptorError::AuthenticationFailed("JWT decoding key not configured".to_string())
        })?;
        let claims = validate_es256_token(decoding_key, token)
            .map_err(InterceptorError::AuthenticationFailed)?;
        plexspaces_common::validate_tenant_name(&claims.tenant_id, true).map_err(|e| {
            InterceptorError::AuthenticationFailed(format!("invalid tenant_id: {e}"))
        })?;
        Ok(claims)
    }

    /// Check RBAC permissions
    ///
    /// ## Arguments
    /// * `claims` - Validated JWT claims with roles
    /// * `method` - gRPC method path (e.g., "/ActorService/SpawnActor")
    ///
    /// ## Returns
    /// `Ok(())` if permitted, error otherwise
    ///
    /// ## Logic
    /// 1. Extract service and method from path
    /// 2. For each user role, check if role has permission
    /// 3. Allow if ANY role grants access
    fn check_rbac(&self, claims: &JwtClaims, method: &str) -> Result<(), InterceptorError> {
        let rbac = match &self.config.rbac {
            Some(r) => r,
            None => return Ok(()), // No RBAC configured, allow
        };

        // Parse method: "/package.Service/Method" or "/Service/Method"
        let (service, method_name) = Self::parse_method(method);

        // Check if user has ANY role that grants access
        for role_name in &claims.roles {
            if let Some(role_perms) = rbac.roles.get(role_name) {
                // Check service permission
                if !role_perms.allowed_services.is_empty()
                    && !role_perms.allowed_services.contains(&service.to_string())
                {
                    continue; // This role doesn't grant service access
                }

                // Check method permission
                if !role_perms.allowed_methods.is_empty()
                    && !role_perms
                        .allowed_methods
                        .contains(&method_name.to_string())
                {
                    continue; // This role doesn't grant method access
                }

                // Role grants access
                return Ok(());
            }
        }

        // No role granted access
        Err(InterceptorError::AuthorizationFailed(format!(
            "User {} with roles {:?} not authorized for {}/{}",
            claims.sub, claims.roles, service, method_name
        )))
    }

    /// Parse gRPC method path
    ///
    /// ## Arguments
    /// * `method` - Full gRPC method path
    ///
    /// ## Returns
    /// (service_name, method_name) tuple
    ///
    /// ## Examples
    /// - `/plexspaces.actor.v1.ActorService/SpawnActor` → ("ActorService", "SpawnActor")
    /// - `/ActorService/SpawnActor` → ("ActorService", "SpawnActor")
    fn parse_method(method: &str) -> (&str, &str) {
        if let Some(slash_pos) = method.rfind('/') {
            let service_path = &method[1..slash_pos];
            let method_name = &method[slash_pos + 1..];

            let service_name = if let Some(dot_pos) = service_path.rfind('.') {
                &service_path[dot_pos + 1..]
            } else {
                service_path
            };

            (service_name, method_name)
        } else {
            ("unknown", method)
        }
    }

    /// Validate mTLS service identity
    ///
    /// ## Arguments
    /// * `service_ids` - Identities extracted from the verified peer certificate
    ///
    /// ## Logic
    /// 1. If the trusted services list is empty, any certificate holder is accepted
    /// 2. Otherwise at least one certificate identity must be in the list
    fn validate_mtls_service(&self, service_ids: &[String]) -> Result<(), InterceptorError> {
        if self.mtls_trusted_services.is_empty() {
            return Ok(());
        }
        if service_ids
            .iter()
            .any(|id| self.mtls_trusted_services.contains(id))
        {
            Ok(())
        } else {
            Err(InterceptorError::AuthenticationFailed(format!(
                "Service '{}' is not in trusted services list",
                service_ids.join(",")
            )))
        }
    }

    /// Extract the service identities a peer certificate asserts.
    ///
    /// ## Arguments
    /// * `peer_certificate` - PEM of the leaf certificate the TLS layer verified
    ///
    /// ## Returns
    /// The DNS subjectAltName entries. The subject common name is deliberately ignored
    /// (deprecated for service identity by RFC 6125).
    ///
    /// ## Security
    /// This only reads names out of the certificate. Chain and signature verification is the
    /// TLS layer's job; the PEM must come from the verified handshake, never from a header.
    fn extract_service_ids_from_certificate(
        peer_certificate: &str,
    ) -> Result<Vec<String>, InterceptorError> {
        let invalid = |reason: String| {
            InterceptorError::AuthenticationFailed(format!("Invalid peer certificate: {reason}"))
        };
        let der = rustls_pemfile::certs(&mut peer_certificate.as_bytes())
            .next()
            .ok_or_else(|| invalid("no PEM certificate found".to_string()))?
            .map_err(|e| invalid(e.to_string()))?;
        let cert =
            webpki::EndEntityCert::try_from(&der).map_err(|e| invalid(format!("{e:?}")))?;

        let ids: Vec<String> = cert.valid_dns_names().map(str::to_string).collect();
        if ids.is_empty() {
            return Err(invalid(
                "no DNS subjectAltName present (the subject common name is not used, RFC 6125)"
                    .to_string(),
            ));
        }
        Ok(ids)
    }

    /// Handle mTLS authentication
    async fn handle_mtls_auth(
        &self,
        context: &InterceptorRequest,
    ) -> Result<InterceptorResult, InterceptorError> {
        // Check if peer certificate is present
        if context.peer_certificate.is_empty() {
            if self.config.allow_unauthenticated {
                // Permissive mode: allow
                return Ok(InterceptorResult {
                    decision: InterceptorDecision::InterceptorDecisionAllow as i32,
                    error_message: String::new(),
                    modified_headers: std::collections::HashMap::new(),
                    metrics: vec![],
                });
            } else {
                // Strict mode: deny
                return Ok(InterceptorResult {
                    decision: InterceptorDecision::InterceptorDecisionDeny as i32,
                    error_message: "Missing peer certificate for mTLS authentication".to_string(),
                    modified_headers: std::collections::HashMap::new(),
                    metrics: vec![],
                });
            }
        }

        // SECURITY: the identity comes only from the certificate. `peer_service_id` is never
        // consulted: nothing proves who filled it in.
        let service_ids = Self::extract_service_ids_from_certificate(&context.peer_certificate)?;
        self.validate_mtls_service(&service_ids)?;

        // mTLS peer validated (cert chain + trusted service list). Headers from trusted
        // peers are accepted as-is — the calling node already validated the original
        // user's JWT and propagates context for delegated requests.
        Ok(InterceptorResult {
            decision: InterceptorDecision::InterceptorDecisionAllow as i32,
            error_message: String::new(),
            modified_headers: std::collections::HashMap::new(),
            metrics: vec![],
        })
    }

    /// Handle JWT authentication
    async fn handle_jwt_auth(
        &self,
        context: &InterceptorRequest,
    ) -> Result<InterceptorResult, InterceptorError> {
        let Some(token) = Self::extract_token(&context.headers) else {
            return Ok(self.missing_token_result(context));
        };
        let claims = self.validate_token_recorded(&token, context)?;
        self.check_rbac_recorded(&claims, context)?;

        metrics::counter!("plexspaces_auth_logins_total", "status" => "success").increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                user_id = %claims.sub,
                tenant_id = %claims.tenant_id,
                method = %context.method,
                "auth.login.success"
            );
        }

        // Authentication and authorization successful
        Ok(InterceptorResult {
            decision: InterceptorDecision::InterceptorDecisionAllow as i32,
            error_message: String::new(),
            modified_headers: Self::identity_headers(&claims),
            metrics: vec![],
        })
    }

    /// A request without a bearer token: allowed in permissive mode, denied otherwise.
    fn missing_token_result(&self, context: &InterceptorRequest) -> InterceptorResult {
        if self.config.allow_unauthenticated {
            return InterceptorResult {
                decision: InterceptorDecision::InterceptorDecisionAllow as i32,
                error_message: String::new(),
                modified_headers: std::collections::HashMap::new(),
                metrics: vec![],
            };
        }
        metrics::counter!("plexspaces_auth_token_validations_total", "status" => "missing")
            .increment(1);
        if tracing::enabled!(tracing::Level::WARN) {
            tracing::warn!(
                method = %context.method,
                remote_addr = %context.remote_addr,
                "auth.token.missing"
            );
        }
        InterceptorResult {
            decision: InterceptorDecision::InterceptorDecisionDeny as i32,
            error_message: "Missing Authorization header (Bearer token required). For local testing, set PLEXSPACES_DISABLE_AUTH=1.".to_string(),
            modified_headers: std::collections::HashMap::new(),
            metrics: vec![],
        }
    }

    /// Validates the token, counting the outcome and logging a rejection.
    fn validate_token_recorded(
        &self,
        token: &str,
        context: &InterceptorRequest,
    ) -> Result<JwtClaims, InterceptorError> {
        match self.validate_jwt(token) {
            Ok(claims) => {
                metrics::counter!("plexspaces_auth_token_validations_total", "status" => "valid")
                    .increment(1);
                Ok(claims)
            }
            Err(e) => {
                metrics::counter!("plexspaces_auth_token_validations_total", "status" => "invalid")
                    .increment(1);
                if tracing::enabled!(tracing::Level::WARN) {
                    tracing::warn!(
                        method = %context.method,
                        remote_addr = %context.remote_addr,
                        error = %e,
                        "auth.token.invalid"
                    );
                }
                Err(e)
            }
        }
    }

    /// Checks RBAC, counting and logging a denial.
    fn check_rbac_recorded(
        &self,
        claims: &JwtClaims,
        context: &InterceptorRequest,
    ) -> Result<(), InterceptorError> {
        self.check_rbac(claims, &context.method).inspect_err(|_| {
            let (svc, _) = Self::parse_method(&context.method);
            metrics::counter!("plexspaces_auth_rbac_denials_total",
                "service" => svc.to_string()
            )
            .increment(1);
            if tracing::enabled!(tracing::Level::WARN) {
                tracing::warn!(
                    user_id = %claims.sub,
                    method = %context.method,
                    roles = ?claims.roles,
                    "auth.rbac.denied"
                );
            }
        })
    }

    /// SECURITY: identity headers may only come from the verified token. Stamps them with the
    /// shared implementation, then reports every identity header: its stamped value, or an
    /// empty string meaning "remove the client's value" (see
    /// `InterceptorChain::apply_modified_headers`).
    fn identity_headers(claims: &JwtClaims) -> std::collections::HashMap<String, String> {
        let mut stamped = axum::http::HeaderMap::new();
        claims.stamp_identity_headers(&mut stamped);
        IDENTITY_HEADERS
            .iter()
            .map(|name| {
                let value = stamped
                    .get(*name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                (name.to_string(), value.to_string())
            })
            .collect()
    }
}

impl AuthInterceptor {
    /// Picks the authentication path for a request (certificate, JWT, or none).
    async fn authenticate(
        &self,
        context: &InterceptorRequest,
    ) -> Result<InterceptorResult, InterceptorError> {
        // Simplified auth model:
        // 1. Peer certificate present → trusted cluster node, accept headers as-is (delegated context)
        // 2. JWT Bearer token present → external client, extract tenant from claims
        // 3. Neither → check allow_unauthenticated
        //
        // Security: `peer_certificate` is populated by the TLS layer from the verified
        // handshake, never from request headers. `peer_service_id` is not trusted at all.
        if !context.peer_certificate.is_empty() {
            return self.handle_mtls_auth(context).await;
        }

        match self.config.method {
            method if method == AuthMethod::AuthMethodJwt as i32 => {
                self.handle_jwt_auth(context).await
            }
            method if method == AuthMethod::AuthMethodMtls as i32 => {
                self.handle_mtls_auth(context).await
            }
            _ => {
                if self.config.allow_unauthenticated {
                    Ok(InterceptorResult {
                        decision: InterceptorDecision::InterceptorDecisionAllow as i32,
                        error_message: String::new(),
                        modified_headers: std::collections::HashMap::new(),
                        metrics: vec![],
                    })
                } else {
                    Ok(InterceptorResult {
                        decision: InterceptorDecision::InterceptorDecisionDeny as i32,
                        error_message: "Authentication method not configured. For local testing, set PLEXSPACES_DISABLE_AUTH=1.".to_string(),
                        modified_headers: std::collections::HashMap::new(),
                        metrics: vec![],
                    })
                }
            }
        }
    }
}

impl Default for AuthInterceptor {
    fn default() -> Self {
        Self {
            config: AuthMiddlewareConfig {
                method: AuthMethod::AuthMethodUnspecified as i32,
                jwt_key: String::new(),
                rbac: None,
                allow_unauthenticated: true,
                mtls_ca_certificate: String::new(),
                mtls_trusted_services: vec![],
            },
            decoding_key: None,
            mtls_trusted_services: std::collections::HashSet::new(),
        }
    }
}

#[async_trait]
impl Interceptor for AuthInterceptor {
    async fn before_request(
        &self,
        context: &InterceptorRequest,
    ) -> Result<InterceptorResult, InterceptorError> {
        self.authenticate(context).await.map(strip_peer_headers)
    }

    async fn after_response(
        &self,
        _context: &InterceptorResponse,
    ) -> Result<InterceptorResult, InterceptorError> {
        // No post-processing needed for auth
        Ok(InterceptorResult {
            decision: InterceptorDecision::InterceptorDecisionAllow as i32,
            error_message: String::new(),
            modified_headers: std::collections::HashMap::new(),
            metrics: vec![],
        })
    }

    fn name(&self) -> &str {
        "auth"
    }

    fn priority(&self) -> i32 {
        30 // After tracing/metrics, before business logic
    }
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::sign_jwt_with_keypair;
    use crate::jwt::test_support;
    use crate::jwt_keys::JwtKeyPair;
    use jsonwebtoken::errors::ErrorKind;

    fn test_public_key_pem() -> String {
        JwtKeyPair::generate_es256()
            .unwrap()
            .public_key_pem()
            .unwrap()
            .to_string()
    }

    #[test]
    fn test_parse_method() {
        let (service, method) =
            AuthInterceptor::parse_method("/plexspaces.actor.v1.ActorService/SpawnActor");
        assert_eq!(service, "ActorService");
        assert_eq!(method, "SpawnActor");

        let (service, method) = AuthInterceptor::parse_method("/ActorService/SpawnActor");
        assert_eq!(service, "ActorService");
        assert_eq!(method, "SpawnActor");
    }

    #[test]
    fn test_extract_token() {
        let mut headers = std::collections::HashMap::new();
        headers.insert(
            "authorization".to_string(),
            "Bearer my-secret-token".to_string(),
        );

        let token = AuthInterceptor::extract_token(&headers);
        assert_eq!(token, Some("my-secret-token".to_string()));

        let empty = AuthInterceptor::extract_token(&std::collections::HashMap::new());
        assert_eq!(empty, None);
    }

    #[tokio::test]
    async fn test_permissive_mode_allows_unauthenticated() {
        let config = AuthMiddlewareConfig {
            method: AuthMethod::AuthMethodJwt as i32,
            jwt_key: test_public_key_pem(),
            rbac: None,
            allow_unauthenticated: true,
            mtls_ca_certificate: String::new(),
            mtls_trusted_services: vec![],
            ..Default::default()
        };

        let interceptor = AuthInterceptor::new(config).unwrap();

        let context = InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers: std::collections::HashMap::new(), // No authorization header
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: String::new(),
            peer_service_id: String::new(),
        };

        let result = interceptor.before_request(&context).await.unwrap();
        assert_eq!(
            result.decision,
            InterceptorDecision::InterceptorDecisionAllow as i32
        );
    }

    #[tokio::test]
    async fn test_strict_mode_denies_unauthenticated() {
        let config = AuthMiddlewareConfig {
            method: AuthMethod::AuthMethodJwt as i32,
            jwt_key: test_public_key_pem(),
            rbac: None,
            allow_unauthenticated: false,
            mtls_ca_certificate: String::new(),
            mtls_trusted_services: vec![],
            ..Default::default()
        };

        let interceptor = AuthInterceptor::new(config).unwrap();

        let context = InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers: std::collections::HashMap::new(), // No authorization header
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: String::new(),
            peer_service_id: String::new(),
        };

        let result = interceptor.before_request(&context).await.unwrap();
        assert_eq!(
            result.decision,
            InterceptorDecision::InterceptorDecisionDeny as i32
        );
        assert!(
            result.error_message.contains("Authorization header"),
            "unexpected deny message: {:?}",
            result.error_message
        );
        assert!(
            result.error_message.contains("Bearer"),
            "expected Bearer hint in message: {:?}",
            result.error_message
        );
    }

    fn cert_pem(cn: Option<&str>, sans: &[&str]) -> String {
        let mut params =
            rcgen::CertificateParams::new(sans.iter().map(|s| s.to_string()).collect::<Vec<String>>())
                .unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        if let Some(cn) = cn {
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, cn);
        }
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().pem()
    }

    fn mtls_interceptor(trusted: &[&str], allow_unauthenticated: bool) -> AuthInterceptor {
        AuthInterceptor::new(AuthMiddlewareConfig {
            method: AuthMethod::AuthMethodMtls as i32,
            allow_unauthenticated,
            mtls_trusted_services: trusted.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        })
        .unwrap()
    }

    fn peer_request(
        pem: &str,
        peer_service_id: &str,
        headers: &[(&str, &str)],
    ) -> InterceptorRequest {
        InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: pem.to_string(),
            peer_service_id: peer_service_id.to_string(),
        }
    }

    #[test]
    fn test_certificate_ids_come_from_san_only() {
        let pem = cert_pem(Some("cn-name"), &["svc-a.internal", "svc-b.internal"]);
        let ids = AuthInterceptor::extract_service_ids_from_certificate(&pem).unwrap();
        assert_eq!(ids, vec!["svc-a.internal", "svc-b.internal"]);
    }

    #[test]
    fn test_certificate_cn_only_rejected_with_clear_error() {
        let pem = cert_pem(Some("scheduler-service"), &[]);
        let err = AuthInterceptor::extract_service_ids_from_certificate(&pem).unwrap_err();
        assert!(err.to_string().contains("no DNS subjectAltName"), "{err}");
    }

    #[test]
    fn test_certificate_without_identity_rejected() {
        let pem = cert_pem(None, &[]);
        assert!(AuthInterceptor::extract_service_ids_from_certificate(&pem).is_err());
    }

    #[test]
    fn test_garbage_certificate_rejected() {
        assert!(AuthInterceptor::extract_service_ids_from_certificate("not a cert").is_err());
        let truncated = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        assert!(AuthInterceptor::extract_service_ids_from_certificate(truncated).is_err());
    }

    #[tokio::test]
    async fn test_mtls_trusted_service_from_real_certificate() {
        let interceptor = mtls_interceptor(&["scheduler-service"], false);
        let pem = cert_pem(None, &["scheduler-service"]);
        let result = interceptor
            .before_request(&peer_request(&pem, "", &[]))
            .await
            .unwrap();
        assert_eq!(
            result.decision,
            InterceptorDecision::InterceptorDecisionAllow as i32
        );
    }

    #[tokio::test]
    async fn test_mtls_untrusted_certificate_rejected() {
        let interceptor = mtls_interceptor(&["scheduler-service"], false);
        let pem = cert_pem(Some("other-service"), &["other.internal"]);
        let err = interceptor
            .before_request(&peer_request(&pem, "", &[]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not in trusted services"));
    }

    #[tokio::test]
    async fn test_mtls_ignores_claimed_peer_service_id() {
        let interceptor = mtls_interceptor(&["scheduler-service"], false);
        let pem = cert_pem(None, &["other-service"]);
        let err = interceptor
            .before_request(&peer_request(&pem, "scheduler-service", &[]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not in trusted services"));
    }

    #[tokio::test]
    async fn test_peer_service_id_without_certificate_grants_nothing() {
        let interceptor = mtls_interceptor(&["scheduler-service"], false);
        let result = interceptor
            .before_request(&peer_request("", "scheduler-service", &[]))
            .await
            .unwrap();
        assert_eq!(
            result.decision,
            InterceptorDecision::InterceptorDecisionDeny as i32
        );
    }

    #[tokio::test]
    async fn test_client_supplied_peer_headers_are_ignored_and_stripped() {
        let interceptor = mtls_interceptor(&["scheduler-service"], false);
        let headers = [
            ("x-peer-service-id", "scheduler-service"),
            ("x-client-cert", "forged"),
        ];
        let denied = interceptor
            .before_request(&peer_request("", "", &headers))
            .await
            .unwrap();
        assert_eq!(
            denied.decision,
            InterceptorDecision::InterceptorDecisionDeny as i32
        );

        let pem = cert_pem(None, &["scheduler-service"]);
        let allowed = interceptor
            .before_request(&peer_request(&pem, "", &headers))
            .await
            .unwrap();
        for name in PEER_IDENTITY_HEADERS {
            assert_eq!(allowed.modified_headers.get(name).map(String::as_str), Some(""));
        }
    }

    fn jwt_interceptor(kp: &JwtKeyPair) -> AuthInterceptor {
        AuthInterceptor::new(AuthMiddlewareConfig {
            method: AuthMethod::AuthMethodJwt as i32,
            jwt_key: kp.public_key_pem().unwrap().to_string(),
            ..Default::default()
        })
        .unwrap()
    }

    /// Signs raw claims (so `aud` can take any JSON shape) with the key pair's ES256 key.
    fn es256_token_with_aud(kp: &JwtKeyPair, aud: serde_json::Value) -> String {
        let exp = chrono::Utc::now().timestamp() + 3600;
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256),
            &serde_json::json!({
                "sub": "u1", "exp": exp, "iat": 0, "tenant_id": "t1", "aud": aud
            }),
            kp.encoding_key(),
        )
        .unwrap()
    }

    fn user_claims(tenant_id: &str) -> JwtClaims {
        let now = chrono::Utc::now().timestamp();
        JwtClaims {
            sub: "u1".to_string(),
            exp: now + 3600,
            iat: now,
            iss: String::new(),
            aud: vec![],
            tenant_id: tenant_id.to_string(),
            roles: vec![],
            groups: vec![],
            is_admin: false,
            ..Default::default()
        }
    }

    #[test]
    fn test_validate_jwt_accepts_string_and_array_aud() {
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = jwt_interceptor(&kp);
        let single = interceptor
            .validate_jwt(&es256_token_with_aud(&kp, serde_json::json!("plexspaces-api")))
            .unwrap();
        assert_eq!(single.aud, vec!["plexspaces-api"]);
        let many = interceptor
            .validate_jwt(&es256_token_with_aud(&kp, serde_json::json!(["a", "b"])))
            .unwrap();
        assert_eq!(many.aud, vec!["a", "b"]);
        let absent = interceptor
            .validate_jwt(&es256_token_with_aud(&kp, serde_json::Value::Null))
            .is_err();
        assert!(absent, "null aud is not a valid RFC 7519 audience");
    }

    #[test]
    fn test_validate_jwt_accepts_token_from_matching_key_only() {
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = jwt_interceptor(&kp);
        let good = sign_jwt_with_keypair(&kp, &user_claims("t1")).unwrap();
        assert_eq!(interceptor.validate_jwt(&good).unwrap().tenant_id, "t1");

        let other = JwtKeyPair::generate_es256().unwrap();
        let forged = sign_jwt_with_keypair(&other, &user_claims("t1")).unwrap();
        let err = interceptor.validate_jwt(&forged).unwrap_err();
        assert_eq!(
            test_support::rejection_kind(kp.decoding_key(), &forged),
            ErrorKind::InvalidSignature
        );
        test_support::assert_rejected_because(&err.to_string(), ErrorKind::InvalidSignature);
    }

    /// Algorithm confusion: an attacker HMACs the claims with the (public) PEM text as the
    /// secret. The control token carries identical claims and passes, so the HS256 token can
    /// only be refused for its algorithm.
    #[test]
    fn test_validate_jwt_rejects_hs256_token_signed_with_the_public_key() {
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = jwt_interceptor(&kp);
        let claims = user_claims("t1");

        let control = sign_jwt_with_keypair(&kp, &claims).unwrap();
        assert_eq!(interceptor.validate_jwt(&control).unwrap().tenant_id, "t1");

        let confused = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(kp.public_key_pem().unwrap().as_bytes()),
        )
        .unwrap();
        let err = interceptor.validate_jwt(&confused).unwrap_err();
        assert_eq!(
            test_support::rejection_kind(kp.decoding_key(), &confused),
            ErrorKind::InvalidAlgorithm
        );
        test_support::assert_rejected_because(&err.to_string(), ErrorKind::InvalidAlgorithm);
    }

    #[test]
    fn test_validate_jwt_rejects_expired_and_tenantless_tokens() {
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = jwt_interceptor(&kp);
        let mut expired = user_claims("t1");
        expired.exp = chrono::Utc::now().timestamp() - 3600;
        let expired_token = sign_jwt_with_keypair(&kp, &expired).unwrap();
        let err = interceptor.validate_jwt(&expired_token).unwrap_err();
        assert_eq!(
            test_support::rejection_kind(kp.decoding_key(), &expired_token),
            ErrorKind::ExpiredSignature
        );
        test_support::assert_rejected_because(&err.to_string(), ErrorKind::ExpiredSignature);

        let err = interceptor
            .validate_jwt(&sign_jwt_with_keypair(&kp, &user_claims("")).unwrap())
            .unwrap_err();
        assert!(err.to_string().contains("missing tenant_id"), "{err}");
    }

    #[test]
    fn test_validate_jwt_rejects_reserved_tenants_ignoring_case() {
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = jwt_interceptor(&kp);
        for tenant in ["system", "SYSTEM", "default", "Default", "a b"] {
            let token = sign_jwt_with_keypair(&kp, &user_claims(tenant)).unwrap();
            let err = interceptor.validate_jwt(&token).unwrap_err();
            assert!(err.to_string().contains("invalid tenant_id"), "{tenant}: {err}");
        }
    }

    #[test]
    fn test_jwt_key_may_be_a_pem_file_path() {
        let kp = JwtKeyPair::generate_es256().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jwt-public.pem");
        std::fs::write(&path, kp.public_key_pem().unwrap()).unwrap();
        let interceptor = AuthInterceptor::new(AuthMiddlewareConfig {
            method: AuthMethod::AuthMethodJwt as i32,
            jwt_key: path.to_str().unwrap().to_string(),
            ..Default::default()
        })
        .unwrap();
        let token = sign_jwt_with_keypair(&kp, &user_claims("t1")).unwrap();
        assert!(interceptor.validate_jwt(&token).is_ok());
    }

    #[test]
    fn test_jwt_method_rejects_unusable_keys() {
        let jwt = |key: &str| {
            AuthInterceptor::new(AuthMiddlewareConfig {
                method: AuthMethod::AuthMethodJwt as i32,
                jwt_key: key.to_string(),
                ..Default::default()
            })
        };
        let empty = jwt("").err().unwrap();
        assert!(empty.to_string().contains("jwt_key is required"), "{empty}");
        // A shared secret is not an ES256 key: it is treated as a file path and not found.
        let secret = jwt("test-secret").err().unwrap();
        assert!(secret.to_string().contains("Failed to read public key file"), "{secret}");
        let garbage = jwt("-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n")
            .err()
            .unwrap();
        assert!(garbage.to_string().contains("Invalid ES256 public key"), "{garbage}");
    }

    #[test]
    fn test_non_jwt_methods_do_not_require_a_key() {
        assert!(AuthInterceptor::new(AuthMiddlewareConfig {
            method: AuthMethod::AuthMethodMtls as i32,
            ..Default::default()
        })
        .is_ok());
    }

    #[tokio::test]
    async fn test_bearer_token_is_authenticated_and_identity_headers_stamped() {
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = jwt_interceptor(&kp);
        let token = sign_jwt_with_keypair(&kp, &user_claims("t1")).unwrap();
        let mut request = peer_request("", "", &[("x-tenant-id", "victim")]);
        request
            .headers
            .insert("authorization".to_string(), format!("Bearer {token}"));
        let result = interceptor.before_request(&request).await.unwrap();
        assert_eq!(
            result.decision,
            InterceptorDecision::InterceptorDecisionAllow as i32
        );
        assert_eq!(result.modified_headers["x-tenant-id"], "t1");
        assert_eq!(result.modified_headers["x-user-id"], "u1");
    }
}
