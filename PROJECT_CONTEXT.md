# PlexSpaces — Project Context

Authoritative reference for PlexSpaces. Read this at the start of every session — it replaces mining archived docs and scattered READMEs.
USE RUST STYLES FROM https://google.github.io/styleguide/rustguide.html

---

## Working rules that override convenience (owner, 2026-11-28)

- **This is a framework, not an application.** The public API, traits, behaviors, facets, WIT host calls, SDK functions and config keys exist for downstream applications and guests that are not in this repository. "Nothing here calls it" says nothing about whether it is needed. Judge a feature by its intended use (examples, tests, SDKs, WIT/proto, docs, archived_docs), not by a caller grep.
- **Fix and simplify, do not delete.** An incomplete or clumsy core feature (for example `WorkflowActor`, the elastic pool, the interceptor library's ideas, the placeholder facets) is finished, wired, tested, given typed errors and a smaller surface. Deletion needs demonstrable supersession or a design error, the owner's explicit OK and the evidence shown.
- **Recommendations are production-grade industry practice** aligned with the existing architecture; never a hack, quick fix or silent default.

- **Core tenets of every design (owner, 2026-12-25).** Solid, simple, robust, cohesive, maintainable, readable, DRY, no artificial complexity; millions of actors and connections at a cost close to hand-written tokio/io from one clean design, never a second fast path. Full text in `archived_docs/REVIEW-GUIDELINES.md`; benchmark evidence rules in `docs/performance.md`.
- **Core tenet (owner, 2026-12-23): docs are concise and DRY, same standard as code.** A fact lives in one doc and others link to it; no restating, filler or status notes. Also in `archived_docs/REVIEW-GUIDELINES.md`.
- **Comments and docs are terse and explain why (owner, 2026-12-21).** One-line doc per public item; full Purpose/Context/Example only on entry points. No history or status notes in code. One canonical doc page per topic, inline mermaid diagrams, plain language for beginners. Rule text: `CLAUDE.md` "Documentation Requirements".
- **Doc map (2026-12-21).** Humans start at `README.md` then `docs/README.md` (index); AI agents start at `llms.txt`, then `docs/agents/README.md` (rules + task recipes: GenServer, spawn and supervise, durable actor, WASM Go/Python/TypeScript, deploy, test). One canonical page per topic: actors in `docs/actor-system.md` (facet priority table and remote-ask diagram live only there), concepts in `docs/concepts.md`, every crate has a README of at most ~100 lines. Proto comments feed `docs/openapi.json` (`make proto-openapi`).

## 1. Project Identity

| Attribute | Value |
|---|---|
| Name | PlexSpaces |
| Language | Rust (23 crate directories under `crates/`, 22 of them workspace members, plus `db` and the Rust SDK crates) + polyglot actors via WASM (Python, TypeScript, Go) |
| Inspiration | Erlang/OTP (supervision, behaviors), Restate (durable execution), Orleans (virtual actors), wasmCloud (WASM polyglot), Linda (TupleSpace) |
| License | AGPL-3.0-or-later — every file must carry the SPDX header |
| Source of truth for status | `PROJECT_TRACKER.md` |
| Source of truth for rules | `CLAUDE.md` / `AGENTS.md` (identical files) |

The goal is a **high-performance, low-memory-footprint distributed actor framework** that scales to millions of actors across nodes with full multi-tenant isolation, polyglot WASM support, durable execution, and production-grade observability.

---

## 2. Five Foundational Pillars

### Pillar 1 — Erlang/OTP Behaviors

The core computation model. Every actor belongs to one of these behavior types:

| Behavior | Description |
|---|---|
| `GenServer` | Stateful request/reply server. Handles `Call` (request/reply), `Cast` (fire-and-forget), `Info` (system) |
| `GenFSM` | Finite state machine. Typed transitions between states |
| `GenEvent` | Multi-handler event bus. Dynamic add/remove of handlers |
| `Workflow` | Durable multi-step execution. Signals, suspend/resume, saga/compensation |

Supervision: `RootSupervisor` with three strategies — `OneForOne` (restart only failed child), `OneForAll` (restart all on any crash), `RestForOne` (restart failed + all after it). Restart policies per child: `Permanent`, `Transient`, `Temporary`. Advanced strategies: `ExponentialBackoff` (100ms → 30s cap), `Adaptive` (auto-switches strategy on failure rate threshold).

"Let it crash" philosophy: actors fail fast; supervisors restart. No defensive try/catch inside actor handlers.

**Behavior stack** (`become`/`unbecome`): actors hold a `Vec<Box<dyn ActorBehavior>>`. Calling `become(B)` pushes new behavior; `unbecome()` pops back. Enables layered state-machine transitions without explicit FSM boilerplate.

### Pillar 2 — Durable Execution

Restate-inspired journaling for resilience:

- Every message and state change is logged to the journal before being processed
- Deterministic replay on restart: actor reconstructs state from journal events
- Exactly-once semantics: replay skips already-executed journal entries
- Checkpoints: periodic state snapshots for fast recovery (no full replay from genesis)
- Time-travel debugging: replay journal to any historical point

Journal is transparent to actor code. The `DurabilityFacet` (priority 90) intercepts every message, journals it, then forwards to the actor.

### Pillar 3 — WASM Polyglot Runtime

wasmtime Component Model is the execution engine for non-Rust actors:

- One canonical WIT package: `plexspaces:actor@0.1.0`
- Two worlds (see Section 7 for details)
- Polyglot support: Python, TypeScript, Go (TinyGo), Rust
- One component instance and Store per actor for its life (guest keeps its own state); a guest trap crashes the actor and the supervisor restarts it; `get_state`/`set_state` serve checkpoints and migration
- Host interfaces: logging, messaging (tell/ask/spawn/stop), tuplespace, channels, durability, workflow, blob, keyvalue, process-groups, locks, registry, outbound-http

### Pillar 4 — TupleSpace (Linda Model)

Spatial and temporal decoupling via associative shared memory:

| Operation | Semantics |
|---|---|
| `write` | Non-blocking insert of a tuple |
| `read` | Non-destructive read (blocking if no match) |
| `take` | Destructive read (blocking if no match) |

Pattern matching with wildcards. Backends: SQLite in-memory (tests), Redis (production), PostgreSQL (transactional). Actors access TupleSpace via `ActorContext` or WASM `host-ts.wit` interface.

### Pillar 5 — Firecracker Isolation

Firecracker microVMs for strong multi-tenant sandboxing. The decided unit of isolation is one VM per **application** (or tenant), not per actor. **Status: partial, the VM integration is not complete.**

- Exists: VM lifecycle control (create, boot, pause, resume, stop, health checks, supervision, discovery) in `crates/firecracker/`, and the `plexspaces vm start|stop|list|status` CLI (cargo feature `firecracker`).
- Not done: there is no in-VM PlexSpaces runtime, and the `FirecrackerVmService` gRPC service is not registered on the node's gRPC server (its `DeployApplication` is a placeholder).
- Design targets, not measured results: boot time of about 125ms (likely needs snapshots), CPU/memory/I/O quotas per VM.
- Design and open questions: `archived_docs/firecracker-integration-design.md`

---

## 3. Proto-First Design (Non-Negotiable)

**All data shapes MUST be defined in `.proto` files first.** Rust (and other language) types are generated. No Rust struct for a domain concept may exist before its proto definition.

```
Correct workflow:
  1. Define in .proto
  2. buf format -w proto/ && buf lint
  3. buf generate  (user runs this)
  4. Implement in Rust
  5. Write tests
```

**What goes in proto:**
- Data structures (Message, ActorId, Config types, ActorSpawnSpec)
- Error enums (WorkflowError, MailboxError)
- gRPC service definitions (for remote communication only)

**What stays in Rust:**
- Traits (`ActorBehavior`, `JournalStorage`, `ServiceLocator`)
- Implementation details (Actor, Mailbox, internal state machines)
- Helper functions

**Key canonical proto types:**

| Type | File | Significance |
|---|---|---|
| `ActorSpawnSpec` | `actors/actor_runtime.proto` | Single source of truth for spawn contracts |
| `ActorId` | `actors/actor_runtime.proto` | Format: `name//actor_type::namespace@node_id` |
| `RequestContext` | `common.proto` | Tenant + namespace for every operation |
| `Message` | `common.proto` | Unified message envelope |
| `NodePlacement` | `actors/actor_runtime.proto` | Unified placement for ShardGroups + scheduler |
| `CollectiveReduction` | `actors/actor_runtime.proto` | SUM, PRODUCT, MAX, MIN, BOOL_AND, BOOL_OR, CONCAT |

Every request/response carries `request_id` (ULID string, max 40 chars) for end-to-end tracing.

Proto tree: `proto/plexspaces/v1/` (public APIs) and `proto/plexspaces/prv/` (internal contracts).

---

## 4. Crate Dependency Layers

23 crate directories under `crates/`, all named `plexspaces-<directory>`. Workspace members (`Cargo.toml`): the root package `plexspaces`, `db` (`plexspaces-db`: unified SQL migrations and the SQL pool), 22 of the `crates/` directories, and the Rust SDK crates `sdks/rust/plexspaces-sdk` and `sdks/rust/plexspaces-sdk-macros`. `crates/blob` is not a workspace member: `node`, `services` and `wasm-runtime` depend on it by path. Regular dependencies flow bottom-up (a crate may depend on an earlier one in the same layer); dev-dependencies close test loops. The layers below follow the `[dependencies]` tables.

```
Layer 0 — Wire types (generated):
  proto (plexspaces-proto)
  └── Root of the dependency graph. Everything depends on this.

Layer 1 — Shared primitives:
  common    — config_manager (env overrides/defaults), RequestContext ext, retry, circuit breaker, KeyValueStore trait (depends on proto)
  db        — plexspaces-db: unified SQLite/Postgres migrations (edited in place) and `SqlPool` (depends on common)

Layer 2 — Storage backends and capabilities:
  keyvalue        — Multi-backend KV store (SQLite/Postgres/Redis/DynamoDB) plus the `locks` module (distributed lock/lease coordination)
  tuplespace      — Linda-style TupleSpace; `crdt` module holds the lattice CRDTs (G-Counter, OR-Set)
  facet           — Facet trait and FacetManager, cross-cutting capability injection (depends on keyvalue)

Layer 3 — Trait firewall (CRITICAL — breaks service↔actor cycles):
  service-traits  — ActorService, ActorFactory, JournalStorage,
                    OutboundHttpClient, WasmRuntimeTrait, ActorTransportClient,
                    NodeTransportClient, BlobServiceTrait, MetricsServiceAccess,
                    MessageSender, etc. (ChannelService and BlobServiceTrait are defined in `common`;
                    TupleSpaceProvider is re-exported from `tuplespace`)
                    This crate is the seam between actor and services.
  elastic-pool    — Auto-scaling elastic worker pool and background-task service (depends on proto, service-traits, common and channel)
  test-utils      — Shared test helpers (message builders and similar; eliminates test duplication)

Layer 4 — Messaging and storage services:
  blob      — S3-compatible blob storage (path dependency, not a workspace member)
  journaling — DurabilityFacet, SchemaValidationFacet, ExecutionTraceFacet, reminders/timers, and the event-sourcing/journal storage backends (`storage/`)
  channel   — Extensible pub/sub + queue abstraction; observability.rs for metrics
                (`plexspaces_channel::mailbox` — per-actor inbox; composable; priority ordering; feature `mailbox`, `mailbox-sqlite` for the durable SQLite writer)
                (`plexspaces_channel::outbox`, feature `outbox` — flow-controlled messaging: ConcurrencyLimiter (AIMD, also usable standalone for outbound throttling), OutboxRelay with real send_at backoff (deferred re-delivery via DB timestamp), PartitionedOutboxRelay (N-partition hash-routed scale-out), DeliveryError typed enum (Capacity → AIMD decrease, Transient → preserved), dispatch helpers. Channel nack() accepts optional delay → sets send_at = now + delay; dequeue query filters send_at <= now. delivery_count persisted in DB, survives relay restarts.)

Layer 5 — Actor core:
  actor     — ActorContext, ActorRef (local/remote), ActorRegistry, Actor trait,
              OTP-style behaviors (`behavior/`: GenServer, GenEvent, GenStateMachine, Workflow),
              supervisor trees (`supervisor/`), the object registry (`object_registry/`, Orleans grain
              directory), process groups, BehaviorFactory, BehaviorRegistry,
              VirtualActorManager, GrpcConnectionManager, ActorBuilder,
              ServiceLocator trait (single locator trait; ServiceLocatorBase merged in)
              Depends on service-traits, facet, keyvalue, channel, tuplespace, journaling, common, db.

Layer 6 — Engines and utilities built on actor:
  workflow      — Durable workflow orchestration (built on actor + facet + db)
  scheduler     — Resource-aware scheduling; uses actor + channel + keyvalue (locks)
  wasm-runtime  — wasmtime Component Model execution engine
  firecracker   — Firecracker microVM lifecycle, partial (depends on proto + actor only; gRPC service not mounted)
  grpc-middleware — gRPC/HTTP server builder, JWT and node-token authentication primitives, interceptor library
  http-client   — ResilientOutboundHttpClient (circuit breaker + retry)

Layer 7 — Application lifecycle:
  application   — Deploy/start/stop multi-actor applications; WASM component loading;
                  translates ChildSpec → ActorSpawnSpec

Layer 8 — Service implementations + gRPC handlers:
  services      — ServiceLocatorImpl (lives here), the gRPC service impls
                  (ActorService, NodeService, ApplicationService, MetricsService,
                  DashboardService, TupleService, KeyValueService, WorkflowService,
                  ObjectRegistryService, ProcessGroupService, SystemService, UserService, etc.)
                  The BlobService gRPC server is in `blob` (`server/grpc.rs`), registered by node.

Layer 9 — Node binary, dashboard and CLI:
  dashboard     — Monitoring dashboard service + UI
  node          — Top-level binary: gRPC server, Axum REST gateway, WebSocket,
                  JWT auth, outbound node-to-node TLS, SWIM node registry, WASM app loader
  cli           — plexspaces CLI tool (depends on node, services, grpc-middleware, firecracker)
```

**The `service-traits` crate is the most important architectural seam.** It prevents `actor` from directly importing `services`, keeping the dependency graph acyclic in production code. Tests use dev-dependencies to close the loop.

---

## 5. Key Architectural Patterns

### ServiceLocator (Dependency Injection)

The central DI mechanism. All service access goes through it — never import service implementations directly.

| Variant | Location | Scope |
|---|---|---|
| `ServiceLocator` | `actor/src/service_locator_trait.rs` | Single read-only locator trait (actor service/factory, storage, channel, tuplespace, object-registry, facet, WASM, blob, transport, etc.). Leaf crates (journaling facets, channel) take narrow `Arc<dyn Trait>` services through constructors instead. |
| `ServiceLocatorImpl` | `services/src/service_locator/` | Production implementation; `Arc<RwLock<Option<Arc<dyn T>>>>` per service field |
| `TestServiceLocator` | `actor/src/test_service_locator.rs` | Test stub; returns `None` for everything (overridable) |

```rust
// Never do this:
let factory = ActorFactoryImpl::new(...);

// Always do this:
let factory = service_locator.get_actor_factory().await?;
```

### ActorContext

`actor/src/actor_context.rs` — static, reusable, not per-message.

Fields: `node_id`, `tenant_id`, `namespace`, `metadata`, `config`, `service_locator: Arc<dyn ServiceLocator>`, `trap_exit`, `self_ref: Option<ActorRef>`. Message-specific data (sender_id, correlation_id) lives in `Envelope`, not in context.

### ActorRef

`actor/src/actor_ref.rs` — location-transparent actor handle.

Two internal variants: `Local { mailbox, service_locator, visibility }` and `Remote { node_id, service_locator, visibility }`. Remote refs use `service_locator.get_clients_manager()` → `ClientsManager::actor_transport_client()` → gRPC or WebSocket. Same `tell()`/`ask()` API regardless of locality.

### Facets (AOP / Cross-Cutting Concerns)

`facet/src/` — composable, priority-ordered interceptors attached at actor level. Actor code never changes to add observability, guardrails, or cost tracking — they are purely additive.

Priority ordering (higher runs first on ingress, last on egress):

| Priority | Facet | Purpose |
|---|---|---|
| 1000+ | Security/Auth facets | Authentication, authorization |
| 900–999 | Tracing/Logging facets | Distributed tracing |
| 800–899 | MetricsFacet | Actor-level metrics |
| 100–500 | Domain facets | Business-specific interceptors |
| 100 | VirtualActorFacet | Virtual actor lifecycle |
| 95 | SchemaValidationFacet | Validates message payloads (before journaling) |
| 90 | DurabilityFacet | Journaling (event sourcing) |
| 85 | ExecutionTraceFacet | Records execution traces after journaling |
| 80 | MetricsFacet | Standard actor metrics |

Facets are declared in `app-config.toml`, not in actor code.

### PendingAsks (ask/reply — no temporary actors)

16-shard `DashMap<ULID, oneshot::Sender<Message>>`. When `ask()` is called: insert sender, send message with correlation_id, await receiver. On reply arrival: lookup correlation_id, send on oneshot. Background GC sweeps expired entries every 5 seconds for hard memory bound. Two heap allocations per ask, no mailbox pre-allocation.

### Store-and-Forward: `tell_reliable()`

`ActorRegistry::tell_reliable(ctx, actor_id, message, outbox_channel)` — delivers a LOCAL target directly only (a full mailbox returns `MailboxFull`, never stored); for a REMOTE node it tries `tell()` and stores in the provided outbox channel only when the node is unreachable (per-node circuit breaker in `actor_registry/remote_delivery.rs`, policy `runtime.outbox.delivery` = proto `DeliveryPolicy`); permanent errors are returned. Returns `Ok(true)` for direct delivery, `Ok(false)` for outbox fallback. SDK wrapper: `plexspaces_sdk::tell_reliable()`. Inspired by WhatsApp's store-and-forward pattern on Erlang/BEAM.

**Event bus, outbox service and background tasks (2026-12).** `EventBus` (`plexspaces-common`, always built by the locator; `ServiceLocator::event_bus()`) carries typed proto events over the channel service: tenant topics for tenants, `sys/` topics under the reserved tenant `system` for the framework (`OutboxPendingEvent`, `NodeReachableEvent`, `TaskCompletedEvent`). WebSocket connect and SWIM probes publish `NodeReachableEvent`. With `runtime.outbox`, `OutboxRelayService` (`plexspaces-channel`) keeps one relay per destination node and scope over the channel repository; `ActorRegistry::tell_reliable_via_service` (ordered per node: once stored, later messages queue behind the backlog; the remote hop is breaker-gated so the relay's delivery is the half-open probe) and the guest `outbox_dispatch` queue through it on transient failures only, and a reachability event calls `Channel::expedite` so backed-off messages retry at once (backoff remains the fallback). With `runtime.tasks`, `TaskService` (`plexspaces-elastic-pool`) runs queue-backed background tasks on the elastic pool (queue row = authority, claim holder writes the KV record; gRPC `TaskService`). Mailbox idempotency is off unless an actor opts in via `ActorConfig.mailbox.idempotency`. See [docs/detailed-design.md](docs/detailed-design.md#event-bus-outbox-and-background-tasks).

### Virtual Actors (Orleans grain pattern)

- **Type is primary for recreation**: activation always uses type registry metadata; instance metadata is fallback.
- **Eviction**: only `Lazy` activation strategy actors are evicted by LRU pressure; `Eager` actors are never evicted.
- **Addressability invariant**: an evicted virtual actor stays addressable (it is reactivated on the next message) because its registration is kept; see `crates/actor/src/virtual_actor_manager/`.
- **Object registry alias**: `"{actor_type}:{name}:{namespace}:{tenant_id}"`

### GrpcConnectionManager

Use `GrpcConnectionManager` (in `actor` crate) for **all** gRPC client creation. Never create gRPC channel/clients directly. The manager handles connection pooling and lifecycle.

### SWIM / Node Health

- 1 missed heartbeat → `DEGRADED`
- N misses (default 3) → `DEAD`
- Node death cascades to all objects registered on that node in `ObjectRegistry`
- LRU cache (30s TTL, 10k cap) for alias lookups
- Thin nodes (`NodeRoleThin`) are excluded from SWIM probing; they use WebSocket heartbeat forwarded to `NodeRegistry`

### WebSocket Transport

`WsRegistry`, `WsActorTransportClient`, `WsNodeTransportClient` in `node` crate. Binary protobuf `WsFrame` envelopes. Used by browser clients and thin nodes behind firewalls. `ActorTransportClient` trait abstracts gRPC vs. WebSocket — callers never know which wire is used.
**Thin node = firewalled worker that dials out.** It listens on no port and holds ONE outbound WebSocket to its leader; sends to any actor and the leader's tells/asks back (replies are `AskResponse` frames) all ride that session. The leader routes for it; leader and thin node share one actor-frame handler (`crates/node/src/ws_peer.rs`). A full `Node` becomes a worker with `runtime.gateway` (`ws_gateway.rs`: token file, reconnect with backoff, node id `thin:{tenant}:{id}`, upstream route in `WsRegistry`); `runtime.services.profile: thin_worker` also drops the listener (and SWIM), so the node opens no port (`node/services_profile.rs`); a rotated token is picked up by redialling ahead of its `exp`; session code shared with the Rust client is the crate `plexspaces-ws-session`. Canonical description: `docs/websocket.md` ("Why it dials out", "A node behind a firewall: the gateway").

---

## 6. Actor Lifecycle and Behaviors

### Actor Trait (`actor/src/actor_types.rs`)

```rust
pub trait Actor: Send + Sync {
    async fn init(&mut self, ctx: &ActorContext) -> Result<(), ActorError>;
    async fn handle_message(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError>;
    async fn handle_exit(&mut self, ctx: &ActorContext, linked_actor_id: &str, reason: ExitReason);
    async fn terminate(&mut self, ctx: &ActorContext) -> Result<(), ActorError>;
    async fn capture_checkpoint_state(&self) -> Option<Vec<u8>>;
    async fn restore_checkpoint_state(&mut self, state: Vec<u8>) -> Result<(), ActorError>;
    async fn on_facets_ready(&mut self, ctx: &ActorContext) -> Result<(), ActorError>;
    async fn on_facets_detaching(&mut self, ctx: &ActorContext);
    fn replay_signal(&self) -> Option<Arc<AtomicBool>>;
    fn behavior_type(&self) -> BehaviorType;
}
```

The SDK annotations (`#[gen_server_actor]`, etc.) generate these implementations — **do not implement this trait manually** unless building a new behavior type.

### Behavior (Simplified Pattern, `actor/src/behavior/simplified.rs`)

```rust
pub trait Behavior: Send + Sync {
    async fn process(&mut self, input: Input) -> Result<Output, BehaviorError>;
    fn handles(&self) -> Vec<String>;
    async fn init(&mut self, config: HashMap<String, String>) -> Result<(), BehaviorError>;
    async fn cleanup(&mut self) -> Result<(), BehaviorError>;
}
```

`BehaviorFactory` + `BehaviorRegistry` register constructor functions by module name.

### Message Flow (GenServer Call)

```
Client: call_message(payload) → actor_ref.ask(msg, timeout)
  → insert (correlation_id, oneshot_sender) into PendingAsks
  → deliver to actor mailbox (local) or gRPC/WS (remote)
Actor: DurabilityFacet journals message
  → handle_call() executes
  → journals state change
  → constructs reply with correlation_id
  → ActorRegistry.tell(sender_id, reply)
Client: PendingAsks lookup correlation_id → send on oneshot → await returns reply
```

### Monitor / Link (Erlang OTP Semantics)

| Mechanism | Direction | Effect |
|---|---|---|
| **Monitor** | One-way | Watcher receives `ActorDownNotification` in its mailbox when the monitored actor dies. No reciprocal effect. |
| **Link** | Bidirectional | When either actor dies, the other receives an exit signal (`is_link_signal=true` on `ActorDownNotification`). If `trap_exit=false` (default), the linked actor also terminates. |

Both are location-transparent: `ActorDownNotification` is routed via `ActorRegistry::tell()` regardless of node.

### Schema Versioning

`actor_state_schema_version` on `Actor` and `Checkpoint` tracks serialization format independently of proto field numbers. Same version = direct load; older = migrate forward; newer = reject (upgrade code first). Enables safe rolling upgrades for long-lived virtual actors.

---

## 7. WASM / WIT Integration

WIT files: `wit/plexspaces-actor/` (25 files).

### Two Actor Worlds

**`plexspaces-actor`** (typed world, for Rust actors):
- Full WIT-typed interfaces
- Exports `native-actor`
- Imports: `logging`, `messaging`, `tuplespace`, `channels`, `durability`, `workflow`, `blob`, `keyvalue`, `process-groups`, `locks`, `registry`

**`actor-world`** (polyglot world, for Python/TypeScript/Go):
- Simplified JSON-over-strings "host" interfaces
- Exports `actor`
- Imports: `host-logging`, `host-actor`, `host-kv`, `host-ts`, `host-locks`, `host-blob`, `host-pool`, `host-shard`, `host-http`, `channels`, `registry`

### Host Function Implementation

| File | Purpose |
|---|---|
| `wasm-runtime/src/component_host.rs` | WIT bindgen! typed host trait implementations |
| `wasm-runtime/src/simple_component_host.rs` | JSON-string polyglot host implementations |
| `wasm-runtime/src/instance.rs` | Instance lifecycle; manages both module and component instances |
| `wasm-runtime/src/instance.rs` (`HostLinkers`) | Host linkers built once per engine and reused by every instantiation; one Store serves an actor for its whole life and instances are never recycled between actors |
| `wasm-runtime/src/host_functions.rs` | HostFunctions struct bridging WIT traits → Rust service implementations |

### Known WASM Bottlenecks

- **Store reinstantiation per message: FIXED (2026-12-17).** wasmtime#8943 was a missing `post_return` in the reporter's code, not a runtime bug; one Store now serves an actor for its life (`instance.rs` `handle_message_component`). See `docs/wasm-performance.md` for before/after numbers.
- **Python interpreter memory per actor (measured 2026-12-18, Linux, wasmtime 48.0.12)**: 7.6 MiB RSS but 1.2 MiB physical (cgroup) per actor, because the copy-on-write image is shared; Rust is 188-227 KiB RSS and 79 KiB physical, and 40,000 Rust actors ran in one process. macOS overstates memory about 2.7x (no copy-on-write images). The owner stopped the memory experiments (pooling would cap concurrent actors); see "Experiments considered and not pursued" in `docs/wasm-performance.md`.
- **Fuel is version-dependent**: wasmtime 48 meters about 15x more units than 25; the Python guest's start-up costs 16 to 32 million units. A tuned `max_fuel` must be re-measured after a runtime upgrade.
- **Memory maps**: the 40,000-actor run used a container with `vm.max_map_count` 262,144. A host at the 65,530 default has not been tested and may need it raised before tens of thousands of actors per process.

### WASM Component Model — Canonical ABI Alignment Rules

The Wasmtime canonical ABI **checks retptr alignment** at runtime and traps on misalignment. This is critical for Go (TinyGo) SDK host imports that use a shared return buffer.

**Rule**: The `retArea` buffer in `sdks/go/plexspaces/host_imports.go` MUST be typed as `[2]uint64` (not `[16]byte`). A `[16]byte` has 1-byte natural alignment; TinyGo may place it at a 4-byte-aligned address, causing Wasmtime to trap when a host function returns `result<u64, ...>` (which requires 8-byte alignment).

**Affected WIT return types and their alignment requirements:**

| WIT return type | Canonical ABI alignment | Example functions |
|---|---|---|
| `result<_, actor-error>` | 4 bytes | `alarm-set`, `alarm-delete`, `kv-put`, `kv-delete` |
| `result<string, actor-error>` | 4 bytes | `kv-get`, `ask`, `send-after` |
| `result<u64, actor-error>` | **8 bytes** | `alarm-get`, `kv-get-ttl`, `kv-increment` |
| `result<s64, actor-error>` | **8 bytes** | `kv-increment` |
| `result<bool, actor-error>` | 4 bytes | `kv-cas` |

**Symptom of violation**: Wasmtime traps with `error while executing at wasm backtrace: <unknown>!<wasm function N>` during a host import call. The trap originates in the component-model adapter's alignment check, not in the Rust host function or the Go code.

**How to verify**: Use `wasm-tools print actor.wasm | grep -B2 'rawHostAlarmGet'` to find the retptr address (the `i32.const NNNNN` before the call). Check `NNNNN % 8 == 0`. If not, the buffer has insufficient alignment.

---

## 8. SDK Design Contract

The SDK is a **decorator** — it removes boilerplate for application developers. It must not re-implement or duplicate core logic. Core logic lives in Rust crates only.

### Available Annotations (`sdks/rust/plexspaces-sdk`)

| Annotation | Behavior | Use Case |
|---|---|---|
| `#[gen_server_actor]` | GenServer | Request/reply actors |
| `#[event_actor]` | GenEvent | Fire-and-forget event handling |
| `#[fsm_actor]` | GenStateMachine | Finite state machine |
| `#[fsm_actor(states=["a","b"], initial="a")]` | GenStateMachine | FSM with explicit states |
| `#[workflow_actor]` | Workflow | Durable workflow orchestration |
| `#[actor(facets=["timer"])]` | Custom | Custom behavior with facets |

### Handler Annotations

| Annotation | Semantics | Return Type |
|---|---|---|
| `#[handler("op")]` | call (GenServer default) | `Result<Value, BehaviorError>` |
| `#[handler("op", call)]` | Explicit call | `Result<Value, BehaviorError>` |
| `#[handler("op", cast)]` | Fire-and-forget | `Result<(), BehaviorError>` |

### Spawn Helpers

```rust
use plexspaces_sdk::{spawn, spawn_with_facets, spawn_with_storage};

// Use proper tenant/namespace — NEVER RequestContext::internal()
let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());

let actor_ref = spawn(&ctx, service_locator, actor_id, "ns", actor).await?;
let actor_ref = spawn_with_facets(&ctx, service_locator, actor_id, "ns", actor, facets).await?;
let actor_ref = spawn_with_storage(&ctx, service_locator, actor_id, "ns", actor, storage).await?;
```

### Message Helpers

```rust
use plexspaces_sdk::{call_message, cast_message, json};

// Request-reply
let request = call_message(json!({ "action": "get_balance" }));
let reply = actor_ref.ask(request, Duration::from_secs(5)).await?;

// Fire-and-forget
let event = cast_message(json!({ "event": "user_login" }));
actor_ref.tell(event).await?;
```

**Forbidden patterns** (do not use, do not document):
- `ActorFactory` directly for spawning
- Manual `Message { id: ..., message_type: ..., ... }` construction
- Implementing `Actor` trait manually when SDK annotations exist
- Referencing `ActorTrait` or `Message::new` in docs/examples

### Polyglot Consistency

SDK behavior must be consistent across Rust, Python, TypeScript, and Go. Proto data models are compiled to Python/Go/TypeScript for polyglot type consistency. Same semantics and naming where the abstraction maps across languages.

### ShardGroup SDK Typed API

All four SDKs expose shard group operations through typed request structs derived from `actor_runtime.proto`. Raw dicts/maps are NOT accepted. The canonical field names follow each language's conventions:

| Proto field | Python | Go | TypeScript | Rust |
|---|---|---|---|---|
| `group_id` | `group_id: str` | `GroupID string` | `groupId: string` | `group_id: String` |
| `actor_type` | `actor_type: str` | `ActorType string` | `actorType: string` | `actor_type: String` |
| `shard_count` | `shard_count: int` | `ShardCount int` | `shardCount: number` | `shard_count: u32` |
| `query` (ScatterGather) | `query: dict` | `Query map[string]any` | `query: Record<string,unknown>` | `query: Value` |
| `shard_responses` | `.shard_responses: list[dict]` | `.ShardResponses []map[string]any` | `.shardResponses: ShardQueryResult[]` | — |

**Wrong** (old dict form): `host.create_shard_group({"group_id": ..., "actor_type": ...})`
**Correct** (new typed form):

```python
# Python
from plexspaces import CreateShardGroupRequest, ScatterGatherRequest, NodePlacement
group = host.create_shard_group(CreateShardGroupRequest(
    group_id=group_id, actor_type="WorkerActor", shard_count=8,
    placement=NodePlacement(strategy="from_registry")
))
result = host.scatter_gather(ScatterGatherRequest(
    group_id=group.group_id, query={"op": "process", "data": batch}
))
for resp in result.shard_responses:
    payload = resp.get("payload", {})
```

```go
// Go
group, err := host.CreateShardGroup(plexspaces.CreateShardGroupRequest{
    GroupID: groupID, ActorType: "WorkerActor", ShardCount: 8,
    Placement: plexspaces.NodePlacement{Strategy: "from_registry"},
})
result, err := host.ScatterGather(plexspaces.ScatterGatherRequest{
    GroupID: group.GroupID, Query: payload, TimeoutMs: 30000,
})
for _, resp := range result.ShardResponses { ... }
```

```typescript
// TypeScript
import type { CreateShardGroupOptions, ScatterGatherOptions } from '@plexspaces/sdk';
const group = host.createShardGroup({
    groupId, actorType: 'WorkerActor', shardCount: 8,
    placement: { strategy: 'from_registry' },
} as CreateShardGroupOptions);
const result = host.scatterGather({
    groupId: group.groupId, query: { op: 'process', data: batch }, timeoutMs: 30000,
} as ScatterGatherOptions);
for (const resp of result.shardResponses) { const payload = resp.payload; }
```

**Key invariants**:
- `query` (not `payload`) is the canonical field for scatter-gather content
- `shard_responses` (not `responses`) is the canonical key in ScatterGatherResponse
- `CreateShardGroupResponse` returns typed struct — access `.group_id` (Python), `.GroupID` (Go), `.groupId` (TS) — not `.get("group_id")`

### WASM Wire Layer — Proto-First Direct Encoding

**Principle**: WASM wire functions accept **typed request structs directly** — no `map[string]any` intermediary. The old `shardReqToMap` conversion layer was removed.

```go
// OLD (removed): map[string]any intermediary
m, _ := shardReqToMap(req)          // req → map[string]any
hostWireScatterGatherRequest(m)     // map → proto bytes

// NEW (current): direct proto encoding
hostWireScatterGatherRequest(req)   // ScatterGatherRequest → proto bytes directly
```

**Why**: Eliminates a class of TinyGo WASM crashes. The intermediary map creation forced `map[string]any` values (like `req.Query`) to be stored as `any` in another `map[string]any` — which corrupts a function-table entry in TinyGo's hashmap runtime when `encoding/json` is linked in.

**TinyGo WASM function-table corruption — root cause** (DO NOT VIOLATE):

TinyGo compiles Go to WASM using LLVM. Certain stdlib imports inject entries into the WASM
function table at link time. When `encoding/json` or `fmt` are linked, their init functions
add `fmtsort`'s comparison function at a table slot that collides with an actor interface
method dispatch (`Handle$invoke`). The result: at runtime, `call_indirect` calls the wrong
function and traps.

**FORBIDDEN anywhere in a TinyGo WASM actor or its linked SDK:**
- `encoding/json.Marshal(...)` — links `fmtsort` (the sort used for map key ordering in JSON)
- `fmt.Sprintf(...)`, `fmt.Errorf(...)`, `fmt.Sscanf(...)` — interface dispatch via `%v`/`%d`/`%w` verbs

**SAFE alternatives:**
- `json.Unmarshal(...)` — decoding only, does not link fmtsort
- `plexspaces.SafeMarshal(map[string]any{...})` — type-switch encoder, no fmtsort
- Raw string building: `` `{"k":` + strconv.Itoa(n) + `}` ``
- `strconv.Itoa`, `strconv.FormatInt` instead of `fmt.Sprintf("%d", n)`
- `errors.New("msg " + s)` instead of `fmt.Errorf("msg %s", s)`

**SDK fix applied (2026-10-12)**: `sdks/go/plexspaces/host_wasm.go` — removed all `fmt.*`
calls: replaced `fmt.Sprintf` with string concat + `strconv`, `fmt.Errorf` with `errors.New`,
`fmt.Sscanf` with `strconv.Parse*`. The last remaining fallback `fmt.Sprintf("%v", payload)`
in `marshalPayload` was replaced with `SafeMarshal(payload)`.

**TinyGo WASM `map[string]any` write rules** (still applicable):
1. Writing `m[key] = value` is safe ONLY when `m` was declared as a local variable in the **same function scope** (map literal or `make(map[string]any)`)
2. Writing to a `map[string]any` passed as a function **parameter** — CRASHES (corrupted `call_indirect`)
3. Storing a `map[string]any` returned from a function as an `any` **value** in another map — CRASHES
4. Safe alternative for helpers that need to produce multiple values: return flat primitives (`float64`, `string`) and let the caller write them into its own local map
5. `for k, v := range m` reads from a map — safe regardless of how `m` was acquired
6. `append(slice, mapValue)` to `[]any` — safe (slice append uses a different code path)

**Stats encoding fix** (applied 2026-10-03): `wasmParseScatterGatherStatsFlat(data []byte) (queried, responded, failed, maxLatencyMs float64)` returns primitives. Callers write `_stat_*` keys into their own local `out` map. The `host.go` `ScatterGather` reconstructs `Stats map[string]any` from these flat keys.

**Proto-first roadmap** — next steps toward full proto adoption in Go SDK:
- Current: `Query map[string]any` serialized via `SafeMarshal` → JSON bytes in proto `CommonMessage.payload`
- Future: typed proto message for query content (actor-defined message types compiled from `.proto`), eliminating `map[string]any` for query/response payloads
- Prerequisite: define per-actor proto schemas and generate Go types; actors use `proto.Marshal` / `proto.Unmarshal` instead of `json.Marshal` / `json.Unmarshal`

---

## 9. Tenant Isolation (Security Requirement)

Every operation must be scoped to a tenant. This is a hard security requirement, not optional.

```rust
// FORBIDDEN — bypasses tenant isolation
let ctx = RequestContext::internal();

// CORRECT — explicit tenant/namespace
let ctx = RequestContext::new_without_auth("tenant-id".into(), "namespace".into());

// CORRECT — extracted from gRPC request
let ctx = extract_request_context(&request)?;
```

- `tenant_id`: from JWT claim (if auth enabled), or explicit in `new_without_auth`
- `namespace`: from request parameter; WASM app-id populates namespace
- Two-level isolation key: `(tenant_id, namespace, actor_type)` for O(1) lookups
- `RequestContext::internal()` is acceptable ONLY in `Node::new()` / `ServiceLocatorImpl::new()` system initialization; must be documented with a comment explaining why

---

## 10. ID and Naming Conventions

| Rule | Correct | Forbidden |
|---|---|---|
| All IDs | `ulid::Ulid::new().to_string()` | `uuid::Uuid::new_v4()` |
| ActorId construction | `ActorId::build(...)` / `ActorId::parse(...)` | Manual string format/parse |
| Shard group vocabulary | `BroadcastShardGroup`, `ReduceShardGroup` | MPI names in public APIs |
| Debug logging | Behind `tracing::enabled!(Level::DEBUG)` check | Unconditional `eprintln!` |

MPI conceptual mapping is **documentation-only** — never in type/function names.

---

## 11. Storage Factory Pattern

Each storage crate exposes a proto-config-driven factory:

```rust
// Example: keyvalue factory
create_keyvalue_store_from_runtime(&RuntimeConfig) -> Arc<dyn KeyValueStore>
```

`initialize_services_impl` in `services` is a thin orchestrator that calls these factories and registers the trait objects into `ServiceLocatorImpl`. No environment variable reading in service initialization code — `ConfigManager` owns all env-var binding.

Backends by environment:

| Environment | KV/Locks/Journal | TupleSpace | ObjectRegistry |
|---|---|---|---|
| Tests | SQLite in-memory | SQLite in-memory | SQLite in-memory |
| Single-node | SQLite embedded | SQLite embedded | SQLite embedded |
| Production | PostgreSQL | Redis | PostgreSQL |
| Cloud | DynamoDB | Redis | DynamoDB |

---

## 12. Observability

**Metrics**: `metrics::counter!`/`histogram!`/`gauge!` calls use the `metrics` crate facade (no-op without recorder). Phase 1 installed `metrics-exporter-prometheus` recorder. `MetricsService` gRPC exposes `export_prometheus()`. `MetricsServiceAccess::export_prometheus_text()` is the in-process Prometheus exposition; the node injects the one `MetricsServiceImpl` into the readers (node routes, dashboard, node service) and the services that admit metric scopes.

**Logging**: All debug logs must be gated. Use structured logging via `tracing` crate. No `eprintln!` in committed code. No temporary debug logs.

**Tracing**: `request_id` (ULID) propagates across the entire workspace for end-to-end correlation. `grpc-middleware` handles distributed tracing instrumentation.

**Histogram quantiles**: histograms render as Prometheus summaries; each quantile is a separate series. Default is p50/p90 only. Override globally with `RuntimeConfig.metrics.quantiles` (release YAML `runtime.metrics.quantiles`, validated by `plexspaces_common::metrics_config`). The recorder is process-global (`install_metrics_recorder(&MetricsConfig)`, first installer wins); the exporter has no per-metric quantiles.

**Actor-level metrics**: `ActorMetrics` (unified, replaces old per-crate `lazy_static!` prometheus metrics). Labels scoped to `(tenant_id, namespace, actor_type)` — never per-instance, which would cause cardinality explosion at scale.

---

## 13. Parallel / Collective Operations

Pure parallel helpers (reduction operations, stats computation, collective message construction, result conversion) live in `crates/actor/src/parallel.rs`. This module has no service state, no gRPC dependencies, and is independently testable.

Services (`crates/services/src/actor_service/`) are thin controllers: handle gRPC request/response, request context extraction, shard group state (`RwLock`), and parallel fan-out orchestration. They delegate all pure computation to `plexspaces_actor::parallel`.

Built-in reductions only: `CollectiveReduction` enum (SUM, PRODUCT, MAX, MIN, BOOL_AND, BOOL_OR, CONCAT). Do not introduce arbitrary user-defined reducer functions over RPC.

`BarrierShardGroup` is built on broadcast semantics with round tracking. Do not use or revive tuplespace barrier APIs.

---

## 14. Additional Runtime Primitives

### Process Groups (Erlang pg2)

`plexspaces-actor` (via `process_groups` proto service) provides distributed pub/sub group membership. Actors join/leave named groups; messages are broadcast to all members. Implemented in `crates/actor/` with multi-backend storage. Used for distributed event broadcasting without explicit routing.

### Elastic Pool

`crates/elastic-pool/` — pool and scaling logic with checkout/checkin semantics, available on a node when `runtime.pools` defines templates: tenant/namespace-scoped `ElasticPoolService` (every call takes a `RequestContext`), pools created on a scope's first checkout, real actor workers through the node's `ActorFactory`, per-scope quota (`runtime.pool_quota`), checkin ownership. The `PoolService` gRPC server and a `pool-create` host call are not built (stage 2). See the tracker entry 2026-12-01 "NW-10".

### Application Spec / ChildSpec

`ApplicationSpec` (proto: `application/application.proto`) is the deploy unit — a set of `ChildSpec` entries describing actors to supervise. `crates/application/` translates each `ChildSpec` into an `ActorSpawnSpec` at spawn time. The Erlang OTP application callback pattern: `start → init_children → supervisor_tree_up`.

---

## 16. gRPC Services Architecture

All gRPC services are thin wrappers. The pattern is:

```
gRPC handler (in services/) → extracts RequestContext → calls business logic (in actor/ or storage crates) → returns proto response
```

Services must not contain business logic. Business logic that is shared across gRPC/local/SDK/WIT must live in the appropriate `crates/` module.

All gRPC clients are created via `GrpcConnectionManager` (in `actor` crate). Direct `tonic` channel construction is forbidden.

Communication surfaces:
- **gRPC + Protobuf** — primary protocol
- **HTTP/REST gateway** — same TCP port as gRPC; Axum router merged in `node` via `GrpcHttpServerBuilder`; REST-only deploy endpoints at 100MB limit (avoids gRPC 5MB ceiling)
- **WebSocket** — `/ws` upgrade; binary protobuf `WsFrame`; for thin nodes and browser clients
- **JWKS endpoint** — `/.well-known/jwks.json` for ES256 public key distribution

---

## 17. Code Quality Rules

### No Duplicate Abstractions

Each type or concern has exactly one canonical definition. Other crates re-export via `pub use`, never re-define. Orphaned `.rs` files not included in any `mod.rs` / `lib.rs` must be deleted immediately.

### Cyclic Dependencies

Resolve by design (traits, layering, new crates) — never with hacks or backdoors. The `service-traits` crate is the established pattern for this. If you encounter a cycle, add a trait to `service-traits` rather than creating a workaround.

### Deep Modules over Shallow Modules

Prefer deep modules (rich functionality behind a narrow interface) over shallow modules (many tiny files with thin wrappers). See https://softengbook.org/articles/deep-modules.

### Testing

- TDD: write the failing test first, then the implementation
- 90%+ branch/line coverage
- No sleeps in tests — use condition variables or other robust synchronization primitives
- No mocking of code we own — test real behavior
- Tests call actual methods and verify side effects
- No empty tests, no unused variables in tests
- Use `test-utils` crate for shared test infrastructure
- Targeted `cargo test -p <crate> --lib` during iteration; `make test` before merge

### Comments

- Explain **why**, not what
- Do not put "production grade" in comments — the design should be production-grade by default
- No refactoring noise: do not add comments like "X moved to Y" or "Z deleted"
- No backward-compatibility shims or comments like "kept for legacy"
- No TODO/FIXME in committed code — every change is complete

---

## 18. Known Active Work Items

From `PROJECT_TRACKER.md` (last updated 2026-09-03):

**Active blockers:**

| Issue | Location | Fix Path |
|---|---|---|
| Python WASM actor memory (~20 MiB in the footprint bench) | interpreter image per Store | Measure first: `docs/wasm-performance.md`; candidates: pre-initialised snapshot, pooling allocator with CoW, idle hibernation |
| Actor overhead ~19KB/actor (target 1-2KB) | Multiple: Tokio stack, mailbox pre-alloc, DashMap | Flamegraph at 100K/200K; reduce mailbox channel capacity; 64KB Tokio task stacks |
| `ActorFactory::spawn_actor()` takes 7 params | actor crate | Migrate to `&ActorSpawnSpec` parameter (~50 mock impls to update) |

**Test counts (last clean build, 2026-09-03):**
plexspaces-actor: 325 | plexspaces-services: 293 | plexspaces-node: 167 | plexspaces-wasm-runtime: 84 | plexspaces-journaling: 182 | plexspaces-common: 110 | plexspaces-application: 79 | plexspaces-workflow: 34 | plexspaces-grpc-middleware: 71

---

## 19. Pre-Commit Checklist

Before considering any work done:

- [ ] `make build` passes with zero errors
- [ ] `make test` passes — all tests green
- [ ] `make test-examples` passes (where applicable)
- [ ] No temporary or debug-only logging left (`eprintln!`, ungated debug statements)
- [ ] No hacks, duplicate abstractions, or unresolved cyclic dependencies
- [ ] New/changed code has tests and meets 90%+ coverage bar
- [ ] Public APIs and non-obvious logic are commented; `docs/*.md` (and related READMEs) are updated
- [ ] No backward-compat, legacy, or dead code introduced; any found in the change set is removed
- [ ] SDK/docs use node-based spawn, annotation-based actors, and canonical message constructors; deprecated patterns (`ActorTrait`, `actor-factory`, `Message::new`) replaced where applicable
- [ ] `PROJECT_TRACKER.md` updated for meaningful feature/bug work

---

## 20. Embedded Rust Example Reference

Embedded examples are self-contained single-binary applications under `examples/rust/embedded/`. They start a node, spawn actors, run logic, print results, assert correctness, and shut down — all in `main()`. No external server needed.

### Canonical File Layout

```
examples/rust/embedded/<name>/
├── .cargo/config.toml        # MANDATORY: shared target dir
├── Cargo.toml                # standalone [workspace], deps reference ../../../../crates/*
├── Cargo.lock                # pinned deps (copy from a working example if AWS deps fail)
├── src/main.rs               # single-file binary
├── test.sh                   # build + run + assert output strings
└── README.md                 # what it demonstrates, how to run, references to main docs
```

### `.cargo/config.toml` (every example must have this)

```toml
[build]
target-dir = "../../../../target"
```

### Node Startup (Correct API)

```rust
use plexspaces_node::NodeBuilder;

// NodeBuilder::new() takes exactly ONE argument: the node ID string.
// There is NO .with_node_id() method.
let node = NodeBuilder::new("my-example-node")
    .with_clustering_enabled(false)    // embedded = no clustering
    .build_started()                   // returns Arc<Node>, no Result (no ?)
    .await;

let service_locator = node.service_locator();   // Arc<ServiceLocatorImpl>

// Shutdown at the end:
node.shutdown(Duration::from_secs(5)).await?;
```

**Common mistakes**:
- `NodeBuilder::new()` with 0 args — compile error (takes 1 string arg)
- `.with_node_id("...")` — does not exist; node ID goes in `new()`
- `.build().await?` — `build()` returns `Node` (not `Arc<Node>`); prefer `build_started()`
- `.build_started().await?` — `build_started()` returns `Arc<Node>`, not `Result`; no `?`

### Actor Spawn (SDK helpers)

```rust
use plexspaces_sdk::{spawn, spawn_with_facets, RequestContext};

let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());

// spawn returns Result<ActorRef, Box<dyn Error + Send + Sync>>
// For anyhow examples, convert with .map_err():
let actor_ref = spawn(&ctx, service_locator.clone(), "actor-name", "namespace", actor)
    .await
    .map_err(|e| anyhow::anyhow!("spawn: {}", e))?;

// With facets:
let actor_ref = spawn_with_facets(
    &ctx, service_locator.clone(), "actor-name", "namespace", actor,
    vec![Box::new(some_facet)],
).await.map_err(|e| anyhow::anyhow!("spawn: {}", e))?;
```

### Channel Usage (import the trait)

```rust
// The Channel trait MUST be imported for .send()/.receive() to work on
// Arc<InMemoryChannel> or any other Channel implementor:
use plexspaces_channel::{Channel, InMemoryChannel};

// InMemoryChannel::new() returns ChannelResult<Self> — convert for anyhow:
let channel = Arc::new(
    InMemoryChannel::new(channel_config)
        .await
        .map_err(|e| anyhow::anyhow!("channel: {}", e))?,
);

// channel.send() also returns ChannelResult<String>:
channel.send(msg).await.map_err(|e| anyhow::anyhow!("send: {}", e))?;
```

### Message Construction and Ask/Tell

```rust
use plexspaces_sdk::{call_message, cast_message, json};

// Fire-and-forget:
let msg = cast_message(json!({ "action": "process" }));
actor_ref.tell(msg).await?;

// Request-reply (ask helper pattern from web_crawl example):
async fn ask(actor_ref: &ActorRef, ctx: &RequestContext, op: &str, payload: Value) -> Result<Value> {
    let mut msg = call_message(payload);
    msg.message_type = op.to_string();
    let reply = actor_ref.ask(ctx, msg, Duration::from_secs(30)).await
        .map_err(|e| anyhow::anyhow!("ask {op}: {e}"))?;
    let v: Value = serde_json::from_slice(&reply.payload)
        .map_err(|e| anyhow::anyhow!("parse reply from {op}: {e}"))?;
    Ok(v)
}
```

### Benchmark Table Pattern

Every embedded example should include a scaling benchmark with assertions. See `web_crawl` and `job_queue` for the canonical pattern:

1. **Per-phase timing** — measure spawn, enqueue, relay, etc. separately
2. **Scaling sweep** — run with 1/N/2N/4N workers, compute jobs/sec, speedup, efficiency%
3. **ASCII table** — `┌─────┐` box-drawing for results
4. **Assertions** — `assert_eq!` on delivered counts, `assert!` on throughput > 0
5. **Patterns footer** — list key PlexSpaces patterns demonstrated

### test.sh Pattern

```bash
#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"

# Step 1: Build
cd "$SCRIPT_DIR"
CARGO_TARGET_DIR="${REPO_ROOT}/target" cargo build 2>&1 | tail -3

# Step 2: Run and capture output
OUTPUT=$(CARGO_TARGET_DIR="${REPO_ROOT}/target" cargo run 2>&1)
echo "$OUTPUT"

# Step 3: Assert on output strings (at least 2-3 checks)
PASS=0
echo "$OUTPUT" | grep -q "assertion string 1" && PASS=$((PASS + 1))
echo "$OUTPUT" | grep -q "assertion string 2" && PASS=$((PASS + 1))
echo "$OUTPUT" | grep -q "assertion string 3" && PASS=$((PASS + 1))

[ "$PASS" -ge 3 ] && echo "All tests passed" || { echo "FAIL"; exit 1; }
```

### Adding a New Example to CI

After creating the example, add its path to the `EXAMPLES` list in the `test-examples` Makefile target so it is built during CI.

## 21. Flow Control Use Cases (job_queue examples)

The `job_queue` examples (Rust embedded, Go/Python/TypeScript/Rust WASM) demonstrate five flow control use cases on top of the base outbox/relay/AIMD infrastructure:

| UC | Name | Key Mechanisms | What It Shows |
|----|------|---------------|---------------|
| UC1 | Thundering Herd Protection | Bounded mailbox + AIMD sawtooth | 50 workers, 200 simultaneous jobs — MailboxFull → DeliveryError::Capacity → AIMD halves, recovers additively |
| UC2 | Config Wave Deploy | Config server actors with bounded mailbox, wave-based dispatch | 3 config servers, 3 waves × 30 workers — bounded fan-out with backpressure |
| UC3 | Heartbeat Coalescing (OVERWRITE) | `conflict_resolution=OVERWRITE`, `idempotency_key` | 50 rapid heartbeats with same key → only latest queued (LWW coalescing) |
| UC4 | Telemetry Fast-Path with Outbox Fallback | tell() fast-path, OutboxRelay fallback on rejection | 100 events to collector (max_concurrent=3) — tell succeeds or falls back to outbox |
| UC5 | Reliable Offline Delivery | SQLite-backed channel, send_at backoff, delivery_count, DLQ | 100 jobs via durable channel with retry + exponential backoff + dead-letter queue |

### send_at Backoff (added in flow control improvements)

The OutboxRelay now uses **real** exponential backoff via the `send_at` DB column:
- On nack with delay: `UPDATE SET send_at = now + delay, delivery_count = delivery_count + 1`
- On dequeue: `WHERE (send_at = 0 OR send_at <= now) ORDER BY send_at ASC, created_at ASC`
- `delivery_count` is persisted in the DB and survives relay restarts (was previously in-memory only)
- Channel trait: `nack(&self, message_id, requeue, delay: Option<Duration>)` — all 11 backends updated

### Observability

Channel, mailbox and outbox metrics are bounded counters/gauges only (no histograms); the authoritative list is in [docs/metrics.md](docs/metrics.md) (`plexspaces_channel_backend_operations_total`, `plexspaces_mailbox_*`, `plexspaces_outbox_*`).

---

## 22. Simplification Effort — per-crate design changes

Ongoing crate-by-crate pass (plan: `~/.claude/plans/…`). Rules: every design decision is approved first; proto-first; no dead code or backward-compat shims; only `cargo check/test -p` until the whole effort ends. Decisions: summary quantiles only (global, default p50/p90); integration tests move to node; leaf crates merge into hosts (~21–24 packages, persistence/journaling stay separate); `ServiceLocatorBase` merged into `ServiceLocator` after narrow DI (done). Each crate must also meet: file names match contents, no oversized functions, zero warnings, README/docs accurate.

**Done**

| Crate | Key changes |
|---|---|
| `proto` | `RuntimeConfig.metrics` (`MetricsConfig.quantiles`). `config.proto` moved to `proto/plexspaces/v1/config/` (Go allows one package per directory; `make proto` now succeeds for Rust/Python/TS/Go). Unused `prv/persistence` proto and `ReleaseError`/`ReleaseErrorCode` removed. `build.rs` grpc-gate post-processing is idempotent. Default restart window (60s) documented in `supervision.proto`. |
| `actor` / `application` / `grpc-middleware` (proto-mirror cleanup) | `ActorState` is the proto enum (failure text lives in `error_message`). Proto→runtime conversions are single `TryFrom<&SupervisorSpec> for SupervisionStrategy`, `TryFrom<&ChildSpec> for RestartPolicy` and `RestartPolicy::to_proto`; unknown enum values now error instead of silently defaulting. grpc-middleware `LogLevel` removed (uses `tracing::Level`). Still hand-written on purpose (carry data the proto lacks): `ExitReason`, persistence `JournalEntry`/`ExecutionContext`, firecracker supervisor types. |
| `lattice` → `tuplespace` | CRDTs are `plexspaces_tuplespace::crdt` (also `plexspaces::lattice`); the `lattice` crate is gone. |
| `common` | TOML release parser deleted (node loads YAML only; docs say `release.yaml`). New `metrics_config` (quantile validation). Removed dead `aws_config` module, ~15 zero-use pub items, unused deps, the `RequestContextExt::to_proto` shim. `circuit_breaker` is one file. `initialize` is 21 lines of named steps (`apply_storage_paths`, `apply_provider_defaults`, `apply_node_overrides`, `apply_security_overrides`, …; env > spec > default via `env_then_spec`). `create_default_release_config` is sync, built from `default_node/runtime/security`. README added. |
| `services` / `node` (touched) | `install_metrics_recorder(&MetricsConfig)` runs after runtime config resolution; node no longer falls back to an unparsable `release.toml`. |

| `tuplespace` (+ `service-traits`, `actor`, `services`, `application`, `node`) | Spaces are scoped per `(tenant, namespace)` and created by `TupleSpaceFactory` (`RuntimeConfig.tuplespace_provider`; unset = in-memory; SQL providers use `RuntimeConfig.db`). Callers (gRPC, `ActorContext::get_tuplespace`, WASM, dashboard) resolve the space from the caller's tenant/namespace; the shared blank-tenant space and four wrapper copies are gone. Storage backends (SQL/Redis/DynamoDB) implement `TupleSpaceStorage::scoped` and atomic `take(limit)`; one conformance suite covers all. `tuplespace/src/mod.rs` split into `tuple`/`pattern`/`lease`/`error`/`space`/`factory`. |
| `locks` → `keyvalue::locks` (+ `facet`, `actor`, `scheduler`, `journaling`, `wasm-runtime`) | The crate is gone; `plexspaces_keyvalue::locks`. `LockManager` has required `try_acquire_lock` and a provided waiting `acquire_lock` (honours `additional_wait_time_ms`/`refresh_period_ms`). Every backend is atomic: SQL `SqlLockManager` (one upsert/conditional statement per op, Postgres works), Redis (hash + Lua, `key_segment`-encoded keys), DynamoDB (conditional Put/Update/Delete), memory (single critical section). Shared `conformance` suite runs on all five backends. Renew checks holder + liveness, not version; a new holder starts with empty metadata. Facet uses `LockManager` directly (duplicate trait and both adapters deleted). Unused error variants, per-op metrics, DDB GSI/`schema_version` removed. |
| `keyvalue` (+ `actor`, `services`, `node`) | One KV trait (`plexspaces_common::KeyValueStore`); backends `SqlKVStore` (SQLite+PostgreSQL via shared `sql_pool`), `RedisKVStore` (per-scope key index, Lua `cas`/`increment`), `DynamoDBKVStore`, `BlobKVStore` all pass one `conformance.rs`, verified on Postgres 16 / Redis 7 / DynamoDB Local. Uniform semantics: literal prefix listing, whole-second TTL (zero = expired, `put` clears, `cas`/`increment` keep), 8-byte BE counters, overflow = `SerializationError`, exact (tenant, namespace) scoping. Factory: `create_keyvalue_store_from_runtime` (`RuntimeConfig.keyvalue_provider`, field 20, else `db`). gRPC `KeyValueService` (`services/keyvalue_service.rs`) is a thin one-call-per-RPC wrapper that validates the proto limits and takes tenant+namespace only from auth. TTL writes amortize best-effort sweeps (SQL every 32nd, blob every 64th, Redis index prune every 64th). |
| `blob` (+ `node`, `services`, `application`, `dashboard`) | Depends on `common`/`service-traits`/`keyvalue` (shared `build_object_store`), not `actor`; startup wiring is `node/src/blob_startup.rs`; REST runs behind the node's JWT check (`verify_request_claims`, cookie auth only for GET); every repository op scopes to exactly (tenant, namespace) (SQL and DynamoDB; DynamoDB keys use `key_segment`); gRPC download streams; presigned URLs only for s3/embedded (`s3-backend`). Hyper handler, orphan config and `services/blob_service` deleted. |
| `facet` + `service-traits` + `elastic-pool` + `test-utils` (+ `actor`, `journaling`, `channel`, `services`, `node`) | `facet` is split into named files (no `mod.rs`/`r#mod`); container keeps facet types separately so locked facets are never skipped; metrics are bounded counters (no `method` label, no per-call histograms); `ExitReason` bridge is a typed `From` in `actor`; the five integration tests live in `node/tests/suite/facet_*`; facet has no dev-dependencies. `ServiceLocatorBase` is merged into `ServiceLocator`; journaling facet factories, `TimerFacet`, `ReminderFacet` and `ProcessGroupChannel` take narrow dependencies; `ActorFactory::as_any`, `get_actor_state_checker`, `NodeConnectionInfo` removed. `elastic-pool` depends only on proto + service-traits (not yet registered by the node - TODO); `test-utils` stays a dev-only crate with a README. |
| `channel` (+ `mailbox`, `outbox`, `db`, `keyvalue`, `actor`, `node`, `application`, `wasm-runtime`, `service-traits`) — phases 1-2 | **Scoping**: `create_channel(&RequestContext, config)` and every backend constructor take a `ChannelScope` (tenant+namespace, injective names); `ChannelService` methods take `&RequestContext`; one node-wide `ChannelServiceImpl` (registered in the locator in `initialize_services`, bounded: 10_000 messages/channel with a 5s send timeout → `ChannelError::Timeout`, 1024-message topic buffers with lag disconnect, 10_000 channels with idle eviction); wasm host uses the deploy-time tenant/namespace. **Queue contract** (`Channel` trait docs, `channel.proto`, README): `receive` claims for `visibility_timeout` (default 30s), `ack` deletes, `nack(requeue)` → `delivery_count+1`, expiry redelivers, retry budget → DLQ/drop, settle without claim → `MessageNotFound`; in-memory claims only with `delivery=AT_LEAST_ONCE`. Providers: in-memory (injected `Clock`), SQLite/Postgres `SqlChannel` (atomic claim, `SKIP LOCKED`, migration `008_channel_messages`), Redis (leases + Lua), SQS, Kafka; NATS/UDP/process-group `NotSupported`; capabilities incl. `competing_consumers`, `claim_expiry`. One shared `conformance.rs`. `SqlPool` lives in `plexspaces-db`. Metrics are bounded counters only (`plexspaces_channel_backend_operations_total`, `plexspaces_wasm_channel_operations_total`, `plexspaces_mailbox_*`). **Mailbox**: no `mod.rs`; one `MessageQueue`; durability decided in `persistence.rs` (durable provider or injected durable channel, else `MailboxError::PersistenceUnavailable`; no silent memory fallback); durable delivery is at-least-once (pump claims, actor loop acks/nacks, idempotency `claim`/`complete_record`/`abort_record`); overwrite is O(log n). **Outbox**: relays + AIMD limiter, histograms dropped. Phase 3 (done): `mailbox` and `outbox` are `plexspaces_channel::mailbox` / `::outbox` (features `mailbox`, `mailbox-sqlite`, `outbox`; the crates `mailbox` and `outbox` no longer exist); `OutboxScope` proto + `&RequestContext` constructors for `ConcurrencyLimiter`/`OutboxRelay`/`PartitionedOutboxRelay`; metrics labelled with tenant_id/namespace. Backlog: one wasm-runtime limiter per (tenant, namespace) across actors; broken examples (`genomic_workflow_pipeline`, `heat_diffusion`, `genomics_pipeline`, `matrix_vector_mpi`). Open: ack/fencing receipts in the `ChannelService` trait, typed timeout error to WASM guests, idempotency store for actor mailboxes, nack backoff. **Review round 1 invariants** (2026-10-20): a mailbox closes only channels it created and always stops its pump; idempotency keys are per mailbox (`<len>:<mailbox_id>:<key>`) with a read-only `peek`; the spawn caller's tenant is authoritative for mailbox+channel scope; every backend constructor rejects an empty tenant (`ChannelScope::validate`); `ChannelServiceImpl` is bounded per scope (1000 channels, 1 MiB messages) and globally (10_000 channels), eviction never calls backends, `shutdown` closes it for good; wasm guest channel API is at-most-once (`channel_ack/nack/subscribe` return `not-supported`, `timeout-ms = 0` polls); SQL expired-claim redelivery can lag one sweep interval; SQL/Redis dead-letter contents are not readable through the Channel API; SQLite pools keep `wal_autocheckpoint=1000`; db migrations are edited in place (001-019). |
| `workflow` storage + `common` paging (+ `services`, `node`) | `WorkflowStorage` has two backends (SQL on SQLite/PostgreSQL, DynamoDB) behind one conformance suite; `RuntimeConfig.workflow_provider` (field 21) selects the store through `create_workflow_storage_from_runtime`, unset = shared `db`. Resume replays the step history (`ResumeLog`), the executor heartbeats and writes are fenced (a closed step or a final execution is never rewritten, `ConcurrentUpdate`). See `crates/workflow/README.md` and [installation.md](docs/detailed-design.md#workflows). |
| `common::paging` (+ `workflow`, `services`) | One keyset paging helper (`PageRequest`, `Page`, scope-bound `v1.` tokens, `MAX_PAGE_SIZE` 1000 / default 100); storages reject bad limits, services clamp; all workflow storage lists, `ResumeLog::load` and the workflow service lists page, offset paging is gone there. DynamoDB layout: tenant-scoped keys, range-condition continuation on immutable sort keys. Known unbounded paths: [detailed-design.md](docs/detailed-design.md#workflows). |
| `workflow` runner (+ `node`) | The node owns one `WorkflowRunner` whenever workflow storage opens: it owns and heartbeats its executions (heartbeat in its own task), claims and resumes stale ones of dead nodes, and on stop aborts, joins and releases ownership. Parallel and map branches run inside the run's future; width is bounded. See [installation.md](docs/installation.md#workflow-runner). |
| `application` (tenant stamping) | `ApplicationManager::register(ctx, app)` binds a native application to the caller's tenant (a spec naming another tenant is refused). Caveat for failed registrations: [detailed-design.md](docs/detailed-design.md#application-lifecycle-and-node-shutdown). |
| `examples/genomics_pipeline`, `examples/genomic_workflow_pipeline` | `genomics_pipeline` runs as four authenticated nodes (local scripts or docker compose, per-node pool sizes through `APP_CONFIG_PATH`, one shared ES256 key, development key only); `genomic_workflow_pipeline` demonstrates workflow storage, resume and auto-recovery with its `scripts/`. See [genomics_pipeline](examples/rust/embedded/genomics_pipeline/README.md) and [genomic_workflow_pipeline](examples/rust/embedded/genomic_workflow_pipeline/README.md). |

**Open items carried forward**: Node re-calls `install_metrics_recorder` only to fetch the handle (add a handle getter); tests for first-install-wins and `runtime.metrics` reaching the recorder; `docs/openapi.json` regeneration; single serde-on-proto loader to replace the YAML mirror structs (~1k LOC, node pass); `ExitReason` dedupe, persistence-vs-journaling stack, `test_helpers`/`config_manager` renames, moving `KeyValueStore` out of `common`. Crate-3 carry-overs (2026-12-17: the `Any` boundary of `WasmRuntimeTrait`, the BlobServiceTrait downcast and blob `expires_at` enforcement are done; the empty-tenant blob call was only a test mock): DynamoDB blob repo and S3 presigning are compile-checked only; `tuple_service`/`keyvalue_service` still hold a `ServiceLocator` for auth; coverage not measured.

---

## 23. WASM Examples — test harness and recurring failure classes (2026-12-15)

`examples/test_all.sh [-c]` runs each `examples/{go,python,rust,typescript}/apps/<name>/test.sh` against the owner's nodes 8091/8094 (multi-node = the script mentions `8094`; it is passed `8091 8094`, else `8091`). The single `examples/test-common.sh` (sourced by every language's `test.sh`) has `render_app_config`, `deploy_app_to_nodes` (entry node last), `wait_for_registry_membership`, `assert_node_metrics`. Run a test alone on a scratch pair (ports 8095/8096, separate `HOME` for the node process only, `release-auth.yaml` with ports sed-replaced) and pass the ports as args (`bash test.sh 8095 8096`); never touch 8091/8094. In zsh use `${=args}` to split. Rust `abstractions/test.sh` needs `plexspaces-node-<port>.meta` (binary path + mtime) and a node binary newer than the spawn/role sources. Run the whole run under `caffeinate -dimsu` (a sleeping Mac stalls deploys and makes every actor idle-passivate on wake; idle time is wall-clock).

Failure classes already found (check these first in a new failing example):
- **Deploys to one node only** while the app spreads shards over the registry (`from_registry`): deploy to every node with `render_app_config` + `deploy_app_to_nodes`. Hardcoded second ports (8093) are wrong.
- **`seed_nodes` must be `host:port`** (the node's `application_seed_node_allowlist` is an exact match; `http://host:port` is refused with 403).
- **Test never deploys / counts error JSON as success** (`{"code":5,"message":"Actor not found"}` has no `error` key): build + zip + `deploy_app_to_nodes`; `check_ok` must also reject `code`. Actor ids in HTTP paths are `name:Type` (reversed order = not found); canonical id is `{name}//{type}::{namespace}@{node}` (never `split('/')[0]` for the application id).
- **Several specs share one behavior class**: the node picks the spec by `role`; `spawn`/shard calls must pass the role (Rust `spawn(class, name, role, args)`), else "No spec for behavior class ... matches role '<name>'".
- **Replies are wrapped** (`{"actor_id","payload":{...}}`): unwrap `payload` (and a JSON-string payload) before asserting. Go `host.Ask` now decodes JSON (`decodeAskReply`; `null` comes back as the text "null"); shard replies via `ShardResponseBody`; Go int64 from `StateDecode` (use an `asInt` helper). Python `host.kv.list` returns a list.
- **Resource limits per guest call**: fuel (default 10 billion) is a per-message budget; memory 64 MB per instance (TinyGo and Rust guests: stream/regenerate work in chunks, do not hold 100k events). Debug guest builds burn far more fuel than release. A trap now reports its reason (`caused by: wasm trap: all fuel consumed`).
- **`ScatterGather` broadcasts, it does not split**: the same query reaches every shard, so a leader that puts the events in the query gives each shard the whole batch (work grows with shards, strong scaling inverts, large JSON crosses the WASM boundary, workers can run out of memory). Send a tiny query (`start_idx`, `event_count`, `seed`) and let each worker generate its share (`log_pipeline`, `metrics_aggregation`, `cdc_pipeline`). Report wall time as the slowest shard per batch, not the sum of shard compute.
- **Stale example code**: `Cargo.toml` must use path deps (a pinned git tag v0.1.3 broke `web_crawl`), new proto fields (`request_id`) must be set, WIT module for `application_metrics_*` is `host_shard`, TS browser bundles derive WIT stubs from `sdks/typescript/src/generated`.
- **Reachability checks** use `/` (no `/health` route) and `!= 000`; metrics are `/metrics` (needs a token), not `/api/v1/metrics`.
- **Virtual actors**: undeploy stops live actors and now frees their actor-cap slots, including on-demand activations without instance metadata; tests that never undeploy leave actors until idle passivation (30 min).
Status after the 2026-12-15 round: a scratch-pair sweep passed all Rust apps and the Python/Go ones named in `PROJECT_TRACKER.md` items (14)-(16); TypeScript apps beyond `ws_chat_room`, `mersenne_prime`, `chat_agent` were not run; `make build/test/test-examples` were never run.
