// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Guard tests for namespace authorization: every gRPC method of the policy table
//! (`grpc_auth::classified_paths`) declares where its namespace comes from, and the declaration
//! is checked against the source and against the proto schema.
//!
//! The auth layer authorizes only the namespace of the `x-namespace` header. A namespace taken
//! from a body field, an embedded `ActorId` or an `application_id` is the service's to
//! authorize, and a new method that forgets it is a cross-namespace bypass. This table makes the
//! omission a failing test.
//!
//! ## Decisions (rejected alternatives: docs/security.md, "Rejected alternatives behind the code comments")
//! - **Mechanical table, no runtime registry.** The tests read the SOURCE FILES: an
//!   [`NsSource::Authorized`] row's function must call a shared rule (`SHARED_FUNCTIONS`,
//!   `SHARED_METHODS`) or a chokepoint (`CHOKEPOINTS`) and use the result.
//! - **Parse with `syn`, do not match text.** "Used" means the call is the operand of `?`,
//!   bound to a name that is read, returned or matched.
//! - **A smoke check, not a proof.** It matches the NAME and call form of a rule; the service
//!   tests (caller x own/other/empty) prove the behaviour. A bare name matching two items fails.
//! - **Every mounted method has a row**, compared with the policy table and the proto descriptor.
//! - **A stub is checked**: its handler may only return `Status::unimplemented`.
//! - **A chokepoint is checked once**, its callers by name (`caller_context`, `scoped`,
//!   `point_ctx`).
//! - **The schema checks the declaration**: an `Exempt` or `None` row's request message may hold
//!   no scope-like field unless listed in `SCOPE_FIELD_EXEMPTIONS` with a reason.
//! - **`None` rows are pinned**: their handler does NOT authorize, so a fix has to change the row.

use std::collections::{BTreeMap, BTreeSet};

use crate::grpc_auth::classified_paths;

/// Where a method gets the namespace it acts in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NsSource {
    /// The named function of the named file (relative to `crates/`) authorizes it, directly with
    /// a shared rule or through a service chokepoint.
    Authorized(&'static str, &'static str),
    /// A list or aggregate that keeps only the rows of namespaces the caller may see
    /// (`can_see_namespace`, `listable_namespaces`, `MetricsVisibility`) inside helpers below the
    /// handler. The guard does not follow calls that deep, so the filters of these rows are
    /// covered by the service tests (caller x own/other/empty), not here; the set of such rows
    /// is pinned in `ROW_FILTERED`.
    RowFilter,
    /// The handler does not authorize a namespace it uses; pinned in `UNAUTHORIZED`.
    None,
    /// No namespace dimension (node-wide or system-only); the reason.
    Exempt(&'static str),
    /// An unimplemented method: the file (relative to `crates/`) whose handler of the same name
    /// returns `Status::unimplemented` and does nothing else (checked by the tests).
    Stub(&'static str),
}

use NsSource::{Authorized as A, Exempt as E, Stub};

/// The shared namespace rules called as free functions
/// (`plexspaces_actor::namespace_authorization` and the blob server's `authorized_blob_context`).
const SHARED_FUNCTIONS: [&str; 9] = [
    "authorize",
    "authorize_context",
    "authorize_embedded",
    "authorize_if_canonical",
    "derive",
    "authorized_request_context",
    "authorized_context_from_metadata",
    "listable_namespaces",
    "authorized_blob_context",
];

/// The shared namespace rules called as methods of `RequestContext`.
const SHARED_METHODS: [&str; 3] = [
    "authorize_namespace",
    "derive_in_namespace",
    "can_see_namespace",
];

/// A service's one fallible helper that builds an authorized context.
struct Chokepoint {
    /// Handlers under this path prefix (relative to `crates/`) may call it.
    handlers: &'static str,
    /// The name of the call a handler contains.
    call: &'static str,
    /// The file that defines it and the function name; the body must contain a shared rule.
    file: &'static str,
    function: &'static str,
}

const CHOKEPOINTS: [Chokepoint; 13] = [
    Chokepoint {
        handlers: "blob/src/server/grpc.rs",
        call: "extract_context",
        file: "blob/src/server/grpc.rs",
        function: "extract_context",
    },
    Chokepoint {
        handlers: "blob/src/server/",
        call: "authorized_blob_context",
        file: "blob/src/server/context.rs",
        function: "authorized_blob_context",
    },
    Chokepoint {
        handlers: "services/src/actor_service/",
        call: "caller_context",
        file: "services/src/actor_service/service.rs",
        function: "caller_context",
    },
    Chokepoint {
        handlers: "services/src/tuple_service.rs",
        call: "scoped_space",
        file: "services/src/tuple_service.rs",
        function: "scoped_space",
    },
    Chokepoint {
        handlers: "services/src/keyvalue_service.rs",
        call: "scoped",
        file: "services/src/keyvalue_service.rs",
        function: "scoped",
    },
    Chokepoint {
        handlers: "services/src/pool_service.rs",
        call: "scoped",
        file: "services/src/pool_service.rs",
        function: "scoped",
    },
    Chokepoint {
        handlers: "services/src/task_service.rs",
        call: "scoped",
        file: "services/src/task_service.rs",
        function: "scoped",
    },
    Chokepoint {
        handlers: "services/src/process_group_service/grpc.rs",
        call: "extract_context",
        file: "services/src/process_group_service/grpc.rs",
        function: "extract_context",
    },
    Chokepoint {
        handlers: "services/src/object_registry_service.rs",
        call: "point_context",
        file: "services/src/object_registry_service.rs",
        function: "point_in",
    },
    Chokepoint {
        handlers: "services/src/actor_service/",
        call: "spawn_context",
        file: "services/src/actor_service/service.rs",
        function: "spawn_context",
    },
    Chokepoint {
        handlers: "services/src/object_registry_service.rs",
        call: "list_scope",
        file: "services/src/object_registry_service.rs",
        function: "list_scope",
    },
    Chokepoint {
        handlers: "scheduler/src/service.rs",
        call: "caller_context",
        file: "scheduler/src/service.rs",
        function: "caller_context",
    },
    Chokepoint {
        handlers: "services/src/dashboard_service/",
        call: "point_ctx",
        file: "services/src/dashboard_service/scope.rs",
        function: "point_ctx",
    },
];

type Rows = &'static [(&'static str, NsSource)];

const ROW_FILTER: NsSource = NsSource::RowFilter;
const SYSTEM_ONLY: NsSource = E("system-only: no tenant caller, node-wide operation");
const HEALTH_ROW: NsSource = E("node health, no tenant data");
const LINK_ROW: NsSource = E("a link belongs to no namespace; tenant visibility is `visible_to`");
const TENANT_DATA: NsSource =
    E("tenant-scoped accounts and tokens; granted namespaces are data, not scope");
const UNMOUNTED: NsSource =
    E("service is neither built nor mounted (see `firecracker_is_not_constructed`)");

