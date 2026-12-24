// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Spawn [`ActorVisibility`] policy helpers.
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

/// Whether the sender's grant covers `target_namespace`, decided on the SENDER side before any
/// local or remote hop (the same answer for an existing and a missing target).
///
/// Only the sender's grant counts, so a restricted context (deployed guest code) cannot name a
/// foreign namespace whatever the target's visibility says. `internal` is the node's own system
/// scope, as in [`enforce_visibility_for_actor_ref_messaging`]; auth-off and system contexts are
/// unrestricted by [`RequestContextExt::authorize_namespace`].
pub fn namespace_reachable_for_messaging(ctx: &RequestContext, target_namespace: &str) -> bool {
    ctx.is_internal() || ctx.can_see_namespace(target_namespace)
}

/// Whether the sender a message CLAIMS (`sender_id`) lies in a namespace the grant covers.
///
/// The recipient answers a message with `send_reply`, which is deliberately unrestricted (the
/// reply goes to the caller that addressed it), so a guest that forged `sender_id` would reach a
/// foreign namespace through the recipient's reply. Checking the claim here, at the origin,
/// closes that. A claim that does not parse names no namespace and cannot be replied to.
pub fn claimed_sender_reachable_for_messaging(ctx: &RequestContext, sender_id: &str) -> bool {
    // Most tells carry no sender; parsing "" would allocate an error on every send.
    if sender_id.is_empty() {
        return true;
    }
    match crate::ActorId::from_canonical(sender_id) {
        Ok(sender) => namespace_reachable_for_messaging(ctx, sender.namespace()),
        Err(_) => true,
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
            assert_eq!(
                check_actor_visibility_for_messaging(visibility, "t1", "ns1", "t2", "ns1"),
                Err(
                    "Tenant isolation violation: the actor belongs to a different tenant than the \
                     caller ('t2')"
                        .to_string()
                ),
                "visibility {visibility} must not cross tenants"
            );
        }
    }

    #[test]
    fn the_refusal_does_not_name_the_actors_tenant() {
        let error = check_actor_visibility_for_messaging(
            PUBLIC,
            "owner-tenant",
            "ns1",
            "caller-tenant",
            "ns1",
        )
        .unwrap_err();
        assert!(error.contains("caller-tenant"), "{error}");
        assert!(!error.contains("owner-tenant"), "{error}");
    }

    #[test]
    fn private_requires_the_actors_namespace() {
        assert!(check_actor_visibility_for_messaging(PRIVATE, "t1", "ns1", "t1", "ns1").is_ok());
        assert_eq!(
            check_actor_visibility_for_messaging(PRIVATE, "t1", "ns1", "t1", "ns2"),
            Err("PRIVATE actor requires caller namespace to match actor namespace".to_string())
        );
    }

    #[test]
    fn ownerless_system_actor_is_open_to_every_tenant() {
        assert!(check_actor_visibility_for_messaging(PUBLIC, "", "ns1", "t9", "ns1").is_ok());
    }

    #[test]
    fn the_sender_grant_decides_which_namespaces_are_reachable() {
        let guest =
            RequestContext::deployed_code("t1".into(), "own".into(), &["extra".to_string()]);
        assert!(namespace_reachable_for_messaging(&guest, "own"));
        assert!(namespace_reachable_for_messaging(&guest, "extra"));
        assert!(!namespace_reachable_for_messaging(&guest, "other"));
        assert!(!namespace_reachable_for_messaging(&guest, ""));
        let unrestricted = RequestContext::new_without_auth("t1".into(), "own".into());
        assert!(namespace_reachable_for_messaging(&unrestricted, "other"));
        assert!(namespace_reachable_for_messaging(
            &RequestContext::system_admin(),
            "other"
        ));
        assert!(namespace_reachable_for_messaging(
            &guest.with_internal(true),
            "other"
        ));
    }

    #[test]
    fn a_claimed_sender_outside_the_grant_is_refused() {
        let guest = RequestContext::deployed_code("t1".into(), "own".into(), &[]);
        assert!(claimed_sender_reachable_for_messaging(
            &guest,
            "a//worker::own@n1"
        ));
        assert!(!claimed_sender_reachable_for_messaging(
            &guest,
            "a//worker::other@n1"
        ));
        assert!(claimed_sender_reachable_for_messaging(&guest, ""));
    }

    #[test]
    fn enforce_lets_only_the_system_scope_cross_tenants() {
        let other = RequestContext::new_without_auth("t2".to_string(), "ns1".to_string());
        assert_eq!(
            enforce_visibility_for_actor_ref_messaging(
                &other,
                "t1",
                "ns1",
                ActorVisibility::ActorVisibilityPublic
            ),
            Err(
                "Tenant isolation violation: the actor belongs to a different tenant than the \
                 caller ('t2')"
                    .to_string()
            )
        );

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
