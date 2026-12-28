# PlexSpaces Services Reference

A running node exposes its features as gRPC services, plus a small REST gateway and a dashboard on the same port.
This page lists every service, which proto defines it, which crate implements it, and which are really mounted on a node.
Use it to find the right API, then read the proto file for exact messages.

## Contents

1. [How a node serves requests](#how-a-node-serves-requests)
2. [Service catalog](#service-catalog)
3. [What each service does](#what-each-service-does)
4. [REST gateway and OpenAPI](#rest-gateway-and-openapi)
5. [Service links and outbound HTTP](#service-links-and-outbound-http)
6. [Cross-cutting rules](#cross-cutting-rules)
7. [Calling a service](#calling-a-service)

Related: [architecture](architecture.md), [security](security.md), [message routing](message-routing.md), [metrics](metrics.md), [CLI](cli.md), [SDK](sdk.md).

---

## How a node serves requests

```mermaid
flowchart LR
    C["gRPC / gRPC-Web client"] --> P["Node port"]
    B["Browser / curl"] --> P
    W["WebSocket thin client"] --> P
    P --> A["Auth layer (JWT or node token)"]
    A --> G["gRPC services"]
    A --> R["REST routes (Axum)"]
    A --> D["Dashboard pages"]
    G --> L["ServiceLocator"]
    R --> L
    L --> X["Actors, storage, registry"]
```

- One TCP port serves gRPC, gRPC-Web, REST, the dashboard and `/ws`. The blob REST router listens on its own port (`blob_http_port`).
- Every call passes the auth layer (`crates/node/src/grpc_auth.rs`, `http_gateway.rs`) before reaching a service. Details: [security](security.md).
- Services find each other through the node's `ServiceLocator` (`crates/services/src/service_locator`), never through globals.
- Services are registered in `crates/node/src/node/grpc_server.rs`. The proto files are the contract; `crates/proto` holds generated code.

---

## Service catalog

Proto paths are under `proto/plexspaces/v1/`. "Mounted" means the node adds it to its gRPC server today.

| Service | Proto file | Implementation | Mounted |
|---|---|---|---|
| `ActorService` | `actors/actor_runtime.proto` | `crates/services/src/actor_service` | yes |
| `TupleSpaceService` | `tuplespace/tuplespace.proto` | `crates/services/src/tuple_service` | yes |
| `KeyValueService` | `keyvalue/keyvalue.proto` | `crates/services/src/keyvalue_service` | yes |
| `PoolService` | `pool/pool.proto` | `crates/services/src/pool_service.rs` | yes |
| `TaskService` | `tasks/tasks.proto` | `crates/services/src/task_service.rs` | yes |
| `SchedulingService` | `scheduling/scheduling.proto` | `crates/scheduler/src/service.rs` | yes |
| `WasmRuntimeService` | `wasm/wasm.proto` | `crates/wasm-runtime/src/grpc_service.rs` | yes |
| `ApplicationDeployService` | `application/application.proto` | `crates/services/src/application_service` | yes |
| `ApplicationService` | `application/application.proto` | `crates/services/src/application_service` | yes |
| `SystemService` | `system/system.proto` | `crates/services/src/system_service` | yes |
| `MetricsService` | `metrics/metrics.proto` | `crates/services/src/metrics_service` | yes |
| `ProcessGroupService` | `process_groups/process_groups.proto` | `crates/services/src/process_group_service` | yes |
| `NodeService` | `node/node.proto` | `crates/node/src/node_service_handler.rs` (logic in `crates/services/src/node_service`) | yes |
| `TracingControlService` | `admin/tracing_control.proto` | `crates/services/src/tracing_control_service` | yes |
| `DashboardService` | `dashboard/dashboard.proto` | `crates/services/src/dashboard_service` | yes, with the `dashboard` feature |
| `BlobService` | `storage/blob.proto` | `crates/blob/src/server/grpc.rs` | yes, when blob storage is available |
| `ServiceLinkService` | `node/outbound.proto` | `crates/services/src/service_link_service.rs` | yes |
| `ObjectRegistry` | `registry/object_registry.proto` | `crates/services/src/object_registry_service.rs` | yes, when a registry exists |
| `UserService` | `security/user.proto` | `crates/services/src/user_service` | yes, when the user database opens |
| `grpc.health.v1.Health` | standard | `crates/node/src/standard_health_service.rs` | yes |
| `WorkflowService` | `workflow/workflow.proto` | `crates/services/src/workflow_service` | not mounted |
| `ChannelService` | `channel/channel.proto` | `crates/channel/src/channel_service.rs` | not mounted |
| `FirecrackerVmService` | `firecracker/firecracker.proto` | `crates/services/src/firecracker_service` | not mounted (the node test asserts it is never constructed) |
| `TimerService` | `journaling/timer.proto` | none | no implementation |
| `LifecycleEventChannel` | `actors/actor_runtime.proto` | none | no implementation |

Workflows run inside the node through the workflow runner (`crates/node/src/node/workflow_runner.rs`); the dashboard reads them. Timers and reminders are used through facets: see [durability](durability.md#reminders).

---

## What each service does

**Actors and messaging**
- `ActorService`: spawn, find, list and delete actors; send, stream and ask messages (`SendMessage`, `StreamMessages`, `AskReply`); links and monitors; shard groups (create, scale, send, broadcast, reduce, barrier, scatter-gather, map). Peer-only calls (`PeerLinkActor`, `NotifyActorDown`) are for other nodes. See [actor system](actor-system.md).
- `ProcessGroupService`: named groups of actors (create, join, leave, `PublishToGroup`). Like pub/sub across the cluster.
- `ObjectRegistry`: register, look up and discover actors, applications, nodes and published service links by type, tenant and namespace. Entries need heartbeats to stay alive.

**Coordination and data**
- `TupleSpaceService`: Linda-style shared space: write, read, take, count, subscribe, transactions, lease renewal.
- `KeyValueService`: get, put, delete, list, multi-get/put, TTL, compare-and-swap, increment.
- `BlobService`: upload, download, metadata, list, delete, presigned URLs.
- `PoolService`: elastic worker pools: create, checkout, checkin, scale, pause scaling, drain, stream metrics.
- `TaskService`: submit, get, cancel, list background tasks.
- `SchedulingService`: place actors on nodes by capacity (`ScheduleActor`, `GetNodeCapacity`).

**Applications and code**
- `ApplicationDeployService` / `ApplicationService`: deploy, undeploy, list and inspect applications.
- `WasmRuntimeService`: `DeployModule` for WASM actor code. Admin only.

**Node operations**
- `SystemService`: info, health, liveness/readiness/startup probes, config, logs, backups, graceful shutdown.
- `NodeService`: cluster membership: register nodes, list connected nodes, heartbeats, `Ping`/`PingReq` (SWIM failure detection), capacity.
- `MetricsService`: export Prometheus text, read and record metrics. See [metrics](metrics.md).
- `TracingControlService`: turn tracing on or off and read its status at runtime.
- `DashboardService`: read-only views for the UI: summary, nodes, applications, actors, workflows, objects, key-values, tuple spaces, blobs, service links, metrics.
- `ServiceLinkService`: add, remove, get and list outbound HTTP links at runtime.
- `UserService`: users, tenants, grants and API tokens (create, list, revoke).

### WorkflowService

Create, list, update and delete workflow definitions; start, cancel, signal and query executions; read step history. Implemented (`crates/services/src/workflow_service`) but not mounted on the node today. The node runs workflows through its workflow runner and the dashboard reads them (`GetWorkflows`, paged by `page_size` and `page_token`).

### PoolService

Elastic pools of workers (`crates/elastic-pool`): `CreatePool`, `Checkout` and `Checkin` a worker, `Scale`, `PauseScaling` and `ResumeScaling`, `Drain`, `DeletePool`, `GetStats`, `StreamMetrics`.

### FirecrackerVmService

Lifecycle of Firecracker microVMs (create, boot, pause, resume, stop, list, deploy an application into a VM). Defined in the proto and implemented in `crates/services/src/firecracker_service`, but the node never constructs it (a test asserts that). Use the `firecracker` crate directly; see [crates/firecracker/README.md](../crates/firecracker/README.md).

### Node connectivity and seed nodes

A node dials the addresses in `cluster_seed_nodes` (`NodeConfig`) at startup. Membership is kept by SWIM probing (`SwimConfig`): a healthy member is probed every `probe_interval_ms` (default 5000), and an unreachable member or a seed that never answered is probed with exponential backoff and jitter up to `probe_backoff_max_ms` (default 60000), so a restarted node rejoins by itself. Application `seed_nodes` (dialed at deploy time) must be in `runtime.security.application_seed_node_allowlist` ([security](security.md#application-seed-nodes)). With authentication on, peers need TLS or the explicit plaintext opt-in ([security](security.md#node-to-node-authentication)). Code: `crates/services/src/node_service/connectivity.rs`.

### Built-in and custom components (facets)

Facets are plug-ins attached to an actor by name (`facets = ["durability"]`). The node registers these factories at startup (`crates/services/src/service_initialization.rs`): `locks`, `registry`, `process_group`, `keyvalue`, `http_client`, `blob_storage`, `secrets`, `transaction`, `streaming`, `stateless_worker`, `event_emitter`, `logging`, `metrics`, `virtual_actor`, `durability`, `timer`, `reminder`, `schema_validation`, `execution_trace`. A custom facet is a `FacetFactory` registered in the `FacetRegistry`. Details: [detailed design](detailed-design.md), [actor system](actor-system.md#7-facets).

### Peer calls, node table and scan caps

Dashboard reads can be forwarded to another node (`crates/services/src/dashboard_service`):
- A forwarded read is a `delegated` node call carrying the caller's verified tenant, namespace and user; inbound headers are never forwarded as is. The dashboard authorizes the namespace before forwarding.
- Every peer RPC and channel setup has a 5 s deadline (`PEER_CALL_TIMEOUT`); a per-peer circuit breaker opens for 15 s after `Unavailable`, `DeadlineExceeded` or `Unauthenticated`. A peer's error text is never passed on, and a node the caller cannot target is always the one `NOT_FOUND` "Node not found".
- The node table is read in one page of at most `MAX_PAGE_SIZE` (1000); a bigger table is `RESOURCE_EXHAUSTED`, never a silently cut list. Peer metrics for a page are fetched concurrently, at most 8 at a time.
- A registry scan (forwarded, or local with an id pattern) reads at most 10,000 rows (10 pages); beyond that the caller gets `RESOURCE_EXHAUSTED` asking to narrow the pattern or namespace, and a requested window above 9,999 rows is `INVALID_ARGUMENT`.

---

## REST gateway and OpenAPI

`docs/openapi.json` is generated from the `google.api.http` annotations in the protos (`make proto-openapi`). It describes the intended HTTP shape of every annotated RPC. **The node mounts only the hand-written routes below** (`crates/node/src/http_routes`, `crates/dashboard`, `crates/blob`). For any other service, use gRPC or gRPC-Web.

| Route | Purpose |
|---|---|
| `/api/v1/actors/{namespace}/{name}:{actor_type}` | `POST`/`PUT` tell (fire and forget), `GET` or the `/ask` suffix ask (wait for a reply), `DELETE` stops the actor. The body is the raw payload, at most 2 MiB |
| `POST /api/v1/applications/deploy`, `DELETE /api/v1/applications/{application_id}` | Deploy (multipart, zip up to 200 MB) and undeploy |
| `POST /api/v1/admin/tracing/enable`, `.../disable`, `GET .../status` | Tracing control |
| `GET /api/v1/nodes` | Connected nodes |
| `GET /metrics` | Prometheus text, token required: see [metrics](metrics.md) |
| `GET /ws` | WebSocket upgrade for thin clients: see [websocket](websocket.md) |
| `GET /api/v1/auth/me`, `POST /api/v1/auth/logout`, `GET /api/v1/auth/users`, `GET /api/v1/auth/tenants`, `/api/v1/auth/tokens` (list, create), `DELETE /api/v1/auth/tokens/{token_id}` | Session and tokens |
| `GET /.well-known/jwks.json` | Public JWT verification keys |
| `GET /api/v1/auth/oidc/login`, `/api/v1/auth/oidc/callback` | OIDC login, when configured |
| `GET /apps/{tenant_id}/{app_id}/...` | Static files of a deployed application |
| `GET /api/v1/dashboard/*` and HTML pages (`/`, `/dashboard`, ...) | Dashboard |
| `POST /api/v1/blobs/upload`, `GET /api/v1/blobs/{blob_id}/download/raw` and related | Blob REST router |

Each REST route that stands for a gRPC method applies the same access rule as that method (`crates/node/src/http_routes/policy_gate.rs`). Regenerate the spec with `make proto-openapi` after changing proto annotations.

---

## Service links and outbound HTTP

A **service link** maps a name such as `payments-api` to an external HTTP origin, with timeouts, retries and a circuit breaker. Actors call it by name, so URLs and secrets stay out of actor code.

Config in `release.yaml` (types in `proto/plexspaces/v1/node/outbound.proto`; a working sample is the `weather-api` link in `release.yaml`):

```yaml
runtime:
  service_links:
    - name: httpbin-echo
      transport: HTTP          # HTTP | GRPC | CHANNEL
      base_url: "https://httpbin.org"
      publish_to_registry: false
      allowed_tenants: [acme]  # empty or absent = every tenant

applications:
  - name: my-app
    required_service_links:
      - link_name: httpbin-echo
        # policy_template: fast   (key in runtime.outbound_policy_templates)
```

Rules:
- **Declare to use.** An application may only call links listed in its `required_service_links` (in `app-config.toml` this is a `[[required_service_links]]` table with `link_name`). Deploy fails with `FAILED_PRECONDITION` if a link or template does not exist or the tenant is not in `allowed_tenants`. `allowed_tenants` is checked again on every call.
- **No secrets in config.** Use `api_key_env_var`, `bearer_token_env_var` and `api_key_header_name`. An unset variable stops the node at start unless the link sets `optional_credential: true`.
- **URL rules.** `base_url` has a scheme (http, https, grpc, grpcs) and a host; userinfo, query and fragment are refused. It is stored in canonical form. Parser: `plexspaces_common::service_link_url`.
- **Limits.** A name is at most 255 bytes, a URL at most 2048, and a node holds at most 1000 links.
- **Runtime changes.** `ServiceLinkService` adds and removes links without a restart; `AddServiceLink` and `RemoveServiceLink` are system-only. Readers below system scope see only an allow-listed view (the URL with credentials stripped, `allowed_tenants` reduced to their own tenant).
- **Discovery.** With `publish_to_registry: true` the node registers `service-link:{name}@{node_id}` with category `outbound-service-link`.
- **From a WASM actor:** the `http-fetch` host function (`wit/plexspaces-actor/host-http.wit`). Examples: `examples/*/apps/weather_actor`. Request validation: [security](security.md#wasm-guests-scope-sender-and-outbound-http). Client crate: [http-client README](../crates/http-client/README.md).

---

## Cross-cutting rules

- **Tenant scope.** Services build a `RequestContext` from the verified token and scope every read and write to its tenant and namespace. See [security](security.md#tenant-and-namespace-isolation).
- **Who may call.** Each rpc declares `plexspaces.security.v1.access` in its proto (read by `crates/node/src/grpc_auth.rs`): `Member` (any authenticated user), `TenantAdmin`, or `SystemOnly` (no user token; node-internal). Peer nodes use a node token with a call kind (`internal` or `delegated`).
- **Paging.** List calls take `page_size` and `page_token`; an unset size is 100 and the maximum is `MAX_PAGE_SIZE` (1000, `plexspaces_common`).
- **Errors** reach callers as fixed text; storage detail goes to the node log only.
- **Dashboard peer calls** to other nodes run under a 5 s deadline with a per-peer circuit breaker (`crates/services/src/dashboard_service/peer_health.rs`).

---

## Calling a service

Rust, from application code, use the SDK (`ActorRef::tell` / `ask`) instead of the raw services. For operators and scripts:

```bash
# List actors (needs a token on a node with authentication on)
grpcurl -H "authorization: Bearer $TOKEN" localhost:PORT plexspaces.actor.v1.ActorService/ListActors

# Ask the actor "account-1" of type gen_server in namespace "accounts" over REST
curl -X POST -H "authorization: Bearer $TOKEN" -H "content-type: application/json" \
  -d '{"action":"get_balance"}' http://localhost:PORT/api/v1/actors/accounts/account-1:gen_server/ask
```

`PORT` is the node's listen port ([installation](installation.md), [CLI](cli.md)). The `x-tenant-id` and `x-namespace` headers are stamped by the auth layer from the token; clients do not set them. The `plexspaces` CLI wraps the common calls: [CLI](cli.md).
