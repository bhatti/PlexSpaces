# Services - Centralized Service Infrastructure

**Purpose**: Provides centralized service infrastructure and implementations for PlexSpaces, consolidating all service-related code in one place.

## Overview

The `plexspaces-services` crate consolidates all service implementations and infrastructure of the node in one crate. This eliminates circular dependencies and provides a clean, centralized location for managing services.

## Architecture Context

```
plexspaces-actor → plexspaces-services ← plexspaces-application
                      ↑
                      └── All service implementations
```

**Design Philosophy**:
- **ServiceLocator-First**: Services depend on `ServiceLocator`, not `Node`
- **Clean Separation**: Services are independent, testable, and composable
- **No Circular Dependencies**: Services don't depend on `plexspaces-node`
- **Trait-Based Design**: Services use traits from `plexspaces-actor` for abstraction

## Key Components

### ServiceLocator

Typed slots for the node's common services (peer clients live in `ClientsManager`, reached through `get_clients_manager()`):

```rust
use plexspaces_services::ServiceLocatorImpl;
use std::sync::Arc;

let service_locator = Arc::new(ServiceLocatorImpl::new());

// Register a service in its typed slot
service_locator.register_keyvalue_store(store.clone()).await;

// Retrieve it
let kv = service_locator.get_keyvalue_store().await;
```

**Features**:
- Typed registration and retrieval, one slot per service
- Peer channels and transport clients in `ClientsManager`
- Thread-safe concurrent access
- Service lifecycle management

### Service Implementations

All gRPC service implementations are consolidated here:

