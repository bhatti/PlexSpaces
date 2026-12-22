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

//! Namespace authorization of the names a gRPC request carries outside its context: a body
//! field, the namespace of a canonical actor id, a link or monitor operand, a process-group
//! member, and the final namespace of the context itself. Re-exported by
//! [`crate::grpc_request_context`], next to the code that builds the context.
//!
//! Decision: services authorize such a name against the CALLER's context here, before they
//! derive any context for it (a context built with `new_without_auth` is unrestricted, so a
//! check on it proves nothing). The decision uses the caller's grant and the name only, so it
//! is identical for an existing and a missing resource, and the status never lists the grant.
//! Rejected alternative: authorizing in each handler (a missed handler stays open); services
//! authorize once at their request-context chokepoint ([`authorized_request_context`]) and once
//! per extra name they take from a request.
//!
//! The helpers live in the actor crate, beside [`crate::request_context_status`] and
//! [`crate::FallbackStatus`], because every gRPC service (services, scheduler, node) needs the
//! same sequence and the actor crate is the lowest crate all of them depend on. One definition
//! (no per-crate copy that could drift).

use std::sync::Arc;

use tonic::Status;

use crate::grpc_request_context::{
    request_context_from_grpc_metadata, request_context_from_grpc_request, request_context_status,
    FallbackStatus,
};
use crate::service_locator_trait::ServiceLocator as ServiceLocatorTrait;
use crate::{ActorId, RequestContext, RequestContextError, RequestContextExt};

/// `PermissionDenied` unless the caller's grant covers `namespace`. Services call it for each
/// namespace a request names besides its context's own.
pub fn authorize(ctx: &RequestContext, namespace: &str) -> Result<(), Status> {
    ctx.authorize_namespace(namespace)
        .map_err(|e| refusal(ctx, namespace, &e))
}

/// Authorizes the namespace a service's own request context ended up with (the chokepoint of a
/// service that takes its scope from the context alone). The auth layers and `from_auth` check a
/// NAMED namespace and let an empty one through for every caller; this refuses the empty one for a
/// caller holding neither a wildcard nor admin. Node-internal, delegated (wildcard), system and
/// auth-off contexts pass.
///
/// Design: the context layer does not refuse an empty namespace itself because many methods name
/// none (user and node calls); the service that needs a namespace decides. Rejected alternative:
/// refusing it at construction (breaks the namespace-less calls).
pub fn authorize_context(ctx: &RequestContext) -> Result<(), Status> {
    authorize(ctx, ctx.namespace())
}

/// The context for work in `namespace` on behalf of the caller `ctx`: authorizes, then keeps the
/// caller's `auth_enabled` and grant (see `RequestContextExt::derive_in_namespace`).
pub fn derive(ctx: &RequestContext, namespace: &str) -> Result<RequestContext, Status> {
    ctx.derive_in_namespace(namespace)
        .map_err(|e| refusal(ctx, namespace, &e))
}

fn refusal(ctx: &RequestContext, namespace: &str, error: &RequestContextError) -> Status {
    // The namespace is caller input of unbounded length, so only its length is logged.
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
            tenant_id = %ctx.tenant_id(),
            namespace_len = namespace.len(),
            "namespace refused for caller"
        );
    }
    // A denial is always `PermissionDenied`; the fallback only matters for other errors.
    request_context_status(error, FallbackStatus::InvalidArgument, "")
}

