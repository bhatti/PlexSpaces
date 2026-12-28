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

//! Validation of tenant and namespace names.
//!
//! ## Purpose
//! Tenant and namespace names end up in storage keys, metric scopes and headers. One definition
//! of what a valid name is (and which tenant names the platform keeps for itself) is shared by
//! tenant creation and the gRPC auth layer, so a name accepted in one place is accepted in the
//! other and a reserved name can never be a tenant.

use crate::NO_AUTH_TENANT_ID;

/// Longest tenant or namespace name in bytes.
pub const MAX_SCOPE_NAME_BYTES: usize = 128;

/// The tenant under which the node publishes its configured service links to the object
/// registry at startup (`service_initialization::publish_service_links`). It is reserved (see
/// [`RESERVED_TENANT_NAMES`]) so no caller can hold it.
pub const INTERNAL_PUBLICATION_TENANT: &str = "plexspaces";

/// Tenant names the platform uses itself: the synthetic tenant of node tokens, the shared
/// metric scope for everything past the series cap, the system scope, and
/// [`INTERNAL_PUBLICATION_TENANT`].
///
/// Decision: a name is reserved by rejecting it at every door where a tenant is claimed or
/// stored from outside (docs/security.md, "Reserved tenant names").
pub const RESERVED_TENANT_NAMES: [&str; 4] = [
    "plexspaces-node",
    "__other__",
    "system",
    INTERNAL_PUBLICATION_TENANT,
];

/// Why a tenant or namespace name is not acceptable.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ScopeNameError {
    /// An empty name (the empty tenant is the system scope, which no tenant may claim).
    #[error("name is empty")]
    Empty,
    /// Longer than [`MAX_SCOPE_NAME_BYTES`].
    #[error("name is longer than {MAX_SCOPE_NAME_BYTES} bytes")]
    TooLong,
    /// Contains characters outside `[A-Za-z0-9._-]`.
    #[error("name contains characters outside [A-Za-z0-9._-]")]
    InvalidCharacters,
    /// Only dots (`.`, `..`): names become path segments, where these navigate.
    #[error("name consists only of dots")]
    DotsOnly,
    /// A name reserved for the platform.
    #[error("tenant name is reserved")]
    Reserved,
}

fn check_charset(name: &str) -> Result<(), ScopeNameError> {
    if name.len() > MAX_SCOPE_NAME_BYTES {
        return Err(ScopeNameError::TooLong);
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ScopeNameError::InvalidCharacters);
    }
    if !name.is_empty() && name.bytes().all(|b| b == b'.') {
        return Err(ScopeNameError::DotsOnly);
    }
    Ok(())
}

/// Validates a tenant name; the one function every door that names a tenant calls with the
/// node's actual authentication mode. Reserved names match ignoring ASCII case. With
/// `auth_enabled` the no-auth tenant [`NO_AUTH_TENANT_ID`] is reserved too: it stands in for
/// "no identity" and must not be claimable by a real tenant; with auth off it is usable.
pub fn validate_tenant_name(name: &str, auth_enabled: bool) -> Result<(), ScopeNameError> {
    if name.is_empty() {
        return Err(ScopeNameError::Empty);
    }
    check_charset(name)?;
    let reserved = RESERVED_TENANT_NAMES
        .iter()
        .any(|r| r.eq_ignore_ascii_case(name));
    if reserved || (auth_enabled && name.eq_ignore_ascii_case(NO_AUTH_TENANT_ID)) {
        return Err(ScopeNameError::Reserved);
    }
    Ok(())
}

/// Validates a namespace name; empty means "any" and is allowed.
pub fn validate_namespace_name(name: &str) -> Result<(), ScopeNameError> {
    check_charset(name)
}

/// Validates the client-chosen part of a thin node id (`thin:{tenant}:{client id}`) with the
/// scope-name rule; empty is allowed (the server then assigns a ULID). `:` and `@` are outside
/// the charset, so a client id cannot forge another tenant's id prefix
/// (docs/security.md, "Thin node registration").
pub fn validate_node_client_id(id: &str) -> Result<(), ScopeNameError> {
    check_charset(id)
}

/// Validates an application id. It is the application's namespace and a directory name in the
/// persisted-app layout, so it must be a valid namespace name and not empty. One definition
/// serves HTTP deploy, gRPC deploy, undeploy and the startup loader.
pub fn validate_application_id(id: &str) -> Result<(), ScopeNameError> {
    if id.is_empty() {
        return Err(ScopeNameError::Empty);
    }
    validate_namespace_name(id)
}

