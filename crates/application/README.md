# plexspaces-application

Application lifecycle for PlexSpaces (Erlang/OTP application model): the `Application` trait, the per-node `ApplicationManagerImpl`, the `SpecApplication` and `WasmApplication` implementations. The manager starts and stops applications in dependency order (`ApplicationSpec.dependencies`).

See [Architecture](../../docs/architecture.md), [Actor System: Applications](../../docs/actor-system.md#applications) and [Metrics](../../docs/metrics.md).

## Key components

| Item | Purpose |
|------|---------|
| `Application`, `ApplicationNode`, `ApplicationError` | The trait an application implements, the node capabilities it sees, and its error enum (`NotFound`, `StartupFailed`, ...). |
| `ApplicationManagerImpl` (`ApplicationManager`) | Registers, starts, stops, health-checks and unregisters the applications of a node; owns the application metrics. Implements the `plexspaces_actor::ApplicationManager` trait other crates reach it through. |
| `tree_assembly.rs` | The one supervision-tree builder both application kinds use (`TreeAssembly`; each kind supplies only `WorkerSpecs::worker_spec`). `Application::tree_failure()` exposes the root's failure latch; the manager restarts an application whose tree lost a child for good within its `ApplicationSpec.restart_policy` budget, else ends it `Failed` (`FailureCause::TreeFailed`). |
| `SpecApplication`, `WasmApplication` | Applications described by an `ApplicationSpec` (native supervisor tree) or backed by a WASM module. Child classes come only from the node `BehaviorRegistry`; a child whose class nobody registered fails the start. |
| `Application::settings()` -> `ApplicationSettings` | One borrowed struct: `dependencies` (names of the same-tenant applications that must run first), `start_timeout`,
`shutdown_timeout` and `restart_policy`; `SpecApplication` and `WasmApplication` build it from the `ApplicationSpec` (`ApplicationSettings::from_spec`). The manager reads and validates it once, at registration. |
| `StartReport` (`application_manager`) | The result of `start_many`: one `StartOutcome` per application (`Started`, `SkippedRunning`, `Failed`, `RolledBack`, `RollbackFailed`, `NotAttempted`), grouped by dependency group. |
| `FailureCause` | Why an application is `Failed` (`StartFailed`, `CleanupFailed`, `StopFailed`, `Abandoned`, `TreeFailed`: a running application's supervision tree lost a child for good); only `StartFailed` is started again by itself (`NotRestartable` otherwise). |
| `ApplicationManagerExt` | `get_application_spec` for specs of `SpecApplication` / `WasmApplication`. |

## Deployed-code grant

`WasmApplication::grant()` builds the `plexspaces_common::AppGrant` of an application from its spec (`required_service_links` and `allowed_namespaces`, the latter also as `allowed_namespaces()`) and hands it to every spawn path and to `ActorServiceMessageSender::new`. The sender builds the context of each host call with `RequestContext::deployed_code`: the application's tenant, the calling actor's namespace and the declared extras; `stop_actor` checks the grant before it asks the factory, so a foreign namespace gets the one fixed message whether or not the actor exists. See [Security](../../docs/security.md#namespaces-confine-api-callers-and-deployed-code).

## Observing a WASM application's supervisor

`WasmApplication::subscribe_supervisor_events()` is a broadcast of the root supervisor's events (restarts, failed restarts, exhausted budgets) and `supervised_children()` lists the children with their restart counts. The supervisor hands out one event receiver, so the application owns it and fans it out; a subscriber that lags past `SUPERVISOR_EVENT_BUFFER` loses the oldest events instead of slowing the supervisor, and events before subscribing are not replayed. An event carries the crash text of its child, so it is delivered only to in-process subscribers of that application and is never forwarded across tenants (no gRPC or node-to-node path carries `SupervisorEvent`). Rejected: returning the supervisor itself (callers could stop or restart children behind the application's back).

## Tenant isolation of the manager

Application names are unique per tenant, not per node. The manager's table is keyed by `(tenant, name)`, and so are the published gauge values:

- `register(ctx, app)` takes the tenant from the verified `RequestContext` (an empty tenant is a `ConfigError`); the same name can be registered once per tenant.
- Every method that names an application takes `&RequestContext` and uses `ctx.tenant_id()` as the tenant: `start`, `stop`, `health_check`, `unregister`, `update_metrics`, `merge_metrics`, `update_actor_count`, `update_supervisor_count`, `with_application`, `list_application_infos`, `get_application_spec`, and the trait methods `get_state`, `list_applications`, `get_application_info`, `get_application_metrics`, `merge_application_metrics`.
- An application of another tenant is `ApplicationError::NotFound(<the name asked for>)`: the error never names the owning tenant, and the introspection methods return `None` / an empty list. A context without a tenant (including the system scope) reaches no application.
- An application is its `application_id`: the table has one key, `(tenant, application_id)`, a WASM application is registered under its id, and the manager has no alias lookup by name (see [Detailed design: Application identity](../../docs/detailed-design.md#application-identity)).
- Node-internal operations without a request use stored keys: `stop_all` / `stop_running` stop every tenant's running applications in each application's own tenant, dependents before the applications they depend on and otherwise last registered first, and `application_count` counts across tenants for shutdown logging. `stop_running` returns a `ApplicationStopReport { stopped, failures }`, so a shutdown counts the applications it actually stopped. `running_application_keys()` lists the `(tenant, name)` of every running application in that order without stopping anything, and `order_for_stop(keys)` reorders a caller's own list the same way; the node's shutdown uses them to give the applications its release config does not list the same per-application limit and by-name reporting as the listed ones. The node's release-config auto-start and shutdown derive the tenant from the application spec (`unauthenticated_deploy_tenant`).
- `unregister` claims the entry as `Stopping` under the table lock, cleans up, removes the registry row and only then removes the entry; once the cleanup began, a guard leaves the application `Failed` with `CleanupFailed` (not restartable, unregister allowed) when the cleanup or the registry removal fails or the call is dropped, so the unregister can be retried and a half-cleaned application never looks startable. A spec child whose behavior class nobody registered in the `ServiceLocator`'s registry fails `start` and the error names the class.

## Start and stop do not hold the table lock

The limit a caller declares is a hard upper bound. `Application::stop(limit)` takes the graceful budget: the manager keeps `force_stop_allowance(limit)` (a fifth of the limit, at most 5 s) for the application's force-stop and passes the rest of what is left of the caller's timeout, `WasmApplication` turns it into one deadline for its supervision tree (`Supervisor::shutdown_by`: each child waits at most its own timeout or what is left, then is force-stopped) and `SpecApplication` into one deadline for its own supervision tree (a root `Supervisor` over the spec's children, with `role: "supervisor"` children as child supervisors; a failed child is restarted from its registered class), then stops what the tree left in reverse spawn order, and no application, undeploy or node-shutdown caller adds a time constant of its own. The manager cancels the future at the declared limit, so an application that ignores its limit is force-stopped there and ends `Failed`, never `Stopping`; the real bound is never longer than the declared limit (rejected: a cancel at `limit + 5 s`). The deliberate exceptions are `FAILED_START_CLEANUP_TIMEOUT`, `ROLLBACK_STOP_TIMEOUT` and `ROLLBACK_TOTAL_TIMEOUT` (paths with no caller limit). See [Application shutdown](../../docs/detailed-design.md#application-shutdown).

A start or stop is a transition. Under the table lock the application moves from `Created` to `Starting` (or `Running` to `Stopping`) and the manager takes a handle to it; the lock is released, the application's `start()` / `stop()` runs on that handle, and the lock is taken again to record the result. A slow application therefore never blocks registering, listing, health checks or starting other applications, of its own or another tenant, and an application may call back into the manager from its `start()`.

- A second start or stop of an application that is already `Starting` or `Stopping` fails with `ApplicationError::InvalidState { application, state, expected }` (proto code `APPLICATION_ERROR_OTHER`); the manager's stop of an application that is not running does nothing, while `Application::stop` on one that is not running returns `InvalidState { state: Stopped, expected: Running }`. `unregister` refuses an application that is running or in a transition.
- A guard settles the state on every exit that did not finish the transition: an early return before the application was called (no node context) restores the state it was in; a start or stop whose task panics leaves it `Failed`, since it may be half started or stopped. The result of a finished transition is recorded by the same guard, so the state is never left `Starting` or `Stopping`.
- `start`, `start_many` and `stop` run their batch in a task owned by the manager, so a caller that is dropped or times out does not abandon a start or skip a rollback or cascade; a panic in the task is an `ApplicationError::LifecycleTaskFailed` for the caller, and a manager without a node context refuses a start with `NodeContextNotSet`.
- A start may begin from `Created`, `Stopped` or `Failed` (an application can start again after a rollback, a cascade or an undeploy of a dependency).
- The version and `application_id` shown by the info views are read at registration, so they do not wait for an in-flight start; `with_application` and `health_check` of a running application wait for the application's own transition, not for the table; `health_check` is bounded at 5 s (lock wait included) and reads `Unhealthy` on expiry.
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
| `state.rs` | `ApplicationManagerImpl`, the `(tenant, application_id)` key, node context, `with_application` |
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
