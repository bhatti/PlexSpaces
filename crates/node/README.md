# Node - Node Management and Distribution

**Purpose**: Provides location transparency and distribution capabilities, inspired by Erlang's node system but elevated for modern needs.

## Overview

The Node crate is the central infrastructure layer that hosts actors, manages distribution, and provides all system services. It implements the Erlang/OTP node concept with modern enhancements.

### Architecture Context

In PlexSpaces (following Erlang/OTP principles):
- **Node** = Infrastructure layer (gRPC, actor registry, remoting, health checks)
- **Application** = Business logic layer (supervision trees, workers, domain actors)
- **Release** = Docker image with Node binary as entry point

## Source Layout

`plexspaces_node::Node`, `NodeId`, `NodeError`, `NodeBuilder` and the other public items are
re-exported from `src/lib.rs`. `Node` itself lives in `src/node/`, where `definition.rs` holds
the struct and every other module adds one concern to it as an `impl Node` block.

| Path | Concern |
|---|---|
| `src/node/mod.rs` | Module docs, declarations and re-exports only |
| `src/node/definition.rs` | `Node` struct, constructors, plain accessors, `spawn` |
| `src/node/types.rs`, `error.rs` | `NodeId`, `ActorLocation`, `MonitorRef`; `NodeError` |
| `src/node/config.rs`, `release.rs` | `NodeConfig` defaults and derived ports; `ReleaseSpec` access, shared database config |
| `src/node/initialization.rs` | `initialize_services`: effective `NodeConfig`, `ServiceLocator` population, WASM runtime |
| `src/node/auth.rs` | Authentication snapshot, node token source, startup validation |
| `src/node/start.rs` | `Node::start`: the ordered startup steps, shutdown signal, serving; a shutdown requested while starting cancels the startup |
| `src/node/readiness.rs` | `Node::wait_ready` and the startup state (`Starting`, `Ready`, `Ended(reason)`) behind it |
| `src/node/registration.rs` | NodeRegistry registration, peer address lookup, seed-node connection |
| `src/node/grpc_services.rs` | Creation of the gRPC service implementations (health, metrics, node, application, ...) |
| `src/node/grpc_server.rs` | Registration on the single-port server, user service, access-policy check, auth guard |
| `src/node/http_assembly.rs` | HTTP routes, WebSocket transport clients, HTTP auth middleware |
| `src/node/dashboard.rs` | Dashboard service instances (`dashboard` feature) |
| `src/node/scheduling.rs` | Scheduler state store, background scheduler, task router |
| `src/node/blob.rs` | Blob service and blob REST endpoints |
| `src/node/app_deploy.rs` | Release `auto_start` applications (one dependency-ordered `start_many`) and background WASM auto-deploy |
| `src/node/heartbeat.rs`, `background.rs` | Heartbeat tick and stale-registration scan (own task, one scan per heartbeat interval, one elected recorder per stale peer); periodic tasks (heartbeat, stale scan, liveness, GC, idle passivation) |
| `src/node/metrics.rs` | `NodeMetrics` and node capacity |
| `src/node/monitoring.rs` | Actor monitors, links, lifecycle subscriptions |
| `src/node/shutdown.rs` | Graceful shutdown stages, run once per node; unregisters only the local node, never the peers sharing the registry |
| `src/node/shutdown_budget.rs` | `ShutdownBudget`: the deadlines of one shutdown (global, grace, drain), and the startup warnings for risky limits |
| `src/node/in_flight_layer.rs` | One layer around the final gRPC + HTTP router that counts the requests being handled (a request is counted while its handler runs, so streams are not); the shutdown drain waits for the count and readiness reads it as the queue depth |
| `src/http_serve.rs` | The node's accept loop (hyper-util): connection cap, TLS handshake and head deadlines, graceful drain; connection tasks are owned by the loop and aborted when it is dropped |
| `src/node/tls_reload.rs` | Reloads the inbound TLS certificate, key and CRLs when their files change (`plexspaces_inbound_tls_reload_total`) |
| `src/node/traits.rs` | `ApplicationNode` and `Service` implementations for `Node` |
| `src/node/tests/` | Unit tests, grouped by concern (`support.rs` holds shared helpers) |
| `src/namespace_gate.rs` | Guard tests (test builds only): where every gRPC method authorizes its namespace, checked against the parsed sources (`syn`) and the proto descriptor set; see [Security](../../docs/security.md) "Namespace authorization guard" |
| `src/route_tables.rs` | Guard tests (test builds only): the dashboard route table against its live router, the gateway's default deny and the source tree (the blob table is checked against its live router in `src/blob_http_router.rs`); the source-tree helpers are `plexspaces_test_utils::source_scan` |
| `src/http_routes/policy_gate.rs` | The HTTP route table: each route's gRPC counterpart and where its namespace is authorized (`HttpNs`) |