/// Entry of a namespace list that stands for every namespace of the token's tenant.
pub const NAMESPACE_WILDCARD: &str = "*";

/// Most entries a namespace list (token claim, user row, OIDC group mapping) may hold; the
/// list rides in every token and request header, so it is bounded. Readers that query once per
/// listed namespace (the dashboard's peer object listing) rely on this bound.
pub const MAX_NAMESPACE_ENTRIES: usize = 64;

/// Why a namespace list is not acceptable.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NamespaceListError {
    /// More than [`MAX_NAMESPACE_ENTRIES`] entries.
    #[error("namespace list has more than {MAX_NAMESPACE_ENTRIES} entries")]
    TooMany,
    /// An entry is neither the wildcard nor a valid namespace name (an empty entry is `Empty`).
    #[error("invalid namespace entry: {0}")]
    Entry(ScopeNameError),
}

/// Validates a namespace list: each entry is [`NAMESPACE_WILDCARD`] or a valid, non-empty
/// namespace name. Empty entries are rejected (unlike [`validate_namespace_name`], where empty
/// means "any"), because an empty entry in a grant list would be ambiguous. One definition
/// serves every issuance path: CLI, HTTP and gRPC token mint, user grants (`GetOrCreateByEmail`, `SetUserGrants`), OIDC config.
pub fn validate_namespace_entries(entries: &[String]) -> Result<(), NamespaceListError> {
    if entries.len() > MAX_NAMESPACE_ENTRIES {
        return Err(NamespaceListError::TooMany);
    }
    for entry in entries {
        if entry == NAMESPACE_WILDCARD {
            continue;
        }
        if entry.is_empty() {
            return Err(NamespaceListError::Entry(ScopeNameError::Empty));
        }
        validate_namespace_name(entry).map_err(NamespaceListError::Entry)?;
    }
    Ok(())
}

/// Validates the extra namespaces an application's code may message and spawn in
/// (`ApplicationSpec.allowed_namespaces`): explicit, non-empty namespace names only. Unlike
/// [`validate_namespace_entries`] the wildcard is refused (it fails the namespace charset like any
/// other stray character), so code never holds the whole tenant.
pub fn validate_explicit_namespaces(entries: &[String]) -> Result<(), NamespaceListError> {
    if entries.len() > MAX_NAMESPACE_ENTRIES {
        return Err(NamespaceListError::TooMany);
    }
    for entry in entries {
        if entry.is_empty() {
            return Err(NamespaceListError::Entry(ScopeNameError::Empty));
        }
        validate_namespace_name(entry).map_err(NamespaceListError::Entry)?;
    }
    Ok(())
}

/// The canonical form of a validated namespace list: sorted, without duplicates, and just
/// [`NAMESPACE_WILDCARD`] when it is present (the wildcard covers every name, so the names
/// carry no information). Applied when a list is stored (user row, OIDC group mapping) so equal
/// grants compare and display equally.
pub fn normalize_namespace_entries(entries: &[String]) -> Vec<String> {
    if entries.iter().any(|entry| entry == NAMESPACE_WILDCARD) {
        return vec![NAMESPACE_WILDCARD.to_string()];
    }
    let mut normalized = entries.to_vec();
    normalized.sort();
    normalized.dedup();
    normalized
}

/// Whether a grant covers namespace `ns`: `held` entries, or every namespace when `admin`.
///
/// The one rule behind both the token claim (`JwtClaims::allows_namespace`) and the request
/// context (`RequestContextExt::authorize_namespace`), so a claim and the context built from it
/// cannot drift. An admin and a holder of [`NAMESPACE_WILDCARD`] (so also a delegated node call,
/// which carries the wildcard) cover every namespace including the empty one ("no namespace
/// named"); any other grant covers only a non-empty `ns` equal to one of its entries. A requested
/// `"*"` equals only a held `"*"`. An empty grant covers nothing (fail closed).
///
/// Decision: the empty namespace is covered only by a wildcard or an admin, so a restricted
/// token cannot reach tenant-wide scope by naming nothing (docs/security.md, "Rejected
/// alternatives behind the code comments").
pub fn namespace_grant_covers(held: &[String], admin: bool, ns: &str) -> bool {
    admin
        || held.iter().any(|entry| entry == NAMESPACE_WILDCARD)
        || (!ns.is_empty() && held.iter().any(|entry| entry == ns))
}

