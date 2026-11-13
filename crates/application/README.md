# plexspaces-application

Application lifecycle for PlexSpaces (Erlang/OTP application model): the `Application` trait, the per-node `ApplicationManagerImpl`, the `SpecApplication` and `WasmApplication` implementations. The manager starts and stops applications in dependency order (`ApplicationSpec.dependencies`).

See [Architecture](../../docs/architecture.md), [Actor System: Applications](../../docs/actor-system.md#applications) and [Metrics](../../docs/metrics.md).

## Key components

| Item | Purpose |
|------|---------|
| `Application`, `ApplicationNode`, `ApplicationError` | The trait an application implements, the node capabilities it sees, and its error enum (`NotFound`, `StartupFailed`, ...). |
| `ApplicationManagerImpl` (`ApplicationManager`) | Registers, starts, stops, health-checks and unregisters the applications of a node; owns the application metrics. Implements the `plexspaces_actor::ApplicationManager` trait other crates reach it through. |
| `SpecApplication`, `WasmApplication` | Applications described by an `ApplicationSpec` (native supervisor tree) or backed by a WASM module. |
| `Application::settings()` -> `ApplicationSettings` | One borrowed struct: `dependencies` (names of the same-tenant applications that must run first) and `start_timeout`; `SpecApplication` and `WasmApplication` build it from the `ApplicationSpec` (`ApplicationSettings::from_spec`). The manager reads and validates it once, at registration. |
| `StartReport` (`application_manager`) | The result of `start_many`: one `StartOutcome` per application (`Started`, `SkippedRunning`, `Failed`, `RolledBack`, `RollbackFailed`, `NotAttempted`), grouped by dependency group. |
| `FailureCause` | Why an application is `Failed` (`StartFailed`, `CleanupFailed`, `StopFailed`, `Abandoned`); only `StartFailed` is started again by itself (`NotRestartable` otherwise). |
| `ApplicationManagerExt` | `get_application_spec` for specs of `SpecApplication` / `WasmApplication`. |

## Tenant isolation of the manager

Application names are unique per tenant, not per node. The manager's table is keyed by `(tenant, name)`, and so are the published gauge values:

- `register(ctx, app)` takes the tenant from the verified `RequestContext` (an empty tenant is a `ConfigError`); the same name can be registered once per tenant.
- Every method that names an application takes `&RequestContext` and uses `ctx.tenant_id()` as the tenant: `start`, `stop`, `health_check`, `unregister`, `update_metrics`, `merge_metrics`, `update_actor_count`, `update_supervisor_count`, `with_application`, `list_application_infos`, `get_application_spec`, and the trait methods `get_state`, `list_applications`, `get_application_info`, `get_application_metrics`, `merge_application_metrics`.
- An application of another tenant is `ApplicationError::NotFound(<the name asked for>)`: the error never names the owning tenant, and the introspection methods return `None` / an empty list. A context without a tenant (including the system scope) reaches no application.
- `start` and `unregister` also accept the `application_id` of a WASM application, searched among the caller's tenant's applications only.
- Node-internal operations without a request use stored keys: `stop_all` / `stop_running` stop every tenant's running applications in each application's own tenant, dependents before the applications they depend on and otherwise last registered first, and `application_count` counts across tenants for shutdown logging. `stop_running` returns a `StopReport { stopped, failures }`, so a shutdown counts the applications it actually stopped. `running_application_keys()` lists the `(tenant, name)` of every running application in that order without stopping anything, and `order_for_stop(keys)` reorders a caller's own list the same way; the node's shutdown uses them to give the applications its release config does not list the same per-application limit and by-name reporting as the listed ones. The node's release-config auto-start and shutdown derive the tenant from the application spec (`unauthenticated_deploy_tenant`).
- `resolve_key` finds a WASM application by its `application_id` through an index kept next to the table (`(tenant, application_id)` to key), not by scanning the tenant's applications; `health_check` resolves names like `start`, `stop` and `info`.

## Start and stop do not hold the table lock

A start or stop is a transition. Under the table lock the application moves from `Created` to `Starting` (or `Running` to `Stopping`) and the manager takes a handle to it; the lock is released, the application's `start()` / `stop()` runs on that handle, and the lock is taken again to record the result. A slow application therefore never blocks registering, listing, health checks or starting other applications, of its own or another tenant, and an application may call back into the manager from its `start()`.

- A second start or stop of an application that is already `Starting` or `Stopping` fails with `ApplicationError::InvalidState { application, state, expected }` (proto code `APPLICATION_ERROR_OTHER`); a stop of an application that is not running does nothing. `unregister` refuses an application that is running or in a transition.
- A guard settles the state on every exit that did not finish the transition: an early return before the application was called (no node context) restores the state it was in; a start or stop whose task panics leaves it `Failed`, since it may be half started or stopped. The result of a finished transition is recorded by the same guard, so the state is never left `Starting` or `Stopping`.
- `start`, `start_many` and `stop` run their batch in a task owned by the manager, so a caller that is dropped or times out does not abandon a start or skip a rollback or cascade; a panic in the task is an `ApplicationError::Other` for the caller.
- A start may begin from `Created`, `Stopped` or `Failed` (an application can start again after a rollback, a cascade or an undeploy of a dependency).
- The version and `application_id` shown by the info views are read at registration, so they do not wait for an in-flight start; `with_application` and `health_check` of a running application wait for the application's own transition, not for the table.
- Startup and shutdown publish `plexspaces_application_{startup,shutdown}_{total,duration_seconds,success_total,errors_total}` through one helper.
- Registration order is tracked, so applications without a dependency relation stop last registered first (the node's shutdown stops the release's applications in reverse order first, then these, and reorders the whole plan by dependency).
- A start is bounded by the application's `start_timeout` (`ApplicationSpec.start_timeout`; unset or 0 means `DEFAULT_START_TIMEOUT`, 60 s; at most `MAX_START_TIMEOUT`, 3600 s, validated at registration): a start that never returns times out with `ApplicationError::StartTimeout`. A start that fails or times out is followed by a best-effort `stop()` (at most 10 s) of the application, which is then `Failed`; applications must accept `stop()` after a failed `start()`. The limit applies to every start, plain ones included.

## Dependency ordering

`ApplicationSpec.dependencies` names applications of the same tenant; another tenant's application of that name never satisfies a dependency.

| Call | Behaviour |
|------|-----------|
| `start(ctx, name)` / `start_many(&[(ctx, name)])` | Starts the requested applications and, first, the dependencies that are not running, in dependency order (ties in declaration order), one at a time, each only after the previous one is `Running`. The requested applications are split into dependency groups, each validated and started on its own: `DependencyCycle(path)` or `MissingDependency { application, dependency }` start nothing of THAT group while the others start; `start_many` returns a `StartReport` per application and `start` its own error. Rollback is per group. Once shutdown is requested nothing starts (`ShuttingDown`) and starts in flight are cancelled (`wait_for_batches` waits for them). A failure or timeout stops the applications this call started (last started first, 30 s each and 60 s in all) and returns `StartAborted { application, cause, rolled_back, rollback_failed }` (`rollback_failed`: possibly still running); a call that covers one application returns its own error. A dependency another batch is starting is awaited, a running one is left alone. `start_many` skips targets that are already running; `start` of a running application is `InvalidState`. |
| `stop(ctx, name, timeout)` | Cascades: stops the running applications that depend on `name` (dependents first, then `name`) and returns the names it stopped in order. A failure stops the cascade with `StopAborted { application, cause, stopped }`; a call that covers one application returns its own error. The stop claim fails with `DependencyFailed` if a dependent is up. |
| `stop_all`, `stop_running`, `running_application_keys`, `order_for_stop` | The same stop order, for shutdown. |

The pure ordering (`post_order`, `dependents_first`) is in `application_manager/dependency_graph.rs`; which applications take part, the claim-time dependency check and the rollback are in `application_manager/dependencies.rs`. Design decisions (manager rather than node, sequential starts, cascade rather than refuse, constant start limit): [Detailed Design: Application dependencies](../../docs/detailed-design.md#application-dependencies).

Metrics (see [Metrics](../../docs/metrics.md)): lifecycle counters and gauges are labelled with the bounded `tenant_id` / `namespace` scope of `(tenant, name)`; two tenants deploying the same name get separate series.

## Source layout

`application_manager.rs` holds the module documentation and declarations; the implementation is split by concern under `application_manager/`:

| File | Content |
|------|---------|
| `state.rs` | `ApplicationManagerImpl`, the `(tenant, name)` key, node context, name resolution, `with_application` |
| `registration.rs` | `register` / `unregister` and their object-registry entries |
| `lifecycle.rs` | `start`, `stop`, `stop_all`, `stop_running`, `health_check`: the transition of one application; the transition guard and the lifecycle metrics helper |
| `dependencies.rs` | Dependency lookup, waiting for a dependency another batch starts, batch ownership (`run_owned`), stop cascade, `running_application_keys`, `order_for_stop` |
| `dependency_graph.rs` | Pure iterative depth-first ordering and cycle detection (`post_order`, `dependents_first`) and grouping (`connected_groups`) |
| `start_batch.rs` / `start_report.rs` | Batch start by dependency group, per-group rollback, and the per-application `StartReport` |
| `metrics.rs` | Stored metrics, tracked actor and supervisor counts, bounded gauges |
| `spec.rs` | Supervisor-tree counting from the declared spec |
| `introspection.rs` | Application info / metrics views and the `plexspaces_actor::ApplicationManager` impl |
| `tests/` | `registration`, `lifecycle`, `dependencies`, `info_and_metrics`, `tenant_isolation` (plus shared `support`) |

## Testing

```bash
cargo test -p plexspaces-application
```

Dependencies: `plexspaces-actor`, `plexspaces-common`, `plexspaces-proto`, `plexspaces-wasm-runtime`. Dependents: `plexspaces-node`, `plexspaces-services`.