- **ActorService**: Actor lifecycle and messaging (`crates/services/src/actor_service/`). Its request context chokepoint (`caller_context`) authorizes the final namespace (a restricted token without `x-namespace` is `PERMISSION_DENIED`), and every other namespace a request names (body fields, canonical actor ids, link and monitor operands) (and the `sender_id`/`reply_to` of user-sent messages) is authorized by `plexspaces_actor::grpc_request_context` (`authorize`, `authorize_embedded`) against the caller's grant before any side effect; spawn contexts are derived with `derive_in_namespace`. The **ProcessGroup** gRPC service applies the same rule to its context and to the member ids of `JoinGroup`/`LeaveGroup`. See [Security](../../docs/security.md#namespace-authorization)
- **ApplicationService** / **ApplicationDeployService**: Application deployment and management (`crates/services/src/application_service/`). `DeployApplication` is the only method of the admin-only `ApplicationDeployService` (`ApplicationDeployServiceImpl`, a thin wrapper over the same logic), so the module-sized gRPC decode limit applies to it alone. The deploy origin is typed (`DeployOrigin::Api` for the RPC, which needs the auth-layer marker and is `UNAUTHENTICATED` without it, `DeployOrigin::Operator` for `register_wasm_deployment(tenant, request)` of the apps-directory loader); `seed_nodes` need a system admin, the operator or a node with authentication off, and each `allowed_namespaces` extra of an API deploy must be covered by the deployer's grant. `application_id` is a namespace: deploy, undeploy and status authorize it (`authorize` / `derive` from `plexspaces_actor::grpc_request_context`) before any read or side effect, deploy scopes the module to the application id, undeploy authorizes every running dependent it would stop (read-only `stop_plan`) before anything is stopped and refuses the whole undeploy otherwise, undeploy's cleanup runs in the derived context, and `ListApplications` filters to the applications the caller's grant reaches
- **ObjectRegistry** (`crates/services/src/object_registry_service.rs`): point operations authorize the namespace they name (header, body field, and the namespace of an object id that PARSES as a canonical actor id, `authorize_if_canonical`; ids such as `worker@host` name none) and refuse an empty one for a caller without `*`/admin; `BatchHeartbeat` builds the caller once and authorizes every entry before applying any. `Discover` and `ListObjectTypes` FILTER an empty namespace to the caller's allowed set in the storage query (`DiscoverOptions.namespaces: Option<Vec<String>>`, `None` = no filter, `Some(empty)` = no rows), so pages and counts stay exact and a caller allowed nothing sees an empty registry without a special case in the service
- **ServiceLinkService** (`crates/services/src/service_link_service.rs`): adding and removing links is system-only; `GetServiceLink` and `ListServiceLinks` (tenant admin) and the dashboard (through `ServiceLinkAccess::list_links`) show everyone but the system scope and a node without authentication only an allow-listed view of a link (name, transport, `base_url` without userinfo and query, publish flag, policy template, `allowed_tenants` as at most the caller's own tenant), and treat a link the caller's tenant may not use as absent; `AddServiceLink` refuses a `base_url` with a userinfo, query or fragment
- **TupleService**: Distributed TupleSpace operations (`crates/services/src/tuple_service.rs`, tests in `tuple_service/tests.rs`). KeyValueService and WorkflowService share its rule: the one context chokepoint authorizes the final namespace (an empty one is `PERMISSION_DENIED` for a caller without `*`/admin)
- **KeyValueService**: Key-value operations (`crates/services/src/keyvalue_service.rs`, `keyvalue_service/validate.rs`)
- **UserService**: Users, tenants, API tokens and OIDC login (`crates/services/src/user_service/`). Users carry `allowed_namespaces` and API tokens `namespaces` (JSON columns), validated by `plexspaces_common::validate_namespace_entries`; a token created over gRPC is capped at its caller, and the OIDC login token's namespaces are the user's `allowed_namespaces` united with the `group_namespaces` of the user's stored groups (not the IdP's groups claim; not stored). Roles, groups and `allowed_namespaces` are changed only by the tenant-admin RPC `SetUserGrants` (replace semantics, capped at the caller, revokes the user's API tokens that the new namespaces no longer cover); `UpdateUser` edits profile fields only. See [Security](../../docs/security.md#namespace-mapping)
- **TracingControlService**: Runtime per-actor tracing toggle (`crates/services/src/tracing_control_service/`)
- **BlobService**: Blob storage operations. The gRPC server lives in `crates/blob/src/server/grpc.rs` and the node registers it (`crates/node/src/node/grpc_server.rs`); it is not part of this crate
- **WorkflowService**: Workflow orchestration (`crates/services/src/workflow_service/`). Every RPC runs in the request's tenant and namespace (a missing namespace is `PERMISSION_DENIED`); inputs, outputs, step configs and signal data are any JSON value (`google.protobuf.Value`). See [Services](../../docs/services.md#workflowservice) and the [workflow crate](../workflow/README.md)
- **SystemService**: System information, health checks and host metrics (`crates/services/src/system_service/`; the host figures come from the injected `HostMetricsSampler` in `crates/services/src/host_metrics.rs`). `Shutdown` starts the node's single-flight shutdown in the background through the injected `NodeShutdown` trait (`plexspaces-service-traits`; the services crate is below the node crate) and answers `accepted` at once; `BeginShutdown` only drains. `ShutdownRequest` has only `request_id` and `reason` (no `graceful`/`timeout`: the release config's shutdown budget is the single source of limits). See [Detailed design](../../docs/detailed-design.md#in-flight-requests-and-the-drain)
- **MetricsService**: Metrics collection and export (`crates/services/src/metrics_service/`)
- **FirecrackerService**: Firecracker VM management (`crates/services/src/firecracker_service/`) - Optional feature
- **NodeService**: Node management, metrics, and capacity (`crates/services/src/node_service/`). `NodeServiceImpl::new` / `with_release_spec` take the node's start instant, `HostMetricsSampler` and process sampler (the same inputs as `DashboardServiceImpl::with_health_reporter`), so every view reports one uptime. Implements `NodeConnectivity` for seed-node connection (cluster_seed_nodes at startup, ApplicationSpec.seed_nodes on deploy); see [Node connectivity and seed nodes](../../docs/services.md#node-connectivity-and-seed-nodes).
- **NodeRegistry**: TTL-cached node discovery with SWIM probes (`crates/services/src/node_registry/`). Constructors take an `Arc<dyn Clock>` (the locator's clock in production, the same one the object registry uses) that stamps and judges heartbeats; SWIM probe timing and the TTL cache stay on monotonic `Instant`s `SwimProtocol::subscribe_changes` wakes a waiter when a peer is reconciled, declared dead or removed (no polling; cluster tests wait on it).
- **DashboardService**: Aggregated cluster dashboard (`crates/services/src/dashboard_service/`)

### Persisted applications

`wasm_file_saver` writes API-deployed applications to `<wasm_apps_directory>/<tenant>/<application_id>/` (`app.wasm` and `application-spec.toml`, both through temp file + rename). The spec is produced by a serde struct and `toml::to_string`, never string concatenation, and always records the owning `tenant_id`, so a persisted application reloads under its own tenant and no value can inject keys. Paths come from `plexspaces_common::app_storage_dir`, which rejects invalid names; undeploy removes with `remove_app_storage_dir`, which also refuses a directory that resolves outside `<base>/<tenant>/<application_id>`. See [Security: Persisted Applications](../../docs/security.md#persisted-applications).

### Source Layout

Most service directories keep `mod.rs` to a module doc, declarations and re-exports, and split the
rest by concern; tests live in a sibling `tests.rs`. `tuple_service` and `keyvalue_service` are single files.

| Service | Files (under `src/<service>/`) |
|---------|-------------------------------|
| `actor_service` | `service` (state, constructor), `grpc` (tonic routing table), `wrapper`, `messaging`, `lifecycle`, `links`, `actor_states`, `shard_group_rpc`, `routing`, `activation`, `supervision`, `partition/` |
| `actor_service/partition` | `strategies` (hash/consistent-hash/range), `key` (tenant-scoped group key and lookup), `create` (placement and shard spawn), `bulk_update`, `parallel` (per-shard fan-out), `scatter` (map, scatter-gather), `collective` (broadcast, reduce, all-reduce, barrier) |
| `node_service` | `service`, `grpc`, `local_metrics`, `registry_rpc`, `local_rpc`, `swim_rpc`, `connectivity` |
| `node_registry` | `config`, `registry`, `conversions`, `cache`, `persistence`, `probing`, `lookup`, `lifecycle`, `trait_impl`, and `swim` (`metric_keys`, `member`, `backoff`, `update`, `config`, `stats`, `protocol`, `dissemination`) |
| `dashboard_service` | `service`, `grpc`, `scope` (the per-request caller and `RequestScope`, `point_ctx` for point reads, `authorize_requested`; lists filter rows with `can_see_namespace` or push the allowed set into the registry query, point views authorize the namespace they read; a peer read is forwarded as a delegated call and filtered again by the forwarding node; see [Security](../../docs/security.md#namespace-authorization)), `paging`, `counts`, `remote`, and one file per dashboard section (`nodes`, `summary`, `node_dashboard`, `applications`, `actors`, `metrics`, `workflows`, `objects`, `key_value_tuples`, `blobs`) |
| `metrics_service` | `definitions`, `recorder`, `red`, `exposition` (also `MetricsVisibility`: `All`, `Tenant`, `Namespaces`, the one rule `GetMetrics`, the dashboard and `/metrics` share), `user_series`, `service` (`GetMetrics` reads the auth layer's marker, no constructor flag), `test_support` |
| `user_service` | `tenant_scope`, `service`, `grpc`, `oidc` (OIDC discovery and login), `repository` (users), `api_token_repository`, `revocation_cache`, `tenant_repository` |
| `tracing_control_service` | `service` (gRPC service and `TracingGate` implementation) |
| `tuple_service`, `keyvalue_service` | single files `tuple_service.rs` and `keyvalue_service.rs` (plus `tuple_service/tests.rs`, `keyvalue_service/validate.rs`, `keyvalue_service/tests.rs`) |
| `workflow_service` | `service`, `grpc`, `definitions`, `executions` |
| `system_service` | `service`, `system_info`, `shutdown_status` |
| `host_metrics` (top level) | `HostMetricsSampler` (one per node, injected into `SystemServiceImpl`, `NodeServiceImpl` and `DashboardServiceImpl`; one long-lived `sysinfo` state, 2 s TTL cache, single-flight blocking-pool refresh; disk totals skip RAM-backed and read-only image filesystems, network totals skip loopback and software interfaces) and `build_system_metrics`, the single builder of `SystemMetrics`. Under the `test-support` feature (enabled by the node and dashboard dev-dependencies) `test_samplers()` builds the sampler pair every test node service is given. Unmeasurable fields stay unset; host values are system-scope only. See [Metrics: host system metrics](../../docs/metrics.md#host-system-metrics) |
| `process_group_service` | `state`, `service`, `grpc` |
| `firecracker_service` | `service`, `vm_state` |
| `application_service` | `service` (state, constructor, gRPC routing), `default_spec` (`create_default_application_spec`), `context` (tenant resolution of a deployment), `metrics` (bounded deploy/undeploy counters), `deploy` (WASM and native paths; validates the application id, name and version, and the spec's service links against the tenant), `undeploy` (validated id; the "stateless" cleanup runs only for the application manager's own `NotFound` and only for the caller's tenant), `status` (list and status) |
| `service_locator` | `locator` (state and constructors); `config` (node/security/runtime config, `is_auth_disabled`), `lifecycle` (shutdown flag, reminder dispatcher), `named_services` (name-keyed registry and its well-known helpers), `slots` (trait-object services), `node_resolution` (peer address resolution, gRPC transports), `fatal`, `storage`, `channels`, `trait_impl` (read side), `initializable` (registration side) |

### Service Wrappers

Service wrappers for registering services in `ServiceLocator`:

- `ActorServiceWrapper` (`actor_service/wrapper.rs`)

## Usage Examples

### Creating Services

```rust
use plexspaces_services::{ServiceLocator, ActorServiceImpl};
use std::sync::Arc;

// Create service locator
let service_locator = Arc::new(ServiceLocator::new());

// Create and register actor service
let actor_service = Arc::new(ActorServiceImpl::new(
    service_locator.clone(),
    "node1".to_string(),
));
service_locator.register_actor_service(actor_service.clone()).await;
```

### Using ServiceLocator in Services

```rust
use plexspaces_actor::ServiceLocator;
use std::sync::Arc;

pub struct MyService {
    service_locator: Arc<dyn ServiceLocator>,
}

impl MyService {
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }
    
    async fn do_work(&self) -> Result<(), Error> {
        // Get required services from ServiceLocator
        let actor_registry = self.service_locator.actor_registry().await?;
        let tuplespace = self.service_locator.tuplespace_provider().await?;
        
        // Use services...
        Ok(())
    }
}
```

## Design Principles

### No `Arc<dyn Any>` Types

All services use proper traits instead of `Arc<dyn Any>`:
- `WasmRuntimeTrait` for WASM module management (instantiation goes through the concrete `WasmRuntime`)
- `KeyValueStore` trait for key-value operations
- `LockManager` trait for distributed locks
- `MessageSender` trait for message sending

### Proto-First Design

Data models are defined in Protocol Buffers:
- `Lock`, `AcquireLockOptions`, `RenewLockOptions`, `ReleaseLockOptions` from proto
- Rust traits define behavior, proto defines data

### ServiceLocator-First Architecture

Services depend on `ServiceLocator`, not `Node`:
- Services get dependencies from `ServiceLocator`
- No direct `Node` dependencies
- Enables testing with mock `ServiceLocator`

## Features

### Optional Features

- **firecracker**: Enable Firecracker VM service support
  - Requires `plexspaces-firecracker` dependency
  - Adds the `FirecrackerVmServiceImpl` implementation

## Testing

```bash
# Run all service tests
cargo test -p plexspaces-services

# Run with firecracker feature
cargo test -p plexspaces-services --features firecracker
```

## Dependencies

This crate depends on:
- `plexspaces-actor`: Core types and traits
- `plexspaces-proto`: Protocol buffer definitions
- `plexspaces-application`: Application management
- `plexspaces-actor`: Actor types
- `plexspaces-tuplespace`: TupleSpace types
- `plexspaces-blob`: Blob storage types
- `plexspaces-workflow`: Workflow types
- `plexspaces-firecracker`: Firecracker VM types (optional)
- `tonic`: gRPC framework
- `tokio`: Async runtime

## Dependents

This crate is used by:
- `plexspaces-node`: Node uses services for gRPC endpoints
- All applications: Applications use services via `ServiceLocator`

## Migration Notes

### From Node-Based Services

A service that needs node capabilities depends on `Arc<dyn ServiceLocator>`, not `Arc<Node>`:
1. Accept `Arc<dyn ServiceLocator>` instead
2. Get required services from `ServiceLocator`
3. Use traits from `plexspaces-actor` for abstraction

### Example Migration

**Before**:
```rust
pub struct MyService {
    node: Arc<Node>,
}

impl MyService {
    pub fn new(node: Arc<Node>) -> Self {
        Self { node }
    }
}
```

**After**:
```rust
use plexspaces_actor::ServiceLocator;

pub struct MyService {
    service_locator: Arc<dyn ServiceLocator>,
}

impl MyService {
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }
}
```

## References

- [PlexSpaces Architecture](../../docs/architecture.md) - System design overview
- [Actor crate](../actor/README.md) - defines the `ServiceLocator` trait that `ServiceLocatorImpl` here implements
- Implementation: `crates/services/src/`
- Tests: `crates/services/src/` (unit tests)

