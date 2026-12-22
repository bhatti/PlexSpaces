# plexspaces-services

The gRPC service implementations of a node, plus the `ServiceLocator` that wires them together. The `node` crate decides which of them to mount; this crate holds the logic.

Why it is a separate crate: `actor` defines the `ServiceLocator` trait and `service-traits` holds the other service traits, so the implementations can live here without a cycle back into `node`. Services take a `ServiceLocator`, never a `Node`. See [Actor system](../../docs/actor-system.md) for the dependency map.

```mermaid
flowchart LR
  node["node: builds the gRPC server"] -->|"mounts"| M
  subgraph S["plexspaces-services"]
    M["mounted: Actor, TupleSpace, KeyValue, Pool, Task,<br/>ApplicationDeploy, Application, System, Metrics,<br/>ProcessGroup, Node, TracingControl, Dashboard,<br/>ServiceLink, ObjectRegistry, User"]
    N["not mounted: Workflow, Firecracker"]
    L["ServiceLocatorImpl + NodeRegistry (SWIM)"]
  end
  M --> L
  N -.-> L
  L --> T["service-traits / actor traits"]
```

Mounted on the node from other crates: `SchedulingService` (`scheduler`), `WasmRuntimeService` (`wasm-runtime`), `BlobService` (`blob`). The authoritative list, with protos and mount conditions, is the catalog in [docs/services.md](../../docs/services.md#service-catalog); the mount code is `crates/node/src/node/grpc_server.rs`.

## What lives where

| Path (`src/`) | What it is |
|---|---|
| `service_locator/` | `ServiceLocatorImpl`: typed slots for the node's services, plus `ClientsManager` for peer channels |
| `node_registry/` | Node membership: cache, persistence, SWIM probing and the gossip loop |
| `actor_service/` | Actor lifecycle, messaging, links, monitors, shard-group and collective calls |
| `application_service/` | Deploy, undeploy, list and status of applications |
| `node_service/` | Node registration, health, metrics snapshot, connect/disconnect |
| `process_group_service/`, `tuple_service/`, `keyvalue_service/`, `pool_service/`, `task_service.rs` | Thin gRPC front ends over the matching backends |
| `user_service/` | Users, tenants, API tokens, OIDC login |
| `object_registry_service.rs`, `service_link_service.rs` | Object registry and outbound service links |
| `metrics_service/`, `system_service/`, `tracing_control_service/`, `dashboard_service/` | Observability and admin |
| `workflow_service/`, `firecracker_service/` | Implemented, not mounted (Firecracker needs the `firecracker` feature) |
| `service_initialization.rs` | Registers the built-in facet factories at node start |
| `wasm_file_saver.rs` | Persists API-deployed apps under `<wasm_apps_directory>/<tenant>/<app id>/` |

## Rules a maintainer must keep

- **One context chokepoint per service.** Each service builds its `RequestContext` in one place and authorizes the final namespace there, plus every other namespace a request names, before any side effect. A caller with no `*`/admin grant and an empty namespace is `PERMISSION_DENIED`. Details: [Security](../../docs/security.md#namespace-authorization).
- **Deploy is origin-typed.** An API deploy needs the auth layer's marker. Its `seed_nodes` must be in `application_seed_node_allowlist` (system admins, the operator and auth-off nodes are exempt), and each `allowed_namespaces` extra must be covered by the deployer's grant. Undeploy checks every running dependent it would stop before stopping any. See [Application seed nodes](../../docs/security.md#application-seed-nodes).
- **Persisted apps** are written through temp file plus rename, from a serde struct, never string concatenation, and always record the owning tenant. See [Persisted Applications](../../docs/security.md#persisted-applications).
- **No `Arc<dyn Any>`.** Reach other services through `ServiceLocator` trait accessors.
- **Proto first.** Request and response types come from `plexspaces-proto`; add the RPC to the proto before the handler.

## Using the locator

```rust
use plexspaces_services::ServiceLocatorImpl;
use std::sync::Arc;

let locator = Arc::new(ServiceLocatorImpl::new());
locator.register_keyvalue_store(store.clone()).await;
let kv = locator.get_keyvalue_store().await;
```

## Features

| Feature | Effect |
|---|---|
| `sqlite-backend` (default) | SQLite for services that persist |
| `wasm` (default) | Deploys WASM modules (`plexspaces-wasm-runtime`); off, `Deploy` with a module answers `failed_precondition` |
| `postgres-backend`, `redis-backend`, `ddb-backend`, `kafka-backend` | Matching backends, forwarded to the crates that implement them |
| `firecracker` | Compiles `firecracker_service` and the `plexspaces-firecracker` dependency |
| `test-support` | In-memory actor registry for the `node_runner` test binary |

## Testing

```bash
cargo test -p plexspaces-services --lib
```

See [Testing](../../docs/testing.md#database-isolation) for database isolation in tests.

## Dependencies and dependents

Depends on `actor`, `application`, `service-traits`, `proto`, `common`, `facet`, `journaling`, `channel`, `keyvalue`, `tuplespace`, `blob`, `workflow`, `scheduler`, `wasm-runtime`, `http-client`, `elastic-pool`, `grpc-middleware`, `db` and, optionally, `firecracker`. Depended on by `node`, `dashboard` and `cli`; `actor` and `application` use it only in tests. It depends on `node` only as a dev-dependency (integration tests), never in normal code.

See also: [Services](../../docs/services.md), [Architecture](../../docs/architecture.md).
