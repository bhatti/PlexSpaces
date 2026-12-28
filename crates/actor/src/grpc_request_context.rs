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

//! gRPC metadata helpers that carry a `RequestContext` (tenant, namespace, auth)
//! across service boundaries.

use crate::service_locator_trait::ServiceLocator as ServiceLocatorTrait;
use crate::{RequestContext, RequestContextExt};
use plexspaces_common::{
    ADMIN_HEADER, NAMESPACE_HEADER, ROLES_HEADER, TENANT_HEADER, USER_ID_HEADER,
};
use std::sync::Arc;

pub use crate::namespace_authorization::{
    authorize, authorize_context, authorize_embedded, authorize_if_canonical,
    authorized_context_from_metadata, authorized_request_context, derive, listable_namespaces,
};

/// Header the auth layer sets to the node id of a peer that authenticated with a node token.
///
/// Informational only (logs, diagnostics): it is stripped from every client request, and no
/// request context is ever derived from it. Authority comes from [`AuthenticatedNodeCall`].
pub const NODE_CALLER_HEADER: &str = "x-node-caller";

/// Proof that a request was authenticated with a valid node token.
///
/// The cross-tenant system scope must rest on positive proof, not on headers a client could
/// forge if the auth layer were skipped. The layer (`node::grpc_auth`) inserts this value into the
/// request extensions; extensions never cross the wire, and the layer removes any it finds
/// before authenticating. Read by [`request_context_from_grpc_call`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedNodeCall {
    node_id: String,
    kind: NodeCallKind,
}

impl AuthenticatedNodeCall {
    /// Proof for a call by `node_id` (the token subject) of the given `kind`.
    pub fn new(node_id: impl Into<String>, kind: NodeCallKind) -> Self {
        Self {
            node_id: node_id.into(),
            kind,
        }
    }

    /// Subject of the node token.
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// What the node made the call for.
    pub fn kind(&self) -> NodeCallKind {
        self.kind
    }
}

/// The auth-layer marker is defined in `plexspaces_common` (the blob servers read it without
/// depending on the actor crate); this is the one re-export the actor-layer services use. It is
/// read by [`request_context_from_grpc_request`], [`request_context_from_grpc_call`],
/// [`authorized_request_context`] and the scheduler's caller context.
pub use plexspaces_common::AuthLayerApplied;

/// Header through which a calling node states whether a call is [`NodeCallKind::Internal`] or
/// [`NodeCallKind::Delegated`]. The receiving layer rejects a node call without it.
pub const NODE_CALL_KIND_HEADER: &str = "x-plexspaces-call-kind";

/// What a node-to-node call is made for; decides which identity the receiver gives it.
///
/// - `Internal`: the node acts for itself (membership pings, metrics, liveness sweeps). The
///   receiver runs it in the cross-tenant system scope, and only for the node-internal methods.
/// - `Delegated`: the node forwards work for a client. The receiver runs it in the tenant,
///   namespace and user the call carries, never wider, and rejects it without a tenant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeCallKind {
    /// The node acts for itself, in the system scope.
    Internal,
    /// The node acts for a client, in that client's tenant.
    Delegated,
}

impl NodeCallKind {
    /// The header value for this kind.
    pub fn as_str(self) -> &'static str {
        match self {
            NodeCallKind::Internal => "internal",
            NodeCallKind::Delegated => "delegated",
        }
    }

    /// The kind named by a header value; `None` for anything else (receivers fail closed).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "internal" => Some(NodeCallKind::Internal),
            "delegated" => Some(NodeCallKind::Delegated),
            _ => None,
        }
    }

    /// Marks outbound metadata with this kind. Calls that carry no [`RequestContext`] (pings,
    /// metrics) use this directly with `Internal`.
    pub fn apply(self, md: &mut tonic::metadata::MetadataMap) {
        md.insert(
            NODE_CALL_KIND_HEADER,
            tonic::metadata::MetadataValue::from_static(self.as_str()),
        );
    }
}

