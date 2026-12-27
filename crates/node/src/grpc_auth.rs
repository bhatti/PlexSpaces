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

//! Authentication and authorization layer for the node's gRPC services (native gRPC and gRPC-Web).
//!
//! The HTTP routes are guarded by `http_auth_middleware`; this layer guards every gRPC
//! service, so that with auth enabled the tenant, user and admin flag a handler reads from
//! request metadata come from a verified token and never from client-supplied headers, and so
//! that a method is reachable only by the callers its [policy](policy_for) names.
//!
//! ## Policy table
//! [`policy_for`] maps every gRPC method (exact `/package.Service/Method` path) to who may call
//! it. A method that is not in the table is refused (deny by default) and `Node::start` refuses
//! to start when a registered service has no entry at all.
//!
//! | User access | Who | Check |
//! |---|---|---|
//! | `Public` | anyone | none (liveness `Check` only) |
//! | `Member` | any authenticated user | the service scopes data to the tenant of the request |
//! | `TenantAdmin` | a user whose token has `is_admin` | the claim; the admin acts in its own tenant only |
//! | `SystemOnly` | no user token | reserved for the node-internal system scope; there is no platform-operator role yet |
//!
//! | Node access | Meaning |
//! |---|---|
//! | `Internal` | a peer node acting for itself, in the system scope (membership, metrics) |
//! | `Delegated` | a peer node forwarding work for a client, in that client's tenant |
//! | `InternalOrDelegated` | either kind |
//! | `None` | node tokens are refused |
//!
//! ## Trust model
//! | Caller | Proof | Identity the handler sees |
//! |---|---|---|
//! | End user | `Authorization: Bearer <JWT>` (one header; same validation as HTTP incl. revocation; no session cookie) | `x-tenant-id`, `x-user-id`, `x-admin`, `x-user-roles`, `x-user-groups`, `x-allowed-namespaces` stamped from the claims; client values removed; a header `x-namespace` outside the claim's namespaces is `PermissionDenied` |
//! | Peer node, `internal` call | node token + `x-plexspaces-call-kind: internal` | system scope, only where the policy grants `Internal`; the proof is the `AuthenticatedNodeCall` request extension this layer inserts (the stamped `x-admin: true` and missing tenant authorize nothing) |
//! | Peer node, `delegated` call | node token + `x-plexspaces-call-kind: delegated` | the tenant, namespace and user the call carries; **never admin** (`x-admin` removed); `x-allowed-namespaces: *` stamped (the origin node authorized the client); only where the policy grants `Delegated` |
//!
//! A node token proves the caller holds the cluster JWT key. Anyone holding that key can mint
//! any user token anyway, so the kinds and lists limit the damage of a captured node token (it
//! acts as a non-admin member of any tenant on the delegable methods, and in the system scope
//! only on the internal ones), not of a compromised node. Tenant and namespace names are
//! validated (`plexspaces_common::validate_tenant_name`), so reserved names cannot be claimed.
//!
//! With authentication disabled the layer does nothing.

use plexspaces_grpc_middleware::JwtClaimsExt as _;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue},
    middleware::Next,
    response::Response,
    Router,
};
use plexspaces_actor::{
    AuthLayerApplied, AuthenticatedNodeCall, NodeCallKind, ALLOWED_NAMESPACES_HEADER,
    NODE_CALLER_HEADER, NODE_CALL_KIND_HEADER,
};
use plexspaces_common::{
    validate_namespace_name, validate_tenant_name, AuthDecision, CountedAuthFailure, GrpcKind,
    RequestContextError, ADMIN_HEADER, NAMESPACE_HEADER, NAMESPACE_WILDCARD, TENANT_HEADER,
    USER_ID_HEADER,
};
use plexspaces_grpc_middleware::jwt::{JwtClaims, RejectionKind, IDENTITY_HEADERS};
use plexspaces_grpc_middleware::{peek_issuer, validate_node_token, JwtKeyPair, NODE_TOKEN_ISSUER};
use plexspaces_services::user_service::ApiTokenRepository;
use tonic::{Code, Status};

use crate::grpc_stream_expiry::end_at_expiry;
use crate::http_gateway::{authenticate_claims, Credentials, MAX_AUTHORIZATION_BYTES};

/// Who among users may call a method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserAccess {
    /// Anyone, authenticated or not.
    Public,
    /// Any authenticated user.
    Member,
    /// An authenticated user whose token carries the admin flag.
    TenantAdmin,
    /// No user token: the system scope, reachable only by peer nodes where `NodeAccess` allows.
    SystemOnly,
}

/// Which kind of peer-node call may reach a method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeAccess {
    /// Peer nodes may not call it.
    None,
    /// A node acting for itself, in the system scope.
    Internal,
    /// A node forwarding for a client, in the client's tenant.
    Delegated,
    /// Either kind.
    InternalOrDelegated,
}

impl NodeAccess {
    fn permits(self, kind: NodeCallKind) -> bool {
        matches!(
            (self, kind),
            (NodeAccess::Internal, NodeCallKind::Internal)
                | (NodeAccess::Delegated, NodeCallKind::Delegated)
                | (NodeAccess::InternalOrDelegated, _)
        )
    }
}

/// Who may call one method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Access for end users.
    pub user: UserAccess,
    /// When not empty a user must also hold one of these roles; they narrow `user`, never widen
    /// it. Empty for every built-in method (the node authorizes those by `user` alone); set from
    /// an embedder service's `plexspaces.security.v1.access` declaration.
    pub roles: Arc<[String]>,
    /// Access for peer nodes.
    pub node: NodeAccess,
    /// Largest request body the layer lets through; more is refused before the service decodes it.
    pub max_request_bytes: usize,
}

/// Request size of every method that carries no module.
pub(crate) const DEFAULT_MAX_REQUEST_BYTES: usize = 5 * 1024 * 1024;

/// Request size of the methods in [`MODULE_METHODS`]: the runtime's module limit plus 1 MiB for
/// the rest of the request. Also the decode limit of the [`MODULE_SERVICES`].
#[cfg(feature = "wasm")]
pub(crate) const MODULE_MAX_REQUEST_BYTES: usize =
    plexspaces_wasm_runtime::runtime::MAX_MODULE_BYTES + 1024 * 1024;

/// Without the `wasm` feature a module request is refused after decoding, so it gets no larger
/// limit than any other request.
#[cfg(not(feature = "wasm"))]
pub(crate) const MODULE_MAX_REQUEST_BYTES: usize = DEFAULT_MAX_REQUEST_BYTES;

/// The services with a module-sized decode limit. tonic applies that limit to every method of a
/// service, so each hosts module methods only.
pub(crate) const MODULE_SERVICES: [&str; 2] = [
    "plexspaces.application.v1.ApplicationDeployService",
    "plexspaces.wasm.v1.WasmRuntimeService",
];

/// The methods that take a WASM module, all tenant-admin only.
const MODULE_METHODS: [&str; 2] = [
    "/plexspaces.application.v1.ApplicationDeployService/DeployApplication",
    "/plexspaces.wasm.v1.WasmRuntimeService/DeployModule",
];

/// The decode limit to register the gRPC service `service` with.
pub(crate) fn service_decode_limit(service: &str) -> usize {
    if MODULE_SERVICES.contains(&service) {
        MODULE_MAX_REQUEST_BYTES
    } else {
        DEFAULT_MAX_REQUEST_BYTES
    }
}

use NodeAccess as N;
use UserAccess as U;