const ACTOR_LIFECYCLE: &str = "services/src/actor_service/lifecycle.rs";
const ACTOR_MESSAGING: &str = "services/src/actor_service/messaging.rs";
const ACTOR_LINKS: &str = "services/src/actor_service/links.rs";
const ACTOR_STATES: &str = "services/src/actor_service/actor_states.rs";
const ACTOR_SHARDS: &str = "services/src/actor_service/shard_group_rpc.rs";
const TUPLES: &str = "services/src/tuple_service.rs";
const KEYVALUE: &str = "services/src/keyvalue_service.rs";
const POOLS: &str = "services/src/pool_service.rs";
const TASKS: &str = "services/src/task_service.rs";
const SCHEDULER: &str = "scheduler/src/service.rs";
const GROUPS: &str = "services/src/process_group_service/grpc.rs";
const REGISTRY: &str = "services/src/object_registry_service.rs";
const DASHBOARD_KV: &str = "services/src/dashboard_service/key_value_tuples.rs";

const ACTOR_GRPC: &str = "services/src/actor_service/grpc.rs";
const BLOB_GRPC: &str = "blob/src/server/grpc.rs";

const HEALTH: Rows = &[("Check", HEALTH_ROW), ("Watch", HEALTH_ROW)];

const ACTORS: Rows = &[
    ("SpawnActor", A(ACTOR_LIFECYCLE, "spawn_actor_rpc")),
    ("SpawnActors", A(ACTOR_SHARDS, "spawn_actors_rpc")),
    ("GetActor", Stub(ACTOR_GRPC)),
    ("ListActors", Stub(ACTOR_GRPC)),
    ("SendMessage", A(ACTOR_MESSAGING, "send_message_rpc")),
    ("StreamMessages", Stub(ACTOR_GRPC)),
    ("DeleteActor", A(ACTOR_LIFECYCLE, "delete_actor_rpc")),
    ("MonitorActor", A(ACTOR_LINKS, "monitor_actor_rpc")),
    ("DemonitorActor", A(ACTOR_LINKS, "demonitor_actor_rpc")),
    ("LinkActor", A(ACTOR_LINKS, "link_actor_rpc")),
    ("UnlinkActor", A(ACTOR_LINKS, "unlink_actor_rpc")),
    ("PeerLinkActor", A(ACTOR_LINKS, "peer_link_actor_rpc")),
    ("PeerUnlinkActor", A(ACTOR_LINKS, "peer_unlink_actor_rpc")),
    ("NotifyActorDown", A(ACTOR_LINKS, "notify_actor_down_rpc")),
    ("CheckActorExists", Stub(ACTOR_GRPC)),
    ("GetActorStates", A(ACTOR_STATES, "get_actor_states_rpc")),
    ("AskReply", A(ACTOR_MESSAGING, "ask_reply_rpc")),
    (
        "CreateShardGroup",
        A(ACTOR_SHARDS, "create_shard_group_rpc"),
    ),
    (
        "DeleteShardGroup",
        A(ACTOR_SHARDS, "delete_shard_group_rpc"),
    ),
    ("GetShardGroup", A(ACTOR_SHARDS, "get_shard_group_rpc")),
    ("ListShardGroups", A(ACTOR_SHARDS, "list_shard_groups_rpc")),
    ("ScaleShardGroup", A(ACTOR_SHARDS, "scale_shard_group_rpc")),
    ("SendToShard", A(ACTOR_SHARDS, "send_to_shard_rpc")),
    (
        "BroadcastShardGroup",
        A(ACTOR_SHARDS, "broadcast_shard_group_rpc"),
    ),
    (
        "ReduceShardGroup",
        A(ACTOR_SHARDS, "reduce_shard_group_rpc"),
    ),
    (
        "AllReduceShardGroup",
        A(ACTOR_SHARDS, "all_reduce_shard_group_rpc"),
    ),
    (
        "BarrierShardGroup",
        A(ACTOR_SHARDS, "barrier_shard_group_rpc"),
    ),
    ("ScatterGather", A(ACTOR_SHARDS, "scatter_gather_rpc")),
    (
        "BulkUpdateShardGroup",
        A(ACTOR_SHARDS, "bulk_update_shard_group_rpc"),
    ),
    ("MapShardGroup", A(ACTOR_SHARDS, "map_shard_group_rpc")),
];

const TUPLE_SPACE: Rows = &[
    ("Write", A(TUPLES, "write")),
    ("Read", A(TUPLES, "read")),
    ("Take", A(TUPLES, "take")),
    ("Count", A(TUPLES, "count")),
    ("Exists", A(TUPLES, "exists")),
    ("Clear", A(TUPLES, "clear")),
    ("GetStats", A(TUPLES, "get_stats")),
    ("RenewLease", Stub(TUPLES)),
    ("Subscribe", Stub(TUPLES)),
    ("Unsubscribe", Stub(TUPLES)),
    ("BeginTransaction", Stub(TUPLES)),
    ("CommitTransaction", Stub(TUPLES)),
    ("AbortTransaction", Stub(TUPLES)),
];

const KEY_VALUE: Rows = &[
    ("Get", A(KEYVALUE, "get")),
    ("Put", A(KEYVALUE, "put")),
    ("PutWithTtl", A(KEYVALUE, "put_with_ttl")),
    ("Delete", A(KEYVALUE, "delete")),
    ("Exists", A(KEYVALUE, "exists")),
    ("GetTtl", A(KEYVALUE, "get_ttl")),
    ("List", A(KEYVALUE, "list")),
    ("MultiGet", A(KEYVALUE, "multi_get")),
    ("MultiPut", A(KEYVALUE, "multi_put")),
    ("Cas", A(KEYVALUE, "cas")),
    ("Increment", A(KEYVALUE, "increment")),
    ("Decrement", A(KEYVALUE, "decrement")),
];

const POOL: Rows = &[
    ("CreatePool", A(POOLS, "create_pool")),
    ("Checkout", A(POOLS, "checkout")),
    ("Checkin", A(POOLS, "checkin")),
    ("GetStats", A(POOLS, "get_stats")),
    ("Scale", A(POOLS, "scale")),
    ("PauseScaling", A(POOLS, "pause_scaling")),
    ("ResumeScaling", A(POOLS, "resume_scaling")),
    ("Drain", A(POOLS, "drain")),
    ("DeletePool", A(POOLS, "delete_pool")),
    ("StreamMetrics", A(POOLS, "stream_metrics")),
];

const TASK: Rows = &[
    ("SubmitTask", A(TASKS, "submit_task")),
    ("GetTask", A(TASKS, "get_task")),
    ("CancelTask", A(TASKS, "cancel_task")),
    ("ListTasks", A(TASKS, "list_tasks")),
];

const SCHEDULING: Rows = &[
    ("ScheduleActor", A(SCHEDULER, "schedule_actor")),
    ("GetNodeCapacity", SYSTEM_ONLY),
    ("ListNodeCapacities", SYSTEM_ONLY),
    ("GetSchedulingStatus", A(SCHEDULER, "get_scheduling_status")),
];

