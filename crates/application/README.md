# plexspaces-application

An **application** is a named group of actors with its own supervision tree, started and stopped as one unit. This crate has the `Application` trait, the per-node `ApplicationManagerImpl` that starts and stops applications in dependency order, and the two built-in kinds: `SpecApplication` (native tree) and `WasmApplication` (WASM module, see [WASM deployment](../../docs/wasm-deployment.md)).

New to the terms? See [Concepts](../../docs/concepts.md). How applications fit the actor system: [Actor System](../../docs/actor-system.md). Design and shutdown rules: [Detailed design](../../docs/detailed-design.md#application-lifecycle-and-node-shutdown).

```mermaid
stateDiagram-v2
    [*] --> Created: register
    Created --> Starting: start
    Stopped --> Starting: start
    Failed --> Starting: start
    Starting --> Running: ok
    Starting --> Failed: error or timeout, then best-effort stop
    Running --> Stopping: stop
    Stopping --> Stopped: ok
    Stopping --> Failed: error or timeout
    Running --> Failed: supervision tree lost a child for good
    Created --> [*]: unregister
    Stopped --> [*]: unregister
    Failed --> [*]: unregister
```

## Key types

| Type | What it is |
|------|------------|
| `Application` | Trait you implement: `start(node)`, `stop(limit)`, `health_check`, plus optional hooks. `ApplicationNode` is the small node interface it sees. |
| `ApplicationManagerImpl` | Registers, starts, stops, health-checks and unregisters applications; owns their metrics. Also implements `plexspaces_actor::ApplicationManager`, which is how other crates reach it. |
| `ApplicationSettings` | What the manager reads from the spec once, at registration: `dependencies`, `start_timeout`, `shutdown_timeout`, `restart_policy`. |
| `StartReport` / `StartOutcome` | Result of `start_many`: one outcome per application (`Started`, `SkippedRunning`, `Failed`, `RolledBack`, `RollbackFailed`, `NotAttempted`). |
| `FailureCause` | Why an application is `Failed`. Only `StartFailed` can be started again by itself. |
| `tree_assembly` | The one supervision-tree builder both kinds share. Child classes come only from the node's `BehaviorRegistry`; an unregistered class fails the start. |

## Rules worth knowing

- **Tenants.** Names are unique per tenant, not per node. The table is keyed by `(tenant, application_id)`, and every method takes a `&RequestContext`. Another tenant's application is `NotFound`, and the error never names its owner. A context with no tenant, the system scope included, reaches nothing.
- **Dependencies.** `ApplicationSpec.dependencies` names same-tenant applications. `start` first starts the ones not running, one at a time, in dependency order. A cycle or a missing dependency starts nothing of that group. A failed start rolls back what this call started. `stop` cascades: dependents stop first.
- **Start and stop do not hold the table lock.** The manager marks `Starting` or `Stopping`, releases the lock, runs the application, and records the result. A slow application never blocks registering, listing or other starts, and it may call back into the manager. The work runs in a task the manager owns, so a dropped caller cannot skip a rollback or a cascade.
- **Time limits are hard.** A start is bounded by `start_timeout` (default 60 s, at most 3600 s; checked at registration). A stop is cancelled at the caller's limit, never later, and the application ends `Failed` if it ignored the limit. Exceptions with no caller limit: `FAILED_START_CLEANUP_TIMEOUT` (10 s), `ROLLBACK_STOP_TIMEOUT` (30 s), `ROLLBACK_TOTAL_TIMEOUT` (60 s). `health_check` is bounded at 5 s and reads `Unhealthy` on expiry.
- **A failed start is followed by `stop()`.** Applications must accept `stop()` after a failed `start()`.
- **Unregister** claims the entry as `Stopping`, cleans up, then removes it. If the cleanup fails or the call is dropped the application is `Failed` with `CleanupFailed` (not startable, unregister can be retried). For WASM applications it returns the module hash so the caller can evict the compiled module.
- **Shutdown.** `stop_running` and `stop_all` stop every tenant's applications, each in its own tenant, dependents first, otherwise last registered first. `running_application_keys` and `order_for_stop` expose that order without stopping anything.
- **Deployed-code grant.** `WasmApplication::grant()` builds the `AppGrant` (required service links, allowed namespaces) used by every spawn path and every host call. `stop_actor` checks it before touching the factory, so a foreign namespace gets one fixed message whether or not the actor exists. See [Security](../../docs/security.md#namespaces-confine-api-callers-and-deployed-code).
- **Watching a WASM tree.** `subscribe_supervisor_events()` is an in-process broadcast of restarts, failed restarts and exhausted budgets. Events carry crash text, so they never leave the process or cross tenants. A subscriber that lags past `SUPERVISOR_EVENT_BUFFER` (256) loses the oldest events; nothing is replayed.

## Where the app spec file is parsed

Not here: `crates/node/src/wasm_apps_loader.rs` reads `app-config.toml`, the one spec file name for both hand-written apps and the file a deploy persists. It accepts strategies `one_for_one`, `one_for_all`, `rest_for_one` and child restart policies `permanent`, `transient`, `temporary` (default `one_for_one` and `permanent`); anything else is an error. See [WASM deployment](../../docs/wasm-deployment.md).

## Source layout

`application_manager.rs` has the module docs; the work is split under `application_manager/`:

| File | Content |
|------|---------|
| `state.rs`, `registration.rs` | The table and its key; `register` and `unregister` |
| `lifecycle.rs` | `start`, `stop`, `stop_all`, `stop_running`, `health_check`, the transition guard |
| `dependencies.rs`, `dependency_graph.rs` | Which applications take part, rollback, stop cascade; pure ordering and cycle detection |
| `start_batch.rs`, `start_report.rs` | Batch start per dependency group and its report |
| `metrics.rs`, `introspection.rs`, `spec.rs` | Metrics and gauges, info views, tree counting from the spec |

Metrics are labelled with the tenant and namespace, so two tenants with the same application name get separate series ([Metrics](../../docs/metrics.md)).

## Features

`wasm` (default) builds `WasmApplication` and `GuestDurability` over `plexspaces-wasm-runtime`. Without it only `SpecApplication` exists and `wasmtime` is not linked.

## Testing

```bash
cargo test -p plexspaces-application
```

Depends on `plexspaces-actor`, `-common`, `-proto`, `-wasm-runtime` (optional, feature `wasm`) and others (see `Cargo.toml`). Used by `plexspaces-node`, `-services` and `-dashboard`.
