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

//! Node service tokens: the credential a node presents to its peers.
//!
//! Node-to-node gRPC calls (membership, forwarded actor messages, supervision) are
//! authenticated with a short-lived JWT signed with the cluster's shared JWT key. The token
//! proves "this is a cluster node"; the identity a call acts under (system scope or a
//! client's tenant) is stated by the call itself and constrained by the receiver (see
//! `node::grpc_auth`).
//!
//! ## Security properties
//! - Signed and verified by the existing `jsonwebtoken` path; no hand-rolled crypto.
//! - A separate token type: issuer [`NODE_TOKEN_ISSUER`], audience [`NODE_TOKEN_AUDIENCE`] and a
//!   `node:` key id. [`validate_node_token`] requires all of them, zero clock leeway and
//!   `exp`/`nbf`/`aud`/`iss`/`sub`; the user-token validators reject the node issuer and
//!   audience, so neither kind is accepted in place of the other.
//! - Lives [`NODE_TOKEN_TTL_SECS`]; a captured token is replayable until then (there is no
//!   per-call nonce). Rotating the JWT key invalidates every node token at once.
//! - The token is never logged and `NodeTokenMinter` does not implement `Debug`.

use std::sync::{Arc, Mutex};

use jsonwebtoken::{decode, encode, Header, Validation};
use plexspaces_actor::{NodeTokenError, NodeTokenSource};
use plexspaces_common::{Clock, SystemClock};
use serde::Serialize;

use crate::jwt::{JwtClaims, JwtRejection, RejectionKind};
use crate::jwt_keys::JwtKeyPair;

/// Issuer of node tokens. User tokens are issued as `plexspaces`.
pub const NODE_TOKEN_ISSUER: &str = "plexspaces-node";

/// Audience of node tokens: the cluster's node mesh. User tokens carry no such audience.
pub const NODE_TOKEN_AUDIENCE: &str = "plexspaces-node-mesh";

/// Prefix of the JWT `kid` header of node tokens.
const NODE_KID_PREFIX: &str = "node:";

/// Subject prefix of node tokens: `node:<node_id>`.
pub const NODE_SUBJECT_PREFIX: &str = "node:";

/// Tenant claim of node tokens. It is never used to scope a request (the receiver ignores it
/// for node tokens) and is a reserved tenant name that no tenant may use.
pub const NODE_TOKEN_TENANT: &str = "plexspaces-node";

/// Lifetime of a node token in seconds.
pub const NODE_TOKEN_TTL_SECS: i64 = 120;

/// How far before issue time `nbf` is set, in seconds.
///
/// Validation has zero leeway, so a receiver whose clock trails the minter's by a fraction of
/// a second would reject a fresh token as "not yet valid". Backdating `nbf` absorbs that skew
/// without loosening `exp`, which stays exact: a captured token never lives past its TTL.
pub const NODE_TOKEN_NBF_SKEW_SECS: i64 = 5;

/// The issuer claim of `token`, read without verifying anything.
///
/// Only for choosing which validator to run ([`validate_node_token`] or the user validators):
/// both verify the signature and the issuer themselves, so a forged claim here gains nothing.
pub fn peek_issuer(token: &str) -> Option<String> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value.get("iss")?.as_str().map(str::to_string)
}

/// Verifies a node token against `key_pair` and returns its claims.
///
/// ## Errors
/// The token is not signed by the key, is expired or not yet valid (no leeway), lacks or
/// mismatches the node issuer, audience, `node:` key id or subject prefix.
pub fn validate_node_token(key_pair: &JwtKeyPair, token: &str) -> Result<JwtClaims, JwtRejection> {
    let bad_token = |detail: &dyn std::fmt::Display| {
        JwtRejection::new(
            RejectionKind::BadToken,
            format_args!("node token: {detail}"),
        )
    };
    let header = jsonwebtoken::decode_header(token).map_err(|e| bad_token(&e))?;
    if !header
        .kid
        .as_deref()
        .is_some_and(|k| k.starts_with(NODE_KID_PREFIX))
    {
        return Err(bad_token(&"key id"));
    }
    let mut validation = Validation::new(key_pair.algorithm());
    validation.leeway = 0;
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.set_audience(&[NODE_TOKEN_AUDIENCE]);
    validation.set_issuer(&[NODE_TOKEN_ISSUER]);
    validation.set_required_spec_claims(&["exp", "nbf", "aud", "iss", "sub"]);
    let claims = decode::<JwtClaims>(token, key_pair.decoding_key(), &validation)
        .map_err(|e| JwtRejection::from_decode(&e))?
        .claims;
    if !claims.sub.starts_with(NODE_SUBJECT_PREFIX) {
        return Err(JwtRejection::new(
            RejectionKind::Refused,
            "node token: subject",
        ));
    }
    Ok(claims)
}