/// The module cache is content-addressed (the SHA-256 of the module bytes) and node-wide; a
/// module is code, not tenant data, and is inert until an application carries it with an
/// `allowed_namespaces` grant, so the grant lives on the application and the row is `TenantAdmin`
/// only. Rejected: keying the module store by tenant and namespace (duplicates identical code
/// per scope and moves no authority, since the application grant is what confines the code).
const WASM_RUNTIME: Rows = &[(
    "DeployModule",
    E("node-wide content-addressed code; inert without an application grant (TenantAdmin only)"),
)];

const APPLICATION_DEPLOY: Rows = &[(
    "DeployApplication",
    A("services/src/application_service/deploy.rs", "deploy_with"),
)];

const APPLICATIONS: Rows = &[
    (
        "UndeployApplication",
        A("services/src/application_service/undeploy.rs", "undeploy"),
    ),
    (
        "ListApplications",
        A(
            "application/src/application_manager/introspection.rs",
            "list_application_infos",
        ),
    ),
    (
        "GetApplicationStatus",
        A("services/src/application_service/status.rs", "status"),
    ),
];

const SYSTEM: Rows = &[
    ("GetHealth", HEALTH_ROW),
    ("LivenessProbe", HEALTH_ROW),
    ("ReadinessProbe", HEALTH_ROW),
    ("StartupProbe", HEALTH_ROW),
    ("GetNodeReadiness", HEALTH_ROW),
    ("GetShutdownStatus", HEALTH_ROW),
    ("MarkStartupComplete", SYSTEM_ONLY),
    ("BeginShutdown", SYSTEM_ONLY),
    ("Shutdown", SYSTEM_ONLY),
    ("CreateBackup", SYSTEM_ONLY),
    ("RestoreBackup", SYSTEM_ONLY),
    ("ListBackups", SYSTEM_ONLY),
    ("GetConfig", SYSTEM_ONLY),
    ("SetConfig", SYSTEM_ONLY),
    ("GetLogs", SYSTEM_ONLY),
    ("GetMetrics", SYSTEM_ONLY),
    ("GetSystemInfo", SYSTEM_ONLY),
    ("GetDetailedHealth", SYSTEM_ONLY),
];

const METRICS: Rows = &[
    (
        "ListMetricDefinitions",
        E("static catalogue of series definitions, no tenant data"),
    ),
    ("GetMetrics", ROW_FILTER),
    ("ExportPrometheus", SYSTEM_ONLY),
    (
        "RecordMetric",
        E("tenant-wide by design: series carry the tenant label only"),
    ),
    ("RecordActorActivation", SYSTEM_ONLY),
    ("RecordChannelMetrics", SYSTEM_ONLY),
    ("RecordMessageRouting", SYSTEM_ONLY),
];

const PROCESS_GROUPS: Rows = &[
    ("CreateGroup", A(GROUPS, "create_group")),
    ("DeleteGroup", A(GROUPS, "delete_group")),
    ("JoinGroup", A(GROUPS, "join_group")),
    ("LeaveGroup", A(GROUPS, "leave_group")),
    ("ListGroups", A(GROUPS, "list_groups")),
    ("GetMembers", A(GROUPS, "get_members")),
    ("GetLocalMembers", A(GROUPS, "get_local_members")),
    ("PublishToGroup", A(GROUPS, "publish_to_group")),
];

const NODE: Rows = &[
    ("Ping", SYSTEM_ONLY),
    ("PingReq", SYSTEM_ONLY),
    ("SendHeartbeat", SYSTEM_ONLY),
    ("GetMetrics", SYSTEM_ONLY),
    ("RegisterNodes", SYSTEM_ONLY),
    ("UnregisterNode", SYSTEM_ONLY),
    ("ConnectNodes", SYSTEM_ONLY),
    ("DisconnectNodes", SYSTEM_ONLY),
    ("GetHealth", HEALTH_ROW),
    ("CalculateCapacity", SYSTEM_ONLY),
    ("ListNodeApplications", SYSTEM_ONLY),
    ("ListConnectedNodes", SYSTEM_ONLY),
    ("StreamConnectedNodes", SYSTEM_ONLY),
    ("GetReleaseSpec", SYSTEM_ONLY),
];

const SERVICE_LINKS: Rows = &[
    ("AddServiceLink", SYSTEM_ONLY),
    ("RemoveServiceLink", SYSTEM_ONLY),
    ("GetServiceLink", LINK_ROW),
    ("ListServiceLinks", LINK_ROW),
];

const TRACING: Rows = &[
    ("EnableTracing", SYSTEM_ONLY),
    ("DisableTracing", SYSTEM_ONLY),
    ("GetTracingStatus", SYSTEM_ONLY),
];

const FIRECRACKER: Rows = &[
    ("CreateVm", UNMOUNTED),
    ("BootVm", UNMOUNTED),
    ("PauseVm", UNMOUNTED),
    ("ResumeVm", UNMOUNTED),
    ("StopVm", UNMOUNTED),
    ("GetVmState", UNMOUNTED),
    ("ListVms", UNMOUNTED),
    ("DeployApplication", UNMOUNTED),
    ("UndeployApplication", UNMOUNTED),
];

const DASHBOARD: Rows = &[
    ("GetSummary", ROW_FILTER),
    ("GetNodes", ROW_FILTER),
    ("GetNodeDashboard", ROW_FILTER),
    ("GetApplications", ROW_FILTER),
    ("GetActors", ROW_FILTER),
    (
        "GetWorkflows",
        A(
            "services/src/dashboard_service/workflows.rs",
            "get_workflows_impl",
        ),
    ),
    ("GetObjects", ROW_FILTER),
    ("GetKeyValues", A(DASHBOARD_KV, "get_key_values_impl")),
    ("GetTupleSpaces", A(DASHBOARD_KV, "get_tuple_spaces_impl")),
    ("GetBlobs", ROW_FILTER),
    ("GetBlobPresignedUrl", ROW_FILTER),
    (
        "GetServiceLinks",
        E("tenant-admin only; a link belongs to no namespace"),
    ),
    (
        "GetDependencyHealth",
        E("node dependency health, no tenant data"),
    ),
    ("GetDashboardMetrics", ROW_FILTER),
    ("GetMetricsTable", ROW_FILTER),
];

/// Every blob RPC builds its context at the server's one chokepoint (`extract_context`), which
/// reads the auth layer's marker and the grant and authorizes the request's namespace with the
/// shared rule (`authorized_blob_context`); the empty namespace is a scope of its own that only
/// a wildcard grant or an admin may name.
const BLOBS: Rows = &[
    ("UploadBlob", A(BLOB_GRPC, "upload_blob")),
    ("DownloadBlob", A(BLOB_GRPC, "download_blob")),
    ("DeleteBlob", A(BLOB_GRPC, "delete_blob")),
    ("GetBlobMetadata", A(BLOB_GRPC, "get_blob_metadata")),
    ("ListBlobs", A(BLOB_GRPC, "list_blobs")),
    (
        "GeneratePresignedUrl",
        A(BLOB_GRPC, "generate_presigned_url"),
    ),
];

