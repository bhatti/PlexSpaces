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

//! The rules a new API token request must meet, shared by both doors that mint one.
//!
//! ## Purpose
//! The HTTP route (which signs the JWT with the node's key) and the gRPC `CreateApiToken` (which
//! creates the revocable row) validate the same fields; one function keeps their limits from
//! drifting apart.
//!
//! ## Design
//! Only the fields both doors carry are checked here: name, scopes and lifetime. Namespace
//! entries are validated by `plexspaces_common::validate_namespace_entries` and capped by the
//! minter's grant in each door, because the HTTP door can also mint for another user.
//! Signing stays in the node, the only place that holds the key.

/// Lifetime of a token whose request names none.
pub const DEFAULT_TOKEN_TTL_SECS: i64 = 90 * 24 * 3600;
/// Longest lifetime a request may ask for.
pub const MAX_TOKEN_TTL_SECS: i64 = 365 * 24 * 3600;
/// Longest token name.
pub const MAX_TOKEN_NAME_BYTES: usize = 255;
/// Most scopes one token may carry.
pub const MAX_TOKEN_SCOPES: usize = 32;
/// Longest scope string.
pub const MAX_SCOPE_BYTES: usize = 64;

/// Why a token request was refused; the text names the field and the limit.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenRequestError {
    /// The request has no name.
    #[error("name is required")]
    NameRequired,
    /// The name is longer than [`MAX_TOKEN_NAME_BYTES`].
    #[error("name is at most {MAX_TOKEN_NAME_BYTES} bytes")]
    NameTooLong,
    /// More than [`MAX_TOKEN_SCOPES`] scopes.
    #[error("a token carries at most {MAX_TOKEN_SCOPES} scopes")]
    TooManyScopes,
    /// A scope that is empty, longer than [`MAX_SCOPE_BYTES`] or holds characters outside
    /// `A-Z a-z 0-9 : . _ -`.
    #[error("a scope is 1 to {MAX_SCOPE_BYTES} characters of A-Z a-z 0-9 : . _ -")]
    InvalidScope,
    /// The lifetime is outside `1..=`[`MAX_TOKEN_TTL_SECS`].
    #[error("ttl must be between 1 and {MAX_TOKEN_TTL_SECS} seconds (365 days)")]
    TtlOutOfRange,
}

/// A token request that met the rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedTokenRequest {
    /// The scopes to grant; `read` and `write` when the request named none.
    pub scopes: Vec<String>,
    /// Lifetime in seconds.
    pub ttl_secs: i64,
}

/// Checks name, scopes and lifetime of a token request.
///
/// # Errors
/// The first rule the request breaks, in the order name, scopes, lifetime.
pub fn validate_token_request(
    name: &str,
    scopes: &[String],
    ttl_secs: Option<i64>,
) -> Result<ValidatedTokenRequest, TokenRequestError> {
    if name.is_empty() {
        return Err(TokenRequestError::NameRequired);
    }
    if name.len() > MAX_TOKEN_NAME_BYTES {
        return Err(TokenRequestError::NameTooLong);
    }
    if scopes.len() > MAX_TOKEN_SCOPES {
        return Err(TokenRequestError::TooManyScopes);
    }
    let valid_scope = |scope: &String| {
        (1..=MAX_SCOPE_BYTES).contains(&scope.len())
            && scope.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
    };
    if !scopes.iter().all(valid_scope) {
        return Err(TokenRequestError::InvalidScope);
    }
    let ttl_secs = match ttl_secs {
        None => DEFAULT_TOKEN_TTL_SECS,
        Some(ttl) if (1..=MAX_TOKEN_TTL_SECS).contains(&ttl) => ttl,
        Some(_) => return Err(TokenRequestError::TtlOutOfRange),
    };
    let scopes = if scopes.is_empty() {
        vec!["read".to_string(), "write".to_string()]
    } else {
        scopes.to_vec()
    };
    Ok(ValidatedTokenRequest { scopes, ttl_secs })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_plain_request_gets_the_default_scopes_and_lifetime() {
        let ok = validate_token_request("ci", &[], None).unwrap();
        assert_eq!(ok.scopes, scopes(&["read", "write"]));
        assert_eq!(ok.ttl_secs, DEFAULT_TOKEN_TTL_SECS);
        let ok = validate_token_request("ci", &scopes(&["actors:read"]), Some(60)).unwrap();
        assert_eq!((ok.scopes, ok.ttl_secs), (scopes(&["actors:read"]), 60));
    }

    #[test]
    fn each_rule_names_what_it_refuses() {
        let refused = |name: &str, s: &[&str], ttl| validate_token_request(name, &scopes(s), ttl);
        assert_eq!(refused("", &[], None), Err(TokenRequestError::NameRequired));
        assert_eq!(refused(&"n".repeat(256), &[], None), Err(TokenRequestError::NameTooLong));
        assert_eq!(refused("n", &["s"; 33], None), Err(TokenRequestError::TooManyScopes));
        assert_eq!(refused("n", &[""], None), Err(TokenRequestError::InvalidScope));
        assert_eq!(refused("n", &["a b"], None), Err(TokenRequestError::InvalidScope));
        assert_eq!(refused("n", &[&"s".repeat(65)], None), Err(TokenRequestError::InvalidScope));
    }

    #[test]
    fn the_lifetime_is_bounded_on_both_sides_without_overflow() {
        for ttl in [0, -1, MAX_TOKEN_TTL_SECS + 1, i64::MAX, i64::MIN] {
            assert_eq!(
                validate_token_request("n", &[], Some(ttl)),
                Err(TokenRequestError::TtlOutOfRange),
                "{ttl}"
            );
        }
        assert!(validate_token_request("n", &[], Some(1)).is_ok());
        assert!(validate_token_request("n", &[], Some(MAX_TOKEN_TTL_SECS)).is_ok());
    }
}
