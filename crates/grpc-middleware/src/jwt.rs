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

//! JWT Validation Helpers
//!
//! Provides shared JWT validation logic for both gRPC (AuthInterceptor) and HTTP
//! (Axum gateway) authentication. Centralizes token parsing, validation, and
//! claim extraction.

use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use plexspaces_common::RequestContextExt;

use plexspaces_common::{
    allowed_namespaces_header_value, is_valid_role, namespace_grant_covers, roles_header_value, ADMIN_HEADER, GROUPS_HEADER,
    NAMESPACE_HEADER, ROLES_HEADER, TENANT_HEADER, USER_ID_HEADER,
};

use crate::jwt_keys::JwtKeyPair;

/// Request headers that carry the caller's identity and therefore may only be written from
/// verified claims (the node-caller marker is never stamped for users: it is stripped) (see [`JwtClaims::stamp_identity_headers`]).
///
/// `x-allowed-namespaces` carries the namespace grant of the claims (see
/// [`plexspaces_actor::ALLOWED_NAMESPACES_HEADER`]); like the rest it is stripped from every
/// client request, never forwarded to a peer node and never exposed to actors.
pub const IDENTITY_HEADERS: [&str; 7] = [
    TENANT_HEADER,
    USER_ID_HEADER,
    ADMIN_HEADER,
    ROLES_HEADER,
    GROUPS_HEADER,
    plexspaces_actor::NODE_CALLER_HEADER,
    plexspaces_actor::ALLOWED_NAMESPACES_HEADER,
];

/// The claims of a validated token (the proto message `plexspaces.security.v1.JwtClaims`; the
/// token payload is its JSON form). Used by the gRPC interceptors and the HTTP middleware; the
/// namespace, header and request-context rules are in [`JwtClaimsExt`].
pub use plexspaces_proto::security::v1::JwtClaims;

/// The authorization rules over [`JwtClaims`] (an extension trait because the type is
/// generated from the proto).
pub trait JwtClaimsExt {
    /// Namespace is not present in JWT — it comes from the request context.
    fn namespace(&self) -> &str;
    /// Whether this token may reach namespace `ns` of tenant `request_tenant`: only its own
    /// tenant (an admin included), except the system scope (an admin token with an empty
    /// `tenant_id`); within the tenant an admin and a holder of a `"*"` entry reach every
    /// namespace, otherwise `ns` must be non-empty and listed in `namespaces`.
    fn allows_namespace(&self, request_tenant: &str, ns: &str) -> bool;
    /// The tier-1 namespace rule of the auth layers: a request that names no namespace passes,
    /// a named one must be reached by the claims in their own tenant.
    fn reaches_named_namespace(&self, ns: &str) -> bool;
    /// The identity headers these claims dictate, as a standalone map.
    fn identity_headers(&self) -> axum::http::HeaderMap;
    /// Replaces the identity headers of `headers` with the ones these validated claims dictate.
    fn stamp_identity_headers(&self, headers: &mut axum::http::HeaderMap);
    /// A `RequestContext` of these validated claims in `namespace`.
    fn to_request_context(
        &self,
        namespace: String,
        auth_enabled: bool,
    ) -> plexspaces_common::RequestContext;
    /// [`Self::to_request_context`] with the empty namespace.
    fn to_request_context_default(&self, auth_enabled: bool) -> plexspaces_common::RequestContext;
}

/// A namespace grant that exceeds what the granting side holds (see [`cap_requested_namespaces`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("namespace {entry:?} exceeds the caller's own namespaces")]
pub struct NamespaceGrantDenied {
    /// The first requested entry the grantor cannot grant.
    pub entry: String,
}

/// Namespaces a token minted by `minter` may carry, or the first entry that is not allowed.
///
/// The grant is for `request_tenant`. Every `requested` entry must be covered by the minter
/// ([`JwtClaimsExt::allows_namespace`], which also refuses a minter of another tenant), so `"*"`
/// needs a `"*"` entry or a tenant admin. When the token is minted for another user, `target`
/// is that user's `(allowed_namespaces, is_admin)` and every entry must be covered by it as
/// well, which caps the token at the intersection of the two sets (a `"*"` on one side defers
/// to the other). Over-grants are refused, not silently narrowed, so a caller learns its token
/// is weaker than asked. Nothing requested yields nothing (fail closed). The result is sorted
/// and deduplicated.
pub fn cap_requested_namespaces(
    minter: &JwtClaims,
    request_tenant: &str,
    target: Option<(&[String], bool)>,
    requested: &[String],
) -> Result<Vec<String>, NamespaceGrantDenied> {
    for entry in requested {
        let target_covers =
            target.is_none_or(|(held, admin)| namespace_grant_covers(held, admin, entry));
        if !minter.allows_namespace(request_tenant, entry) || !target_covers {
            return Err(NamespaceGrantDenied {
                entry: entry.clone(),
            });
        }
    }
    let mut granted = requested.to_vec();
    granted.sort();
    granted.dedup();
    Ok(granted)
}

impl JwtClaimsExt for JwtClaims {
    /// Namespace is not present in JWT — it comes from the request context.
    fn namespace(&self) -> &str {
        ""
    }

    /// Whether this token may reach namespace `ns` of tenant `request_tenant`.
    ///
    /// A token reaches only its own tenant, so any other `request_tenant` is refused, an admin
    /// included (an admin is an admin of its own tenant). The one exception is the system
    /// scope, an admin token with an empty `tenant_id`, which spans every tenant. Within the
    /// tenant an admin and a holder of a `"*"` entry reach every namespace (including the empty
    /// "no namespace" scope); otherwise `ns` must be non-empty and equal an entry of
    /// `namespaces`. Absent or empty `namespaces` reach nothing.
    fn allows_namespace(&self, request_tenant: &str, ns: &str) -> bool {
        let system_scope = self.is_admin && self.tenant_id.is_empty();
        (system_scope || self.tenant_id == request_tenant)
            && namespace_grant_covers(&self.namespaces, self.is_admin, ns)
    }

