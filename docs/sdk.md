# PlexSpaces SDKs

An SDK is the thin layer that lets you write an actor in your language with a few annotations instead of wiring messages, state and host calls by hand.
This page is the full guide to the Rust SDK (native and WASM) and a map to the Go, Python and TypeScript SDKs.
Terms such as actor, tenant, namespace, facet and ask/tell are defined once in [concepts](concepts.md); the actor runtime is in [actor-system](actor-system.md).

## Contents

1. [How the SDKs fit together](#1-how-the-sdks-fit-together)
2. [Installing SDKs](#installing-sdks)
3. [Rust SDK](#rust-sdk)
   - [First actor](#first-actor)
   - [Annotations](#annotations)
   - [Handlers and routing](#handlers-and-routing)
   - [Spawn helpers](#spawn-helpers)
   - [Messages, ask and tell](#messages-ask-and-tell)
   - [Typed refs and errors](#typed-refs-and-errors)
   - [Workflow, FSM and event actors](#workflow-fsm-and-event-actors)
   - [RequestContext](#requestcontext)
   - [Reliable tell (outbox)](#reliable-tell-outbox)
   - [Durable side effects (Rust ctx.run)](#durable-side-effects-rust-ctxrun)
   - [Shard groups](#shard-groups)
   - [Leader-worker (multi-node, one run)](#leader-worker-multi-node-one-run)
   - [Elastic pool and background tasks](#elastic-pool-and-background-tasks)
   - [Tier 1 WASM actor helpers (simple_actor)](#tier-1-wasm-actor-helpers-simple_actor)
   - [Node connectivity (health-aware connection)](#node-connectivity-health-aware-connection)
4. [Python, TypeScript and Go SDKs](#python-typescript-and-go-sdks)
5. [Cross-SDK consistency: Tier 1 ergonomics helpers](#cross-sdk-consistency-tier-1-ergonomics-helpers)
6. [host.durability / host.Durability(): event log and replay-safe side effects](#hostdurability--hostdurability--event-log-and-replay-safe-side-effects)
7. [Collective / parallel shard-group APIs](#collective--parallel-shard-group-apis)
8. [Remote API boundary](#remote-api-boundary)
9. [Reference tables](#reference-tables)

---

## 1. How the SDKs fit together

The SDKs add no runtime features. Core logic (registry, routing, supervision, durability, placement) lives in the framework crates. An SDK only removes boilerplate and gives each language the same vocabulary: `actor`, `gen_server_actor`, `event_actor`, `fsm_actor`, `workflow_actor`, `handler`, `init_handler`, `run_handler`, `signal_handler`, `query_handler`.

```mermaid
flowchart TD
    A["Your actor code"] --> B["Rust SDK macros (native)"]
    A --> C["Go / Python / TypeScript SDK (WASM)"]
    B --> D["Framework crates: actor, node, journaling, tuplespace"]
    C --> E["WIT host functions (actor-world)"]
    E --> D
```

| Language | Runs as | Build | SDK guide |
|---|---|---|---|
| Rust (native) | Inside your own binary, next to a `Node` | `cargo build` | this page |
| Rust (WASM) | Deployed component | `cargo` for `wasm32-wasip1` + `wasm-tools` | this page, [polyglot](polyglot.md) |
| Go | Deployed WASM component | TinyGo + `wasm-tools` | [sdks/go/README.md](../sdks/go/README.md) |
| Python | Deployed WASM component | `plexspaces-py build` (componentize-py) | [sdks/python/README.md](../sdks/python/README.md) |
| TypeScript | Deployed WASM component | esbuild + `jco componentize` | [sdks/typescript/README.md](../sdks/typescript/README.md) |

Native Rust actors run inside a process you write. WASM actors are uploaded to a running node; see [polyglot](polyglot.md) for how they work and [wasm-deployment](wasm-deployment.md) for shipping them.

---

## Installing SDKs

Examples in this repo use path dependencies, so a checkout of the repository is all you need.

```toml
# Cargo.toml of a native Rust app (from examples/rust/embedded/bank_account)
[dependencies]
plexspaces-sdk = { path = "../../../../sdks/rust/plexspaces-sdk", features = ["native"] }
plexspaces-node = { path = "../../../../crates/node" }
plexspaces-actor = { path = "../../../../crates/actor" }   # the annotations expand to `plexspaces_actor::` paths
tokio = { version = "1", features = ["full"] }
serde_json = "1.0"
tracing = "0.1"                                             # used by the generated handler code
```

- The SDK crate features are `native` and `grpc`; both are on by default. A WASM actor builds the SDK with `default-features = false` (no node, no tokio); see `examples/rust/apps/calculator/Cargo.toml` for the exact dependencies (it also needs `wit-bindgen`).
- Examples share one build directory: each has `.cargo/config.toml` with `[build] target-dir = "../../../../target"`.
- Python: `pip install -e "sdks/python[dev]"`, then `pip install componentize-py` ([README](../sdks/python/README.md)).
- TypeScript: `cd sdks/typescript && npm install && npm run build`; apps depend on `@plexspaces/sdk` ([README](../sdks/typescript/README.md)).
- Go: apps use `github.com/bhatti/PlexSpaces/sdks/go` with a `replace` to `sdks/go` (see `examples/go/apps/chat_room/go.mod`).

Typed models for Python, TypeScript and Go are generated from `proto/` by `make proto` (all) or `make proto-polyglot` (guest SDKs only).

---

## Rust SDK

Code: `sdks/rust/plexspaces-sdk` (helpers, typed refs, clients) and `sdks/rust/plexspaces-sdk-macros` (the annotations). One `use plexspaces_sdk::...` line re-exports everything an app needs, including `ActorRef`, `ActorContext`, `Message`, `NodeBuilder` and `RequestContext`.

### First actor

A durable account actor, adapted from `examples/rust/embedded/bank_account`. The `durability` facet journals state changes, so it is spawned with `spawn_with_storage`.

```rust
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, spawn_with_storage, ActorContext, BehaviorError,
    GenServerRef, JournalStorage, Message, NodeBuilder, RequestContext, RequestContextExt,
    SqliteJournalStorage, Value,
};
use std::sync::Arc;

#[gen_server_actor(facets = ["durability"])]
struct Account { balance: i64 }

#[plexspaces_handlers(gen_server)]
impl Account {
    #[handler("deposit")]
    async fn deposit(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        let body: Value = serde_json::from_slice(&msg.payload)
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
        self.balance += body["amount"].as_i64().unwrap_or(0);
        Ok(json!({ "balance": self.balance }))
    }
}

// In main:
let node = NodeBuilder::new("node-1").with_clustering_enabled(false).build_started().await;
let ctx = RequestContext::new_without_auth("acme".into(), "accounts".into());
let storage: Arc<dyn JournalStorage> = Arc::new(SqliteJournalStorage::new(":memory:").await?);
let actor_ref = spawn_with_storage(
    &ctx, node.service_locator(), "account-1", "accounts", Account { balance: 0 }, storage,
).await?;
let account = GenServerRef::new(actor_ref);
let reply: Value = account.call(&ctx, "deposit", &json!({ "amount": 100 })).await?;
```

Use `:memory:` only in demos; use a file-based SQLite or PostgreSQL journal in production. A non-durable actor uses `spawn` instead (see [actor-system section 1](actor-system.md#1-actors-behaviors-and-a-first-example)).

### Annotations

| Annotation | Behavior | Pick it for |
|---|---|---|
| `#[gen_server_actor]` | GenServer | Request-reply; handlers default to `call` |
| `#[event_actor]` | GenEvent | Fire-and-forget events |
| `#[fsm_actor]` | GenStateMachine | State machines |
| `#[fsm_actor(states = ["a","b"], initial = "a")]` | GenStateMachine | Same, with `FSM_STATES` and `FSM_INITIAL` consts |
| `#[workflow_actor]` | Workflow | Durable processes with run, signal and query |
| `#[actor]` | Custom | Anything else; add `#[plexspaces_handlers(custom)]` |

Options, valid on every actor annotation:

| Option | Effect |
|---|---|
| `facets = ["timer", "durability"]` | Declares facets and generates a `FACETS` const. `spawn` attaches only `timer` and `virtual_actor`; `spawn_with_storage` also attaches `durability` and `reminder`. Any other name is silently ignored: build other facets yourself and use `spawn_with_facets` |
| `name = "webhook"` | Custom type name used for HTTP routing and the `actor_type` of the id |
| `wasm` (`#[gen_server_actor(wasm)]`) | Targets a deployable Rust WASM actor (see [polyglot](polyglot.md)) |

Facet names the SDK helpers can attach: `timer`, `virtual_actor`, `durability`, `reminder`. The node's facet registry has more names (see [services](services.md#built-in-and-custom-components-facets)); those are for WASM `app-config.toml`, not `spawn`. What each facet does: [detailed-design](detailed-design.md) and [actor-system section 7](actor-system.md#7-facets).

A `virtual_actor` facet also registers the actor type, so the runtime can re-create the actor on its next message after it was deactivated.

### Handlers and routing

Put `#[plexspaces_handlers(...)]` on the `impl` block and mark methods. The macro reads the marks and generates the dispatch code.

| On the `impl` block | Generates | Use with |
|---|---|---|
| `#[plexspaces_handlers]` or `(gen_server)` | `GenServer` dispatch | `#[gen_server_actor]` |
| `(event)` | `EventHandler` dispatch | `#[event_actor]` |
| `(custom)` | `Actor` dispatch | `#[actor]` |
| `(fsm)` | State and event dispatch | `#[fsm_actor]` |
| `(workflow)` | `Workflow` with run, signal, query | `#[workflow_actor]` |
| `(wasm)` | `ActorWorldHandlers` for the WIT guest | `#[gen_server_actor(wasm)]` |

| On a method | Meaning | Returns |
|---|---|---|
| `#[handler("op")]` | Call (GenServer default): caller waits for a reply | `Result<Value, BehaviorError>` |
| `#[handler("op", call)]` | Explicit call | `Result<Value, BehaviorError>` |
| `#[handler("op", cast)]` | Fire-and-forget | `Result<(), BehaviorError>` |
| `#[handler("*")]` | Catch-all for any operation | as the chosen kind |
| `#[init_handler]` | Runs once when the actor starts; an error fails activation | `Result<(), BehaviorError>` |
| `#[run_handler]` | Workflow main body | `Result<Message, BehaviorError>` |
| `#[signal_handler("name")]` | Workflow input that may change state | `Result<(), BehaviorError>` |
| `#[query_handler("name")]` | Workflow read-only query | `Result<Message, BehaviorError>` |

How a message finds its handler:

```mermaid
sequenceDiagram
    participant C as Caller
    participant M as Mailbox
    participant D as Generated dispatch
    participant H as Your handler
    C->>M: Message (type call or cast, payload JSON)
    M->>D: next message
    D->>H: operation = payload.action, op or msg_type
    H-->>D: Value or error
    D-->>C: reply (call only)
```

- The operation name is the first of the payload keys `action`, `op`, `msg_type` that is present.
- If none is present, `message_type` is the operation (except `call` and `cast`, which carry no name). `GenServerRef::call(&ctx, "deposit", ..)` sets `message_type = "deposit"`, so it needs no payload key. A payload that contains an `op` or `action` string wins over `message_type`.
- A handler error does not kill the actor; the caller gets an error and the actor keeps running.
- Handlers read `msg.payload` (JSON bytes) and return JSON values. Rust handlers are `async` and take `&mut self`, so state needs no lock.

### Spawn helpers

All helpers take a `&RequestContext` first, then the node's `service_locator` (from `node.service_locator()`).

| Function | Use when | Returns |
|---|---|---|
| `spawn(&ctx, sl, name, ns, actor)` | Facets come from the annotation (the default choice) | `ActorRef` |
| `spawn_with_facets(&ctx, sl, name, ns, actor, facets)` | You build the facet list yourself | `ActorRef` |
| `spawn_with_storage(&ctx, sl, name, ns, actor, storage)` | The actor declares `durability` | `ActorRef` |
| `spawn_with_options(&ctx, sl, name, ns, actor, SpawnOptions)` | You need facets, storage and a per-actor mailbox together (the others are shorthands for it) | `ActorRef` |
| `spawn_gen_server(&ctx, sl, name, actor, facets)` | You want a typed `GenServerRef` | `GenServerRef` |
| `spawn_fsm_actor(...)`, `spawn_event_actor(...)`, `spawn_workflow_actor(...)` | Same, for each behavior | `FsmRef`, `EventRef`, `WorkflowRef` |
| `create_facets(&["timer"], &config, sl)` | Make facet objects from names (also `create_facets_with_storage`) | `Vec<Box<dyn Facet>>` |

`spawn_gen_server`, `spawn_fsm_actor`, `spawn_event_actor` and `spawn_workflow_actor` use `ctx.namespace()` as the namespace. Do not call `ActorFactory` directly; the helpers are the supported path. For supervised, restartable actors see [actor-system section 6](actor-system.md#6-supervision-crashes-restarts-links-monitors).

### Mailbox capacity, ordering and backpressure

Each actor can have its own mailbox. The default is a FIFO mailbox of the node's default capacity that refuses new messages when full. A log sink that must keep urgent messages when flooded asks for priority order and drop-oldest instead:

```rust
use plexspaces_proto::common::v1::BackpressureStrategy;
use plexspaces_proto::mailbox::v1::{MailboxConfig, OrderingStrategy};
use plexspaces_sdk::{spawn_with_options, SpawnOptions};

let options = SpawnOptions::new().with_mailbox(MailboxConfig {
    capacity: 64,
    ordering_strategy: OrderingStrategy::OrderingPriority as i32,
    backpressure_strategy: BackpressureStrategy::BackpressureStrategyDropOldest as i32,
    ..Default::default()
});
let sink = spawn_with_options(&ctx, sl, "sink", "ns", Sink::new(), options).await?;
```

Priority is `Message.priority` (0 to 100, higher first). A zero `capacity` keeps the default. The same `MailboxConfig` is `ActorConfig.mailbox` for spawns over gRPC. Test: `crates/actor/src/builder/tests.rs`.

### Messages, ask and tell

```rust
use plexspaces_sdk::{call_message, cast_message, json};
use std::time::Duration;

let reply = actor_ref.ask(&ctx, call_message(json!({ "action": "get_balance" })), Duration::from_secs(5)).await?;
actor_ref.tell(&ctx, cast_message(json!({ "action": "audit", "event": "login" }))).await?;
```

| Helper | Sets | Pair with |
|---|---|---|
| `call_message(payload)` | `message_type = "call"` | `ask` (waits for a reply) |
| `cast_message(payload)` | `message_type = "cast"` | `tell` (no reply) |
| `new_message(kind, payload)` | any `message_type` | either |

Build messages with these helpers; each fills in a fresh ULID id. `tell` and `ask` always take `&ctx` first. `ask` fails with `ActorRefError::Timeout` when no reply arrives in time. Other errors: `ActorNotFound`, `SendFailed`, `MailboxFull { depth, capacity, retry_after_ms }` (back off), `ActorTerminated`, `ActorStopping`. Routing between local and remote actors: [message-routing](message-routing.md).

### Typed refs and errors

A typed ref wraps an `ActorRef`, turns your structs into JSON and back, and returns a typed error.

| Ref | Methods | Error | Default timeout |
|---|---|---|---|
| `GenServerRef` | `call(&ctx, op, &req)`, `call_with_timeout`, `cast(&ctx, op, &data)` | `GenServerError` | `DEFAULT_CALL_TIMEOUT` (30 s) |
| `FsmRef` | `transition`, `transition_and_wait`, `query_state`, `query` (each with a `_with_timeout` form) | `FsmError` | `DEFAULT_FSM_TIMEOUT` (30 s) |
| `EventRef` | `emit(&ctx, event_type, &data)` | `EventError` | none (tell) |
| `WorkflowRef` | `run`, `signal`, `signal_and_wait`, `query` (with `_with_timeout` forms) | `WorkflowRefError` | `DEFAULT_OPERATION_TIMEOUT` (30 s), `DEFAULT_RUN_TIMEOUT` (300 s) |

All four error enums have `Serialization`, `Spawn` and an operation variant (`Call`, `Cast`, `Transition`, `Query`, `Emit`, `Execution`). Each has `.code()` returning the matching proto error code. Every ref has `id()` and `actor_ref()` to get back to the raw handle.

### Workflow, FSM and event actors

Workflow (from `examples/rust/embedded/document_approval`): `run` starts it, signals feed it, queries read it.

```rust
#[workflow_actor]
struct Approval { status: String }

#[plexspaces_handlers(workflow)]
impl Approval {
    #[run_handler]
    async fn run(&mut self, _ctx: &ActorContext, input: Message) -> Result<Message, BehaviorError> {
        self.status = "pending".into();
        Ok(Message { payload: serde_json::to_vec(&json!({ "status": self.status })).unwrap_or_default(), ..Default::default() })
    }
    #[signal_handler("approve")]
    async fn on_approve(&mut self, _ctx: &ActorContext, _data: Message) -> Result<(), BehaviorError> {
        self.status = "approved".into();
        Ok(())
    }
    #[query_handler("status")]
    async fn status(&self, _ctx: &ActorContext, _params: Message) -> Result<Message, BehaviorError> {
        Ok(Message { payload: serde_json::to_vec(&json!({ "status": self.status })).unwrap_or_default(), ..Default::default() })
    }
}

// Caller
let wf: WorkflowRef = spawn_workflow_actor(&ctx, node.service_locator(), "approval-1", Approval { status: String::new() }, vec![]).await?;
let state: serde_json::Value = wf.run(&ctx, &json!({ "doc": "d-1" })).await?;
wf.signal(&ctx, "approve", &json!({ "approver": "ann" })).await?;
let status: serde_json::Value = wf.query(&ctx, "status").await?;
```

Event actor (`#[event_actor]`, `#[plexspaces_handlers(event)]`, handlers `#[handler("log", cast)]`) and FSM actor (`#[fsm_actor]`, `#[plexspaces_handlers(fsm)]`, a `#[handler("transition")]` method) follow the same shape; compiling forms are in `sdks/rust/plexspaces-sdk/tests/macro_tests.rs`. Timers and reminders are facets: a timer fires a `timer_fired` message at the actor (`examples/rust/embedded/timers`). Timer is in-memory and lost on deactivation; reminder is persisted. Workflow behavior details: [detailed-design](detailed-design.md).

### RequestContext

Every call carries a `RequestContext` with the tenant (customer boundary) and namespace (group inside a tenant). Build one explicitly:

```rust
use plexspaces_sdk::{RequestContext, RequestContextExt};
let ctx = RequestContext::new_without_auth("acme".to_string(), "orders".to_string());
```

- In a service, take the context from the request (gRPC metadata or the verified JWT); never hard-code a tenant.
- Never use `RequestContext::system_admin()` in app code or examples; it skips tenant checks and is for node start-up only.
- Tenant is not part of an `ActorId`; the registry keys actors by tenant. See [actor-system section 2](actor-system.md#2-identity-actorid-tenant-namespace) and [security](security.md).

### Reliable tell (outbox)

`tell_reliable(&ctx, &service_locator, &actor_id, message, &*outbox_channel)` delivers a local target directly only (a full mailbox returns `MailboxFull`, nothing is stored). For a remote target it tries a normal `tell` and, when the node is unreachable (circuit open or transient failure), stores the message in the outbox channel for an `OutboxRelay` to retry; permanent errors are returned ([policy and ordering](message-routing.md#reliable-delivery-tell_reliable-and-the-outbox)). It returns `Ok(true)` when delivered directly, `Ok(false)` when stored, and an error only when both fail. Related exports: `OutboxRelay`, `PartitionedOutboxRelay`, `outbox_limiter`, `default_outbox_limiter`. Delivery is at-least-once, so receivers must tolerate duplicates ([durability](durability.md#delivery-semantics)).

### Durable side effects (Rust ctx.run)

`ctx.run(name, effect_type, op)` runs an external call, a random number or a clock read once across crashes. Available on every `ActorContext`:

```rust
use plexspaces_journaling::SideEffectType;

let receipt: Vec<u8> = ctx
    .run("payment", SideEffectType::SideEffectTypeExternalCall, || async {
        payment_api.charge(order_id).await
    })
    .await
    .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
```

- With the `durability` facet the result is journaled. If the message is replayed after a restart, `run` returns the journaled result and does not call the operation.
- Steps are identified by their order inside the message (the first `run` is step 0). A replay that asks for a different step fails with `SideEffectError::Diverged`.
- Without the facet, `run` just runs the operation.
- Guarantee: effectively once for steps that finished before a crash. The step in flight at the crash may run again, so pass idempotency keys. See [durability](durability.md#delivery-semantics).
- Errors: `SideEffectError::{Failed, Diverged, NotJournaled, OutsideMessage, StaleStep, OutOfOrder, Journal}`.

### Shard groups

A **shard group** is a set of worker actors of one type. You send work to the group and the framework fans it out.

```rust
use plexspaces_proto::actor::v1::PartitionStrategy;
use plexspaces_sdk::{json, ShardGroupClientLocal, ShardGroupClientTrait};

// Scoped to one tenant and namespace; an empty tenant is refused.
let mut client = ShardGroupClientLocal::new(service_locator.clone(), "acme", "workers").await?;
let group = client
    .create_shard_group("pool-1".to_string(), "worker".to_string(), 4, PartitionStrategy::PartitionStrategyHash, None)
    .await?;
```

(from `examples/rust/embedded/matrix_vector_mpi/src/runner.rs`). `UnifiedShardGroupClient::from_service_locator(sl, tenant, ns)` wraps the in-process client, and `UnifiedShardGroupClient::from_node_addr(addr, &GrpcClientConfig)` the gRPC one; both implement `ShardGroupClientTrait`.

| Method | What it does |
|---|---|
| `create_shard_group(id, actor_type, shard_count, partition, placement)` | Creates the group; `placement: Option<NodePlacement>` picks nodes (labels, registry) |
| `bulk_update(id, updates, consistency, wait)` | Routes each `key -> payload` to the shard that owns the key |
| `map(id, query)` | Sends one query to every shard, returns all responses |
| `scatter_gather(id, query, aggregation, min_responses)` | Same fan-out, then combines replies (`ShardGroupAggregationStrategy`) |
| `broadcast(id, message, min_acks)` | One message to all shards |
| `reduce`, `all_reduce(id, query, reduction, target, min_responses)` | Built-in reductions (see section 7) |
| `barrier(id, barrier_id, round, min_acks)` | Waits until shards drain their mailboxes |
| `spawn_actors(requests)` | Creates many actors with the standard spawn contract |

Scatter-gather broadcasts one query to every shard. It does not split a payload: if you put the whole batch in the query, every shard receives the whole batch. Send a small query (such as `start_idx` and `count`) and let each shard produce its own slice. A `batch_size` field in the query lets each shard process several items per message.

`ParallelClient` (`plexspaces_sdk::parallel`) is a higher level helper: `create_worker_pool`, `parallel_map`, `parallel_reduce`, `parallel_update`, `map_reduce`; build it with `connect(addr, &config)` or `from_service_locator(sl, tenant, ns)`. Worker labels become `NodePlacement.required_labels`. Example: [data_parallel_worker](../examples/rust/apps/data_parallel_worker/README.md). Scaling math (Gran, Eff%): [detailed-design](detailed-design.md#scaling-benchmarks).

### Leader-worker (multi-node, one run)

One logical run split across nodes. The first node that gets the run is the leader; it hands work to workers on the same or other nodes.

| Rust API | Purpose |
|---|---|
| `list_worker_node_ids(&ctx, sl, cluster, page_size)` | Node ids from the registry (after `ConnectNodes`) |
| `spawn_actor_on_node(&ctx, sl, node_id, spec)` | Calls that node's `SpawnActor` with an `ActorSpawnSpec`; returns the canonical ref string. An empty `spec.namespace` is taken from `ctx`; a spec naming another tenant is refused |

Virtual actors are lazy: deploy the worker type as virtual on every node and send straight to the canonical id (`chunk-1//worker::default@node-B`); the target node creates the actor on its first message. There is no "ensure" step. The other SDKs expose the same two calls: Python `LeaderWorkerClient(entry_http_url)`, TypeScript `LeaderWorkerClient`, Go `NewLeaderWorkerClient(entryHTTPURL)`.

### Elastic pool and background tasks

- **Elastic pool**: `ElasticPoolClient::from_service_locator(sl)` then `checkout(&ctx, "pool", timeout)` and `checkin(&ctx, "pool", &actor_id, &checkout_id, healthy)`. Pools are defined under `runtime.pools` in the node config ([installation](installation.md#worker-pools)) and are scoped by tenant and namespace.
- **Background tasks**: `TaskClient::from_service_locator(...)` has `submit`, `get`, `cancel`, `list`. Queues come from `runtime.tasks`; a node without queues refuses with "background tasks are not enabled on this node". See [detailed-design](detailed-design.md#background-tasks).
- **Outbound HTTP**: `ServiceHttpClient::from_context(ctx, "payments-api")` with `get_json` and similar, using a named service link ([services](services.md)).

### Tier 1 WASM actor helpers (simple_actor)

Free functions in `plexspaces_sdk::simple_actor` for deployable Rust WASM actors. They wrap WIT host calls and compile without the `native` feature.

| API | Returns | Does |
|---|---|---|
| `pg_first(group)` | `Result<String, String>` | First member of a process group |
| `kv_get_json::<T>(key)` | `Result<Option<T>, String>` | Read JSON from KV; `None` if missing |
| `kv_put_json(key, &value)` | `Result<(), String>` | Write JSON to KV |
| `incr_counter(app_id, name)` | `()` | Add 1 to a counter; errors are logged and swallowed |
| `incr_counters(app_id, &[("name", delta)])` | `()` | Add to several counters |
| `EventLog { watermark }` | | Append-only log on KV; `append(prefix, &entry)`, `poll::<T>(prefix, consumer_id, limit)` |

### Node connectivity (health-aware connection)

`NodeClient` connects to a node (or several) with liveness and readiness checks and retry.

```rust
use plexspaces_sdk::{GrpcClientConfig, NodeClient};

let mut client = NodeClient::connect("http://localhost:8000").await?; // auth off, plaintext only
let grpc = GrpcClientConfig::new().with_bearer_token(jwt);
let mut client = NodeClient::connect_with_grpc_config("node-1.example.com:9001", grpc).await?;

let resp = client.connect_nodes(vec!["http://localhost:8092".into()], None, 30).await?;
println!("connected {:?}, failed {:?}", resp.connected, resp.failed);
```

- **Connect flow**: liveness probe (is it alive, should we retry), then connect and `ping`, then an optional readiness wait (can it take work).
- **Retry**: exponential backoff with deterministic jitter up to 25 percent; `HealthCheckConfig { max_retries, initial_delay, max_delay, health_check_timeout, check_liveness, wait_for_readiness, readiness_timeout, readiness_poll_interval }` tunes it (`connect_with_health_check`).
- **Many nodes**: liveness is checked in parallel and dead nodes are filtered out first; the result lists connected and failed nodes with reasons.
- A bearer token is refused over plaintext unless you call `.allow_insecure_transport()` (local development). `ShardGroupClientGrpc::connect(addr, &grpc)` takes the same config.
- Server side (`cluster_seed_nodes`, application `seed_nodes`): [services](services.md) and [wasm-deployment](wasm-deployment.md#app-configtoml-keys).

---

## Python, TypeScript and Go SDKs

These build WASM actors. The authoring shape per language, with a full minimal actor in [polyglot](polyglot.md#minimal-actors):

| | Python | TypeScript | Go |
|---|---|---|---|
| Define | `@actor` class, `state()` fields | class extends `PlexSpacesActor<State>` | struct embedding `plexspaces.BaseActor` |
| Handle | `@handler("op")` methods | `on<Op>(payload)` methods | `Handle(from, msgType, payloadJSON) string` |
| Behavior metadata | `@gen_server_actor`, `@event_actor`, `@fsm_actor`, `@workflow_actor` | same decorators, plus `ActorRouter` | `GenServerActor(...)`, `EventActor(...)`, `FSMActor(...)`, `WorkflowActorDefinition(...)` |
| Host calls | `host.kv.get(...)` | `host.kv.get(...)` | `host.KV().Get(...)` |
| Retry helper | `with_retry(fn, config)` | `withRetry(fn, config)` | `WithRetry(fn, config)` |
| Build | `plexspaces-py build x.py -o x.wasm --wit-dir wit/plexspaces-actor` | `npm run build` then `jco componentize` | `go run .../cmd/plexspaces-statefile`, `tinygo build`, `wasm-tools component` |
| README | [python](../sdks/python/README.md) | [typescript](../sdks/typescript/README.md) | [go](../sdks/go/README.md) |

### Python SDK

`pip install -e "sdks/python[dev]"` and `pip install componentize-py`, write an `@actor` class, build with `plexspaces-py build`. Example: `examples/python/apps/calculator`. Details: [sdks/python/README.md](../sdks/python/README.md).

### TypeScript SDK

Depend on `@plexspaces/sdk`, extend `PlexSpacesActor`, export the `actor` object (`init`, `handle`, `getState`, `setState`) and componentize with `jco ... --disable all`. Example: `examples/typescript/apps/bank_account`. Details: [sdks/typescript/README.md](../sdks/typescript/README.md).

### Go SDK

Embed `plexspaces.BaseActor`, call `plexspaces.Register(...)` in `init()`, build with TinyGo. Example: `examples/go/apps/chat_room`. Details: [sdks/go/README.md](../sdks/go/README.md).

### Retry for guests

Workflow retry follows proto `RetryPolicy` (`common.proto`): `max_attempts` 0 or unset means one attempt; defaults when unset are `initial_delay` 100 ms, `backoff_multiplier` 2.0 and `max_delay` 30 s. The guest helpers retry immediately (WASM has no delay). The Rust SDK has no retry helper; loop in the handler or inside `ctx.run`.

---

## Cross-SDK consistency: Tier 1 ergonomics helpers

The same helpers exist in all four SDKs over the WIT host functions.

| Helper | Python | TypeScript | Go | Rust WASM |
|---|---|---|---|---|
| First group member | `host.process_groups.first(g)` | `host.processGroups.first(g)` | `host.PG().First(g)` | `pg_first(g)` |
| KV read JSON | `host.kv.get_json(key)` | `host.kv.getJson<T>(key)` | `host.KV().GetJSON(key, &v)` | `kv_get_json(key)` |
| KV write JSON | `host.kv.put_json(key, v)` | `host.kv.putJson(key, v)` | `host.KV().PutJSON(key, v)` | `kv_put_json(key, &v)` |
| Increment a counter | `host.incr_counter(app, name)` | `host.incrCounter(app, name)` | `b.IncrCounter(host, name)` | `incr_counter(app, name)` |
| Increment several | `host.incr_counters(app, {...})` | `host.incrCounters(app, {...})` | `b.IncrCounters(host, map)` | `incr_counters(app, &[...])` |
| EventLog append | `log.append(host, prefix, e)` | `log.append(host, prefix, e)` | `log.Append(host, prefix, e)` | `log.append(prefix, &e)` |
| EventLog poll | `log.poll(host, prefix, id)` | `log.poll(host, prefix, id)` | `log.Poll(host, prefix, id, n)` | `log.poll(prefix, id, n)` |

Two more SDK-wide behaviors: a `Channel` helper for send/receive/publish/subscribe (examples under `examples/*/apps/job_queue_outbox`) and a durable `EventLog` for audit trails. Every other host function is listed in [polyglot](polyglot.md#host-functions).

---

## host.durability / host.Durability() — Event log and replay-safe side effects

The actor's own durable event log and memoized side effects (WIT `host-durability`). The calls exist only when the application declares the `durability` facet; otherwise they return `not-configured`. A guest sees only its own actor's log, never the facet's journal or checkpoints. Semantics and limits: [durability](durability.md#guest-event-log-and-side-effects-host-durability).

| Python | Go | TypeScript | Rust (free function) |
|---|---|---|---|
| `host.durability.journal_append(type, data)` | `host.Durability().Append(type, data)` | `host.durability.append(type, data)` | `journal_append` |
| `host.durability.journal_append_batch(events)` | `host.Durability().AppendBatch(events)` | `host.durability.appendBatch(events)` | `journal_append_batch` |
| `host.durability.journal_read(from, limit)` | `host.Durability().Read(from, limit)` | `host.durability.read(from, limit)` | `journal_read` |
| `host.durability.journal_last_sequence()` | `host.Durability().LastSequence()` | `host.durability.lastSequence()` | `journal_last_sequence` |
| `host.durability.journal_compact(through)` | `host.Durability().Compact(through)` | `host.durability.compact(through)` | `journal_compact` |
| `host.durability.is_replaying()` | `host.Durability().IsReplaying()` | `host.durability.isReplaying()` | `is_replaying` |
| `host.durability.run_side_effect(name, fn)` | `host.Durability().RunSideEffect(name, fn)` | `host.durability.runSideEffect(name, fn)` | `run_side_effect` |

`run_side_effect` runs `fn` once; after a crash the journaled result (or failure) is returned and `fn` is not run again. It is built on `side_effect_lookup`, `side_effect_record` and `side_effect_record_failure`. `mark_changed` keeps a message in a `journal: "on_change"` journal. Error prefixes: `not-configured`, `invalid-argument`, `limit-exceeded`, `conflict`, `storage`, `side-effect-failed`, `side-effect-diverged`. Example: [durable_journal](../examples/go/apps/durable_journal/README.md).

---

## Collective / parallel shard-group APIs

All SDKs expose the same collective operations over shard groups. The framework does the fan-out and reduction; the SDK passes through to the actor service. Names are shard-group vocabulary; the MPI column is only for readers who know MPI.

| MPI idea | API | Meaning |
|---|---|---|
| `MPI_Bcast` | `BroadcastShardGroup` | Leader sends one message to all shards |
| `MPI_Scatter` + `MPI_Gather` | `ScatterGather` | Same query to every shard, aggregate the replies |
| `MPI_Reduce` | `ReduceShardGroup` | Map, then a built-in reduction; result at the leader |
| `MPI_Allreduce` | `AllReduceShardGroup` | Reduce, then send the result back to every shard |
| `MPI_Barrier` | `BarrierShardGroup` | Wait until every shard drained its mailbox |
| `MPI_Comm_spawn` | `SpawnActors` | Create N replicas in one call |

### Barrier

`BarrierShardGroup` sends a barrier message in each shard's mailbox. A shard acks it only after processing every earlier message, so a returned barrier means earlier work is done. It is a per-coordinator drain, not a rendezvous between coordinators.

| Request field | Meaning |
|---|---|
| `barrier_id` | Required; rounds are tracked per id |
| `round` | `0` = next round. The next round or a repeat of the last completed one is accepted; anything else is `FAILED_PRECONDITION` |
| `min_acks` | Shards that must ack; `0` = all |
| `timeout_ms` | Time each shard has to ack |

The response has `round`, `arrived_shards`, `missing_shard_ids` (non-empty only when `min_acks` is below the shard count), `shard_responses` and `stats`. A failed barrier records no round, so retry with the same round. Groups belong to the caller's tenant and namespace; another scope's group is `NOT_FOUND`.

### Built-in reductions

Strings accepted by `reduction`: `"sum"`, `"min"`, `"max"`, `"product"`, `"concat"`, `"bool_and"`, `"bool_or"`. There are no user-defined reducers over RPC.

### Worker side

A worker dispatches on `message_type` (Go shown):

```go
func (w *Worker) Handle(from, msgType, payload string) string {
    switch msgType {
    case "apply_broadcast":       // BroadcastShardGroup
    case "process_scatter_chunk": // ScatterGather
    case "partial_reduce":        // map phase of Reduce and AllReduce
    case "event":                 // AllReduce result sent back to every shard
    }
    return ""
}
```

The all-reduce result arrives as `message_type = "event"` with header `plexspaces-collective-op=all-reduce-result`. Full benchmark in all four languages: [mpi_collectives](../examples/go/apps/mpi_collectives/README.md).

---

## Remote API boundary

Out-of-process clients use the proto-first HTTP and gRPC APIs (see [services](services.md) and `proto/`), not the SDKs. The SDKs are local helpers for embedded Rust and WASM actors, so framework behavior has one implementation.

---

## Reference tables

### Exports of `plexspaces_sdk` you will use most

| Group | Names |
|---|---|
| Annotations | `actor`, `gen_server_actor`, `event_actor`, `fsm_actor`, `workflow_actor`, `handler`, `plexspaces_handlers`, `init_handler`, `run_handler`, `signal_handler`, `query_handler` |
| Core types | `ActorRef`, `ActorContext`, `ActorId`, `Message`, `BehaviorError`, `BehaviorType`, `RequestContext`, `RequestContextExt`, `NodeBuilder`, `json`, `Value` |
| Spawn | `spawn`, `spawn_with_facets`, `spawn_with_storage`, `spawn_with_options`, `SpawnOptions`, `spawn_gen_server`, `spawn_fsm_actor`, `spawn_event_actor`, `spawn_workflow_actor`, `create_facets` |
| Messages | `call_message`, `cast_message`, `new_message`, `tell_reliable` |
| Typed refs | `GenServerRef`, `FsmRef`, `EventRef`, `WorkflowRef` and their errors |
| Clients | `NodeClient`, `ShardGroupClientLocal`, `ShardGroupClientGrpc`, `UnifiedShardGroupClient`, `ElasticPoolClient`, `TaskClient`, `WsThinClient`, `ServiceHttpClient` |
| Facets and storage | `TimerFacet`, `ReminderFacet`, `DurabilityFacet`, `VirtualActorFacet`, `SqliteJournalStorage`, `JournalStorage` |

### Where the code lives

| Path | Holds |
|---|---|
| `sdks/rust/plexspaces-sdk-macros/src/lib.rs` | All annotations |
| `sdks/rust/plexspaces-sdk/src/lib.rs` | Spawn helpers, message helpers, re-exports |
| `sdks/rust/plexspaces-sdk/src/shard_group.rs`, `parallel.rs` | Shard group and parallel clients |
| `sdks/rust/plexspaces-sdk/src/simple_actor.rs` | WASM Tier 1 helpers |
| `crates/actor/src/typed_refs/` | `GenServerRef`, `FsmRef`, `EventRef`, `WorkflowRef`, errors |

### See also

[concepts](concepts.md), [actor-system](actor-system.md), [polyglot](polyglot.md), [wasm-deployment](wasm-deployment.md), [getting-started](getting-started.md), [durability](durability.md), [testing](testing.md), [examples](../examples/README.md), [actor crate README](../crates/actor/README.md).