/// Whether authentication is enabled for a request that reaches a service with a service
/// locator.
///
/// The node's startup snapshot (the locator) and the layer's [`AuthLayerApplied`] marker both
/// speak; the stricter wins, never header presence. A request WITHOUT the marker skipped the
/// layer, so on a node that authenticates it is not authenticated: `MissingTenantId`, which
/// services report as `Unauthenticated`. On a node with authentication off there is nothing to
/// prove (every request is unrestricted), so an in-process caller needs no marker there.
///
/// Decision: the locator stays a second source only so that an authentication-off node's
/// in-process callers keep working; with authentication on the marker is mandatory. Rejected
/// alternative: failing a missing marker on an authentication-off node too (every in-process
/// caller would have to stamp a marker that proves nothing).
async fn auth_enabled_of(
    extensions: &tonic::codegen::http::Extensions,
    service_locator: &Arc<dyn ServiceLocatorTrait>,
) -> Result<bool, plexspaces_common::RequestContextError> {
    let node_authenticates = !service_locator.is_auth_disabled().await;
    match AuthLayerApplied::of(extensions) {
        Some(marker) => Ok(marker.auth_enabled() || node_authenticates),
        None if node_authenticates => Err(plexspaces_common::RequestContextError::MissingTenantId),
        None => Ok(false),
    }
}

/// Creates the [`RequestContext`] of a gRPC request, deciding whether authentication is enabled
/// as `auth_enabled_of` does (the layer's marker and the node's security configuration).
///
/// See [`request_context_from_grpc_metadata`] for the sources and precedence.
///
/// `metadata` must come from after the auth layer (the tenant id must originate from auth, not
/// from raw client metadata). `extensions` carry the layer's [`AuthLayerApplied`] marker, and
/// `labels` are the fallback source of tenant and namespace.
pub async fn request_context_from_grpc_request(
    metadata: &tonic::metadata::MetadataMap,
    extensions: &tonic::codegen::http::Extensions,
    labels: &std::collections::HashMap<String, String>,
    service_locator: &Arc<dyn ServiceLocatorTrait>,
) -> Result<RequestContext, plexspaces_common::RequestContextError> {
    let auth_enabled = auth_enabled_of(extensions, service_locator).await?;
    request_context_from_grpc_metadata(metadata, labels, auth_enabled)
}

/// Like [`request_context_from_grpc_request`] for a handler that serves node-internal calls:
/// an authenticated [`NodeCallKind::Internal`] call (proved by [`AuthenticatedNodeCall`] in the
/// request `extensions`) runs in the system scope, with the namespace header if any. Every
/// other request gets exactly what [`request_context_from_grpc_request`] gives it.
pub async fn request_context_from_grpc_call(
    metadata: &tonic::metadata::MetadataMap,
    extensions: &tonic::codegen::http::Extensions,
    labels: &std::collections::HashMap<String, String>,
    service_locator: &Arc<dyn ServiceLocatorTrait>,
) -> Result<RequestContext, plexspaces_common::RequestContextError> {
    let auth_enabled = auth_enabled_of(extensions, service_locator).await?;
    let internal_node_call = extensions
        .get::<AuthenticatedNodeCall>()
        .is_some_and(|call| call.kind() == NodeCallKind::Internal);
    if auth_enabled && internal_node_call {
        // system-scope: granted on the auth layer's proof of an authenticated internal node call.
        let ctx = RequestContext::system_admin();
        return Ok(match non_empty_header(metadata, NAMESPACE_HEADER) {
            Some(namespace) => ctx.with_namespace(namespace),
            None => ctx,
        });
    }
    request_context_from_grpc_metadata(metadata, labels, auth_enabled)
}