/// The caller's context of a gRPC request, authorized for its FINAL namespace: the one
/// "authorized request context" every service builds at its chokepoint.
///
/// Reads the context like [`request_context_from_grpc_request`](crate::request_context_from_grpc_request)
/// (`labels` take part), maps a failure with [`request_context_status`] (`fallback`, `prefix`)
/// and then applies [`authorize_context`], so a restricted token that sent no `x-namespace` is
/// `PermissionDenied`.
///
/// Decision: one function replaces the sequence (extract, map the error, authorize the context's
/// own namespace) that each service repeated, so a service cannot forget the authorization or
/// report a denial under its own status. Rejected alternative: a `ServiceLocator` method (a new
/// trait member for a pure function of the metadata).
pub async fn authorized_request_context(
    metadata: &tonic::metadata::MetadataMap,
    extensions: &tonic::codegen::http::Extensions,
    labels: &std::collections::HashMap<String, String>,
    service_locator: &Arc<dyn ServiceLocatorTrait>,
    fallback: FallbackStatus,
    prefix: &str,
) -> Result<RequestContext, Status> {
    let ctx = request_context_from_grpc_request(metadata, extensions, labels, service_locator)
        .await
        .map_err(|e| request_context_status(&e, fallback, prefix))?;
    authorize_context(&ctx)?;
    Ok(ctx)
}

/// [`authorized_request_context`] for a service that has no service locator and learns whether
/// authentication is enabled from the request's own [`crate::AuthLayerApplied`] marker (the
/// scheduler). A request without the marker skipped the layer and is `Unauthenticated`, whatever
/// the node's configuration (this service cannot tell an authentication-off node from a request
/// that bypassed the layer, and the layer marks both).
///
/// Decision: this function reads the marker itself, so no caller can forget the "no marker means
/// unauthenticated" rule or hand in a switch of its own. Rejected alternative: an `auth_enabled`
/// parameter filled by each service (a second source of the same fact, and a service that
/// skipped the check would trust identity headers nobody verified).
pub fn authorized_context_from_metadata(
    metadata: &tonic::metadata::MetadataMap,
    extensions: &tonic::codegen::http::Extensions,
    labels: &std::collections::HashMap<String, String>,
    fallback: FallbackStatus,
    prefix: &str,
) -> Result<RequestContext, Status> {
    let marker = crate::AuthLayerApplied::of(extensions)
        .ok_or_else(|| Status::unauthenticated("request was not authenticated"))?;
    let ctx = request_context_from_grpc_metadata(metadata, labels, marker.auth_enabled())
        .map_err(|e| request_context_status(&e, fallback, prefix))?;
    authorize_context(&ctx)?;
    Ok(ctx)
}

/// The namespaces of its own tenant a read-only list may show `caller`, in the storage filter
/// shape (`DiscoverOptions.namespaces`): `None` filters nothing (wildcard, admin, system scope,
/// auth off), `Some(empty)` matches nothing (a token with no grant sees nothing).
///
/// Decided exactly like `authorize_namespace("")`: whoever may name the empty namespace sees all
/// of them, everyone else sees what the grant lists. The context check comes first because it
/// covers the auth-off and system scopes, which have no grant to read; the set comes from
/// [`plexspaces_common::namespaces_grant_lists`], the one accessor derived from the grant rule.
///
/// Design: lists FILTER where a point operation would refuse an empty namespace (a tenant-wide
/// list is the natural call of a restricted token; refusing it would only force it to enumerate
/// namespaces). One function returning the filter replaces a two-variant scope type that every
/// caller converted to this shape anyway. Rejected alternative: filtering rows after the read,
/// which shortens pages and breaks totals.
pub fn listable_namespaces(caller: &RequestContext) -> Option<Vec<String>> {
    if caller.authorize_namespace("").is_ok() {
        return None;
    }
    plexspaces_common::namespaces_grant_lists(&caller.allowed_namespaces, caller.admin)
}

/// Authorizes the namespace of `target` when it is a canonical actor id.
///
/// Fails closed: a name that contains a canonical separator (`//`, `::` or `@`) but does not
/// parse is `InvalidArgument`, because it could be a malformed attempt to name a namespace
/// (the same rule `route_actor_request` applies to targets). Only a name free of every
/// separator is a bare name that names no namespace of its own and passes. Rejected alternative:
/// letting an unparsable name pass as bare (a parser that is more lenient than this check
/// somewhere downstream would then route it into a namespace nobody authorized).
pub fn authorize_embedded(ctx: &RequestContext, target: &str) -> Result<(), Status> {
    authorize_parsed(ctx, target, |target| {
        if ["//", "::", "@"]
            .iter()
            .any(|separator| target.contains(separator))
        {
            Err(Status::invalid_argument("not a valid canonical actor id"))
        } else {
            Ok(())
        }
    })
}