    /// The tier-1 namespace rule of the auth layers (gRPC and HTTP): a request that names no
    /// namespace (`ns` empty) passes, because many methods name none and the services decide
    /// those through the request context; a named one must be reached by the claims in their
    /// own tenant ([`allows_namespace`](JwtClaims::allows_namespace)).
    fn reaches_named_namespace(&self, ns: &str) -> bool {
        ns.is_empty() || self.allows_namespace(&self.tenant_id, ns)
    }

    /// The identity headers these claims dictate, as a standalone map: the form a long-lived
    /// session (a WebSocket) keeps to forward its identity to the in-process gRPC services
    /// with [`forward_identity`].
    fn identity_headers(&self) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        self.stamp_identity_headers(&mut headers);
        headers
    }

    /// Replaces the identity headers of `headers` with the ones these validated claims dictate.
    ///
    /// Every name in [`IDENTITY_HEADERS`] is removed first, so a value the client sent never
    /// survives, including for claims that are empty and therefore stamp nothing. Downstream
    /// handlers read the tenant and admin flag from these headers, so they must only ever come
    /// from a verified token. This is the single implementation shared by the HTTP gateway and
    /// the gRPC surface.
    fn stamp_identity_headers(&self, headers: &mut axum::http::HeaderMap) {
        for name in IDENTITY_HEADERS {
            headers.remove(name);
        }
        let mut stamp = |name: &'static str, value: &str| {
            if value.is_empty() {
                return;
            }
            if let Ok(value) = axum::http::HeaderValue::from_str(value) {
                headers.insert(name, value);
            }
        };
        stamp(TENANT_HEADER, &self.tenant_id);
        stamp(USER_ID_HEADER, &self.sub);
        stamp(ADMIN_HEADER, if self.is_admin { "true" } else { "false" });
        stamp(ROLES_HEADER, &roles_header_value(&self.roles));
        stamp(GROUPS_HEADER, &self.groups.join(","));
        stamp(
            plexspaces_actor::ALLOWED_NAMESPACES_HEADER,
            &allowed_namespaces_header_value(&self.namespaces, self.is_admin),
        );
    }

    /// Convert JWT claims to RequestContext
    ///
    /// Creates a properly-constructed `RequestContext` from validated JWT claims.
    /// This is the canonical way to convert authentication info to request context.
    fn to_request_context(
        &self,
        namespace: String,
        auth_enabled: bool,
    ) -> plexspaces_common::RequestContext {
        // Since we have validated JWT, we know tenant_id is present
        // Use new() which validates tenant_id when auth_enabled
        let ctx =
            plexspaces_common::RequestContext::new(self.tenant_id.clone(), namespace, auth_enabled)
                .expect("JWT claims have validated tenant_id");

        let mut ctx = ctx.with_user_id(self.sub.clone()).with_admin(self.is_admin);
        ctx.allowed_namespaces = self.namespaces.clone();
        // Like the grant, a role is vouched for only with authentication on.
        if auth_enabled {
            ctx.roles = self.roles.iter().filter(|r| is_valid_role(r)).cloned().collect();
        }
        ctx
    }

    /// Convert JWT claims to RequestContext with default namespace
    ///
    /// Convenience method when namespace is not available from request.
    /// Uses empty string as namespace.
    fn to_request_context_default(&self, auth_enabled: bool) -> plexspaces_common::RequestContext {
        self.to_request_context(String::new(), auth_enabled)
    }
}

/// Identity headers an HTTP-to-gRPC bridge forwards: the tenant, the user, the admin flag, the
/// roles (an actor that requires a role is checked on the bridged call) and the namespace grant,
/// a subset of [`IDENTITY_HEADERS`] (a test keeps it one). Groups are not authorization inputs
/// of the services; the node-caller marker and the call kind are set by the node, never copied
/// from a request.
const FORWARDED_IDENTITY_HEADERS: [&str; 5] = [
    TENANT_HEADER,
    USER_ID_HEADER,
    ADMIN_HEADER,
    ROLES_HEADER,
    plexspaces_actor::ALLOWED_NAMESPACES_HEADER,
];

/// Copies the verified identity and scope of an HTTP request into the metadata of an in-process
/// gRPC request.
///
/// The HTTP-to-gRPC bridges (actor routes, deploy, node list, WebSocket, dashboard) call the
/// services directly, so the gRPC auth layer never sees these requests and would not stamp
/// anything. `from` must hold headers that [`JwtClaims::stamp_identity_headers`] wrote (a
/// request behind the HTTP auth middleware, or [`JwtClaims::identity_headers`]); only the names
/// in the forwarded set are copied, everything else is dropped so it cannot be forged through.
/// Without this the services would read the missing grant as "no namespaces" and refuse every
/// namespace.
///
/// The `x-namespace` the request names (already checked against the token by the auth
/// middleware) is forwarded too, through the same validation for both bridges: it must be text
/// and a valid namespace name (an empty value is kept, it means "no namespace named"); anything
/// else is not forwarded. This is the one implementation shared by both bridges. Rejected
/// alternative: routing the HTTP requests through the gRPC layer, which would add a network hop
/// and a second token validation to every call.
pub fn forward_identity(from: &axum::http::HeaderMap, to: &mut tonic::metadata::MetadataMap) {
    let forwardable = |name: &str| {
        from.get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| tonic::metadata::MetadataValue::try_from(v).ok())
    };
    for name in FORWARDED_IDENTITY_HEADERS {
        if let Some(value) = forwardable(name) {
            to.insert(name, value);
        }
    }
    let namespace = from
        .get(NAMESPACE_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|ns| plexspaces_common::validate_namespace_name(ns).is_ok());
    if let Some(value) = namespace.and_then(|ns| tonic::metadata::MetadataValue::try_from(ns).ok())
    {
        to.insert(NAMESPACE_HEADER, value);
    }
}