const OBJECT_REGISTRY: Rows = &[
    ("Register", A(REGISTRY, "register")),
    ("Unregister", A(REGISTRY, "unregister")),
    ("Heartbeat", A(REGISTRY, "heartbeat")),
    ("BatchHeartbeat", A(REGISTRY, "batch_heartbeat")),
    ("Lookup", A(REGISTRY, "lookup")),
    ("Discover", A(REGISTRY, "discover")),
    ("ListObjectTypes", A(REGISTRY, "list_object_types")),
];

const USERS: Rows = &[
    ("CreateApiToken", TENANT_DATA),
    ("DeleteApiToken", TENANT_DATA),
    ("ListApiTokens", TENANT_DATA),
    ("ListUsers", TENANT_DATA),
    ("UpdateUser", TENANT_DATA),
    ("SetUserGrants", TENANT_DATA),
    ("ListTenants", TENANT_DATA),
    ("GetOrCreateByEmail", SYSTEM_ONLY),
];

/// Every service and the rows of its methods.
const SERVICES: [(&str, Rows); 21] = [
    ("grpc.health.v1.Health", HEALTH),
    ("plexspaces.actor.v1.ActorService", ACTORS),
    ("plexspaces.tuplespace.v1.TupleSpaceService", TUPLE_SPACE),
    ("plexspaces.keyvalue.v1.KeyValueService", KEY_VALUE),
    ("plexspaces.pool.v1.PoolService", POOL),
    ("plexspaces.tasks.v1.TaskService", TASK),
    ("plexspaces.scheduling.v1.SchedulingService", SCHEDULING),
    ("plexspaces.wasm.v1.WasmRuntimeService", WASM_RUNTIME),
    (
        "plexspaces.application.v1.ApplicationDeployService",
        APPLICATION_DEPLOY,
    ),
    ("plexspaces.application.v1.ApplicationService", APPLICATIONS),
    ("plexspaces.system.v1.SystemService", SYSTEM),
    ("plexspaces.metrics.v1.MetricsService", METRICS),
    (
        "plexspaces.processgroups.v1.ProcessGroupService",
        PROCESS_GROUPS,
    ),
    ("plexspaces.node.v1.NodeService", NODE),
    ("plexspaces.node.v1.ServiceLinkService", SERVICE_LINKS),
    ("plexspaces.admin.v1.TracingControlService", TRACING),
    (
        "plexspaces.firecracker.v1.FirecrackerVmService",
        FIRECRACKER,
    ),
    ("plexspaces.dashboard.v1.DashboardService", DASHBOARD),
    ("plexspaces.storage.v1.BlobService", BLOBS),
    (
        "plexspaces.object_registry.v1.ObjectRegistry",
        OBJECT_REGISTRY,
    ),
    ("plexspaces.security.v1.UserService", USERS),
];

/// Every classified gRPC method (`/package.Service/Method`) and where its namespace is
/// authorized.
pub(crate) fn namespace_sources() -> Vec<(String, NsSource)> {
    SERVICES
        .iter()
        .flat_map(|(service, rows)| {
            rows.iter()
                .map(move |(method, source)| (format!("/{service}/{method}"), *source))
        })
        .collect()
}

/// The methods whose handler does not authorize a namespace it uses. Intentionally empty: it is
/// the guard, so a new gap must be listed here (with `NsSource::None`) to pass the test.
const UNAUTHORIZED: [&str; 0] = [];

/// The methods whose rows are filtered below the handler, which this guard does not follow.
const ROW_FILTERED: [&str; 11] = [
    "/plexspaces.metrics.v1.MetricsService/GetMetrics",
    "/plexspaces.dashboard.v1.DashboardService/GetSummary",
    "/plexspaces.dashboard.v1.DashboardService/GetNodes",
    "/plexspaces.dashboard.v1.DashboardService/GetNodeDashboard",
    "/plexspaces.dashboard.v1.DashboardService/GetApplications",
    "/plexspaces.dashboard.v1.DashboardService/GetActors",
    "/plexspaces.dashboard.v1.DashboardService/GetObjects",
    "/plexspaces.dashboard.v1.DashboardService/GetBlobs",
    "/plexspaces.dashboard.v1.DashboardService/GetBlobPresignedUrl",
    "/plexspaces.dashboard.v1.DashboardService/GetDashboardMetrics",
    "/plexspaces.dashboard.v1.DashboardService/GetMetricsTable",
];

/// Methods whose request message has a scope-like field although their row claims no namespace,
/// and why that field is not a namespace the handler acts in. Rows that have no user caller
/// (`SYSTEM_ONLY`, `UNMOUNTED`) and stubs are not walked: a restricted token cannot reach them.
const SCOPE_FIELD_EXEMPTIONS: [(&str, &str); 6] = [
    (
        "/plexspaces.security.v1.UserService/SetUserGrants",
        "`allowed_namespaces` is the grant being STORED on a user of the caller's own tenant, \
         not a namespace the handler acts in; every entry must be allowed by the caller \
         (`cap_requested_namespaces`) and reducing it revokes the user's tokens",
    ),
    (
        "/plexspaces.security.v1.UserService/CreateApiToken",
        "`namespaces` are the namespaces the new token will reach, capped by the minter's grant \
         and the owner's (`cap_requested_namespaces`); the handler acts in the caller's tenant",
    ),
    (
        "/plexspaces.security.v1.UserService/ListUsers",
        "`tenant_id_filter` is honoured for the system scope only (`resolve_tenant_filter`); a \
         tenant caller always lists its own tenant",
    ),
    (
        "/plexspaces.wasm.v1.WasmRuntimeService/DeployModule",
        "`labels` are descriptive module metadata, not a scope",
    ),
    (
        "/plexspaces.metrics.v1.MetricsService/RecordMetric",
        "`labels` are the series labels; the handler scopes the series by the caller's tenant",
    ),
    (
        "/plexspaces.dashboard.v1.DashboardService/GetServiceLinks",
        "`tenant_id` is not read; the tenant is the caller's own and the view is admin-only",
    ),
];

/// Services whose protos are not part of the descriptor set (the standard gRPC health protocol,
/// whose request names only a service).
const EXTERNAL_SERVICES: [&str; 1] = ["grpc.health.v1.Health"];

mod tests {
    use super::*;
    use std::collections::HashMap;

    use plexspaces_proto::prost_types::{field_descriptor_proto::Type, DescriptorProto};
    use plexspaces_test_utils::source_scan::{
        crates_dir, is_test_only, parse_source as parse, rust_files_under,
    };
    use prost::Message;
    use syn::visit::{self, Visit};

    // --- Locating a function ------------------------------------------------------------------

