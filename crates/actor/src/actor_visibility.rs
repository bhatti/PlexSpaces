// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Spawn [`ActorVisibility`](plexspaces_proto::actor::v1::ActorVisibility) policy helpers.
//!
//! Enforcement runs on `ActorRef` `tell` / `ask` only (see `enforce_visibility_for_actor_ref_messaging`).
//! The actor registry does not run a separate visibility pass; local delivery uses senders that enforce on send.
//!
//! Tenant isolation is checked before visibility and never depends on whether authentication is
//! enabled; only `internal` and system-admin contexts bypass enforcement, so trusted system paths
//! can operate without duplicating visibility metadata.

use plexspaces_proto::actor::v1::ActorVisibility;

use crate::{RequestContext, RequestContextExt};

/// Decides whether a caller may message an actor.
///
/// ## Rule
/// Tenant isolation comes first and does not depend on visibility: a caller in another tenant
/// is refused for every visibility, `PUBLIC` included. Visibility only narrows access inside
/// the owner's tenant:
/// - `PUBLIC` (and unspecified) and `PROTECTED`: any namespace of the tenant.
/// - `PRIVATE`: only callers in the actor's own namespace.
///
/// Only the system scope (`internal` or system-admin contexts, see
/// [`enforce_visibility_for_actor_ref_messaging`]) crosses tenants. An owner without a tenant
/// is a system actor and is open to every tenant.
pub fn check_actor_visibility_for_messaging(
    visibility_raw: i32,
    owner_tenant_id: &str,
    owner_namespace: &str,
    caller_tenant_id: &str,
    caller_namespace: &str,
) -> Result<(), String> {
    if !owner_tenant_id.is_empty() && caller_tenant_id != owner_tenant_id {
        return Err(format!(
            "Tenant isolation violation: the actor belongs to a different tenant than the caller ('{caller_tenant_id}')"
        ));
    }
    match ActorVisibility::try_from(visibility_raw) {
        Ok(ActorVisibility::ActorVisibilityPrivate) if caller_namespace != owner_namespace => {
            Err("PRIVATE actor requires caller namespace to match actor namespace".to_string())
        }
        _ => Ok(()),
    }
}

/// Enforces tell/ask visibility for a concrete actor handle (`ActorRef` in the actor crate).
///
/// Uses only the spawn-time owner tenant, namespace and visibility carried on the ref. Internal
/// and system-admin contexts are the node's own system scope and bypass the check; every other
/// caller is subject to [`check_actor_visibility_for_messaging`].
pub fn enforce_visibility_for_actor_ref_messaging(
    ctx: &RequestContext,
    spawn_owner_tenant_id: &str,
    spawn_owner_namespace: &str,
    spawn_visibility: ActorVisibility,
) -> Result<(), String> {
    if ctx.is_internal() || ctx.is_system_admin() {
        return Ok(());
    }
    check_actor_visibility_for_messaging(
        spawn_visibility as i32,
        spawn_owner_tenant_id,
        spawn_owner_namespace,
        ctx.tenant_id(),
        ctx.namespace(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLIC: i32 = ActorVisibility::ActorVisibilityPublic as i32;
    const PRIVATE: i32 = ActorVisibility::ActorVisibilityPrivate as i32;
    const PROTECTED: i32 = ActorVisibility::ActorVisibilityProtected as i32;

    #[test]
    fn public_is_open_within_the_tenant_across_namespaces() {
        assert!(check_actor_visibility_for_messaging(PUBLIC, "t1", "ns1", "t1", "ns2").is_ok());
        assert!(check_actor_visibility_for_messaging(
            ActorVisibility::ActorVisibilityUnspecified as i32,
            "t1",
            "ns1",
            "t1",
            "ns2"
        )
        .is_ok());
        assert!(check_actor_visibility_for_messaging(PROTECTED, "t1", "ns1", "t1", "ns2").is_ok());
    }

    #[test]
    fn every_visibility_refuses_another_tenant() {
        for visibility in [
            PUBLIC,
            PROTECTED,
            PRIVATE,
            ActorVisibility::ActorVisibilityUnspecified as i32,
        ] {
            assert!(
                check_actor_visibility_for_messaging(visibility, "t1", "ns1", "t2", "ns1").is_err(),
                "visibility {visibility} must not cross tenants"
            );
        }
    }

    #[test]
    fn the_refusal_does_not_name_the_actors_tenant() {
        let error =
            check_actor_visibility_for_messaging(PUBLIC, "owner-tenant", "ns1", "caller-tenant", "ns1")
                .unwrap_err();
        assert!(error.contains("caller-tenant"), "{error}");
        assert!(!error.contains("owner-tenant"), "{error}");
    }

    #[test]
    fn private_requires_the_actors_namespace() {
        assert!(check_actor_visibility_for_messaging(PRIVATE, "t1", "ns1", "t1", "ns1").is_ok());
        assert!(check_actor_visibility_for_messaging(PRIVATE, "t1", "ns1", "t1", "ns2").is_err());
    }

    #[test]
    fn ownerless_system_actor_is_open_to_every_tenant() {
        assert!(check_actor_visibility_for_messaging(PUBLIC, "", "ns1", "t9", "ns1").is_ok());
    }

    #[test]
    fn enforce_lets_only_the_system_scope_cross_tenants() {
        let other = RequestContext::new_without_auth("t2".to_string(), "ns1".to_string());
        assert!(enforce_visibility_for_actor_ref_messaging(
            &other,
            "t1",
            "ns1",
            ActorVisibility::ActorVisibilityPublic
        )
        .is_err());

        let admin = RequestContext::system_admin();
        assert!(enforce_visibility_for_actor_ref_messaging(
            &admin,
            "t1",
            "ns1",
            ActorVisibility::ActorVisibilityPrivate
        )
        .is_ok());
    }
}
