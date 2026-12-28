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
/// Most roles one token may carry (the proto's `max_items`).
pub const MAX_TOKEN_ROLES: usize = 16;
/// Longest role string (the proto's `max_len`).
pub const MAX_ROLE_BYTES: usize = 64;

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
    /// More than [`MAX_TOKEN_ROLES`] roles.
    #[error("a token carries at most {MAX_TOKEN_ROLES} roles")]
    TooManyRoles,
    /// A role that is empty, longer than [`MAX_ROLE_BYTES`] or holds characters outside
    /// `A-Z a-z 0-9 . _ -`.
    #[error("a role is 1 to {MAX_ROLE_BYTES} characters of A-Z a-z 0-9 . _ -")]
    InvalidRole,
    /// The lifetime is outside `1..=`[`MAX_TOKEN_TTL_SECS`].
    #[error("ttl must be between 1 and {MAX_TOKEN_TTL_SECS} seconds (365 days)")]
    TtlOutOfRange,
}

/// Checks the shape of the requested roles (count, length, characters), the same bounds the
/// proto declares, so the HTTP door, which has no generated validator, enforces them too.
///
/// # Errors
/// [`TokenRequestError::TooManyRoles`] or [`TokenRequestError::InvalidRole`].
pub fn validate_roles(roles: &[String]) -> Result<(), TokenRequestError> {
    if roles.len() > MAX_TOKEN_ROLES {
        return Err(TokenRequestError::TooManyRoles);
    }
    if roles.iter().all(|role| plexspaces_common::is_valid_role(role)) {
        Ok(())
    } else {
        Err(TokenRequestError::InvalidRole)
    }
}

/// Why the tokens of another user may not be listed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenOwnerError {
    /// A non-admin named a user other than itself.
    #[error("only an admin may list the tokens of another user")]
    AdminOnly,
    /// No such user in the caller's tenant (a user of another tenant is reported the same way
    /// so ids cannot be probed).
    #[error("user not found")]
    NotFound,
    /// The user store failed.
    #[error("auth storage failure: {0}")]
    Storage(String),
}

/// The user whose tokens a list request reads: the caller, or, for an admin, a user of the
/// admin's own tenant (any tenant for the system scope). Shared by the HTTP and gRPC doors so
/// the rule cannot drift.
///
/// # Errors
/// [`TokenOwnerError`].
pub async fn token_list_owner(
    users: &dyn super::UserRepository,
    caller: &plexspaces_common::RequestContext,
    caller_id: &str,
    requested: &str,
) -> Result<String, TokenOwnerError> {
    use plexspaces_common::RequestContextExt;
    if requested.is_empty() || requested == caller_id {
        return Ok(caller_id.to_string());
    }
    if !caller.is_admin() {
        return Err(TokenOwnerError::AdminOnly);
    }
    let user = users
        .find_by_id(requested)
        .await
        .map_err(|e| TokenOwnerError::Storage(e.to_string()))?
        .filter(|user| caller.is_system_admin() || user.tenant_id == caller.tenant_id())
        .ok_or(TokenOwnerError::NotFound)?;
    Ok(user.user_id)
}

/// The role that makes a token an admin token (JWT `is_admin`).
pub const ADMIN_ROLE: &str = "admin";

/// Why a requested role was refused: the minter may not grant it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenRoleError {
    /// The `admin` role was requested by a caller that is not an admin.
    #[error("only an admin may create an admin token")]
    AdminRoleNotAllowed,
    /// A role the caller does not hold.
    #[error("the caller does not hold the role '{0}'")]
    RoleNotHeld(String),
}

/// The roles a new token carries, or the reason the minter may not grant them.
///
/// An admin may grant any role (the request-level limits are in the proto). Any other caller
/// may grant only roles it holds itself and never `admin`, so a regular user mints regular
/// tokens and cannot raise its own privilege through a token. Duplicates are dropped, order is
/// kept.
///
/// # Errors
/// [`TokenRoleError::AdminRoleNotAllowed`] or [`TokenRoleError::RoleNotHeld`].
pub fn grant_token_roles(
    requested: &[String],
    caller_roles: &[String],
    caller_is_admin: bool,
) -> Result<Vec<String>, TokenRoleError> {
    let mut granted: Vec<String> = Vec::with_capacity(requested.len());
    for role in requested {
        if !caller_is_admin {
            if role == ADMIN_ROLE {
                return Err(TokenRoleError::AdminRoleNotAllowed);
            }
            if !caller_roles.contains(role) {
                return Err(TokenRoleError::RoleNotHeld(role.clone()));
            }
        }
        if !granted.contains(role) {
            granted.push(role.clone());
        }
    }
    Ok(granted)
}

/// Whether a token with these roles is an admin token.
pub fn roles_make_admin(roles: &[String]) -> bool {
    roles.iter().any(|r| r == ADMIN_ROLE)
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
            && scope
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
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
        assert_eq!(
            refused(&"n".repeat(256), &[], None),
            Err(TokenRequestError::NameTooLong)
        );
        assert_eq!(
            refused("n", &["s"; 33], None),
            Err(TokenRequestError::TooManyScopes)
        );
        assert_eq!(
            refused("n", &[""], None),
            Err(TokenRequestError::InvalidScope)
        );
        assert_eq!(
            refused("n", &["a b"], None),
            Err(TokenRequestError::InvalidScope)
        );
        assert_eq!(
            refused("n", &[&"s".repeat(65)], None),
            Err(TokenRequestError::InvalidScope)
        );
    }

    #[test]
    fn an_admin_grants_any_role_and_a_regular_user_only_its_own_without_admin() {
        let roles = |items: &[&str]| scopes(items);
        let admin = grant_token_roles(&roles(&["admin", "ci", "ci"]), &[], true).unwrap();
        assert_eq!(admin, roles(&["admin", "ci"]));
        assert!(roles_make_admin(&admin));

        let held = roles(&["developer"]);
        assert_eq!(
            grant_token_roles(&roles(&["developer"]), &held, false).unwrap(),
            roles(&["developer"])
        );
        assert!(grant_token_roles(&[], &held, false).unwrap().is_empty());
        assert_eq!(
            grant_token_roles(&roles(&["admin"]), &roles(&["admin"]), false),
            Err(TokenRoleError::AdminRoleNotAllowed)
        );
        assert_eq!(
            grant_token_roles(&roles(&["billing"]), &held, false),
            Err(TokenRoleError::RoleNotHeld("billing".to_string()))
        );
        assert!(!roles_make_admin(&roles(&["developer"])));
    }

    #[test]
    fn roles_are_bounded_in_count_length_and_characters() {
        assert!(validate_roles(&scopes(&["admin", "ci.runner-1"])).is_ok());
        assert_eq!(
            validate_roles(&scopes(&["r"; 17])),
            Err(TokenRequestError::TooManyRoles)
        );
        for bad in ["", "a b", "a,b", &"r".repeat(65)] {
            assert_eq!(
                validate_roles(&scopes(&[bad])),
                Err(TokenRequestError::InvalidRole),
                "{bad}"
            );
        }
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