Other modules in `src/` (`node_builder`, `grpc_auth`, `http_gateway`, `http_routes/`, `health/`,
`config/`, ...) are unchanged and documented in their own module docs.

## Key Components

### Node

Main node structure managing all system services:

```rust
pub struct Node {
    id: NodeId,
    service_locator: Arc<ServiceLocator>,  // Centralized service registration
    config: NodeConfig,
    // ... other fields ...
}
```

**Note**: Actor-related data (instances, facets, monitors, links, etc.) lives in `ActorRegistry`
(accessed via `ServiceLocator`) for separation of concerns and encapsulation. The `Node` does not
expose internal actor storage maps.

**ServiceLocator Integration**: The `Node` creates and manages a `ServiceLocator` that registers core services (`ActorRegistry`, `ReplyWaiterRegistry`) and provides gRPC client caching for remote node communication. This enables efficient connection reuse across all `ActorRef`s.

### NodeBuilder

Fluent API for creating nodes:

```rust
let node = NodeBuilder::new("my-node")
    .with_listen_addr("0.0.0.0:9000")
    .with_max_connections(200)
    .with_heartbeat_interval_ms(10000)
    .build()
    .await;
```

### ConfigBootstrap

Erlang/OTP-inspired loading of an application's own settings (any `DeserializeOwned + Default`
type; not the node's `ReleaseSpec`): environment variables over `release.toml` (current directory,
or the file named by `APP_CONFIG_PATH`) over defaults.

```rust
let config: MyAppConfig = ConfigBootstrap::load()?;
```

### CoordinationComputeTracker

Performance metrics tracking:

```rust
let mut tracker = CoordinationComputeTracker::new("operation-name".to_string());
tracker.start_coordinate();
// ... coordination work ...
tracker.end_coordinate();
let report = tracker.finalize();
```

## Services

### gRPC Services

All gRPC services are implemented in the `plexspaces-services` crate:

