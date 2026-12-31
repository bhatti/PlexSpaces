# PlexSpaces Actor System

An actor is a small program with private state and an inbox. It handles one message at a time, so you never write locks.
This guide explains how actors are named, started, messaged, restarted and found, and which crates do each job.
It is written for beginners and AI coding agents. Every snippet comes from a real example or from the SDK source.

## Contents

1. [Actors, behaviors and a first example](#1-actors-behaviors-and-a-first-example)
2. [Identity: ActorId, tenant, namespace](#2-identity-actorid-tenant-namespace)
3. [ActorRef: tell, ask, local and remote](#3-actorref-tell-ask-local-and-remote)
4. [Lifecycle](#4-lifecycle)
5. [Spawning](#5-spawning)
6. [Supervision: crashes, restarts, links, monitors](#6-supervision-crashes-restarts-links-monitors)
7. [Facets](#7-facets)
8. [Virtual actors, object registry, node health](#8-virtual-actors-object-registry-node-health)
9. [Messaging extras](#9-messaging-extras)
10. [Common mistakes](#10-common-mistakes)
11. [Where to look when X breaks](#11-where-to-look-when-x-breaks)
12. [Dependency map](#12-dependency-map)

**Terms used below:** ULID = a sortable unique id string; JWT = a signed login token; WASM = WebAssembly, how Go/Python/TypeScript actors run; gRPC = the binary RPC protocol nodes use to talk; journal = the log of messages used to replay an actor; SWIM = a health-check scheme where nodes probe each other to detect dead nodes (this implementation also piggybacks membership updates on probes, and states are Alive, Suspect, Dead).

Related: [concepts](concepts.md), [architecture](architecture.md), [message routing](message-routing.md), [durability](durability.md), [security](security.md), [SDK](sdk.md).

---

## 1. Actors, behaviors and a first example

**Actor**: private state plus a **mailbox** (its inbox). The runtime takes one message from the mailbox, runs your handler, then takes the next. Two messages never run at the same time inside one actor, so its state needs no lock. Actors talk only by sending messages.

**Behavior**: the pattern an actor follows. You pick one with an annotation:

| Behavior | Annotation | Pick it when | Reply? |
|---|---|---|---|
| GenServer | `#[gen_server_actor]` | You need request and reply (accounts, caches, sessions) | Yes (`call`) or none (`cast`) |
| GenEvent | `#[event_actor]` | You only react to events (audit log, notifications) | No |
| GenStateMachine | `#[fsm_actor]` | Behavior depends on a state such as idle, running, done | Per transition |
| Workflow | `#[workflow_actor]` | A long, durable process with signals and queries | Via run, signal, query handlers |

When unsure, use GenServer. Use `#[actor(facets = [...])]` only for a custom behavior.

A complete GenServer (adapted from `examples/rust/embedded/bank_account`):

```rust
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, spawn, ActorContext, BehaviorError,
    GenServerRef, Message, NodeBuilder, RequestContext, RequestContextExt, Value,
};

#[gen_server_actor]
struct Counter { count: i64 }

#[plexspaces_handlers(gen_server)]
impl Counter {
    // Handler name "increment" is the operation callers send.
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &ActorContext, _msg: &Message)
        -> Result<Value, BehaviorError> {
        self.count += 1;
        Ok(json!({ "count": self.count }))
    }
}

// In main: start a node, pick a tenant and namespace, spawn, call.
let node = NodeBuilder::new("node-1").with_clustering_enabled(false).build_started().await;
let ctx = RequestContext::new_without_auth("my-tenant".into(), "demo".into());
let counter_ref = spawn(&ctx, node.service_locator(), "counter-1", "demo", Counter { count: 0 }).await?;
let counter = GenServerRef::new(counter_ref);
let reply: Value = counter.call(&ctx, "increment", &json!({})).await?;
node.shutdown(std::time::Duration::from_secs(5)).await?;
```

Notes:
- `#[handler("op")]` means call (request-reply). Use `#[handler("op", cast)]` for fire-and-forget.
- A handler error does not kill the actor. The caller gets an error reply and the actor keeps running.
- For an actor with the `durability` facet, spawn with `spawn_with_storage` (see section 7).

---

## 2. Identity: ActorId, tenant, namespace

Every actor has one canonical id string:

```
{name}//{actor_type}::{namespace}@{node_id}
account-123//gen_server::accounts@bank-node
```

| Part | Who sets it | Rules (from `crates/service-traits/src/actor_id.rs`) |
|---|---|---|
| `name` | You (the name passed to `spawn`) | Starts with a letter or digit, then letters, digits, `-`, `_`; at most 128 chars |
| `actor_type` | Runtime (for SDK annotations: `gen_server`, `gen_event`, `gen_state_machine`, `workflow`) | Starts with a letter, then letters, digits, `-`, `_`; at most 128 chars |
| `namespace` | You (spawn argument or `RequestContext`) | Not empty |
| `node_id` | Runtime (the node that hosts it) | Not empty |

Rules:
- `ActorId` is validated when built. Use `ActorId::new(...)` or `ActorId::from_canonical(...)`. Never build the string with `format!`.
- Keep names unique inside one namespace and node.
- Inside Rust, pass `ActorId`. Use the string form only at wire, storage and log boundaries.

**Tenant** is the customer or security boundary. **Namespace** is a group inside a tenant (an app, an environment). Both travel in a `RequestContext`, and every runtime call takes one as its first argument. The tenant is not part of the `ActorId`. The registry keys actors by tenant, so two tenants can reuse the same name and never see each other.

```rust
use plexspaces_sdk::{RequestContext, RequestContextExt};
let ctx = RequestContext::new_without_auth("my-tenant".to_string(), "demo".to_string());
```

In production the tenant comes from the verified JWT, and the namespace from the request. Never use `RequestContext::system_admin()` in application code or examples. It skips tenant checks and is only for node start-up.

**Visibility** (set at spawn): a caller in another tenant is always refused. Inside the tenant, `PUBLIC` and `PROTECTED` actors accept any namespace, and `PRIVATE` actors accept only their own namespace (`crates/actor/src/actor_visibility.rs`).

---

## 3. ActorRef: tell, ask, local and remote

**ActorRef** is a cheap, cloneable handle to an actor. The same API works whether the actor is in this process or on another node (**location transparency**).

| Call | Meaning | Returns |
|---|---|---|
| `tell(&ctx, msg)` | Fire and forget | After the message is queued |
| `ask(&ctx, msg, timeout)` | Request and reply | The reply, or a timeout error |
| `GenServerRef::call` / `cast` | Typed JSON wrappers over `ask` / `tell` | Deserialized value |

Build messages with `call_message(json!({...}))` (use with `ask`) and `cast_message(json!({...}))` (use with `tell`). The operation name goes in the payload as `"action"`, for example `json!({ "action": "get_balance" })`.

An `ActorRef` is one of three kinds (`crates/actor/src/actor_ref/reference.rs`): **Local** (direct mailbox send), **Routed** (same node, but sent through the registry so a sleeping virtual actor can wake up), **Remote** (another node, sent through the registry and a transport client).

### Ask, local

An ask does not create a temporary actor or mailbox. The sender id it sends is a made-up address, `ask_<correlation id>`, used only so the reply can be routed back. The ask stores a one-shot channel in **PendingAsks**, keyed by a fresh **correlation id** (a ULID). The reply carries that id and wakes the waiting caller.

```mermaid
sequenceDiagram
    participant C as Caller
    participant R as ActorRegistry
    participant P as PendingAsks
    participant M as Mailbox
    participant A as Actor loop
    C->>R: ask(ctx, msg, timeout)
    R->>P: register(correlation id)
    R->>M: deliver msg (sender = temp id)
    M->>A: next message
    A->>R: send_reply(temp id)
    R->>P: resolve(correlation id)
    P-->>C: reply, or Timeout
```

Facts (`crates/actor/src/pending_asks.rs`): default timeout is 30 s (override with `PLEXSPACES_ASK_TIMEOUT_MS`); a tenant can have at most 10,000 asks in flight; a reply only resolves an ask from the same tenant; an actor cannot ask itself.

### Ask, remote

For a remote actor the registry hands the message to `ActorService`. That service picks the transport (gRPC, or WebSocket for thin nodes and browsers) through `ActorTransportClient`. The remote node runs the same local ask, so the `PendingAsks` entry lives on the node that hosts the target.

```mermaid
sequenceDiagram
    participant C as Caller node
    participant S as ActorService
    participant T as ActorTransportClient
    participant N as Remote node
    C->>S: send_and_wait(msg, timeout)
    S->>T: ask_reply(node id, AskReplyRequest)
    T->>N: gRPC or WebSocket
    N->>N: local ask with PendingAsks
    N-->>T: AskReplyResponse
    T-->>C: reply message
```

The request context (tenant, namespace) rides in the gRPC metadata, so isolation holds across nodes. All gRPC clients are created through `GrpcConnectionManager`, never by hand.

---

## 4. Lifecycle

States come from the proto enum `ActorState`. The code that moves an actor between them is in `crates/actor/src/actor_instance/`.

```mermaid
stateDiagram-v2
    [*] --> Creating: spawn
    Creating --> Activating: start
    Activating --> Failed: init returned error
    Activating --> Active: init, facet hooks done
    Active --> Stopping: stop, linked EXIT, poisoned instance
    Stopping --> Deactivating: drain and hooks done
    Deactivating --> Terminated
    Failed --> [*]
    Terminated --> [*]
```

Start order (`ActorInstance::start`):
1. `Creating` to `Activating`.
2. `Actor::init` runs. If it fails the actor becomes `Failed` and is never registered.
3. Every facet gets `on_init_complete` (errors are logged, not fatal).
4. The behavior gets `on_facets_ready`.
5. The actor becomes `Active` and the message loop starts.
6. The actor is registered, so it is visible to lookups only once it runs.

Stop order: new mail is refused, queued messages drain for up to 5 s, a running handler gets a 5 s grace, facets get `on_terminate_start`, the behavior gets `on_facets_detaching` and then `terminate`, facets detach, and only then the state becomes `Terminated`. Messages still queued at the deadline are dropped and counted.

Other facts:
- `Inactive` and `Migrating` exist in the enum but are not used by the lifecycle shown here.
- A supervisor never moves a `Failed` actor back to `Active`. It starts a new instance.
- **Checkpoint and restore**: a durable actor implements `capture_checkpoint_state` and `restore_checkpoint_state` (the annotations generate them). The durability facet calls them (section 7).
- **Passivation** of a virtual actor is a graceful stop of the instance. Its address stays valid (section 8).
- `become` / `unbecome` swap the behavior of a running instance.

---

## 5. Spawning

Three ways to start an actor:

| Way | Use it for | Where |
|---|---|---|
| SDK spawn helpers | Embedded Rust apps and tests | `plexspaces_sdk::{spawn, spawn_with_facets, spawn_with_storage}` |
| Application spec with children | Supervised trees, WASM apps (Go, Python, TypeScript, Rust) | `app-config.toml` read by the node (`crates/node/src/wasm_apps_loader.rs`) |
| Virtual actors | Many ids, created on first message | `facets = ["virtual_actor"]` (section 8) |

SDK helpers:
- `spawn(ctx, locator, name, ns, actor)`: uses the facets declared in the annotation.
- `spawn_with_facets(..., facets)`: you supply the facet objects.
- `spawn_with_storage(..., storage)`: for the `durability` facet; you supply a `JournalStorage`.
- `spawn_with_behavior_type(...)`: for a class registered in `BehaviorRegistry`.

```mermaid
flowchart TD
    A["SDK spawn helper"] --> B["ActorBuilder"]
    B --> C["ActorInstance: build, attach facets"]
    C --> D["start: init, facets ready, Active"]
    D --> E["Mailbox loop task"]
    D --> F["ActorRegistry: register_started"]
    F --> G["watch_actor_termination"]
    H["gRPC, app spec, virtual activation"] --> I["ActorFactory"]
    I --> C
```

`ActorBuilder::spawn` (`crates/actor/src/builder/spawn.rs`) fixes tenant and namespace from `ctx`, builds the actor, then hands it to `ActorFactoryImpl::spawn_built_actor_impl`, the one spawn path. That path attaches facets once the final id exists, starts the actor, stores the facets in the `FacetManager`, registers it, and arms a watcher that tears down the registry entry when the actor ends on its own. A `virtual_actor` facet takes the lazy route instead: only metadata is registered, and the first message activates the actor. Spawns that arrive over gRPC, from an application spec, or by virtual activation use the same factory. Do not call the factory from application code.

An app-config.toml tree (from `examples/rust/apps/calculator/app-config.toml`):

```toml
[supervisor]
strategy = "one_for_one"
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "calculator"
actor_type = "calculator_wasm"
restart = "permanent"
shutdown_timeout_seconds = 10
behavior_kind = "GenServer"
facets = [
  { type = "virtual_actor", priority = 100, config = { idle_timeout = "10m", activation_strategy = "lazy" } },
  { type = "durability", priority = 90, config = { checkpoint_interval = 100 } }
]
```

**Roles.** A child can carry a `role` string, so one actor type can act as leader or worker. Prefer separate actor types for separate jobs. They are easier to read, register and supervise.

---

## 6. Supervision: crashes, restarts, links, monitors

A **supervisor** starts child actors, watches them, and restarts them when they fail ("let it crash"). Supervisors nest into a tree. The code is in `crates/actor/src/supervisor/`.

| Strategy | When a child fails | Use it when |
|---|---|---|
| `OneForOne` | Restart only that child | Children are independent (default) |
| `OneForAll` | Restart every child | Children depend on each other's state |
| `RestForOne` | Restart that child and the ones started after it | Later children depend on earlier ones |

`app-config.toml` accepts `one_for_one`, `one_for_all`, `rest_for_one`. The Rust enum also has `Adaptive`, which switches one-for-one to one-for-all when failed restarts outnumber successful ones more than two to one.

| Restart policy | Restarts the child |
|---|---|
| `Permanent` (default) | After any exit |
| `Transient` | Only after a failure |
| `Temporary` | Never |
| `ExponentialBackoff` | Like permanent, but waits `initial * factor^n`, capped (defaults 100 ms, 30 s, factor 2). Set in the `ChildSpec` proto, not in `app-config.toml` |

**Restart intensity**: at most `max_restarts` restarts inside `within_seconds` (window defaults to 60 s). Past that the supervisor gives up on the child and escalates to its parent. The parent then restarts the child supervisor under its own budget.

```mermaid
flowchart TD
    A["Child exits"] --> B["Wait backoff delay if any"]
    B --> C["Take restart turn, one failure at a time"]
    C --> D{"Policy allows restart?"}
    D -- "no" --> E["Remove child"]
    D -- "yes" --> F{"Inside restart budget?"}
    F -- "no" --> G["MaxRestartsExceeded, tell parent supervisor"]
    F -- "yes" --> H["Strategy picks children to restart"]
    H --> I["Start new instances"]
```

Group restarts follow Erlang rules. Only the failing child is judged by its policy and charged to the budget. The others in the group are then stopped and restarted regardless of their own policy. Shutdown stops children in reverse start order.

Build a tree in Rust with `let (sup, events) = Supervisor::new(supervisor_id, strategy, actor_registry, facet_registry)` (`events` receives supervision events), then `add_child(ChildSpec)` and `shutdown()`. The supervisor id must not be reused as a child `name`.

### Monitor and link

| | Monitor | Link |
|---|---|---|
| Direction | One way | Both ways |
| When it fires | The watched actor ends for any reason | One side ends with an error (normal and shutdown exits do not travel) |
| Watcher gets | A `__DOWN__` message | An `__EXIT__` message |
| Effect | None, the watcher decides | The other actor stops too, unless it traps exits |

- `ActorRegistry::monitor(ctx, actor_id, supervisor_id)` returns a monitor reference. `link(ctx, a, b)` joins two actors. Both operands must be in the caller's own namespace.
- **trap_exit** is a flag on `ActorContext` (default false). If true, an `__EXIT__` goes to `Actor::handle_exit`, which returns `Handle` (keep running) or `Propagate` (stop).
- Both signals are ordinary mailbox messages, and work across nodes. Message types that start with `__` are reserved. `ActorRegistry::tell` and `ask` refuse them from user code.

---

## 7. Facets

A **facet** is a plug-in attached to an actor that adds a capability without changing the actor's code. A facet can run before and after each message, and on lifecycle events (attach, detach, init complete, EXIT, DOWN, terminate). Declare facets in the annotation (`#[gen_server_actor(facets = ["durability"])]`) or in `app-config.toml`.

Facets run in **priority order, higher number first** (`crates/facet/src/facet_container.rs`). Defaults, read from the code:

| Priority | Facet | Purpose |
|---|---|---|
| 900 | `logging` | Log each message |
| 800 | `metrics` | Per-actor metrics |
| 100 | `virtual_actor` | Activation, idle timeout, eviction |
| 95 | `schema_validation` | Check message shapes |
| 90 | `durability` | Journal and checkpoint |
| 85 | `execution_trace` | Record execution traces |
| 50 | `timer`, `reminder` | In-memory timers, durable reminders |
| 30 | `keyvalue`, `locks`, `registry`, `process_group`, `transaction` | Capability access |
| 20 to 25 | `secrets`, `http_client`, `blob_storage`, `streaming`, `stateless_worker` | Capability access |
| 10 | `event_emitter` | Publish events to the event bus |

The `durability` default of 90 comes from the facet factory (a private constant in `crates/journaling`); the others are public `*_FACET_DEFAULT_PRIORITY` constants, and a `priority` key in a facet's config overrides it. A facet can reject a message or answer it itself (short-circuit), so the handler never runs.

**Durability facet** (`crates/journaling/src/durability_facet/`): before each message it writes a journal entry, afterward it records the result, and every `checkpoint_interval` entries it saves a snapshot. After a crash it loads the latest checkpoint and replays the later journal entries through `handle_message`, with side effects done through `ctx.run(...)` returning their saved results. A message in flight at the crash is delivered again, so handlers should be safe to repeat. See [durability](durability.md).

```rust
use plexspaces_journaling::SqliteJournalStorage;
use plexspaces_sdk::{spawn_with_storage, JournalStorage};
use std::sync::Arc;

#[gen_server_actor(facets = ["durability"])]
struct BankAccount { /* state */ }

let storage: Arc<dyn JournalStorage> = Arc::new(SqliteJournalStorage::new(":memory:").await?);
let r = spawn_with_storage(&ctx, node.service_locator(), "account-123", "accounts",
                           BankAccount::new("account-123"), storage).await?;
```

**Virtual actor facet**: tracks idle time and activation strategy. See the next section.

---

## 8. Virtual actors, object registry, node health

A **virtual actor** always has an address but is not always in memory. Message its id and the runtime starts it (**activation**). When it is idle, the runtime stops the instance to free memory (**passivation**). The id stays valid and the next message activates it again. Add it with `#[gen_server_actor(facets = ["virtual_actor"])]` and `spawn`.

Rules (`crates/actor/src/virtual_actor_manager/`):
- `idle_timeout` defaults to 5 minutes. The node checks for idle actors every 10 s.
- `activation_strategy` is `lazy` (default) or `eager`. Only `lazy` actors can be evicted. Eager actors run until you stop them.
- Per actor type, at most `max_pool_per_actor_type` (default 10,000) lazy actors stay live. Past that the least recently used is evicted, which makes an activation about 4x slower (about 150 µs against 40 µs) while the pool stays full.
- Idle actors are found by a scan every 10 seconds, so an actor passivates between its idle timeout and the timeout plus 10 seconds. The tick is fixed on purpose: the scan already skips actors younger than the shortest idle timeout, and a shorter tick would only add scans.
- Passivation is a graceful stop. Mail refused during the stop goes to the next incarnation.
- At most one activation of an id runs at a time. Everything is keyed by tenant.
- A passivated (or never activated) instance costs about 0.7-0.9 KB of heap: its id, a pointer to a spec and a lifecycle facet config that every instance of the type with the same registration shares (at most 8 distinct per type; more keep their own copy), and its registry and index entries. A million passive actors take under 1 GB. Instances with different args or labels cost more, because those differ per instance.
- Activation recreates the actor from its registered type, then (if durable) restores its state from checkpoint and journal.

**Object registry** (`crates/actor/src/object_registry/`) is the cluster directory of "where is X". Each entry records the object's type, id and the gRPC address of its node, scoped by tenant and namespace. An optional alias (for example `{actor_type}:{name}:{namespace}:{tenant_id}`) guards against duplicate spawns. Backends: SQLite, PostgreSQL, DynamoDB.

**Node health** (SWIM style). Nodes ping each other. A missed heartbeat moves an object from `HEALTHY` to `DEGRADED`, and repeated misses to `DEAD`. When a node is `DEAD`, every object registered on it is marked `DEAD`. Thin nodes (browsers, firewalled hosts) are not probed. They send heartbeats over WebSocket. See [websocket](websocket.md).

---

## 9. Messaging extras

**Reliable tell** (`ActorRegistry::tell_reliable` or `tell_reliable_via_service`, not a method on `ActorRef`): delivers a local target directly only (a full mailbox is returned to the caller) and, for a remote node that cannot be reached (open circuit or transient failure), stores the message in an outbox for later retry, in order per node with the service variant ([details](message-routing.md#reliable-delivery-tell_reliable-and-the-outbox)). Returns `Ok(true)` if delivered directly and `Ok(false)` if stored. SDK: `plexspaces_sdk::tell_reliable(&ctx, &*locator, &actor_id, msg, &*channel)`.

**Process groups** (like Erlang `pg`): named sets of actors in `crates/actor/src/process_groups/`. An actor joins with `join_group(&ctx, "name", &actor_id, topics)`. A publisher calls `recipients_for_publish(&ctx, "name", topic)` and sends to each member. Membership lives in the key-value store, so it is shared by nodes on the same store.

**Shard groups** (data-parallel actors): a shard is one actor that owns a slice of the data. `create_shard_group(group_id, actor_type, shard_count, partition_strategy, placement)` starts N shards of one type, then `scatter_gather`, `broadcast`, `reduce` and `barrier` operate on all of them. `min_acks` / `min_responses` set how many shard replies a call waits for. SDK client: `plexspaces_sdk::shard_group` (`ShardGroupClientTrait`, methods take `&mut self`).

| Operation | What it does |
|---|---|
| `broadcast` | Send one message to every shard |
| `scatter_gather` | Send the same query to every shard and combine the answers. It does not split a payload |
| `map`, `bulk_update` | Run an operation on every shard |
| `reduce`, `all_reduce` | Combine shard answers with SUM, PRODUCT, MAX, MIN, BOOL_AND, BOOL_OR or CONCAT |
| `barrier` | Wait until every shard reaches a round |

Pure helpers for these live in `crates/actor/src/parallel.rs`. The gRPC `ActorService` only orchestrates.

---

## 10. Common mistakes

1. Using `RequestContext::system_admin()`. Use `RequestContext::new_without_auth(tenant, namespace)`, or take the context from the request.
2. Building `Message { .. }` by hand. Use `call_message` and `cast_message`.
3. Implementing the `Actor` trait by hand. Use `#[gen_server_actor]`, `#[event_actor]`, `#[fsm_actor]`, `#[workflow_actor]` with `#[plexspaces_handlers]`.
4. Calling the actor factory. Use `spawn`, `spawn_with_facets`, `spawn_with_storage`.
5. Building an actor id string by hand. Use `ActorId::new` or `from_canonical`.
6. `ask` from inside the same actor. It can never be answered and is refused.
7. Using `spawn` for an actor declaring `durability`. Use `spawn_with_storage`.
8. Non-repeatable handlers on durable actors. A message in flight at a crash is replayed.
9. Sleeping in tests to wait for work. Wait on a reply, a channel, or `tokio::time::advance` with a paused clock.
10. Treating `scatter_gather` as a splitter. It sends the same query to every shard.
11. Sending message types that start with `__`. They are reserved for DOWN, EXIT and PING.
12. Reusing one actor type with roles for unrelated jobs. Use separate actor types.

---

## 11. Where to look when X breaks

| Symptom | Look here |
|---|---|
| `Invalid actor name` or `actor_type` error | `crates/service-traits/src/actor_id.rs` |
| `NamespaceNotAllowed`, visibility or tenant error | `crates/actor/src/actor_visibility.rs`, `actor_registry/messaging.rs` |
| Ask times out or `TooManyAsksInFlight` | `crates/actor/src/pending_asks.rs`, `actor_ref/ask.rs`, `actor_registry/messaging.rs` |
| Message to a remote node fails | `crates/services/src/actor_service/routing.rs`, `crates/actor/src/grpc_transport_client.rs`, `crates/node/src/ws_transport_client.rs` |
| Actor fails at start | `crates/actor/src/actor_instance/startup.rs` |
| Actor will not stop or hangs | `crates/actor/src/actor_instance/shutdown.rs` |
| Handler dispatch, wrong operation | `sdks/rust/plexspaces-sdk-macros/src/lib.rs` |
| Child keeps restarting or gives up | `crates/actor/src/supervisor/restart/` |
| Bad `app-config.toml` | `crates/node/src/wasm_apps_loader.rs` |
| Facet missing or in the wrong order | `crates/facet/src/facet_container.rs`, `crates/actor/src/facet_factories/` |
| State lost after crash | `crates/journaling/src/durability_facet/`, `actor_instance/replay.rs` |
| Virtual actor not waking or evicted | `crates/actor/src/virtual_actor_manager/`, `crates/node/src/node/background.rs` |
| Actor not found on another node | `crates/actor/src/object_registry/` |
| Node marked dead | `crates/services/src/node_registry/` |
| Monitor or link signal missing | `crates/actor/src/actor_monitor/`, `actor_registry/links_monitors.rs` |
| Service is `None` from the locator | `crates/actor/src/service_locator_trait.rs`, `crates/services/src/service_locator/` |

---

## 12. Dependency map

Arrows mean "depends on". Lower layers know nothing about higher ones.

```mermaid
flowchart TD
    P["proto"] --> C["common, db"]
    C --> K["keyvalue, tuplespace, facet"]
    K --> ST["service-traits"]
    ST --> J["journaling, channel"]
    J --> A["actor"]
    A --> W["workflow, scheduler, wasm-runtime"]
    W --> AP["application"]
    AP --> S["services"]
    S --> N["node, cli"]
```

(Simplified layers; the real graph has extra edges, for example `journaling` and `channel` depend on `service-traits`, not on each other. The one rule to remember: `actor` never depends on `services`. Check each crate's `Cargo.toml`.)

**Why `service-traits` exists.** The actor crate must reach services (send over gRPC through a transport client, spawn through a factory, read the journal). The services crate must call the actor crate (it uses `ActorRegistry` to deliver messages). If each imported the other, Rust would refuse to compile. `service-traits` holds only small traits (`ActorService`, `ActorFactory`, `ActorTransportClient`, `JournalStorage`, `ObjectRegistry`, `ActorId` and so on). `actor` depends on the traits; `services` implements them. No cycle.

**ServiceLocator** is the bag of services an actor can reach. The trait `ServiceLocator` is defined in `crates/actor/src/service_locator_trait.rs`. Its implementation `ServiceLocatorImpl` is in `crates/services/src/service_locator/`. Every getter returns `Option`, because a node may not have every service. Actors and the SDK use `Arc<dyn ServiceLocator>` (reached through `ActorContext::service_locator`). They never import the implementation.

**Who calls whom at spawn time:**

1. App code calls the SDK helper `spawn(...)`.
2. The helper builds facets, then calls `ActorBuilder::spawn(ctx, service_locator)`.
3. `ActorBuilder` asks the locator for `ActorRegistry` and `FacetManager`.
4. `ActorInstance::start` runs init and facet hooks, then starts the mailbox loop.
5. `ActorRegistry` registers the actor, and the object registry records it when clustering is on.

**Who calls whom at message time:**

1. `ActorRef::tell` or `ask` calls `ActorRegistry::tell` or `ask`.
2. The registry checks tenant and namespace, then decides local or remote.
3. Local: `dispatch_local_message` puts the message in the mailbox, waking a virtual actor if needed.
4. Remote: the registry calls `ActorService` (trait here, implementation in `services`). It uses `ClientsManager::actor_transport_client()` to reach the other node over gRPC or WebSocket.
5. The actor loop runs facet hooks, then the handler, then sends the reply to `PendingAsks`.

Further reading: [architecture](architecture.md), [detailed design](detailed-design.md), `crates/actor/README.md`, `crates/service-traits/README.md`, `crates/services/README.md`, and `PROJECT_CONTEXT.md` for crate layers.
