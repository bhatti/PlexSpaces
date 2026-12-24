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

`tell` can fail: mailbox full, actor not found, node unreachable. `tell_reliable` stores a message only when the target is a **remote node that cannot be reached**. A local actor is delivered directly: a full mailbox is returned as `MailboxFull` (backpressure the caller must see), never stored. A refusal by a reachable node (unknown actor, denied namespace) is returned too: retrying cannot change it.

```mermaid
flowchart TD
    T["tell_reliable"] --> L{"target on this node?"}
    L -->|"yes"| LD["direct tell; every error goes to the caller"]
    L -->|"no"| B{"backlog stored for this tenant, namespace and node?"}
    B -->|"yes"| O["store behind the backlog"]
    B -->|"no"| C{"send through the node's circuit"}
    C -->|"delivered"| Y["Ok(true)"]
    C -->|"circuit open or node unreachable"| O
    C -->|"node refused"| E["Err to the caller"]
    O --> N["Ok(false); relay retries with backoff"]
```

**Circuit breaker.** One per remote node (`plexspaces_common::circuit_breaker`, config `DeliveryPolicy.circuit_breaker`; default 5 consecutive unreachable results, 30 s open). It guards every remote `tell`, including the outbox relay's, so an open circuit fails in microseconds with no connection attempt (otherwise each send to a dead peer waits up to the 5 s connect timeout), and the relay's first delivery after the open time is the half-open probe. Only an unreachable node counts against the circuit. While no node has failed the check is one atomic load; a node gets state only after its first failure and loses it on recovery (bounded at 4096 tracked nodes).

**Order** (both variants). After a message of a tenant and namespace was stored for a node, later ones are stored behind it until that scope's outbox has nothing pending; a message sent after an earlier one was stored never overtakes it (concurrent sends have no defined order). If the outbox status cannot be read, the message is stored. The `Channel` variant reads its backlog from the channel's pending count. With `max_spill_age` set, a stored message carries that ttl (the shorter of it and the message's own) from the time it was stored, so the receiving actor acks and skips it (counted in `actor_messages_expired_total`) once it expired. The backlog is counted per target node (`OutboxService::backlog`), so a backlog for one node never slows sends to another. The relay keeps the order on delivery too: a failed delivery requeues the messages behind it and holds the destination until its retry delay passes or the node is reported reachable again, so a later message never overtakes a failed one (a report that the node is reachable again also makes the held messages due, so the failed one is never still waiting while the ones behind it are due). After a crash the order holds too: a relay that starts takes back the claims its dead predecessor left (`Channel::release_claims`, the lease would otherwise outlive the restart and expire per message) and makes every deferred message due, so the first claim is the oldest. The price is that one stuck message holds up its destination until it succeeds or is dead-lettered (`crates/channel/src/outbox/outbox_relay.rs`).

**Policy** `runtime.outbox.delivery` (`DeliveryPolicy`): `circuit_breaker`, `spill` (`WHEN_UNAVAILABLE` default, or `NEVER` to return the error), `max_spill_messages` (refuse to store at this many pending for the target node, or in the whole channel for `tell_reliable`; 0 = no cap), `max_spill_age` (ttl of a stored message). A partial `circuit_breaker` is completed: no open timeout gets 30 s, probe slots are raised to `success_threshold`. Embedders: `ActorRegistry::with_delivery_policy`.

| Method | Fallback store | Notes |
|---|---|---|
| `tell_reliable(ctx, id, msg, &dyn Channel)` | Any channel you pass | SDK: `plexspaces_sdk::tell_reliable(&ctx, &*locator, &actor_id, msg, &*channel)` |
| `tell_reliable_via_service(ctx, id, msg, &dyn OutboxService)` | The node outbox, durable per target node | Ordered as above |

Both return `Ok(true)` if delivered directly and `Ok(false)` if stored. Delivery is **at least once**: receivers must tolerate duplicates.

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
| `plexspaces_actor_tell_reliable_total{outcome}` | `direct`, `outbox`, `failed`, `rejected_local_full` |
| `plexspaces_actor_ask_errors_total{reason}` | `dispatch`, `timeout`, `channel_closed` |
| `plexspaces_actor_messages_expired_total` | messages skipped because their ttl ran out (see [metrics](metrics.md)) |
| `plexspaces_actor_pending_asks_inflight` | gauge of open asks |
| `plexspaces_actor_pending_asks_expired_total` | asks removed by the sweep |
| `plexspaces_actor_messages_routed_total`, `plexspaces_actor_message_routing_duration_seconds` | routed messages and latency |

All are listed in [metrics](metrics.md).
