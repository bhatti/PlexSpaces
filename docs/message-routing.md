# Message Routing

This page explains how `tell` and `ask` reach an actor whether it runs in the same process or on another node, and what happens when delivery fails.
For actors, `ActorRef` and spawning, read the [actor system guide](actor-system.md) first; this page goes one level deeper into the router.
Code: `crates/actor/src/actor_registry`, `crates/actor/src/pending_asks.rs`, `crates/node/src` (transport clients), `crates/channel`.

## Contents

1. [One router, one rule](#one-router-one-rule)
2. [tell](#tell)
3. [ask](#ask)
4. [Transports: gRPC and WebSocket](#transports-grpc-and-websocket)
5. [Reliable delivery: tell_reliable and the outbox](#reliable-delivery-tell_reliable-and-the-outbox)
6. [Channels](#channels)
7. [Errors](#errors)
8. [Reference: limits and metrics](#reference-limits-and-metrics)

Related: [concepts](concepts.md), [websocket](websocket.md), [durability](durability.md#durable-mailbox-channel-backed), [metrics](metrics.md), [security](security.md).

---

## One router, one rule

Every send goes through `ActorRegistry` (`tell`, `ask`, `ask_with_sender`). Callers pass a `RequestContext` (tenant and namespace); lookups are keyed by it, so one tenant can never reach another tenant's actor.

The routing rule is decided at send time, not by the kind of `ActorRef`: a target is **remote** when its `node_id` is not this node and no local sender is registered for it (`ActorRegistry::is_remote`). Otherwise it is delivered locally.

```mermaid
flowchart TD
    S["tell / ask with ctx"] --> V["Check tenant, namespace, visibility"]
    V --> Q{"Target on this node?"}
    Q -->|"yes"| M["Local mailbox"]
    Q -->|"no"| A["ActorService"]
    A --> T["Transport client: WebSocket or gRPC"]
    T --> N["Remote node: same local path"]
```

---

## tell

Fire and forget: returns once the message is queued (or sent to the remote node), not when it is handled.

```rust
use plexspaces_sdk::cast_message;
actor_ref.tell(&ctx, cast_message(json!({ "event": "user_login" }))).await?;
```

`ActorRegistry::tell` refuses control messages (`__EXIT__`, `__DOWN__`, ...): those are reserved for the framework (`tell_framework`).

---

## ask

Request and reply. The reply is matched to the caller by a **correlation id** (a ULID), not by a temporary actor.

```rust
use plexspaces_sdk::call_message;
let reply = actor_ref.ask(&ctx, call_message(json!({ "action": "get_balance" })), Duration::from_secs(5)).await?;
```

| Where the target is | What happens |
|---|---|
| Local | The registry stores a one-shot channel in `PendingAsks` under the correlation id, sets the message sender to a temporary sender id (`ActorId::temporary_sender`, name `ask_<correlation id>`), and delivers. The reply sent to that address is intercepted before any mailbox lookup and resolves the channel. |
| Remote | The registry calls `ActorService` `AskReply` through the transport client. The remote node runs the local path above, so the `PendingAsks` entry lives on the node that hosts the target. |

Fan-out: `ask_with_sender` takes a caller-chosen correlation id, so a shard-group call can ask N shards in parallel, each with its own entry (`crates/services/src/actor_service/partition`).

`PendingAsks` facts (`crates/actor/src/pending_asks.rs`):
- Default timeout 30 s, override with env var `PLEXSPACES_ASK_TIMEOUT_MS`.
- A correlation id already in flight is refused (`InvalidOperation`).
- At most 10,000 asks in flight per tenant (`TooManyAsksInFlight`, gRPC `RESOURCE_EXHAUSTED`).
- A reply resolves an ask only for the same tenant. A background sweep removes expired entries every 5 s.

---

## Transports: gRPC and WebSocket

The registry never opens connections itself. `ActorService` calls an `ActorTransportClient`:

- **gRPC**: `GrpcActorTransportClient` between full nodes. Clients are created only through `GrpcConnectionManager`. The tenant and namespace travel in gRPC metadata.
- **WebSocket**: `WsActorTransportClient` (`crates/node/src/ws_transport_client.rs`) checks `WsRegistry::is_connected(node_id)` first and uses the live WebSocket session if there is one, otherwise falls back to gRPC. Thin nodes and browsers that cannot accept inbound connections are reached this way. An ask over WebSocket keeps a pending map keyed by `request_id` until the `AskReplyResponse` frame arrives. See [websocket](websocket.md).

---

## Reliable delivery: tell_reliable and the outbox

`tell` can fail: mailbox full, actor not found, node unreachable. `tell_reliable` keeps the message instead of dropping it.

```mermaid
flowchart LR
    T["tell_reliable"] --> D{"tell succeeds?"}
    D -->|"yes"| Y["Ok(true)"]
    D -->|"no"| O["Store in outbox"]
    O --> N["Ok(false)"]
    O --> R["Relay retries with backoff"]
    R --> T2["tell again"]
```

Two flavors on `ActorRegistry`:

| Method | Fallback store | Notes |
|---|---|---|
| `tell_reliable(ctx, id, msg, &dyn Channel)` | Any channel you pass | SDK: `plexspaces_sdk::tell_reliable(&ctx, &*locator, &actor_id, msg, &*channel)` |
| `tell_reliable_via_service(ctx, id, msg, &dyn OutboxService)` | The node outbox, stored durably per target node | Only transient errors fall back; a permanent error is returned at once |

Both return `Ok(true)` if delivered directly and `Ok(false)` if stored; `Err` only if both paths fail. Delivery is **at least once**, so receivers must tolerate duplicates.

The node outbox (`crates/node/src/node/outbox.rs`, enabled by `runtime.outbox` in the release config) relays through the normal `tell`, so relayed messages get the same routing and tenant checks. The relay pieces live in `crates/channel/src/outbox` (feature `outbox`): `OutboxRelay`, `PartitionedOutboxRelay` (hash-routed partitions), and an AIMD `ConcurrencyLimiter` that slows sending when targets push back.

---

## Channels

A **channel** (`crates/channel`, proto `channel/channel.proto`) is a named queue or topic outside any one actor: work queues, pub/sub, streaming, and the storage behind durable mailboxes and the outbox.

| Provider (`ChannelProvider`) | Use |
|---|---|
| In-memory | Same-node, fastest, not durable |
| SQLite, PostgreSQL | Durable, single node or shared database |
| Redis, Kafka, NATS, SQS | Distributed queues and streams |
| UDP | Best-effort multicast, no ack |
| Process group | Fan-out to a named actor group |

Core calls: `send`, `receive`, `subscribe`, `publish`, `ack`, `nack`. Queue channels **claim** a message for a visibility timeout (default 30 s); `ack` deletes it, `nack` requeues or dead-letters it, and an unsettled claim becomes visible again. Settings: `ChannelConfig` (delivery guarantee, ordering FIFO or total, capacity). Full contract per provider: [channel README](../crates/channel/README.md#queue-contract).

`ChannelService` (gRPC) is defined in the proto but not mounted on the node today ([services](services.md#service-catalog)); use the Rust `Channel` trait or the polyglot host functions.

---

## Errors

| Situation | Result |
|---|---|
| Target not found | `ActorNotFound`, returned before waiting |
| Target in another tenant, or namespace not allowed | Refused (`NamespaceNotAllowed`) |
| Remote hop failed | Error naming the target node |
| ask timed out | Timeout error; the entry is cancelled |
| Dispatch failed | Entry cancelled, counted with `reason=dispatch` |

---

## Reference: limits and metrics

| Name | Meaning |
|---|---|
| `plexspaces_actor_registry_tell_total{outcome}` | tells by result |
| `plexspaces_actor_ref_ask_total{outcome}` | asks by result |
| `plexspaces_actor_tell_reliable_total{outcome}` | `Direct`, `Outbox`, `Failed` |
| `plexspaces_actor_ask_errors_total{reason}` | `dispatch`, `timeout`, `channel_closed` |
| `plexspaces_actor_pending_asks_inflight` | gauge of open asks |
| `plexspaces_actor_pending_asks_expired_total` | asks removed by the sweep |
| `plexspaces_actor_messages_routed_total`, `plexspaces_actor_message_routing_duration_seconds` | routed messages and latency |

All are listed in [metrics](metrics.md).
