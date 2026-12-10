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

//! Scoping of dashboard requests: who a request is, which tenant and namespaces it may see, and
//! the [`RequestContext`] a dashboard read runs under. Kept in one file so the isolation rules
//! can be reviewed together.
//!
//! Decision: ONE caller context per request (`dashboard_caller`), derived from the request
//! metadata and the auth layer's `AuthLayerApplied` marker; lists filter rows with it and point
//! reads derive theirs with [`point_ctx`] (docs/services.md, "Scoping decisions").

use tonic::Status;

use plexspaces_actor::{
    FallbackStatus, RequestContext, RequestContextExt,
};
use plexspaces_proto::node::v1::NodeMetrics as ProtoNodeMetrics;

use super::service::DashboardServiceImpl;

/// What a dashboard request is allowed to see, resolved once per request.
pub(super) struct RequestScope {
    /// The caller's context: the verified tenant and grant (unrestricted without authentication,
    /// the system scope on a node without authentication that names no tenant).
    pub(super) caller: RequestContext,
    /// Whether the request sees every tenant: only a node without authentication gives it
    /// (there is no tenant identity to protect then).
    pub(super) system_scope: bool,
    /// The tenant a listing is limited to; `None` only in the system scope naming no tenant.
    pub(super) tenant_id: Option<String>,
}

impl DashboardServiceImpl {
    /// Tenant a dashboard listing is scoped to, from the tenant the request asks for
    /// (`requested`, empty for none) and the verified tenant (`verified`, the tenant of the
    /// caller context).
    ///
    /// The verified tenant is authoritative. Only the system scope may name another tenant or,
    /// naming none, see every tenant (`None`); everyone else naming a different tenant is
    /// `PERMISSION_DENIED`, and a request without a verified tenant is `UNAUTHENTICATED`, so a
    /// request can never widen its own scope. A tenant admin is an admin of its tenant only.
    pub(super) fn resolve_tenant_scope(
        requested: &str,
        system_scope: bool,
        verified: Option<String>,
    ) -> Result<Option<String>, Status> {
        if system_scope {
            return Ok((!requested.is_empty()).then(|| requested.to_string()));
        }
        let verified = verified
            .filter(|tenant| !tenant.is_empty())
            .ok_or_else(|| Status::unauthenticated("a verified tenant is required"))?;
        if !requested.is_empty() && requested != verified {
            return Err(Status::permission_denied(
                "tenant_id does not match the authenticated tenant",
            ));
        }
        Ok(Some(verified))
    }

    /// The registry-scan context of a request: the system context in the system scope, else the
    /// caller itself without a current namespace, so the scan covers the caller's tenant and the
    /// namespace restriction is applied to the rows (or pushed into the query) by the view.
    pub(super) async fn registry_scan_context(&self, scope: &RequestScope) -> RequestContext {
        if scope.system_scope {
            self.service_locator
                .request_context_for_system_operations()
                .await
        } else {
            scope.caller.clone().with_namespace(String::new())
        }
    }

    /// The context of the node registry views (node table, node metrics): nodes are cluster
    /// infrastructure with no tenant or namespace, so it names neither
    /// (docs/services.md, "Peer calls, node table and scan caps").
    pub(super) fn node_topology_context() -> RequestContext {
        // system-scope: nodes carry no tenant or namespace to authorize; used only to read nodes.
        // Admin so the table lists every thin node; each view then filters them by caller.
        RequestContext::new_without_auth(String::new(), String::new()).with_admin(true)
    }

