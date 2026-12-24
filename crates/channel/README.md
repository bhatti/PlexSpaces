# plexspaces-channel

One queue / pub-sub abstraction over in-process and external backends. It is the base for actor mailboxes, the outbox relay and the `ChannelService` gRPC API.

```mermaid
flowchart LR
    caller[Caller with RequestContext] --> create[create_channel]
    create --> scope[ChannelScope tenant + namespace]
    scope --> backend{Backend}
    backend --> mem[In-memory]
    backend --> sql[SQLite / PostgreSQL]
    backend --> redis[Redis]
    backend --> kafka[Kafka]
    backend --> sqs[SQS]
    backend --> fan[NATS / UDP / process group]
    mem --> mailbox[mailbox]
    sql --> mailbox
    sql --> outbox[outbox relays]
```

## Backends

In-memory is always built. The others need a Cargo feature.

| Backend | Feature | Durable | Competing consumers | Notes |
|---------|---------|---------|---------------------|-------|
| In-memory | (always) | no | yes | Claims messages only when `delivery` is at-least-once |
| SQLite / PostgreSQL | `sql-backend` (`sqlite-backend`, `postgres-backend`) | yes | yes | Postgres channels come from `ChannelRepository`, sharing the node's pool |
| Redis | `redis-backend` | yes | yes | Sorted sets and Lua leases, plus pub/sub |
| Kafka | `kafka-backend` | yes | no | One consumer per topic; unacked records are redelivered on restart |
| SQS | `sqs-backend` | yes | yes | Native visibility timeout and redrive |
| NATS | `nats-backend` | no | no | Core NATS pub/sub, no ack |
| UDP | `udp-backend` | no | no | Fan-out |
| Process group | `process-group-backend` | no | no | Built with `ProcessGroupChannel::new`, not `create_channel` |

`capabilities(provider)` returns the exact support matrix. `create_channel` rejects a config the provider cannot honour (for example `dlq_enabled` on NATS), and backends return `ChannelError::NotSupported` instead of ignoring a call.

Other features: `channel-service` (`ChannelServiceImpl`, the `ChannelService` trait on top of `Channel`), `mailbox`, `mailbox-sqlite`, `outbox`.

## Queue contract

Every provider with `explicit_ack` behaves the same:

- `receive` claims messages for the visibility timeout (default and limits in `channel.rs`).
- `ack` deletes. `nack(requeue = true)` makes the message visible again with `delivery_count + 1`. `nack(requeue = false)` dead-letters it (if enabled) or drops it. `release(id, delay)` gives a claim back untouched: same place in the queue, `delivery_count` unchanged (in-memory and SQL; other providers return `NotSupported`). The outbox relay uses it for messages it claimed but did not try, so order and retry budget survive a failed delivery. `release_claims()` gives back every claim of a channel at once (an attempt counted each; SQL only, `Ok(0)` elsewhere): the one consumer of a channel calls it when it starts, to recover what a consumer that died left leased.
- A claim not settled in time is redelivered. A message past its retry budget is dead-lettered or dropped.
- Delivery is **at-least-once**, so handlers must be idempotent (key side effects on the message id or `idempotency_key`).

## Tenant isolation

`ChannelScope` comes from the caller's `RequestContext`. Redis keys, topics, subjects, queues and SQL rows are derived with injective encodings, so two scopes never collide.

## Modules

| Module | What it does |
|--------|--------------|
| `mailbox` | Actor mailboxes: bounded, ordered, optionally durable on a channel; dedup via the node idempotency store |
| `outbox` | `OutboxRelay` and `PartitionedOutboxRelay` drain a channel into actor delivery; `ConcurrencyLimiter` is the AIMD sender-side limiter; `HashRouter` picks the partition |
| `wake` | Adaptive idle wait shared by the mailbox pump and the outbox relay |
| `repository`, `repo_config` | Tenant-isolated channel cache on the shared DB pool |
| `observability` | Metrics for channel operations |
| `Clock` | `SystemClock` and `ManualClock` so time-based tests need no sleeps |

## Example

```rust,ignore
use plexspaces_channel::{create_channel, Channel};

let channel = create_channel(&ctx, config).await?;   // config: proto ChannelConfig
channel.send(message).await?;
for msg in channel.receive(10).await? {
    // ... handle idempotently ...
    channel.ack(&msg.id).await?;
}
```

## Depends on and used by

- Depends on `plexspaces-proto`, `plexspaces-common`, `plexspaces-db` (SQL backend) and `plexspaces-service-traits`.
- Used by `actor`, `application`, `elastic-pool`, `facet`, `journaling`, `node`, `scheduler`, `services` and `wasm-runtime`.

## Testing

`src/conformance.rs` is one suite run against every backend. SQL tests use SQLite in memory. Postgres tests read `PLEXSPACES_TEST_POSTGRES_URL`. Use `ManualClock`, not sleeps.

## More

[Message routing](../../docs/message-routing.md) · [Durability](../../docs/durability.md) · [Actor system](../../docs/actor-system.md) · contract: `proto/plexspaces/v1/channel/channel.proto`