#[derive(Serialize)]
struct NodeClaims<'a> {
    sub: String,
    iss: &'a str,
    aud: &'a str,
    exp: i64,
    iat: i64,
    nbf: i64,
    tenant_id: &'a str,
}

struct CachedToken {
    token: String,
    expires_at: i64,
}

/// Mints and caches the node token of one node; the [`NodeTokenSource`] of its connection manager.
///
/// A cached token is reused until half of its lifetime has passed, so a call never carries a
/// token that is about to expire and signing happens once per half-lifetime, not per call.
pub struct NodeTokenMinter {
    key_pair: Arc<JwtKeyPair>,
    node_id: String,
    ttl_secs: i64,
    clock: Arc<dyn Clock>,
    cached: Mutex<Option<CachedToken>>,
}

impl NodeTokenMinter {
    /// A minter for `node_id` signing with `key_pair`, on the system clock.
    pub fn new(key_pair: Arc<JwtKeyPair>, node_id: impl Into<String>) -> Self {
        Self::with_clock(
            key_pair,
            node_id,
            NODE_TOKEN_TTL_SECS,
            Arc::new(SystemClock),
        )
    }

    /// A minter with an explicit lifetime and clock, so minting and caching are testable
    /// without waiting.
    ///
    /// `jsonwebtoken` checks `exp`/`nbf` of a *received* token against the system clock, not
    /// this one. A test that validates what it mints therefore starts its `ManualClock` at the
    /// current system time (or deliberately in the past or future to get an expired or
    /// not-yet-valid token).
    pub fn with_clock(
        key_pair: Arc<JwtKeyPair>,
        node_id: impl Into<String>,
        ttl_secs: i64,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            key_pair,
            node_id: node_id.into(),
            ttl_secs,
            clock,
            cached: Mutex::new(None),
        }
    }
}