/// The namespaces a grant may LIST: `None` when it covers the empty namespace (admin or
/// wildcard: no restriction), else `Some` of its non-empty entries, which is empty for a grant
/// that lists nothing.
///
/// Derived from [`namespace_grant_covers`] (whoever may name the empty namespace sees every
/// namespace, everyone else what the grant names), so the point rule and the list rule cannot
/// drift. The shape is the one of `DiscoverOptions.namespaces`: `None` filters nothing and
/// `Some(empty)` matches nothing. Use this where a query needs the SET (a storage filter);
/// a row-by-row check uses the point rule itself.
pub fn namespaces_grant_lists(held: &[String], admin: bool) -> Option<Vec<String>> {
    if namespace_grant_covers(held, admin, "") {
        return None;
    }
    Some(
        held.iter()
            .filter(|entry| !entry.is_empty())
            .cloned()
            .collect(),
    )
}

/// Header the auth layers stamp with the authenticated tenant.
pub const TENANT_HEADER: &str = "x-tenant-id";

/// Header carrying the namespace a request acts in; the client names it, so it is not an
/// identity header.
pub const NAMESPACE_HEADER: &str = "x-namespace";

/// Header the auth layers stamp with the authenticated user.
pub const USER_ID_HEADER: &str = "x-user-id";

/// Header the auth layers stamp with the admin flag of the verified claims.
pub const ADMIN_HEADER: &str = "x-admin";

/// Header the JWT layer stamps with the comma-joined roles of the verified claims.
pub const ROLES_HEADER: &str = "x-user-roles";

/// Header the JWT layer stamps with the comma-joined groups of the verified claims.
pub const GROUPS_HEADER: &str = "x-user-groups";

/// Header the auth layers stamp from the verified claims with the namespaces the caller may
/// reach: exactly `*`, or comma-joined namespace names (see [`allowed_namespaces_header_value`]).
/// Stripped from every client request, never forwarded to a peer node, never exposed to actors.
///
/// Defined here, beside the value codec, because the blob servers (no actor dependency) read it
/// too; the actor crate re-exports it.
pub const ALLOWED_NAMESPACES_HEADER: &str = "x-allowed-namespaces";

/// Longest role, in bytes.
pub const MAX_ROLE_BYTES: usize = 64;