/// The one parse-and-authorize step of both embedded-name rules: a `target` that parses as a
/// canonical actor id is authorized for its namespace, and `unparsable` decides what any other
/// string is (the only place the two rules differ).
fn authorize_parsed(
    ctx: &RequestContext,
    target: &str,
    unparsable: impl FnOnce(&str) -> Result<(), Status>,
) -> Result<(), Status> {
    match ActorId::from_canonical(target) {
        Ok(id) => authorize(ctx, id.namespace()),
        Err(_) => unparsable(target),
    }
}

/// Authorizes the namespace of `target` only when it PARSES as a canonical actor id; any other
/// string names no namespace and passes, whatever separators it contains.
///
/// For services that key by the context's namespace and never route by an embedded one, where
/// ids are arbitrary strings (the object registry holds ids such as `worker@host`). A canonical
/// id there is still checked, so a request cannot carry another namespace's id as a label.
/// Rejected alternative: [`authorize_embedded`] there (it refuses every unparsable name that
/// contains a separator, which would reject legitimate registry ids); it stays the rule for
/// actor routing, where a lenient parser downstream could route such a name.
pub fn authorize_if_canonical(ctx: &RequestContext, target: &str) -> Result<(), Status> {
    authorize_parsed(ctx, target, |_| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::namespace_test_callers::denied_message;

    #[test]
    fn only_a_parsable_id_names_a_namespace_for_the_registry() {
        let restricted = caller("a", &["a"]);
        assert!(authorize_if_canonical(&restricted, "x//t::a@node1").is_ok());
        assert_eq!(
            authorize_if_canonical(&restricted, "x//t::b@node1")
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        for arbitrary in ["worker@host", "a::b", "x//t@node1", "plain"] {
            assert!(
                authorize_if_canonical(&restricted, arbitrary).is_ok(),
                "{arbitrary}"
            );
        }
    }

    fn caller(namespace: &str, held: &[&str]) -> RequestContext {
        let mut skeleton =
            RequestContext::new_without_auth("t1".to_string(), namespace.to_string());
        skeleton.allowed_namespaces = held.iter().map(|n| n.to_string()).collect();
        RequestContext::from_auth(skeleton, true, None).unwrap()
    }

    #[test]
    fn a_name_outside_the_grant_is_permission_denied_with_a_fixed_message() {
        let denied = authorize(&caller("a", &["a"]), "b").unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert_eq!(denied.message(), denied_message());
    }

    #[test]
    fn the_empty_namespace_needs_a_wildcard_or_an_admin() {
        assert_eq!(
            authorize(&caller("a", &["a"]), "").unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        assert!(authorize(&caller("a", &["*"]), "").is_ok());
        let admin = caller("a", &["a"]).with_admin(true);
        assert!(authorize(&admin, "").is_ok());
    }

    #[test]
    fn a_list_shows_whoever_may_name_the_empty_namespace_everything_and_the_rest_their_grant() {
        assert_eq!(listable_namespaces(&caller("a", &["*"])), None);
        assert_eq!(
            listable_namespaces(&caller("a", &["a"]).with_admin(true)),
            None
        );
        assert_eq!(listable_namespaces(&RequestContext::system_admin()), None);
        assert_eq!(
            listable_namespaces(&RequestContext::new_without_auth(
                "t1".to_string(),
                String::new()
            )),
            None
        );
        assert_eq!(
            listable_namespaces(&caller("", &["a", "", "b"])),
            Some(vec!["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn a_grant_that_lists_nothing_filters_to_the_empty_set_which_is_not_all() {
        assert_eq!(listable_namespaces(&caller("", &[])), Some(Vec::new()));
        assert_eq!(
            listable_namespaces(&caller("", &["a", "b"])).map(|s| s.len()),
            Some(2)
        );
    }

    #[test]
    fn deriving_keeps_the_grant_and_authorizing_the_context_refuses_its_empty_namespace() {
        let derived = derive(&caller("a", &["a", "b"]), "b").unwrap();
        assert_eq!(derived.namespace(), "b");
        assert_eq!(derived.allowed_namespaces, ["a", "b"]);
        assert_eq!(
            derive(&caller("a", &["a"]), "b").unwrap_err().code(),
            tonic::Code::PermissionDenied
        );

        assert!(authorize_context(&caller("a", &["a"])).is_ok());
        assert_eq!(
            authorize_context(&caller("", &["a"])).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        assert!(authorize_context(&caller("", &["*"])).is_ok());
    }

    #[test]
    fn only_canonical_ids_name_a_namespace() {
        let restricted = caller("a", &["a"]);
        assert!(authorize_embedded(&restricted, "x//t::a@node1").is_ok());
        assert_eq!(
            authorize_embedded(&restricted, "x//t::b@node1")
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        // Names free of every separator carry no namespace of their own.
        assert!(authorize_embedded(&restricted, "x:t").is_ok());
        assert!(authorize_embedded(&restricted, "worker").is_ok());
    }

    #[test]
    fn a_name_with_a_separator_that_does_not_parse_is_invalid_not_bare() {
        let restricted = caller("a", &["a"]);
        for malformed in [
            "x//t::b",
            "x//t@node1",
            "t::b@node1",
            "worker@node1",
            "a::b",
        ] {
            assert_eq!(
                authorize_embedded(&restricted, malformed)
                    .unwrap_err()
                    .code(),
                tonic::Code::InvalidArgument,
                "{malformed}"
            );
        }
    }

    #[test]
    fn the_authorized_context_builder_maps_failures_and_refuses_the_empty_namespace() {
        use tonic::metadata::{MetadataMap, MetadataValue};
        let md = |pairs: &[(&'static str, &str)]| {
            let mut md = MetadataMap::new();
            for (name, value) in pairs {
                md.insert(*name, MetadataValue::try_from(*value).unwrap());
            }
            md
        };
        let mut layered = tonic::codegen::http::Extensions::new();
        layered.insert(crate::AuthLayerApplied::new(true));
        let build = |md: &MetadataMap, fallback| {
            authorized_context_from_metadata(md, &layered, &Default::default(), fallback, "ctx: ")
        };
        let own = md(&[
            ("x-tenant-id", "t1"),
            ("x-namespace", "a"),
            (crate::ALLOWED_NAMESPACES_HEADER, "a"),
        ]);
        assert_eq!(
            build(&own, FallbackStatus::InvalidArgument)
                .unwrap()
                .namespace(),
            "a"
        );

        let no_namespace = md(&[
            ("x-tenant-id", "t1"),
            (crate::ALLOWED_NAMESPACES_HEADER, "a"),
        ]);
        let denied = build(&no_namespace, FallbackStatus::InvalidArgument).unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);

        let no_tenant = md(&[]);
        let missing = build(&no_tenant, FallbackStatus::Unauthenticated).unwrap_err();
        assert_eq!(missing.code(), tonic::Code::Unauthenticated);
        assert!(missing.message().starts_with("ctx: "));

        // A request that skipped the layer carries no marker: unauthenticated whatever it sends,
        // and whatever fallback the service uses for other failures.
        for fallback in [
            FallbackStatus::InvalidArgument,
            FallbackStatus::Unauthenticated,
        ] {
            let bypassed = authorized_context_from_metadata(
                &own,
                &tonic::codegen::http::Extensions::new(),
                &Default::default(),
                fallback,
                "ctx: ",
            )
            .unwrap_err();
            assert_eq!(bypassed.code(), tonic::Code::Unauthenticated);
        }
    }
}