- **ActorService**: Remote actor communication (`plexspaces-services::actor_service`)
- **ApplicationDeployService**: Admin-only `DeployApplication`, the one method with a module-sized decode limit besides `WasmRuntimeService` (`plexspaces-services::application_service`)
- **ApplicationService**: Application undeploy, status and listing, standard 5 MiB limit (`plexspaces-services::application_service`)
- **HealthService**: Health checks for Kubernetes probes (`plexspaces-actor::health_service`); the node adds `StandardHealthServiceImpl` (`grpc.health.v1`), whose whole-node status comes from `PlexSpacesHealthReporter::overall_serving_status()`. `Check` and `Watch` understand the service names `liveness`, `readiness` and `startup` besides the empty whole-node name (`HealthSnapshot::status_of`; the shipped probes use them). `Check` counts as a probe in `plexspaces_node_{liveness,readiness}_checks_total` (`source="probe"`; `liveness` and `readiness` count one of their kind, the empty name both, `startup` none). `Watch` is push-based: it follows `PlexSpacesHealthReporter::subscribe()`, sends the current status first and then only changes, ends after a final `NOT_SERVING` when the node shuts down, drops a watcher that does not read within 30 s, and counts nothing. `Node::start` registers every readiness checker first and then runs the reporter's evaluator (`run_evaluator()`, `source="background"`) as the `health_evaluator` task (registration does not wake it), and `shutdown` stops it after the final `NOT_SERVING` is published (see [metrics](../../docs/metrics.md), [security](../../docs/security.md))
- **SystemService**: System information and statistics (`plexspaces-services::system_service`). `Shutdown` starts the node's single-flight shutdown in the background through `Node`'s implementation of `plexspaces_service_traits::NodeShutdown` and answers `accepted` at once ([Detailed design](../../docs/detailed-design.md#in-flight-requests-and-the-drain))
- **TupleSpaceService**: Distributed TupleSpace operations (`plexspaces-services::tuple_service`)
- **BlobService**: Blob storage operations (`plexspaces-services::blob_service`)
- **WorkflowService**: Workflow orchestration (`plexspaces-services::workflow_service`)
- **MetricsService**: Metrics collection and export (`plexspaces-services::metrics_service`)
- **FirecrackerService**: Firecracker VM management (`plexspaces-services::firecracker_service`); not built or registered by the node

**Note**: Services are accessed via `ServiceLocator` and don't depend directly on `Node`. This design eliminates circular dependencies and enables better testability. See [Services Crate README](../services/README.md) for details.

### gRPC authentication

With auth enabled, `grpc_auth` guards every gRPC and gRPC-Web service:

- **Policy table** (`policy_for`): every method is classified (`Member`, `TenantAdmin`, `SystemOnly`, plus peer-node `Internal`/`Delegated`); unlisted methods are denied and `Node::start` fails if a registered service has no entry.
- **Users** present exactly one `Authorization: Bearer` JWT (no cookie); identity headers are re-stamped from the claims.
- **Peer nodes** present a node token and state a call kind; internal calls get the system scope on enumerated methods, delegated calls get the client's tenant and are never admin. The system scope rests on a typed proof, the `AuthenticatedNodeCall` request extension that only this layer inserts (it removes any it finds first); header combinations such as `x-node-caller` plus `x-admin` never grant it.
- **One auth snapshot**: `Node::start` registers the release's security config, then decides whether auth is enabled once and freezes it in the service locator (`freeze_auth_disabled`); the layer, the HTTP gateway and every handler read that value, never the environment again.
- **Revocation fails closed**: an API token (`jti`) whose revocation status cannot be determined (lookup error, or no revocation list because the user database was down at startup) is refused with `503`/`UNAVAILABLE`. Lookups go through `RevocationCachingTokenRepository` (5 s TTL, bounded, injected clock).
- **Policy classes** are tested with both denials and intended ALLOWs for member, tenant admin, internal and delegated node callers; the table is checked against a started node (`every_classified_method_exists_on_the_real_server`), not against generated source. `UpdateUser` and `RecordMetric` are `Member` (the handlers enforce owner-or-admin and per-tenant caps); `SetUserGrants` (roles, groups, allowed namespaces) is `TenantAdmin`; `GetOrCreateByEmail` is closed to all remote callers.
- **Startup**: with auth on, `Node::start` requires a persistent JWT key and, when `cluster_seed_nodes` is non-empty, either outbound TLS (`PLEXSPACES_MTLS_*`; with TLS configured the connection manager dials `https://` whatever scheme the stored peer address has, and the startup log's `mtls_outbound` reports what the manager really uses) or `allow_insecure_node_transport: true` (development only; the node token then goes to `cluster_seed_nodes` only), and installs the node token source before any outbound call. A node without seed nodes is exempt from the TLS/opt-in rule (it never sends a node token; the interceptor stays fail-closed). With auth **off**, a node that listens on a non-loopback address refuses to start unless `allow_unauthenticated_public_bind` (or `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`) is set, in which case it logs a warning; a loopback bind is always allowed (`src/node/auth.rs`).
- **Failed-auth limiter** (`failed_auth_limiter.rs`): one outermost layer counts bad-signature, bad-format and revoked tokens per client address (10 per 60 s, plus 100 per IPv6 /48; 10,000 networks, node-local; session-cookie failures are not counted, failed OIDC callbacks are) and answers an address at its limit with 429 / `ResourceExhausted` before the token is read; undecided requests are bounded to 64 in flight per IPv4 address or IPv6 /64, and a slot is released when the auth layer reports its decision (`AuthDecision` / `AuthDecisionSink`), not when the response ends; a request cancelled before its decision is not counted as a failure; loopback is exempt, `X-Forwarded-For` is read only from `runtime.security.trusted_proxies` (see [Security](../../docs/security.md#failed-auth-limiter)).
- `grpc.health.v1.Health/Check` is open; `Watch` needs a token and is capped (64 per node, 8 per tenant).
- **Stream lifetime**: every authenticated streaming response (`STREAMING_METHODS`) is wrapped by `grpc_stream_expiry` so a stream ends with `UNAUTHENTICATED` at the `exp` of the token that opened it (timer per stream, time from the injected `Clock` held in `GrpcAuthState`; a huge `exp` is capped at 30 years instead of overflowing). Unary responses are not wrapped, but any call with an already-expired credential is refused.
- **Namespace grant**: after the `x-namespace` syntax check, a user whose token does not reach the header namespace is refused with `PermissionDenied` (metric reason `namespace_denied`; the message never lists the grant), and the layer stamps `x-allowed-namespaces` from the claims; a `delegated` node call is stamped `*` after any forged value is removed, an `internal` call carries none. The HTTP middleware (`check_request_namespaces`, also run by the blob router) does the same for the `x-namespace` header and the `/api/v1/actors/{namespace}/{type}` path with 403; the actor ask/tell/stop routes refuse a decoded path segment containing `/` (400) and derive the stop context with `derive_in_namespace`; the HTTP-to-gRPC bridges forward the verified identity and namespace with `forward_identity` (see [Security](../../docs/security.md#namespace-authorization)).
- **Identity headers**: an `internal` node call's `x-namespace` is validated like every other caller's, and a delegated call's `x-user-id` must be a single printable-ASCII value of at most 256 bytes.
- **HTTP**: `GET /metrics` needs a bearer token with auth on and returns only the caller's tenant series; `GET /api/v1/nodes` and the `/api/v1/admin/tracing/*` routes are closed to user tokens (same as their `SystemOnly` gRPC methods), and `GET /api/v1/auth/users` and `/tenants` need a tenant admin (same as `ListUsers` and `ListTenants`); one gate, `http_routes::policy_gate`, applies each gRPC policy row to its HTTP route. The `Authorization` header is capped at 8 KB on both surfaces.
- **CORS**: `runtime.grpc.cors_allowed_origins` in the release config lists the browser origins allowed to call the HTTP routes and gRPC-Web; empty (default) means same-origin only. The same list is checked against `Origin` on the WebSocket upgrade (`/ws`): no `Origin` is allowed, an `Origin` equal to the request `Host` is allowed, anything else is a 403. Each entry must be `http(s)://host[:port]` with no path or trailing slash (`null` is refused); `*` may not be mixed with other entries; `x-namespace` and `x-accept-content-transfer-encoding` are allowed request headers.
- **Public HTTP routes** are default deny: only the `Public` rows of the route tables (`NODE_PUBLIC_ROUTES` in `http_gateway.rs`: JWKS, `POST /api/v1/auth/logout`, the OIDC login and callback, `/apps/*`; and the dashboard's `DASHBOARD_HTTP_ROUTES`: the landing page, pages and assets) skip authentication, matched by the registered pattern exactly, never by prefix; the gateway has no `/health` or `/ready` route. `/apps/*` responses are sandboxed (`Content-Security-Policy: sandbox allow-scripts`).
- **Policy**: `GetNodeCapacity`/`ListNodeCapacities` are `SystemOnly` + `Internal` and `MetricsService.GetMetrics` is `SystemOnly` + `InternalOrDelegated`, matching the proofs their handlers require.

Details and the trust-model tables: [Security](../../docs/security.md#grpc-authentication-nodegrpc_auth).

### gRPC compression

`runtime.grpc.compression` (`off` default, `accept_only`, `enabled`; gzip or zstd) is read once in `Node::start`. Every registered service is built with `plexspaces_actor::grpc_server!`, and the node-to-node clients (`GrpcConnectionManager`, built in `plexspaces-services` from the same setting) with `grpc_client!`. `tests/suite/grpc_compression_startup_tests.rs` starts a node and checks that every service in the `grpc_auth` policy table accepts compressed requests. See [Installation: gRPC compression](../../docs/installation.md#grpc-compression).

### Persisted WASM applications

`wasm_apps_loader` reads `<wasm_apps_directory>/<tenant>/<application_id>/{app.wasm, application-spec.toml}` on startup and registers each application under its tenant directory (a spec naming a different `tenant_id` is rejected; invalid names and symlinks are skipped) and then starts all of them in one dependency-ordered batch (`dependencies = [...]` and `start_timeout_seconds` in `app-config.toml`; directory order does not matter). Each dependency group starts or rolls back on its own: an application that fails to register, a cycle or a missing dependency takes out only its group. The run returns a per-application `LoaderReport`, counts outcomes in `plexspaces_node_wasm_apps_loader_apps_total`, and makes the node report degraded health (non-critical readiness checker `wasm-apps-loader`) while applications are not running; a second run starts what is registered and not running. See [Application dependencies](../../docs/detailed-design.md#application-dependencies). Only the tenant layout is read: an application directly under `<wasm_apps_directory>/<application_id>/` is not loaded and not migrated, so keep it in its tenant directory or redeploy it. The HTTP deploy route (`http_routes/deploy_routes.rs`) authenticates before reading the upload, validates the id with `plexspaces_common::validate_application_id`, answers `400` for an `app-config.toml` that does not parse, and keeps static files under the tenant's application directory. See [Security: Persisted Applications](../../docs/security.md#persisted-applications). The `allowed_namespaces` key (extra namespaces of the application's own tenant its code may message and spawn in; explicit names, no `*`) is read by the same parser from `app-config.toml` and from a release-YAML `applications:` entry; an operator-owned spec may name any namespace of its tenant, an API deploy only those the deployer's grant covers ([Security](../../docs/security.md#namespaces-confine-api-callers-and-deployed-code)). The apps-directory loader registers through `ApplicationServiceImpl::register_wasm_deployment(tenant, request)`, the typed operator path; the `DeployApplication` RPC (service `ApplicationDeployService`) requires the auth-layer marker.

### Application Management

Erlang/OTP-style application lifecycle. The node holds an `ApplicationManager`
(`plexspaces_application`; `register`, `start`, `stop`, `start_many`, all taking the caller's
`RequestContext`); it is reached through `node.service_locator().application_manager()` for
state and listing, and driven by the `ApplicationDeployService` and `ApplicationService` gRPC APIs, the CLI and the release's
`auto_start` list.

### WASM Application Deployment

Deploy WASM modules as applications with `plexspaces deploy --wasm app.wasm ...`
([CLI reference](../../docs/cli.md#deploy-application)) or `POST /api/v1/applications/deploy`
(`http_routes/deploy_routes.rs`); the node also loads persisted applications at startup (see
above).

### Node failure detection

Every node publishes a heartbeat to the object registry once per `heartbeat_interval_ms` and
runs a stale scan on its own task, once per interval. A node registration silent for three
intervals is stale; from then on one missed heartbeat is recorded against it per interval, and
the registry marks it DEAD (and every object it hosted) after `max_heartbeat_failures`
recorded misses. All nodes scan, so exactly one must record each miss: the live node that
follows the stale one in the sorted ring of live node ids.

- **Who is live.** The ring is built from the object registry's node entries of every cluster
  (namespace) sharing the registry, so N clusters still produce one miss per stale node per
  interval. The entries are paged with a keyset cursor (1000 per page): no truncation and no
  full registry in memory. The ring is only built when a stale peer exists.
- **Startup sweep.** At every start (no setting), after the node registered itself and before
  it serves, the thin rows whose owner is this node, empty or gone (no live row with a heartbeat
  within max(3 heartbeat intervals, 30 s), on two looks one interval apart) are removed and
  their objects marked dead (see
  [Security](../../docs/security.md#thin-node-registration)).
- **Session caps.** `max_thin_sessions_per_tenant` (default 256) and `max_thin_sessions`
  (default 4096) bound the concurrent `/ws` sessions; an upgrade over a cap gets 429 or 503.
- **Electable** means HEALTHY (DEAD and DEGRADED nodes are not), a last heartbeat younger than
  1.5 intervals (so a node that just died leaves the ring after about 1.5 intervals, not 3),
  not a thin node, not an `_unknown_` placeholder, not stale. The scanning node is always
  in the ring unless it is stale itself (decision: the freshness rule is not applied to self,
  or a lone node could never declare a peer dead; the price is a possible duplicate miss in
  the 1.5 to 3 interval window).
- **Time.** One `Clock` (`NodeBuilder::with_clock`, default `SystemClock`) is shared by the
  node registry, the object registry with its backend and the scan, so tests drive the whole
  election with one `ManualClock`. A heartbeat is stale when strictly older than 3 intervals
  and electable while strictly younger than 1.5 intervals, at the whole-second resolution of
  the stored heartbeat.
- **Thin nodes** have a `thin:` id and run no scan; the id is the only marker (the stored
  `ws://` address is never read to decide it). Their rows carry `owner_node_id`, and a node
  removes the rows it or a dead node owned once at start.
- **Recording scope.** The miss is counted on the stale row itself (its own tenant and
  namespace); a node of a named cluster lives in the cluster's namespace.
- **Idempotent recording.** The miss is recorded with the heartbeat the scanner observed and
  its interval slot (`(now - heartbeat) / interval`); the registry counts it at most once per
  (heartbeat, slot) in one atomic write, so two elected recorders of one interval count one
  failure and the second gets `AlreadyRecorded` (counter
  `plexspaces_node_stale_heartbeat_failures_total{outcome=recorded|already_recorded}`). The
  `failure_slot` column belongs to the `object_registrations` schema: a database created
  without it must be recreated.
- **Remaining windows.** Nodes may disagree about the ring for one interval while membership
  changes (a miss is then skipped once and recorded by a later slot), and freshness compares
  the peer's heartbeat time with the local clock (skew shifts the bound and, across a slot
  boundary, can still count one interval twice). See [Architecture](../../docs/architecture.md) (Object
  Registry, health lifecycle).

## Usage Examples

### Creating and Starting a Node

```rust
use plexspaces_node::{Node, NodeBuilder};

// Create node with builder (build() is async and initializes the services)
let node = std::sync::Arc::new(
    NodeBuilder::new("node1")
        .with_listen_addr("0.0.0.0:9000")
        .build()
        .await,
);

// Start node (runs until shutdown; start takes an Arc<Node>)
node.clone().start().await?;
```

`NodeBuilder::build_started()` builds the node and runs `start` in a background task.

### Spawning Actors

Use the SDK helpers (`plexspaces_sdk::spawn`, `spawn_with_facets`, `spawn_with_storage`):

```rust
use plexspaces_sdk::{cast_message, json, spawn, RequestContext, RequestContextExt};

let ctx = RequestContext::new_without_auth("tenant".to_string(), "default".to_string());

// Spawn actor on node (a #[gen_server_actor] type)
let actor_ref = spawn(&ctx, node.service_locator(), "counter", "default", Counter::new()).await?;

// Send message to actor
actor_ref.tell(&ctx, cast_message(json!({ "event": "tick" }))).await?;
```

Use a unique actor name when spawning. The node/runtime constructs the canonical actor ID; client code should not prebuild full actor IDs for local spawns.

### Remote Actor Communication

The node id in the actor id (`counter//counter::default@node2`) decides the route; callers use
the same `ActorRef` API for local and remote actors.

### Application Deployment

Applications are deployed to a running node with `plexspaces deploy` (see the
[CLI reference](../../docs/cli.md#deploy-application)) or `POST /api/v1/applications/deploy`, and
listed with `ApplicationManager::list_applications(&ctx)`
(`service_locator().application_manager()`).

### Health Checks

```rust
// The node's health reporter exists once `Node::start` has created it
if let Some(reporter) = node.health_reporter().await {
    // Readiness with the reason when not ready
    let (ready, reason) = reporter.check_readiness().await;

    // The `grpc.health.v1` status of a service name: "" (whole node), "liveness",
    // "readiness" or "startup"
    let status = reporter.serving_status_of("liveness").await;

    // Add a dependency whose health decides readiness
    reporter.register_readiness_checker(my_checker).await;
}
```

### Readiness

```rust
let node = std::sync::Arc::new(node);
let task = tokio::spawn({ let node = node.clone(); async move { node.start().await } });
node.wait_ready().await?; // every listener is bound and the node serves
```

`wait_ready()` resolves when the single-port gRPC/HTTP listener (and the blob HTTP listener, when one runs) is bound and `start` is about to serve; connections are queued by the kernel from then on. It returns `Err(NodeError::NotReady(reason))` when startup fails (`startup failed: ...`), when `start` ends or is cancelled before serving, or when a shutdown began first, so it never waits for a node that will not become ready; a node that did become ready stays ready for later callers. The state is a `watch` channel of its own, separate from the shutdown state (the two lifecycles overlap). A shutdown requested while the node is still starting cancels the startup at its next `.await` and `start` returns `Ok(())` after the shutdown, without serving. Design and rejected alternatives: [Detailed Design: Node readiness](../../docs/detailed-design.md#node-readiness).

The apps-directory loader reports through the non-critical readiness checker `wasm-apps-loader`. Its message is only a COUNT (`N application(s) not running`, or `the apps directory loader did not complete`); the tenant and application names and the causes are in the node log. The probe may be read without authentication by any tenant, so naming applications there would leak them. A test pins that no tenant or application name reaches the message.

### Reserved tenant names

The tenant names in `plexspaces_common::RESERVED_TENANT_NAMES` (the node-token tenant, the shared metric scope, `system` and `INTERNAL_PUBLICATION_TENANT`, the tenant under which the node publishes its configured service links) are refused wherever a tenant is claimed or stored from outside: the claims of the gRPC auth layer and of the HTTP surfaces (`http_gateway::claims_with_claimable_tenant`, used by the HTTP auth middleware, the WebSocket upgrade and the blob REST server), the apps-directory loader, release-spec tenants, `plexspaces jwt-create`, tenant creation, and the startup check `refuse_reserved_tenant_rows`, which makes the node REFUSE TO START when a stored tenant row already carries a reserved or invalid name (the message names the row; there is no migration, the operator renames or deletes it). See [Security](../../docs/security.md#reserved-tenant-names).

### Blob namespace authorization

The blob gRPC and REST servers (`plexspaces_blob::server`) read the auth layer's `AuthLayerApplied` marker (defined in `plexspaces_common`, re-exported by `plexspaces_actor`) and the trusted `x-allowed-namespaces` grant, and authorize the request's namespace with the shared rule at one chokepoint (`authorized_blob_context`). A request without the marker is `Unauthenticated`; the empty namespace is a scope of its own that only a wildcard grant or an admin may name. `blob_http_router::authenticate` replaces any planted marker and inserts the real one on the authentication-off and the authenticated path alike. The namespace guard (`src/namespace_gate.rs`) lists all six blob RPCs as `Authorized`.

### Graceful Shutdown

```rust
// Graceful shutdown that must be over in 30 seconds. The first call starts the sequence in a
// task the node owns; every call (a signal, a concurrent call, a later call) waits for the stored
// result, so dropping a caller never cancels or repeats a stage.
node.shutdown(std::time::Duration::from_secs(30)).await?;
```

The node also owns the **workflow runner** (`plexspaces_workflow::WorkflowRunner`, `src/node/workflow_runner.rs`): when the workflow storage opens at start (`runtime.workflow_provider`, or the shared `runtime.db`; opened once and shared with the dashboard), the node starts one runner and its recovery supervisor, registers a non-critical `workflow-runner` readiness check and emits the `plexspaces_workflow_*` metrics. `Node::workflow_runner()` hands it to code that mounts a workflow service. On shutdown the runner is closed in the `prepare` step (no new executions, no recovery scan) and stopped FIRST in the `applications` stage: its runs are aborted and joined, then the node's ownership is released per scope, so peers take the executions over at once; scopes the grace deadline left unreleased count as a timeout of the `applications` stage. Settings: `runtime.workflow_runner` ([Installation](../../docs/installation.md#workflow-runner)).

A SIGTERM/SIGINT runs the same sequence with the limits of the release config's `shutdown:` block (`global_timeout_seconds` 30, `grace_period_seconds` 25, `grpc_drain_timeout_seconds` 10; 0 or unset means the default; an explicit `shutdown(Duration::ZERO)` is a zero bound). `shutdown(timeout)` uses `timeout` as the global bound (clamped to a year) and lowers grace and drain to it. The stages (`prepare`, `quiesce`, `drain`, `applications`, `teardown`) each run under a deadline taken from one `ShutdownBudget` (`src/node/shutdown_budget.rs`), so the whole sequence ends by the global bound whatever hangs; the drain and applications end `TEARDOWN_RESERVE` (2 s, a quarter of a small bound) earlier, so a hung application leaves the teardown (unregister, close channels) its time. Stage 1 sets the node NOT_SERVING and then stops the listener (axum graceful shutdown; accepted requests run on and are drained, see `src/node/start.rs`); stage 2 waits for the requests the server layer counts (`src/node/in_flight_layer.rs`; a request counts while its handler runs, so `Health/Watch`, subscriptions and WebSocket sessions never hold the wait), returns as soon as none are left and otherwise at `grpc_drain_timeout_seconds`. Applications share the grace period: each gets the smaller of its `shutdown_timeout_seconds` (unset or 0 means no own limit) and what is left, whether the release lists it or not (the others are stopped after the listed ones, newest first; the manager then moves every application behind the applications that depend on it, `ApplicationSpec.dependencies`, see [Application dependencies](../../docs/detailed-design.md#application-dependencies)); one that exceeds it is abandoned and marked failed, and those not reached are listed by name. A process that hosts the node can read `Node::configured_shutdown_timeout()` (the global bound) and, once the shutdown finished, `Node::shutdown_result()`; `plexspaces start` uses them to exit 0 or 1. Design, stage table and metrics: [Detailed Design: Application shutdown](../../docs/detailed-design.md#application-shutdown); settings: [Installation](../../docs/installation.md#shutdown-limits-shutdown).

## Configuration

### Release config (YAML)

The node reads a `ReleaseSpec` YAML file (`plexspaces start --release-config <FILE>`; the repository
root `release.yaml` is an example):

```yaml
node:
  id: my-node
  listen_addr: 0.0.0.0:8091
  cluster_seed_nodes: []

runtime:
  wasm_apps_directory: ""
```

### Environment Variable Overrides

`initialize` in `plexspaces_common::config_manager` applies these over the file:

```bash
export PLEXSPACES_NODE_ID=node1                    # spec.node.id
export PLEXSPACES_LISTEN_ADDR=0.0.0.0:8000         # spec.node.listen_addr
export PLEXSPACES_CLUSTER_NAME=my-cluster          # spec.node.cluster_name
export PLEXSPACES_WASM_APPS_DIR=/opt/plexspaces/apps  # spec.runtime.wasm_apps_directory
```

The full list is in `config_manager.rs` and the [Installation guide](../../docs/installation.md).

## Features

### Location Transparency

An actor id carries its node (`name//actor_type::namespace@node_id`), so the same `ActorRef`
calls (`tell`, `ask`) reach a local actor through its mailbox and a remote one over gRPC.

### Actor Monitoring

Erlang-style monitoring (one-way notifications): when the watched actor terminates, a `__DOWN__`
message reaches the supervisor actor's mailbox (`Node::monitor` in `src/node/monitoring.rs`).

```rust
let monitor_ref = node.monitor(&ctx, &actor_id, &supervisor_id).await?;
node.demonitor(&ctx, &actor_id, &supervisor_id, &monitor_ref).await?;
```

### Actor Linking

Erlang-style linking (bidirectional death propagation on abnormal termination):

```rust
node.link(&ctx, &actor1_id, &actor2_id).await?;
node.unlink(&ctx, &actor1_id, &actor2_id).await?;
```

### Virtual Actors

Orleans-style virtual actors are declared with the `virtual_actor` facet and activated by the
`VirtualActorManager` (`service_locator().virtual_actor_manager()`) when a message arrives:

```rust
#[gen_server_actor(facets = ["virtual_actor"])]
struct MyActor { /* ... */ }

let actor_ref = plexspaces_sdk::spawn(&ctx, service_locator, "my-actor", "default", MyActor::new()).await?;
```

### Process Groups

Group communication for actor sets: the `ProcessGroupRegistry` (`plexspaces_actor::process_groups`,
`service_locator().get_process_group_registry()`) keeps the groups of a tenant and namespace.

```rust
registry.create_group(&ctx, "my-group").await?;
registry.join_group(&ctx, "my-group", &actor_id, vec![]).await?;
let members = registry.get_members(&ctx, "my-group").await?;
```

## Testing

```bash
# Run all node tests
cargo test -p plexspaces-node

# Run integration tests
cargo test -p plexspaces-node --test integration_tests

# Check coverage
cargo tarpaulin -p plexspaces-node --out Html
```

## Dependencies

This crate depends on:
- `plexspaces-actor`: Actors, behaviors (`behavior/`), supervision (`supervisor/`), object registry (`object_registry/`), process groups, connection manager
- `plexspaces-application`: Application lifecycle
- `plexspaces-services`: gRPC service implementations and `ServiceLocatorImpl`
- `plexspaces-journaling`: Durable execution
- `plexspaces-tuplespace`: Coordination
- `plexspaces-channel`: Channel abstractions
- `plexspaces-blob`: Blob storage
- `plexspaces-facet`: Dynamic capabilities
- `plexspaces-scheduler`: Task scheduling
- `plexspaces-wasm-runtime`: WASM execution
- `plexspaces-firecracker`: Firecracker microVM integration
- `plexspaces-dashboard`: Dashboard service and UI
- `plexspaces-grpc-middleware`: gRPC/HTTP server builder, JWT and node-token authentication primitives
- `plexspaces-service-traits`, `plexspaces-common`, `plexspaces-db`, `plexspaces-proto`: shared traits, types, SQL pool and generated proto code
- `tonic`: gRPC framework
- `tokio`: Async runtime

## Dependents

This crate is used by:
- All applications: Applications run on nodes
- CLI tools: CLI manages nodes
- Examples: All examples use nodes

## WebSocket Transport Optimizations

The WS transport layer includes several performance and reliability improvements:

| Feature | Details |
|---------|---------|
| **Frame size limits** | 256 KiB per frame, 1 MiB total message — prevents OOM from malicious clients |
| **Stale session reaper** | Background task (every 60 s) removes sessions with no heartbeat for `3 × heartbeat_interval`; updates active-session gauge |
| **Sysinfo caching** | `CachedSysinfo` with 2 s TTL shared across all WS connections — replaces per-ping `System::new_all()` (~50–200 ms each) |
| **Enqueue-time encoding** | Proto encoding runs on the caller threads, not the writer task — parallelizes encoding across worker threads |
| **Token cutoff** | With authentication on, a session ends with close code 1008 at its token's `exp` (`token expired`) and, for a token with a `jti`, when a recheck every 60 s finds it revoked (`token revoked`); see [Security](../../docs/security.md) |

## Admin HTTP Endpoints

Runtime operator controls (no node restart required):

| Method | Path | Purpose |
|--------|------|---------|
| `POST` | `/api/v1/admin/tracing/enable` | Enable tracing for a target |
| `POST` | `/api/v1/admin/tracing/disable` | Disable tracing for a target |
| `GET` | `/api/v1/admin/tracing/status` | Current tracing state |

All three are also available as gRPC `TracingControlService` RPCs. Body fields for enable/disable:
- `target`: `1` = ACTOR_TYPE, `2` = ACTOR_ID, `3` = ALL (or the proto enum name string)
- `actor_type`: required when `target = ACTOR_TYPE`
- `actor_id`: required when `target = ACTOR_ID`

The toggle applies to actors spawned **after** the call; running actors keep their current dispatcher until restarted.

## References

- [PlexSpaces Architecture](../../docs/architecture.md) - System design overview
- [Detailed Design](../../docs/detailed-design.md) - Component details
- [Performance Internals](../../docs/detailed-design.md#performance-internals) - WS optimizations, tracing control
- [Installation Guide](../../docs/installation.md) - Node deployment instructions
- [Getting Started Guide](../../docs/getting-started.md) - Quick start with nodes
- Implementation: `crates/node/src/`
- Tests: `crates/node/tests/`
- Proto definitions: `proto/plexspaces/v1/node/node.proto`
- Inspiration: Erlang/OTP node system
