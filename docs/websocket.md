<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com> -->

# WebSocket Transport

WebSocket lets a **thin client** talk to a node: a browser, an edge device, or anything behind a firewall that can open an outbound connection but cannot accept inbound gRPC.
The client sends and receives actor messages as binary protobuf frames over one connection to `/ws`.
Code: `crates/node/src/ws_registry.rs`, `http_routes/ws_routes.rs`, `ws_transport_client.rs`; wire format `proto/plexspaces/v1/transport/websocket.proto`.

## Contents

1. [How it fits](#how-it-fits)
2. [Connecting and authentication](#connecting-and-authentication)
3. [Handshake](#handshake)
4. [Frames](#frames)
5. [Session lifecycle and limits](#session-lifecycle-and-limits)
6. [WsRegistry (server side)](#wsregistry-server-side)
7. [Client SDKs](#client-sdks)
8. [Reference](#reference)

Related: [message routing](message-routing.md), [security](security.md#websocket-upgrade-ws), [SDK](sdk.md), [metrics](metrics.md), [architecture](architecture.md).

---

## How it fits

A **thin node** is a WebSocket client that registers as a node with role `NODE_ROLE_THIN`. A **full node** speaks gRPC. Services use the transport traits `ActorTransportClient` and `NodeTransportClient` and do not care which is behind them.

```mermaid
flowchart TD
    S["ActorService / NodeService"] --> W["WsActorTransportClient"]
    W --> Q{"WsRegistry has a live route?"}
    Q -->|"yes: thin node"| WS["WebSocket session"]
    Q -->|"no: full node"| G["GrpcActorTransportClient"]
```

`WsRegistry` is the single source of truth: a route exists only for connected thin nodes (and not for a session already asked to end). Full nodes never register there, so they always use gRPC.

---

## Connecting and authentication

- Endpoint: `ws://<node-addr>/ws`, or `wss://` when the node has TLS.
- The JWT is checked at the HTTP upgrade, before the socket opens. A missing or bad token gets HTTP 401. Send it as `Authorization: Bearer <jwt>` or, for browsers, as `?token=<jwt>`.
- The tenant comes from the verified token and is fixed for the session.
- With authentication off (development only) any upgrade succeeds.
- **Browser origin check.** An upgrade with an `Origin` header is refused with 403 unless the origin is in `cors_allowed_origins`, or its authority matches a host listed in `served_hosts` (loopback is allowed on a loopback bind). No `Origin` (CLI, other nodes) is allowed. This is defense in depth against a foreign page that got a token. Both keys are in `GrpcConfig` (`proto/plexspaces/v1/node/release.proto`); the session caps are in `NodeConfig`.

---

## Handshake

The first frame after the upgrade must be `node_register`, within 10 seconds. Until the server acks it, other frames are not accepted.

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Node
    C->>S: HTTP upgrade /ws with token
    S-->>C: 101 Switching Protocols
    C->>S: WsFrame node_register (NodeRegistration)
    S->>S: WsRegistry register_or_replace
    S-->>C: WsFrame node_register_ack (assigned_node_id)
    C->>S: tell / ask / heartbeat frames
    S-->>C: responses with the same request_id
```

- The server registers the session in `WsRegistry` **before** sending the ack, so a client that got the ack is already visible there. Cluster-table registration runs in the background after the ack.
- The node never uses your `node_id` as is. It assigns `thin:{tenant}:{node_id}` (a ULID if you sent none) and returns it as `assigned_node_id`. Use that id everywhere afterward.
- An id must match `[A-Za-z0-9._-]`, be at most 128 bytes and not only dots. A bad id gets `success=false`, `error_message = "invalid node_id: ..."` and a close frame 1008.
- An id that is already connected gets a `WsError` code 9 (already registered). Over a session cap gets code 8 (resource exhausted).
- Thin nodes appear in `list_connected_nodes()` with role `NODE_ROLE_THIN`, are left out of SWIM indirect-ping helpers (they accept no inbound gRPC), and are unregistered from both registries on disconnect.

---

## Frames

Every message is a binary protobuf `WsFrame` with a `request_id` (client-chosen, at most 40 chars) that the server echoes in the answer. Frames are at most 256 KiB, reassembled messages at most 1 MiB.

| Direction | Frame (`oneof payload`) | Field | Type | Purpose |
|---|---|---|---|---|
| to server | `node_register` | 20 | `NodeRegistration` | Handshake; must be first |
| to client | `node_register_ack` | 21 | `WsNodeRegisterAck` | `success`, `assigned_node_id`, `error_message` |
| to server | `tell` | 10 | `SendMessageRequest` | Fire and forget; no response frame |
| to client | `tell_response` | 11 | `SendMessageResponse` | Defined, but the server sends no response to a client tell |
| to server | `ask` | 12 | `AskReplyRequest` | Request-reply |
| to client | `ask_response` | 13 | `AskReplyResponse` | Reply, correlated by `request_id` |
| to server | `heartbeat` | 24 | `SendHeartbeatRequest` | Keep-alive |
| to client | `heartbeat_ack` | 25 | `SendHeartbeatResponse` | Ack |
| to server | `node_ping` | 22 | `PingRequest` | Ask for the server's resource hints |
| to client | `node_ping_response` | 23 | `PingResponse` | CPU %, free memory, cores |
| to server | `metrics_request` | 26 | `GetMetricsRequest` | Node metrics |
| to client | `metrics_response` | 27 | `NodeMetrics` | Node metrics |
| to client | `error` | 30 | `WsError` | Error with a code |

**Ask correlation.** For an ask, use the same `request_id` in the outer `WsFrame` and in `AskReplyRequest.request_id`. The server side (`WsActorTransportClient`) keeps a one-shot channel keyed by `request_id` and resolves it when the `ask_response` arrives. On disconnect all in-flight asks for that node are cancelled.

**Resource hints.** `PingResponse.resources` (`NodeResourceHints`: `cpu_percent`, `memory_available_mb`, `available_cores`) is filled live by the server. A thin node may advertise its own estimate in `NodeRegistration.resource_hints`.

---

## Session lifecycle and limits

A session never outlives its token. With authentication on, the node closes it with close code 1008 and one of these reasons:

| Reason | When | Reconnect? |
|---|---|---|
| `token expired` | The token's `exp` passed (fixed at upgrade from the node clock) | Yes, with a fresh token |
| `token revoked` | A token with a `jti` (an API token) is rechecked every 60 s and was revoked (cache TTL 5 s, so up to about 65 s) | Yes, with a new token |
| `stale session` | No heartbeat within 3 x `heartbeat_interval_ms` (the reaper scans every 60 s) | Yes |
| `session replaced` | Another connection of the same user took this id | No: two tabs with one id would replace each other in a loop |

Notes:
- Reconnect by the **same user** (the token `sub`) replaces the old session; the node waits for the old one to close (at most about 40 s) and then acks. A different user, or any reconnect with authentication off, gets the "already registered" error while the old session lives: wait and retry. Give each device its own client id.
- A failed revocation recheck keeps the session open and counts `plexspaces_ws_revocation_recheck_errors_total`.
- **Session caps** (`max_thin_sessions_per_tenant`, default 256; `max_thin_sessions`, default 4096; `0` selects the default; `NodeBuilder::with_max_thin_sessions(per_tenant, per_node)`): over the tenant cap the upgrade gets HTTP 429, over the node cap 503. A user who already holds a session may replace it at the cap.
- **Disconnect order:** cancel in-flight asks, unregister from the node registry, then free the id in `WsRegistry`.
- Memory: an idle connection costs tens of KB (the server sets a 16 KiB read buffer). The caps are a denial-of-service control, so raise them for load tests.

---

## WsRegistry (server side)

The server can also tell or ask a thin node over its session (this is how virtual actors reach it). Server code can find thin nodes through the service locator:

```rust
let ws = node.service_locator().get_ws_registry().await.expect("registered after start");
let connected = ws.is_connected("thin:acme:my-thin-node").await;   // assigned id
let thin: Vec<String> = ws.list_thin_nodes().await;
let count: usize = ws.session_count().await;
```

Other methods: `list_all_nodes`, `get_route`, `register_or_replace` (`crates/node/src/ws_registry.rs`).

---

## Client SDKs

| Language | File | Notes |
|---|---|---|
| TypeScript | `sdks/typescript/src/ws_thin_client.ts` | Reference client; zero dependencies; browser and Node.js |
| Rust | `sdks/rust/plexspaces-sdk/src/ws_thin_client.rs` | `tokio-tungstenite`; `connect`, `tell`, `ask`, `on_message`, `ping_server`, `heartbeat`, `disconnect` |
| Go | `sdks/go/plexspaces/ws_thin_client.go` | Not built for TinyGo WASM |
| Python | `sdks/python/plexspaces/ws_thin_client.py` | asyncio; install the extra `plexspaces[ws]` |

TypeScript quick start:

```typescript
import { WsThinClient } from '@plexspaces/sdk';

const client = new WsThinClient({
  wsUrl: 'ws://localhost:PORT/ws',
  jwtToken,                 // optional when authentication is off
  nodeId: 'alice.io',       // stable id so virtual actors can route to this client
  tenant: 'my-tenant',
  namespace: 'default',
});
const assigned = await client.connect();      // "thin:my-tenant:alice.io"
await client.tell(actorId, 'my_op', { key: 'value' });
const reply = await client.ask(actorId, 'get_state', {});
client.onMessage((from, msgType, payload) => console.log(msgType, from, payload));
await client.disconnect();
```

The client sends a heartbeat every 25 s. `pingNode(id)` returns the connected server's resource hints whatever id you pass. `actorId` is a canonical id, for example one built with `localActorId(name, type, namespace)`.

---

## Reference

Metrics (names from `crates/node/src`): `plexspaces_ws_thin_nodes_active`, `plexspaces_ws_thin_node_registered_total`, `plexspaces_ws_thin_node_unregistered_total`, `plexspaces_ws_thin_node_registration_errors_total`, `plexspaces_ws_thin_node_unregistration_errors_total`, `plexspaces_ws_thin_node_registry_timeouts_total`, `plexspaces_ws_stale_sessions_reaped_total`, `plexspaces_ws_upgrades_refused_total{reason}`, `plexspaces_ws_sessions_closed_total{reason}` (`client`, `expired`, `revoked`, `stale`, `replaced`, `error`), `plexspaces_ws_revocation_recheck_errors_total`.

Examples: [`ws_chat_room`](../examples/typescript/apps/ws_chat_room/) (browser tabs as thin nodes), [`mersenne_prime`](../examples/typescript/apps/mersenne_prime/) (browsers as compute workers).