/// Whether `role` is a name the node accepts: 1 to [`MAX_ROLE_BYTES`] of ASCII letters, digits,
/// `.`, `_` and `-`. The charset has no comma, so a role list can ride in the comma-joined
/// `x-user-roles` header; tokens are minted with it and an embedder's declared roles must match.
pub fn is_valid_role(role: &str) -> bool {
    (1..=MAX_ROLE_BYTES).contains(&role.len())
        && role
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `held` contains at least one of `required`: the one role-match rule shared by method
/// policies and actor `rbac` facets, so the two cannot drift.
pub fn holds_any_role(held: &[String], required: &[String]) -> bool {
    required.iter().any(|role| held.contains(role))
}

/// The value of the trusted `x-user-roles` header for `roles`: the valid names, comma-joined.
/// Invalid entries (such as `a,admin`, which would smuggle a second role) are dropped: a claim is
/// validated when it is issued, and this is the last line of defence for one that was not.
pub fn roles_header_value(roles: &[String]) -> String {
    roles
        .iter()
        .filter(|role| is_valid_role(role))
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(",")
}

/// The roles a trusted `x-user-roles` value stands for (the inverse of [`roles_header_value`]).
pub fn parse_roles_header(value: &str) -> Vec<String> {
    value
        .split(',')
        .filter(|role| is_valid_role(role))
        .map(str::to_string)
        .collect()
}

/// The value of the trusted `x-allowed-namespaces` header for a caller holding `held` (or
/// everything when `admin`): exactly [`NAMESPACE_WILDCARD`] for an admin or a holder of the
/// wildcard, else the entries joined by commas (the entry charset has no comma), empty for none.
///
/// Entries that are not valid non-empty namespace names (such as `a,*`, which would otherwise
/// smuggle a second entry through the comma join) are dropped: a claim is validated when it is
/// issued, and this is the last line of defence for a claim that was not.
pub fn allowed_namespaces_header_value(held: &[String], admin: bool) -> String {
    if admin || held.iter().any(|entry| entry == NAMESPACE_WILDCARD) {
        return NAMESPACE_WILDCARD.to_string();
    }
    held.iter()
        .filter(|entry| !entry.is_empty() && validate_namespace_name(entry).is_ok())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(",")
}

/// The grant a trusted `x-allowed-namespaces` value stands for (the inverse of
/// [`allowed_namespaces_header_value`]): empty segments and entries that are neither the wildcard
/// nor a valid namespace name are skipped, so an empty value is an empty grant.
pub fn parse_allowed_namespaces_header(value: &str) -> Vec<String> {
    value
        .split(',')
        .filter(|entry| {
            !entry.is_empty()
                && (*entry == NAMESPACE_WILDCARD || validate_namespace_name(entry).is_ok())
        })
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn holds_any_role_needs_one_match() {
        let held = vec!["a".to_string(), "b".to_string()];
        assert!(super::holds_any_role(&held, &["x".into(), "b".into()]));
        assert!(!super::holds_any_role(&held, &["x".into()]));
        assert!(!super::holds_any_role(&held, &[]));
    }

    use super::*;

    #[test]
    fn a_role_header_carries_only_valid_roles_and_round_trips() {
        let roles = |names: &[&str]| names.iter().map(|r| r.to_string()).collect::<Vec<_>>();
        assert_eq!(roles_header_value(&roles(&["ops", "a.b_c-d"])), "ops,a.b_c-d");
        assert_eq!(roles_header_value(&roles(&["a,admin", "", "has space", "ok"])), "ok");
        assert_eq!(parse_roles_header("ops,a.b_c-d"), roles(&["ops", "a.b_c-d"]));
        assert!(parse_roles_header("").is_empty());
        assert!(!is_valid_role(&"x".repeat(MAX_ROLE_BYTES + 1)));
    }

    #[test]
    fn normalized_lists_are_sorted_deduplicated_and_subsumed_by_the_wildcard() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            normalize_namespace_entries(&list(&["b", "a", "b"])),
            list(&["a", "b"])
        );
        assert_eq!(
            normalize_namespace_entries(&list(&["b", "*", "a"])),
            list(&["*"])
        );
        assert!(normalize_namespace_entries(&[]).is_empty());
    }

    #[test]
    fn namespace_lists_accept_names_and_wildcard() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(validate_namespace_entries(&[]).is_ok());
        assert!(validate_namespace_entries(&list(&["a", "b.1", "*"])).is_ok());
    }

    #[test]
    fn explicit_namespaces_refuse_the_wildcard_empty_and_bad_names() {
        let one = |s: &str| vec![s.to_string()];
        assert!(validate_explicit_namespaces(&[]).is_ok());
        assert!(validate_explicit_namespaces(&["a".to_string(), "b.1".to_string()]).is_ok());
        assert_eq!(
            validate_explicit_namespaces(&one("*")),
            Err(NamespaceListError::Entry(ScopeNameError::InvalidCharacters))
        );
        assert_eq!(
            validate_explicit_namespaces(&one("")),
            Err(NamespaceListError::Entry(ScopeNameError::Empty))
        );
        assert_eq!(
            validate_explicit_namespaces(&one("a/b")),
            Err(NamespaceListError::Entry(ScopeNameError::InvalidCharacters))
        );
        let many = vec!["a".to_string(); MAX_NAMESPACE_ENTRIES + 1];
        assert_eq!(
            validate_explicit_namespaces(&many),
            Err(NamespaceListError::TooMany)
        );
    }

    #[test]
    fn namespace_lists_reject_bad_entries_and_oversize() {
        let one = |s: &str| vec![s.to_string()];
        assert_eq!(
            validate_namespace_entries(&one("")),
            Err(NamespaceListError::Entry(ScopeNameError::Empty))
        );
        assert_eq!(
            validate_namespace_entries(&one("a/b")),
            Err(NamespaceListError::Entry(ScopeNameError::InvalidCharacters))
        );
        assert_eq!(
            validate_namespace_entries(&one("a*")),
            Err(NamespaceListError::Entry(ScopeNameError::InvalidCharacters))
        );
        assert_eq!(
            validate_namespace_entries(&one(&"a".repeat(129))),
            Err(NamespaceListError::Entry(ScopeNameError::TooLong))
        );
        let many = vec!["a".to_string(); MAX_NAMESPACE_ENTRIES + 1];
        assert_eq!(
            validate_namespace_entries(&many),
            Err(NamespaceListError::TooMany)
        );
        assert!(validate_namespace_entries(&many[..MAX_NAMESPACE_ENTRIES]).is_ok());
    }

    #[test]
    fn ordinary_names_are_valid() {
        assert!(validate_tenant_name("acme-1.prod_x", true).is_ok());
        assert!(validate_tenant_name("01HZX3Q8V9T2B7M4N5P6R7S8T9", true).is_ok());
        assert!(validate_namespace_name("").is_ok());
        assert!(validate_namespace_name("ns.1").is_ok());
    }

    #[test]
    fn malformed_names_are_rejected() {
        assert_eq!(validate_tenant_name("", false), Err(ScopeNameError::Empty));
        assert_eq!(
            validate_tenant_name(&"a".repeat(129), false),
            Err(ScopeNameError::TooLong)
        );
        assert_eq!(
            validate_tenant_name("a b", false),
            Err(ScopeNameError::InvalidCharacters)
        );
        assert_eq!(
            validate_namespace_name("a/b"),
            Err(ScopeNameError::InvalidCharacters)
        );
        assert_eq!(
            validate_namespace_name("é"),
            Err(ScopeNameError::InvalidCharacters)
        );
    }

    #[test]
    fn node_client_ids_follow_the_scope_name_rule() {
        assert!(validate_node_client_id("").is_ok());
        assert!(validate_node_client_id("edge-1.a_b").is_ok());
        assert!(validate_node_client_id(&"a".repeat(MAX_SCOPE_NAME_BYTES)).is_ok());
        for bad in ["a:b", "a@b", "a\0b", "a\nb", "a\u{7f}", "a b", "a/b", "é"] {
            assert_eq!(
                validate_node_client_id(bad),
                Err(ScopeNameError::InvalidCharacters),
                "{bad:?}"
            );
        }
        assert_eq!(
            validate_node_client_id(&"a".repeat(MAX_SCOPE_NAME_BYTES + 1)),
            Err(ScopeNameError::TooLong)
        );
        for dots in [".", ".."] {
            assert_eq!(validate_node_client_id(dots), Err(ScopeNameError::DotsOnly));
        }
    }

    #[test]
    fn dot_only_names_are_rejected_because_they_navigate_paths() {
        for name in [".", ".."] {
            assert_eq!(
                validate_tenant_name(name, false),
                Err(ScopeNameError::DotsOnly)
            );
            assert_eq!(validate_namespace_name(name), Err(ScopeNameError::DotsOnly));
            assert_eq!(validate_application_id(name), Err(ScopeNameError::DotsOnly));
        }
        assert!(validate_application_id("v1.2.3").is_ok());
    }

    #[test]
    fn application_ids_are_non_empty_path_safe_names() {
        assert!(validate_application_id("my-app").is_ok());
        assert!(validate_application_id("App_123").is_ok());
        assert_eq!(validate_application_id(""), Err(ScopeNameError::Empty));
        assert_eq!(
            validate_application_id("../etc"),
            Err(ScopeNameError::InvalidCharacters)
        );
        assert_eq!(
            validate_application_id("/etc/passwd"),
            Err(ScopeNameError::InvalidCharacters)
        );
        assert_eq!(
            validate_application_id("app/sub"),
            Err(ScopeNameError::InvalidCharacters)
        );
        assert_eq!(
            validate_application_id(&"a".repeat(129)),
            Err(ScopeNameError::TooLong)
        );
    }

    #[test]
    fn reserved_names_are_rejected_and_default_only_with_auth() {
        for name in RESERVED_TENANT_NAMES {
            assert_eq!(
                validate_tenant_name(name, false),
                Err(ScopeNameError::Reserved)
            );
        }
        assert_eq!(
            validate_tenant_name("default", true),
            Err(ScopeNameError::Reserved)
        );
        assert!(validate_tenant_name("default", false).is_ok());
    }

    #[test]
    fn reserved_names_match_ignoring_ascii_case() {
        for name in RESERVED_TENANT_NAMES {
            let upper = name.to_ascii_uppercase();
            assert_eq!(
                validate_tenant_name(&upper, false),
                Err(ScopeNameError::Reserved)
            );
        }
        assert_eq!(
            validate_tenant_name("Default", true),
            Err(ScopeNameError::Reserved)
        );
        assert_eq!(
            validate_tenant_name("DEFAULT", true),
            Err(ScopeNameError::Reserved)
        );
        assert!(validate_tenant_name("DEFAULT", false).is_ok());
    }

    #[test]
    fn the_internal_publication_tenant_is_reserved() {
        assert!(RESERVED_TENANT_NAMES.contains(&INTERNAL_PUBLICATION_TENANT));
        assert_eq!(
            validate_tenant_name(INTERNAL_PUBLICATION_TENANT, true),
            Err(ScopeNameError::Reserved)
        );
    }

    #[test]
    fn the_service_link_publication_tenant_is_reserved_but_the_node_can_still_use_it() {
        use crate::RequestContextExt;
        for auth_enabled in [true, false] {
            assert_eq!(
                validate_tenant_name("plexspaces", auth_enabled),
                Err(ScopeNameError::Reserved)
            );
        }
        // The node builds its own context directly, without the name check.
        let internal =
            crate::RequestContext::new_without_auth("plexspaces".into(), "runtime".into());
        assert_eq!(internal.tenant_id(), "plexspaces");
    }

    #[test]
    fn a_grant_covers_listed_names_the_wildcard_and_for_an_admin_everything() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(namespace_grant_covers(&list(&["a"]), false, "a"));
        assert!(!namespace_grant_covers(&list(&["a"]), false, "b"));
        assert!(!namespace_grant_covers(&list(&["a"]), false, ""));
        assert!(namespace_grant_covers(&list(&["*"]), false, "b"));
        assert!(namespace_grant_covers(&list(&["*"]), false, ""));
        assert!(!namespace_grant_covers(&list(&["a", "b"]), false, ""));
        assert!(!namespace_grant_covers(&[], false, "a"));
        assert!(namespace_grant_covers(&[], true, "a"));
        assert!(namespace_grant_covers(&[], true, ""));
        // A requested wildcard equals only a held wildcard.
        assert!(!namespace_grant_covers(&list(&["a"]), false, "*"));
        assert!(namespace_grant_covers(&list(&["*"]), false, "*"));
    }

    #[test]
    fn a_grant_lists_what_it_names_and_everything_when_it_may_name_nothing() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            namespaces_grant_lists(&list(&["a", "", "b"]), false),
            Some(list(&["a", "b"]))
        );
        assert_eq!(namespaces_grant_lists(&[], false), Some(Vec::new()));
        assert_eq!(namespaces_grant_lists(&list(&["a", "*"]), false), None);
        assert_eq!(namespaces_grant_lists(&list(&["a"]), true), None);
        assert_eq!(namespaces_grant_lists(&[], true), None);
        // Exactly the callers that may name the empty namespace are unrestricted.
        let grants = [
            (list(&["a"]), false),
            (list(&["*"]), false),
            (Vec::new(), true),
            (Vec::new(), false),
        ];
        for (held, admin) in grants {
            assert_eq!(
                namespaces_grant_lists(&held, admin).is_none(),
                namespace_grant_covers(&held, admin, "")
            );
        }
    }

    #[test]
    fn the_header_value_drops_entries_that_are_not_valid_names() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // "a,*" must not become two entries (a and the wildcard) through the comma join.
        assert_eq!(allowed_namespaces_header_value(&list(&["a,*"]), false), "");
        assert_eq!(
            allowed_namespaces_header_value(&list(&["ok", "a,*", "", "b c"]), false),
            "ok"
        );
    }

    #[test]
    fn the_header_value_round_trips_and_collapses_to_the_wildcard() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            allowed_namespaces_header_value(&list(&["a", "b"]), false),
            "a,b"
        );
        assert_eq!(
            allowed_namespaces_header_value(&list(&["a", "*"]), false),
            "*"
        );
        assert_eq!(allowed_namespaces_header_value(&[], true), "*");
        assert_eq!(allowed_namespaces_header_value(&[], false), "");
        assert_eq!(parse_allowed_namespaces_header("a,b"), list(&["a", "b"]));
        assert_eq!(parse_allowed_namespaces_header("*"), list(&["*"]));
        assert!(parse_allowed_namespaces_header("").is_empty());
        assert_eq!(parse_allowed_namespaces_header(",a,,"), list(&["a"]));
        assert_eq!(parse_allowed_namespaces_header("a,b c,d/e"), list(&["a"]));
    }
}