    /// The bodies of the non-test function items named `name` (free functions, methods and
    /// provided trait methods).
    struct FnFinder<'ast> {
        name: &'ast str,
        bodies: Vec<&'ast syn::Block>,
    }

    impl<'ast> Visit<'ast> for FnFinder<'ast> {
        fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
            if !is_test_only(&module.attrs) {
                visit::visit_item_mod(self, module);
            }
        }

        fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
            if function.sig.ident == self.name && !is_test_only(&function.attrs) {
                self.bodies.push(&function.block);
            }
            visit::visit_item_fn(self, function);
        }

        fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
            if function.sig.ident == self.name && !is_test_only(&function.attrs) {
                self.bodies.push(&function.block);
            }
            visit::visit_impl_item_fn(self, function);
        }

        fn visit_trait_item_fn(&mut self, function: &'ast syn::TraitItemFn) {
            if let (true, Some(body)) = (function.sig.ident == self.name, &function.default) {
                self.bodies.push(body);
            }
            visit::visit_trait_item_fn(self, function);
        }
    }

    // --- Is the result of an authorization call used? -----------------------------------------

    /// The last path segment of a function call (`a::b::check(..)` calls `check`).
    fn function_callee(call: &syn::ExprCall) -> Option<String> {
        match &*call.func {
            syn::Expr::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
            _ => None,
        }
    }

    /// The names that count as a namespace authorization, by call form: a name is a rule only in
    /// the form the shared code is called in, so an unrelated method that happens to be called
    /// `authorize` (or a function called `authorize_namespace`) is not counted.
    struct Rules {
        /// Called as `name(..)` or `path::name(..)`.
        functions: Vec<&'static str>,
        /// Called as `receiver.name(..)`.
        methods: Vec<&'static str>,
    }

    impl Rules {
        /// The shared rules alone.
        fn shared() -> Self {
            Rules {
                functions: SHARED_FUNCTIONS.to_vec(),
                methods: SHARED_METHODS.to_vec(),
            }
        }

        /// The shared rules and the chokepoints that handlers of `file` call (in either form).
        fn for_handlers_of(file: &str) -> Self {
            let mut rules = Self::shared();
            for chokepoint in CHOKEPOINTS.iter().filter(|c| file.starts_with(c.handlers)) {
                rules.functions.push(chokepoint.call);
                rules.methods.push(chokepoint.call);
            }
            rules
        }

        /// A set of free-function rules only.
        fn functions(names: &[&'static str]) -> Self {
            Rules {
                functions: names.to_vec(),
                methods: Vec::new(),
            }
        }

        fn calls_function(&self, name: &str) -> bool {
            self.functions.contains(&name)
        }

        fn calls_method(&self, name: &str) -> bool {
            self.methods.contains(&name)
        }
    }

    /// Whether the value of `expr` is the result of a call to one of `rules`, looking through
    /// `.await`, parentheses and further methods on that result (`check(..).await.map_err(..)`).
    /// `unwrap` and `expect` consume the result, so they end the chain.
    fn yields_check_result(expr: &syn::Expr, rules: &Rules) -> bool {
        let mut current = expr;
        loop {
            match current {
                syn::Expr::Await(inner) => current = &inner.base,
                syn::Expr::Paren(inner) => current = &inner.expr,
                syn::Expr::Group(inner) => current = &inner.expr,
                syn::Expr::MethodCall(call) => {
                    let method = call.method.to_string();
                    if matches!(method.as_str(), "unwrap" | "expect") {
                        return false;
                    }
                    if rules.calls_method(&method) {
                        return true;
                    }
                    current = &call.receiver;
                }
                syn::Expr::Call(call) => {
                    return function_callee(call).is_some_and(|n| rules.calls_function(&n));
                }
                _ => return false,
            }
        }
    }

    /// The name a `let` pattern binds, if it binds exactly one.
    fn bound_name(pattern: &syn::Pat) -> Option<String> {
        match pattern {
            syn::Pat::Ident(ident) => Some(ident.ident.to_string()),
            syn::Pat::Type(typed) => bound_name(&typed.pat),
            _ => None,
        }
    }

    /// Counts the calls to the rules in a body and how many of them have their result dropped.
    struct Uses<'a> {
        rules: &'a Rules,
        calls: usize,
        dropped: usize,
        /// Names bound to a check result by `let`.
        bound: Vec<String>,
        /// How often each single-segment path (a variable read) occurs.
        reads: HashMap<String, usize>,
    }

    impl<'ast> Visit<'ast> for Uses<'_> {
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if function_callee(call).is_some_and(|n| self.rules.calls_function(&n)) {
                self.calls += 1;
            }
            visit::visit_expr_call(self, call);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if self.rules.calls_method(&call.method.to_string()) {
                self.calls += 1;
            }
            visit::visit_expr_method_call(self, call);
        }

        fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
            if let Some(ident) = path.path.get_ident() {
                *self.reads.entry(ident.to_string()).or_default() += 1;
            }
            visit::visit_expr_path(self, path);
        }

        fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
            match stmt {
                // `check(..);`: the result is dropped.
                syn::Stmt::Expr(expr, Some(_)) if yields_check_result(expr, self.rules) => {
                    self.dropped += 1;
                }
                syn::Stmt::Local(local) => {
                    let checked = local
                        .init
                        .as_ref()
                        .is_some_and(|init| yields_check_result(&init.expr, self.rules));
                    if checked {
                        match (&local.pat, bound_name(&local.pat)) {
                            (syn::Pat::Wild(_), _) => self.dropped += 1,
                            (_, Some(name)) => self.bound.push(name),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            visit::visit_stmt(self, stmt);
        }
    }

    /// Why `function` of `file` does not use the result of a call to one of `rules`, or `None`
    /// when it does.
    fn authorization_defect(file: &syn::File, function: &str, rules: &Rules) -> Option<String> {
        let mut finder = FnFinder {
            name: function,
            bodies: Vec::new(),
        };
        finder.visit_file(file);
        let [body] = finder.bodies.as_slice() else {
            let found = finder.bodies.len();
            return Some(format!(
                "{found} function items named {function}, need exactly 1"
            ));
        };
        let mut uses = Uses {
            rules,
            calls: 0,
            dropped: 0,
            bound: Vec::new(),
            reads: HashMap::new(),
        };
        uses.visit_block(body);
        let unread = uses
            .bound
            .iter()
            .filter(|name| name.starts_with('_') || !uses.reads.contains_key(*name))
            .count();
        (uses.calls <= uses.dropped + unread).then(|| {
            format!(
                "no call of the functions {:?} or methods {:?} whose result is used",
                rules.functions, rules.methods
            )
        })
    }

    /// The defect of `function` in `source` when the function rule is `authorize` and the
    /// method rule is `authorize_namespace`.
    fn defect_of_source(source: &str, function: &str) -> Option<String> {
        let file = syn::parse_file(source).expect("the test source parses");
        let rules = Rules {
            functions: vec!["authorize"],
            methods: vec!["authorize_namespace"],
        };
        authorization_defect(&file, function, &rules)
    }

    #[test]
    fn the_use_check_accepts_a_result_that_is_propagated_returned_or_read() {
        for body in [
            "fn h(c: C) -> R { c.authorize_namespace(ns)?; Ok(()) }",
            "async fn h(c: C) -> R { c.authorize_namespace(ns).await.map_err(map)?; Ok(()) }",
            "fn h(c: C) -> R { authorize(c, ns) }",
            "fn h(c: C) -> R { actor::authorize(c, ns)?; Ok(()) }",
            "fn h(c: C) -> R { let r = authorize(c, ns); r?; Ok(()) }",
            "fn h(c: C) -> R { match authorize(c, ns) { Ok(_) => Ok(()), Err(e) => Err(e) } }",
        ] {
            assert_eq!(defect_of_source(body, "h"), None, "{body}");
        }
    }

    #[test]
    fn the_use_check_rejects_a_missing_dropped_unread_or_commented_authorization() {
        for body in [
            "fn h(c: C) -> R { Ok(()) }",
            "fn h(c: C) -> R { // authorize(c, ns)?;\n Ok(()) }",
            "fn h(c: C) -> R { let s = \"authorize(c, ns)\"; Ok(()) }",
            "fn h(c: C) -> R { authorize(c, ns); Ok(()) }",
            "fn h(c: C) -> R { authorize(c, ns).map_err(map); Ok(()) }",
            "fn h(c: C) -> R { let _ = authorize(c, ns); Ok(()) }",
            "fn h(c: C) -> R { let r = authorize(c, ns); Ok(()) }",
            "#[cfg(test)] mod tests { fn h(c: C) -> R { authorize(c, ns)?; Ok(()) } }",
        ] {
            assert!(defect_of_source(body, "h").is_some(), "{body}");
        }
        let two = "fn h() -> R { authorize(c, a)?; Ok(()) } impl S { fn h() -> R { Ok(()) } }";
        assert!(
            defect_of_source(two, "h").is_some(),
            "two items named h are ambiguous"
        );
    }

    #[test]
    fn a_same_named_call_of_the_wrong_form_is_not_a_shared_rule() {
        for body in [
            // An unrelated method called like the free-function rule.
            "fn h(c: C) -> R { limiter.authorize(token)?; Ok(()) }",
            // An unrelated function called like the method rule.
            "fn h(c: C) -> R { authorize_namespace(c, ns)?; Ok(()) }",
        ] {
            assert!(defect_of_source(body, "h").is_some(), "{body}");
        }
        let only_functions = Rules::functions(&["authorize"]);
        let file = syn::parse_file("fn h(c: C) -> R { c.authorize(ns)?; Ok(()) }").unwrap();
        assert!(authorization_defect(&file, "h", &only_functions).is_some());
    }

    #[test]
    fn a_function_name_shared_by_two_items_fails_closed() {
        for name in ["get", "put", "list", "read", "count"] {
            let source = format!(
                "impl A {{ fn {name}() -> R {{ authorize(c, ns)?; Ok(()) }} }} \
                 impl B {{ fn {name}() -> R {{ Ok(()) }} }}"
            );
            assert!(defect_of_source(&source, name).is_some(), "{name}");
        }
    }

    // --- The tables against the policy table and the sources ----------------------------------

    fn path_set() -> BTreeSet<String> {
        namespace_sources()
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    }

    #[test]
    fn the_rows_cover_exactly_the_classified_methods() {
        let declared = path_set();
        let classified: BTreeSet<String> = classified_paths().map(str::to_string).collect();
        assert_eq!(
            declared.difference(&classified).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "rows for methods that are not in the policy table"
        );
        assert_eq!(
            classified.difference(&declared).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "policy-table methods without a namespace-source row"
        );
        assert_eq!(
            declared.len(),
            namespace_sources().len(),
            "a method has two rows"
        );
    }

    #[test]
    fn an_authorized_handler_uses_the_result_of_a_shared_rule_or_its_chokepoint() {
        let mut failures = Vec::new();
        for (path, source) in namespace_sources() {
            let NsSource::Authorized(file, function) = source else {
                continue;
            };
            let rules = Rules::for_handlers_of(file);
            if let Some(defect) = authorization_defect(&parse(file), function, &rules) {
                failures.push(format!("{path}: {file}::{function}: {defect}"));
            }
        }
        assert!(
            failures.is_empty(),
            "handlers without a namespace authorization:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn every_chokepoint_uses_the_result_of_a_shared_rule() {
        for chokepoint in &CHOKEPOINTS {
            let defect = authorization_defect(
                &parse(chokepoint.file),
                chokepoint.function,
                &Rules::shared(),
            );
            assert_eq!(defect, None, "{}::{}", chokepoint.file, chokepoint.function);
        }
    }

    #[test]
    fn a_system_only_row_is_a_system_only_policy_row_and_no_member_method_is_one() {
        use crate::grpc_auth::{policy_for, UserAccess};
        for (path, source) in namespace_sources() {
            if source != SYSTEM_ONLY {
                continue;
            }
            let policy = policy_for(&path).unwrap_or_else(|| panic!("{path} is classified"));
            assert_eq!(
                policy.user,
                UserAccess::SystemOnly,
                "{path} is marked system-only but a {:?} caller may reach it",
                policy.user
            );
        }
    }

    #[test]
    fn the_unauthorized_and_row_filtered_methods_are_the_pinned_lists() {
        let paths_of = |wanted: fn(&NsSource) -> bool| -> BTreeSet<String> {
            namespace_sources()
                .into_iter()
                .filter(|(_, s)| wanted(s))
                .map(|(p, _)| p)
                .collect()
        };
        let pinned = |list: &[&str]| list.iter().map(|p| p.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(
            paths_of(|s| *s == NsSource::None),
            pinned(&UNAUTHORIZED),
            "a method gained or lost its namespace authorization: update UNAUTHORIZED"
        );
        assert_eq!(
            paths_of(|s| *s == NsSource::RowFilter),
            pinned(&ROW_FILTERED),
            "a method gained or lost a row filter: update ROW_FILTERED"
        );
    }

    #[test]
    fn exempt_rows_name_a_reason() {
        for (path, source) in namespace_sources() {
            if let NsSource::Exempt(reason) = source {
                assert!(!reason.is_empty(), "{path}");
            }
        }
    }

    // --- The mounted services -----------------------------------------------------------------

    /// Server type (as written at the mount) and the service it mounts.
    const MOUNTED: [(&str, &str); 20] = [
        ("ActorServiceServer", "plexspaces.actor.v1.ActorService"),
        (
            "TupleSpaceServiceServer",
            "plexspaces.tuplespace.v1.TupleSpaceService",
        ),
        (
            "KeyValueServiceServer",
            "plexspaces.keyvalue.v1.KeyValueService",
        ),
        ("PoolServiceServer", "plexspaces.pool.v1.PoolService"),
        ("TaskServiceServer", "plexspaces.tasks.v1.TaskService"),
        (
            "SchedulingServiceServer",
            "plexspaces.scheduling.v1.SchedulingService",
        ),
        (
            "WasmRuntimeServiceServer",
            "plexspaces.wasm.v1.WasmRuntimeService",
        ),
        // Split so `policy_gate`'s scan for users of the application service skips this file.
        (
            concat!("Application", "ServiceServer"),
            "plexspaces.application.v1.ApplicationService",
        ),
        (
            concat!("ApplicationDeploy", "ServiceServer"),
            "plexspaces.application.v1.ApplicationDeployService",
        ),
        ("HealthServer", "grpc.health.v1.Health"),
        ("SystemServiceServer", "plexspaces.system.v1.SystemService"),
        (
            "MetricsServiceServer",
            "plexspaces.metrics.v1.MetricsService",
        ),
        (
            "ProcessGroupServiceServer",
            "plexspaces.processgroups.v1.ProcessGroupService",
        ),
        ("NodeServiceServer", "plexspaces.node.v1.NodeService"),
        (
            "TracingControlServiceServer",
            "plexspaces.admin.v1.TracingControlService",
        ),
        (
            "DashboardServiceServer",
            "plexspaces.dashboard.v1.DashboardService",
        ),
        ("BlobServiceServer", "plexspaces.storage.v1.BlobService"),
        (
            "ServiceLinkServiceServer",
            "plexspaces.node.v1.ServiceLinkService",
        ),
        (
            "ObjectRegistryServer",
            "plexspaces.object_registry.v1.ObjectRegistry",
        ),
        ("UserServiceServer", "plexspaces.security.v1.UserService"),
    ];

    /// Constructors that turn a service implementation into a server.
    const SERVER_CONSTRUCTORS: [&str; 3] = ["new", "from_arc", "with_interceptor"];

    /// The generated server types constructed in non-test code, and the macro bodies the scan
    /// could not read.
    #[derive(Default)]
    struct MountScan {
        servers: BTreeSet<String>,
        unreadable: Vec<String>,
    }

    impl<'ast> Visit<'ast> for MountScan {
        fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
            if !is_test_only(&module.attrs) {
                visit::visit_item_mod(self, module);
            }
        }

        fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
            if !is_test_only(&function.attrs) {
                visit::visit_item_fn(self, function);
            }
        }

        fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
            if !is_test_only(&function.attrs) {
                visit::visit_impl_item_fn(self, function);
            }
        }

        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(path) = &*call.func {
                let segments: Vec<String> = path
                    .path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect();
                if let [.., server, constructor] = segments.as_slice() {
                    let constructs = SERVER_CONSTRUCTORS.contains(&constructor.as_str());
                    if server.ends_with("Server") && constructs {
                        self.servers.insert(server.clone());
                    }
                }
            }
            visit::visit_expr_call(self, call);
        }

        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let name = mac
                .path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default();
            if name == "add_service" || name == "grpc_server" {
                type Args = syn::punctuated::Punctuated<syn::Expr, syn::Token![,]>;
                match mac.parse_body_with(Args::parse_terminated) {
                    Ok(args) => args.iter().for_each(|arg| self.visit_expr(arg)),
                    Err(e) => self.unreadable.push(format!("add_service!: {e}")),
                }
            } else if name != "macro_rules" {
                let tokens = mac.tokens.to_string();
                let constructs = SERVER_CONSTRUCTORS
                    .iter()
                    .any(|c| tokens.contains(&format!(":: {c}")));
                if tokens.contains("Server") && constructs {
                    self.unreadable.push(format!("{name}!: {tokens}"));
                }
            }
            visit::visit_macro(self, mac);
        }
    }

    /// The generated server types constructed in each file of the node crate's non-test code
    /// (path relative to `crates/`).
    fn constructed_servers_by_file() -> BTreeMap<String, BTreeSet<String>> {
        let crates = crates_dir();
        let mut by_file = BTreeMap::new();
        for file in rust_files_under(&crates.join("node/src")) {
            let relative = file
                .strip_prefix(&crates)
                .expect("under crates")
                .to_string_lossy()
                .to_string();
            let mut scan = MountScan::default();
            scan.visit_file(&parse(&relative));
            assert!(
                scan.unreadable.is_empty(),
                "{relative} constructs a server in a form the guard cannot read:\n{}",
                scan.unreadable.join("\n")
            );
            if !scan.servers.is_empty() {
                by_file.insert(relative, scan.servers);
            }
        }
        by_file
    }

    #[test]
    fn the_mounted_services_are_exactly_the_classified_ones_and_have_rows() {
        let expected: BTreeSet<String> = MOUNTED
            .iter()
            .map(|(server, _)| server.to_string())
            .collect();
        let constructed: BTreeSet<String> = constructed_servers_by_file()
            .into_values()
            .flatten()
            .collect();
        assert_eq!(
            constructed, expected,
            "a service was mounted or unmounted in the node crate: update MOUNTED and the rows"
        );
        let declared = path_set();
        for (server, service) in MOUNTED {
            let prefix = format!("/{service}/");
            assert!(
                declared.iter().any(|p| p.starts_with(&prefix)),
                "{server} has no rows"
            );
        }
    }

    #[test]
    fn every_method_of_a_mounted_service_has_a_row() {
        let schema = schema();
        let declared = path_set();
        let mut problems = Vec::new();
        for (server, service) in MOUNTED {
            if EXTERNAL_SERVICES.contains(&service) {
                continue;
            }
            let prefix = format!("/{service}/");
            let methods: BTreeSet<&String> = schema
                .requests
                .keys()
                .filter(|path| path.starts_with(&prefix))
                .collect();
            if methods.is_empty() {
                problems.push(format!("{server}: {service} is not in the descriptor set"));
            }
            for path in &methods {
                if !declared.contains(*path) {
                    problems.push(format!("{path}: in the proto, no row"));
                }
            }
            for path in declared.iter().filter(|path| path.starts_with(&prefix)) {
                if !methods.contains(path) {
                    problems.push(format!("{path}: a row, but not in the proto"));
                }
            }
        }
        assert!(
            problems.is_empty(),
            "the rows and the descriptor differ:\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn firecracker_is_not_constructed() {
        let files: Vec<String> = constructed_servers_by_file()
            .into_iter()
            .filter(|(_, servers)| servers.contains("FirecrackerVmServiceServer"))
            .map(|(file, _)| file)
            .collect();
        assert!(
            files.is_empty(),
            "FirecrackerVmService has no operator role: {files:?} must not construct it"
        );
    }

    // --- The request messages of rows that claim no namespace ---------------------------------

    /// Whether a request field names a scope the handler could act in: any field with
    /// `namespace` in its name (`namespace`, `namespaces`, `allowed_namespaces`), a tenant field
    /// (`tenant_id`, `tenant_id_filter`), the application id, the free-form `labels`, an actor
    /// id, and the operand names of link and routing requests (`receiver_id`, `target`).
    fn names_a_scope(field: &str) -> bool {
        field.contains("namespace")
            || field.starts_with("tenant_id")
            || matches!(
                field,
                "application_id" | "labels" | "receiver_id" | "target"
            )
            || field.contains("actor_id")
    }

    #[test]
    fn the_scope_field_names_are_recognized() {
        for scope in [
            "namespace",
            "namespaces",
            "allowed_namespaces",
            "tenant_id",
            "tenant_id_filter",
            "application_id",
            "labels",
            "receiver_id",
            "target",
            "actor_id",
            "from_actor_id",
        ] {
            assert!(names_a_scope(scope), "{scope}");
        }
        for plain in ["request_id", "user_id", "name", "token_id", "limit"] {
            assert!(!names_a_scope(plain), "{plain}");
        }
    }

    /// `GetActor` -> `get_actor`: the handler name of a gRPC method.
    fn handler_name(method: &str) -> String {
        let mut name = String::new();
        for (index, c) in method.chars().enumerate() {
            if c.is_ascii_uppercase() && index > 0 {
                name.push('_');
            }
            name.push(c.to_ascii_lowercase());
        }
        name
    }

    /// Whether a function body is exactly `Err(Status::unimplemented(..))`.
    fn only_returns_unimplemented(body: &syn::Block) -> bool {
        let [syn::Stmt::Expr(syn::Expr::Call(err), None)] = body.stmts.as_slice() else {
            return false;
        };
        let returns_err = matches!(&*err.func, syn::Expr::Path(p) if p.path.is_ident("Err"));
        let [syn::Expr::Call(status)] = err.args.iter().collect::<Vec<_>>().as_slice() else {
            return false;
        };
        returns_err && function_callee(status).as_deref() == Some("unimplemented")
    }

    #[test]
    fn the_handler_name_of_a_method_is_its_snake_case() {
        assert_eq!(handler_name("GetActor"), "get_actor");
        assert_eq!(handler_name("CheckActorExists"), "check_actor_exists");
        assert_eq!(handler_name("Subscribe"), "subscribe");
    }

    #[test]
    fn the_unimplemented_check_accepts_only_a_bare_unimplemented_error() {
        let body = |code: &str| {
            let function: syn::ItemFn = syn::parse_str(code).expect("the test source parses");
            only_returns_unimplemented(&function.block)
        };
        assert!(body("fn h() -> R { Err(Status::unimplemented(\"x\")) }"));
        assert!(!body(
            "fn h() -> R { work(); Err(Status::unimplemented(\"x\")) }"
        ));
        assert!(!body("fn h() -> R { Err(Status::internal(\"x\")) }"));
        assert!(!body("fn h() -> R { Ok(Response::new(())) }"));
        assert!(!body(
            "fn h() -> R { Err(Status::unimplemented(\"x\"))?; Ok(()) }"
        ));
    }

    #[test]
    fn a_stub_row_names_a_handler_that_only_returns_unimplemented() {
        let mut failures = Vec::new();
        for (path, source) in namespace_sources() {
            let NsSource::Stub(file) = source else {
                continue;
            };
            let function = handler_name(path.rsplit('/').next().expect("a method path"));
            let parsed = parse(file);
            let mut finder = FnFinder {
                name: &function,
                bodies: Vec::new(),
            };
            finder.visit_file(&parsed);
            match finder.bodies.as_slice() {
                [body] if only_returns_unimplemented(body) => {}
                [_] => failures.push(format!("{path}: {file}::{function} does more than refuse")),
                found => failures.push(format!(
                    "{path}: {} items named {function} in {file}, need exactly 1",
                    found.len()
                )),
            }
        }
        assert!(
            failures.is_empty(),
            "stub rows that are not stubs:\n{}",
            failures.join("\n")
        );
    }

    /// Every message of the descriptor set by its fully qualified name (`.pkg.Outer.Inner`), and
    /// every method by its gRPC path with its request message.
    struct Schema {
        messages: HashMap<String, DescriptorProto>,
        requests: HashMap<String, String>,
    }

    fn index_message(
        prefix: &str,
        message: &DescriptorProto,
        out: &mut HashMap<String, DescriptorProto>,
    ) {
        let full = format!("{prefix}.{}", message.name());
        for nested in &message.nested_type {
            index_message(&full, nested, out);
        }
        out.insert(full, message.clone());
    }

    fn schema() -> Schema {
        let set = plexspaces_proto::prost_types::FileDescriptorSet::decode(
            plexspaces_proto::FILE_DESCRIPTOR_SET,
        )
        .expect("the descriptor set decodes");
        let mut messages = HashMap::new();
        let mut requests = HashMap::new();
        for file in &set.file {
            let package = file.package().to_string();
            for message in &file.message_type {
                index_message(&format!(".{package}"), message, &mut messages);
            }
            for service in &file.service {
                for method in &service.method {
                    let path = format!("/{package}.{}/{}", service.name(), method.name());
                    requests.insert(path, method.input_type().to_string());
                }
            }
        }
        Schema { messages, requests }
    }

    /// The scope-like fields reachable from `root`, as dotted field paths.
    fn scope_fields(schema: &Schema, root: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut visited = BTreeSet::new();
        let mut pending = vec![(root.to_string(), String::new())];
        while let Some((message, prefix)) = pending.pop() {
            if !visited.insert(message.clone()) {
                continue;
            }
            let Some(descriptor) = schema.messages.get(&message) else {
                continue;
            };
            for field in &descriptor.field {
                let path = format!("{prefix}{}", field.name());
                if names_a_scope(field.name()) {
                    found.push(path.clone());
                }
                if field.r#type() == Type::Message {
                    pending.push((field.type_name().to_string(), format!("{path}.")));
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn a_request_without_a_namespace_row_carries_no_unlisted_scope_field() {
        let schema = schema();
        let mut failures = Vec::new();
        for (path, source) in namespace_sources() {
            let no_user_caller = [SYSTEM_ONLY, UNMOUNTED].contains(&source);
            let external = EXTERNAL_SERVICES
                .iter()
                .any(|s| path.starts_with(&format!("/{s}/")));
            if !matches!(source, NsSource::Exempt(_) | NsSource::None) || no_user_caller || external
            {
                continue;
            }
            let Some(request) = schema.requests.get(&path) else {
                failures.push(format!("{path}: not in the proto descriptor set"));
                continue;
            };
            let fields = scope_fields(&schema, request);
            let listed = SCOPE_FIELD_EXEMPTIONS
                .iter()
                .any(|(method, _)| *method == path);
            if !fields.is_empty() && !listed {
                failures.push(format!("{path}: {request} has {fields:?}"));
            }
        }
        assert!(
            failures.is_empty(),
            "scope fields behind a row that claims none:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn every_scope_field_exemption_is_needed_and_has_a_reason() {
        let schema = schema();
        let rows = namespace_sources();
        for (method, reason) in SCOPE_FIELD_EXEMPTIONS {
            assert!(!reason.is_empty(), "{method}");
            let row = rows
                .iter()
                .find(|(path, _)| path == method)
                .map(|(_, source)| *source);
            assert!(
                matches!(row, Some(NsSource::Exempt(_) | NsSource::None)),
                "{method} is not an exempt row"
            );
            let request = schema
                .requests
                .get(method)
                .unwrap_or_else(|| panic!("{method}: no request"));
            assert!(
                !scope_fields(&schema, request).is_empty(),
                "{method} has no scope field: drop the exemption"
            );
        }
    }

    #[test]
    fn a_scope_field_is_found_through_nested_messages() {
        let schema = schema();
        let request = &schema.requests["/plexspaces.actor.v1.ActorService/SendMessage"];
        assert!(
            !scope_fields(&schema, request).is_empty(),
            "{request} carries a scope"
        );
    }
}
