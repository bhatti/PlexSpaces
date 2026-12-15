# PlexSpaces Channel

**Purpose**: one `Channel` trait over in-process, durable and distributed transports, with tenant
and namespace isolation built into channel creation.

See [Architecture](../../docs/architecture.md), [Detailed Design](../../docs/detailed-design.md)
and [Durability](../../docs/durability.md) for how channels fit into mailboxes, outboxes and the
scheduler.

## Creating a channel

Channels belong to a tenant and namespace taken from the caller's `RequestContext`:

```rust
use plexspaces_channel::{create_channel, Channel};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::channel::v1::{ChannelConfig, ChannelProvider};

let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
let channel = create_channel(&ctx, ChannelConfig {
    name: "work-queue".into(),
    provider: ChannelProvider::ChannelProviderInMemory as i32,
    capacity: 100,
    ..Default::default()
}).await?;
```

`create_channel` validates the configuration against the provider's capabilities and returns
`InvalidConfiguration` for what the provider cannot honour (for example `dlq_enabled` on a
provider without dead-lettering, or exactly-once delivery, which no backend implements).
Backends can also be constructed directly with a `ChannelScope` (`InMemoryChannel::new(&scope, config)`,
`SqlChannel::open_sqlite`, `RedisChannel::new`, ...).

## Tenant isolation

A scope with an empty tenant is refused: `ChannelScope::from_context` returns
`InvalidConfiguration`, and every backend constructor calls `ChannelScope::validate`, so no channel
can live in the shared "no tenant" key space.

`ChannelScope` (tenant + namespace) derives every backend name; each derivation percent-encodes the
three segments so distinct `(tenant, namespace, name)` triples never produce the same name:

| Backend | Derived name |
|---------|--------------|
| Redis | keys `{channel:{tenant}:{namespace}:{name}}:ready` etc., one cluster hash tag (`ChannelScope::key`) |
| Kafka | topic `{tenant}.{namespace}.{name}` using only `[A-Za-z0-9_.-]` (`restricted_name`) |
| NATS | subject `{tenant}.{namespace}.{name}`, one token per segment (`subject`) |
| SQS | queue `{prefix}{tenant}-{namespace}-{name}`, at most 80 characters (`queue_name`; special bytes count three each, a longer derived name is rejected with `InvalidConfiguration`, never truncated) |
| UDP | scope key in every datagram; other scopes' datagrams are dropped |
| SQL | rows keyed by `(tenant_id, namespace, channel_name, id)`; every statement is scoped by the first three |
| In-memory | instances are private to their creator and carry their scope (metrics labels) |

## ChannelService scoping and lifecycle

The `ChannelService` trait used by actors and WASM takes the caller's `RequestContext` as the
first parameter of every method. `ChannelServiceImpl` (feature `channel-service`) is the one
node-wide implementation: it derives the `ChannelScope` (tenant + namespace) from the context
and addresses the channel `(scope, name)`, so tenant A and tenant B can use the same channel
name without ever reading or writing each other's messages (in-memory and SQL alike). The
factory that builds a channel receives the scope. WASM host functions use the tenant and
namespace injected at deploy time, never values supplied by the guest.

Lifecycle of the per-node registry:

* Channels are created lazily on first use of `(scope, name)`.
* Default channels are bounded in-memory queues: `DEFAULT_CHANNEL_CAPACITY` (10 000) unsettled
  messages each. A sender at capacity waits for a receiver for up to `DEFAULT_SEND_TIMEOUT`
  (5 s), then fails with `ChannelError::Timeout`; override both with `with_channel_limits`.
* Topic subscribers have a fixed-size buffer; a subscriber that falls behind is disconnected
  (its stream ends) rather than buffering without bound, and publishers never block.
* The registry is bounded twice, because a guest chooses its channel names: a
  `(tenant, namespace)` scope holds at most `DEFAULT_MAX_CHANNELS_PER_SCOPE` (1 000,
  `with_scope_quota`) channels and the node at most `DEFAULT_MAX_CHANNELS` (10 000,
  `with_max_channels`). At a bound, one idle channel (no caller or subscription holds it, no
  messages queued) is closed and evicted to make room, the requesting scope's own first; a
  scope at its own quota only ever recycles its own channels, so one tenant cannot push out
  or starve another. If nothing is idle, creation fails with `ChannelError::ChannelFull`.
  Eviction is a bounded in-memory scan (the scope's channels; the whole registry only when it
  is full and the scope has nothing idle) that runs under a synchronous lock and never calls a
  backend; closing the evicted channels happens after the lock is released.
* Messages larger than `DEFAULT_MAX_MESSAGE_BYTES` (1 MiB encoded, `with_max_message_bytes`)
  are rejected with `ChannelServiceError::MessageTooLarge`.
* A request without a tenant id is rejected (`ChannelError::InvalidConfiguration`).
* Worst-case memory of in-memory queues is `channels x capacity x max message bytes` (per
  scope: `scope quota x capacity x max message bytes`). The defaults (1 000 x 10 000 x 1 MiB
  per scope) are a safety net against unbounded growth, not a sizing recommendation: a node
  hosting untrusted guests should lower capacity, scope quota and message size so the product
  fits its memory budget.