impl NodeTokenSource for NodeTokenMinter {
    fn bearer_token(&self) -> Result<String, NodeTokenError> {
        let now = self.clock.now_ms().div_euclid(1000);
        let mut cached = self
            .cached
            .lock()
            .map_err(|_| NodeTokenError::CachePoisoned)?;
        if let Some(c) = cached.as_ref() {
            if now + self.ttl_secs / 2 < c.expires_at {
                return Ok(c.token.clone());
            }
        }
        let expires_at = now + self.ttl_secs;
        let claims = NodeClaims {
            sub: format!("{NODE_SUBJECT_PREFIX}{}", self.node_id),
            iss: NODE_TOKEN_ISSUER,
            aud: NODE_TOKEN_AUDIENCE,
            exp: expires_at,
            iat: now,
            nbf: now - NODE_TOKEN_NBF_SKEW_SECS,
            tenant_id: NODE_TOKEN_TENANT,
        };
        let mut header = Header::new(self.key_pair.algorithm());
        header.kid = Some(format!("{NODE_KID_PREFIX}{}", self.key_pair.kid()));
        let token = encode(&header, &claims, self.key_pair.encoding_key())
            .map_err(|e| NodeTokenError::Sign(Box::new(e)))?;
        *cached = Some(CachedToken {
            token: token.clone(),
            expires_at,
        });
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::{sign_jwt_with_keypair, validate_jwt_token_with_keypair};
    use plexspaces_common::ManualClock;
    use std::time::Duration;

    fn key() -> Arc<JwtKeyPair> {
        Arc::new(JwtKeyPair::generate_es256().unwrap())
    }

    /// A manual clock showing the system time shifted by `offset_secs`. `jsonwebtoken` judges
    /// `exp`/`nbf` against the system clock, so a token that must validate is minted from a
    /// clock that starts at the system time, and an expired or premature one from a shifted one.
    fn clock_at(offset_secs: i64) -> Arc<ManualClock> {
        Arc::new(ManualClock::at(SystemClock.now_ms() + offset_secs * 1000))
    }

    fn minter_at(key: Arc<JwtKeyPair>, clock: Arc<ManualClock>) -> NodeTokenMinter {
        NodeTokenMinter::with_clock(key, "n1", NODE_TOKEN_TTL_SECS, clock)
    }

    /// Signs arbitrary claims as a node token with the given `kid`, for malformed-token tests.
    fn forge(key: &JwtKeyPair, kid: &str, claims: serde_json::Value) -> String {
        let mut header = Header::new(key.algorithm());
        header.kid = Some(kid.to_string());
        encode(&header, &claims, key.encoding_key()).unwrap()
    }

    fn node_claims(sub: &str) -> serde_json::Map<String, serde_json::Value> {
        let now = SystemClock.now_ms() / 1000;
        serde_json::json!({
            "sub": sub, "iss": NODE_TOKEN_ISSUER, "aud": NODE_TOKEN_AUDIENCE,
            "exp": now + 60, "iat": now, "nbf": now - 1, "tenant_id": NODE_TOKEN_TENANT,
        })
        .as_object()
        .unwrap()
        .clone()
    }

    fn user_token(key: &JwtKeyPair, iss: &str, aud: Vec<String>) -> String {
        let now = chrono::Utc::now().timestamp();
        sign_jwt_with_keypair(
            key,
            &JwtClaims {
                sub: "node:n1".into(),
                exp: now + 600,
                iat: now,
                iss: iss.into(),
                aud,
                tenant_id: "t".into(),
                roles: vec![],
                groups: vec![],
                is_admin: false,
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn a_minted_token_verifies_as_a_node_token() {
        let key = key();
        let token = minter_at(key.clone(), clock_at(0)).bearer_token().unwrap();
        let claims = validate_node_token(&key, &token).unwrap();
        assert_eq!(claims.sub, "node:n1");
        assert!(!claims.is_admin);
        assert_eq!(peek_issuer(&token).as_deref(), Some(NODE_TOKEN_ISSUER));
    }

    #[test]
    fn a_node_token_is_not_accepted_as_a_user_token() {
        let key = key();
        let token = minter_at(key.clone(), clock_at(0)).bearer_token().unwrap();
        let rejection = validate_jwt_token_with_keypair(&key, &token).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::Refused);
        assert_eq!(rejection.message(), "invalid credential");
    }

    #[test]
    fn a_user_token_is_not_accepted_as_a_node_token() {
        let key = key();
        for token in [
            user_token(&key, "plexspaces", vec![]),
            // Right issuer but no node audience or node key id.
            user_token(&key, NODE_TOKEN_ISSUER, vec![]),
            user_token(&key, NODE_TOKEN_ISSUER, vec![NODE_TOKEN_AUDIENCE.into()]),
        ] {
            let rejection = validate_node_token(&key, &token).unwrap_err();
            assert_eq!(rejection.kind(), RejectionKind::BadToken);
            assert_eq!(rejection.message(), "invalid credential");
        }
    }

    #[test]
    fn user_validation_rejects_the_node_audience_whatever_the_issuer() {
        let key = key();
        let token = user_token(&key, "plexspaces", vec![NODE_TOKEN_AUDIENCE.into()]);
        let rejection = validate_jwt_token_with_keypair(&key, &token).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::Refused);
        assert_eq!(rejection.message(), "invalid credential");
    }

    #[test]
    fn the_token_is_cached_until_half_its_lifetime_has_passed() {
        let clock = clock_at(0);
        let minter = minter_at(key(), clock.clone());
        let first = minter.bearer_token().unwrap();
        clock.advance(Duration::from_secs((NODE_TOKEN_TTL_SECS / 2 - 10) as u64));
        assert_eq!(minter.bearer_token().unwrap(), first);
        clock.advance(Duration::from_secs(20));
        assert_ne!(
            minter.bearer_token().unwrap(),
            first,
            "refreshed after half the lifetime"
        );
    }

    #[test]
    fn an_expired_token_is_rejected_with_no_leeway() {
        let key = key();
        // Expired one second ago: a 60 second user-token leeway would still accept it.
        let token = minter_at(key.clone(), clock_at(-NODE_TOKEN_TTL_SECS - 1))
            .bearer_token()
            .unwrap();
        let rejection = validate_node_token(&key, &token).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::Expired);
    }

    #[test]
    fn a_token_that_is_not_yet_valid_is_rejected() {
        let key = key();
        let token = minter_at(key.clone(), clock_at(30)).bearer_token().unwrap();
        let rejection = validate_node_token(&key, &token).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::Expired);
    }