/// Creates a [`RequestContext`] from gRPC request metadata, using the shared validation of
/// `RequestContext::from_auth`.
///
/// ## Sources (in order of precedence):
/// 1. `x-tenant-id` in metadata after the node's gRPC authentication layer ran: not a
///    client-supplied tenant channel. When auth is enabled, that layer strips inbound values and
///    stamps them from the verified JWT claims only.
/// 2. `tenant_id` in the request labels, used only when auth is disabled
/// 3. `x-namespace` header, then the `namespace` label (may be empty)
/// 4. `x-user-id`, and `x-admin` only when auth is enabled (both stamped by the JWT middleware
///    from the validated claims). Without auth nothing vouches for the header, so it is
///    ignored: a client cannot make itself admin; node-internal code builds its privileged
///    scope in process (`RequestContext::system_admin`), never from request metadata.
///    An admin is an admin of its own tenant only; see `RequestContextExt::is_system_admin`.
///
/// There is no node-level default tenant: with auth enabled the tenant must be present, and
/// with auth disabled a request without one belongs to `NO_AUTH_TENANT_ID`.
///
/// The `Bearer` token, if any, is kept on the context for callers that need to read it;
/// node-to-node calls do not forward it (see [`apply_request_context_to_grpc_metadata`]).
pub fn request_context_from_grpc_metadata(
    metadata: &tonic::metadata::MetadataMap,
    labels: &std::collections::HashMap<String, String>,
    auth_enabled: bool,
) -> Result<RequestContext, plexspaces_common::RequestContextError> {
    // Labels are client-supplied, so they never name the tenant of an authenticated request.
    // Metadata alone never yields the system scope: that needs the layer's
    // `AuthenticatedNodeCall` proof (see `request_context_from_grpc_call`).
    let tenant_id = non_empty_header(metadata, TENANT_HEADER).or_else(|| {
        labels
            .get("tenant_id")
            .filter(|s| !auth_enabled && !s.is_empty())
            .cloned()
    });
    // An empty namespace is allowed: it means "any" to scoped lookups, and many user and node
    // calls name none. Rejected alternative: refusing it here for every restricted caller (it
    // would break those calls); the service that needs a namespace decides with
    // `authorize_context` / `authorize_namespace("")`. A present header that cannot be read as
    // text is an error, never a silent fall back to the (client-supplied) label.
    let namespace = match metadata.get(NAMESPACE_HEADER) {
        Some(value) => value
            .to_str()
            .map(str::to_string)
            .map_err(|_| plexspaces_common::RequestContextError::NamespaceNotAllowed)?,
        None => labels.get("namespace").cloned().unwrap_or_default(),
    };
    let user_id = non_empty_header(metadata, USER_ID_HEADER);
    let admin = auth_enabled
        && metadata
            .get(ADMIN_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s == "true" || s == "1");
    // Parsed once per request. Without authentication nothing vouches for the header, so it is
    // not read (and the context is unrestricted anyway).
    let allowed_namespaces = if auth_enabled {
        allowed_namespaces_of(metadata)?
    } else {
        Vec::new()
    };

    // Same trust rule as the grant: only the auth layer stamps the header, and it is not read
    // without authentication.
    let roles = if auth_enabled {
        non_empty_header(metadata, ROLES_HEADER)
            .map(|value| plexspaces_common::parse_roles_header(&value))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let skeleton = RequestContext {
        tenant_id: tenant_id.unwrap_or_default(),
        namespace,
        user_id: user_id.unwrap_or_default(),
        admin,
        allowed_namespaces,
        roles,
        ..Default::default()
    };
    let ctx = RequestContext::from_auth(skeleton, auth_enabled, None)?;
    Ok(match bearer_token(metadata) {
        Some(token) => ctx.with_bearer_token(token),
        None => ctx,
    })
}

/// The status a service reports for a context failure that is not a namespace denial (a missing
/// or invalid tenant): each service keeps its own code, because clients of each API depend on it.
///
/// Decision: a two-variant enum passed to [`request_context_status`], so no service maps the
/// error with a closure of its own that has to remember to turn a namespace denial into
/// `PermissionDenied`. Rejected alternative: one fixed code for every service (changes the
/// status existing clients see).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackStatus {
    /// `InvalidArgument`: the request itself is malformed.
    InvalidArgument,
    /// `Unauthenticated`: the request carries no usable identity.
    Unauthenticated,
}

/// The gRPC status of a failed context extraction: `PermissionDenied` for a namespace the
/// caller's token does not reach, otherwise `fallback` with the message `prefix` followed by the
/// error text (an empty `prefix` leaves the error text alone). One place decides which failures
/// are authorization failures, so a service cannot report a denial as `Unauthenticated` or
/// `InvalidArgument`.
pub fn request_context_status(
    error: &plexspaces_common::RequestContextError,
    fallback: FallbackStatus,
    prefix: &str,
) -> tonic::Status {
    match error {
        plexspaces_common::RequestContextError::NamespaceNotAllowed => {
            tonic::Status::permission_denied(error.to_string())
        }
        _ => {
            let message = format!("{prefix}{error}");
            match fallback {
                FallbackStatus::InvalidArgument => tonic::Status::invalid_argument(message),
                FallbackStatus::Unauthenticated => tonic::Status::unauthenticated(message),
            }
        }
    }
}

/// Header the auth layers stamp with the caller's namespace grant; defined in `plexspaces_common`
/// next to its value codec (the blob servers read it without the actor crate).
pub use plexspaces_common::ALLOWED_NAMESPACES_HEADER;

/// The grant a request carries in [`ALLOWED_NAMESPACES_HEADER`].
///
/// Fails closed: an absent, empty or non-text header is an empty grant (reaches nothing), and a
/// header with more than one value is refused outright, because the layer stamps exactly one
/// and a second value means something upstream is forging.
fn allowed_namespaces_of(
    metadata: &tonic::metadata::MetadataMap,
) -> Result<Vec<String>, plexspaces_common::RequestContextError> {
    let mut values = metadata.get_all(ALLOWED_NAMESPACES_HEADER).iter();
    let Some(first) = values.next() else {
        return Ok(Vec::new());
    };
    if values.next().is_some() {
        return Err(plexspaces_common::RequestContextError::NamespaceNotAllowed);
    }
    Ok(first
        .to_str()
        .map(plexspaces_common::parse_allowed_namespaces_header)
        .unwrap_or_default())
}