/// Why a credential was refused; the failed-auth limiter counts only [`Self::BadToken`].
///
/// Decision: a typed kind decided where the token is decoded, never recovered from the message.
/// Expired and otherwise refused tokens are validly signed, so they come from real clients and
/// are not guesses. docs/security.md, "Failed-auth limiter".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectionKind {
    /// No bearer token was presented.
    Missing,
    /// Bad signature or format: the token was not issued by this cluster.
    BadToken,
    /// Validly signed but expired or not yet valid.
    Expired,
    /// Validly signed but unacceptable (node token as user token, no tenant, wrong subject).
    Refused,
}

impl RejectionKind {
    /// The short, stable reason a client is told. It names neither the environment (no
    /// "disable auth" hint) nor the validation library's error text, which would help a
    /// guesser tell a wrong key from a malformed token.
    pub fn client_message(self) -> &'static str {
        match self {
            RejectionKind::Missing => "missing credential",
            RejectionKind::BadToken | RejectionKind::Refused => "invalid credential",
            RejectionKind::Expired => "expired credential",
        }
    }
}

/// A refused credential: the [`RejectionKind`] and the stable reason for the caller.
///
/// The detail of why (library error, claim name) is logged at debug level on construction and
/// never stored or returned, so it cannot reach a client or a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JwtRejection {
    kind: RejectionKind,
}

impl JwtRejection {
    pub(crate) fn new(kind: RejectionKind, detail: impl std::fmt::Display) -> Self {
        // Debug level: an unauthenticated caller controls how often this happens.
        tracing::debug!(kind = ?kind, detail = %detail, "credential rejected");
        Self { kind }
    }

    /// Classifies a signature-verification failure of `jsonwebtoken`.
    pub(crate) fn from_decode(error: &jsonwebtoken::errors::Error) -> Self {
        use jsonwebtoken::errors::ErrorKind;
        let kind = match error.kind() {
            ErrorKind::ExpiredSignature | ErrorKind::ImmatureSignature => RejectionKind::Expired,
            _ => RejectionKind::BadToken,
        };
        Self::new(kind, error)
    }

    /// Why the credential was refused.
    pub fn kind(&self) -> RejectionKind {
        self.kind
    }

    /// The message to return to the caller: the stable reason of [`RejectionKind::client_message`].
    pub fn message(&self) -> &str {
        self.kind.client_message()
    }
}

impl std::fmt::Display for JwtRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for JwtRejection {}

/// Validate a Bearer token from the Authorization header using an ES256 key pair.
pub fn validate_bearer_token_with_keypair(
    key_pair: &JwtKeyPair,
    auth_header: Option<&str>,
) -> Result<JwtClaims, JwtRejection> {
    let token = auth_header
        .and_then(|v| v.strip_prefix("Bearer ").map(str::trim))
        .ok_or_else(|| {
            JwtRejection::new(
                RejectionKind::Missing,
                "Authorization header absent or not `Bearer <token>`",
            )
        })?;

    validate_jwt_token_with_keypair(key_pair, token)
}

/// Validate a JWT token (without the Bearer prefix) using an ES256 key pair.
pub fn validate_jwt_token_with_keypair(
    key_pair: &JwtKeyPair,
    token: &str,
) -> Result<JwtClaims, JwtRejection> {
    validate_es256_token(key_pair.decoding_key(), token)
}

/// Clock skew, in seconds, tolerated on `exp` and `nbf` of a user token.
///
/// Why 60 and not the node token's zero: a user token comes from a login or an external
/// signer whose clock this node does not control, while a node token is backdated by its minter
/// (`NODE_TOKEN_NBF_SKEW_SECS`) and so needs none.
pub const USER_TOKEN_LEEWAY_SECS: u64 = 60;

/// The signature and expiry rules every user token is checked with. The algorithm is fixed to
/// ES256 here, never taken from the token header, so a token cannot pick a weaker algorithm
/// (algorithm confusion). `iss` and `aud` are not enforced: the node is the only issuer and
/// tokens are bound to a tenant, not to an audience. A token carrying `nbf` is refused until
/// that time (minus the leeway); a token without `nbf` is accepted.
pub(crate) fn es256_validation() -> Validation {
    let mut validation = Validation::new(Algorithm::ES256);
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.leeway = USER_TOKEN_LEEWAY_SECS;
    validation.validate_aud = false;
    validation
}

/// Verifies an ES256 token against a public (or key-pair) decoding key and applies the user
/// token acceptance rules (see [`es256_validation`]).
///
/// Design decision: the config options `issuer` and `allowed_audiences` are accepted but not
/// enforced here. Every token is signed by the cluster's own key, so the signature already
/// proves who issued it, and access is scoped by `tenant_id`, not by an audience. The two
/// options are reserved for accepting tokens from an external identity provider, which needs
/// JWKS validation that does not exist yet. Rejected alternative: enforcing them now, which
/// would reject the node's own tokens (they carry a fixed issuer) for no security gain.
pub(crate) fn validate_es256_token(
    decoding_key: &DecodingKey,
    token: &str,
) -> Result<JwtClaims, JwtRejection> {
    let token_data = decode::<JwtClaims>(token, decoding_key, &es256_validation())
        .map_err(|e| JwtRejection::from_decode(&e))?;

    let claims = token_data.claims;
    reject_node_token(&claims)?;

    if claims.tenant_id.is_empty() {
        return Err(JwtRejection::new(
            RejectionKind::Refused,
            "token has no tenant_id claim",
        ));
    }

    Ok(claims)
}

