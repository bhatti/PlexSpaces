# plexspaces-node

The node: one process that owns the actor registry, every service, the gRPC/HTTP/WebSocket
listeners, auth and the lifecycle (start, ready, graceful shutdown). Everything else in the
workspace is a part this crate wires together. New to the terms? See [concepts](../../docs/concepts.md).

## Where it fits

```mermaid
flowchart TD
  CLI["plexspaces start (crates/cli)"] --> N
  SDK["plexspaces-sdk NodeBuilder"] --> N
  N["Node (this crate)"] --> SL["ServiceLocatorImpl (services)"]
  N --> AR["ActorRegistry (actor)"]
  N --> APP["ApplicationManager (application)"]
  N --> G["gRPC server + auth layers"]
  N --> H["HTTP routes, /ws, /metrics, blob REST"]
  SL --> SV["services: actor, node, workflow, keyvalue, ..."]
  G --> SV
```

`node` sits near the top of the stack and depends on most crates (see `Cargo.toml`).
Dependents: `plexspaces-cli`, the SDK's `node` feature and the root package; `actor`,
`application`, `dashboard`, `journaling` and `services` use it only in tests.

## Start and stop

Order matters and is fixed in `src/node/start.rs`: node token source and unsafe-auth refusal,
registration in the `NodeRegistry`, health service, access policy for every gRPC service,
WASM applications, then ready once every listener is bound (`Node::wait_ready`).

Shutdown (`src/node/shutdown.rs`) runs five stages: `prepare`, `quiesce` (NOT_SERVING first, so
a load balancer sees the node leave before the port closes), `drain` (in-flight requests, at
most `grpc_drain_timeout_seconds`), `applications` (workflow runs, then apps, then pools, within
`grace_period_seconds`), `teardown`.

## Build a node in code

```rust,ignore
use plexspaces_sdk::NodeBuilder;

let node = NodeBuilder::new("my-node")
    .with_listen_addr("127.0.0.1:8000")
    .with_in_memory_backends()     // tests; apps pick sqlite/postgres/redis
    .with_auth_disabled()          // local only
    .build_started()               // build + start; `build()` does not start
    .await;
```

`NodeBuilder` (`src/node_builder.rs`) also has `with_*_backends`, `with_release_spec`, cluster
and thin-session limits. Real deployments use the CLI and a release file.

## Release config

`ConfigLoader::load_release_spec` reads the YAML release file, substitutes `${VAR}` and
`${VAR:-default}`, and rejects secrets written in the file (they must be env vars). Top-level
keys: `name`, `version`, `node` (`id`, `listen_addr`, `cluster_seed_nodes`, `blob_http_port`,
thin-session caps), `runtime` (`grpc`, `health`, `security`, `blob`, `db`, `*_provider`,
`workflow_runner`, `pools`, `outbox`, `tasks`, `secrets`, `service_links`, `wasm_apps_directory`),
`system_applications`, `applications`, `env`, `shutdown`. Keys and defaults:
[installation](../../docs/installation.md); auth keys: [security](../../docs/security.md).
`ConfigBootstrap` is a separate, simpler loader (env, then `release.toml`, then `Default`) for
application config types.

## What lives where

| Area | Files |
|------|-------|
| Node type, lifecycle | `src/node/` (`start`, `shutdown`, `readiness`, `initialization`, `registration`) |
| gRPC server and layers | `src/node/grpc_*`, `grpc_auth.rs`, `failed_auth_limiter.rs`, `grpc_request_limit.rs` |
| HTTP bridge and gate | `src/http_routes/` (actors, nodes, deploy, auth, admin, `ws`), `http_gateway.rs`, `http_jwt.rs` |
| Route policy | `route_tables.rs`, `http_routes/policy_gate.rs`, `namespace_gate.rs` |
| Clustering and WebSocket | `cluster.rs`, `ws_registry.rs`, `ws_transport_client.rs`, `grpc_client.rs` |
| Health and readiness | `src/health/`, `standard_health_service.rs`, `external_dependency_checkers.rs` |
| Config | `src/config/` (`yaml`, `convert`, `loader`, `bootstrap`) |
| Apps, WASM, blob | `wasm_apps_loader.rs`, `node/app_deploy.rs`, `blob_startup.rs`, `blob_http_router.rs` |

## Rules worth knowing

- **Reserved tenant names** (`plexspaces_common::RESERVED_TENANT_NAMES`) are refused wherever a
  tenant is claimed or stored from outside. A stored tenant row with a reserved name makes the
  node refuse to start; the operator renames or deletes it. See
  [security](../../docs/security.md#reserved-tenant-names).
- **Every gRPC method needs a policy row** before the server is built, and every HTTP route that
  mirrors a gRPC method calls the same gate (`authorize_caller`), so the two cannot drift.
- **Failure detection**: each node heartbeats to the object registry every
  `heartbeat_interval_ms`. A registration silent for three intervals is stale, and the live node
  next to it in the sorted ring records one miss per interval; after `max_heartbeat_failures`
  the registry marks it and its objects `DEAD`. Thin nodes are not probed.

## Features

| Feature | Effect |
|---------|--------|
| `dashboard` (default) | Mounts the web dashboard |
| `wasm` (default) | Hosts guest applications: the WASM runtime, its gRPC service, module deploy and the apps-directory auto-deploy. Off, the node links no `wasmtime`; a module deploy answers `failed_precondition` and a configured `wasm_apps_directory` is logged and ignored |
| `firecracker` | Links the VM crate and builds the Firecracker service (partial, see [crates/firecracker](../firecracker/README.md)) |
| `ddb-backend` | DynamoDB backends for services (workflow storage today) |

## Testing and docs

`cargo test -p plexspaces-node --lib`; integration tests are in `tests/`. Docs:
[architecture](../../docs/architecture.md), [actor system](../../docs/actor-system.md),
[installation](../../docs/installation.md), [security](../../docs/security.md),
[metrics](../../docs/metrics.md), [websocket](../../docs/websocket.md).
