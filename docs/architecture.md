# PlexSpaces Architecture

PlexSpaces is a distributed actor framework in Rust. Actors in Rust, Go, Python and TypeScript run on nodes that form a cluster.
This page shows the layers, the crates, how a request travels, and how nodes are deployed. Terms are defined in [concepts](concepts.md).
It is written for beginners and AI coding agents. For actor internals read [actor-system](actor-system.md).

## Contents

1. [Layers](#1-layers)
2. [Crate layers](#2-crate-layers)
3. [The five pillars](#3-the-five-pillars)
4. [Request flows](#4-request-flows)
5. [Multi-tenancy](#5-multi-tenancy)
6. [Storage backends](#6-storage-backends)
7. [Deployment topologies](#7-deployment-topologies)
8. [Observability](#8-observability)
9. [Security summary](#9-security-summary)
10. [Reference](#10-reference)

---

## 1. Layers

A node is one process. Requests enter at the top and pass down. Each layer only calls the one below.

```mermaid
flowchart TD
    C["Clients: SDK, curl, browser, other nodes"] --> E["Edge: gRPC, REST, WebSocket, dashboard on one port"]
    E --> A["Auth middleware: JWT gives tenant and namespace"]
    A --> S["Services: ActorService, ApplicationService, TupleSpaceService, ..."]
    S --> R["Actor runtime: registry, mailboxes, supervisors, facets"]
    R --> W["Guests: native Rust actors or WASM actors"]
    R --> D["Storage: journal, key-value, tuplespace, blobs, channels"]
```

| Layer | What it does | Main crates |
|---|---|---|
| Edge | Accepts connections. One TCP port (default 8000) serves gRPC, REST, `/ws`, `/metrics`, `/dashboard` | `node`, `grpc-middleware` |
| Auth | Verifies the JWT, stamps tenant, namespace and user on the request | `grpc-middleware`, `node` |
| Services | gRPC handlers. Thin: they check, route and delegate | `services` |
| Actor runtime | Mailboxes, `ActorRegistry`, supervision, facets, virtual actors | `actor`, `facet` |
| Guests | Rust actors run natively. Go, Python and TypeScript actors run as WASM components | `wasm-runtime`, `application` |
| Storage | Pluggable backends behind traits | `journaling`, `keyvalue`, `tuplespace`, `channel`, `blob`, `db` |

---

## 2. Crate layers

There are 23 directories under `crates/`, plus `db/` (SQL migrations and pool) and the Rust SDK crates in `sdks/rust/`. A crate may depend only on crates in the same layer or a lower-numbered layer (some same-layer edges exist: db to common, facet to keyvalue, elastic-pool to channel). The list below is read from each `Cargo.toml` `[dependencies]` table.

| Layer | Crates | Role |
|---|---|---|
| 0 | `proto` | Generated wire types. Everything depends on it |
| 1 | `common`, `db` | Config, retry, `RequestContext` helpers; SQL pool and migrations |
| 2 | `keyvalue`, `tuplespace`, `facet` | Storage capabilities and the facet trait |
| 3 | `service-traits` | The trait firewall (below) |
| 4 | `channel`, `journaling`, `blob`, `elastic-pool`, `test-utils` | Messaging, durability, blobs, worker pools |
| 5 | `actor` | Actors, registry, supervision, behaviors, virtual actors, object registry |
| 6 | `workflow`, `scheduler`, `wasm-runtime`, `firecracker`, `grpc-middleware`, `http-client` | Engines built on actors |
| 7 | `application` | Deploys and starts multi-actor applications, loads WASM |
| 8 | `services` | Implements the gRPC services and `ServiceLocatorImpl` |
| 9 | `dashboard`, `node`, `cli` | Binaries and top-level wiring |

```mermaid
flowchart TD
    P["proto"] --> C["common, db"]
    C --> K["keyvalue, tuplespace, facet"]
    K --> ST["service-traits"]
    ST --> J["channel, journaling, blob, elastic-pool"]
    J --> A["actor"]
    A --> E["workflow, scheduler, wasm-runtime, firecracker, grpc-middleware, http-client"]
    E --> AP["application"]
    AP --> SV["services"]
    SV --> N["dashboard, node, cli"]
```

Simplified: some edges skip layers. Examples: `facet` also uses `keyvalue` (same layer); `blob` and `elastic-pool` use only `service-traits`, `common`, `keyvalue` or `channel`; `firecracker` depends only on `proto` and `actor`; `journaling` depends on `service-traits`, `facet` and `db`, not on `actor`. The `crates/*/README.md` files list each crate's own dependencies.

**The trait firewall.** `actor` must call services (send over gRPC, spawn through a factory, read a journal) and `services` must call `actor` (it uses `ActorRegistry`). If each imported the other, Rust would refuse to compile. `service-traits` holds the small traits (`ActorService`, `ActorFactory`, `ActorTransportClient`, `JournalStorage`, `BlobServiceTrait`, `WasmRuntimeTrait`, `MetricsServiceAccess`, `ActorId`) and re-exports `TupleSpaceProvider` and `ChannelService` from the crates that define them. `actor` depends on the traits and `services` implements them, so there is no cycle. The rule to remember: `actor` never depends on `services`.

**ServiceLocator** is the bag of services an actor can reach. The trait lives in `crates/actor/src/service_locator_trait.rs`; the implementation `ServiceLocatorImpl` lives in `crates/services/src/service_locator/`. Every getter returns `Option`, because a node may lack a service. Code uses `Arc<dyn ServiceLocator>` and never the implementation.

---

## 3. The five pillars

| Pillar | Idea | Status | Read |
|---|---|---|---|
| OTP behaviors | GenServer, GenEvent, GenStateMachine, Workflow, plus supervision trees | Complete | [actor-system](actor-system.md) |
| Durable execution | Journal each message, replay after a crash, checkpoints for fast recovery | Complete | [durability](durability.md) |
| WASM polyglot | Go, Python, TypeScript actors in wasmtime, one WIT interface | Complete | [polyglot](polyglot.md), [wit-design](wit-design.md) |
| TupleSpace | Linda-style shared board for decoupled coordination | Complete | [detailed-design](detailed-design.md) |
| Firecracker isolation | One microVM per application or tenant | **Partial** | below |

**Firecracker is partial.** What exists: VM lifecycle control (create, boot, pause, resume, stop, health, discovery) in `crates/firecracker/` and the `plexspaces vm start|stop|list|status` commands (Cargo feature `firecracker`). What does not exist: a PlexSpaces runtime inside the VM, and the `FirecrackerVmService` gRPC service is not registered on the node's gRPC server. Do not rely on it for tenant isolation. Tenant isolation today is done in software (section 5).

Inspirations: Erlang/OTP (behaviors, supervision), Restate (durable execution), Orleans (virtual actors), wasmCloud (WASM components), Linda (TupleSpace).

---

## 4. Request flows

### Call an actor over REST

`GET` is an ask. `POST` or `PUT` is a tell. Adding `/ask` to the path makes any of them an ask. The last path segment names the target: `name:actor_type` (one instance), a bare `actor_type` (a random live instance), or a canonical id containing `//`.

```mermaid
sequenceDiagram
    participant C as Client
    participant G as HTTP gateway
    participant A as ActorService
    participant R as ActorRegistry
    participant M as Mailbox and actor loop
    C->>G: POST /api/v1/actors/ns/counter-1:gen_server/ask with JWT
    G->>G: verify JWT, take tenant
    G->>A: ask(ctx, target, payload)
    A->>R: resolve target, check tenant and visibility
    R->>M: deliver, wake a virtual actor if needed
    M-->>R: reply
    R-->>A: reply
    A-->>G: reply
    G-->>C: JSON
```

With authentication off, the gateway still needs an `x-tenant-id` header so it can pick the tenant. Details: [message-routing](message-routing.md).

### Ask a remote actor

The registry sees that the actor lives on another node and sends the ask over gRPC (full nodes) or WebSocket (thin nodes), with the tenant in the request metadata. The remote node runs the same local ask. Sequence diagram and details: [actor-system: Ask, remote](actor-system.md#ask-remote).

A failing handler produces an error reply (`success = false`), so the caller fails at once instead of waiting for a timeout.

### Spawn an actor

```mermaid
flowchart TD
    A["SDK spawn helper, gRPC SpawnActor, app-config child, or virtual activation"] --> B["ActorBuilder or ActorFactory"]
    B --> C["ActorInstance: build, attach facets"]
    C --> D["start: init, facets ready, Active"]
    D --> E["Mailbox loop"]
    D --> F["ActorRegistry and object registry"]
```

### Deploy a WASM application

```mermaid
sequenceDiagram
    participant U as plexspaces deploy
    participant N as Node ApplicationService
    participant W as wasm-runtime
    participant S as Supervisor
    U->>N: wasm file plus app-config.toml
    N->>N: parse and validate spec, tenant from token
    N->>W: load component
    N->>S: start supervision tree
    S->>W: one instance per child actor
```

Files up to about 5 MiB go over gRPC; larger ones (up to 100 MB) go over `POST /api/v1/applications/deploy`. See [wasm-deployment](wasm-deployment.md) and [cli](cli.md).

---

## 5. Multi-tenancy

Tenant isolation is mandatory and done in software on every call.

| Where | How |
|---|---|
| Identity | The JWT carries the tenant. The auth middleware writes `x-tenant-id`, `x-user-id`, roles and `x-allowed-namespaces` metadata. A client cannot set them when auth is on; it may send `x-namespace` only if the token allows that namespace |
| API | Every runtime call takes a `RequestContext` first |
| Registries | `ActorRegistry`, virtual actor manager, pending asks, process groups: all keyed by tenant |
| Storage | Every query filters by tenant (and namespace) |
| Visibility | A caller in another tenant is always refused. Inside a tenant, `PRIVATE` actors accept only their own namespace |
| WASM | A guest can message and spawn only in its own tenant, plus `allowed_namespaces` from `app-config.toml` |

Two levels: **tenant** (the security boundary) and **namespace** (a group inside it). The node's own start-up uses a system scope; application code never does. Details: [security](security.md#tenant-isolation), [actor-system](actor-system.md#2-identity-actorid-tenant-namespace).

---

## 6. Storage backends

Each capability is a trait with swappable backends. A node picks them from its release config or from `NodeBuilder` (`with_in_memory_backends`, `with_redis_backends`, `with_postgres_backends`, `with_sqlite_journaling`).

| Capability | Trait home | Backends |
|---|---|---|
| Journal and checkpoints | `JournalStorage` | SQL (SQLite, PostgreSQL), DynamoDB |
| Key-value and locks | `keyvalue` crate | SQL, Redis, DynamoDB, in-memory |
| TupleSpace | `TupleSpaceProvider` | SQL (SQLite, PostgreSQL), Redis, DynamoDB |
| Object registry (where is X) | `ObjectRegistry` | SQLite, PostgreSQL, DynamoDB |
| Channels, mailboxes, outbox | `ChannelService` (trait in `common`) | In-memory, SQL, Redis, Kafka, NATS, SQS, UDP, process group |
| Blobs | `BlobServiceTrait` (in `common`) | S3-compatible store |

One shared database (`RuntimeConfig.db`, SQLite or PostgreSQL) holds the SQL-backed tables. Migrations are in `db/migrations/`.

---

## 7. Deployment topologies

### Single node

One process, no peers. Use it for development, tests and small services. Embed it in Rust with `NodeBuilder::new("node-1").with_clustering_enabled(false).build_started().await`, or run `plexspaces start`. Without authentication a node refuses a non-loopback listen address unless `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1` is set.

### Cluster

Several full nodes with the same `cluster_name`. They connect to seed nodes at start-up (`cluster_seed_nodes`) and to the seeds an application lists. Membership works like this:
- Each node probes the others with SWIM-style `Ping` requests on a jittered timer. Membership updates are piggybacked on these probes (gossip), but gossip-learned liveness never triggers reachability events; only direct probes do. A seed address is only a probe target. The answer carries the real node id, and only then is the node registered.
- Missed heartbeats move a registration from `HEALTHY` to `DEGRADED`, and after `max_heartbeat_failures` (default 3) to `DEAD`. A dead node marks all its registered objects `DEAD`.
- The object registry in the shared database tells every node which node hosts which actor.

```mermaid
flowchart LR
    Client["Client"] --> N1["Node 1"]
    Client --> N2["Node 2"]
    N1 <-->|"gRPC, probes"| N2
    N1 <-->|"gRPC, probes"| N3["Node 3"]
    N2 <-->|"gRPC, probes"| N3
    N1 --> DB[("Shared database and registry")]
    N2 --> DB
    N3 --> DB
```

### Thin nodes over WebSocket

A browser, edge device or firewalled host cannot accept inbound gRPC. It opens an outbound WebSocket to `/ws` (JWT checked at the upgrade), sends a `NodeRegister` frame within 10 s, and then sends `Tell`, `Ask` and `Heartbeat` frames. The node gives it the thin role, registers it in the cluster, does not probe it, and routes messages to it through the WebSocket. When it disconnects, it is unregistered. SDK client: `WsThinClient`. A full `Node` can also be the thin side: with `runtime.gateway` (and `runtime.services.profile: thin_worker` to open no port at all) it hosts actors and keeps one outbound session to its leader, which carries every tell, ask and reply in both directions. Protocol and setup: [websocket](websocket.md#a-node-behind-a-firewall-the-gateway).

```mermaid
flowchart LR
    B["Browser or edge device"] -->|"outbound WebSocket /ws"| N1["Full node"]
    N1 <-->|"gRPC"| N2["Full node"]
```

### Containers and Kubernetes

The image is `plexobject/plexspaces`. Sample manifests are in `k8s/` and Compose files in the repo root. See [installation](installation.md).

---

## 8. Observability

| Signal | How | Where |
|---|---|---|
| Metrics | One process-wide Prometheus recorder. Actors get a `metrics` facet | `GET /metrics` (tenant-scoped), `MetricsService` gRPC (node-wide, system only), dashboard. See [metrics](metrics.md) |
| Logs | `tracing` structured logs, per-actor `logging` facet | Process stdout, `RUST_LOG` filter |
| Traces | OpenTelemetry export, switched on and off at runtime | `POST /api/v1/admin/tracing/enable`, `/disable`, `GET /status` |
| Health | gRPC `grpc.health.v1`, `SystemService` liveness and readiness probes, `GET /api/v1/nodes` | There is no `/api/v1/health` route |
| Execution traces | `execution_trace` facet records handler steps per actor | Key-value store, `trace:{id}` |
| Dashboard | Actors, applications, nodes, metrics | `/dashboard` on the node port |

---

## 9. Security summary

- **Users**: JWT signed with ES256 only. Public key at `GET /.well-known/jwks.json`. Login by OIDC, API tokens, or a token created with `plexspaces jwt-create`.
- **Nodes**: node-to-node gRPC carries a short-lived node token over TLS. Inbound TLS and mTLS are opt-in (`runtime.security.mtls.inbound_tls`). A client certificate only gates the connection and never gives identity.
- **Secrets**: `GetReleaseSpec` masks secrets before returning the config.
- **Dev mode**: `PLEXSPACES_DISABLE_AUTH=1`. Never for shared networks.

Everything else (key resolution order, rate limiting of failed logins, OIDC, tokens): [security](security.md).

---

## 10. Reference

### Wire services

Defined in `proto/plexspaces/v1/`. The node exposes them on its single port.

| Service | Purpose |
|---|---|
| `ActorService` | Spawn, tell, ask, stop, link, monitor, shard-group operations |
| `ApplicationService`, `ApplicationDeployService` | Deploy, list, undeploy applications |
| `NodeService` | Node list, health, heartbeat, connect, SWIM ping |
| `TupleSpaceService`, `KeyValueService`, `ChannelService`, `BlobService` | Data capabilities |
| `WorkflowService` | Start, signal, query, cancel workflows |
| `ProcessGroupService`, `ObjectRegistry` | Groups and discovery |
| `PoolService`, `SchedulingService`, `TaskService` | Elastic pools, placement, tasks |
| `MetricsService`, `TracingControlService`, `SystemService`, `DashboardService` | Operations |
| `UserService`, `ServiceLinkService`, `TimerService` | Users, outbound service links, timers |
| `FirecrackerVmService`, `WasmRuntimeService` | Defined; the Firecracker one is not registered on the node (partial) |

### HTTP routes

| Route | Use |
|---|---|
| `GET, POST, PUT /api/v1/actors/{namespace}/{target}` | Ask (GET) or tell (POST, PUT). `DELETE` stops the actor |
| `GET, POST, PUT /api/v1/actors/{namespace}/{target}/ask` | Ask with a body |
| `POST /api/v1/applications/deploy`, `DELETE /api/v1/applications/{id}` | Deploy and undeploy |
| `GET /api/v1/nodes` | Connected nodes |
| `GET /metrics`, `GET /dashboard`, `GET /ws` | Metrics, UI, thin-node WebSocket |
| `/api/v1/auth/...`, `GET /.well-known/jwks.json` | Login, tokens, public key |
| `/apps/{tenant}/{app}/...` | Static files served by an application |

The full list is in [openapi.json](openapi.json).

### Inside one actor, per message

```mermaid
flowchart TD
    M["Mailbox: next message"] --> F1["Facets before: logging, metrics, schema check"]
    F1 --> J["durability facet: append to journal"]
    J --> H["Handler runs, may call other actors, tuplespace, key-value"]
    H --> F2["Facets after (reverse priority): metrics, trace"]
    F2 --> R["Reply to PendingAsks if it was an ask"]
```

Facets run in priority order, highest first (logging 900, metrics 800, virtual_actor 100, schema_validation 95, durability 90). A failed handler does not kill the actor. A crash (panic, WASM trap) ends the instance and the supervisor starts a new one, which restores from checkpoint and journal if the actor is durable.

### Scaling model

| Need | Mechanism |
|---|---|
| Many entities, few resources | Virtual actors: idle ones leave memory, the id stays valid |
| More throughput | Add nodes. Actors are placed by the scheduler and found through the object registry |
| Data-parallel work | Shard groups: scatter-gather, reduce, barrier across N actors |
| Bursty work | Elastic pools of workers that check out and check in |
| Slow consumers | Bounded mailboxes, outbox with AIMD flow control, dead letter queues |

### Where things live

| Question | Look in |
|---|---|
| Actor runtime and supervision | `crates/actor/` |
| gRPC handlers | `crates/services/src/` |
| Node start-up, HTTP routes, WebSocket | `crates/node/src/` |
| WASM execution | `crates/wasm-runtime/` |
| Interfaces for guests | `wit/plexspaces-actor/` |
| Data contracts | `proto/plexspaces/v1/` |
| SDKs | `sdks/rust`, `sdks/go`, `sdks/python`, `sdks/typescript` |

### See also

[concepts](concepts.md), [actor-system](actor-system.md), [detailed-design](detailed-design.md), [services](services.md), [message-routing](message-routing.md), [durability](durability.md), [security](security.md), [websocket](websocket.md), [metrics](metrics.md), [installation](installation.md), and `PROJECT_CONTEXT.md` at the repo root.