/// Helpers that let tests assert why a token was rejected, not merely that it was.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use jsonwebtoken::errors::{Error, ErrorKind};

    /// Why [`es256_validation`] rejects `token`, decoded exactly as production does.
    pub(crate) fn rejection_kind(decoding_key: &DecodingKey, token: &str) -> ErrorKind {
        decode::<JwtClaims>(token, decoding_key, &es256_validation())
            .expect_err("token must be rejected by the shared validation")
            .into_kind()
    }

    /// Asserts a client message is `reason` verbatim and carries neither the library's text for
    /// `kind` nor any environment hint.
    pub(crate) fn assert_client_reason(message: &str, kind: ErrorKind, reason: &str) {
        assert_eq!(message, reason);
        assert!(
            !message.contains(&Error::from(kind).to_string()),
            "{message:?}"
        );
        assert!(!message.contains("PLEXSPACES"), "{message:?}");
    }
}

/// Node tokens authenticate cluster nodes only; presenting one as a user token is an error,
/// so a captured node token can never act as a user (see `node_token`).
pub(crate) fn reject_node_token(claims: &JwtClaims) -> Result<(), JwtRejection> {
    if claims.iss == crate::node_token::NODE_TOKEN_ISSUER
        || claims
            .aud
            .iter()
            .any(|a| a == crate::node_token::NODE_TOKEN_AUDIENCE)
    {
        return Err(JwtRejection::new(
            RejectionKind::Refused,
            "a node token is not a user token",
        ));
    }
    Ok(())
}

/// Why a JWT could not be signed.
#[derive(Debug, thiserror::Error)]
pub enum JwtSignError {
    /// The claims could not be serialized or the key could not sign them.
    #[error("failed to sign JWT: {0}")]
    Encode(#[from] jsonwebtoken::errors::Error),
}

/// Sign a JWT token using a JwtKeyPair. Used for issuing tokens (OIDC callback, API token creation).
pub fn sign_jwt_with_keypair(
    key_pair: &JwtKeyPair,
    claims: &JwtClaims,
) -> Result<String, JwtSignError> {
    use jsonwebtoken::{encode, Header};

    let mut header = Header::new(key_pair.algorithm());
    header.kid = Some(key_pair.kid().to_string());

    Ok(encode(&header, claims, key_pair.encoding_key())?)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::errors::ErrorKind;

    fn key_pair() -> JwtKeyPair {
        JwtKeyPair::generate_es256().unwrap()
    }

    fn create_test_token(kp: &JwtKeyPair, tenant_id: &str, sub: &str, exp_offset: i64) -> String {
        let now = chrono::Utc::now().timestamp();
        let claims = JwtClaims {
            sub: sub.to_string(),
            exp: now + exp_offset,
            iat: now,
            iss: "test".to_string(),
            aud: vec![],
            tenant_id: tenant_id.to_string(),
            roles: vec!["user".to_string()],
            groups: vec![],
            is_admin: false,
            ..Default::default()
        };
        sign_jwt_with_keypair(kp, &claims).unwrap()
    }

    fn claims_with(tenant_id: &str, roles: &[&str]) -> JwtClaims {
        JwtClaims {
            sub: "user-1".to_string(),
            exp: 0,
            iat: 0,
            iss: String::new(),
            aud: vec![],
            tenant_id: tenant_id.to_string(),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            groups: vec![],
            is_admin: false,
            ..Default::default()
        }
    }

    #[test]
    fn stamp_identity_headers_replaces_forged_values() {
        let mut headers = axum::http::HeaderMap::new();
        for name in IDENTITY_HEADERS {
            headers.insert(name, "forged".parse().unwrap());
        }
        claims_with("t1", &["a", "b"]).stamp_identity_headers(&mut headers);
        assert_eq!(headers["x-tenant-id"], "t1");
        assert_eq!(headers["x-user-id"], "user-1");
        assert_eq!(headers["x-admin"], "false");
        assert_eq!(headers["x-user-roles"], "a,b");
        assert!(headers.get("x-user-groups").is_none());
        // A claim without namespaces reaches none, so the forged grant is removed and not replaced.
        assert!(headers.get("x-allowed-namespaces").is_none());
    }

    #[test]
    fn the_identity_header_set_is_pinned() {
        assert_eq!(
            IDENTITY_HEADERS,
            [
                "x-tenant-id",
                "x-user-id",
                "x-admin",
                "x-user-roles",
                "x-user-groups",
                "x-node-caller",
                "x-allowed-namespaces",
            ]
        );
    }

    #[test]
    fn the_namespace_grant_is_stamped_as_names_or_the_wildcard() {
        let stamped = |namespaces: &[&str], admin: bool| {
            let mut claims = claims_with("t1", &[]);
            claims.namespaces = strings(namespaces);
            claims.is_admin = admin;
            claims.identity_headers()
        };
        assert_eq!(stamped(&["a", "b"], false)["x-allowed-namespaces"], "a,b");
        assert_eq!(stamped(&["a", "*"], false)["x-allowed-namespaces"], "*");
        assert_eq!(stamped(&[], true)["x-allowed-namespaces"], "*");
        assert!(stamped(&[], false).get("x-allowed-namespaces").is_none());
    }

    #[test]
    fn forward_identity_copies_only_the_forwarded_identity() {
        let mut claims = claims_with("t1", &["role"]);
        claims.namespaces = strings(&["a"]);
        let mut from = claims.identity_headers();
        from.insert("x-namespace", "a".parse().unwrap());
        from.insert("authorization", "Bearer secret".parse().unwrap());
        let mut to = tonic::metadata::MetadataMap::new();
        forward_identity(&from, &mut to);
        assert_eq!(to.get("x-tenant-id").unwrap(), "t1");
        assert_eq!(to.get("x-user-id").unwrap(), "user-1");
        assert_eq!(to.get("x-admin").unwrap(), "false");
        assert_eq!(to.get("x-allowed-namespaces").unwrap(), "a");
        assert_eq!(to.get("x-namespace").unwrap(), "a");
        assert_eq!(to.get("x-user-roles").unwrap(), "role");
        for dropped in [
            "x-user-groups",
            "x-node-caller",
            "authorization",
        ] {
            assert!(to.get(dropped).is_none(), "{dropped} must not be forwarded");
        }
    }

    #[test]
    fn forward_identity_forwards_only_a_valid_text_namespace() {
        let forwarded = |value: &[u8]| {
            let mut from = axum::http::HeaderMap::new();
            from.insert(
                "x-namespace",
                axum::http::HeaderValue::from_bytes(value).unwrap(),
            );
            let mut to = tonic::metadata::MetadataMap::new();
            forward_identity(&from, &mut to);
            to.get("x-namespace")
                .map(|v| v.to_str().unwrap().to_string())
        };
        assert_eq!(forwarded(b"ns-1").as_deref(), Some("ns-1"));
        // An empty value is a statement ("no namespace named") and is kept.
        assert_eq!(forwarded(b"").as_deref(), Some(""));
        assert_eq!(
            forwarded(b"a b"),
            None,
            "characters outside the namespace charset"
        );
        assert_eq!(forwarded(b"a/b"), None);
        assert_eq!(forwarded(&[0xff, 0xfe]), None, "not text");
    }

    #[test]
    fn the_tier_one_rule_passes_an_empty_namespace_and_checks_a_named_one() {
        let mut claims = claims_with("t1", &[]);
        claims.namespaces = strings(&["a"]);
        assert!(claims.reaches_named_namespace(""));
        assert!(claims.reaches_named_namespace("a"));
        assert!(!claims.reaches_named_namespace("b"));
        assert!(
            !claims_with("t1", &[]).reaches_named_namespace("a"),
            "no namespaces, no reach"
        );
    }

    #[test]
    fn invalid_grant_entries_are_dropped_when_claims_are_stamped() {
        let mut claims = claims_with("t1", &[]);
        claims.namespaces = strings(&["ok", "a,*", ""]);
        let headers = claims.identity_headers();
        assert_eq!(headers.get("x-allowed-namespaces").unwrap(), "ok");
        claims.namespaces = strings(&["a,*"]);
        assert!(claims
            .identity_headers()
            .get("x-allowed-namespaces")
            .is_none());
    }

    #[test]
    fn the_forwarded_headers_are_a_subset_of_the_identity_headers() {
        for name in FORWARDED_IDENTITY_HEADERS {
            assert!(
                IDENTITY_HEADERS.contains(&name),
                "{name} is not an identity header"
            );
        }
        assert!(
            !FORWARDED_IDENTITY_HEADERS.contains(&plexspaces_actor::NODE_CALL_KIND_HEADER),
            "the call-kind marker is set by the node, never forwarded from a client request"
        );
    }

    #[test]
    fn stamp_identity_headers_strips_client_value_for_empty_claim() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-tenant-id", "victim".parse().unwrap());
        headers.insert("x-user-roles", "admin".parse().unwrap());
        claims_with("", &[]).stamp_identity_headers(&mut headers);
        assert!(headers.get("x-tenant-id").is_none());
        assert!(headers.get("x-user-roles").is_none());
    }