/// A header's value when present and non-empty.
fn non_empty_header(metadata: &tonic::metadata::MetadataMap, name: &str) -> Option<String> {
    metadata
        .get(name)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// The token of an `authorization: Bearer <token>` header.
fn bearer_token(metadata: &tonic::metadata::MetadataMap) -> Option<String> {
    metadata
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.starts_with("Bearer ") || s.starts_with("bearer "))
        .map(|s| s[7..].to_string())
}

/// Apply [`RequestContext`] to outbound node-to-node gRPC metadata so the peer can run
/// [`request_context_from_grpc_request`] and recover the same tenant and namespace.
///
/// The call is marked [`NodeCallKind::Internal`] for the cross-tenant system scope and
/// [`NodeCallKind::Delegated`] for everything else. The peer takes identity from these headers
/// only because the call is authenticated by the node token that the connection manager's
/// channel adds; the end user's own token is deliberately not forwarded (it may have expired
/// and a node must not hand it on). The user's roles are forwarded (see below). The admin flag is sent only for a tenant's own admin: a
/// delegated call is never admin (the receiver ignores any admin flag on it), and the system
/// scope is conveyed by the `Internal` kind alone.
pub fn apply_request_context_to_grpc_metadata(
    ctx: &RequestContext,
    md: &mut tonic::metadata::MetadataMap,
) {
    use tonic::metadata::MetadataValue;
    let kind = if ctx.is_system_admin() {
        NodeCallKind::Internal
    } else {
        NodeCallKind::Delegated
    };
    kind.apply(md);
    if kind == NodeCallKind::Internal {
        return;
    }
    if let Ok(v) = MetadataValue::try_from(ctx.tenant_id()) {
        md.insert(TENANT_HEADER, v);
    }
    if !ctx.namespace().is_empty() {
        if let Ok(v) = MetadataValue::try_from(ctx.namespace()) {
            md.insert(NAMESPACE_HEADER, v);
        }
    }
    if let Some(uid) = ctx.user_id() {
        if let Ok(v) = MetadataValue::try_from(uid) {
            md.insert(USER_ID_HEADER, v);
        }
    }
    // Roles, like the user id, are vouched for by this node: the peer that hosts an actor
    // requiring a role must see the caller's roles. Empty without authentication.
    let roles = plexspaces_common::roles_header_value(&ctx.roles);
    if !roles.is_empty() {
        if let Ok(v) = MetadataValue::try_from(roles) {
            md.insert(ROLES_HEADER, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tonic::metadata::{MetadataMap, MetadataValue};

    fn metadata(pairs: &[(&'static str, &str)]) -> MetadataMap {
        let mut md = MetadataMap::new();
        for (name, value) in pairs {
            md.insert(*name, MetadataValue::try_from(*value).unwrap());
        }
        md
    }

    #[test]
    fn tenant_and_namespace_come_from_the_headers() {
        let md = metadata(&[
            ("x-tenant-id", "t1"),
            ("x-namespace", "ns1"),
            (ALLOWED_NAMESPACES_HEADER, "ns1"),
        ]);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap();
        assert_eq!((ctx.tenant_id(), ctx.namespace()), ("t1", "ns1"));
    }

    use crate::namespace_test_callers::{request_in, Caller, Case, CALLERS};

    /// The identity headers the layer stamps for `caller` naming `namespace` ("" = none).
    fn stamped(caller: &Caller, namespace: &str) -> MetadataMap {
        request_in(caller, namespace, ()).metadata().clone()
    }

    /// Builds the context of every caller of the shared table, for the cases that name a
    /// namespace, from the metadata and labels `source` gives it, and checks that it builds (or
    /// is refused as `NamespaceNotAllowed`) exactly as the table says.
    fn assert_matrix(source: impl Fn(&Caller, Case) -> (MetadataMap, HashMap<String, String>)) {
        for caller in CALLERS.iter() {
            for case in [Case::Own, Case::Other] {
                let (md, labels) = source(caller, case);
                let built = request_context_from_grpc_metadata(&md, &labels, true);
                let label = format!("{} / {case:?}", caller.name);
                if caller.is_denied(case) {
                    assert!(
                        matches!(
                            built,
                            Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
                        ),
                        "{label} should be refused"
                    );
                } else if let Err(error) = built {
                    panic!("{label} should build: {error}");
                }
            }
        }
    }

    #[test]
    fn matrix_a_header_namespace_is_checked_against_the_grant() {
        // Outside a restricted grant only the wildcard holders, the admin and the delegated node
        // call (which carries `*`) get through; a token without a grant reaches nothing.
        assert_matrix(|caller, case| (stamped(caller, case.body()), HashMap::new()));
    }

    #[test]
    fn matrix_the_client_namespace_label_cannot_bypass_the_grant() {
        assert_matrix(|caller, case| {
            let label = HashMap::from([("namespace".to_string(), case.body().to_string())]);
            (stamped(caller, ""), label)
        });
    }

    #[test]
    fn matrix_an_empty_namespace_builds_and_is_left_to_the_service_check() {
        for caller in CALLERS.iter() {
            let ctx =
                request_context_from_grpc_metadata(&stamped(caller, ""), &HashMap::new(), true)
                    .unwrap();
            // The admin and every holder of `*` (wildcard token, delegated node call) reach "no
            // namespace"; a restricted list and a missing grant do not.
            assert_eq!(
                ctx.authorize_namespace("").is_ok(),
                !caller.is_denied(Case::Empty),
                "{}",
                caller.name
            );
        }
    }

    #[test]
    fn matrix_the_same_stamp_in_two_tenants_never_crosses() {
        // Same restricted grant, two tenants: each context is bound to its own tenant, and an
        // admin stamp of one tenant carries no authority in the other.
        let build = |tenant: &'static str, extra: &[(&'static str, &str)]| {
            let mut pairs = vec![("x-tenant-id", tenant), (ALLOWED_NAMESPACES_HEADER, "a")];
            pairs.extend_from_slice(extra);
            let mut md = MetadataMap::new();
            for (name, value) in pairs {
                md.append(name, MetadataValue::try_from(value).unwrap());
            }
            request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap()
        };
        let t1 = build("t1", &[("x-namespace", "a")]);
        let t2_admin = build("t2", &[("x-admin", "true")]);
        assert_eq!(t1.tenant_id(), "t1");
        assert_eq!(t2_admin.tenant_id(), "t2");
        assert!(matches!(
            t1.authorize_namespace("b"),
            Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
        ));
        assert_eq!(t2_admin.derive_in_namespace("b").unwrap().tenant_id(), "t2");
        assert!(!t2_admin.is_system_admin());
    }

    #[test]
    fn a_non_text_allowed_namespaces_header_is_an_empty_grant() {
        // A value that is not visible ASCII cannot be a text grant.
        let non_text = tonic::codegen::http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap();
        let mut http = tonic::codegen::http::HeaderMap::new();
        http.insert(ALLOWED_NAMESPACES_HEADER, non_text);
        http.insert("x-tenant-id", "t1".parse().unwrap());
        let md = MetadataMap::from_headers(http);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap();
        assert!(ctx.allowed_namespaces.is_empty());
        assert!(matches!(
            ctx.authorize_namespace("a"),
            Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
        ));
    }

    #[test]
    fn a_non_text_namespace_header_is_refused_not_replaced_by_the_label() {
        let non_text = tonic::codegen::http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap();
        let mut http = tonic::codegen::http::HeaderMap::new();
        http.insert("x-namespace", non_text);
        http.insert("x-tenant-id", "t1".parse().unwrap());
        http.insert(ALLOWED_NAMESPACES_HEADER, "*".parse().unwrap());
        let md = MetadataMap::from_headers(http);
        let label = HashMap::from([("namespace".to_string(), "a".to_string())]);
        assert!(matches!(
            request_context_from_grpc_metadata(&md, &label, true),
            Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
        ));
    }

    #[test]
    fn a_forged_second_allowed_namespaces_value_is_refused() {
        let mut md = stamped(&CALLERS[0], "");
        md.append(ALLOWED_NAMESPACES_HEADER, MetadataValue::from_static("*"));
        assert!(matches!(
            request_context_from_grpc_metadata(&md, &HashMap::new(), true),
            Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
        ));
    }

    #[test]
    fn an_absent_or_empty_header_cannot_widen_the_grant() {
        for headers in [
            vec![("x-tenant-id", "t1")],
            vec![("x-tenant-id", "t1"), (ALLOWED_NAMESPACES_HEADER, "")],
        ] {
            let ctx =
                request_context_from_grpc_metadata(&metadata(&headers), &HashMap::new(), true)
                    .unwrap();
            assert!(ctx.allowed_namespaces.is_empty());
            assert!(matches!(
                ctx.authorize_namespace("a"),
                Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
            ));
        }
    }

    #[test]
    fn without_auth_the_header_is_ignored_and_nothing_is_restricted() {
        let md = metadata(&[("x-namespace", "any"), (ALLOWED_NAMESPACES_HEADER, "a")]);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), false).unwrap();
        assert!(ctx.allowed_namespaces.is_empty());
        assert!(ctx.authorize_namespace("any").is_ok());
    }

    #[test]
    fn the_roles_of_the_verified_caller_ride_in_the_context() {
        let md = metadata(&[("x-tenant-id", "t1"), (ROLES_HEADER, "ops,a.b")]);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap();
        assert_eq!(ctx.roles, ["ops", "a.b"]);
        assert!(ctx.has_role("ops") && !ctx.has_role("admin"));
    }

    #[test]
    fn a_role_header_is_not_read_without_authentication_and_is_forwarded_on_a_delegated_hop() {
        let md = metadata(&[("x-tenant-id", "t1"), (ROLES_HEADER, "ops")]);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), false).unwrap();
        assert!(ctx.roles.is_empty() && !ctx.has_role("ops"));
        let mut authed = request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap();
        authed.roles = vec!["ops".to_string()];
        let mut out = tonic::metadata::MetadataMap::new();
        apply_request_context_to_grpc_metadata(&authed, &mut out);
        assert_eq!(out.get(ROLES_HEADER).unwrap(), "ops");
        let mut system = tonic::metadata::MetadataMap::new();
        apply_request_context_to_grpc_metadata(&RequestContext::system_admin(), &mut system);
        assert!(system.get(ROLES_HEADER).is_none());
    }

    #[test]
    fn the_allowed_namespaces_are_never_forwarded_to_a_peer() {
        let mut ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());
        ctx.allowed_namespaces = vec!["ns1".to_string()];
        let mut md = MetadataMap::new();
        apply_request_context_to_grpc_metadata(&ctx, &mut md);
        assert!(md.get(ALLOWED_NAMESPACES_HEADER).is_none());
    }

    #[test]
    fn the_status_of_a_denial_is_permission_denied_and_the_rest_is_the_callers_mapping() {
        use plexspaces_common::RequestContextError::{MissingTenantId, NamespaceNotAllowed};
        for fallback in [
            FallbackStatus::InvalidArgument,
            FallbackStatus::Unauthenticated,
        ] {
            let denied = request_context_status(&NamespaceNotAllowed, fallback, "Invalid: ");
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
            assert_eq!(
                denied.message(),
                NamespaceNotAllowed.to_string(),
                "no prefix on a denial"
            );
        }
        let missing = request_context_status(&MissingTenantId, FallbackStatus::Unauthenticated, "");
        assert_eq!(missing.code(), tonic::Code::Unauthenticated);
        assert_eq!(missing.message(), MissingTenantId.to_string());
        let prefixed = request_context_status(
            &MissingTenantId,
            FallbackStatus::InvalidArgument,
            "Invalid request context: ",
        );
        assert_eq!(prefixed.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            prefixed.message(),
            format!("Invalid request context: {MissingTenantId}")
        );
    }

    #[test]
    fn the_tenant_header_wins_over_the_label() {
        let md = metadata(&[("x-tenant-id", "from-header")]);
        let labels = HashMap::from([("tenant_id".to_string(), "from-label".to_string())]);
        let ctx = request_context_from_grpc_metadata(&md, &labels, false).unwrap();
        assert_eq!(ctx.tenant_id(), "from-header");
    }

    #[test]
    fn labels_are_the_fallback() {
        let labels = HashMap::from([
            ("tenant_id".to_string(), "t-label".to_string()),
            ("namespace".to_string(), "ns-label".to_string()),
        ]);
        let ctx = request_context_from_grpc_metadata(&MetadataMap::new(), &labels, false).unwrap();
        assert_eq!((ctx.tenant_id(), ctx.namespace()), ("t-label", "ns-label"));
    }

    #[test]
    fn labels_never_name_the_tenant_of_an_authenticated_request() {
        let labels = HashMap::from([("tenant_id".to_string(), "victim".to_string())]);
        assert!(matches!(
            request_context_from_grpc_metadata(&MetadataMap::new(), &labels, true),
            Err(plexspaces_common::RequestContextError::MissingTenantId)
        ));
    }

    #[test]
    fn auth_enabled_requires_a_tenant() {
        assert!(matches!(
            request_context_from_grpc_metadata(&MetadataMap::new(), &HashMap::new(), true),
            Err(plexspaces_common::RequestContextError::MissingTenantId)
        ));
    }

    #[test]
    fn without_auth_a_tenantless_request_belongs_to_the_no_auth_tenant() {
        let ctx = request_context_from_grpc_metadata(&MetadataMap::new(), &HashMap::new(), false)
            .unwrap();
        assert_eq!(ctx.tenant_id(), plexspaces_common::NO_AUTH_TENANT_ID);
    }

    #[test]
    fn the_admin_header_is_ignored_without_auth() {
        let md = metadata(&[("x-tenant-id", "t1"), ("x-admin", "true")]);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), false).unwrap();
        assert!(!ctx.is_admin());
        assert!(!ctx.is_system_admin());
    }

    #[test]
    fn an_admin_header_never_yields_the_system_scope() {
        // With auth a tenant is mandatory, so an admin is always an admin of that tenant.
        let md = metadata(&[("x-admin", "true")]);
        assert!(matches!(
            request_context_from_grpc_metadata(&md, &HashMap::new(), true),
            Err(plexspaces_common::RequestContextError::MissingTenantId)
        ));
        let md = metadata(&[("x-tenant-id", "t1"), ("x-admin", "true")]);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap();
        assert!(ctx.is_admin() && !ctx.is_system_admin());
    }

    #[test]
    fn admin_flag_and_bearer_token_are_carried() {
        let md = metadata(&[
            ("x-tenant-id", "t1"),
            ("x-admin", "true"),
            ("authorization", "Bearer abc"),
        ]);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap();
        assert!(ctx.is_admin());
        assert_eq!(ctx.bearer_token(), Some("abc"));
    }

    #[test]
    fn a_tenant_context_is_sent_as_a_delegated_call_with_its_namespace() {
        let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into())
            .with_user_id("u1".into())
            .with_admin(true)
            .with_bearer_token("user-token".into());
        let mut md = MetadataMap::new();
        apply_request_context_to_grpc_metadata(&ctx, &mut md);
        assert_eq!(md.get(NODE_CALL_KIND_HEADER).unwrap(), "delegated");
        assert_eq!(md.get("x-tenant-id").unwrap(), "t1");
        assert_eq!(md.get("x-namespace").unwrap(), "ns1");
        assert_eq!(md.get("x-user-id").unwrap(), "u1");
        assert!(
            md.get("x-admin").is_none(),
            "an admin flag is never delegated"
        );
        assert!(
            md.get("authorization").is_none(),
            "the user token is never forwarded"
        );
    }

    #[test]
    fn the_system_scope_is_sent_as_an_internal_call_without_a_tenant() {
        let mut md = MetadataMap::new();
        apply_request_context_to_grpc_metadata(&RequestContext::system_admin(), &mut md);
        assert_eq!(md.get(NODE_CALL_KIND_HEADER).unwrap(), "internal");
        assert!(md.get("x-tenant-id").is_none());
        assert!(md.get("x-admin").is_none());
    }

    #[test]
    fn forged_node_headers_never_yield_the_system_scope() {
        // The combination of headers the auth layer stamps on a node call, arriving without the
        // layer's proof.
        let md = metadata(&[(NODE_CALLER_HEADER, "node:evil"), ("x-admin", "true")]);
        assert!(matches!(
            request_context_from_grpc_metadata(&md, &HashMap::new(), true),
            Err(plexspaces_common::RequestContextError::MissingTenantId)
        ));
        let md = metadata(&[
            (NODE_CALLER_HEADER, "node:evil"),
            (NODE_CALL_KIND_HEADER, "internal"),
            ("x-admin", "true"),
        ]);
        assert!(matches!(
            request_context_from_grpc_metadata(&md, &HashMap::new(), true),
            Err(plexspaces_common::RequestContextError::MissingTenantId)
        ));
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), false).unwrap();
        assert!(!ctx.is_system_admin());
    }

    fn stub() -> Arc<dyn ServiceLocatorTrait> {
        Arc::new(crate::TestServiceLocatorStub::new())
    }

    /// The extensions of a request the auth layer processed (it marks every one), with the node
    /// call proof when `call` is given.
    fn extensions_with(call: Option<AuthenticatedNodeCall>) -> tonic::codegen::http::Extensions {
        let mut request = tonic::Request::new(());
        request.extensions_mut().insert(AuthLayerApplied::new(true));
        if let Some(call) = call {
            request.extensions_mut().insert(call);
        }
        request.extensions().clone()
    }

    #[tokio::test]
    async fn a_request_that_skipped_the_layer_is_not_authenticated_where_the_node_authenticates() {
        let md = metadata(&[("x-tenant-id", "t1"), ("x-allowed-namespaces", "*")]);
        let bare = tonic::codegen::http::Extensions::new();

        // Complete identity headers prove nothing without the layer's marker.
        let error = request_context_from_grpc_request(&md, &bare, &HashMap::new(), &stub())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            plexspaces_common::RequestContextError::MissingTenantId
        ));
        let internal_without_marker = {
            let mut request = tonic::Request::new(());
            request.extensions_mut().insert(AuthenticatedNodeCall::new(
                "node:n1",
                NodeCallKind::Internal,
            ));
            request.extensions().clone()
        };
        let error =
            request_context_from_grpc_call(&md, &internal_without_marker, &HashMap::new(), &stub())
                .await
                .unwrap_err();
        assert!(matches!(
            error,
            plexspaces_common::RequestContextError::MissingTenantId
        ));

        // The same request with the marker is read as the layer left it.
        let ctx = request_context_from_grpc_request(
            &md,
            &extensions_with(None),
            &HashMap::new(),
            &stub(),
        )
        .await
        .unwrap();
        assert_eq!(ctx.tenant_id(), "t1");
        assert!(ctx.authorize_namespace("any").is_ok());
    }

    #[tokio::test]
    async fn the_marker_never_weakens_the_nodes_own_switch() {
        // The stub is a node that authenticates: a marker of an authentication-off layer cannot
        // turn the request into an unrestricted one.
        let mut request = tonic::Request::new(());
        request
            .extensions_mut()
            .insert(AuthLayerApplied::new(false));
        let md = metadata(&[("x-tenant-id", "t1")]);
        let ctx =
            request_context_from_grpc_request(&md, request.extensions(), &HashMap::new(), &stub())
                .await
                .unwrap();
        assert!(
            matches!(
                ctx.authorize_namespace("any"),
                Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
            ),
            "no grant header: nothing is reachable"
        );
    }

    #[test]
    fn the_marker_reports_what_the_layer_did() {
        let mut extensions = tonic::codegen::http::Extensions::new();
        assert_eq!(AuthLayerApplied::of(&extensions), None);
        extensions.insert(AuthLayerApplied::new(false));
        assert_eq!(
            AuthLayerApplied::of(&extensions).map(|m| m.auth_enabled()),
            Some(false)
        );
    }

    #[tokio::test]
    async fn only_the_layers_proof_of_an_internal_node_call_yields_the_system_scope() {
        let md = metadata(&[("x-namespace", "ns1")]);
        let internal = extensions_with(Some(AuthenticatedNodeCall::new(
            "node:n1",
            NodeCallKind::Internal,
        )));
        let ctx = request_context_from_grpc_call(&md, &internal, &HashMap::new(), &stub())
            .await
            .unwrap();
        assert!(ctx.is_system_admin());
        assert_eq!(ctx.namespace(), "ns1");

        // A delegated node call is a tenant call, so without a tenant it has no context.
        let delegated = extensions_with(Some(AuthenticatedNodeCall::new(
            "node:n1",
            NodeCallKind::Delegated,
        )));
        let error = request_context_from_grpc_call(&md, &delegated, &HashMap::new(), &stub())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            plexspaces_common::RequestContextError::MissingTenantId
        ));
        // No proof: forged headers get nothing, however complete they look.
        let forged = metadata(&[
            (NODE_CALLER_HEADER, "node:n1"),
            (NODE_CALL_KIND_HEADER, "internal"),
            ("x-admin", "true"),
        ]);
        let error = request_context_from_grpc_call(
            &forged,
            &extensions_with(None),
            &HashMap::new(),
            &stub(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            plexspaces_common::RequestContextError::MissingTenantId
        ));
    }

    #[test]
    fn proof_exposes_the_node_and_kind() {
        let call = AuthenticatedNodeCall::new("node:n1", NodeCallKind::Delegated);
        assert_eq!(
            (call.node_id(), call.kind()),
            ("node:n1", NodeCallKind::Delegated)
        );
    }

    #[test]
    fn a_node_call_with_a_tenant_keeps_that_tenant() {
        let md = metadata(&[
            (NODE_CALLER_HEADER, "node:n1"),
            ("x-tenant-id", "tenant-a"),
            ("x-admin", "true"),
        ]);
        let ctx = request_context_from_grpc_metadata(&md, &HashMap::new(), true).unwrap();
        assert_eq!(ctx.tenant_id(), "tenant-a");
        assert!(!ctx.is_system_admin());
    }

    #[test]
    fn call_kinds_round_trip_and_unknown_values_are_rejected() {
        for kind in [NodeCallKind::Internal, NodeCallKind::Delegated] {
            assert_eq!(NodeCallKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(NodeCallKind::parse("system"), None);
    }
}