type Row = (&'static str, UserAccess, NodeAccess);

fn add(table: &mut HashMap<String, Policy>, service: &str, rows: &[Row]) {
    for (method, user, node) in rows {
        let previous = table.insert(
            format!("/{service}/{method}"),
            Policy {
                user: *user,
                roles: Arc::default(),
                node: *node,
                max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            },
        );
        debug_assert!(
            previous.is_none(),
            "duplicate policy for {service}/{method}"
        );
    }
}

fn build_policy() -> HashMap<String, Policy> {
    let mut table = HashMap::new();
    for group in [
        actor_policy(),
        workload_policy(),
        platform_policy(),
        cluster_policy(),
        data_and_identity_policy(),
    ] {
        let expected = table.len() + group.len();
        table.extend(group);
        debug_assert_eq!(
            table.len(),
            expected,
            "a service appears in two policy groups"
        );
    }
    for path in MODULE_METHODS {
        let policy = table
            .get_mut(path)
            .unwrap_or_else(|| panic!("{path} is not classified"));
        debug_assert_eq!(
            policy.user,
            U::TenantAdmin,
            "{path} takes a module: admin only"
        );
        policy.max_request_bytes = MODULE_MAX_REQUEST_BYTES;
    }
    table
}

/// Health checks and the actor service.
fn actor_policy() -> HashMap<String, Policy> {
    let mut t = HashMap::new();
    add(
        &mut t,
        "grpc.health.v1.Health",
        &[
            ("Check", U::Public, N::None),
            // A stream per caller: authenticated, and capped by the health service.
            ("Watch", U::Member, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.actor.v1.ActorService",
        &[
            ("SpawnActor", U::Member, N::Delegated),
            ("SpawnActors", U::Member, N::None),
            ("GetActor", U::Member, N::None),
            ("ListActors", U::Member, N::None),
            ("SendMessage", U::Member, N::Delegated),
            ("StreamMessages", U::Member, N::None),
            // Delegated: a failed shard-group create stops the shards it placed on other nodes.
            ("DeleteActor", U::Member, N::Delegated),
            ("MonitorActor", U::Member, N::Delegated),
            ("DemonitorActor", U::Member, N::Delegated),
            ("LinkActor", U::Member, N::Delegated),
            ("UnlinkActor", U::Member, N::Delegated),
            // The peer halves act in the caller's tenant (the handler refuses an empty one), so only
            // a delegated node call reaches them, never a user token. NotifyActorDown is how a
            // node delivers a cross-node EXIT/DOWN; the handler checks the recorded link/monitor.
            ("PeerLinkActor", U::SystemOnly, N::Delegated),
            ("PeerUnlinkActor", U::SystemOnly, N::Delegated),
            ("NotifyActorDown", U::SystemOnly, N::Delegated),
            ("CheckActorExists", U::Member, N::None),
            ("GetActorStates", U::Member, N::Delegated),
            ("AskReply", U::Member, N::Delegated),
            ("CreateShardGroup", U::Member, N::None),
            ("DeleteShardGroup", U::Member, N::None),
            ("GetShardGroup", U::Member, N::None),
            ("ListShardGroups", U::Member, N::None),
            ("ScaleShardGroup", U::Member, N::None),
            ("SendToShard", U::Member, N::None),
            ("BroadcastShardGroup", U::Member, N::None),
            ("ReduceShardGroup", U::Member, N::None),
            ("AllReduceShardGroup", U::Member, N::None),
            ("BarrierShardGroup", U::Member, N::None),
            ("ScatterGather", U::Member, N::None),
            ("BulkUpdateShardGroup", U::Member, N::None),
            ("MapShardGroup", U::Member, N::None),
        ],
    );
    t
}

/// Coordination, key/value storage, scheduling and the deployment of code.
fn workload_policy() -> HashMap<String, Policy> {
    let mut t = HashMap::new();
    add(
        &mut t,
        "plexspaces.tuplespace.v1.TupleSpaceService",
        &[
            ("Write", U::Member, N::None),
            ("Read", U::Member, N::None),
            ("Take", U::Member, N::None),
            ("Count", U::Member, N::Delegated),
            ("Exists", U::Member, N::None),
            // Bulk destructive (deletes every tuple of the scoped space): a tenant admin only.
            ("Clear", U::TenantAdmin, N::None),
            ("GetStats", U::Member, N::None),
            ("RenewLease", U::Member, N::None),
            ("Subscribe", U::Member, N::None),
            ("Unsubscribe", U::Member, N::None),
            ("BeginTransaction", U::Member, N::None),
            ("CommitTransaction", U::Member, N::None),
            ("AbortTransaction", U::Member, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.keyvalue.v1.KeyValueService",
        &[
            ("Get", U::Member, N::None),
            ("Put", U::Member, N::None),
            ("PutWithTtl", U::Member, N::None),
            ("Delete", U::Member, N::None),
            ("Exists", U::Member, N::None),
            ("GetTtl", U::Member, N::None),
            ("List", U::Member, N::Delegated),
            ("MultiGet", U::Member, N::None),
            ("MultiPut", U::Member, N::None),
            ("Cas", U::Member, N::None),
            ("Increment", U::Member, N::None),
            ("Decrement", U::Member, N::None),
        ],
    );
    // Using a pool is member work; creating, resizing or deleting one spends the tenant's
    // worker quota, so it needs an admin.
    add(
        &mut t,
        "plexspaces.pool.v1.PoolService",
        &[
            ("CreatePool", U::TenantAdmin, N::None),
            ("Checkout", U::Member, N::None),
            ("Checkin", U::Member, N::None),
            ("GetStats", U::Member, N::None),
            ("Scale", U::TenantAdmin, N::None),
            ("PauseScaling", U::TenantAdmin, N::None),
            ("ResumeScaling", U::TenantAdmin, N::None),
            ("Drain", U::TenantAdmin, N::None),
            ("DeletePool", U::TenantAdmin, N::None),
            ("StreamMetrics", U::Member, N::None),
        ],
    );
    // Queues come from node configuration, so every task call is member work.
    add(
        &mut t,
        "plexspaces.tasks.v1.TaskService",
        &[
            ("SubmitTask", U::Member, N::None),
            ("GetTask", U::Member, N::None),
            ("CancelTask", U::Member, N::None),
            ("ListTasks", U::Member, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.scheduling.v1.SchedulingService",
        &[
            ("ScheduleActor", U::Member, N::None),
            // Cluster capacity is node topology, not tenant data: the handlers read it in the
            // system scope (they require the internal node-call proof), so no tenant (admin or
            // not) may call them and only a peer node acting for itself can.
            ("GetNodeCapacity", U::SystemOnly, N::Internal),
            ("ListNodeCapacities", U::SystemOnly, N::Internal),
            ("GetSchedulingStatus", U::TenantAdmin, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.wasm.v1.WasmRuntimeService",
        &[
            // Deploying code runs it on the node; the module is inert without an application grant.
            ("DeployModule", U::TenantAdmin, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.application.v1.ApplicationDeployService",
        &[("DeployApplication", U::TenantAdmin, N::None)],
    );
    add(
        &mut t,
        "plexspaces.application.v1.ApplicationService",
        &[
            ("UndeployApplication", U::TenantAdmin, N::None),
            ("ListApplications", U::Member, N::None),
            ("GetApplicationStatus", U::Member, N::InternalOrDelegated),
        ],
    );
    t
}

/// Node-wide operations: system control, metrics and process groups.
fn platform_policy() -> HashMap<String, Policy> {
    let mut t = HashMap::new();
    add(
        &mut t,
        "plexspaces.system.v1.SystemService",
        &[
            ("GetHealth", U::Member, N::None),
            ("LivenessProbe", U::Member, N::None),
            ("ReadinessProbe", U::Member, N::None),
            ("StartupProbe", U::Member, N::None),
            ("GetNodeReadiness", U::Member, N::None),
            ("GetShutdownStatus", U::Member, N::None),
            ("MarkStartupComplete", U::SystemOnly, N::None),
            ("BeginShutdown", U::SystemOnly, N::None),
            ("Shutdown", U::SystemOnly, N::None),
            ("CreateBackup", U::SystemOnly, N::None),
            ("RestoreBackup", U::SystemOnly, N::None),
            ("ListBackups", U::SystemOnly, N::None),
            ("GetConfig", U::SystemOnly, N::None),
            ("SetConfig", U::SystemOnly, N::None),
            ("GetLogs", U::SystemOnly, N::None),
            ("GetMetrics", U::SystemOnly, N::None),
            ("GetSystemInfo", U::SystemOnly, N::None),
            ("GetDetailedHealth", U::SystemOnly, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.metrics.v1.MetricsService",
        &[
            ("ListMetricDefinitions", U::Member, N::None),
            // The registry spans tenants. A delegated call (a peer forwarding a tenant's dashboard
            // query) is answered with that tenant's series only; the unfiltered view is for
            // internal node calls (see `visibility_of_call` in the metrics service).
            ("GetMetrics", U::SystemOnly, N::InternalOrDelegated),
            ("ExportPrometheus", U::SystemOnly, N::None),
            // Tenant callers record their own series: the handler labels every series with the
            // caller's tenant and caps them per tenant (128) and per node (1024), so one tenant
            // can neither overwrite another's values nor exhaust the registry.
            ("RecordMetric", U::Member, N::None),
            // The typed RED recorders write the framework's own `plexspaces_*` series, which
            // dashboards and alerts trust: no remote caller, tenant or node, may forge them. The
            // node records them in process; the RPCs stay reachable only on an open node.
            ("RecordActorActivation", U::SystemOnly, N::None),
            ("RecordChannelMetrics", U::SystemOnly, N::None),
            ("RecordMessageRouting", U::SystemOnly, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.processgroups.v1.ProcessGroupService",
        &[
            ("CreateGroup", U::Member, N::None),
            ("DeleteGroup", U::Member, N::None),
            ("JoinGroup", U::Member, N::None),
            ("LeaveGroup", U::Member, N::None),
            ("ListGroups", U::Member, N::None),
            ("GetMembers", U::Member, N::None),
            ("GetLocalMembers", U::Member, N::None),
            ("PublishToGroup", U::Member, N::None),
        ],
    );
    t
}

/// Membership between nodes, service links, tracing control and the Firecracker VM service.
fn cluster_policy() -> HashMap<String, Policy> {
    let mut t = HashMap::new();
    add(
        &mut t,
        "plexspaces.node.v1.NodeService",
        &[
            // Membership between nodes.
            ("Ping", U::SystemOnly, N::Internal),
            ("PingReq", U::SystemOnly, N::Internal),
            ("SendHeartbeat", U::SystemOnly, N::Internal),
            ("GetMetrics", U::SystemOnly, N::Internal),
            // Control plane: changing which nodes this node talks to is an operator action.
            ("RegisterNodes", U::SystemOnly, N::None),
            ("UnregisterNode", U::SystemOnly, N::None),
            ("ConnectNodes", U::SystemOnly, N::None),
            ("DisconnectNodes", U::SystemOnly, N::None),
            ("GetHealth", U::Member, N::None),
            ("CalculateCapacity", U::SystemOnly, N::None),
            ("ListNodeApplications", U::SystemOnly, N::None),
            ("ListConnectedNodes", U::SystemOnly, N::None),
            ("StreamConnectedNodes", U::SystemOnly, N::None),
            ("GetReleaseSpec", U::SystemOnly, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.node.v1.ServiceLinkService",
        &[
            ("AddServiceLink", U::SystemOnly, N::None),
            ("RemoveServiceLink", U::SystemOnly, N::None),
            ("GetServiceLink", U::TenantAdmin, N::None),
            ("ListServiceLinks", U::TenantAdmin, N::Delegated),
        ],
    );
    add(
        &mut t,
        "plexspaces.admin.v1.TracingControlService",
        &[
            ("EnableTracing", U::SystemOnly, N::None),
            ("DisableTracing", U::SystemOnly, N::None),
            ("GetTracingStatus", U::SystemOnly, N::None),
        ],
    );
    // Starting host processes and TAP devices is a platform-operator capability, and there
    // is no such role yet. The node builds this service but does not register it; these rows
    // keep every caller out if a later change registers it before the role exists.
    add(
        &mut t,
        "plexspaces.firecracker.v1.FirecrackerVmService",
        &[
            ("CreateVm", U::SystemOnly, N::None),
            ("BootVm", U::SystemOnly, N::None),
            ("PauseVm", U::SystemOnly, N::None),
            ("ResumeVm", U::SystemOnly, N::None),
            ("StopVm", U::SystemOnly, N::None),
            ("GetVmState", U::SystemOnly, N::None),
            ("ListVms", U::SystemOnly, N::None),
            ("DeployApplication", U::SystemOnly, N::None),
            ("UndeployApplication", U::SystemOnly, N::None),
        ],
    );
    t
}

/// The dashboard, blobs, the object registry and user management.
fn data_and_identity_policy() -> HashMap<String, Policy> {
    let mut t = HashMap::new();
    add(
        &mut t,
        "plexspaces.dashboard.v1.DashboardService",
        &[
            ("GetSummary", U::Member, N::None),
            ("GetNodes", U::Member, N::None),
            ("GetNodeDashboard", U::Member, N::None),
            ("GetApplications", U::Member, N::None),
            ("GetActors", U::Member, N::None),
            ("GetWorkflows", U::Member, N::None),
            ("GetObjects", U::Member, N::None),
            ("GetKeyValues", U::Member, N::None),
            ("GetTupleSpaces", U::Member, N::None),
            ("GetBlobs", U::Member, N::None),
            ("GetBlobPresignedUrl", U::Member, N::None),
            ("GetServiceLinks", U::Member, N::None),
            ("GetDependencyHealth", U::Member, N::None),
            ("GetDashboardMetrics", U::Member, N::None),
            ("GetMetricsTable", U::Member, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.storage.v1.BlobService",
        &[
            ("UploadBlob", U::Member, N::None),
            ("DownloadBlob", U::Member, N::None),
            ("DeleteBlob", U::Member, N::None),
            ("GetBlobMetadata", U::Member, N::None),
            ("ListBlobs", U::Member, N::Delegated),
            ("GeneratePresignedUrl", U::Member, N::Delegated),
        ],
    );
    add(
        &mut t,
        "plexspaces.object_registry.v1.ObjectRegistry",
        &[
            // Writes decide where nodes and services are reached.
            ("Register", U::TenantAdmin, N::None),
            ("Unregister", U::TenantAdmin, N::None),
            ("Heartbeat", U::TenantAdmin, N::None),
            ("BatchHeartbeat", U::TenantAdmin, N::None),
            ("Lookup", U::Member, N::None),
            ("Discover", U::Member, N::Delegated),
            ("ListObjectTypes", U::Member, N::None),
        ],
    );
    add(
        &mut t,
        "plexspaces.security.v1.UserService",
        &[
            ("CreateApiToken", U::Member, N::None),
            ("DeleteApiToken", U::Member, N::None),
            ("ListApiTokens", U::Member, N::None),
            ("ListUsers", U::TenantAdmin, N::None),
            // The handler allows an admin of the user's tenant or the account owner (who cannot
            // grant themselves admin), so the layer lets every member reach it.
            ("UpdateUser", U::Member, N::None),
            // Roles, groups and namespaces are privileges: only an admin of the user's tenant
            // changes them, never the account owner (see `UpdateUser`).
            ("SetUserGrants", U::TenantAdmin, N::None),
            ("ListTenants", U::TenantAdmin, N::None),
            // Provisioning accounts is not a network operation: the OIDC login flow calls the
            // user repository in process, and no remote caller (user or node) is meant to reach
            // this RPC, so it stays closed to everyone.
            ("GetOrCreateByEmail", U::SystemOnly, N::None),
        ],
    );
    t
}

static POLICY: OnceLock<HashMap<String, Policy>> = OnceLock::new();

fn table() -> &'static HashMap<String, Policy> {
    POLICY.get_or_init(build_policy)
}

/// The policy of `path` (`/package.Service/Method`), or `None` for a method that is not listed.
pub fn policy_for(path: &str) -> Option<&'static Policy> {
    table().get(path)
}

/// Every classified method path.
pub fn classified_paths() -> impl Iterator<Item = &'static str> {
    table().keys().map(String::as_str)
}

/// The policies one node enforces: the built-in table plus the methods its embedder registered.
///
/// A path is looked up in the built-in table first; embedder rows never replace a built-in
/// (registration refuses a collision). gRPC and the HTTP routes read the same rows.
#[derive(Clone, Debug, Default)]
pub struct AccessPolicies {
    embedder: Arc<HashMap<String, Policy>>,
}

impl AccessPolicies {
    /// The policy of `path` (`/package.Service/Method`), or `None` for an unclassified method.
    pub fn lookup(&self, path: &str) -> Option<&Policy> {
        table().get(path).or_else(|| self.embedder.get(path))
    }

    /// Whether the embedder (not the built-in table) declared `path`.
    pub(crate) fn declared_by_embedder(&self, path: &str) -> bool {
        self.embedder.contains_key(path)
    }

    /// Every classified path of this node, built-in and embedder.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        table().keys().chain(self.embedder.keys()).map(String::as_str)
    }

    /// Whether `path` needs no credential (the liveness check): the layers that act on a verified
    /// caller, such as the per-tenant rate limit, have no caller to act on.
    pub(crate) fn is_public(&self, path: &str) -> bool {
        self.lookup(path)
            .is_some_and(|policy| policy.user == UserAccess::Public)
    }

    /// Fails when a registered gRPC service has no classified method, so a service cannot ship
    /// unclassified.
    ///
    /// # Errors
    /// The names of the services without any classified method.
    pub fn ensure_services_classified(&self, service_names: &[&str]) -> Result<(), Vec<String>> {
        let missing: Vec<String> = service_names
            .iter()
            .filter(|name| {
                let prefix = format!("/{name}/");
                !self.paths().any(|path| path.starts_with(&prefix))
            })
            .map(|name| name.to_string())
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(missing)
        }
    }

    /// Reads the `plexspaces.security.v1.access` declaration of every method of `services` from
    /// the encoded `FileDescriptorSet`s `descriptor_sets`, and returns the node's policies with
    /// them added.
    ///
    /// Embedder methods are user-facing: node-to-node access is always `None`. Every method of a
    /// service must declare its access, so a forgotten method fails registration instead of
    /// being open or closed by accident.
    ///
    /// # Errors
    /// A descriptor set that does not decode, a service that is not in them, a method without a
    /// declaration (or with `UNSPECIFIED` access), or a path that collides with a built-in or
    /// earlier embedder method.
    pub fn with_embedder_services(
        self,
        descriptor_sets: &[Vec<u8>],
        services: &[&str],
    ) -> Result<Self, String> {
        use prost_reflect::{DescriptorPool, Value};
        let mut pool = DescriptorPool::new();
        // The option's own definition travels with the node, so an embedder's set need not
        // include it.
        pool.decode_file_descriptor_set(plexspaces_proto::FILE_DESCRIPTOR_SET)
            .map_err(|e| format!("node descriptors: {e}"))?;
        for set in descriptor_sets {
            pool.decode_file_descriptor_set(set.as_slice())
                .map_err(|e| format!("embedder descriptors: {e}"))?;
        }
        let extension = pool
            .get_extension_by_name("plexspaces.security.v1.access")
            .ok_or("the node descriptors lack plexspaces.security.v1.access")?;
        let mut rows = (*self.embedder).clone();
        for name in services {
            let service = pool
                .get_service_by_name(name)
                .ok_or_else(|| format!("service {name} is not in the descriptor sets"))?;
            for method in service.methods() {
                let path = format!("/{name}/{}", method.name());
                if table().contains_key(&path) {
                    return Err(format!("{path} is already classified"));
                }
                let options = method.options();
                if !options.has_extension(&extension) {
                    return Err(format!("{path} does not declare plexspaces.security.v1.access"));
                }
                let access = options.get_extension(&extension);
                let Value::Message(access) = access.as_ref() else {
                    return Err(format!("{path} does not declare plexspaces.security.v1.access"));
                };
                let level = access
                    .get_field_by_name("user")
                    .and_then(|v| v.as_enum_number())
                    .unwrap_or(0);
                let user = match level {
                    1 => UserAccess::Public,
                    2 => UserAccess::Member,
                    3 => UserAccess::TenantAdmin,
                    _ => return Err(format!("{path} declares no user access")),
                };
                let mut roles = Vec::new();
                for role in access
                    .get_field_by_name("roles")
                    .and_then(|v| v.as_list().map(<[Value]>::to_vec))
                    .unwrap_or_default()
                {
                    match role.as_str() {
                        Some(role) if plexspaces_common::is_valid_role(role) => {
                            roles.push(role.to_string())
                        }
                        _ => return Err(format!("{path} declares an invalid role")),
                    }
                }
                // `admit` lets a public method through before any role check, so roles on one
                // would silently not apply.
                if user == UserAccess::Public && !roles.is_empty() {
                    return Err(format!("{path} is public and cannot also require roles"));
                }
                let policy = Policy {
                    user,
                    roles: roles.into(),
                    node: NodeAccess::None,
                    max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
                };
                if rows.insert(path.clone(), policy).is_some() {
                    return Err(format!("{path} is already classified"));
                }
            }
        }
        Ok(Self {
            embedder: Arc::new(rows),
        })
    }
}

/// What the gRPC auth layer needs to validate a caller.
#[derive(Clone)]
pub struct GrpcAuthState {
    /// Policies of every method this node serves.
    pub policies: AccessPolicies,
    /// Authentication is off: the layer passes everything through.
    pub auth_disabled: bool,
    /// Key that verifies user and node tokens.
    pub jwt_key_pair: Option<Arc<JwtKeyPair>>,
    /// Revocation list for API tokens, when the node has one.
    pub token_repo: Option<Arc<dyn ApiTokenRepository>>,
    /// Time source that turns a token's `exp` into the lifetime of a stream it authorized.
    pub clock: Arc<dyn plexspaces_common::Clock>,
}

/// A classified method that streams, and in which directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StreamingMethod {
    /// The method path, `/package.Service/Method`.
    pub(crate) path: &'static str,
    /// The request is a stream (`rpc M(stream ...)` in the protos).
    pub(crate) client: bool,
    /// The response is a stream (`returns (stream ...)`).
    pub(crate) server: bool,
}

/// The classified methods that stream (`stream` in the protos). One list serves both uses:
/// a response stream outlives the request that authorized it, so only these are cut off at the
/// credential's expiry, and only these have their messages counted by the metrics layer.
/// A test checks it against the proto descriptors so it cannot drift.
const STREAMING_METHODS: [StreamingMethod; 5] = [
    StreamingMethod {
        path: "/grpc.health.v1.Health/Watch",
        client: false,
        server: true,
    },
    StreamingMethod {
        path: "/plexspaces.actor.v1.ActorService/StreamMessages",
        client: true,
        server: true,
    },
    StreamingMethod {
        path: "/plexspaces.node.v1.NodeService/StreamConnectedNodes",
        client: false,
        server: true,
    },
    StreamingMethod {
        path: "/plexspaces.pool.v1.PoolService/StreamMetrics",
        client: false,
        server: true,
    },
    StreamingMethod {
        path: "/plexspaces.storage.v1.BlobService/DownloadBlob",
        client: false,
        server: true,
    },
];

/// The classified methods that stream, in either direction.
pub(crate) fn streaming_methods() -> impl Iterator<Item = StreamingMethod> {
    STREAMING_METHODS.into_iter()
}

fn is_streaming_response(path: &str) -> bool {
    STREAMING_METHODS
        .iter()
        .any(|method| method.server && method.path == path)
}

/// Wraps every route of `grpc_routes` in the authentication layer.
pub fn guard_grpc_routes(grpc_routes: Router, state: GrpcAuthState) -> Router {
    grpc_routes.layer(axum::middleware::from_fn_with_state(
        state,
        grpc_auth_middleware,
    ))
}

/// Closed set of reasons a request is rejected (metric label values).
#[derive(Clone, Copy)]
pub(crate) enum Rejection {
    Unavailable,
    Unauthenticated,
    /// A bad-signature, bad-format or revoked token: refused like `Unauthenticated` and counted
    /// by the failed-auth limiter.
    BadCredential,
    HeaderTooLarge,
    MethodUnlisted,
    UserClassDenied,
    NodeCallKindInvalid,
    NodeMethodDenied,
    NodeTenantInvalid,
    ScopeNameInvalid,
    NamespaceDenied,
}

impl Rejection {
    fn reason(self) -> &'static str {
        match self {
            Rejection::Unavailable => "auth_unavailable",
            Rejection::Unauthenticated | Rejection::BadCredential => "unauthenticated",
            Rejection::HeaderTooLarge => "header_too_large",
            Rejection::MethodUnlisted => "method_unlisted",
            Rejection::UserClassDenied => "user_class_denied",
            Rejection::NodeCallKindInvalid => "node_call_kind_invalid",
            Rejection::NodeMethodDenied => "node_method_denied",
            Rejection::NodeTenantInvalid => "node_tenant_invalid",
            Rejection::ScopeNameInvalid => "scope_name_invalid",
            Rejection::NamespaceDenied => "namespace_denied",
        }
    }

    /// Whether the refusal counts toward the failed-auth limiter (docs/security.md,
    /// "Failed-auth limiter").
    fn counts_against_limiter(self) -> bool {
        matches!(self, Rejection::BadCredential)
    }

    fn status(self, detail: &str) -> Status {
        match self {
            Rejection::Unavailable => Status::unavailable(detail),
            Rejection::Unauthenticated | Rejection::BadCredential | Rejection::HeaderTooLarge => {
                Status::unauthenticated(detail)
            }
            Rejection::NodeCallKindInvalid
            | Rejection::NodeTenantInvalid
            | Rejection::ScopeNameInvalid => Status::invalid_argument(detail),
            Rejection::MethodUnlisted
            | Rejection::UserClassDenied
            | Rejection::NodeMethodDenied
            | Rejection::NamespaceDenied => Status::permission_denied(detail),
        }
    }
}

pub(crate) type Denied = (Rejection, String);

/// A caller the layer accepted: its verified claims and, for a peer node, the proof that lets
/// handlers grant the system scope.
struct Authenticated {
    claims: JwtClaims,
    node_call: Option<AuthenticatedNodeCall>,
}

async fn grpc_auth_middleware(
    State(state): State<GrpcAuthState>,
    mut req: Request,
    next: Next,
) -> Response {
    // Proofs of authentication are inserted by this layer alone; drop whatever arrived.
    req.extensions_mut().remove::<AuthenticatedNodeCall>();
    req.extensions_mut().remove::<JwtClaims>();
    req.extensions_mut().remove::<AuthLayerApplied>();
    // Every request this layer processes is marked, on the authentication-off path and on every
    // authenticated path (user, delegated, internal and public methods) alike; services read the
    // marker, and a request without it skipped the layer.
    req.extensions_mut()
        .insert(AuthLayerApplied::new(!state.auth_disabled));
    let path = req.uri().path().to_string();
    let mut req = limit_request_body(req, &path, &state.policies);
    if state.auth_disabled {
        AuthDecision::report(req.extensions(), false);
        return next.run(req).await;
    }
    let grpc_web = is_grpc_web(req.headers());

    let decision = admit(&state, &path, req.headers_mut()).await;
    // The limiter's open-request slot is released here, not when the response ends.
    AuthDecision::report(
        req.extensions(),
        decision
            .as_ref()
            .err()
            .is_some_and(|(rejection, _)| rejection.counts_against_limiter()),
    );
    match decision {
        Ok(authenticated) => {
            let mut stream_expires_at = None;
            if let Some(Authenticated { claims, node_call }) = authenticated {
                if is_streaming_response(&path) {
                    stream_expires_at = Some(claims.exp);
                }
                req.extensions_mut().insert(claims);
                if let Some(proof) = node_call {
                    req.extensions_mut().insert(proof);
                }
            }
            let response = next.run(req).await;
            // A stream must not outlive the credential that opened it. A unary response ends
            // with the call, so it is not wrapped (the wrapper costs a timer and a body
            // adapter per call).
            match stream_expires_at {
                Some(exp) => end_at_expiry(response, exp, state.clock.as_ref()),
                None => response,
            }
        }
        Err((rejection, detail)) => {
            metrics::counter!("plexspaces_grpc_auth_rejections_total", "reason" => rejection.reason())
                .increment(1);
            let mut response = rejection_response(rejection.status(&detail), grpc_web);
            if rejection.counts_against_limiter() {
                response.extensions_mut().insert(CountedAuthFailure);
            }
            response
        }
    }
}

/// Caps each request message at the method's `max_request_bytes`: a message over it ends the
/// read with RESOURCE_EXHAUSTED, which tonic hands back as the call's status. Applied before the
/// caller is admitted, so an unauthenticated caller makes the node buffer at most one message of
/// the method's size at a time. gRPC-Web, a single message, is capped as a whole body.
fn limit_request_body(req: Request, path: &str, policies: &AccessPolicies) -> Request {
    use crate::grpc_request_limit::{limit_each_message, limit_whole_body, web_text_limit};
    let limit = policies
        .lookup(path)
        .map_or(DEFAULT_MAX_REQUEST_BYTES, |policy| policy.max_request_bytes);
    let (parts, body) = req.into_parts();
    let body = match GrpcKind::of_headers(&parts.headers) {
        Some(GrpcKind::Grpc) => limit_each_message(body, limit),
        Some(GrpcKind::WebText) => limit_whole_body(body, web_text_limit(limit)),
        Some(GrpcKind::Web) | None => limit_whole_body(body, limit),
    };
    Request::from_parts(parts, body)
}

/// Whether the request is a gRPC-Web call (browsers), which has no trailers frame to read.
pub(crate) fn is_grpc_web(headers: &HeaderMap) -> bool {
    plexspaces_common::GrpcKind::of_headers(headers).is_some_and(|kind| kind.is_web())
}

/// Decides whether the request for `path` is admitted: `Ok(None)` for a public method (identity
/// headers stripped), `Ok(Some(..))` for an authenticated caller whose credential has not
/// expired, and the rejection otherwise (an unclassified method is refused).
async fn admit(
    state: &GrpcAuthState,
    path: &str,
    headers: &mut HeaderMap,
) -> Result<Option<Authenticated>, Denied> {
    let Some(policy) = state.policies.lookup(path) else {
        return Err((
            Rejection::MethodUnlisted,
            "method is not classified".to_string(),
        ));
    };
    if policy.user == UserAccess::Public {
        strip_identity_headers(headers);
        return Ok(None);
    }
    let authenticated = authenticate(state, path, policy, headers).await?;
    if authenticated.claims.exp.saturating_mul(1000) <= state.clock.now_ms() {
        return Err((Rejection::Unauthenticated, "credential expired".to_string()));
    }
    Ok(Some(authenticated))
}

/// Validates the caller, applies `policy` and rewrites `headers` to the identity the handler
/// may trust.
async fn authenticate(
    state: &GrpcAuthState,
    path: &str,
    policy: &Policy,
    headers: &mut HeaderMap,
) -> Result<Authenticated, Denied> {
    let token = single_bearer_token(headers)?;
    if peek_issuer(&token).as_deref() == Some(NODE_TOKEN_ISSUER) {
        return authenticate_node_token(state, path, policy, &token, headers);
    }
    authenticate_user(state, path, policy, headers).await
}

/// The one bearer token of the request; a missing, repeated, oversize or non-bearer
/// `authorization` header is rejected.
fn single_bearer_token(headers: &HeaderMap) -> Result<String, Denied> {
    let unauthenticated = |m: &str| (Rejection::Unauthenticated, m.to_string());
    let mut values = headers.get_all("authorization").iter();
    let header = values
        .next()
        .ok_or_else(|| unauthenticated("missing bearer token"))?;
    if values.next().is_some() {
        return Err(unauthenticated(
            "exactly one authorization header is allowed",
        ));
    }
    if header.len() > MAX_AUTHORIZATION_BYTES {
        return Err((
            Rejection::HeaderTooLarge,
            "authorization header too large".into(),
        ));
    }
    Ok(header
        .to_str()
        .ok()
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or_else(|| unauthenticated("authorization must be a bearer token"))?
        .to_string())
}

/// Accepts a node-to-node call. Without a configured key the node cannot verify the token,
/// which is the server's fault (`Unavailable`), not the caller's.
fn authenticate_node_token(
    state: &GrpcAuthState,
    path: &str,
    policy: &Policy,
    token: &str,
    headers: &mut HeaderMap,
) -> Result<Authenticated, Denied> {
    let key = state.jwt_key_pair.as_ref().ok_or((
        Rejection::Unavailable,
        "auth enabled but JWT key not configured".to_string(),
    ))?;
    let claims = validate_node_token(key, token).map_err(|e| {
        tracing::debug!(path = %path, error = %e, "node token rejected");
        let rejection = if e.kind() == RejectionKind::BadToken {
            Rejection::BadCredential
        } else {
            Rejection::Unauthenticated
        };
        (rejection, "invalid node token".to_string())
    })?;
    let kind = accept_node_call(path, policy, &claims, headers)?;
    metrics::counter!("plexspaces_grpc_auth_accepted_total", "caller" => "node").increment(1);
    let node_call = Some(AuthenticatedNodeCall::new(claims.sub.clone(), kind));
    Ok(Authenticated { claims, node_call })
}

/// Accepts a user call. Identity headers are stamped only after every check passed, so a
/// rejected request never reaches a handler with trusted identity headers.
async fn authenticate_user(
    state: &GrpcAuthState,
    path: &str,
    policy: &Policy,
    headers: &mut HeaderMap,
) -> Result<Authenticated, Denied> {
    let claims = authenticate_claims(
        headers,
        path,
        &state.jwt_key_pair,
        &state.token_repo,
        Credentials::BearerOnly,
    )
    .await
    .map_err(|failure| {
        let rejection = if failure.status == axum::http::StatusCode::SERVICE_UNAVAILABLE {
            Rejection::Unavailable
        } else if failure.counts_against_limiter {
            Rejection::BadCredential
        } else {
            Rejection::Unauthenticated
        };
        (rejection, failure.message)
    })?;
    validate_tenant_name(&claims.tenant_id, true)
        .map_err(|e| (Rejection::ScopeNameInvalid, format!("token tenant: {e}")))?;
    validate_namespace_header(headers)?;
    authorize_namespace_header(headers, &claims)?;
    check_user_class(policy, &claims)?;
    // Strip every client-supplied identity header, then stamp the verified ones.
    headers.remove(NODE_CALL_KIND_HEADER);
    claims.stamp_identity_headers(headers);
    metrics::counter!("plexspaces_grpc_auth_accepted_total", "caller" => "user").increment(1);
    Ok(Authenticated {
        claims,
        node_call: None,
    })
}

/// Whether the method's user policy admits this caller (members always, admins-only methods
/// need `is_admin`, and a method that names roles needs one of them). Also called by the HTTP
/// routes, so a method that is admin-only over gRPC is admin-only over HTTP from the same row.
pub(crate) fn check_user_class(policy: &Policy, claims: &JwtClaims) -> Result<(), Denied> {
    let class_admits = match policy.user {
        UserAccess::Member => true,
        UserAccess::TenantAdmin => claims.is_admin,
        UserAccess::Public | UserAccess::SystemOnly => false,
    };
    let roles_admit =
        policy.roles.is_empty() || claims.roles.iter().any(|role| policy.roles.contains(role));
    if class_admits && roles_admit {
        Ok(())
    } else {
        Err((
            Rejection::UserClassDenied,
            "this method is not available to your role".to_string(),
        ))
    }
}

/// A request carries at most one valid `x-namespace`.
fn validate_namespace_header(headers: &HeaderMap) -> Result<(), Denied> {
    let invalid = |m: &str| (Rejection::ScopeNameInvalid, m.to_string());
    let mut values = headers.get_all(NAMESPACE_HEADER).iter();
    if let Some(first) = values.next() {
        if values.next().is_some() {
            return Err(invalid("more than one namespace"));
        }
        let namespace = first
            .to_str()
            .map_err(|_| invalid("namespace is not text"))?;
        validate_namespace_name(namespace).map_err(|e| invalid(&format!("namespace: {e}")))?;
    }
    Ok(())
}

/// Refuses a request whose `x-namespace` the token does not reach (tier 1, docs/security.md,
/// "Namespace authorization"); an absent or empty header names none and passes to the services.
/// Call after [`validate_namespace_header`], so the header is single-valued text.
fn authorize_namespace_header(headers: &HeaderMap, claims: &JwtClaims) -> Result<(), Denied> {
    let namespace = headers
        .get(NAMESPACE_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if claims.reaches_named_namespace(namespace) {
        Ok(())
    } else {
        Err((
            Rejection::NamespaceDenied,
            RequestContextError::NamespaceNotAllowed.to_string(),
        ))
    }
}

/// Longest `x-user-id` a delegated call may carry.
const MAX_USER_ID_BYTES: usize = 256;

/// A delegated call carries at most one `x-user-id`, and it must be printable ASCII without
/// whitespace: handlers use it as a storage key and a log field.
fn validate_user_id_header(headers: &HeaderMap) -> Result<(), Denied> {
    let invalid = |m: &str| (Rejection::NodeTenantInvalid, m.to_string());
    let mut values = headers.get_all(USER_ID_HEADER).iter();
    if let Some(first) = values.next() {
        if values.next().is_some() {
            return Err(invalid("more than one user id"));
        }
        let bytes = first.as_bytes();
        if bytes.len() > MAX_USER_ID_BYTES || !bytes.iter().all(u8::is_ascii_graphic) {
            return Err(invalid("delegated user id is not valid"));
        }
    }
    Ok(())
}

/// Applies the trust rules for a verified node token to `headers` and returns the call kind.
fn accept_node_call(
    path: &str,
    policy: &Policy,
    claims: &JwtClaims,
    headers: &mut HeaderMap,
) -> Result<NodeCallKind, Denied> {
    let kind = single_header(headers, NODE_CALL_KIND_HEADER)
        .and_then(|v| v.to_str().ok().and_then(NodeCallKind::parse))
        .ok_or((
            Rejection::NodeCallKindInvalid,
            "node call needs exactly one valid call kind".to_string(),
        ))?;
    if !policy.node.permits(kind) {
        tracing::debug!(path = %path, kind = kind.as_str(), "node call refused by policy");
        return Err((
            Rejection::NodeMethodDenied,
            format!(
                "{} node calls are not allowed on this method",
                kind.as_str()
            ),
        ));
    }

    let node_caller = HeaderValue::from_str(&claims.sub).map_err(|_| {
        (
            Rejection::Unauthenticated,
            "invalid node subject".to_string(),
        )
    })?;
    match kind {
        NodeCallKind::Internal => {
            // The system scope carries no tenant or user. `x-namespace` is not an identity
            // header and survives, so it is validated like it is for every other caller.
            strip_identity_headers(headers);
            validate_namespace_header(headers)?;
            headers.insert(ADMIN_HEADER, HeaderValue::from_static("true"));
        }
        NodeCallKind::Delegated => {
            let bad_tenant = || {
                (
                    Rejection::NodeTenantInvalid,
                    "delegated call needs exactly one valid tenant".to_string(),
                )
            };
            let tenant = single_header(headers, plexspaces_common::TENANT_HEADER)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(bad_tenant)?;
            validate_tenant_name(tenant, true).map_err(|e| {
                (
                    Rejection::NodeTenantInvalid,
                    format!("delegated tenant: {e}"),
                )
            })?;
            validate_namespace_header(headers)?;
            validate_user_id_header(headers)?;
            // A delegated call is never admin: a node token cannot confer admin rights.
            headers.remove(plexspaces_common::ADMIN_HEADER);
            headers.remove(plexspaces_common::ROLES_HEADER);
            headers.remove(plexspaces_common::GROUPS_HEADER);
            headers.remove(NODE_CALLER_HEADER);
            // The origin node authorized the client and forwards no claims, so the grant is the
            // wildcard, stamped here for services that cannot see the node-call proof
            // (docs/security.md, "Trust model").
            headers.insert(
                ALLOWED_NAMESPACES_HEADER,
                HeaderValue::from_static(NAMESPACE_WILDCARD),
            );
        }
    }
    headers.remove(NODE_CALL_KIND_HEADER);
    headers.insert(NODE_CALLER_HEADER, node_caller);
    Ok(kind)
}

/// The value of `name` when the request has exactly one.
fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

/// Removes every identity header and the call-kind header: the one list of headers a client can
/// never be allowed to set (docs/security.md, "HTTP gateway").
pub(crate) fn strip_identity_headers(headers: &mut HeaderMap) {
    for name in IDENTITY_HEADERS {
        headers.remove(name);
    }
    headers.remove(NODE_CALL_KIND_HEADER);
}

/// The identity headers authentication-off keeps: the tenant and user a caller declares for
/// itself, which scope its own requests.
const SELF_DECLARED_HEADERS: [&str; 2] = [TENANT_HEADER, USER_ID_HEADER];

/// With authentication off, removes every privilege header (derived from [`IDENTITY_HEADERS`], so
/// a new one is stripped by default) and keeps [`SELF_DECLARED_HEADERS`]
/// (docs/security.md, "HTTP gateway").
pub(crate) fn strip_privileged_headers(headers: &mut HeaderMap) {
    for name in IDENTITY_HEADERS
        .iter()
        .filter(|name| !SELF_DECLARED_HEADERS.contains(name))
    {
        headers.remove(*name);
    }
    headers.remove(NODE_CALL_KIND_HEADER);
}

/// A gRPC "trailers-only" error response. Only an authentication or authorization refusal also
/// changes the HTTP status of a gRPC-Web call (browsers surface it before the trailers); every
/// other rejection keeps HTTP 200 with `grpc-status`, which gRPC-Web clients read.
pub(crate) fn rejection_response(status: Status, grpc_web: bool) -> Response {
    let http_status = matches!(
        status.code(),
        Code::Unauthenticated | Code::PermissionDenied
    )
    .then(|| plexspaces_grpc_middleware::http_status::http_status_of_code(status.code()));
    let mut response = status.into_http::<Body>();
    if let (true, Some(code)) = (grpc_web, http_status) {
        *response.status_mut() = code;
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    // Without `wasm` the module limit equals the default, so the two cannot be told apart.
    #[cfg(feature = "wasm")]
    #[test]
    fn only_the_admin_only_module_methods_take_a_module_sized_request() {
        for path in classified_paths() {
            let policy = policy_for(path).expect("a classified path has a policy");
            let carries_module = MODULE_METHODS.contains(&path);
            assert_eq!(
                policy.max_request_bytes == MODULE_MAX_REQUEST_BYTES,
                carries_module,
                "{path}"
            );
            if carries_module {
                assert_eq!(policy.user, UserAccess::TenantAdmin, "{path}");
            } else {
                assert_eq!(
                    policy.max_request_bytes, DEFAULT_MAX_REQUEST_BYTES,
                    "{path}"
                );
            }
        }
    }

    #[test]
    fn a_service_with_a_module_sized_decode_limit_hosts_only_module_methods() {
        for path in classified_paths() {
            let service = path.strip_prefix('/').unwrap().split('/').next().unwrap();
            assert_eq!(
                MODULE_SERVICES.contains(&service),
                MODULE_METHODS.contains(&path),
                "{path}"
            );
        }
        for path in MODULE_METHODS {
            let service = path.strip_prefix('/').unwrap().split('/').next().unwrap();
            assert!(MODULE_SERVICES.contains(&service), "{path}");
        }
        for service in MODULE_SERVICES {
            assert!(AccessPolicies::default().ensure_services_classified(&[service]).is_ok(), "{service}");
        }
    }

    #[test]
    fn registration_limits_follow_the_module_services() {
        for service in MODULE_SERVICES {
            assert_eq!(
                service_decode_limit(service),
                MODULE_MAX_REQUEST_BYTES,
                "{service}"
            );
        }
        assert_eq!(
            service_decode_limit("plexspaces.application.v1.ApplicationService"),
            DEFAULT_MAX_REQUEST_BYTES
        );
        assert_eq!(DEFAULT_MAX_REQUEST_BYTES, 5 * 1024 * 1024);
    }

    /// The methods whose cap the size tests exercise, with the method's limit.
    const CAPPED: [(&str, usize); 2] = [
        (MODULE_METHODS[0], MODULE_MAX_REQUEST_BYTES),
        (
            "/plexspaces.actor.v1.ActorService/SendMessage",
            DEFAULT_MAX_REQUEST_BYTES,
        ),
    ];

    /// A gRPC message: uncompressed flag, big-endian length, `payload` bytes of body.
    fn grpc_message(declared: usize, payload: usize) -> Vec<u8> {
        let mut bytes = vec![0u8];
        bytes.extend_from_slice(&u32::try_from(declared).unwrap().to_be_bytes());
        bytes.resize(5 + payload, 0);
        bytes
    }

    /// The request body after the layer's cap, for a call of `content_type` to `path` whose
    /// body arrives as `chunks`.
    fn capped_body(content_type: &str, path: &str, chunks: Vec<Vec<u8>>) -> Body {
        let body = Body::from_stream(futures::stream::iter(
            chunks.into_iter().map(Ok::<_, std::io::Error>),
        ));
        let request = HttpRequest::post(path)
            .header("content-type", content_type)
            .body(body)
            .unwrap();
        limit_request_body(request, path, &AccessPolicies::default()).into_body()
    }

    use crate::grpc_request_limit::test_support::read_body;

    /// The cap is applied to the body before any service decodes it (tonic only bounds a
    /// message after the layers ran), per message for native gRPC: a stream of messages that
    /// each fit passes however long it is.
    #[tokio::test]
    async fn a_native_grpc_stream_of_messages_within_the_limit_passes_whatever_its_length() {
        for (path, limit) in CAPPED {
            let message = 64 * 1024;
            let chunks = (0..limit / message + 2)
                .map(|_| grpc_message(message, message))
                .collect();
            let read = read_body(capped_body("application/grpc", path, chunks)).await;
            assert!(
                read.unwrap() > limit,
                "{path}: more than the limit in total"
            );
        }
    }

    #[tokio::test]
    async fn a_native_grpc_message_over_the_limit_is_refused_and_one_at_it_passes() {
        for (path, limit) in CAPPED {
            for content_type in ["application/grpc", "application/grpc+proto"] {
                let at = vec![grpc_message(limit, limit)];
                let read = read_body(capped_body(content_type, path, at)).await;
                assert_eq!(read.unwrap(), 5 + limit, "{path} at the limit");
                let over = vec![grpc_message(limit + 1, 0)];
                let refused = read_body(capped_body(content_type, path, over)).await;
                assert_eq!(
                    refused.unwrap_err().code(),
                    Code::ResourceExhausted,
                    "{path} over"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_body_error_that_is_not_the_limit_is_not_reported_as_too_large() {
        for content_type in [
            "application/grpc",
            "application/grpc-web",
            "application/grpc-web-text",
        ] {
            let path = CAPPED[1].0;
            let broken = Body::from_stream(futures::stream::iter(vec![Err::<Vec<u8>, _>(
                Status::cancelled("client reset"),
            )]));
            let request = HttpRequest::post(path)
                .header("content-type", content_type)
                .body(broken)
                .unwrap();
            let read = read_body(limit_request_body(request, path, &AccessPolicies::default()).into_body()).await;
            assert_eq!(read.unwrap_err().code(), Code::Cancelled, "{content_type}");
        }
    }

    /// gRPC-Web has no client streaming: the whole body is capped, the base64 text flavour at
    /// the encoded size of the limit.
    #[tokio::test]
    async fn a_grpc_web_body_is_capped_whole_and_the_text_flavour_at_its_encoded_size() {
        use crate::grpc_request_limit::web_text_limit;
        for (path, limit) in CAPPED {
            for (content_type, cap) in [
                ("application/grpc-web", limit),
                ("application/grpc-web+proto", limit),
                ("application/grpc-web-text", web_text_limit(limit)),
            ] {
                let at = read_body(capped_body(content_type, path, vec![vec![0; cap]])).await;
                assert_eq!(at.unwrap(), cap, "{path} {content_type} at the cap");
                let over = read_body(capped_body(content_type, path, vec![vec![0; cap + 1]])).await;
                assert_eq!(
                    over.unwrap_err().code(),
                    Code::ResourceExhausted,
                    "{path} {content_type}"
                );
            }
        }
    }

    /// A native stream over a real tonic service behind the layer: the oversized message ends
    /// the call with RESOURCE_EXHAUSTED (not INTERNAL or UNKNOWN), with authentication on, for
    /// a public method without a token and for a member method with one.
    #[tokio::test]
    async fn a_message_over_the_limit_ends_a_real_call_resource_exhausted() {
        let key = key();
        let (_reporter, health) = tonic_health::server::health_reporter();
        let app = guard_grpc_routes(
            tonic::service::Routes::new(health).into_axum_router(),
            GrpcAuthState {
                policies: AccessPolicies::default(),
                auth_disabled: false,
                jwt_key_pair: Some(key.clone()),
                token_repo: None,
                clock: Arc::new(plexspaces_common::SystemClock),
            },
        );
        let token = bearer(&user_token_for(&key, "tenant-a", false));
        for (path, authorization) in [
            ("/grpc.health.v1.Health/Check", None),
            ("/grpc.health.v1.Health/Watch", Some(token.as_str())),
        ] {
            let mut request = HttpRequest::post(path).header("content-type", "application/grpc");
            if let Some(authorization) = authorization {
                request = request.header("authorization", authorization);
            }
            let body = Body::from(grpc_message(DEFAULT_MAX_REQUEST_BYTES + 1, 0));
            let response = app
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            let status = Status::from_header_map(response.headers())
                .unwrap_or_else(|| panic!("{path}: no grpc-status in the response headers"));
            assert_eq!(status.code(), Code::ResourceExhausted, "{path}");
        }
    }

    use axum::http::{Request as HttpRequest, StatusCode};
    use plexspaces_actor::NodeTokenSource;
    use plexspaces_actor::RequestContextExt;
    use plexspaces_common::Clock as _;
    use plexspaces_grpc_middleware::jwt::sign_jwt_with_keypair;
    use plexspaces_grpc_middleware::NodeTokenMinter;
    use tower::ServiceExt;

    fn headers_of_every_identity_name() -> HeaderMap {
        let mut headers = HeaderMap::new();
        for name in IDENTITY_HEADERS {
            headers.insert(name, HeaderValue::from_static("forged"));
        }
        headers.insert(NODE_CALL_KIND_HEADER, HeaderValue::from_static("internal"));
        headers.insert("x-request-id", HeaderValue::from_static("keep"));
        headers
    }

    #[test]
    fn stripping_removes_every_identity_header_and_the_call_kind() {
        let mut headers = headers_of_every_identity_name();
        strip_identity_headers(&mut headers);
        assert_eq!(headers.len(), 1, "only the unrelated header stays");
        assert!(headers.contains_key("x-request-id"));
    }

    #[test]
    fn stripping_privileged_headers_keeps_only_what_a_caller_declares_for_itself() {
        let mut headers = headers_of_every_identity_name();
        strip_privileged_headers(&mut headers);
        assert!(headers.contains_key(TENANT_HEADER) && headers.contains_key(USER_ID_HEADER));
        assert!(headers.contains_key("x-request-id"));
        assert!(!headers.contains_key(NODE_CALL_KIND_HEADER));
        assert_eq!(
            headers.len(),
            3,
            "tenant, user and the unrelated header: {headers:?}"
        );
    }

    const PING: &str = "/plexspaces.node.v1.NodeService/Ping";
    const SEND: &str = "/plexspaces.actor.v1.ActorService/SendMessage";
    const CONNECT: &str = "/plexspaces.node.v1.NodeService/ConnectNodes";
    const LIST_USERS: &str = "/plexspaces.security.v1.UserService/ListUsers";
    const SHUTDOWN: &str = "/plexspaces.system.v1.SystemService/Shutdown";

    fn key() -> Arc<JwtKeyPair> {
        Arc::new(JwtKeyPair::generate_es256().unwrap())
    }

    /// Key under which [`echo`] reports the node-call proof the handler found in the request
    /// extensions as `<node>/<kind>`. It is not a valid header name, so no client can send it.
    const PROOF: &str = "@node-call-proof";

    /// Key under which [`echo`] reports the `AuthLayerApplied` marker of the request
    /// (`true`/`false`); absent when the request carried none.
    const MARKER: &str = "@auth-layer-applied";

    /// Headers the guarded handler saw, as a JSON object (header name to value), plus the
    /// node-call proof of its extensions.
    async fn echo(req: Request) -> axum::Json<HashMap<String, String>> {
        let mut seen: HashMap<String, String> = req
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
            .collect();
        if let Some(proof) = req.extensions().get::<AuthenticatedNodeCall>() {
            seen.insert(
                PROOF.to_string(),
                format!("{}/{}", proof.node_id(), proof.kind().as_str()),
            );
        }
        if let Some(marker) = AuthLayerApplied::of(req.extensions()) {
            seen.insert(MARKER.to_string(), marker.auth_enabled().to_string());
        }
        axum::Json(seen)
    }

    fn app(key: &Arc<JwtKeyPair>, auth_disabled: bool) -> Router {
        guard_grpc_routes(
            Router::new().fallback(echo),
            GrpcAuthState {
                policies: AccessPolicies::default(),
                auth_disabled,
                jwt_key_pair: Some(key.clone()),
                token_repo: None,
                clock: Arc::new(plexspaces_common::SystemClock),
            },
        )
    }

    /// A user token that reaches every namespace of its tenant (`"*"`).
    fn user_token_for(key: &JwtKeyPair, tenant: &str, admin: bool) -> String {
        user_token_holding(key, tenant, admin, &["*"])
    }

    /// A user token holding exactly `namespaces` (empty: none).
    fn user_token_holding(
        key: &JwtKeyPair,
        tenant: &str,
        admin: bool,
        namespaces: &[&str],
    ) -> String {
        let now = chrono::Utc::now().timestamp();
        sign_jwt_with_keypair(
            key,
            &JwtClaims {
                sub: "user-1".into(),
                exp: now + 600,
                iat: now,
                iss: "plexspaces".into(),
                aud: vec![],
                tenant_id: tenant.into(),
                roles: vec![],
                groups: vec![],
                is_admin: admin,
                namespaces: namespaces.iter().map(|ns| ns.to_string()).collect(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn node_token(key: &Arc<JwtKeyPair>) -> String {
        NodeTokenMinter::new(key.clone(), "n1")
            .bearer_token()
            .unwrap()
    }

    struct Reply {
        http: StatusCode,
        grpc_status: Option<String>,
        grpc_message: String,
        seen: HashMap<String, String>,
    }

    async fn call(app: &Router, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut req = HttpRequest::post(path).header("content-type", "application/grpc");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let http = response.status();
        let grpc_status = response
            .headers()
            .get("grpc-status")
            .map(|v| v.to_str().unwrap().to_string());
        let grpc_message = response
            .headers()
            .get("grpc-message")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let seen = serde_json::from_slice(&body).unwrap_or_default();
        Reply {
            http,
            grpc_status,
            grpc_message,
            seen,
        }
    }

    fn code(c: Code) -> Option<String> {
        Some((c as i32).to_string())
    }

    fn bearer(token: &str) -> String {
        format!("Bearer {token}")
    }

    /// The request context a handler behind the layer would build from what it received.
    async fn ctx_of(reply: &Reply) -> plexspaces_actor::RequestContext {
        try_ctx_of(reply, &HashMap::new()).await.unwrap()
    }

    /// Like [`ctx_of`] for a request that also carries the given `namespace`-style `labels`.
    async fn try_ctx_of(
        reply: &Reply,
        labels: &HashMap<String, String>,
    ) -> Result<plexspaces_actor::RequestContext, plexspaces_common::RequestContextError> {
        let mut request = tonic::Request::new(());
        for (k, v) in &reply.seen {
            if let (Ok(k), Ok(v)) = (
                tonic::metadata::MetadataKey::from_bytes(k.as_bytes()),
                tonic::metadata::MetadataValue::try_from(v.as_str()),
            ) {
                request.metadata_mut().insert(k, v);
            }
        }
        if let Some((node, kind)) = reply.seen.get(PROOF).and_then(|p| p.split_once('/')) {
            let kind = NodeCallKind::parse(kind).unwrap();
            request
                .extensions_mut()
                .insert(AuthenticatedNodeCall::new(node, kind));
        }
        if let Some(enabled) = reply.seen.get(MARKER) {
            request
                .extensions_mut()
                .insert(AuthLayerApplied::new(enabled == "true"));
        }
        let locator: Arc<dyn plexspaces_actor::ServiceLocator> =
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new());
        plexspaces_actor::request_context_from_grpc_call(
            request.metadata(),
            request.extensions(),
            labels,
            &locator,
        )
        .await
    }

    // ----- authentication -------------------------------------------------------------------

    #[tokio::test]
    async fn a_request_without_a_token_is_unauthenticated() {
        let app = app(&key(), false);
        let reply = call(
            &app,
            SEND,
            &[("x-tenant-id", "victim"), ("x-admin", "true")],
        )
        .await;
        assert_eq!(reply.grpc_status, code(Code::Unauthenticated));
        assert_eq!(
            reply.http,
            StatusCode::OK,
            "native gRPC errors travel in the grpc-status header"
        );
    }

    #[tokio::test]
    async fn grpc_web_callers_also_get_the_http_status() {
        let app = app(&key(), false);
        let req = HttpRequest::post(SEND)
            .header("content-type", "application/grpc-web+proto")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()["grpc-status"], "16");
    }

    #[tokio::test]
    async fn an_invalid_expired_or_foreign_token_is_unauthenticated() {
        let key = key();
        let app = app(&key, false);
        let foreign = user_token_for(&JwtKeyPair::generate_es256().unwrap(), "t1", false);
        for token in ["garbage".to_string(), foreign] {
            let reply = call(&app, SEND, &[("authorization", &bearer(&token))]).await;
            assert_eq!(reply.grpc_status, code(Code::Unauthenticated));
        }
        // Jsonwebtoken judges expiry on the system clock, so the minter's manual clock starts
        // two hours before it.
        let long_ago =
            plexspaces_common::ManualClock::at(plexspaces_common::SystemClock.now_ms() - 7_200_000);
        let expired = NodeTokenMinter::with_clock(key.clone(), "n1", 120, Arc::new(long_ago))
            .bearer_token()
            .unwrap();
        let reply = call(
            &app,
            PING,
            &[
                ("authorization", &bearer(&expired)),
                ("x-plexspaces-call-kind", "internal"),
            ],
        )
        .await;
        assert_eq!(reply.grpc_status, code(Code::Unauthenticated));
    }

    /// Whether the refusal of `path` with `headers` is marked to count toward the failed-auth
    /// limiter, and its gRPC status.
    async fn counted(app: &Router, path: &str, headers: &[(&str, &str)]) -> (bool, Option<String>) {
        let mut req = HttpRequest::post(path).header("content-type", "application/grpc");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response
            .headers()
            .get("grpc-status")
            .map(|v| v.to_str().unwrap().to_string());
        (
            response.extensions().get::<CountedAuthFailure>().is_some(),
            status,
        )
    }

    #[tokio::test]
    async fn only_bad_signature_and_bad_format_tokens_are_marked_to_count() {
        let key = key();
        let app = app(&key, false);
        let foreign = user_token_for(&JwtKeyPair::generate_es256().unwrap(), "t1", false);
        for token in ["garbage".to_string(), foreign] {
            let (marked, status) = counted(&app, SEND, &[("authorization", &bearer(&token))]).await;
            assert!(marked, "{token}");
            assert_eq!(status, code(Code::Unauthenticated));
        }
        let long_ago =
            plexspaces_common::ManualClock::at(plexspaces_common::SystemClock.now_ms() - 7_200_000);
        let expired_node = NodeTokenMinter::with_clock(key.clone(), "n1", 120, Arc::new(long_ago))
            .bearer_token()
            .unwrap();
        let forged_node = NodeTokenMinter::new(JwtKeyPair::generate_es256().unwrap().into(), "n1")
            .bearer_token()
            .unwrap();
        let expired_user = expired_user_token(&key);
        for (token, marked) in [
            (expired_node, false),
            (forged_node, true),
            (expired_user, false),
        ] {
            let headers = [
                ("authorization", &*bearer(&token)),
                ("x-plexspaces-call-kind", "internal"),
            ];
            let (actual, status) = counted(&app, PING, &headers).await;
            assert_eq!(actual, marked);
            assert_eq!(status, code(Code::Unauthenticated));
        }
        // No credential, an oversized header and a refused role are not guesses.
        assert!(!counted(&app, SEND, &[]).await.0);
        assert!(
            !counted(
                &app,
                SEND,
                &[("authorization", &"a".repeat(MAX_AUTHORIZATION_BYTES + 1))]
            )
            .await
            .0
        );
        let member = bearer(&user_token_for(&key, "t1", false));
        let (denied, status) = counted(&app, LIST_USERS, &[("authorization", &member)]).await;
        assert!(!denied);
        assert_eq!(status, code(Code::PermissionDenied));
    }

    /// The status of a call from `203.0.113.9` through the layer behind the real limiter, and its
    /// `retry-after`.
    async fn limited_call(
        app: &Router,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (Option<String>, Option<String>) {
        let mut req = HttpRequest::post(path).header("content-type", "application/grpc");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let mut req = req.body(Body::empty()).unwrap();
        let peer: std::net::SocketAddr = "203.0.113.9:4000".parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        let response = app.clone().oneshot(req).await.unwrap();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .map(|value| value.to_str().unwrap().to_string())
        };
        (header("grpc-status"), header("retry-after"))
    }

    fn behind_the_limiter(key: &Arc<JwtKeyPair>) -> Router {
        let guard = crate::failed_auth_limiter::FailedAuthGuard::new(
            Arc::new(plexspaces_common::ManualClock::new()),
            plexspaces_common::TrustedProxies::default(),
        );
        crate::failed_auth_limiter::limit_failed_auth(app(key, false), &guard)
    }

    #[tokio::test]
    async fn bad_user_tokens_reach_the_limiter_through_the_marker_and_block_the_peer() {
        let key = key();
        let app = behind_the_limiter(&key);
        for _ in 0..crate::failed_auth_limiter::FAILED_AUTH_MAX {
            let (status, _) =
                limited_call(&app, SEND, &[("authorization", &bearer("garbage"))]).await;
            assert_eq!(status, code(Code::Unauthenticated));
        }
        // A valid token is refused too: the answer comes before it is read.
        let valid = bearer(&user_token_for(&key, "t1", false));
        let (status, retry_after) = limited_call(&app, SEND, &[("authorization", &valid)]).await;
        assert_eq!(status, code(Code::ResourceExhausted));
        assert_eq!(retry_after.as_deref(), Some("60"));
    }

    /// A peer node whose key differs (a rotation in progress) is counted like any bad token.
    #[tokio::test]
    async fn a_node_token_signed_with_another_key_counts_and_blocks_that_address() {
        let key = key();
        let app = behind_the_limiter(&key);
        let forged = NodeTokenMinter::new(JwtKeyPair::generate_es256().unwrap().into(), "n1")
            .bearer_token()
            .unwrap();
        let headers = [
            ("authorization", &*bearer(&forged)),
            ("x-plexspaces-call-kind", "internal"),
        ];
        for _ in 0..crate::failed_auth_limiter::FAILED_AUTH_MAX {
            assert_eq!(
                limited_call(&app, PING, &headers).await.0,
                code(Code::Unauthenticated)
            );
        }
        let genuine = bearer(&node_token(&key));
        let headers = [
            ("authorization", &*genuine),
            ("x-plexspaces-call-kind", "internal"),
        ];
        assert_eq!(
            limited_call(&app, PING, &headers).await.0,
            code(Code::ResourceExhausted)
        );
    }

    fn expired_user_token(key: &JwtKeyPair) -> String {
        let now = chrono::Utc::now().timestamp();
        sign_jwt_with_keypair(
            key,
            &JwtClaims {
                sub: "user-1".into(),
                exp: now - 3600,
                iat: now - 7200,
                iss: "plexspaces".into(),
                tenant_id: "t1".into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn an_oversized_or_duplicated_authorization_header_is_rejected() {
        let key = key();
        let app = app(&key, false);
        let huge = "a".repeat(MAX_AUTHORIZATION_BYTES + 1);
        let reply = call(&app, SEND, &[("authorization", &huge)]).await;
        assert_eq!(reply.grpc_status, code(Code::Unauthenticated));
        let good = bearer(&user_token_for(&key, "t1", false));
        let reply = call(
            &app,
            SEND,
            &[("authorization", &good), ("authorization", &good)],
        )
        .await;
        assert_eq!(
            reply.grpc_status,
            code(Code::Unauthenticated),
            "two authorization headers"
        );
    }

    #[tokio::test]
    async fn a_session_cookie_does_not_authenticate_an_rpc() {
        let key = key();
        let app = app(&key, false);
        let cookie = format!("plexspaces_token={}", user_token_for(&key, "t1", false));
        let reply = call(&app, SEND, &[("cookie", &cookie)]).await;
        assert_eq!(reply.grpc_status, code(Code::Unauthenticated));
    }

    #[tokio::test]
    async fn a_user_token_replaces_every_forged_identity_header() {
        let key = key();
        let app = app(&key, false);
        let token = user_token_for(&key, "tenant-a", false);
        let reply = call(
            &app,
            SEND,
            &[
                ("authorization", &bearer(&token)),
                ("x-tenant-id", "victim"),
                ("x-admin", "true"),
                ("x-user-id", "root"),
                ("x-user-roles", "admin"),
                ("x-user-groups", "ops"),
                ("x-node-caller", "node:evil"),
                ("x-plexspaces-call-kind", "internal"),
            ],
        )
        .await;
        assert_eq!(reply.grpc_status, None, "request reaches the handler");
        assert_eq!(reply.seen["x-tenant-id"], "tenant-a");
        assert_eq!(reply.seen["x-user-id"], "user-1");
        assert_eq!(reply.seen["x-admin"], "false");
        for forged in [
            "x-user-roles",
            "x-user-groups",
            "x-node-caller",
            "x-plexspaces-call-kind",
        ] {
            assert!(
                !reply.seen.contains_key(forged),
                "{forged} must not survive"
            );
        }
        let ctx = ctx_of(&reply).await;
        assert_eq!(ctx.tenant_id(), "tenant-a");
        assert!(!ctx.is_admin());
    }

    #[tokio::test]
    async fn health_check_is_open_but_never_carries_forged_identity() {
        let app = app(&key(), false);
        let reply = call(
            &app,
            "/grpc.health.v1.Health/Check",
            &[("x-tenant-id", "victim"), ("x-admin", "true")],
        )
        .await;
        assert_eq!(reply.grpc_status, None);
        assert!(!reply.seen.contains_key("x-tenant-id"));
        assert!(!reply.seen.contains_key("x-admin"));
    }

    #[tokio::test]
    async fn health_watch_needs_authentication() {
        let key = key();
        let app = app(&key, false);
        let watch = "/grpc.health.v1.Health/Watch";
        assert_eq!(
            call(&app, watch, &[]).await.grpc_status,
            code(Code::Unauthenticated)
        );
        let token = bearer(&user_token_for(&key, "t1", false));
        assert_eq!(
            call(&app, watch, &[("authorization", &token)])
                .await
                .grpc_status,
            None
        );
    }

    #[tokio::test]
    async fn with_auth_disabled_requests_pass_untouched() {
        let app = app(&key(), true);
        let reply = call(&app, SEND, &[("x-tenant-id", "t9")]).await;
        assert_eq!(reply.grpc_status, None);
        assert_eq!(reply.seen["x-tenant-id"], "t9");
    }

    // ----- token types ----------------------------------------------------------------------

    #[tokio::test]
    async fn a_node_token_is_not_a_user_token_and_a_user_token_is_not_a_node_token() {
        let key = key();
        let app = app(&key, false);
        // A node token presented without a call kind is a node call, never a user.
        let node = bearer(&node_token(&key));
        let as_user = call(
            &app,
            LIST_USERS,
            &[
                ("authorization", &node),
                ("x-plexspaces-call-kind", "delegated"),
                ("x-tenant-id", "t1"),
            ],
        )
        .await;
        assert_eq!(as_user.grpc_status, code(Code::PermissionDenied));
        // A user token that merely looks like a node token is validated as a user.
        let now = chrono::Utc::now().timestamp();
        let lookalike = sign_jwt_with_keypair(
            &key,
            &JwtClaims {
                sub: "node:n1".into(),
                exp: now + 600,
                iat: now,
                iss: "plexspaces-node".into(),
                aud: vec![],
                tenant_id: "t1".into(),
                roles: vec![],
                groups: vec![],
                is_admin: false,
                ..Default::default()
            },
        )
        .unwrap();
        let reply = call(
            &app,
            PING,
            &[
                ("authorization", &bearer(&lookalike)),
                ("x-plexspaces-call-kind", "internal"),
            ],
        )
        .await;
        assert_eq!(
            reply.grpc_status,
            code(Code::Unauthenticated),
            "no node audience or node key id"
        );
    }

    // ----- policy table ---------------------------------------------------------------------

    #[tokio::test]
    async fn an_unlisted_method_is_denied_even_to_a_valid_user() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&user_token_for(&key, "t1", true));
        let reply = call(
            &app,
            "/plexspaces.actor.v1.ActorService/BrandNewMethod",
            &[("authorization", &token)],
        )
        .await;
        assert_eq!(reply.grpc_status, code(Code::PermissionDenied));
    }

    #[tokio::test]
    async fn a_non_admin_user_is_denied_on_admin_and_system_classes() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&user_token_for(&key, "t1", false));
        for path in [
            LIST_USERS,
            SHUTDOWN,
            CONNECT,
            PING,
            "/plexspaces.admin.v1.TracingControlService/EnableTracing",
            "/plexspaces.wasm.v1.WasmRuntimeService/DeployModule",
        ] {
            let reply = call(&app, path, &[("authorization", &token)]).await;
            assert_eq!(reply.grpc_status, code(Code::PermissionDenied), "{path}");
        }
    }

    #[tokio::test]
    async fn a_tenant_admin_reaches_admin_methods_but_never_system_only_ones() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&user_token_for(&key, "t1", true));
        for path in [
            LIST_USERS,
            "/plexspaces.wasm.v1.WasmRuntimeService/DeployModule",
        ] {
            assert_eq!(
                call(&app, path, &[("authorization", &token)])
                    .await
                    .grpc_status,
                None,
                "{path}"
            );
        }
        for path in [
            SHUTDOWN,
            CONNECT,
            PING,
            "/plexspaces.admin.v1.TracingControlService/EnableTracing",
        ] {
            let reply = call(&app, path, &[("authorization", &token)]).await;
            assert_eq!(reply.grpc_status, code(Code::PermissionDenied), "{path}");
        }
    }

    #[tokio::test]
    async fn connect_nodes_cannot_be_used_by_a_user_to_make_the_node_dial_an_address() {
        // Neither a plain user nor a tenant admin may point the node at an address of their
        // choosing: the node would present its node token there.
        let key = key();
        let app = app(&key, false);
        for admin in [false, true] {
            let token = bearer(&user_token_for(&key, "t1", admin));
            for path in [
                CONNECT,
                "/plexspaces.node.v1.NodeService/RegisterNodes",
                "/plexspaces.node.v1.NodeService/UnregisterNode",
                "/plexspaces.node.v1.NodeService/DisconnectNodes",
            ] {
                let reply = call(&app, path, &[("authorization", &token)]).await;
                assert_eq!(
                    reply.grpc_status,
                    code(Code::PermissionDenied),
                    "{path} admin={admin}"
                );
            }
        }
    }

    // The policy table is checked against the real server, not against source text:
    // `Node::start` refuses to run when a registered service has no entry here
    // (`ensure_services_classified` over the builder's service names; see
    // `start_refuses_...` and `the_started_node_...` in `tests/suite/grpc_auth_startup_tests.rs`),
    // and `every_classified_method_exists_on_the_real_server` there proves every entry below
    // is routed by a started node.
    #[test]
    fn classified_paths_are_well_formed_and_group_by_service() {
        let mut services = std::collections::BTreeSet::new();
        for path in classified_paths() {
            let mut parts = path.strip_prefix('/').unwrap().split('/');
            let (service, method) = (parts.next().unwrap(), parts.next().unwrap());
            assert!(parts.next().is_none(), "{path}");
            assert!(service.contains('.') && !method.is_empty(), "{path}");
            services.insert(service.to_string());
        }
        let services: Vec<&str> = services.iter().map(String::as_str).collect();
        assert!(AccessPolicies::default().ensure_services_classified(&services).is_ok());
    }

    /// Whether the layer lets each caller through:
    /// `(member, tenant admin, internal node call, delegated node call)`.
    type Access = (bool, bool, bool, bool);
    const PUBLIC: Access = (true, true, true, true);
    const MEMBER: Access = (true, true, false, false);
    const MEMBER_DELEGATED: Access = (true, true, false, true);
    const MEMBER_ANY_NODE: Access = (true, true, true, true);
    const ADMIN: Access = (false, true, false, false);
    const ADMIN_DELEGATED: Access = (false, true, false, true);
    const NOBODY: Access = (false, false, false, false);
    const SYSTEM_INTERNAL: Access = (false, false, true, false);
    const SYSTEM_ANY_NODE: Access = (false, false, true, true);
    const DELEGATED_NODE_ONLY: Access = (false, false, false, true);

    /// The access class of EVERY gRPC method, written out by hand from the intent documented
    /// in the module docs and kept apart from `build_policy`, so a wrong table row fails here
    /// instead of being echoed by a test that reads the same table.
    const EXPECTED_BY_SERVICE: &[(&str, &[(&str, Access)])] = &[
        (
            "grpc.health.v1.Health",
            &[("Check", PUBLIC), ("Watch", MEMBER)],
        ),
        (
            "plexspaces.actor.v1.ActorService",
            &[
                ("SpawnActor", MEMBER_DELEGATED),
                ("SpawnActors", MEMBER),
                ("GetActor", MEMBER),
                ("ListActors", MEMBER),
                ("SendMessage", MEMBER_DELEGATED),
                ("StreamMessages", MEMBER),
                ("DeleteActor", MEMBER_DELEGATED),
                ("MonitorActor", MEMBER_DELEGATED),
                ("DemonitorActor", MEMBER_DELEGATED),
                ("LinkActor", MEMBER_DELEGATED),
                ("UnlinkActor", MEMBER_DELEGATED),
                ("PeerLinkActor", DELEGATED_NODE_ONLY),
                ("PeerUnlinkActor", DELEGATED_NODE_ONLY),
                ("NotifyActorDown", DELEGATED_NODE_ONLY),
                ("CheckActorExists", MEMBER),
                ("GetActorStates", MEMBER_DELEGATED),
                ("AskReply", MEMBER_DELEGATED),
                ("CreateShardGroup", MEMBER),
                ("DeleteShardGroup", MEMBER),
                ("GetShardGroup", MEMBER),
                ("ListShardGroups", MEMBER),
                ("ScaleShardGroup", MEMBER),
                ("SendToShard", MEMBER),
                ("BroadcastShardGroup", MEMBER),
                ("ReduceShardGroup", MEMBER),
                ("AllReduceShardGroup", MEMBER),
                ("BarrierShardGroup", MEMBER),
                ("ScatterGather", MEMBER),
                ("BulkUpdateShardGroup", MEMBER),
                ("MapShardGroup", MEMBER),
            ],
        ),
        (
            "plexspaces.tuplespace.v1.TupleSpaceService",
            &[
                ("Write", MEMBER),
                ("Read", MEMBER),
                ("Take", MEMBER),
                ("Count", MEMBER_DELEGATED),
                ("Exists", MEMBER),
                ("Clear", ADMIN),
                ("GetStats", MEMBER),
                ("RenewLease", MEMBER),
                ("Subscribe", MEMBER),
                ("Unsubscribe", MEMBER),
                ("BeginTransaction", MEMBER),
                ("CommitTransaction", MEMBER),
                ("AbortTransaction", MEMBER),
            ],
        ),
        (
            "plexspaces.keyvalue.v1.KeyValueService",
            &[
                ("Get", MEMBER),
                ("Put", MEMBER),
                ("PutWithTtl", MEMBER),
                ("Delete", MEMBER),
                ("Exists", MEMBER),
                ("GetTtl", MEMBER),
                ("List", MEMBER_DELEGATED),
                ("MultiGet", MEMBER),
                ("MultiPut", MEMBER),
                ("Cas", MEMBER),
                ("Increment", MEMBER),
                ("Decrement", MEMBER),
            ],
        ),
        (
            "plexspaces.pool.v1.PoolService",
            &[
                ("CreatePool", ADMIN),
                ("Checkout", MEMBER),
                ("Checkin", MEMBER),
                ("GetStats", MEMBER),
                ("Scale", ADMIN),
                ("PauseScaling", ADMIN),
                ("ResumeScaling", ADMIN),
                ("Drain", ADMIN),
                ("DeletePool", ADMIN),
                ("StreamMetrics", MEMBER),
            ],
        ),
        (
            "plexspaces.tasks.v1.TaskService",
            &[
                ("SubmitTask", MEMBER),
                ("GetTask", MEMBER),
                ("CancelTask", MEMBER),
                ("ListTasks", MEMBER),
            ],
        ),
        (
            "plexspaces.scheduling.v1.SchedulingService",
            &[
                ("ScheduleActor", MEMBER),
                ("GetNodeCapacity", SYSTEM_INTERNAL),
                ("ListNodeCapacities", SYSTEM_INTERNAL),
                ("GetSchedulingStatus", ADMIN),
            ],
        ),
        (
            "plexspaces.wasm.v1.WasmRuntimeService",
            &[("DeployModule", ADMIN)],
        ),
        (
            "plexspaces.application.v1.ApplicationDeployService",
            &[("DeployApplication", ADMIN)],
        ),
        (
            "plexspaces.application.v1.ApplicationService",
            &[
                ("UndeployApplication", ADMIN),
                ("ListApplications", MEMBER),
                ("GetApplicationStatus", MEMBER_ANY_NODE),
            ],
        ),
        (
            "plexspaces.system.v1.SystemService",
            &[
                ("GetHealth", MEMBER),
                ("LivenessProbe", MEMBER),
                ("ReadinessProbe", MEMBER),
                ("StartupProbe", MEMBER),
                ("GetNodeReadiness", MEMBER),
                ("GetShutdownStatus", MEMBER),
                ("MarkStartupComplete", NOBODY),
                ("BeginShutdown", NOBODY),
                ("Shutdown", NOBODY),
                ("CreateBackup", NOBODY),
                ("RestoreBackup", NOBODY),
                ("ListBackups", NOBODY),
                ("GetConfig", NOBODY),
                ("SetConfig", NOBODY),
                ("GetLogs", NOBODY),
                ("GetMetrics", NOBODY),
                ("GetSystemInfo", NOBODY),
                ("GetDetailedHealth", NOBODY),
            ],
        ),
        (
            "plexspaces.metrics.v1.MetricsService",
            &[
                ("ListMetricDefinitions", MEMBER),
                ("GetMetrics", SYSTEM_ANY_NODE),
                ("ExportPrometheus", NOBODY),
                ("RecordMetric", MEMBER),
                ("RecordActorActivation", NOBODY),
                ("RecordChannelMetrics", NOBODY),
                ("RecordMessageRouting", NOBODY),
            ],
        ),
        (
            "plexspaces.processgroups.v1.ProcessGroupService",
            &[
                ("CreateGroup", MEMBER),
                ("DeleteGroup", MEMBER),
                ("JoinGroup", MEMBER),
                ("LeaveGroup", MEMBER),
                ("ListGroups", MEMBER),
                ("GetMembers", MEMBER),
                ("GetLocalMembers", MEMBER),
                ("PublishToGroup", MEMBER),
            ],
        ),
        (
            "plexspaces.node.v1.NodeService",
            &[
                ("Ping", SYSTEM_INTERNAL),
                ("PingReq", SYSTEM_INTERNAL),
                ("SendHeartbeat", SYSTEM_INTERNAL),
                ("GetMetrics", SYSTEM_INTERNAL),
                ("RegisterNodes", NOBODY),
                ("UnregisterNode", NOBODY),
                ("ConnectNodes", NOBODY),
                ("DisconnectNodes", NOBODY),
                ("GetHealth", MEMBER),
                ("CalculateCapacity", NOBODY),
                ("ListNodeApplications", NOBODY),
                ("ListConnectedNodes", NOBODY),
                ("StreamConnectedNodes", NOBODY),
                ("GetReleaseSpec", NOBODY),
            ],
        ),
        (
            "plexspaces.node.v1.ServiceLinkService",
            &[
                ("AddServiceLink", NOBODY),
                ("RemoveServiceLink", NOBODY),
                ("GetServiceLink", ADMIN),
                ("ListServiceLinks", ADMIN_DELEGATED),
            ],
        ),
        (
            "plexspaces.admin.v1.TracingControlService",
            &[
                ("EnableTracing", NOBODY),
                ("DisableTracing", NOBODY),
                ("GetTracingStatus", NOBODY),
            ],
        ),
        (
            "plexspaces.firecracker.v1.FirecrackerVmService",
            &[
                ("CreateVm", NOBODY),
                ("BootVm", NOBODY),
                ("PauseVm", NOBODY),
                ("ResumeVm", NOBODY),
                ("StopVm", NOBODY),
                ("GetVmState", NOBODY),
                ("ListVms", NOBODY),
                ("DeployApplication", NOBODY),
                ("UndeployApplication", NOBODY),
            ],
        ),
        (
            "plexspaces.dashboard.v1.DashboardService",
            &[
                ("GetSummary", MEMBER),
                ("GetNodes", MEMBER),
                ("GetNodeDashboard", MEMBER),
                ("GetApplications", MEMBER),
                ("GetActors", MEMBER),
                ("GetWorkflows", MEMBER),
                ("GetObjects", MEMBER),
                ("GetKeyValues", MEMBER),
                ("GetTupleSpaces", MEMBER),
                ("GetBlobs", MEMBER),
                ("GetBlobPresignedUrl", MEMBER),
                ("GetServiceLinks", MEMBER),
                ("GetDependencyHealth", MEMBER),
                ("GetDashboardMetrics", MEMBER),
                ("GetMetricsTable", MEMBER),
            ],
        ),
        (
            "plexspaces.storage.v1.BlobService",
            &[
                ("UploadBlob", MEMBER),
                ("DownloadBlob", MEMBER),
                ("DeleteBlob", MEMBER),
                ("GetBlobMetadata", MEMBER),
                ("ListBlobs", MEMBER_DELEGATED),
                ("GeneratePresignedUrl", MEMBER_DELEGATED),
            ],
        ),
        (
            "plexspaces.object_registry.v1.ObjectRegistry",
            &[
                ("Register", ADMIN),
                ("Unregister", ADMIN),
                ("Heartbeat", ADMIN),
                ("BatchHeartbeat", ADMIN),
                ("Lookup", MEMBER),
                ("Discover", MEMBER_DELEGATED),
                ("ListObjectTypes", MEMBER),
            ],
        ),
        (
            "plexspaces.security.v1.UserService",
            &[
                ("CreateApiToken", MEMBER),
                ("DeleteApiToken", MEMBER),
                ("ListApiTokens", MEMBER),
                ("ListUsers", ADMIN),
                ("UpdateUser", MEMBER),
                ("SetUserGrants", ADMIN),
                ("ListTenants", ADMIN),
                ("GetOrCreateByEmail", NOBODY),
            ],
        ),
    ];

    /// `EXPECTED_BY_SERVICE` flattened to `(path, access)`.
    fn expected_access() -> Vec<(String, Access)> {
        EXPECTED_BY_SERVICE
            .iter()
            .flat_map(|(service, methods)| {
                methods
                    .iter()
                    .map(move |(method, access)| (format!("/{service}/{method}"), *access))
            })
            .collect()
    }

    #[test]
    fn the_expected_access_list_covers_exactly_the_classified_methods() {
        let expected: std::collections::BTreeSet<String> = expected_access()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(
            expected.len(),
            EXPECTED_BY_SERVICE
                .iter()
                .map(|(_, m)| m.len())
                .sum::<usize>(),
            "a method is listed twice"
        );
        let classified: std::collections::BTreeSet<String> =
            classified_paths().map(str::to_string).collect();
        assert_eq!(expected, classified);
    }

    #[test]
    fn only_streaming_methods_are_cut_off_at_expiry_and_each_is_classified() {
        for method in STREAMING_METHODS {
            assert!(
                policy_for(method.path).is_some(),
                "{} is not classified",
                method.path
            );
            assert_eq!(is_streaming_response(method.path), method.server);
        }
        assert!(!is_streaming_response(
            "/plexspaces.actor.v1.ActorService/SendMessage"
        ));
    }

    // The list is the classified streaming methods of the protos, so a new streaming method
    // cannot ship uncounted. Health is the standard gRPC service, which the protos do not define.
    #[test]
    fn the_streaming_list_equals_the_classified_streaming_methods_of_the_protos() {
        use prost::Message as _;
        let set =
            prost_types::FileDescriptorSet::decode(plexspaces_proto::FILE_DESCRIPTOR_SET).unwrap();
        let mut from_protos = std::collections::BTreeSet::new();
        for file in &set.file {
            for service in &file.service {
                for method in &service.method {
                    let path = format!("/{}.{}/{}", file.package(), service.name(), method.name());
                    let (client, server) = (method.client_streaming(), method.server_streaming());
                    if (client || server) && policy_for(&path).is_some() {
                        from_protos.insert((path, client, server));
                    }
                }
            }
        }
        from_protos.insert(("/grpc.health.v1.Health/Watch".to_string(), false, true));
        let listed: std::collections::BTreeSet<_> = streaming_methods()
            .map(|method| (method.path.to_string(), method.client, method.server))
            .collect();
        assert_eq!(listed, from_protos);
    }

    /// The `rpc` names of `FirecrackerVmService`, read from its proto.
    fn firecracker_rpcs() -> Vec<&'static str> {
        let proto = include_str!("../../../proto/plexspaces/v1/firecracker/firecracker.proto");
        let body = proto
            .split("service FirecrackerVmService {")
            .nth(1)
            .expect("the service is defined in the proto");
        let body = body.split("\n}\n").next().unwrap();
        body.lines()
            .filter_map(|line| line.trim().strip_prefix("rpc "))
            .map(|rest| rest.split('(').next().unwrap().trim())
            .collect()
    }

    // The service is neither built nor registered, so no started node proves these rows; the proto
    // does: every method is denied to everyone and no row is left over from a removed method.
    #[test]
    fn every_firecracker_vm_service_method_is_denied_to_every_caller() {
        const SERVICE: &str = "plexspaces.firecracker.v1.FirecrackerVmService";
        let rpcs = firecracker_rpcs();
        assert!(rpcs.len() >= 9, "{rpcs:?}");
        for rpc in &rpcs {
            let policy = policy_for(&format!("/{SERVICE}/{rpc}"))
                .unwrap_or_else(|| panic!("{rpc} has no policy row"));
            assert_eq!(
                *policy,
                Policy {
                    user: UserAccess::SystemOnly,
                    roles: Arc::default(),
                    node: NodeAccess::None,
                    max_request_bytes: DEFAULT_MAX_REQUEST_BYTES
                },
                "{rpc}"
            );
        }
        let prefix = format!("/{SERVICE}/");
        assert_eq!(
            classified_paths()
                .filter(|p| p.starts_with(&prefix))
                .count(),
            rpcs.len()
        );
    }

    /// Whether the layer let the request through to the handler.
    fn reached_handler(reply: &Reply) -> bool {
        reply.grpc_status.is_none()
    }

    #[tokio::test]
    async fn each_caller_class_reaches_exactly_the_methods_it_is_meant_to() {
        let key = key();
        let app = app(&key, false);
        let member = bearer(&user_token_for(&key, "t1", false));
        let admin = bearer(&user_token_for(&key, "t1", true));
        let node = bearer(&node_token(&key));
        for (path, (member_ok, admin_ok, internal_ok, delegated_ok)) in &expected_access() {
            let by_member = call(&app, path, &[("authorization", &member)]).await;
            let by_admin = call(&app, path, &[("authorization", &admin)]).await;
            let by_internal = call(
                &app,
                path,
                &[
                    ("authorization", &node),
                    ("x-plexspaces-call-kind", "internal"),
                ],
            )
            .await;
            let by_delegated = call(
                &app,
                path,
                &[
                    ("authorization", &node),
                    ("x-plexspaces-call-kind", "delegated"),
                    ("x-tenant-id", "t1"),
                ],
            )
            .await;
            assert_eq!(reached_handler(&by_member), *member_ok, "member on {path}");
            assert_eq!(
                reached_handler(&by_admin),
                *admin_ok,
                "tenant admin on {path}"
            );
            assert_eq!(
                reached_handler(&by_internal),
                *internal_ok,
                "internal node call on {path}"
            );
            assert_eq!(
                reached_handler(&by_delegated),
                *delegated_ok,
                "delegated node call on {path}"
            );
        }
    }

    // Walks the table and recomputes what each row means from the `UserAccess` / `NodeAccess`
    // variants alone (not through `NodeAccess::permits`), so the layer's decision logic is
    // checked against an independent reading of the same rows.
    #[tokio::test]
    async fn the_layer_enforces_every_policy_entry_for_every_caller_class() {
        let key = key();
        let app = app(&key, false);
        let member = bearer(&user_token_for(&key, "t1", false));
        let admin = bearer(&user_token_for(&key, "t1", true));
        let node = bearer(&node_token(&key));
        for path in classified_paths() {
            let policy = policy_for(path).unwrap();
            let user_ok = |is_admin: bool| match policy.user {
                UserAccess::Public | UserAccess::Member => true,
                UserAccess::TenantAdmin => is_admin,
                UserAccess::SystemOnly => false,
            };
            let node_ok = |kind: &str| match (policy.node, kind) {
                (NodeAccess::Internal, "internal") | (NodeAccess::Delegated, "delegated") => true,
                (NodeAccess::InternalOrDelegated, "internal" | "delegated") => true,
                _ => false,
            };
            let by_member = call(&app, path, &[("authorization", &member)]).await;
            let by_admin = call(&app, path, &[("authorization", &admin)]).await;
            assert_eq!(
                reached_handler(&by_member),
                user_ok(false),
                "member on {path}"
            );
            assert_eq!(
                reached_handler(&by_admin),
                user_ok(true),
                "tenant admin on {path}"
            );
            if policy.user == UserAccess::Public {
                continue;
            }
            for (kind, extra) in [
                ("internal", None),
                ("delegated", Some(("x-tenant-id", "t1"))),
            ] {
                let mut headers = vec![
                    ("authorization", node.as_str()),
                    ("x-plexspaces-call-kind", kind),
                ];
                headers.extend(extra);
                let reply = call(&app, path, &headers).await;
                assert_eq!(
                    reached_handler(&reply),
                    node_ok(kind),
                    "{kind} node call on {path}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_tenant_caller_cannot_reach_the_peer_halves_of_link_and_unlink() {
        let key = key();
        let app = app(&key, false);
        let member = bearer(&user_token_for(&key, "t1", false));
        let admin = bearer(&user_token_for(&key, "t1", true));
        for path in [
            "/plexspaces.actor.v1.ActorService/PeerLinkActor",
            "/plexspaces.actor.v1.ActorService/PeerUnlinkActor",
        ] {
            for token in [&member, &admin] {
                let reply = call(&app, path, &[("authorization", token)]).await;
                assert_eq!(reply.grpc_status, code(Code::PermissionDenied), "{path}");
            }
        }
    }

    #[test]
    fn a_service_without_any_policy_is_reported() {
        assert!(AccessPolicies::default().ensure_services_classified(&["plexspaces.actor.v1.ActorService"]).is_ok());
        assert_eq!(
            AccessPolicies::default().ensure_services_classified(&["plexspaces.new.v1.NewService"]).unwrap_err(),
            vec!["plexspaces.new.v1.NewService".to_string()]
        );
    }

    // ----- Stream lifetime ------------------------------------------------------------------

    /// A handler that opens a server stream which never produces anything.
    async fn endless_stream() -> Response {
        Response::builder()
            .header("content-type", "application/grpc")
            .body(Body::from_stream(futures::stream::pending::<
                Result<axum::body::Bytes, std::io::Error>,
            >()))
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_ends_when_the_token_that_opened_it_expires() {
        use http_body_util::BodyExt;
        let key = key();
        let now = chrono::Utc::now().timestamp();
        let token = sign_jwt_with_keypair(
            &key,
            &JwtClaims {
                sub: "user-1".into(),
                exp: now + 600,
                iat: now,
                iss: "plexspaces".into(),
                aud: vec![],
                tenant_id: "tenant-a".into(),
                roles: vec![],
                groups: vec![],
                is_admin: false,
                ..Default::default()
            },
        )
        .unwrap();
        let app = guard_grpc_routes(
            Router::new().fallback(endless_stream),
            GrpcAuthState {
                policies: AccessPolicies::default(),
                auth_disabled: false,
                jwt_key_pair: Some(key.clone()),
                token_repo: None,
                clock: Arc::new(plexspaces_common::ManualClock::at(now * 1000)),
            },
        );
        let request = HttpRequest::post("/plexspaces.actor.v1.ActorService/StreamMessages")
            .header("content-type", "application/grpc")
            .header("authorization", bearer(&token))
            .body(Body::empty())
            .unwrap();

        let opened = tokio::time::Instant::now();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let last = body.frame().await.unwrap().unwrap();

        assert_eq!(last.into_trailers().unwrap()["grpc-status"], "16");
        assert_eq!(opened.elapsed(), std::time::Duration::from_secs(600));
        assert!(body.frame().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_public_call_and_a_node_stream_are_bounded_only_by_their_own_credentials() {
        use http_body_util::BodyExt;
        let key = key();
        let app = guard_grpc_routes(
            Router::new().fallback(endless_stream),
            GrpcAuthState {
                policies: AccessPolicies::default(),
                auth_disabled: false,
                jwt_key_pair: Some(key.clone()),
                token_repo: None,
                clock: Arc::new(plexspaces_common::SystemClock),
            },
        );
        // Liveness is public: no token, so no expiry to enforce; its body is the handler's own.
        let request = HttpRequest::post("/grpc.health.v1.Health/Check")
            .header("content-type", "application/grpc")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let mut body = response.into_body();
        let pending =
            tokio::time::timeout(std::time::Duration::from_secs(3600), body.frame()).await;
        let _elapsed: tokio::time::error::Elapsed =
            pending.expect_err("the public stream is still open an hour later");

        // A unary response is left as the handler produced it: the wrapper is for streams.
        let request = HttpRequest::post(PING)
            .header("content-type", "application/grpc")
            .header("authorization", bearer(&node_token(&key)))
            .header(NODE_CALL_KIND_HEADER, "internal")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let mut body = response.into_body();
        let pending =
            tokio::time::timeout(std::time::Duration::from_secs(3600), body.frame()).await;
        let _elapsed: tokio::time::error::Elapsed =
            pending.expect_err("a unary response is not cut off at the credential's expiry");
    }

    #[tokio::test]
    async fn a_credential_that_is_already_expired_is_refused_even_for_a_unary_call() {
        let key = key();
        let token = user_token_for(&key, "tenant-a", false);
        // The token is valid for jsonwebtoken (system clock); the layer's own clock is later.
        let later = chrono::Utc::now().timestamp() + 3600;
        let app = guard_grpc_routes(
            Router::new().fallback(echo),
            GrpcAuthState {
                policies: AccessPolicies::default(),
                auth_disabled: false,
                jwt_key_pair: Some(key.clone()),
                token_repo: None,
                clock: Arc::new(plexspaces_common::ManualClock::at(later * 1000)),
            },
        );

        let reply = call(&app, SEND, &[("authorization", &bearer(&token))]).await;

        assert_eq!(reply.grpc_status, code(Code::Unauthenticated));
    }

    #[tokio::test]
    async fn an_internal_node_call_is_held_to_the_same_namespace_rules() {
        let key = key();
        let app = app(&key, false);
        let node = bearer(&node_token(&key));
        for bad in ["a/b", "has space", ".."] {
            let reply = call(
                &app,
                PING,
                &[
                    ("authorization", &node),
                    ("x-plexspaces-call-kind", "internal"),
                    ("x-namespace", bad),
                ],
            )
            .await;
            assert_eq!(reply.grpc_status, code(Code::InvalidArgument), "{bad:?}");
        }
        let ok = call(
            &app,
            PING,
            &[
                ("authorization", &node),
                ("x-plexspaces-call-kind", "internal"),
                ("x-namespace", "ns-1"),
            ],
        )
        .await;
        assert_eq!(ok.grpc_status, None);
    }

    #[tokio::test]
    async fn a_delegated_call_needs_a_well_formed_single_user_id() {
        let key = key();
        let app = app(&key, false);
        let node = bearer(&node_token(&key));
        let delegated = |user: &str| {
            let user = user.to_string();
            let app = app.clone();
            let node = node.clone();
            async move {
                call(
                    &app,
                    SEND,
                    &[
                        ("authorization", &node),
                        ("x-plexspaces-call-kind", "delegated"),
                        ("x-tenant-id", "t1"),
                        ("x-user-id", &user),
                    ],
                )
                .await
            }
        };
        assert_eq!(delegated("user-1").await.grpc_status, None);
        assert_eq!(
            delegated("with space").await.grpc_status,
            code(Code::InvalidArgument)
        );
        assert_eq!(
            delegated(&"u".repeat(MAX_USER_ID_BYTES + 1))
                .await
                .grpc_status,
            code(Code::InvalidArgument)
        );
    }

    // ----- API token revocation -------------------------------------------------------------

    fn app_with_revocation(
        key: &Arc<JwtKeyPair>,
        token_repo: Option<Arc<dyn ApiTokenRepository>>,
    ) -> Router {
        guard_grpc_routes(
            Router::new().fallback(echo),
            GrpcAuthState {
                policies: AccessPolicies::default(),
                auth_disabled: false,
                jwt_key_pair: Some(key.clone()),
                token_repo,
                clock: Arc::new(plexspaces_common::SystemClock),
            },
        )
    }

    fn api_token(key: &JwtKeyPair) -> String {
        bearer(&crate::http_gateway::test_support::signed_api_token(
            key, "t1", false,
        ))
    }

    #[tokio::test]
    async fn an_api_token_is_checked_against_the_revocation_list() {
        use crate::http_gateway::test_support::FixedRevocation;
        let key = key();
        let token = api_token(&key);
        let call_with = |repo: Option<Result<bool, &'static str>>| {
            let app = app_with_revocation(
                &key,
                repo.map(|r| Arc::new(FixedRevocation(r)) as Arc<dyn ApiTokenRepository>),
            );
            let token = token.clone();
            async move { call(&app, SEND, &[("authorization", &token)]).await }
        };
        assert_eq!(call_with(Some(Ok(false))).await.grpc_status, None);
        assert_eq!(
            call_with(Some(Ok(true))).await.grpc_status,
            code(Code::Unauthenticated)
        );
    }

    #[tokio::test]
    async fn an_api_token_fails_closed_when_revocation_cannot_be_checked() {
        use crate::http_gateway::test_support::FixedRevocation;
        let key = key();
        let token = api_token(&key);
        // The revocation database errors.
        let broken = app_with_revocation(&key, Some(Arc::new(FixedRevocation(Err("db down")))));
        assert_eq!(
            call(&broken, SEND, &[("authorization", &token)])
                .await
                .grpc_status,
            code(Code::Unavailable)
        );
        // The node started without a revocation list (user database unreachable at startup).
        let none = app_with_revocation(&key, None);
        assert_eq!(
            call(&none, SEND, &[("authorization", &token)])
                .await
                .grpc_status,
            code(Code::Unavailable)
        );
        // Session tokens carry no jti, so they do not depend on the list.
        let session = bearer(&user_token_for(&key, "t1", false));
        assert_eq!(
            call(&none, SEND, &[("authorization", &session)])
                .await
                .grpc_status,
            None
        );
    }

    // ----- proofs of authentication ---------------------------------------------------------

    #[tokio::test]
    async fn a_user_request_never_carries_a_node_call_proof_whatever_headers_it_forges() {
        let key = key();
        let app = app(&key, false);
        let reply = call(
            &app,
            SEND,
            &[
                ("authorization", &bearer(&user_token_for(&key, "t1", false))),
                ("x-node-caller", "node:evil"),
                ("x-plexspaces-call-kind", "internal"),
                ("x-admin", "true"),
            ],
        )
        .await;
        assert_eq!(reply.grpc_status, None);
        assert!(!reply.seen.contains_key(PROOF));
        let ctx = ctx_of(&reply).await;
        assert!(!ctx.is_system_admin() && !ctx.is_admin());
    }

    #[tokio::test]
    async fn a_proof_planted_before_the_layer_is_dropped() {
        let key = key();
        // An outer layer standing in for anything that could put a proof into the extensions.
        let planted = app(&key, false).layer(axum::middleware::from_fn(
            |mut req: Request, next: Next| async move {
                req.extensions_mut().insert(AuthenticatedNodeCall::new(
                    "node:evil",
                    NodeCallKind::Internal,
                ));
                next.run(req).await
            },
        ));
        let reply = call(
            &planted,
            SEND,
            &[("authorization", &bearer(&user_token_for(&key, "t1", false)))],
        )
        .await;
        assert_eq!(reply.grpc_status, None);
        assert!(!reply.seen.contains_key(PROOF));
        assert!(!ctx_of(&reply).await.is_system_admin());
    }

    #[tokio::test]
    async fn every_processed_request_carries_the_marker_of_what_the_layer_did() {
        let key = key();
        let authenticating = app(&key, false);
        let user = bearer(&user_token_for(&key, "t1", false));
        let node = bearer(&node_token(&key));
        let kinds = |kind| {
            [
                ("authorization", node.as_str()),
                ("x-plexspaces-call-kind", kind),
                ("x-tenant-id", "t1"),
            ]
        };

        let replies = [
            call(&authenticating, SEND, &[("authorization", &user)]).await,
            call(&authenticating, SEND, &kinds("delegated")).await,
            call(&authenticating, PING, &kinds("internal")).await,
        ];
        for reply in &replies {
            assert_eq!(reply.grpc_status, None);
            assert_eq!(reply.seen[MARKER], "true");
        }

        // A method that needs no credentials is processed by the layer too.
        let public = call(&authenticating, "/grpc.health.v1.Health/Check", &[]).await;
        assert_eq!(public.grpc_status, None);
        assert_eq!(public.seen[MARKER], "true");

        let off = call(&app(&key, true), SEND, &[("x-tenant-id", "t9")]).await;
        assert_eq!(off.grpc_status, None);
        assert_eq!(off.seen[MARKER], "false");

        // A rejected request never reaches a handler, so it never carries a marker.
        let rejected = call(&authenticating, SEND, &[]).await;
        assert_eq!(rejected.grpc_status, code(Code::Unauthenticated));
        assert!(!rejected.seen.contains_key(MARKER));
    }

    #[tokio::test]
    async fn a_marker_planted_before_the_layer_is_replaced() {
        let key = key();
        let planted = |auth_disabled| {
            app(&key, auth_disabled).layer(axum::middleware::from_fn(
                move |mut req: Request, next: Next| async move {
                    // The opposite of what the layer will do.
                    req.extensions_mut()
                        .insert(AuthLayerApplied::new(auth_disabled));
                    next.run(req).await
                },
            ))
        };
        let token = bearer(&user_token_for(&key, "t1", false));
        let on = call(&planted(false), SEND, &[("authorization", &token)]).await;
        assert_eq!(on.seen[MARKER], "true");
        // A planted `true` on a node without authentication is replaced by the layer's `false`
        // (and a planted `false` above by `true`).
        let off = call(&planted(true), SEND, &[("x-tenant-id", "t9")]).await;
        assert_eq!(off.seen[MARKER], "false");
    }

    #[tokio::test]
    async fn a_delegated_node_call_carries_a_delegated_proof_that_is_not_the_system_scope() {
        let key = key();
        let app = app(&key, false);
        let reply = call(
            &app,
            SEND,
            &[
                ("authorization", &bearer(&node_token(&key))),
                ("x-plexspaces-call-kind", "delegated"),
                ("x-tenant-id", "t1"),
            ],
        )
        .await;
        assert_eq!(reply.seen[PROOF], "node:n1/delegated");
        assert!(!ctx_of(&reply).await.is_system_admin());
    }

    // ----- node calls -----------------------------------------------------------------------

    #[tokio::test]
    async fn an_internal_node_call_runs_in_the_system_scope_without_forged_tenant() {
        let key = key();
        let app = app(&key, false);
        let reply = call(
            &app,
            PING,
            &[
                ("authorization", &bearer(&node_token(&key))),
                ("x-plexspaces-call-kind", "internal"),
                ("x-tenant-id", "victim"),
                ("x-namespace", "ns"),
            ],
        )
        .await;
        assert_eq!(reply.grpc_status, None);
        assert!(!reply.seen.contains_key("x-tenant-id"));
        assert_eq!(reply.seen["x-node-caller"], "node:n1");
        assert_eq!(reply.seen[PROOF], "node:n1/internal");
        assert!(ctx_of(&reply).await.is_system_admin());
    }

    #[tokio::test]
    async fn a_node_token_is_refused_outside_the_methods_of_its_call_kind() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&node_token(&key));
        let internal_on_delegable = call(
            &app,
            SEND,
            &[
                ("authorization", &token),
                ("x-plexspaces-call-kind", "internal"),
            ],
        )
        .await;
        let delegated_on_internal = call(
            &app,
            PING,
            &[
                ("authorization", &token),
                ("x-plexspaces-call-kind", "delegated"),
                ("x-tenant-id", "t1"),
            ],
        )
        .await;
        let control_plane = call(
            &app,
            CONNECT,
            &[
                ("authorization", &token),
                ("x-plexspaces-call-kind", "internal"),
            ],
        )
        .await;
        let unlisted = call(
            &app,
            "/plexspaces.security.v1.UserService/Nope",
            &[
                ("authorization", &token),
                ("x-plexspaces-call-kind", "internal"),
            ],
        )
        .await;
        for reply in [
            internal_on_delegable,
            delegated_on_internal,
            control_plane,
            unlisted,
        ] {
            assert_eq!(reply.grpc_status, code(Code::PermissionDenied));
        }
    }

    #[tokio::test]
    async fn a_node_call_must_state_a_valid_single_call_kind() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&node_token(&key));
        let missing = call(&app, PING, &[("authorization", &token)]).await;
        let unknown = call(
            &app,
            PING,
            &[
                ("authorization", &token),
                ("x-plexspaces-call-kind", "system"),
            ],
        )
        .await;
        for reply in [missing, unknown] {
            assert_eq!(reply.grpc_status, code(Code::InvalidArgument));
        }
    }

    #[tokio::test]
    async fn a_delegated_call_keeps_its_tenant_and_namespace() {
        let key = key();
        let app = app(&key, false);
        let reply = call(
            &app,
            SEND,
            &[
                ("authorization", &bearer(&node_token(&key))),
                ("x-plexspaces-call-kind", "delegated"),
                ("x-tenant-id", "tenant-a"),
                ("x-namespace", "ns-1"),
                ("x-user-id", "u1"),
                ("x-user-roles", "admin"),
            ],
        )
        .await;
        assert_eq!(reply.grpc_status, None);
        assert_eq!(reply.seen[PROOF], "node:n1/delegated");
        let ctx = ctx_of(&reply).await;
        assert_eq!((ctx.tenant_id(), ctx.namespace()), ("tenant-a", "ns-1"));
        assert_eq!(ctx.user_id(), Some("u1"));
        assert!(!reply.seen.contains_key("x-user-roles"));
    }

    #[tokio::test]
    async fn a_replayed_node_token_never_yields_admin_whatever_the_headers_claim() {
        let key = key();
        let app = app(&key, false);
        let reply = call(
            &app,
            SEND,
            &[
                ("authorization", &bearer(&node_token(&key))),
                ("x-plexspaces-call-kind", "delegated"),
                ("x-tenant-id", "victim"),
                ("x-admin", "true"),
            ],
        )
        .await;
        let ctx = ctx_of(&reply).await;
        assert_eq!(ctx.tenant_id(), "victim");
        assert!(!ctx.is_admin() && !ctx.is_system_admin());
        assert!(!reply.seen.contains_key("x-admin"));
    }

    #[tokio::test]
    async fn delegated_calls_need_exactly_one_valid_tenant() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&node_token(&key));
        let base = [
            ("authorization", token.as_str()),
            ("x-plexspaces-call-kind", "delegated"),
        ];
        let none = call(&app, SEND, &base).await;
        let empty = call(&app, SEND, &[base[0], base[1], ("x-tenant-id", "")]).await;
        let two = call(
            &app,
            SEND,
            &[base[0], base[1], ("x-tenant-id", "a"), ("x-tenant-id", "b")],
        )
        .await;
        let reserved = call(
            &app,
            SEND,
            &[base[0], base[1], ("x-tenant-id", "plexspaces-node")],
        )
        .await;
        let bad_chars = call(&app, SEND, &[base[0], base[1], ("x-tenant-id", "a b")]).await;
        let long = "t".repeat(129);
        let too_long = call(&app, SEND, &[base[0], base[1], ("x-tenant-id", &long)]).await;
        let bad_namespace = call(
            &app,
            SEND,
            &[
                base[0],
                base[1],
                ("x-tenant-id", "t1"),
                ("x-namespace", "a/b"),
            ],
        )
        .await;
        for reply in [
            none,
            empty,
            two,
            reserved,
            bad_chars,
            too_long,
            bad_namespace,
        ] {
            assert_eq!(reply.grpc_status, code(Code::InvalidArgument));
        }
    }

    #[tokio::test]
    async fn user_tokens_and_namespaces_are_validated_too() {
        let key = key();
        let app = app(&key, false);
        for tenant in ["default", "plexspaces-node", "__other__", "has space"] {
            let token = bearer(&user_token_for(&key, tenant, false));
            let reply = call(&app, SEND, &[("authorization", &token)]).await;
            assert_eq!(
                reply.grpc_status,
                code(Code::InvalidArgument),
                "tenant {tenant}"
            );
        }
        let token = bearer(&user_token_for(&key, "t1", false));
        let reply = call(
            &app,
            SEND,
            &[("authorization", &token), ("x-namespace", "bad/ns")],
        )
        .await;
        assert_eq!(reply.grpc_status, code(Code::InvalidArgument));
        let ok = call(
            &app,
            SEND,
            &[("authorization", &token), ("x-namespace", "good.ns")],
        )
        .await;
        assert_eq!(ok.grpc_status, None);
    }

    // ----- namespace authorization (tier 1) ---------------------------------------------------

    /// A user caller of the matrix: its grant, its admin flag, and (explicit expectations, not
    /// derived from the rule under test) whether it reaches namespace `a` and namespace `zzz`.
    const USERS: [(&str, &[&str], bool, bool, bool); 4] = [
        ("restricted", &["a"], false, true, false),
        ("wildcard", &["*"], false, true, true),
        ("tenant admin", &[], true, true, true),
        ("no claim", &[], false, false, false),
    ];

    #[tokio::test]
    async fn matrix_a_header_namespace_outside_the_grant_is_permission_denied() {
        let key = key();
        let app = app(&key, false);
        for (name, grant, admin, reaches_a, reaches_zzz) in USERS {
            let token = bearer(&user_token_holding(&key, "t1", admin, grant));
            for (ns, reaches) in [("a", reaches_a), ("zzz", reaches_zzz)] {
                let reply = call(
                    &app,
                    SEND,
                    &[("authorization", &token), ("x-namespace", ns)],
                )
                .await;
                let expected = if reaches {
                    None
                } else {
                    code(Code::PermissionDenied)
                };
                assert_eq!(reply.grpc_status, expected, "{name} {ns}");
            }
            // No namespace named: the layer cannot refuse; services and the context decide.
            let absent = call(&app, SEND, &[("authorization", &token)]).await;
            assert_eq!(absent.grpc_status, None, "{name} absent");
            let empty = call(
                &app,
                SEND,
                &[("authorization", &token), ("x-namespace", "")],
            )
            .await;
            assert_eq!(empty.grpc_status, None, "{name} empty");
        }
    }

    #[tokio::test]
    async fn the_denial_never_lists_the_grant_and_is_the_same_for_every_name() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&user_token_holding(&key, "t1", false, &["secret-ns"]));
        let first = call(
            &app,
            SEND,
            &[("authorization", &token), ("x-namespace", "missing")],
        )
        .await;
        let second = call(
            &app,
            SEND,
            &[("authorization", &token), ("x-namespace", "existing")],
        )
        .await;
        assert_eq!(first.grpc_status, code(Code::PermissionDenied));
        assert_eq!(
            first.grpc_message, second.grpc_message,
            "no existence oracle"
        );
        assert!(
            !first.grpc_message.contains("secret-ns"),
            "{}",
            first.grpc_message
        );
    }

    #[tokio::test]
    async fn a_second_namespace_header_is_invalid_not_a_way_around_the_check() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&user_token_holding(&key, "t1", false, &["a"]));
        let reply = call(
            &app,
            SEND,
            &[
                ("authorization", &token),
                ("x-namespace", "a"),
                ("x-namespace", "zzz"),
            ],
        )
        .await;
        assert_eq!(reply.grpc_status, code(Code::InvalidArgument));
    }

    #[tokio::test]
    async fn the_stamped_grant_replaces_a_forged_one_and_reaches_the_context() {
        let key = key();
        let app = app(&key, false);
        let forged = ("x-allowed-namespaces", "*");
        for (name, grant, admin, reaches_a, _) in USERS {
            let token = bearer(&user_token_holding(&key, "t1", admin, grant));
            let reply = call(&app, SEND, &[("authorization", &token), forged]).await;
            let expected = match name {
                "restricted" => Some("a"),
                "wildcard" | "tenant admin" => Some("*"),
                _ => None,
            };
            assert_eq!(
                reply.seen.get("x-allowed-namespaces").map(String::as_str),
                expected,
                "{name}"
            );
            // The handler's context decides with exactly what the layer stamped.
            let ctx = ctx_of(&reply).await;
            assert_eq!(ctx.authorize_namespace("a").is_ok(), reaches_a, "{name}");
            // The empty namespace: an admin and a wildcard holder reach it, the others do not.
            let reaches_empty = matches!(name, "wildcard" | "tenant admin");
            assert_eq!(
                ctx.authorize_namespace("").is_ok(),
                reaches_empty,
                "{name} empty"
            );
        }
    }

    #[tokio::test]
    async fn the_client_namespace_label_cannot_bypass_the_grant() {
        let key = key();
        let app = app(&key, false);
        let labels = HashMap::from([("namespace".to_string(), "zzz".to_string())]);
        for (name, grant, admin, _, reaches_zzz) in USERS {
            let token = bearer(&user_token_holding(&key, "t1", admin, grant));
            let reply = call(&app, SEND, &[("authorization", &token)]).await;
            assert_eq!(
                reply.grpc_status, None,
                "{name}: the layer sees no namespace"
            );
            let built = try_ctx_of(&reply, &labels).await;
            if reaches_zzz {
                assert!(built.is_ok(), "{name}");
            } else {
                assert!(
                    matches!(
                        built,
                        Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
                    ),
                    "{name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_delegated_node_call_is_stamped_with_the_wildcard_after_forgeries_are_dropped() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&node_token(&key));
        let reply = call(
            &app,
            SEND,
            &[
                ("authorization", &token),
                ("x-plexspaces-call-kind", "delegated"),
                ("x-tenant-id", "t1"),
                ("x-namespace", "any-ns"),
                ("x-allowed-namespaces", "a"),
                ("x-admin", "true"),
            ],
        )
        .await;
        assert_eq!(reply.grpc_status, None);
        assert_eq!(reply.seen["x-allowed-namespaces"], "*");
        assert!(!reply.seen.contains_key("x-admin"));
        let ctx = ctx_of(&reply).await;
        assert!(ctx.authorize_namespace("any-ns").is_ok());
        assert!(!ctx.is_admin());
    }

    #[tokio::test]
    async fn an_internal_node_call_is_the_system_scope_without_a_stamped_grant() {
        let key = key();
        let app = app(&key, false);
        let token = bearer(&node_token(&key));
        let reply = call(
            &app,
            PING,
            &[
                ("authorization", &token),
                ("x-plexspaces-call-kind", "internal"),
                ("x-namespace", "any-ns"),
                ("x-allowed-namespaces", "a"),
            ],
        )
        .await;
        assert_eq!(reply.grpc_status, None);
        assert!(!reply.seen.contains_key("x-allowed-namespaces"));
        let ctx = ctx_of(&reply).await;
        assert!(ctx.is_system_admin());
        assert!(ctx.authorize_namespace("any-ns").is_ok());
    }

    #[tokio::test]
    async fn a_public_call_strips_a_forged_grant() {
        let app = app(&key(), false);
        let reply = call(
            &app,
            "/grpc.health.v1.Health/Check",
            &[("x-allowed-namespaces", "*"), ("x-tenant-id", "victim")],
        )
        .await;
        assert_eq!(reply.grpc_status, None);
        assert!(!reply.seen.contains_key("x-allowed-namespaces"));
        assert!(!reply.seen.contains_key("x-tenant-id"));
    }

    fn policy_with(user: UserAccess, roles: &[&str]) -> Policy {
        Policy {
            user,
            roles: roles.iter().map(|r| r.to_string()).collect(),
            node: NodeAccess::None,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
        }
    }

    fn claims_holding(roles: &[&str], is_admin: bool) -> JwtClaims {
        JwtClaims {
            roles: roles.iter().map(|r| r.to_string()).collect(),
            is_admin,
            ..Default::default()
        }
    }

    #[test]
    fn a_method_that_names_roles_admits_only_callers_holding_one() {
        let policy = policy_with(UserAccess::Member, &["operator", "auditor"]);
        assert!(check_user_class(&policy, &claims_holding(&["auditor"], false)).is_ok());
        assert!(check_user_class(&policy, &claims_holding(&["viewer"], false)).is_err());
        assert!(check_user_class(&policy, &claims_holding(&[], false)).is_err());
    }

    #[test]
    fn roles_narrow_the_user_class_and_never_widen_it() {
        let policy = policy_with(UserAccess::TenantAdmin, &["operator"]);
        assert!(check_user_class(&policy, &claims_holding(&["operator"], false)).is_err());
        assert!(check_user_class(&policy, &claims_holding(&[], true)).is_err());
        assert!(check_user_class(&policy, &claims_holding(&["operator"], true)).is_ok());
    }

    #[test]
    fn a_method_without_roles_is_decided_by_its_user_class_alone() {
        let member = policy_with(UserAccess::Member, &[]);
        assert!(check_user_class(&member, &claims_holding(&[], false)).is_ok());
        let system = policy_with(UserAccess::SystemOnly, &[]);
        assert!(check_user_class(&system, &claims_holding(&["operator"], true)).is_err());
    }

    #[test]
    fn an_embedder_service_cannot_take_over_a_built_in_method() {
        let error = AccessPolicies::default()
            .with_embedder_services(&[], &["plexspaces.actor.v1.ActorService"])
            .unwrap_err();
        assert!(error.contains("already classified"), "{error}");
    }

    #[test]
    fn a_service_missing_from_the_descriptors_is_refused() {
        let error = AccessPolicies::default()
            .with_embedder_services(&[], &["no.such.v1.Service"])
            .unwrap_err();
        assert!(error.contains("is not in the descriptor sets"), "{error}");
    }

    #[test]
    fn an_unregistered_service_has_no_policy_until_its_methods_are_declared() {
        let policies = AccessPolicies::default();
        assert!(policies.lookup("/test.embedder.v1.Operations/Restart").is_none());
        assert!(policies
            .ensure_services_classified(&["test.embedder.v1.Operations"])
            .is_err());
    }
}