    #[test]
    fn test_validate_bearer_token_valid() {
        let kp = key_pair();
        let token = create_test_token(&kp, "tenant-123", "user-456", 3600);
        let auth_header = format!("Bearer {}", token);

        let claims = validate_bearer_token_with_keypair(&kp, Some(&auth_header)).unwrap();
        assert_eq!(claims.tenant_id, "tenant-123");
        assert_eq!(claims.sub, "user-456");
    }

    #[test]
    fn test_validate_bearer_token_missing_header() {
        let result = validate_bearer_token_with_keypair(&key_pair(), None);
        let rejection = result.unwrap_err();
        assert_eq!(rejection.message(), "missing credential");
        assert_eq!(rejection.kind(), RejectionKind::Missing);
    }

    #[test]
    fn test_validate_bearer_token_missing_bearer_prefix() {
        let kp = key_pair();
        let token = create_test_token(&kp, "tenant-123", "user-456", 3600);
        let result = validate_bearer_token_with_keypair(&kp, Some(&token));
        let rejection = result.unwrap_err();
        assert_eq!(rejection.message(), "missing credential");
        assert_eq!(rejection.kind(), RejectionKind::Missing);
    }

    #[test]
    fn test_validate_bearer_token_invalid_token() {
        let kp = key_pair();
        let result = validate_bearer_token_with_keypair(&kp, Some("Bearer invalid-token"));
        assert_eq!(
            test_support::rejection_kind(kp.decoding_key(), "invalid-token"),
            ErrorKind::InvalidToken
        );
        let rejection = result.unwrap_err();
        test_support::assert_client_reason(
            rejection.message(),
            ErrorKind::InvalidToken,
            "invalid credential",
        );
        assert_eq!(rejection.kind(), RejectionKind::BadToken);
    }

    #[test]
    fn test_validate_bearer_token_expired() {
        let kp = key_pair();
        let token = create_test_token(&kp, "tenant-123", "user-456", -3600);
        let auth_header = format!("Bearer {}", token);

        let result = validate_bearer_token_with_keypair(&kp, Some(&auth_header));
        assert_eq!(
            test_support::rejection_kind(kp.decoding_key(), &token),
            ErrorKind::ExpiredSignature
        );
        let rejection = result.unwrap_err();
        test_support::assert_client_reason(
            rejection.message(),
            ErrorKind::ExpiredSignature,
            "expired credential",
        );
        assert_eq!(rejection.kind(), RejectionKind::Expired);
    }

