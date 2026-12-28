# Detailed Design

Component-by-component reference for PlexSpaces. Each section gives a short intro, the key types with file paths, the settings that matter, and a link to the canonical guide when one exists.
Actors, supervision and virtual actors are in [actor-system.md](actor-system.md). Read [concepts.md](concepts.md) first for the vocabulary (tenant, namespace, actor, facet, journal).
Paths are relative to the repository root.

## Contents

1. [Facets](#facets)
2. [Behaviors](#behaviors)
3. [TupleSpace](#tuplespace)
4. [Channels, mailbox and flow control](#channels-mailbox-and-flow-control)
5. [Event bus, outbox and background tasks](#event-bus-outbox-and-background-tasks)
6. [Key-value store, locks and blobs](#key-value-store-locks-and-blobs)
7. [Process groups](#process-groups)
8. [Shard groups and collective operations](#shard-groups-and-collective-operations)
9. [Workflows](#workflows)
10. [Scheduler](#scheduler)
11. [Elastic pool](#elastic-pool)
12. [WASM runtime internals](#wasm-runtime-internals)
13. [Object registry, SWIM and thin nodes](#object-registry-swim-and-thin-nodes)
14. [Application lifecycle and node shutdown](#application-lifecycle-and-node-shutdown)
15. [Paging](#paging)
16. [Observability and performance internals](#observability-and-performance-internals)
17. [Not implemented](#not-implemented)
18. [Mobility design (not built)](#mobility-design-not-built)

Where to go for the topics not covered here:

| Topic | Guide |
|---|---|
| Actors, ActorRef, supervision, virtual actors, links and monitors | [actor-system.md](actor-system.md) |
| Journal, checkpoints, replay, side effects | [durability.md](durability.md) |
| JWT, tenants, grants, TLS, quotas | [security.md](security.md) |
| Routing a message (tell, ask, HTTP, gRPC, WebSocket) | [message-routing.md](message-routing.md) |
| gRPC and HTTP services | [services.md](services.md) |
| SDK annotations and helpers in Rust, Python, Go, TypeScript | [sdk.md](sdk.md), [polyglot.md](polyglot.md) |
| Deploying WASM applications, WIT contract | [wasm-deployment.md](wasm-deployment.md), [wit-design.md](wit-design.md) |
| Metrics names | [metrics.md](metrics.md) |
| WebSocket protocol | [websocket.md](websocket.md) |
| Database tables | `db/migrations/` and each crate README |

---

## Facets

A **facet** is a plug-in attached to one actor. It can look at each message before and after the handler, and it can react to lifecycle events (attach, detach, EXIT, DOWN, terminate). How to attach facets and how the interceptor order works is in [actor-system.md](actor-system.md#7-facets). This section lists every facet.

```mermaid
flowchart LR
    M["Incoming message"] --> F1["Higher priority facets: before_method"]
    F1 --> F2["Lower priority facets: before_method"]
    F2 --> H["Actor handler"]
    H --> A2["Lower priority facets: after_method"]
    A2 --> A1["Higher priority facets: after_method"]
    A1 --> R["Reply"]
```

`before_method` runs highest priority first, `after_method` runs in reverse (`crates/facet/src/facet_container.rs`).

### Key types

| Type | File | Job |
|---|---|---|
| `Facet` trait | `crates/facet/src/facet.rs` | `facet_type`, `on_attach`, `on_detach`, `before_method`, `after_method`, `on_error`, `get_state`/`set_state`, `get_priority`, plus `on_exit`, `on_down`, `on_init_complete`, `on_terminate_start` |
| `FacetContainer` | `crates/facet/src/facet_container.rs` | Holds the facets of one actor, sorted by priority (highest first) |
| `FacetRegistry`, `FacetFactory` | `crates/facet/src/facet_registry.rs` | Maps a facet type name to a factory so spawn specs can name facets by string |
| Core factories | `crates/actor/src/facet_factories/`, `register_core_facet_factories` in `crates/services/src/service_initialization.rs` | Built-in facets registered at node start |
| `InterceptResult` | `crates/facet/src/facet.rs` | What a before/after hook returns |

`InterceptResult` values: `Continue`; `ReplaceArgs(bytes)` (before only); `ReplaceResult(bytes)` (after only); `ShortCircuit(bytes)` (answer the sender now, for example a cache hit); `Reject(FacetRejection)` (refuse with a `FacetRejectionCode`; counted in `plexspaces_actor_messages_rejected_total{facet,code}`, and the runtime closes the message through the error path so durability never replays it).

### Built-in facets

Use the SDK name in `#[gen_server_actor(facets = ["..."])]` or in `app-config.toml`. Default priorities (higher runs first) are listed once, in [actor-system: Facets](actor-system.md#7-facets).

| SDK name | Does | Code |
|---|---|---|
| `logging` | Logs each message | `crates/facet/src/logging_facet.rs` |
| `metrics` | Per-actor message counters | `crates/facet/src/metrics_facet.rs` |
| `virtual_actor` | Activation gate, idle timeout, passivation | `crates/journaling/src/virtual_actor_facet.rs` |
| `schema_validation` | Rejects messages that do not match a schema, before they are journaled | `crates/journaling/src/schema_validation_facet.rs` |
| `durability` | Journal, checkpoint, replay | `crates/journaling/src/durability_facet/`, `durability_facet_factory.rs` |
| `execution_trace` | Records steps for tracing and debugging | `crates/journaling/src/execution_trace_facet.rs` |
| `timer`, `reminder` | In-memory timers; durable reminders | `crates/journaling/src/timer_facet.rs`, `reminder_facet.rs` |
| `keyvalue` | Tenant-scoped key-value access | `crates/facet/src/capabilities/keyvalue.rs` |
| `locks` | Distributed lock access | `crates/facet/src/capabilities/locks.rs` |
| `registry` | Object registry access | `crates/facet/src/capabilities/registry.rs` |
| `process_group` | Join and publish to process groups | `crates/facet/src/capabilities/process_groups.rs` |
| `transaction` | Transaction access | `crates/facet/src/capabilities/transaction.rs` |
| `stateless_worker` | Marks an actor as a pool worker with no state | `crates/facet/src/capabilities/stateless_worker.rs` |
| `streaming` | Streaming access | `crates/facet/src/capabilities/streaming.rs` |
| `blob_storage` | Blob access | `crates/facet/src/capabilities/blob_storage.rs` |
| `http_client` | Outbound HTTP with allow-list and limits | `crates/facet/src/capabilities/http_client.rs` |
| `secrets` | Secret lookup (values are masked in logs) | `crates/facet/src/capabilities/secrets.rs` |
| `event_emitter` | Publishes `ActorEvent` to the event bus | `crates/facet/src/event_emitter.rs` |
| `rbac` | Declares the roles of which a user must hold one to message the actor; the registry enforces it ([security](security.md#actor-roles-the-rbac-facet)) | `crates/facet/src/rbac_facet.rs` |

The `timer` and `reminder` names are not in `crates/actor/src/facet_factories/`; they are created by their own code in `crates/journaling`. Capability facets give an actor its own handle to a node service. They share a tenant scope: an empty tenant or namespace is refused.

**Recommended order for a durable actor**: `virtual_actor` (reject if not active), `schema_validation` (reject bad input), `durability` (journal only accepted messages), `execution_trace` (record steps that really committed), `metrics`.

### Timer and reminder

| | Timer | Reminder |
|---|---|---|
| Survives restart | No | Yes (stored; delivered at least once) |
| Registered with | `register_once(name, delay)`, `register_periodic(name, interval)`, `register_timer(TimerRegistration)` | `ReminderFacet` plus the node `ReminderService` (`crates/journaling/src/reminder_service.rs`) |
| Delivers | A `timer_fired` message to the actor | A reminder message; wakes a passivated virtual actor |
| On detach or EXIT | All timers cancelled | Reminders stay stored |

Reminders are indexed in storage with a sharded, sparse index (shard = `plexspaces_common::stable_bucket`, FNV-1a, stable across processes and releases; changing it re-shards stored data). A guest can keep one durable alarm per actor with the `alarm-set` host call (stored as the reserved reminder `__alarm__`).

### Custom facets

Implement `Facet` and register a factory:

```rust
registry.register("fraud_detection".into(), Arc::new(FraudDetectionFacetFactory));
let facet = registry.create_facet("fraud_detection", serde_json::json!({ "threshold": "0.95" })).await?;
```

`get_priority` decides where your facet sits in the chain. `FacetContainer::attach` keeps equal priorities in attach order.

---

## Behaviors

A behavior is the message-handling pattern of an actor. Pick one with an SDK annotation ([actor-system.md](actor-system.md#1-actors-behaviors-and-a-first-example)). The traits live in `crates/actor/src/behavior/`.

| `BehaviorType` | Trait | Annotation | Default invocation |
|---|---|---|---|
| GenServer | `GenServer` (`genserver.rs`) | `#[gen_server_actor]` | call (reply) |
| GenEvent | `EventHandler` (`genevent.rs`) | `#[event_actor]` | cast (no reply) |
| GenStateMachine | `StateHandler<S, E>` (`genfsm.rs`) | `#[fsm_actor]` | call |
| Workflow | `Workflow` (`workflow.rs`): `run`, `signal`, `query` | `#[workflow_actor]` | call |
| Custom | `Actor` | `#[actor(facets = [...])]` | varies |

**GenServer error replies.** When a handler returns `Err(BehaviorError)`, the caller gets an immediate reply with `message_type: "error_reply"` and JSON `{"error": "<message>", "success": false}` instead of a timeout, and the actor keeps running. Locally the pending ask resolves with that message; over gRPC `AskReplyResponse` carries `success: false` and `error_message`; scatter-gather counts it as a shard failure. A reply is sent at most once per message.

**Control messages.** A message type starting with `__` (EXIT, DOWN, PING, PONG, INFO) goes to the mailbox's unbounded control lane and is read first (`is_ctrl_message`, `crates/actor/src/actor_monitor/mod.rs`). Callers cannot send them: `ActorRegistry::tell`, `ask` and the gRPC `SendMessage` refuse them. The framework sends its own through `tell_framework`. The receiver identifies control messages by `message_type` only, so a payload that spells `__EXIT__` is just data. Cross-node EXIT and DOWN use the `NotifyActorDown` RPC (node-to-node identity only), which the receiving node checks against the link or monitor it recorded. A `__PING__` is answered with `__PONG__` by the actor loop with no handler code.

---

## TupleSpace

A TupleSpace is a shared board where actors write tuples (ordered lists of values) and others read or take them by pattern. It decouples producers from consumers: nobody needs to know the other's address. Use it for blackboards, task hand-off, voting and barriers. See the [multi_agent_coordination example](../examples/typescript/apps/multi_agent_coordination/README.md).

```mermaid
flowchart LR
    P["Producer actor"] -->|"write(tuple)"| S["TupleSpace for tenant + namespace"]
    C1["Consumer"] -->|"read(pattern): copy"| S
    C2["Consumer"] -->|"take(pattern): remove"| S
```

Key types (`crates/tuplespace/src/`):

| Type | File | Notes |
|---|---|---|
| `TupleSpace` | `space.rs` | `write`, `read`, `take`, `read_all`, `watch`, `count`, `exists` |
| `Tuple`, `TupleField` | `tuple.rs` | Fields: `Integer`, `String`, `Boolean`, `Binary`, `Float`, `Null` |
| `Pattern`, `PatternField` | `pattern.rs` | `Exact(field)`, `Wildcard`, `Type(FieldType)`, `Predicate` (in-process only, cannot be serialized) |
| `TupleSpaceFactory` | `factory.rs` | One space per `(tenant, namespace)` |
| `lease.rs`, `lattice_space.rs`, `crdt.rs` | | Tuple leases and a CRDT-based space |

```rust
use plexspaces_tuplespace::{Pattern, PatternField, Tuple, TupleField};
space.write(Tuple::new(vec![
    TupleField::String("order".into()), TupleField::String(id), TupleField::String("pending".into()),
])).await?;
let pattern = Pattern::new(vec![
    PatternField::Exact(TupleField::String("order".into())),
    PatternField::Wildcard,
    PatternField::Exact(TupleField::String("pending".into())),
]);
let taken = space.take(pattern).await?; // Option<Tuple>; concurrent takers never get the same tuple
```

`read` copies a match, `take` removes it atomically. gRPC (`crates/services/src/tuple_service/`), `ActorContext::get_tuplespace()` and WASM actors (`ts-write`, `ts-read`, `ts-take`, `ts-read-all`, protobuf bytes decoded once at the host) all resolve the space from the caller's tenant and namespace.

Storage is chosen by `runtime.tuplespace_provider` (proto `RuntimeConfig`, field 19):

| `provider_type` | Notes |
|---|---|
| unset | In memory, lost on restart |
| `sqlite`, `postgres` | `tuples` table scoped by tenant and namespace |
| `redis` | Multi-node; scoped keys and pub/sub for watch events |
| `dynamodb` | Partition key is the scope |

See the [tuplespace README](../crates/tuplespace/README.md) for layouts and feature flags.

---

## Channels, mailbox and flow control

A **channel** is a named queue or topic in a tenant and namespace. A **mailbox** is the per-actor inbox, built on a channel when it must be durable. **Flow control** keeps a fast sender from overwhelming a slow receiver.

```mermaid
flowchart LR
    S["Sender"] --> T{"Fire and forget OK?"}
    T -->|"yes"| TELL["tell(ctx, msg) into bounded mailbox"]
    T -->|"no, must survive crashes"| OB["Node outbox"]
    OB --> RELAY["OutboxRelay with AIMD limiter"]
    RELAY -->|"MailboxFull: halve limit, back off"| RELAY
    RELAY --> TELL
    TELL --> A["Actor"]
```

### ChannelService

`ChannelService` (trait in `crates/common/src/channel_service.rs`, implemented by `ChannelServiceImpl` in `crates/channel/src/channel_service.rs`) serves every tenant on a node. Every call takes a `RequestContext`; a channel is addressed by `(tenant, namespace, name)`.

| Call | Meaning |
|---|---|
| `send_to_queue`, `receive_from_queue` | Queue: each message to one consumer. Receive consumes it, so delivery through this trait is at most once. `timeout = None` waits, `Some(ZERO)` polls |
| `publish_to_topic`, `subscribe_to_topic` | Topic: every subscriber gets each message |
| `shutdown` | Closes all channels at node shutdown |

Limits (builder methods on `ChannelServiceImpl`): per-scope channel quota (`with_scope_quota`), node-wide cap (`with_max_channels`), max message size (`with_max_message_bytes`), bounded queue capacity per channel. Idle channels are recycled scope-first. See the [channel README](../crates/channel/README.md).

### Backends (`crates/channel/src/`, Cargo features)

| Backend | Feature | Durable | Ack and redelivery | Use |
|---|---|---|---|---|
| In memory (`in_memory.rs`) | always | No | Yes | Tests, dev |
| SQLite and PostgreSQL (`sql.rs`) | `sql-backend` (`sqlite-backend`, `postgres-backend`) | Yes | Yes, with `visible_at` and `delivery_count` | Outbox, durable mailbox |
| Redis (`redis_backend.rs`) | `redis-backend` | Yes | Yes | Distributed queues |
| Kafka (`kafka_backend.rs`) | `kafka-backend` | Yes | Yes | High throughput |
| NATS (`nats_backend.rs`) | `nats-backend` | With JetStream | With JetStream | Light pub/sub |
| SQS (`sqs_backend.rs`) | `sqs-backend` | Yes | Yes | AWS |
| UDP multicast (`udp_backend.rs`) | `udp-backend` | No | No | Best-effort cluster broadcast; TTL 1, datagram at most 65,507 bytes |
| Process group (`process_group_backend.rs`) | | No | No | Channel API over a process group |

All backends pass one shared conformance suite (`crates/channel/src/conformance.rs`).

### Mailbox

`crates/channel/src/mailbox/`. Every mailbox has two lanes: a **control lane** (unbounded, for `__` messages) and a **data lane** (bounded). Dequeue checks the control lane first with one atomic load.

- `Mailbox::new(...)` returns `(Mailbox, MailboxReceiver)`. The receiver is owned by the actor task alone, so dequeue needs no lock. `MailboxBuilder` is the fluent form.
- **In-memory** mailbox: the actor pops the queue directly; delivery is at most once.
- **Durable** mailbox (a persistent channel: SQLite, Postgres, Redis, Kafka, SQS): a staging queue feeds a writer task that persists with `Channel::send`; a pump claims messages and feeds the actor. The actor acks after the handler succeeds and nacks after a failure; a nacked message is requeued or dead-lettered when retries run out; an unacked message is redelivered after the visibility timeout. Delivery is at least once, so handlers must be idempotent. A backend that cannot persist, ack and redeliver is refused with `MailboxError::PersistenceUnavailable`.
- **Backpressure** (`BackpressureStrategy`, `proto/plexspaces/v1/common/common.proto`): `ERROR` (default; the sender gets `MailboxFull` at once), `DROP_OLDEST`, `DROP_NEWEST`, and opt-in `BLOCK`: the sender awaits a dequeue (Go-channel style) up to `MailboxConfig.block_timeout` (default 5 s), then gets `MailboxFull`. `BLOCK` is opt-in because actors that block on each other deadlock (do not use it between actors that send to each other); the timeout bounds that, and `ERROR` stays the default so no caller stalls unnoticed. Every depth decrement wakes a waiter (in-memory consume, durable pump, persistence finish, eviction), and closing intake or dropping the receiver wakes them all. A waiting message keeps its idempotency claim until it is stored or times out, so a client retry meanwhile is reported as a duplicate. It applies to local mailboxes only: a remote send never waits for the peer's mailbox, it returns the error (a wait would hold a connection and a task per sender). `tell_reliable` never stores a message for a full local mailbox.
- **Idempotency** is off by default and opt-in per actor with `ActorConfig.mailbox.idempotency.enabled`. When on, a message whose `idempotency_key` repeats is handled by `ConflictResolutionPolicy` (`proto/plexspaces/v1/common/idempotency.proto`): `KEEP_ORIGINAL` (default; drop the duplicate) or `OVERWRITE` (last write wins; if both carry a `sequence_number`, only a strictly higher one replaces).
- **Graceful stop**: `Actor::stop()` calls `mailbox.graceful_shutdown(timeout)` for non-memory channels so in-flight messages finish.

### SQL channel claims

For SQLite and PostgreSQL (`crates/channel/src/sql.rs`, table `channel_messages`): `receive` first releases expired claims, then claims rows with `visible_at <= now` in one atomic statement and stamps a fresh `claim_token` and `visible_at = now + visibility_timeout`. `ack` deletes only rows with a live claim. `nack(requeue, delay)` clears the claim, adds 1 to `delivery_count` and sets `visible_at = now + delay`. `visible_at` is `0` (not NULL) for "visible now" so the index comparison stays simple. `delivery_count` is stored, so retry budgets and backoff survive a relay restart. Time comes from an injected clock (`crates/channel/src/clock.rs`).

### Outbox relay and AIMD

`crates/channel/src/outbox/`:

| Type | File | Job |
|---|---|---|
| `ConcurrencyLimiter` | `concurrency_limiter.rs` | Lock-free AIMD limit: +1 on success, halve on rejection, between `min_limit` and `max_limit`; `FIXED` strategy disables adaptation. Permit is released on drop |
| `OutboxRelay` | `outbox_relay.rs` | Drain loop: claim a batch sized by free permits, `tell` each, then ack the batch with one `ack_many` (a failed one is nacked with backoff) |
| `PartitionedOutboxRelay`, `HashRouter` | `partitioned_relay.rs`, `hash_router.rs` | N independent relays; `FNV-1a(target) % N` keeps per-recipient order. Channels are in memory, so not durable |
| Dispatch helpers | `dispatch_proto.rs` | Encode and decode `DispatchRequest` and `DispatchResponse`, validate `OutboxConfig` |
| Metrics | `metrics.rs` | `plexspaces_outbox_relay_*` and `plexspaces_outbox_limiter_*` (labels `tenant_id`, `namespace`); see [metrics.md](metrics.md) |

Feedback loop: a full mailbox returns `MailboxFull` (`DeliveryError::Capacity`), the limiter halves, the relay nacks with `compute_backoff(policy, delivery_count)`, the message stays invisible until `visible_at`, and later successes raise the limit again. The rejection is the only signal between sender and receiver. Retry math is shared in `crates/common/src/retry.rs` (`compute_backoff`, `should_retry`; `jitter_ratio` 0 is deterministic, 1 is full jitter). The relay retries per `runtime.outbox.retry_policy`.

Tuning: `mailbox_capacity` (actor config) is the real admission gate; set `initial_limit` near half of it; `max_limit` a few times `initial_limit`; `relay_interval_ms` and `relay_batch_size` (`OutboxConfig`) trade latency against database round trips; `RetryPolicy.max_attempts` decides when a message is dead-lettered.

| Pattern | Use when | Durable |
|---|---|---|
| `actor_ref.tell(ctx, msg)` | Low-latency, loss on crash is acceptable | No |
| Node outbox / `OutboxRelay` | Must survive crashes, needs retry and dead letters | Yes |
| `PartitionedOutboxRelay` | High fan-out with per-recipient order | No |

---

## Event bus, outbox and background tasks

### Event bus

`EventBus` (`crates/common/src/event_bus.rs`) is typed publish/subscribe over the node's `ChannelService`. An event is a proto message implementing `BusEvent` (a topic constant), so subscribers receive decoded values. Reach it with `ServiceLocator::event_bus()` or `ActorContext::event_bus()`.

- **Tenant events** (`publish`, `subscribe`) live in the caller's tenant and namespace. `EventEmitterFacet` publishes `ActorEvent` on topic `actor-events`.
- **Framework events** (`sys/` topics: `NodeReachableEvent`, `NodeUnreachableEvent`, `OutboxPendingEvent`, `TaskCompletedEvent`) use the reserved tenant `system`; tenant code cannot publish or subscribe there.
- Reachability events come from `WsRegistry` (a session opens or the last one for a node closes) and SWIM (a direct probe changes a peer's state). Events only cut latency; every consumer also polls.

### Node outbox

`OutboxRelayService` (`crates/channel/src/outbox/service.rs`) implements `OutboxService` (`crates/common/src/outbox_service.rs`). `enqueue` stores a message in channel `outbox/<destination_node_id>` of the caller's scope and wakes that destination's relay. The database is the source of truth, so a restart loses nothing.

```mermaid
sequenceDiagram
    participant A as Sender actor
    participant R as ActorRegistry
    participant O as OutboxRelayService
    participant DB as Channel table
    participant D as Destination actor
    A->>R: tell_reliable_via_service
    R-->>A: delivered, or error for denied or unknown actor
    R->>O: remote node unreachable: enqueue (behind any backlog)
    O->>DB: store in outbox/destination-node
    O->>D: relay delivers via ActorRegistry::tell
    D-->>O: ok, or MailboxFull (AIMD backs off)
```

- `tell_reliable_via_service` stores only for a REMOTE node that is unreachable (open per-node circuit, or a transient failure). A local target is delivered directly: a full local mailbox is returned as `MailboxFull`. A denied namespace or unknown actor is returned to the caller. Once a message for a node is stored, later ones follow it until the scope has nothing pending; policy is `runtime.outbox.delivery` (`DeliveryPolicy`), see [message routing](message-routing.md#reliable-delivery-tell_reliable-and-the-outbox).
- A supervisor starts relays from `OutboxPendingEvent` and from a periodic sweep (`ChannelRepository::pending_channels`), expedites deferred messages when `NodeReachableEvent` arrives (debounced to 1 per second), retires a relay after three empty sweeps, and caps live relays with `max_destinations`.
- Delivery is at least once. A receiver that cannot tolerate repeats enables mailbox idempotency.
- Idle waits use `AdaptiveIdle` (`crates/channel/src/wake.rs`): a wake or stop ends the wait at once; otherwise it doubles from 500 ms to a ceiling.
- WASM guests: `GuestMessageSender::send_message_durable` tries a direct `tell`, then the outbox. The result reports `accepted`, `queued`, `rejected`. Without an outbox the message is rejected, not stored.

### Background tasks

`TaskService` (`crates/elastic-pool/src/tasks/`) implements `BackgroundTaskService` (`crates/common/src/task_service.rs`): durable jobs that run on the workers of an elastic pool.

- **The queue row decides ownership.** The claim holder runs the task. A task record in the key-value store (`tasks/rec/<id>`) is a read model written only by the claim holder. Cancel writes a tombstone (`tasks/cancel/<id>`) that the claim holder checks before running; a running task answers `AlreadyFinished`.
- One worker loop (a **lane**) per `(tenant, namespace, queue)` claims one task at a time, checks a worker out of the queue's pool, asks it the task's method within the lease (`visibility_timeout_seconds`), and checks the worker back in. A failed attempt is nacked with backoff until the retry cap (at most 1000 attempts), then the task is `FAILED` and the row dropped. `TaskCompletedEvent` is published on every terminal state.
- `initial_delay` (0 to 7 days) and `deadline` are applied by the claim holder. `idempotency_key` makes a repeated submit return the first task id. Limits: `task_quota.max_pending` and `max_queues` per scope. A task of another scope is `NOT_FOUND`.
- Idle lanes retire after 2 minutes; a 30 s sweep restarts lanes for durable queues with due work.
- Known gaps: a crash between writing the record and enqueueing leaves a PENDING record nothing runs; the quota is soft and per node; two concurrent submits with the same idempotency key can both enqueue; a task longer than its lease is cut off and counts as a failed attempt.
- Surfaces: gRPC and REST `TaskService` (`crates/services/src/task_service.rs`), Rust `TaskClient`, the `host-tasks` WIT interface (`task-submit`, `task-get`, `task-cancel`), and `host.tasks` in the Python, Go and TypeScript SDKs. Example: [background_tasks](../examples/rust/embedded/background_tasks/README.md).

---

## Key-value store, locks and blobs

### Key-value store

`KeyValueStore` (trait in `crates/common/src/keyvalue_store.rs`; backends in `crates/keyvalue/`) is tenant-scoped storage with exact keys. It is not a TupleSpace: reads do not remove anything.

| Backend | Type | Feature |
|---|---|---|
| SQLite, PostgreSQL | `sql::SqlKVStore` | `sql-backend` |
| Redis | `redis::RedisKVStore` | `redis-backend` |
| DynamoDB | `ddb::DynamoDBKVStore` | `ddb-backend` |
| S3, GCS, Azure, local files | `blob::BlobKVStore` | `blob-backend` |

Pick one with `create_keyvalue_store_from_runtime` (`RuntimeConfig.db` and `keyvalue_provider`, field 20). Rules: `list_keys` is a literal, case-sensitive prefix; TTLs have whole-second granularity and zero means already expired; `increment` is atomic on an 8-byte big-endian `i64`; `cas` is atomic and `expected = None` means "must not exist". An empty tenant is refused with `KeyValueStoreError::TenantRequired`. All backends share one conformance suite.

### Locks

`LockManager` (`crates/keyvalue/src/locks/manager.rs`) gives lease-based distributed locks with SQL, Redis, DynamoDB and in-memory implementations. A holder must renew before the lease ends. Actors use the `locks` facet or the `lock-acquire`, `lock-release`, `lock-renew` host calls.

### Blobs

`BlobService` (`crates/blob/src/service.rs`) stores binary objects. Bytes go to an object store (embedded `rustfs`, AWS S3, GCS or Azure); metadata goes to SQL (`blob_metadata`). Object path: `/plexspaces/{tenant_id}/{namespace}/{blob_id}`.

```mermaid
flowchart LR
    C["Client"] -->|"upload, download raw: blob HTTP port"| B["BlobService"]
    C -->|"metadata, list, delete, presign: node port"| B
    B --> O["Object store"]
    B --> M["Metadata DB"]
    C -.->|"presigned URL"| O
```

- HTTP: `POST /api/v1/blobs/upload` (multipart) and `GET /api/v1/blobs/{id}/download/raw` on the blob HTTP port (default node port + 100). gRPC-gateway on the node port: `GET /api/v1/blobs/{id}`, `GET /api/v1/blobs`, `DELETE /api/v1/blobs/{id}`, `POST /api/v1/blobs/{id}/presigned-url` (GET or PUT, with expiry).
- Config (`BlobConfig`, env): `BLOB_BACKEND` (default `embedded`), `BLOB_BUCKET`, `BLOB_ENDPOINT` (unset with `embedded` starts `rustfs`; binary from `EMBEDDED_OBJECT_STORE_BIN`). The node runs `<bin> server --address 127.0.0.1:PORT <DATA_DIR>` (data dir positional, a temp dir) with a freshly generated key pair in `RUSTFS_ACCESS_KEY`/`RUSTFS_SECRET_KEY`, because the server refuses anonymous requests, and hands the same pair to its blob client. Another S3 server works if it takes the data dir positionally and reads those variables. A start that fails (exit, timeout) returns the last 4 KiB of the server's stderr in the error. Tested against rustfs 1.1.0; `crates/blob/src/embedded_object_store.rs`, `BLOB_REGION`, `BLOB_ACCESS_KEY_ID`/`AWS_ACCESS_KEY_ID`, `BLOB_SECRET_ACCESS_KEY`/`AWS_SECRET_ACCESS_KEY`, `BLOB_PREFIX`, `expiry_sweep_*`.
- **Expiry**: a blob past `expires_at` is hidden from every read, list and presign, and the node's reaper removes the object (first) and row on the sweep interval. Hide plus reclaim means correctness never depends on sweep timing. DynamoDB TTL is not used because it would orphan the object.

---

## Process groups

A **process group** is a named set of actors for pub/sub and fan-out (Erlang `pg` style). Groups are scoped to a tenant and namespace.

- Registry: `ProcessGroupRegistry` in `crates/actor/src/process_groups.rs` (`process_groups/membership.rs`, `queries.rs`). gRPC service: `crates/services/src/process_group_service/`. Reach it with `ServiceLocator::get_process_group_service()`.
- Operations (trait `ProcessGroupService`, all take `&RequestContext`): `create_group`, `delete_group`, `join_group(name, actor_id, topics)`, `leave_group`, `get_members` (whole cluster), `get_local_members`, `list_groups`, `publish_to_group(name, topic, message)` which returns the recipient count.
- A group name is 1 to 255 characters, with no control or invisible characters and no `:member` segment. A topic filter on `publish_to_group` delivers only to members that joined with that topic. Joins are counted, so an actor that joined twice must leave twice.
- Guests use `pg-join`, `pg-leave`, `pg-members`, `pg-broadcast`. Actors can declare the `process_group` facet.

---

## Shard groups and collective operations

A **shard group** is a fixed set of actors of one type, spread over nodes, that work on parts of a data-parallel job. Group definition, `DataParallelConfig`, placement and the RPCs are in `proto/plexspaces/v1/actors/actor_runtime.proto`; the service is `crates/services/src/actor_service/`.

```mermaid
flowchart TD
    L["Leader / client"] -->|"CreateShardGroup with placement"| G["Shard group"]
    G --> S1["Shard 0"]
    G --> S2["Shard 1"]
    G --> S3["Shard N"]
    L -->|"ScatterGather: same query to every shard"| G
    L -->|"SendToShard: one shard"| S2
    S1 -->|"responses"| L
    S3 -->|"responses"| L
```

### Placement

`NodePlacement` (labels, `required_labels`, `resource_requirements`, preferred and `avoid_node_ids`, `node_ids`, `from_registry`) is the single placement type. It lives in `DataParallelConfig.placement` for shard groups and in `ActorResourceRequirements.placement` for the scheduler ([Scheduler](#scheduler)). `CreateShardGroup` spawns each shard on the node that placement selects: local shards through the actor factory, remote ones through the target node's `SpawnActor` gRPC.

Rules from the code:
- The group key `(tenant, namespace, group id)` is reserved before any shard spawns; a second create of the same key is `ABORTED`.
- Invalid requests (empty group id or type, `shard_count` 0 or above `MAX_SHARD_COUNT` of 10,000, too many `node_ids`, placement outside the cluster) carry their gRPC code to the caller.
- A group of another tenant or namespace is `NOT_FOUND`, never a permission error.
- Shard groups are node-local tables: `list_shard_groups` and `delete_shard_group` work on this node's table.

### Operations

| RPC | Meaning |
|---|---|
| `ScatterGather` | Send the same `query` to every shard, collect `shard_responses`. It broadcasts the query; it does not split a payload. Partial failures are tolerated and reported in stats |
| `MapShardGroup` | Apply an operation across the shards |
| `SendToShard` | One shard, chosen by `partition_key` (partitioner) or by `load_balancing` (see below) |
| `BroadcastShardGroup` | Fan out one message to all shards; per-shard acks |
| `ReduceShardGroup` | Query all shards, take the `target` field (dot path) from each reply, combine with a built-in reduction; result at the caller |
| `AllReduceShardGroup` | Reduce, then broadcast the result back to all shards as an event |
| `BarrierShardGroup` | Wait until shards have drained earlier messages (below) |
| `SpawnActors` | Batch spawn; `instances_count > 1` names replicas `{actor_id}-0`, `-1`, ... |

**Reductions** (`CollectiveReduction`, proto `COLLECTIVE_REDUCTION_*`): `SUM`, `MIN`, `MAX`, `PRODUCT`, `CONCAT` (scalars become one-element arrays), `BOOL_AND`, `BOOL_OR`. Only these built-ins exist; user-defined reducers are not accepted over RPC.

**SendToShard.** Exactly one of `partition_key` or `load_balancing` must be set (both or neither is `INVALID_ARGUMENT`). A key goes through the group's partitioner (hash, consistent hash or range; `crates/services/src/actor_service/partition/strategies.rs`), so one key always reaches one shard. `ROUND_ROBIN`, `LEAST_LOADED` and `RANDOM` go through `TaskRouter::select_shard_actor` (`crates/scheduler/src/task_router.rs`). Least loaded uses mailbox depth (`ActorRegistry::queue_depth`); a shard on another node counts as idle until a load is reported with `update_actor_load`.

**Barrier.** A barrier waits until the shards of one group have processed everything sent before it. It is a per-caller drain, not a rendezvous between callers. The actor runtime itself acks the barrier message in mailbox order, before facet interception, and it is never journaled. `min_acks = 0` means every shard; the call returns once `min_acks` shards ack, and the others are listed in `missing_shard_ids`. Rounds are sequential per `barrier_id`: round 0 means "next", repeating the last completed round is an idempotent retry, anything else is `FAILED_PRECONDITION`. An empty or over-256-byte `barrier_id` is `INVALID_ARGUMENT`; a group records at most 1,000 barrier ids.

### Pure helpers

`crates/actor/src/parallel.rs` holds the stateless logic so the service stays a thin controller: `reduce_values`, `select_collective_value`, `build_collective_message`, `scatter_stats_from_results`, `shard_query_responses_from_results`, `shard_group_config`, `resolve_timeout` (clamped to `0..=MAX_SHARD_TIMEOUT_SECS` = 3,600 s; default `DEFAULT_SHARD_TIMEOUT_SECS` = 30 s). Public names use shard-group vocabulary; MPI terms (`Bcast`, `Reduce`, `Allreduce`, `Barrier`, `Scatter`+`Gather`) are only a mental map for readers who know MPI.

SDK calls use typed request structs in all four languages (`CreateShardGroupRequest`, `ScatterGatherRequest`, ...); the reply field is `shard_responses`, and the request field is `query`. See [sdk.md](sdk.md) and the [mpi_collectives example](../examples/go/apps/mpi_collectives/README.md).

### Scaling benchmarks

Two modes judge a shard group. **Strong scaling**: total work is fixed and divided among more shards (`batch_size = total / shards`); throughput rises, then falls as coordination dominates. **Weak scaling**: work per shard is fixed and the total grows; throughput should stay flat (`Eff%` near 100). The key diagnostic is granularity `Gran = compute / coordination`; below 1.0 each scatter-gather round trip costs more than the work, so batch more items per shard message. `Eff% = actual_rps / ideal_linear_rps`, with the smallest shard count as baseline. The `parallel_ai_inference` examples ([Python](../examples/python/apps/parallel_ai_inference/README.md), [Rust](../examples/rust/apps/parallel_ai_inference/README.md)) expose `run_scaling_benchmark`, `run_weak_scaling_benchmark` and `run_collective_benchmark`.

---

## Workflows

A workflow is a durable definition of steps run by an executor that records every status change, step attempt and signal in storage. If the node dies, another node takes the execution over and resumes it. Crate: `crates/workflow` ([README](../crates/workflow/README.md)).

### Step types

From `StepType` in `proto/plexspaces/v1/workflow/workflow.proto`: `TASK` (call an actor method), `PARALLEL`, `MAP`, `WAIT`, `CHOICE`, `SIGNAL` (wait for an external signal). `compensation (on_error)` is not implemented.

### Execution

```mermaid
sequenceDiagram
    participant C as Client
    participant X as WorkflowExecutor
    participant S as WorkflowStorage
    participant D as StepDispatcher
    C->>X: start(definition, input)
    X->>S: execution PENDING then RUNNING
    X->>S: record step attempt
    X->>D: run attempt
    D-->>X: output or error
    X->>S: complete or fail attempt
    Note over X: on error: backoff by RetryPolicy, next attempt
    X->>S: output, status COMPLETED
```

Key files: `executor.rs` and `executor/` (`task.rs`, `parallel_map.rs`, `choice.rs`, `wait_signal.rs`), `dispatch.rs`, `resume.rs`, `heartbeat.rs`, `runner.rs` and `runner/` (node-level `WorkflowRunner`), `storage/`, `workflow_actor.rs`, `control_json.rs`.

- **Retry**: exponential backoff with jitter (`compute_backoff`), one step record per attempt.
- **Concurrency**: parallel branches and map items run inside the execution's future. A parallel or map step may have at most `MAX_STEP_WIDTH` = 1,000 branches or items (else `InvalidDefinition`); a map without `max_concurrency` runs `DEFAULT_MAP_CONCURRENCY` = 64 at once.
- **Task steps** call an actor through `StepDispatcher` (`ActorStepDispatcher` on a node). Step `config` is `TaskStepConfig`: `actor` (canonical id), `method`, `timeout_ms` (0 or absent means 30000). The call is a `call` message with JSON `{"action": <method>, "input": <step input>, "idempotency_key": "<execution id>:<step id>"}` in the workflow's own tenant and namespace; the reply JSON is the step output. `StepFailed` and `TargetUnavailable` are retried per the policy; `InvalidStep` is not. Delivery is at least once, so handlers should drop repeated keys. Tests use `SimulatedStepDispatcher` (feature `test-support`).

### Storage and tenancy

`WorkflowStorage` (`crates/workflow/src/storage/workflow_storage.rs`) is the single storage contract. Implementations: `SqlWorkflowStorage` (SQLite, PostgreSQL) and `DynamoDBWorkflowStorage` (feature `ddb-backend`). Choose with `RuntimeConfig.workflow_provider` (field 21: `sqlite`, `postgres`, `dynamodb`; unset uses `runtime.db`). `redis`, or `dynamodb` without the feature, is a startup error rather than a silent fallback.

- Every call takes the caller's `RequestContext`. An empty tenant or namespace is `PermissionDenied`. Definitions are keyed by `(tenant, namespace, id, version)`; ids and versions cannot contain `#` or be empty.
- Both backends pass one conformance suite (`crates/workflow/tests/suite/storage_scenarios.rs`).
- Step configs, inputs, outputs and signal payloads are `google.protobuf.Value`; integers beyond 2^53 are rejected.
- A backend failure that can be retried is `WorkflowError::StorageUnavailable` (gRPC `UNAVAILABLE`); other failures are `Storage` (`storage/transient.rs`).
- DynamoDB uses a sparse, sharded `recovery_index` (eight shards per status) for the stale scan, and base-table reads for anything that must be read-your-write.

### Recovery

The runner heartbeats executions it owns. An execution whose heartbeat is stale can be taken over atomically with `claim_stale_execution`; the loser gets `ConcurrentUpdate`. The only cross-tenant read is `list_stale_executions`, which requires a `RecoveryScope`.

- **Resume** (`execute_from_state`): read the step history once, replay the walk from step 0, and skip every step with a COMPLETED row, feeding its recorded output forward. A skipped choice step supplies its recorded `choice_taken`. The step that was in flight is closed as CANCELLED ("interrupted; superseded by attempt N") and runs again as the next attempt, so side effects must be idempotent. A recorded step is reused only if its recorded input equals the recomputed input; otherwise it runs again and a warning is logged.
- **Poison executions** are bounded by `resume_attempts` and `not_before` on the execution row. `claim_stale_execution` takes a `ClaimDecision`: `Resume { expected_attempts, retry_delay_secs }` or `Exhausted { expected_attempts, reason }`. An exhausted execution becomes FAILED and loses its owner so the old owner's next heartbeat fails. The runner computes the delay (`resume_backoff_initial * 2^attempts`, capped, 20 percent jitter), so storage stays deterministic. A heartbeat after `not_before` resets the counter.
- A node that shuts down gracefully calls `release_ownership`, which makes its executions stale at once so another node claims them without waiting for the heartbeat threshold.

### Workflow control actor

`WorkflowControlActor` (`crates/workflow/src/workflow_actor.rs`) lets actors and WASM guests start, query, cancel, signal and resume executions of their own tenant by JSON message. Spawn it with `spawn_workflow_control(ctx, service_locator, name, runner)` where `runner = node.workflow_runner()`.

- Request: a `call` message whose JSON is the proto3 JSON of `WorkflowControlRequest` (one of `start`, `query`, `cancel`, `signal`, `resume`). Example: `{"start": {"definitionId": "order", "definitionVersion": "1.0", "input": {"n": 7}}}` answers `{"started": {"executionId": "01J..."}}`. `start` and `resume` return while the run proceeds; query for the result.
- Every error, even malformed JSON, is a reply `{"failure": {"code": "WORKFLOW_ERROR_NOT_FOUND", "message": "..."}}`. Codes: `STORAGE`, `SERIALIZATION`, `NOT_FOUND`, `INVALID_DEFINITION`, `EXECUTION`, `CONCURRENT_UPDATE`, `PERMISSION_DENIED`, `SHUTTING_DOWN`, `AT_CAPACITY` (`max_concurrent_runs` or `max_concurrent_resumes`), `STORAGE_UNAVAILABLE`.
- Scope: the actor works in the tenant and namespace it was spawned with. The request has no scope field and unknown fields are refused, so a caller cannot reach another tenant.

---

## Scheduler

`crates/scheduler`. It picks nodes for actors and tasks.

| Type | File | Job |
|---|---|---|
| `NodeSelector` | `node_selector.rs` | Filters and scores nodes using `ActorResourceRequirements.placement` |
| `CapacityTracker` | `capacity_tracker.rs` | Node capacity data |
| `SchedulingServiceImpl` | `service.rs` | `ScheduleActor` RPC |
| `BackgroundScheduler`, `SchedulerLimits` | `background.rs` | Worker that processes stored requests |
| `TaskRouter` | `task_router.rs` | Shard choice for `SendToShard` (round robin, least loaded, random) |
| State store | `state_store/` (`sql.rs`, `ddb.rs`) | `SchedulingStateStore` (SQLite, or DynamoDB with `ddb-backend`) |

**Claiming requests.** `ScheduleActor` stores a request as PENDING and publishes it to channel `scheduling:requests`. Every node runs a `BackgroundScheduler`; any number may share one store and each request is handled by exactly one:

1. `claim_request(ctx, id, claimant, lease)` turns PENDING (or a CLAIMED request whose claim lapsed) into CLAIMED in one conditional write. `Ok(true)` only for the winner.
2. The winner selects a node and calls `finish_request`, a conditional write that applies only while the request is still CLAIMED by that claimant. `Ok(false)` means the claim lapsed and another scheduler took over: nothing is written, the loss is logged and counted in `plexspaces_scheduler_claim_lost_total`.
3. A scheduler that dies after claiming leaves a CLAIMED row; once the lease lapses the next sweep claims it again.
4. Time comes from the injected `Clock` of the store, never from the database, so tests move a `ManualClock`. The channel message is only a wake-up; the store decides.
5. `stop()` lets the in-flight request finish; `wait_stopped()` returns when the worker ended, and node shutdown awaits it.

Errors: `SchedulingStoreError` (`NotFound`, `AlreadyExists`, `ScopeMismatch`, `InvalidRequest`, `Backend`); `ScheduleActor` maps `AlreadyExists` to gRPC `ALREADY_EXISTS`. The lease has no renewal, so it must outlast one request's processing.

---

## Elastic pool

A pool of worker actors with checkout and checkin, optional auto-scaling, keyed by `(tenant, namespace, name)`. Crate: `crates/elastic-pool`.

```mermaid
flowchart LR
    CL["Client or actor"] -->|"checkout"| P["ElasticPool"]
    P --> W1["Worker actor"]
    P --> W2["Worker actor"]
    CL -->|"checkin(checkout id)"| P
    SC["Auto-scaler"] -->|"scale up or down"| P
```

| Type | File |
|---|---|
| `ElasticPoolService` trait (`create_pool`, `checkout`, `checkin`, `get_metrics`, `scale_to`, `scale_by`, `pause_scaling`, `resume_scaling`, `drain`, `delete_pool`, `shutdown`) | `plexspaces-service-traits` |
| `ElasticPool` (workers and logic), `PoolRegistry` (the service for every scope of a node), `PoolQuota` | `crates/elastic-pool/src/elastic_pool.rs`, `pool_registry.rs` |
| gRPC `PoolService` | `crates/services/src/pool_service.rs` ([services.md](services.md#poolservice)) |
| Rust client | `ElasticPoolClient::from_service_locator(...)` in `plexspaces-sdk` |
| Proto | `proto/plexspaces/v1/pool/pool.proto`; node config `PoolTemplate`, `PoolQuotaConfig` in `release.proto` |

Behavior:
- **Templates, not free creation.** Pools come from node-level templates (`runtime.pools`, see [installation.md](installation.md#worker-pools)); a scope's pool is created on its first checkout of the template's name. `runtime.pool_quota` bounds pools and total `max_size` per scope. Guests get no `pool-create` call, so they cannot pick worker counts. An explicit `create_pool` over gRPC needs a tenant admin; checkout, checkin and reads need a member.
- **Workers are real actors** spawned from `actor_config.actor_type` in the pool's tenant and namespace. A pool whose workers cannot start is an error; one that starts smaller keeps working and the scaler retries.
- **Checkout ownership.** Checkin must present the checkout id it was handed; an unknown, returned or foreign id is `InvalidCheckout`. An unhealthy checkin stops the worker and spawns a replacement. `delete` refuses while workers are checked out unless `force`; a refused delete leaves the pool registered (`PoolBusy`).
- **Scaling.** `current_load = min(1.0, (busy + waiting) / total)`. Scale up when above `scaling_threshold` (default 0.8), down when below `scale_down_threshold` (default 0.3), clamped to `min_size..=max_size` and `ScalingPolicy` step bounds (`max_scale_step == 0` means 10). `cooldown` default 30 s; `scaling_check_interval` default 10 s (minimum 10 ms). `drain` waits on a signal, not by polling.
- **Shutdown.** `shutdown(timeout)` runs in the node's `applications` stage: refuse new checkouts, give holders time to check in (grace left minus a 2 s `POOL_FORCE_STOP_RESERVE`), then force-delete every pool so no worker outlives the node.
- **WASM host calls**: `pool-checkout`, `pool-checkin`, `pool-get-metrics`. See [wasm-deployment.md](wasm-deployment.md) and the [migrating_merlin example](../examples/python/apps/migrating_merlin/README.md).

---

## WASM runtime internals

Crate `crates/wasm-runtime`. For deploying and writing guests see [wasm-deployment.md](wasm-deployment.md), [polyglot.md](polyglot.md), [wit-design.md](wit-design.md) and [wasm-performance.md](wasm-performance.md).

```mermaid
flowchart TD
    G["Guest actor: Python, TypeScript, Go, Rust"] --> W["WIT contract: wit/plexspaces-actor"]
    W --> H["Host adapter: simple_component_host.rs, component_host.rs"]
    H --> F["HostFunctions: host_functions.rs"]
    F --> S["Node services: ActorRegistry, KV, tuplespace, channels, outbox, tasks"]
```

- One package, `plexspaces:actor@0.1.0` (`wit/plexspaces-actor/`), with two worlds on purpose. **`actor-world`** is the deployable polyglot world: bodies are protobuf bytes in `list<u8>`, failures are `result<_, actor-error>`; adapter `simple_component_host.rs`. **`plexspaces-actor`** is the separate typed world with records and typed error codes (exports `native-actor`); adapter `component_host.rs`. Both go through the single `HostFunctions` layer, which is where tenant scoping and limits are enforced once.
- Host interfaces of `actor-world` (each maps to an SDK namespace such as `host.kv`):

| WIT interface | Calls |
|---|---|
| `host-logging` | `log`, `now-ms` |
| `host-actor` | `send`, `ask`, `self-id`, `spawn`, `stop`, `link`, `unlink`, `monitor`, `demonitor`, `send-after`, `pg-*` |
| `host-kv` | `kv-get`, `kv-put`, `kv-delete`, `kv-list`, `kv-put-with-ttl`, `kv-get-ttl`, `kv-cas`, `kv-increment`, `kv-multi-get`, `kv-multi-put`, `alarm-*` |
| `host-ts` | `ts-write`, `ts-read`, `ts-take`, `ts-read-all` |
| `host-locks` | `lock-acquire`, `lock-release`, `lock-renew` |
| `host-blob` | `blob-upload`, `blob-download`, `blob-delete`, `blob-list` |
| `host-pool` | `pool-checkout`, `pool-checkin`, `pool-get-metrics` |
| `host-shard` | shard group and collective calls, `application-*` metrics and status |
| `host-http` | `http-fetch` |
| `host-durability` | journal, side-effect and replay calls |
| `host-tasks` | `task-submit`, `task-get`, `task-cancel` |
| `channels`, `outbox`, `registry` | Standalone interfaces |

  The full list is in `wit/plexspaces-actor/*.wit`; those files are the contract.
- **State**: a component actor keeps one `Store` for its life, so guest memory persists between messages. `get_state` and `set_state` serve checkpoints, durable recovery and migration. A guest trap makes the instance unusable and the actor restarts.
- **Durable alarm vs `send-after`**: `alarm-set(timestamp_ms)` is one durable per-actor alarm (reserved reminder `__alarm__`), delivered at least once by the node `ReminderService`. `send-after` is an in-memory timer that dies with the actor.
- **Channel subscriptions** (`channel_subscriptions.rs`): `channel-subscribe` pumps topic messages into the subscriber's own mailbox. At most once; a full mailbox drops the message (counted) so one slow actor cannot block the topic; 32 subscriptions per actor; `filter` is empty, an exact type, or a `*`-terminated prefix. `channel-receive` consumes, so `channel-ack` and `channel-nack` return `not-supported`.
- **kv-multi-get and kv-multi-put** pass JSON bytes because TinyGo cannot pass `list<string>` through WIT imports.
- **Multi-actor modules**: one module can host several actor classes. The `actor_type` (or `role`) from `app-config.toml` is written into the init payload and the SDK router picks the class (`ActorRouter` in the Go and TypeScript SDKs, `select_actor_class` in Python). Prefer separate `actor_type`s over `role`.
- **Other crate files**: `runtime.rs`, `instance.rs`, `module_cache.rs`, `resource_limits.rs`, `memory.rs`, `guest_journal.rs` (durability host calls), `outbox_host.rs`, `deployment_service.rs`, `grpc_service.rs`.
- SDK locations: `sdks/python`, `sdks/typescript`, `sdks/go`, `sdks/rust/plexspaces-sdk` ([sdk.md](sdk.md)).

---

## Object registry, SWIM and thin nodes

### Object registry

`ObjectRegistry` (trait in `plexspaces-service-traits`; `crates/actor/src/object_registry/`) is the directory of actors, nodes and other objects in a tenant: `register`, `lookup_full(ctx, object_type, id)`, `discover(ctx, DiscoverOptions)`, `unregister`, `heartbeat`, alias lookup (`alias.rs`). Backing storage is in `object_registry/repository/` (table `object_registrations`). Discovery pages with a keyset cursor (`DiscoverCursor`, `page_token`) and can filter by namespaces in every backend. The actor-side use (virtual actor placement, node health) is in [actor-system.md](actor-system.md#8-virtual-actors-object-registry-node-health). The `lookup-by-alias` call follows the Orleans grain-directory pattern with alias keys `{actor_type}:{name}:{namespace}:{tenant_id}`.

Dashboard visibility: lists show only rows of namespaces in the caller's grant, point reads authorize one `(tenant, namespace)`, a node with authentication off serves everything. See [security.md](security.md).

### SWIM and node registry

`crates/services/src/node_registry/swim.rs` (and `swim/`) runs the SWIM protocol: each node probes members on its own schedule with backoff and jitter, asks other members to probe indirectly, and declares silent members dead. Details that matter:

- Identity is set by the prober: a ping reply keeps the probed address, and its node id is accepted only to replace an `_unknown_*` placeholder, never a thin id, this node's own id, or an id already known at another address.
- `SwimProtocol::subscribe_changes` returns a `watch` receiver bumped after each membership change, so nothing needs to poll.
- Thin members (`node_type = "thin"`) are skipped as indirect probe relays because they have no inbound gRPC.
- `PingResponse` carries `NodeResourceHints` (cpu percent, available memory, cores), filled by `NodeServiceImpl::ping()`; thin nodes can send their own in `NodeRegistration.resource_hints`.

### Thin nodes over WebSocket

Browsers and edge devices connect outbound over WebSocket and join as `NodeRoleThin`. Protocol: [websocket.md](websocket.md). Registration and caps: [security.md](security.md#thin-node-registration).

- `ActorTransportClient` and `NodeTransportClient` (`crates/service-traits/src/transport_client.rs`) hide whether a node is reached by gRPC or WebSocket. `WsActorTransportClient` (`crates/node/src/ws_transport_client.rs`) looks up `WsRegistry::get_route(node_id)` first.
- `WsRegistry` (`crates/node/src/ws_registry.rs`) holds one `WsSession` per node id (session id, user, tenant, sender, heartbeat). The server assigns the id `thin:{tenant}:{client id}`. `register_or_replace` returns `Registered`, `IdHeld` (WsError 9) or `DoesNotFitCaps` (WsError 8). A session being closed stays in the map but `get_route` skips it.
- `ws_routes.rs` (`crates/node/src/http_routes/`): JWT and `Origin` checked at upgrade; first frame must be `NodeRegister` within 10 s; the session is registered before the ack is sent; a session ends at the token's `exp`.
- `WsPendingAsks` stores the reply channel before the frame is sent (so a fast reply cannot be missed), resolves on `AskReplyResponse`, and cancels only that node's asks on disconnect.
- Thin worker (a full `Node` as the thin side): `ws_gateway.rs` dials the leader and keeps the session (token re-read per dial, redial ahead of `exp`, capped jittered backoff); `ws_peer.rs` (`ActorFrameHandler`) runs the leader's tells and asks, the same code the leader uses for its thin clients; the session loop, ask correlation and request inbox are the crate `plexspaces-ws-session`. `runtime.services` (`node/services_profile.rs`) selects what starts; `thin_worker` starts no listener or SWIM. A tell sent while the session is down is stored in the outbox and released in order on reconnect (`OutboxService::expedite_all`; [message-routing](message-routing.md)). Setup: [websocket](websocket.md#a-node-behind-a-firewall-the-gateway).
- Thin-id helpers live in `plexspaces_common::node_address` because services, node and application all need them.
- TypeScript client: `sdks/typescript/src/ws_thin_client.ts`.

---

## Application lifecycle and node shutdown

An **application** is a named bundle of actors under a supervision tree, from a release YAML or a WASM deployment. Crate `crates/application`; node side in `crates/node/src/node/`.

```mermaid
stateDiagram-v2
    [*] --> Created
    Created --> Starting: start
    Starting --> Running: ok
    Starting --> Failed: error or timeout, cleanup stop
    Running --> Stopping: stop or undeploy
    Stopping --> Stopped
    Stopped --> Starting: start
    Failed --> Starting: restart, only after a clean stop
```

| Type | File |
|---|---|
| `Application` trait, `ApplicationSettings` (dependencies, `start_timeout`, `shutdown_timeout`, `restart_policy`) | `application_trait.rs` |
| `SpecApplication` (native, from spec) and `WasmApplication` | `application_impl.rs`, `wasm_application.rs` |
| `ApplicationManagerImpl` | `application_manager/` (`lifecycle.rs`, `dependencies.rs`, `dependency_graph.rs`, `start_batch.rs`, `start_report.rs`, `registration.rs`) |
| `TreeAssembly` | `tree_assembly.rs`: builds the root and nested supervisors for both kinds |

Rules:
- **Identity and tenant.** An application is its `application_id`; the manager's key is `(tenant, application_id)`. `register(ctx, app)` binds it to the caller's tenant. A spec child whose class nobody registered fails the start and names the class (one `BehaviorRegistry` per `ServiceLocator`).
- **Tree.** A spec application runs under a real `Supervisor` with the spec's strategy and restart limits (see [actor-system.md](actor-system.md#6-supervision-crashes-restarts-links-monitors)). Declared facets that cannot be created fail the start; the whole tree shape is checked before anything starts. A child lost for good fails the application.
- **Dependencies.** `ApplicationSpec.dependencies` names applications of the same tenant that must run first. `start` and `start_many` walk them depth first (dependencies first, ties in declaration order); `stop` cascades to dependents first. Cycles and missing dependencies are `INVALID_ARGUMENT`. Batches are split into dependency groups and rolled back per group (30 s per application, 60 s in all, last started first). Independent applications start one after another so rollback order is deterministic. `start_many` returns a `StartReport` with one outcome per application (`Started`, `SkippedRunning`, `Failed`, `RolledBack`, `RollbackFailed`, `NotAttempted`).
- **Start timeout.** `ApplicationSpec.start_timeout` (`start_timeout_seconds`); 0 or unset means `DEFAULT_START_TIMEOUT` (60 s); above `MAX_START_TIMEOUT` (3600 s) or negative is a `ConfigError`. A failed or timed-out start is followed by a bounded `stop()` so nothing leaks, and the app ends `Failed` with a `FailureCause`.
- **Batches are owned by the manager** (spawned task), so a dropped caller cannot leave a half-applied batch.
- **Unregister** is refused while the application is Running, Starting or Stopping, and cleans up before removing the table entry.
- **WASM apps directory.** `deploy_all_from_directory` first registers every app found, then starts them in dependency order. One bad app never fails the directory; outcomes are reported (`LoaderReport`) and counted (`plexspaces_node_wasm_apps_loader_apps_total`).

### Node shutdown

`Node::shutdown` runs once, in a task the node owns, under one `ShutdownBudget` (`crates/node/src/node/shutdown_budget.rs`) fixed at start. Release YAML `shutdown:` keys:

| Key | Default | Meaning |
|---|---|---|
| `global_timeout_seconds` | 30 | Hard bound for the whole sequence |
| `grace_period_seconds` | 25 | Budget for stopping applications |
| `grpc_drain_timeout_seconds` | 10 | Cap for waiting on in-flight requests |
| per application `shutdown_timeout_seconds` | unset | That application's own limit |

A missing key or `0` means the default. Grace or drain above global, or any value above 3600, is rejected at load. The last 2 s of the global bound are reserved for teardown (`TEARDOWN_RESERVE`).

```mermaid
flowchart LR
    S0["0 prepare: refuse new apps, close workflow runner"] --> S1["1 quiesce: NOT_SERVING, stop listener, reminders, scheduler"]
    S1 --> S2["2 drain: wait for in-flight requests"]
    S2 --> S3["3 applications: release workflows, stop apps in reverse, pools"]
    S3 --> S4["4 teardown: unregister node, close channels"]
```

- Stopping an application stops its supervision tree; every actor closes its mailbox and handles what is queued first. Each application gets the smaller of its own limit and what is left of the grace period; one that overruns is abandoned and marked `Failed`, and the next still stops.
- A request is in flight while its handler runs (`InFlightRequests`, one atomic counter fed by one layer); streams and WebSocket sessions never hold the drain.
- `SystemService.Shutdown` starts the full sequence in the background and answers "accepted" (through the `NodeShutdown` trait in `plexspaces-service-traits`, so `services` does not depend on `node`). `BeginShutdown` only drains.
- `Node::wait_ready()` is a signal the node sets itself (`Starting`, `Ready`, `Ended(reason)`; `crates/node/src/node/readiness.rs`). A shutdown requested during startup cancels the startup.
- The HTTP accept loop (`crates/node/src/http_serve.rs`, hyper-util, not `axum::serve`) bounds the request head to 10 s, keeps HTTP/2 alive with PING (`runtime.grpc.keepalive_interval_seconds`, default 30), limits idle request bodies to 30 s on REST and blob routes, caps connections per listener (`runtime.grpc.max_connections`, default 10000), and does the rustls handshake when inbound TLS is on. Details: [security.md](security.md).

Known limits:
- A registry row for a canonical actor id in an extra allowed namespace is stamped in the caller's own namespace.
- Shard groups and `node.actor_quota` are per node; there is no cluster-wide total.
- `register` writes the registry entry before the final duplicate check, so two racing registrations of one name both write the (identical) entry before one is refused.

---

## Paging

Every storage list is keyset-paged because offset paging skips or repeats rows that change. The contract lives once in `plexspaces_common::paging` ([crate README](../crates/common/README.md)).

- Request `page_size` and `page_token`; response `next_page_token`. Empty token means the first page. Only an absent `next_page_token` means the end; a short page does not.
- `DEFAULT_PAGE_SIZE` = 100, `MAX_PAGE_SIZE` = 1000. Unset or 0 means 100, above 1000 is capped, negative is `INVALID_ARGUMENT` (HTTP 400). Services apply the rule through `clamp_page_size`, `page_window` and `requested_page_size`; a storage layer rejects 0 or above-max with `validate_storage_limit` rather than correcting it.
- A storage reads `limit + 1` rows; `Page::from_overfetch` sets `next` from the last kept row.
- Tokens are `v1.` plus hex of the key, scoped, unsigned ([security.md](security.md#page-tokens)). The object registry (`DiscoverCursor`) and the workflow storage lists use them.
- `PageRequest`/`PageResponse` listings report `total_size` only when `total_size_known` is true; look-ahead listings (object registry, blob store, event history) report `total_size_known = false`.
- `NodeRegistry::list_nodes` pages; callers that need every node use `plexspaces_actor::list_all_nodes`, which fails if the token does not advance or after 1000 pages.

---

## Observability and performance internals

**Metrics.** Prometheus text from the node; names, labels and the scope vocabulary are in [metrics.md](metrics.md). Actor hot-path counters are cached per `message_type` in `ActorHotMetrics`, so steady state avoids a string-hash lookup. Metric definitions are registered in `unified_metric_definitions()`.

**Tracing.** Per-actor tracing is off by default. `TracingGate` (`crates/actor/src/tracing_gate.rs`) decides at spawn time, with precedence actor id over actor type over the global switch; `TracingControlService` (gRPC `EnableTracing`, `DisableTracing`, `GetTracingStatus`) changes it. The choice is made when the actor starts, so a running actor must restart to change it.

**Health.** `crates/actor/src/health/` and `crates/node/src/health/`: node and dependency health, a `PlexSpacesHealthReporter` with NOT_SERVING on shutdown, and `external_dependency_checkers.rs`.

**Performance choices** (all in `crates/actor` and `crates/channel`):
- Mailbox split into sender and receiver, so the actor task needs no lock to dequeue; the control lane is a boxed unbounded channel so an idle actor stays small.
- The actor loop is one `select!` with `biased` ordering (shutdown, control, data) and yields after `YIELD_EVERY` = 32 messages (`crates/actor/src/actor_instance/message_loop.rs`) so a busy actor does not hog a worker thread.
- Callers encode WebSocket frames before enqueueing, so encoding is parallel and the writer task only forwards bytes.
- Cold paths (facet reply, rejection, barrier ack, ping reply) are boxed so rarely used branches do not enlarge every live actor's future; `ActorContext.config` is `Option<Arc<ActorConfig>>` so cloning is a refcount bump.
- Redis and SQL operation stats use atomics, not a mutex.
- Measure per-actor memory and throughput with the load tests in `load-test/README.md` (`actor_bench`, `--assert-bytes-per-actor`).

---

## Not implemented

- **Actor mobility.** `BuiltInFacetType::MOBILITY` returns `FacetError::NotImplemented`. `ActorState::Migrating` exists, but no code sets it, there is no migrate RPC and no state transfer. Do not rely on moving a live actor between nodes; for location flexibility use virtual actors ([actor-system.md](actor-system.md#8-virtual-actors-object-registry-node-health)). Build is a tracker TODO (`PROJECT_TRACKER.md`, NW-30b); the design is below.
- **Workflow compensation (`on_error`).**
- **Firecracker** is partial: VM lifecycle and the `plexspaces vm` CLI only ([cli.md](cli.md)).
- **Guest receipt-based channel ack/nack** (at-least-once for guests on durable channels).

See also: [architecture.md](architecture.md), [getting-started.md](getting-started.md), [use-cases.md](use-cases.md), [installation.md](installation.md).

---

## Mobility design (not built)

**Proposal only.** None of the RPCs, messages or error codes below exist in the protos or code yet.

Goal: move one actor, with its state and facets, from node A to node B inside one tenant and namespace, without losing an acknowledged message and without two live copies. Kept here because the tracker TODO refers to it.

1. **Contract.** New `ActorService.MigrateActor(actor_id, target_node, reason)` (admin or the owning tenant) with a typed error enum (`NOT_MIGRATABLE`, `TARGET_UNAVAILABLE`, `ALREADY_MIGRATING`, `STATE_TRANSFER_FAILED`). The `mobility` facet config is policy only (for example `allow`, a state size cap). A dedicated node-only RPC (`AcceptMigratedActor`) lets the target accept the actor, because the actor id embeds its node and `SpawnActor` refuses foreign nodes. The id stays; the registry row names the current node.
2. **Single owner.** The activation guard `try_acquire_activation` is an in-process guard today, so it is not enough across nodes; the registry needs a compare-and-set move (`move_actor(ctx, object_id, expected_node_id, new_registration)` returning `Moved` or `StaleOwner`) because `register` is an upsert. The source moves to `Migrating`, stops dequeuing and drains the one in-flight message.
3. **State.** Only actors with the durability facet are migratable: one fresh checkpoint plus each facet's `get_state` and `set_state`. A quiesced actor has an empty journal tail. An actor without a state loader is `NOT_MIGRATABLE`.
4. **Handover.** The target spawns the actor with the transferred state and registers it with the compare-and-set; the source then forwards queued messages and deletes itself.
5. **Placement.** The caller names the target, or the scheduler's `select_node` picks one.
6. **Failure.** Before the registry switch, roll back: the source resumes and the target copy is deleted. After the switch the target is authoritative and the source only forwards and deletes.
7. **Open points.** In-flight asks (redirect, or a retryable error carrying the new location; default is the error); WASM state-only transfer; today `stop()` drains the whole backlog and cannot resume, and no production `StateLoader` is installed, so a handoff needs a loop quiesce, commit and abort step.