    #[test]
    fn a_receiver_whose_clock_trails_the_minter_by_less_than_the_skew_accepts_a_fresh_token() {
        let key = key();
        // The minter's clock is 3s ahead of the receiver's (the system clock).
        let token = minter_at(key.clone(), clock_at(NODE_TOKEN_NBF_SKEW_SECS - 2))
            .bearer_token()
            .unwrap();
        assert!(validate_node_token(&key, &token).is_ok());
        // Past the skew the token is still premature.
        let token = minter_at(key.clone(), clock_at(NODE_TOKEN_NBF_SKEW_SECS + 3))
            .bearer_token()
            .unwrap();
        let rejection = validate_node_token(&key, &token).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::Expired);
    }

    #[test]
    fn backdating_nbf_does_not_extend_the_lifetime() {
        let key = key();
        let clock = clock_at(0);
        let token = minter_at(key.clone(), clock.clone())
            .bearer_token()
            .unwrap();
        let claims = validate_node_token(&key, &token).unwrap();
        assert_eq!(claims.exp - claims.iat, NODE_TOKEN_TTL_SECS);
    }

    #[test]
    fn a_token_signed_with_another_key_is_rejected() {
        let token = minter_at(key(), clock_at(0)).bearer_token().unwrap();
        let rejection = validate_node_token(&key(), &token).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::BadToken);
    }

    #[test]
    fn a_subject_without_the_node_prefix_is_rejected() {
        let key = key();
        let ok = forge(&key, "node:k", node_claims("node:n1").into());
        assert!(validate_node_token(&key, &ok).is_ok());
        let bad = forge(&key, "node:k", node_claims("n1").into());
        let rejection = validate_node_token(&key, &bad).unwrap_err();
        assert_eq!(rejection.message(), "invalid credential");
        assert_eq!(rejection.kind(), RejectionKind::Refused);
    }

    #[test]
    fn a_poisoned_token_cache_is_a_typed_error_not_a_token() {
        let minter = Arc::new(minter_at(key(), clock_at(0)));
        let holder = minter.clone();
        let poisoner = std::thread::spawn(move || {
            let _guard = holder.cached.lock().unwrap();
            panic!("poison the cache lock");
        });
        let panic = poisoner.join().unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"poison the cache lock"));
        assert!(matches!(
            minter.bearer_token(),
            Err(NodeTokenError::CachePoisoned)
        ));
    }

    #[test]
    fn a_token_without_nbf_is_rejected() {
        let key = key();
        let mut claims = node_claims("node:n1");
        claims.remove("nbf");
        let token = forge(&key, "node:k", claims.into());
        let rejection = validate_node_token(&key, &token).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::BadToken);
        assert_eq!(rejection.message(), "invalid credential");
    }

    #[test]
    fn a_token_whose_key_id_is_not_a_node_key_id_is_rejected() {
        let key = key();
        let token = forge(&key, "user:k", node_claims("node:n1").into());
        let rejection = validate_node_token(&key, &token).unwrap_err();
        assert_eq!(rejection.message(), "invalid credential");
        assert_eq!(rejection.kind(), RejectionKind::BadToken);
    }

    #[test]
    fn a_key_id_tampered_after_signing_is_rejected() {
        use base64::Engine;
        let key = key();
        let token = minter_at(key.clone(), clock_at(0)).bearer_token().unwrap();
        let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let mut header: serde_json::Value =
            serde_json::from_slice(&engine.decode(&parts[0]).unwrap()).unwrap();
        header["kid"] = "node:other".into();
        parts[0] = engine.encode(serde_json::to_vec(&header).unwrap());
        // The signature covers the header, so the node-looking kid does not verify.
        let rejection = validate_node_token(&key, &parts.join(".")).unwrap_err();
        assert_eq!(rejection.kind(), RejectionKind::BadToken);
        assert_eq!(rejection.message(), "invalid credential");
    }

    #[test]
    fn peek_issuer_returns_none_for_garbage() {
        use base64::Engine;
        let not_json = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("not json");
        let no_iss = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("{\"sub\":\"x\"}");
        for garbage in [
            "garbage".to_string(),
            "a.b.c".to_string(),
            "a.!!!.c".to_string(),
            format!("a.{not_json}.c"),
            format!("a.{no_iss}.c"),
            String::new(),
        ] {
            assert_eq!(peek_issuer(&garbage), None, "{garbage}");
        }
    }
}