    #[test]
    fn test_validate_bearer_token_wrong_key() {
        let signer = key_pair();
        let verifier = key_pair();
        let token = create_test_token(&signer, "tenant-123", "user-456", 3600);
        let auth_header = format!("Bearer {}", token);

        let result = validate_bearer_token_with_keypair(&verifier, Some(&auth_header));
        assert_eq!(
            test_support::rejection_kind(verifier.decoding_key(), &token),
            ErrorKind::InvalidSignature
        );
        let rejection = result.unwrap_err();
        test_support::assert_client_reason(
            rejection.message(),
            ErrorKind::InvalidSignature,
            "invalid credential",
        );
        assert_eq!(rejection.kind(), RejectionKind::BadToken);
    }

    #[test]
    fn test_validate_jwt_token_missing_tenant_id() {
        let kp = key_pair();
        let token = create_test_token(&kp, "", "user-456", 3600);

        let result = validate_jwt_token_with_keypair(&kp, &token);
        let rejection = result.unwrap_err();
        assert_eq!(rejection.message(), "invalid credential");
        assert_eq!(rejection.kind(), RejectionKind::Refused);
    }

    /// A token with an `nbf` claim, signed by `kp`, valid for an hour.
    fn token_with_nbf(kp: &JwtKeyPair, nbf: Option<i64>) -> String {
        let now = chrono::Utc::now().timestamp();
        let mut claims = serde_json::json!({
            "sub": "user-456",
            "tenant_id": "tenant-123",
            "exp": now + 3600,
            "iat": now,
        });
        if let Some(nbf) = nbf {
            claims["nbf"] = nbf.into();
        }
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(Algorithm::ES256),
            &claims,
            kp.encoding_key(),
        )
        .unwrap()
    }

    #[test]
    fn a_token_that_is_not_yet_valid_is_rejected_beyond_the_leeway() {
        let kp = key_pair();
        let now = chrono::Utc::now().timestamp();
        let leeway = USER_TOKEN_LEEWAY_SECS as i64;

        let future = token_with_nbf(&kp, Some(now + leeway + 300));
        assert_eq!(
            test_support::rejection_kind(kp.decoding_key(), &future),
            ErrorKind::ImmatureSignature
        );
        let rejection = validate_jwt_token_with_keypair(&kp, &future).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::Expired);
        assert_eq!(rejection.message(), "expired credential");

        // Inside the skew allowance, in the past, and absent are all accepted.
        for nbf in [Some(now + leeway / 2), Some(now - 3600), None] {
            let token = token_with_nbf(&kp, nbf);
            validate_jwt_token_with_keypair(&kp, &token)
                .unwrap_or_else(|e| panic!("nbf {nbf:?} must be accepted: {e}"));
        }
    }

    #[test]
    fn rejections_tell_the_client_only_the_stable_reason() {
        let kp = key_pair();
        let other = key_pair();
        let now = chrono::Utc::now().timestamp();
        let signed_by_other = create_test_token(&other, "t", "u", 3600);
        let expired = create_test_token(&kp, "t", "u", -3600);
        let future = token_with_nbf(&kp, Some(now + 3600));
        let node = JwtClaims {
            iss: crate::node_token::NODE_TOKEN_ISSUER.to_string(),
            tenant_id: "t".into(),
            exp: now + 60,
            ..Default::default()
        };
        let node_token = sign_jwt_with_keypair(&kp, &node).unwrap();

        let cases = [
            (None, "missing credential"),
            (Some("Bearer garbage".to_string()), "invalid credential"),
            (
                Some(format!("Bearer {signed_by_other}")),
                "invalid credential",
            ),
            (Some(format!("Bearer {expired}")), "expired credential"),
            (Some(format!("Bearer {future}")), "expired credential"),
            (Some(format!("Bearer {node_token}")), "invalid credential"),
        ];
        for (header, reason) in cases {
            let rejection = validate_bearer_token_with_keypair(&kp, header.as_deref()).unwrap_err();
            assert_eq!(rejection.message(), reason, "{header:?}");
            assert_eq!(rejection.to_string(), reason);
        }
    }

    #[test]
    fn signing_with_a_pair_succeeds_and_reports_a_typed_error_type() {
        let kp = key_pair();
        let claims = JwtClaims {
            tenant_id: "t".into(),
            exp: i64::MAX / 2,
            ..Default::default()
        };
        assert!(sign_jwt_with_keypair(&kp, &claims).is_ok());
        let err: JwtSignError = jsonwebtoken::errors::Error::from(ErrorKind::InvalidToken).into();
        assert_eq!(err.to_string(), "failed to sign JWT: InvalidToken");
    }

    // ========================================================================
    // JwtClaims::to_request_context() tests
    // ========================================================================

    #[test]
    fn test_to_request_context_basic() {
        let claims = JwtClaims {
            sub: "user-123".to_string(),
            exp: 0,
            iat: 0,
            iss: String::new(),
            aud: vec![],
            tenant_id: "tenant-456".to_string(),
            roles: vec!["admin".to_string()],
            groups: vec![],
            is_admin: false,
            ..Default::default()
        };

        let ctx = claims.to_request_context("my-namespace".to_string(), true);

        assert_eq!(ctx.tenant_id(), "tenant-456");
        assert_eq!(ctx.namespace(), "my-namespace");
        assert_eq!(ctx.user_id(), Some("user-123"));
        assert!(!ctx.is_admin());
    }

    #[test]
    fn test_to_request_context_with_admin() {
        let claims = JwtClaims {
            sub: "admin-user".to_string(),
            exp: 0,
            iat: 0,
            iss: String::new(),
            aud: vec![],
            tenant_id: "tenant-789".to_string(),
            roles: vec!["superadmin".to_string()],
            groups: vec![],
            is_admin: true,
            ..Default::default()
        };

        let ctx = claims.to_request_context("prod".to_string(), true);

        assert_eq!(ctx.tenant_id(), "tenant-789");
        assert_eq!(ctx.namespace(), "prod");
        assert_eq!(ctx.user_id(), Some("admin-user"));
        assert!(ctx.is_admin());
    }

    #[test]
    fn test_to_request_context_default_namespace() {
        let claims = JwtClaims {
            sub: "user".to_string(),
            exp: 0,
            iat: 0,
            iss: String::new(),
            aud: vec![],
            tenant_id: "tenant".to_string(),
            roles: vec![],
            groups: vec![],
            is_admin: false,
            ..Default::default()
        };

        let ctx = claims.to_request_context_default(false);

        assert_eq!(ctx.tenant_id(), "tenant");
        assert_eq!(ctx.namespace(), "");
        assert_eq!(ctx.user_id(), Some("user"));
    }

    #[test]
    fn test_to_request_context_from_validated_token() {
        // End-to-end: validate token, then convert to RequestContext
        let kp = key_pair();
        let token = create_test_token(&kp, "e2e-tenant", "e2e-user", 3600);
        let auth_header = format!("Bearer {}", token);

        let claims = validate_bearer_token_with_keypair(&kp, Some(&auth_header)).unwrap();
        let ctx = claims.to_request_context("app-ns".to_string(), true);

        assert_eq!(ctx.tenant_id(), "e2e-tenant");
        assert_eq!(ctx.namespace(), "app-ns");
        assert_eq!(ctx.user_id(), Some("e2e-user"));
        assert!(!ctx.is_admin());
        // Verify request_id is generated (ULID format)
        assert!(!ctx.request_id().is_empty());
        assert!(ctx.request_id().len() == 26, "ULID should be 26 chars");
    }

    #[test]
    fn test_to_request_context_auth_disabled() {
        let claims = JwtClaims {
            sub: "user".to_string(),
            exp: 0,
            iat: 0,
            iss: String::new(),
            aud: vec![],
            tenant_id: "tenant".to_string(),
            roles: vec![],
            groups: vec![],
            is_admin: false,
            ..Default::default()
        };

        // auth_enabled = false should still work
        let ctx = claims.to_request_context("ns".to_string(), false);
        assert_eq!(ctx.tenant_id(), "tenant");
        assert!(!ctx.auth_enabled);
    }

    fn with_namespaces(namespaces: &[&str], is_admin: bool, tenant: &str) -> JwtClaims {
        JwtClaims {
            tenant_id: tenant.to_string(),
            is_admin,
            namespaces: namespaces.iter().map(|n| n.to_string()).collect(),
            ..Default::default()
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn allows_namespace_matrix() {
        let restricted = with_namespaces(&["a", "b"], false, "t1");
        assert!(restricted.allows_namespace("t1", "a"));
        assert!(restricted.allows_namespace("t1", "b"));
        assert!(!restricted.allows_namespace("t1", "c"));
        assert!(!restricted.allows_namespace("t1", ""));
        assert!(!restricted.allows_namespace("t1", "*"));

        let wildcard = with_namespaces(&["*"], false, "t1");
        assert!(wildcard.allows_namespace("t1", "anything"));
        assert!(wildcard.allows_namespace("t1", "*"));
        // A held wildcard covers the empty namespace like an admin.
        assert!(wildcard.allows_namespace("t1", ""));

        let admin = with_namespaces(&[], true, "t1");
        assert!(admin.allows_namespace("t1", "anything"));
        assert!(admin.allows_namespace("t1", ""));

        let absent = with_namespaces(&[], false, "t1");
        assert!(!absent.allows_namespace("t1", "a"));
        assert!(!absent.allows_namespace("t1", ""));
    }

    #[test]
    fn allows_namespace_never_crosses_tenants_except_in_the_system_scope() {
        // An admin, or a wildcard holder, of another tenant reaches nothing here.
        assert!(!with_namespaces(&[], true, "other").allows_namespace("t1", "a"));
        assert!(!with_namespaces(&["*"], false, "other").allows_namespace("t1", "a"));
        assert!(!with_namespaces(&["a"], false, "other").allows_namespace("t1", "a"));
        // The system scope (admin, empty tenant) spans every tenant ...
        let system = with_namespaces(&[], true, "");
        assert!(system.allows_namespace("t1", "a"));
        assert!(system.allows_namespace("t2", ""));
        // ... but an empty tenant alone is not the system scope.
        assert!(!with_namespaces(&["*"], false, "").allows_namespace("t1", "a"));
    }

    #[test]
    fn api_token_claims_omit_an_empty_audience() {
        let kp = key_pair();
        let token = kp
            .sign_api_token(
                &plexspaces_proto::security::v1::ApiToken {
                    token_id: "tok-1".into(),
                    user_id: "u".into(),
                    tenant_id: "t1".into(),
                    ..Default::default()
                },
                60,
            )
            .unwrap();
        let payload = token.split('.').nth(1).unwrap();
        let json =
            base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, payload)
                .unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert!(claims.get("aud").is_none(), "{claims}");
        assert_eq!(claims["jti"], "tok-1");
    }

    #[test]
    fn namespaces_claim_defaults_to_none_and_round_trips() {
        let kp = key_pair();
        let now = chrono::Utc::now().timestamp();
        let claims = JwtClaims {
            sub: "u".into(),
            exp: now + 60,
            iat: now,
            tenant_id: "t1".into(),
            namespaces: strings(&["a", "*"]),
            ..Default::default()
        };
        let token = sign_jwt_with_keypair(&kp, &claims).unwrap();
        let decoded = validate_jwt_token_with_keypair(&kp, &token).unwrap();
        assert_eq!(decoded.namespaces, strings(&["a", "*"]));

        let legacy: JwtClaims =
            serde_json::from_str(r#"{"sub":"u","exp":1,"iat":0,"tenant_id":"t1"}"#).unwrap();
        assert!(legacy.namespaces.is_empty());
    }

    /// `cap_requested_namespaces` for a grant in tenant `t1`.
    fn cap(
        minter: &JwtClaims,
        target: Option<(&[String], bool)>,
        requested: &[String],
    ) -> Result<Vec<String>, NamespaceGrantDenied> {
        cap_requested_namespaces(minter, "t1", target, requested)
    }

    #[test]
    fn minter_cap_refuses_over_grants_and_sorts_the_rest() {
        let minter = with_namespaces(&["a", "b"], false, "t1");
        assert_eq!(
            cap(&minter, None, &strings(&["b", "a", "b"])),
            Ok(strings(&["a", "b"]))
        );
        assert_eq!(cap(&minter, None, &[]), Ok(vec![]));
        assert_eq!(
            cap(&minter, None, &strings(&["a", "c"])),
            Err(NamespaceGrantDenied { entry: "c".into() })
        );
        assert_eq!(
            cap(&minter, None, &strings(&["*"])),
            Err(NamespaceGrantDenied { entry: "*".into() })
        );
        let wildcard = with_namespaces(&["*"], false, "t1");
        assert_eq!(
            cap(&wildcard, None, &strings(&["*", "x"])),
            Ok(strings(&["*", "x"]))
        );
        let admin = with_namespaces(&[], true, "t1");
        assert_eq!(cap(&admin, None, &strings(&["*"])), Ok(strings(&["*"])));
    }

    #[test]
    fn minter_cap_refuses_a_grant_in_another_tenant() {
        let admin_of_other = with_namespaces(&[], true, "other");
        assert_eq!(
            cap(&admin_of_other, None, &strings(&["a"])),
            Err(NamespaceGrantDenied { entry: "a".into() })
        );
        assert_eq!(cap(&admin_of_other, None, &[]), Ok(vec![]));
        let system = with_namespaces(&[], true, "");
        assert_eq!(cap(&system, None, &strings(&["a"])), Ok(strings(&["a"])));
    }

    #[test]
    fn grant_denied_names_the_entry() {
        let denied = NamespaceGrantDenied { entry: "c".into() };
        assert_eq!(
            denied.to_string(),
            "namespace \"c\" exceeds the caller's own namespaces"
        );
    }

    #[test]
    fn minter_cap_for_another_user_is_the_intersection() {
        let wildcard = with_namespaces(&["*"], false, "t1");
        let target = strings(&["a"]);
        assert_eq!(
            cap(&wildcard, Some((&target, false)), &strings(&["a"])),
            Ok(strings(&["a"]))
        );
        assert_eq!(
            cap(&wildcard, Some((&target, false)), &strings(&["b"])),
            Err(NamespaceGrantDenied { entry: "b".into() })
        );
        assert_eq!(
            cap(&wildcard, Some((&target, false)), &strings(&["*"])),
            Err(NamespaceGrantDenied { entry: "*".into() })
        );
        let narrow_minter = with_namespaces(&["a"], false, "t1");
        let target_all = strings(&["*"]);
        assert_eq!(
            cap(&narrow_minter, Some((&target_all, false)), &strings(&["b"])),
            Err(NamespaceGrantDenied { entry: "b".into() })
        );
        assert_eq!(
            cap(&narrow_minter, Some((&target_all, false)), &strings(&["a"])),
            Ok(strings(&["a"]))
        );
        let admin = with_namespaces(&[], true, "t1");
        assert_eq!(
            cap(&admin, Some((&[], true)), &strings(&["*"])),
            Ok(strings(&["*"]))
        );
    }

    #[test]
    fn test_validate_token_preserves_claims() {
        let kp = key_pair();
        let now = chrono::Utc::now().timestamp();
        let claims = JwtClaims {
            sub: "test-user".to_string(),
            exp: now + 86400,
            iat: now,
            iss: String::new(),
            aud: vec![],
            tenant_id: "test-tenant".to_string(),
            roles: vec!["admin".to_string(), "developer".to_string()],
            groups: vec![],
            is_admin: true,
            ..Default::default()
        };

        let token = sign_jwt_with_keypair(&kp, &claims).unwrap();

        let auth_header = format!("Bearer {}", token);
        let result = validate_bearer_token_with_keypair(&kp, Some(&auth_header));
        assert!(
            result.is_ok(),
            "Token validation failed: {:?}",
            result.err()
        );

        let validated = result.unwrap();
        assert_eq!(validated.sub, "test-user");
        assert_eq!(validated.tenant_id, "test-tenant");
        assert!(validated.is_admin);
        assert_eq!(validated.roles, vec!["admin", "developer"]);
    }

    #[test]
    fn verified_claims_put_their_valid_roles_in_the_request_context() {
        let claims = claims_with("t1", &["ops", "a,admin", ""]);
        let ctx = claims.to_request_context_default(true);
        assert_eq!(ctx.roles, ["ops"]);
        assert!(ctx.has_role("ops"));
        assert!(claims.to_request_context_default(false).roles.is_empty());
        let mut headers = axum::http::HeaderMap::new();
        claims.stamp_identity_headers(&mut headers);
        assert_eq!(headers["x-user-roles"], "ops");
    }
}
