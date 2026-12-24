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
7. [A node behind a firewall: the gateway](#a-node-behind-a-firewall-the-gateway)
8. [Client SDKs](#client-sdks)
9. [Reference](#reference)

Related: [message routing](message-routing.md), [security](security.md#websocket-upgrade-ws), [SDK](sdk.md), [metrics](metrics.md), [architecture](architecture.md).

---

## How it fits

A **thin node** is a WebSocket client that registers as a node with role `NODE_ROLE_THIN`. A **full node** speaks gRPC. Services use the transport traits `ActorTransportClient` and `NodeTransportClient` and do not care which is behind them.

**Why it dials out.** A thin node is a worker behind a firewall or NAT. It accepts **no inbound connection and listens on no port**: it opens one outbound WebSocket to its leader (or a proxy/gateway in front of it), and everything rides that session in both directions. Its own sends to any actor (local, on another node, or on another thin node) go to the leader, which routes them as it does for any caller; the leader's tells and asks to the thin node come back over the same session, and replies are `AskResponse` frames. On the leader/worker pattern, the leader needs no route into the worker's network, and a worker that restarts or moves just reconnects. The leader and the thin node handle the actor frames with the same code (`ws_peer.rs`).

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
- The session's **tenant** is the token's tenant. With authentication off it is the `x-tenant-id` upgrade header, or the `?tenant=` query parameter for a client that cannot set headers (the header wins). The Rust, Go and Python clients send their `tenant` option as the header; the TypeScript client, which runs in a browser as well as in Node, sends it as `?tenant=`. With neither, it is the constant `default`, like every other auth-off request. A `tenant` capability in the registration is ignored.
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

**Ask correlation.** For an ask, use the same `request_id` in the outer `WsFrame` and in `AskReplyRequest.request_id`. The server side (`WsActorTransportClient`) keeps a one-shot channel keyed by `request_id` and resolves it when the `ask_response` arrives. On disconnect all in-flight asks to that session are cancelled.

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
- **Disconnect order:** leave the node registry, unregister the session from `WsRegistry` (no route can find it), then cancel the asks in flight to it. Asks are keyed by `{node}#{session}`, so a cancel never touches a later session of the same node, and an ask that registers just after the unregister sees `still_routes` is false and fails at once instead of waiting for its timeout.
- Memory: an idle connection costs tens of KB (the server sets a 16 KiB read buffer). The caps are a denial-of-service control, so raise them for load tests.

---

## WsRegistry (server side)

The server can also tell or ask a thin node over its session. Server code can find thin nodes through the service locator:

```rust
let ws = node.service_locator().get_ws_registry().await.expect("registered after start");
let connected = ws.is_connected("thin:acme:my-thin-node").await;   // assigned id
let thin: Vec<String> = ws.list_thin_nodes().await;
let count: usize = ws.session_count().await;
```

Other methods: `list_all_nodes`, `get_route`, `register_or_replace` (`crates/node/src/ws_registry.rs`).

---

## A node behind a firewall: the gateway

A full `Node` (actors, supervision, facets, outbox) becomes a thin worker by setting `runtime.gateway` in its release config. It then dials the leader and keeps that one session up; nothing else about the node changes.

```yaml
runtime:
  gateway:
    ws_url: wss://leader.example.com/ws   # required
    tenant_id: acme                        # required: the tenant the worker runs in
    jwt_token_file: /run/secrets/leader-jwt  # re-read on every (re)connect, so a rotated token is picked up
    reconnect_initial_delay: 1s            # default; doubles to the cap with 50-100 % jitter
    reconnect_max_delay: 30s               # default
    metrics_report_interval: 15s           # default; 1s to 1h
```

- **Identity.** The worker's node id is `thin:{tenant_id}:{node_id}`, the name the leader gives the session, so the id it hosts actors under and the id the leader routes to are one. A worker with a gateway is not checked as a full-node id.
- **Outbound routing.** While the session is up, the worker's `WsRegistry` has an *upstream* route: a tell or ask to any actor that is not local goes to the leader as a frame, and the answer comes back on the same session. While it is down, sends fail with `unavailable` and never fall back to gRPC, so `tell_reliable` stores them in the outbox.
- **Inbound.** The leader's tells and asks run on the worker's actors through the same code as on the leader (`ws_peer.rs`), in the worker's tenant. The leader is trusted: the worker applies no per-request authorization to what the session carries.
- **Reconnect.** A lost session is redialled with the same node id; asks in flight fail at once, after the upstream route is removed, so no ask can be filed behind the cancel. The wait doubles to the cap with jitter and starts over only after a session that stayed up at least as long as the cap, so a leader that accepts and then drops the session is not redialled in a tight loop. When the session is up again the worker releases every message the outbox stored for any destination (`OutboxService::expedite_all`) instead of letting each wait out its retry delay; they leave in send order ([message routing](message-routing.md#reliable-delivery-tell_reliable-and-the-outbox)).
- **Liveness.** The leader acknowledges every heartbeat (25 s). A session that receives nothing for 75 s ends as `idle` and is redialled, instead of waiting minutes for the kernel to notice a half-open connection. A tell written to a session that is dead but not yet noticed is at most once: the send succeeded locally. Use an ask where the sender must know it arrived.
- **Handlers.** Requests of the peer run one at a time, in order, on a task of their own. A handler is cut off at the ask's timeout, or after 30 s for a tell and an ask without a timeout, so one hung handler cannot block the session; it is dropped, not left running, when the session ends.
- **Token.** The token file is read again on every dial. A leader that closes the session because the token expired or was revoked (close code 1008, reason naming the token) ends it as `token_ended`, and the worker dials again at once with the file's token, provided that session had stayed up as long as the reconnect cap; a session closed young for its token waits the ordinary backoff, so a stale file cannot cause a tight loop (`ws_gateway_token_redials_total{reason}`). The worker also ends its session 60 s before the token's own `exp` and dials again, so a rotated file is picked up before the leader cuts the session. A token with no readable `exp`, or one already within 60 s of it, is not refreshed early (it would only fetch the same token); a file that still holds the old token is refused at registration and the ordinary backoff applies.
- **Stopping.** `Node::shutdown` closes the session with a close frame and stops the redialling.
- **Worker metrics.** A worker with no listener has no `/metrics` port, so every `metrics_report_interval` it sends its whole Prometheus text over the session (`WsMetricsReport`, in parts of at most 200 KiB each, because a frame is limited to 256 KiB; a full session queue ends the report early and counts `queue_full`). The leader joins the parts of one report, replaces the session's previous report only when the last part arrives, refuses a report over 8 MiB, drops it when the session ends, and appends it to its own `/metrics` with a `thin_node="thin:{tenant}:{id}"` label, before the visibility filter, so a caller with authentication on sees only what its tenant and namespaces allow, as for any series.
- **Metrics.** `ws_gateway_connected`, `ws_gateway_dials_total{outcome}`, `ws_gateway_asks_failed_total`, `ws_gateway_metrics_reports_total{outcome}`, `ws_session_ended_total{reason}`, `ws_inbox_rejected_total{reason}`, `ws_handler_failures_total{reason}` ([metrics](metrics.md#websocket)).
- **Session code.** The handshake, the session loop (reader, heartbeat, liveness, writer, teardown), ask correlation, the bounded request queue and frame routing live in `crates/ws-session` and are shared by the node and the Rust client, which cannot link the node ([README](../crates/ws-session/README.md)).

### No listening port: the `thin_worker` profile

A node with a gateway can also stop listening. `runtime.services` chooses which services start; the default (`full`) starts every service.

```yaml
runtime:
  services:
    profile: thin_worker   # full (default) | thin_worker
    # listener: false      # optional overrides of the profile: the gRPC/HTTP listener,
    # swim: false          #   SWIM membership, the blob service
  gateway: { ws_url: wss://leader.example.com/ws, tenant_id: acme }
```

`thin_worker` starts the actor runtime, outbox, journal and key-value, the object store (a worker may keep its configuration there) and the gateway session. It starts no gRPC/HTTP listener (and so no blob REST port and no inbound TLS), and no SWIM; the node is reachable only through its session. A node without a listener and without a gateway would be unreachable, so it fails to start. In code: `NodeBuilder::as_thin_worker(gateway)`. A worker binary also drops what it never uses: `cargo build --release -p plexspaces-cli --no-default-features` leaves out the `wasm` (wasmtime) and `dashboard` features. The effective services are logged at start.

**Idle memory of a worker** (release build, macOS, scratch HOME, leader unreachable, no listening port). The target is **15 MB of physical footprint** (what Activity Monitor and `footprint` show: memory the process owns); RSS also counts shared library pages and allocator reserve, so it is reported but is not the target.

| Build | Binary | RSS | Footprint |
|---|---|---|---|
| Full (default features) | 63.7 MB | 49.9 MB | 30.1 MB |
| Slim, jemalloc: `--no-default-features --features jemalloc` | 43.7 MB | 47.2 MB | 27.9 MB |
| Slim, jemalloc, `PLEXSPACES_WORKER_THREADS=2` `PLEXSPACES_MAX_BLOCKING_THREADS=4` (40 to 28 threads) | | 43.8 MB | 24.5 MB |
| **Slim, system allocator: `--no-default-features`** | 43.1 MB | 31.5 MB | **12.9 MB** |
| Slim, system allocator, 2 worker threads | | 31.7 MB | 12.7 MB |

The allocator is the lever: jemalloc's arenas reserve about 15 MB that the system allocator does not. Thread counts change almost nothing once jemalloc is off. A worker therefore builds without `jemalloc`; the leader keeps it for throughput.

---

## Client SDKs

| Language | File | Notes |
|---|---|---|
| TypeScript | `sdks/typescript/src/ws_thin_client.ts` | Reference client; zero dependencies; browser and Node.js |
| Rust | `sdks/rust/plexspaces-sdk/src/ws_thin_client.rs` | `tokio-tungstenite`; `connect`, `tell`/`ask` (JSON), `tell_bytes`/`ask_bytes` (raw bytes), `on_message`, `ping_server`, `heartbeat`, `disconnect`; see below |
| Go | `sdks/go/plexspaces/ws_thin_client.go` | Not built for TinyGo WASM |
| Python | `sdks/python/plexspaces/ws_thin_client.py` | asyncio; install the extra `plexspaces[ws]` |

**Rust handler and bytes.** `on_message` takes one async handler `Fn(Incoming) -> Result<Option<Vec<u8>>>` (`Incoming` is `{actor_id, message_type, payload, is_ask}`); messages run one at a time in arrival order. `Some(bytes)` answers an ask, an `Err`, a panic or running past the ask's timeout answers it with an error, a tell ignores the return. The queue holds 1024: when it is full an ask is answered with an overload error and a tell is dropped, so a handler may itself `ask` through the client. An ask to a full-node actor must be `POST` (the client sets it) for the bytes to pass through; `GET` reads query parameters. `tell`/`ask` are JSON wrappers over `tell_bytes`/`ask_bytes`.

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

Metrics: [metrics](metrics.md#websocket).

Examples: [`ws_chat_room`](../examples/typescript/apps/ws_chat_room/) (browser tabs as thin nodes), [`mersenne_prime`](../examples/typescript/apps/mersenne_prime/) (browsers as compute workers).