* `receive_from_queue` with `Some(Duration::ZERO)` polls (`try_receive`) and returns
  `Ok(None)` at once on an empty queue; `Some(d)` waits at most `d`; `None` waits until a
  message arrives or the service shuts down. The received message is consumed (the trait has
  no acknowledgement), so delivery through `ChannelService` is at-most-once on every backend.
* `ChannelService::shutdown` (called by the node on shutdown) closes every channel, wakes
  blocked receivers and closes the service for good: later calls fail with
  `ChannelError::ChannelClosed` instead of reopening channels.
* Node components with a scope of their own (the scheduler's task router) use
  `ChannelServiceImpl::channel_in_scope`; the node keeps that registry separate from the
  locator's tenant-scoped service and shuts both down.

## Queue contract

Every provider with acknowledgement implements the same claim/ack/nack protocol (SQS and RabbitMQ
style); it is documented once on the `Channel` trait and in `channel.proto` (`DeliveryGuarantee`):

| Step | Effect |
|------|--------|
| `receive` / `try_receive` | **Claims** each returned message for the visibility timeout (`ChannelConfig.visibility_timeout`; unset = 30 s; 1 s to 12 h, else `InvalidConfiguration`). A claimed message is invisible to every other consumer, so any number of competing consumers may read one channel. |
| `ack` | Deletes the message. |
| `nack(requeue = true)` | Visible again immediately (after `delay` where supported) with `delivery_count + 1`, back in its original queue position. |
| `nack(requeue = false)` | Dead-letters the message when `dlq_enabled`, otherwise drops it (a counted `dropped` outcome). |
| retry budget | A nack or claim expiry of a message already delivered `retry_policy.max_attempts` times (default 3) dead-letters or drops it instead of redelivering. |
| claim neither acked nor nacked | Visible again when the visibility timeout expires, with `delivery_count + 1`. |
| `ack` / `nack` without a live claim | `MessageNotFound`: unknown id, already settled, or claim expired. An expired claim cannot be settled even when nobody re-claimed it, so the result never depends on timing luck. |

`delivery_count` of a received message counts earlier deliveries that were nacked or expired (0 on
the first). Ordering is best-effort FIFO.

### At-least-once: consumers must be idempotent

A consumer that finishes its work but crashes (or runs longer than the visibility timeout) before
`ack` sees the message again. A late `ack`/`nack` from a consumer whose claim was already re-claimed
acts on the new claim (the trait takes only the message id, not a receipt), so nothing is lost but
work may repeat: key side effects on the message id or `idempotency_key`, and size the visibility
timeout above the slowest handler.

### In-memory channels

An in-memory channel claims only when its config sets `delivery = AT_LEAST_ONCE`. With the default
(at-most-once) `receive` consumes the message and `ack`/`nack` are no-ops, as before. A claiming
in-memory channel bounds *unsettled* messages (waiting plus claimed) with `capacity`, keeps dead
letters in memory (latest 1000, `InMemoryChannel::dead_letters`) and lets tests inject a `Clock`
(`InMemoryChannel::with_clock`). `Clock`, `SystemClock` and `ManualClock` are defined in `plexspaces-common` (`plexspaces_common::clock`) and re-exported here.

### Per provider

| Provider | Claim | Expiry / redelivery | Competing consumers | Dead letters |
|----------|-------|---------------------|---------------------|--------------|
| In-memory | claim table under one short mutex | lazy release by the injected `Clock`; blocked receivers wake at the earliest expiry | yes (same instance) | in-process list |
| SQLite / PostgreSQL | one atomic `WITH picked AS MATERIALIZED (... LIMIT n [FOR UPDATE SKIP LOCKED]) UPDATE ... SET visible_at, claim_token ... RETURNING` | the claim only picks unclaimed rows; expired claims are released (`delivery_count + 1`) or dead-lettered by a sweep that runs at most once per interval (a tenth of the visibility timeout, 100 ms to 5 s) per handle, so an expired claim becomes visible at most one interval late; `now` is bound from the injected `Clock` | yes (any process) | `dead_lettered` rows of `channel_messages` (the `<name>:dlq` is nominal; only the count is readable through the Channel API) |
| Redis | Lua script moves ids from `ready` to the `claims` sorted set (score = lease expiry) | the same script releases expired leases; `receive` blocks on a wake list (a bounded set of at most 8 reused blocking connections per handle), not by polling; `close` interrupts it | yes (any node) | `dead` list under the channel's own hash tag (latest 1000; count via stats, contents via `LRANGE`); `dead_letter_queue` only enables it |
| SQS | native `ReceiveMessage` with `VisibilityTimeout` | native; redrive policy as safety net | yes (native) | DLQ queue |
| Kafka | record handed out, `(partition, offset, delivery_count)` tracked per id (at most 10 000 unsettled; only the contiguous settled prefix per partition is committed, `nack` re-reads the body from the broker) | none: unacked records return when the channel is reopened (committed offset) | no: one consumer per topic | dead-letter topic |
| NATS, UDP, process group | not supported (`NotSupported`) | - | - | - |

The process group backend (feature `process-group-backend`) creates its group on open and treats a group that already exists as success. It decides this from the typed error of the service: `create_group` must return `plexspaces_service_traits::ProcessGroupError` in its boxed error, and only the code `ProcessGroupErrorGroupAlreadyExists` is idempotent; the message text is never read (see [Error codes](../../docs/detailed-design.md#error-codes)).

Kafka assigns all partitions of its topic to the channel's consumer and `ack` commits the offset
synchronously, so scale out with partitions and a topic per consumer, never with several handles on
one topic. All time-dependent logic takes `now` from the channel's `Clock` (`SystemClock` by
default); the clocks of all consumers of one channel must agree to within a small fraction of the
visibility timeout, as for any lease.

## Capabilities

`capabilities(provider)` states what a provider supports; backends return
`ChannelError::NotSupported` rather than ignoring a call, and `create_channel` rejects
configurations the provider cannot honour.

| Provider | Queue (retains) | Ack | Competing consumers | Claim expiry | Redelivery | Dead-letter | Delayed redelivery | Pub/sub | Durable |
|----------|---|---|---|---|---|---|---|---|---|
| In-memory (at-least-once config) | yes | yes | yes | yes | yes | yes | yes | yes | no |
| SQLite / PostgreSQL | yes | yes | yes | yes | yes | yes | yes | no (`subscribe` unsupported; `publish` enqueues) | yes |
| Redis | yes | yes | yes | yes | yes | yes | no | yes (`PUBLISH`/`SUBSCRIBE` fan-out, not stored) | yes |
| Kafka | yes | yes | no | no (redelivered on restart) | yes | yes | no | yes | yes |
| SQS | yes | yes | yes | yes | yes | yes | yes | no | yes |
| NATS (core) | no | no | no | no | no | no | no | yes | no |
| UDP multicast | no | no | no | no | no | no | no | yes | no |
| Process group | no | no | no | no | no | no | no | yes | no |

`Channel::expedite` (make deferred, unclaimed messages deliverable now) is supported by the in-memory
and SQL channels and answers `NotSupported` elsewhere; claimed messages are never touched. The SQL
repository also offers `get_or_create_with_claim` (a channel with its own claim lease, delivery budget and dead-letter choice, `ClaimOptions`) and
`pending_channels` (the cross-tenant sweep of channels that hold due work, addresses only).

"Queue" means a message sent before any consumer exists is kept for the first consumer; the
others are live fan-out where only subscribers present at send time see a message. NATS JetStream
is not implemented (`jetstream_enabled` is rejected). Exactly-once delivery is not implemented by
any backend.

## SQL channel (SQLite and PostgreSQL)

One implementation (`sql.rs`; statement binding in `sql_exec.rs`; the pool and per-database
fragments are `plexspaces_db::SqlPool`) serves both databases; statements are written once with `?`
placeholders and the schema is the unified migration's `channel_messages` table (`008_channel_messages`;
custom table names are rejected), keyed by `(tenant_id, namespace, channel_name,
id)`. Message ids must be unique within a channel. `receive` returns immediately (empty when nothing
is visible); callers poll. `SqlChannelRepository` caches channels per `(tenant, namespace, name)`
on the node's shared pool (`create_channel_repository_from_shared_db`); the channels it creates
have dead-lettering enabled (`<name>:dlq`), so a persistent actor mailbox keeps a poison message
after its retry budget instead of dropping it.  Ack deletes the row. The repository never hands out a
closed channel (a mailbox shutting down closes the shared handle; the next lookup builds a fresh one over
the same rows) and bounds its cache: past 10 000 entries it evicts closed and idle handles (only the
cache holds them), so it holds at most the channels in use plus that cap.

## Closing

`close` rejects new messages and wakes everything blocked on the channel. Receivers drain what is
waiting, then fail with `ChannelError::ChannelClosed` instead of waiting for a message that can no
longer arrive (in-memory, Redis, SQS and Kafka; SQL `receive` never blocks). Blocked in-memory
senders fail at once. `ack`/`nack` of claims already held keep working.

## Observability

Every backend reports through `ChannelTelemetry`:

- `plexspaces_channel_backend_operations_total{tenant_id, namespace, backend, operation, outcome}`
  with closed label sets; channel names, message ids and error strings are never labels. Besides
  send/receive/ack/nack it counts `receive`/`redelivered` (claimed messages delivered before) and
  `expire`/`requeued|dead_lettered|dropped` (claims whose visibility timeout ran out); see
  [metrics](../../docs/metrics.md).
- `Channel::get_stats()` returns sent/received/pending/failed counts and the mean send latency of
  the channel instance.

## Testing

Unit tests need no services: `cargo test -p plexspaces-channel --all-features` (the `mailbox`
and `outbox` suites are described in their sections below).

`src/conformance.rs` is one backend-agnostic suite (send/receive, ordering, claim exclusivity,
concurrent competing consumers, ack, nack and redelivery with `delivery_count + 1`, visibility
timeout expiry, late ack/nack of an expired claim, delay, dead-lettering after nack and after
expired claims, retry budget, durability across reopen, scope isolation, close, stats, pub/sub,
idempotent overwrite). Cases are chosen from `capabilities()`. Visibility timeouts are driven by
the fixture's `ManualClock` (`Fixture::advance`), never by sleeping; SQS, whose timer is
server-side, uses a one-second timeout and blocks on `receive` until redelivery. Each backend
implements its `Fixture` and runs it; the in-memory, SQLite and process-group runs are part of the
normal test run. The runs that need
a server are `#[ignore]`; start the services of `docker-compose.yml` and run them with
`cargo test -p plexspaces-channel --all-features -- --ignored`:

| Backend | Variable (default) |
|---------|--------------------|
| Redis | `PLEXSPACES_TEST_REDIS_URL` (`redis://127.0.0.1:56381`) |
| PostgreSQL | `PLEXSPACES_TEST_POSTGRES_URL` (required; also `cargo test -p plexspaces-db -- --ignored` applies every migration to an empty database) |
| NATS | `PLEXSPACES_TEST_NATS_URL` (`nats://127.0.0.1:54223`) |
| Kafka | `PLEXSPACES_TEST_KAFKA_BROKERS` (`127.0.0.1:59092`) |
| SQS | LocalStack, see `sqs_backend.rs` |

The UDP conformance run is ignored because it needs loopback multicast.

## Features

`redis-backend`, `kafka-backend`, `nats-backend`, `sqlite-backend`, `postgres-backend` (both SQL
features enable the same implementation), `udp-backend`, `sqs-backend`, `process-group-backend`,
`channel-service` (`ChannelServiceImpl`), `mailbox` (actor mailboxes, `plexspaces_channel::mailbox`),
`mailbox-sqlite` (`mailbox` plus `SqliteIdempotencyStore` and the durable-mailbox tests),
`outbox` (relays and AIMD limiter, `plexspaces_channel::outbox`).

Each of `mailbox` and `outbox` compiles on its own. The crate has one integration-test binary
(`tests/main.rs`); it needs `mailbox`.

## Mailbox (feature `mailbox`)

**Purpose**: the message queue every actor owns. Bounded, ordered data delivery with configurable
backpressure, a never-back-pressured control lane, optional at-least-once durability, and
duplicate suppression through an idempotency store.


### Overview

`Mailbox::new(...)` returns a pair:

| Half | Type | Owner | Role |
|------|------|-------|------|
| sender | `Mailbox` | shared via `Arc` | `enqueue`/`send`, ack/nack, stats, graceful shutdown |
| consumer | `MailboxReceiver` | exactly one actor task (`!Clone`, `!Sync`) | `dequeue`, `dequeue_with_timeout` |

Two lanes feed the receiver:

| Lane | Carries | Backpressure |
|------|---------|--------------|
| ctrl | messages whose `message_type` starts with `__` (`__DOWN__`, `__EXIT__`, `__PING__`, ...) | none; read first |
| data | everything else | per `BackpressureStrategy` |

When the actor's receiver is dropped, an in-memory mailbox discards what is queued and accepts
(and discards) further messages, so senders to a dead actor never see a spurious `Full`. Durable
mailboxes keep persisting for the actor's next incarnation.

The ctrl lane is deliberately unbounded: it carries lifecycle signals whose volume is bounded by
the actor graph (one per link, monitor, or probe), and dropping or blocking an EXIT/DOWN breaks
supervision.

### Delivery guarantees

| Mailbox | Guarantee | A crash between enqueue and processing |
|---------|-----------|-----------------------------------------|
| In-memory (default) | at most once | loses the queued messages |
| Durable (persistent channel) | **at least once** | the message is redelivered after the channel's visibility timeout |

Handlers of durable actors must therefore be **idempotent**. The mailbox helps in two ways: a
message carrying an `idempotency_key` is processed once per key while the key is remembered (see
below), and a redelivered message whose key already completed is acknowledged and skipped without
running the handler. The node registers one idempotency store at startup (`create_idempotency_store`: in-memory by default, 10,000 keys per tenant and namespace, 300 s; `IdempotencyConfig` selects SQLite with a `connection_string`; PostgreSQL has no store yet) and the actor factory passes it to every mailbox; a message without a key never reaches it.

How a durable message travels (`mailbox/durable.rs`):

1. `enqueue` stages it in the bounded queue; a **writer** persists it with `Channel::send`.
2. A **pump** claims it with `Channel::try_receive` (invisible to others for the visibility
   timeout) and hands it to the actor. The pump never acknowledges.
3. The actor loop calls `ack_message` after the handler **succeeded** (the channel deletes the
   message) or `nack_message` after it **failed**. Only messages the pump claimed are settled in
   the channel: a control message (`__EXIT__`, `__DOWN__`, ...) never went through it, so its ack
   or nack touches only the mailbox's counters, and settling a message twice is a no-op. A nack returns the message to the channel with
   its delivery count incremented, until the channel's retry policy is exhausted and it is
   dead-lettered (a mailbox-created channel enables `<name>:dlq` where the provider supports it).
4. A message that is neither acked nor nacked (node crash, actor aborted mid-handler) becomes
   visible again when its claim expires and is delivered again, with `delivery_count > 0`.

The pump claims only what the actor-side lane can hold (16 messages), so the visibility timeout
(`ChannelConfig.visibility_timeout`, default 30 s) should exceed the time to process that many
messages; if a handler outlives it anyway, the pump drops the duplicate copy the backend hands out
while the first is still held.

### Persistence rules

A mailbox is **durable** when it is given something to persist into: an injected channel (the
actor factory injects the `ChannelRepository` channel when `ActorConfig.enable_persistence` is
set) or a `channel_provider` other than in-memory. The backend must advertise
`ChannelCapabilities { durable, explicit_ack, redelivery }`. Requesting durability from a backend
that cannot provide it is a **configuration error** (`MailboxError::PersistenceUnavailable`,
proto `MAILBOX_ERROR_PERSISTENCE_UNAVAILABLE`) at mailbox creation; there is no silent downgrade.

| `channel_provider` | injected channel | outcome |
|--------------------|------------------|---------|
| unspecified / in-memory | none | plain in-memory mailbox; no channel is created or used |
| unspecified / in-memory | durable channel | durable mailbox on the injected channel |
| unspecified / in-memory | in-memory or best-effort channel | `PersistenceUnavailable` |
| SQLite, Postgres, Redis, Kafka, SQS | none | durable mailbox on a channel created from the config |
| durable provider | durable channel | durable on the injected channel (it wins over the provider) |
| durable provider | non-durable channel | `PersistenceUnavailable` |
| UDP, NATS, process group, custom | any | `PersistenceUnavailable` |

An in-memory mailbox never touches a channel. `enable_persistence` with no `ChannelRepository`
registered is an error from the actor factory, not a fallback. The actor factory scopes the
durable channel and the mailbox with the same tenant and namespace (the caller's tenant; a spec
naming another tenant is refused).

**Channel ownership.** A channel the mailbox creates from its config is *owned*: `graceful_shutdown`
closes it. A channel handed in (the repository's cached per-actor channel) is *lent* and stays open,
because the actor's next incarnation receives that same channel. Closing it would make every message
the new incarnation is sent fail to persist.

### Idempotency lifecycle

A data message with an `idempotency_key` (and not the `Overwrite` policy, whose key names the slot
it replaces) is tracked through the actor's opt-in `IdempotencyStore` (`ActorConfig.mailbox.idempotency`; none by default), scoped by tenant and namespace **and by
mailbox**: the store key is `idempotency_store_key(mailbox_id, key)` (`<len>:<mailbox_id>:<key>`), so
one client key sent to actor A and then to actor B is two independent entries and B's message is
delivered. The same actor id after a restart shares its predecessor's keys.

```text
enqueue:  claim(key) ---- NewClaim ----> queue the message
                    \--- InFlight / Completed --> skip (counted as `duplicate`)
queue refuses / discards / evicts the message  -->  abort_record(key)   (client retry is accepted)
actor finished the message                     -->  ack_message: complete_record(key), then channel.ack
actor failed, in-memory mailbox                -->  nack_message: abort_record(key)
actor failed, durable mailbox                  -->  key stays claimed; the channel redelivers or dead-letters
durable redelivery after a crash               -->  peek(key) Completed: ack + skip; otherwise run the handler
```

- One atomic `claim` per keyed message on the enqueue path; the completion happens later, off the
  enqueue path, from `ack_message`. In SQLite this is a single `INSERT ... ON CONFLICT DO UPDATE`.
- Claiming a full mailbox needs no pre-check: the rejected message releases its key.
- The redelivery check is `IdempotencyStore::peek`, a read-only lookup. It never records the key, so a
  redelivered message that is then delivered leaves nothing behind that a client retry could mistake
  for a duplicate.
- A store outage degrades to untracked delivery (at-least-once), never to dropped traffic.
- Entries expire `ttl` after their last write and the stores bound their growth: the in-memory
  store keeps at most `capacity_per_bucket` entries per (tenant, namespace) and evicts the oldest;
  the SQLite store deletes a bounded batch of expired rows every 1024 claims. Choose `ttl` longer
  than the longest queue wait plus processing time of a keyed message.
- A message dead-lettered by the channel keeps its key claimed until the TTL expires.

### Last-write-wins

A message with the `Overwrite` conflict policy replaces the queued message that has the same
`idempotency_key` (or is discarded when the queued one has a higher `sequence_number` header). The
queue keeps a key -> slot index, so replacement is O(log n) however deep the queue is. Only
`Overwrite` messages are indexed; other keyed messages are never replaced.

### Module map

| Module | Responsibility |
|--------|----------------|
| `sender` | `Mailbox`, the sender half: enqueue pipeline, ack/nack, shutdown |
| `receiver` | Consumer half: ctrl-first dequeue, cancel-safe |
| `queue` | `MessageQueue`: bounded ordered queue; capacity, backpressure and last-write-wins decided in one critical section |
| `ordering` | FIFO / LIFO / random / priority storage and the `MessagePriority` <-> integer scale |
| `backpressure` | Pure full-queue policy decision |
| `config` | `mailbox_config_default()` and the validated runtime settings (env overrides) |
| `persistence` | What backs a mailbox; the persistence rule and outcome table |
| `durable` | Writer and pump tasks: at-least-once delivery for persistent channel backends |
| `dedup`, `tracked` | Idempotency claim / peek / complete / abort around the node store, keyed per mailbox; which messages are tracked |
| `metrics`, `stats` | Bounded-label Prometheus counters; `MailboxObservabilityStats` |
| `message` | `new_message`, EXIT and TTL helpers |
| `error` | `MailboxError` (+ `code()` to the proto classification) |
| `builder` | `MailboxBuilder` |
| `in_memory_idempotency_store`, `sqlite_idempotency_store` | `IdempotencyStore` backends |

### Enqueue pipeline

1. **Ctrl routing**: `__`-prefixed types go straight to the ctrl lane.
2. **Shutdown guard**: durable mailboxes refuse new work once shutdown began.
3. **Idempotency claim**: one atomic `claim` in the node store; duplicates stop here.
4. **Offer**: the queue checks capacity, applies backpressure, and (for `Overwrite` messages)
   replaces the queued message with the same key, all under one short lock. A message the queue
   refuses, discards or evicts releases its claim.
5. **Accounting**: lifetime counters and metrics. The claim is completed later by `ack_message`.

### Ordering

| Strategy | Dequeue order | Notes |
|----------|---------------|-------|
| FIFO (default) | arrival order | |
| LIFO | newest first | |
| Priority | highest `priority` first, arrival order among equals | scale: Lowest 0, Low 10, Normal 25, High 50, System 75, Highest 100 |
| Random | uniformly random | O(1) |

Ordering is applied when a message is taken, so a high-priority message that arrives while others
are queued overtakes them.

### Backpressure

Applies to data messages only, when `depth >= capacity`:

| Strategy | Effect |
|----------|--------|
| `Error` (default, also `Unspecified`) | enqueue fails with `MailboxError::Full { depth, capacity, retry_after_ms }` |
| `DropOldest` | evict the oldest queued message, accept the new one (priority queues evict the oldest of the lowest priority) |
| `DropNewest` | silently discard the incoming message |

Capacity resolution (first non-zero wins): `PLEXSPACES_MAILBOX_MAX_CAPACITY`,
`config.max_capacity`, `PLEXSPACES_MAILBOX_CAPACITY`, `config.capacity`, 10,000. The retry hint
comes from `PLEXSPACES_MAILBOX_RETRY_AFTER_MS`, `config.retry_after_ms`, or 100 ms.

### Backends

| Provider | Data path | Durable |
|----------|-----------|---------|
| `InMemory` (default) | receiver pops the queue directly; no background task | no |
| `Sqlite`, `Postgres`, `Redis`, `Kafka`, `Sqs` | queue (staging) -> writer task -> `Channel` -> pump task -> bounded lane -> receiver | yes |
| `Udp`, `Nats`, process group, custom | refused with `PersistenceUnavailable` | no |

For durable mailboxes `graceful_shutdown` waits until every staged message is persisted, waits for
in-progress work (`begin_processing`/`end_processing`), then stops the pump (so a successor mailbox on
the same channel is not starved by a pump feeding a lane nobody reads) and closes the channel only if
the mailbox created it (see channel ownership above). Up to 16 messages claimed into the old lane are
redelivered when their visibility timeout expires. Messages persisted
but not yet processed survive a restart and are delivered by the reopened mailbox once their claim
(if any) expired. `size()` of a durable mailbox counts staged and pumped messages; the persisted
backlog is bounded by the backend, not by `capacity`.

**Closing the intake.** `Mailbox::close_intake()` (any backend, irreversible) makes every later data
`enqueue` fail with `MailboxError::Closed(message)`, which hands the refused message back so the
sender can deliver it elsewhere; what is already queued stays deliverable and control messages
(`__PING__`, `__EXIT__`, ...) are still accepted. The check runs under the queue lock that decides
admission, so a message is either queued before the consumer sees an empty queue or refused, never
lost in between. An actor that stops gracefully closes its intake, works off the queue, and then
terminates (see the actor crate's README, "Draining on a graceful stop"). On the wire `Closed`
classifies as `MAILBOX_ERROR_STORAGE`, as the durable "shutting down" refusal always did.

`enqueue` returns once a message is staged, so a persistence failure cannot be reported to that
caller. The writer retries a failed `send` up to 8 times with backoff (5 ms doubling to 1 s). If it
still fails the message is dropped with an error log and counted in
`plexspaces_mailbox_persist_failed_total`. A channel that reports *closed* can never succeed, so the
mailbox then makes `enqueue` fail (`StorageError`, "cannot persist") and discards what was staged.

### Metrics

All labels are bounded: `tenant_id`, `namespace`, `backend`, plus `outcome` or `message_type`
where noted. Mailbox and message ids are never labels.

| Counter | Extra labels | Meaning |
|---------|--------------|---------|
| `plexspaces_mailbox_enqueue_total` | `outcome`: `accepted`, `accepted_evicted_oldest`, `dropped_newest`, `rejected_full`, `rejected_closed`, `duplicate`, `stale_overwrite`, `consumer_gone` | data-message enqueue results (`rejected_closed`: the mailbox was closed to new messages with `Mailbox::close_intake`, the refused message was handed back in `MailboxError::Closed`) |
| `plexspaces_mailbox_ctrl_enqueued_total` | | ctrl messages accepted |
| `plexspaces_mailbox_ctrl_dequeued_total` | `message_type`: `__DOWN__`, `__EXIT__`, `__PING__`, `__PONG__`, `other` | ctrl messages delivered |
| `plexspaces_mailbox_delivery_total` | `outcome`: `delivered`, `redelivered`, `skipped_in_flight`, `skipped_completed`, `acked`, `nacked`, `ack_failed`, `nack_failed` | what happened to messages on the way to and back from the actor (`nacked` = returned to the channel, which counts requeues and dead letters in `plexspaces_channel_backend_operations_total`) |
| `plexspaces_mailbox_persist_failed_total` | | staged messages a durable writer had to drop |

### Usage

```rust,no_run
use plexspaces_channel::mailbox::{mailbox_config_default, new_message, Mailbox};

# async fn demo() -> Result<(), Box<dyn std::error::Error>> {
let (mailbox, mut receiver) = Mailbox::new(
    mailbox_config_default(),
    "actor-1".into(),
    "tenant".into(),
    "namespace".into(),
    None, // idempotency store
    None, // injected channel
)
.await?;

mailbox.enqueue(new_message(b"hello".to_vec())).await?;

let mut down = new_message(vec![]);
down.message_type = "__DOWN__".into();
mailbox.enqueue(down).await?;

// The ctrl message overtakes the data message.
assert_eq!(receiver.dequeue().await.unwrap().message_type, "__DOWN__");
# Ok(())
# }
```

`MailboxBuilder` offers a fluent form (`with_scope`, `with_capacity`, `with_ordering`,
`with_backpressure`, `with_sqlite`, `with_redis`, `with_kafka`, `with_channel`). `with_scope(tenant,
namespace)` is required for a durable backend (it refuses an empty tenant).

`Mailbox::size()` counts the data messages admitted but not yet handed to the actor and held in
this process's memory. For a durable mailbox that is the messages staged for persistence plus
those already on the pump's lane; the backlog waiting in the backend is reported by
`ChannelStats::messages_pending`, and a message the actor holds unacked is in neither number.

The durable pump is event driven (the writer and `nack_message` wake it). Only a claim that
expires, which has no event, is found by a re-read on an idle timer that backs off from 500 ms to
half the visibility timeout (between 1 s and 30 s; 15 s by default) and is jittered by +-25 % so
actors started together do not read in lock-step. An idle durable actor therefore costs about four
reads a minute, not several a second, which matters with thousands of them; the ceiling is also the
worst-case extra delay before an expired claim is redelivered. A backend error backs off from 5 ms to
1 s. Tests never depend on the timer: they advance an injected channel clock before opening the
mailbox that must see the expiry. Backends whose `receive` blocks server-side (Redis, SQS long
polling) could replace the timer, but `ChannelCapabilities` does not say which do yet.

#### Testing

```bash
cargo test -p plexspaces-channel --features mailbox            # unit tests + the integration binary
cargo test -p plexspaces-channel --features mailbox-sqlite     # also SQLite idempotency store + durable mailbox / crash-recovery tests
cargo test -p plexspaces-node --test node_integration_tests mailbox   # DurabilityFacet coordination
```

Tests never sleep: delivery is awaited, timeouts run on paused tokio time, claim expiry is driven
by an injected channel clock, and "not yet" is asserted by polling a future once.
`src/mailbox/idempotency_conformance.rs` is the shared contract run against every
`IdempotencyStore` implementation. The integration binary (`tests/main.rs`, suite under
`tests/suite/mailbox/`) is the only one of the crate and is built when `mailbox` is enabled.

## Outbox (feature `outbox`)

Flow-controlled messaging for PlexSpaces — sender-side outbox relay with AIMD concurrency control; bounded mailbox provides the receiver-side backpressure gate.

### Purpose

When a PlexSpaces actor needs to send messages to millions of targets, doing so naively exhausts memory/CPU on the sender and overwhelms receivers. This crate provides local-only flow control (no Kafka/SQS required) using actors + DB-backed channels.

### Components

| Component | Role | Location |
|-----------|------|----------|
| `ConcurrencyLimiter` | AIMD concurrency control (atomic, lock-free) — reusable for any outbound throttling | Sender-side |
| `OutboxRelay` | Async drain loop: channel → permits → delivery → ack/nack | Sender-side |
| `PartitionedOutboxRelay` | Sharded relay: FNV-1a hash → N partitioned OutboxRelay instances | Sender-side |
| `HashRouter` | Deterministic partition assignment by FNV-1a hash of target actor ID | Sender-side |
| `dispatch_proto` | Proto encode/decode, config validation, status reporting | Shared |
| `OutboxRelayService` (`outbox/service.rs`, needs `sql-backend`) | Node outbox: one relay per destination node and scope, started by events and a database sweep, expedited when the destination is seen reachable, retired when idle; implements `OutboxService`. A failed delivery is retried with `runtime.outbox.retry_policy`; unset, 300 attempts doubling from 1 s to a 5 min cap (about 24 h), then dead-lettered. The queued row is the whole proto `Message` | Node |
| `wake` | `AdaptiveIdle` and `wait_for_wake`: the idle wait shared by the relay, the task workers and the durable mailbox pump | Shared |

### Architecture

```
SenderActor → outbox.dispatch() → OutboxRelay (AIMD concurrency, DB-backed channel)
                                    ├─ Channel (SQLite/Postgres, existing ChannelConfig)
                                    └─ drain loop → tell() → TargetActor (bounded mailbox)
                                                              MailboxFull → DeliveryError::Capacity
                                                              → AIMD on_rejection() → limit halves
```

Backpressure is provided by the **bounded mailbox** at enqueue time: when a target actor
can't keep up, `tell()` returns `MailboxFull` which maps to `DeliveryError::Capacity` and
triggers AIMD multiplicative decrease. Use `ConcurrencyLimiter` directly for any outbound
throttling scenario outside of `OutboxRelay`.

### Lifecycle, leases and retries

- `stop()` is latched: a stop requested before `run()` starts still ends it, and a relay sleeping
  between polls wakes at once. A stopped relay stays stopped; build a new one to run again.
- A claim is a lease. `try_receive` claims messages for the channel's visibility timeout and the relay
  delivers a claimed batch one message after another, so it sizes each claim to half the timeout at
  the observed delivery time (a single message first, to measure) and, if a batch still outlives half
  the timeout, stops and leaves the untouched messages to be redelivered when their claims expire
  (`plexspaces_outbox_relay_lease_abandoned_total`). Without this a slow receiver caused the tail of
  every large batch to be delivered twice.
- Permits are taken before claiming, one per message, so a busy limiter shrinks the claim instead of
  returning claimed messages to the channel. A message's attempt number is the channel's
  `delivery_count + 1` (every nack and every lease expiry counts once), so there is one retry budget;
  the relay's `RetryPolicy` decides only whether the next nack requeues or dead-letters.

### Consumers

- `plexspaces-wasm-runtime`: one `ConcurrencyLimiter` per `(tenant, namespace)` scope of an actor (`HostFunctions::outbox_limiter`) and `RESOURCE_EXHAUSTED` for WASM outbox dispatch.
- `plexspaces-sdk` (optional feature): re-exports the whole public API.
- `examples/rust/embedded/job_queue`: the only user of `OutboxRelay` / `PartitionedOutboxRelay`.

### Metrics

Counters `plexspaces_outbox_relay_{delivered,errors,dead_lettered,retries,backpressure,lease_abandoned}_total`, gauge
`plexspaces_outbox_relay_pending`, and the limiter counters/gauges, all labelled `tenant_id` and
`namespace` only. See [metrics](../../docs/metrics.md#outbox).

### Scope

A limiter or relay belongs to one tenant scope, taken from the `RequestContext` it is built with
(`ConcurrencyLimiter::new(&ctx, &config)`, `OutboxRelay::new(&ctx, &config, channel, limiter,
delivery)`, `PartitionedOutboxRelay::new(&ctx, id, &config, delivery)`). The constructor copies
tenant and namespace out (proto `OutboxScope`), never keeps the context, resolves its metric
handles once, and fails with `ChannelError::InvalidConfiguration` for an empty tenant. A relay
also refuses a limiter built for another scope. Two scopes therefore never share counters,
permits or limits; a caller serving several scopes keeps one limiter per scope.


#### Testing

```bash
cargo test -p plexspaces-channel --features outbox --lib outbox::
```
Relay tests run on paused tokio time (`start_paused = true`): retry backoff, limiter gating,
and shutdown are deterministic with no real waits.

## References

- Architecture: [docs/architecture.md](../../docs/architecture.md)
- Detailed design: [docs/detailed-design.md](../../docs/detailed-design.md)
- Durability: [docs/durability.md](../../docs/durability.md)
- Metrics: [docs/metrics.md](../../docs/metrics.md)
- Idempotency store trait: `crates/service-traits/src/idempotency_store.rs`
- Job queue example: [examples/rust/embedded/job_queue](../../examples/rust/embedded/job_queue/)