    /// The caller of a dashboard RPC, from its metadata and the request extensions that carry
    /// the authentication layer's `plexspaces_actor::AuthLayerApplied` marker.
    ///
    /// `x-tenant-id` and the grant are stamped by the layer from the verified token;
    /// `x-namespace` is the caller's current namespace, forwarded from the HTTP request's
    /// header (and checked against the token by the layer). A request without the marker
    /// skipped the layer: on a node that authenticates it is `Unauthenticated`.
    ///
    /// On a node without authentication a request that names no tenant is the system scope
    /// (`system_admin`, keeping the namespace it names) and one that names a tenant is that
    /// tenant's admin, so the unauthenticated dashboard keeps showing everything.
    ///
    /// Public so the HTTP handlers that read a store directly build the same caller as the RPCs
    /// next to them: this is the only place a dashboard caller is constructed.
    ///
    /// # Errors
    /// `Unauthenticated` for a missing marker or tenant under authentication, `PermissionDenied`
    /// for a namespace header the token does not reach.
    pub async fn dashboard_caller(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<RequestContext, Status> {
        let ctx = plexspaces_actor::request_context_from_grpc_request(
            metadata,
            extensions,
            &std::collections::HashMap::new(),
            &self.service_locator,
        )
        .await
        .map_err(|e| {
            plexspaces_actor::request_context_status(&e, FallbackStatus::Unauthenticated, "")
        })?;
        let tenant_named = metadata
            .get(plexspaces_common::TENANT_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|tenant| !tenant.is_empty());
        Ok(open_node_scope(ctx, tenant_named))
    }

    /// Resolves the scope of a request: its caller and the tenant it lists (the verified tenant
    /// is authoritative, see [`Self::resolve_tenant_scope`]).
    pub(super) async fn scope_of_request(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
        requested_tenant: &str,
    ) -> Result<RequestScope, Status> {
        let caller = self.dashboard_caller(metadata, extensions).await?;
        let system_scope = !caller.auth_enabled;
        let tenant_id = Self::resolve_tenant_scope(
            requested_tenant,
            system_scope,
            Some(caller.tenant_id().to_string()),
        )?;
        Ok(RequestScope {
            caller,
            system_scope,
            tenant_id,
        })
    }

}

/// The context for a point read in the namespace the request names, else the caller's current
/// one: the namespace is authorized against the caller's grant (so a restricted token that names
/// none is refused, like every point operation) and the result stays restricted.
///
/// Decision: the body's namespace wins over the header's and the authorization runs on the
/// CALLER; on a node without authentication a point view belongs to `NO_AUTH_TENANT_ID`, since
/// stores are keyed by an exact tenant (docs/services.md, "Scoping decisions").
///
/// Public because the HTTP handlers that act on one namespace directly (stopping an actor, the
/// blob download) use the same scope as the dashboard views.
///
/// # Errors
/// `PermissionDenied` (identical for an existing and a missing namespace).
pub fn point_ctx(caller: &RequestContext, requested_ns: &str) -> Result<RequestContext, Status> {
    let namespace = if requested_ns.is_empty() {
        caller.namespace()
    } else {
        requested_ns
    };
    if caller.is_system_admin() {
        return open_node_point_ctx(namespace);
    }
    plexspaces_actor::grpc_request_context::derive(caller, namespace)
}

/// The unrestricted context of a point view on a node without authentication: the no-auth
/// tenant (`from_auth` fills it in) in `namespace`.
fn open_node_point_ctx(namespace: &str) -> Result<RequestContext, Status> {
    let skeleton = RequestContext {
        namespace: namespace.to_string(),
        ..Default::default()
    };
    RequestContext::from_auth(skeleton, false, None).map_err(|error| {
        plexspaces_actor::request_context_status(&error, FallbackStatus::Unauthenticated, "")
    })
}

/// The scope of a blob view and the blob download: the caller's point scope with the admin flag
/// dropped, so a tenant admin reads the blobs of its exact `(tenant, namespace)` like anyone
/// else and a blob of another tenant or namespace is simply not found.
///
/// Decision: the blob list, the presigned link and the download share this one function, so
/// they cannot disagree about whose blobs a caller sees (docs/services.md, "BlobService").
///
/// # Errors
/// `PermissionDenied`, as [`point_ctx`].
pub fn blob_scope(caller: &RequestContext) -> Result<RequestContext, Status> {
    point_ctx(caller, "").map(|ctx| ctx.with_admin(false))
}

/// Authorizes the namespace a request names as a FILTER or target (`requested_ns`), when it
/// names one: a namespace the caller may not see is `PermissionDenied`, identical for an
/// existing and a missing namespace, and never answered with an empty list. An empty value names
/// nothing and passes (a tenant-wide list then filters its rows instead).
///
/// Defence in depth: a name that is not a valid namespace name is refused before it is compared
/// with the grant or sent to a store or a peer, whatever the grant says.
///
/// # Errors
/// `InvalidArgument` for a malformed name, `PermissionDenied` for a namespace the caller may not
/// see.
pub(super) fn authorize_requested(
    caller: &RequestContext,
    requested_ns: &str,
) -> Result<(), Status> {
    if requested_ns.is_empty() {
        return Ok(());
    }
    plexspaces_common::validate_namespace_name(requested_ns)
        .map_err(|_| Status::invalid_argument("namespace is not a valid namespace name"))?;
    plexspaces_actor::grpc_request_context::authorize(caller, requested_ns)
}

/// The node metrics a tenant may see: the process's own resource use, without the node-wide
/// counters that aggregate every tenant (live actors, message and shard traffic) or describe
/// the cluster topology (connected nodes, cluster name).
pub(super) fn tenant_view_of_node_metrics(metrics: ProtoNodeMetrics) -> ProtoNodeMetrics {
    ProtoNodeMetrics {
        memory_used_bytes: metrics.memory_used_bytes,
        memory_available_bytes: metrics.memory_available_bytes,
        cpu_usage_percent: metrics.cpu_usage_percent,
        uptime_seconds: metrics.uptime_seconds,
        node_id: metrics.node_id,
        ..Default::default()
    }
}

/// The scope a dashboard caller context gets on a node WITHOUT authentication (`ctx` is
/// authenticated on a node that authenticates and is returned unchanged).
///
/// Only a node without authentication gives a request the cross-tenant (system) scope, because
/// there is no tenant identity to protect then: a request that names no tenant becomes the system
/// scope and keeps its namespace, one that names a tenant is that tenant's admin. With
/// authentication the admin flag (from the token) is honored only together with a tenant, so an
/// admin is an admin *of its tenant*: a request without a tenant is refused before this runs,
/// whatever its `x-admin` header says.
pub(super) fn open_node_scope(ctx: RequestContext, tenant_named: bool) -> RequestContext {
    if ctx.auth_enabled {
        return ctx;
    }
    if !tenant_named {
        let namespace = ctx.namespace().to_string();
        // system-scope: a node without authentication has no tenant identity to protect (see the
        // function doc); this branch is unreachable when the node authenticates.
        return RequestContext::system_admin().with_namespace(namespace);
    }
    ctx.with_admin(true)
}
