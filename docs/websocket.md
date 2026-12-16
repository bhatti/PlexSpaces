<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com> -->

# WebSocket Transport

PlexSpaces supports WebSocket as a first-class transport alongside gRPC and REST. WebSocket is designed for **thin clients** — browsers, edge devices, and any client behind a firewall that can make outbound TCP connections but cannot accept inbound gRPC connections.

## Overview

```
┌─────────────────────────────────────────────────────────┐
│  High-level Services (UNCHANGED)                        │
│  ActorServiceImpl, NodeRegistry/SWIM, NodeService, etc. │
└───────────────────────────┬─────────────────────────────┘
                            │ uses trait
┌───────────────────────────▼─────────────────────────────┐
│  Transport Client Traits                                │
│  ActorTransportClient, NodeTransportClient              │
└───────────────┬───────────────────────┬─────────────────┘
                │                       │
    ┌───────────▼──────────┐  ┌────────▼──────────────┐
    │  GrpcTransportClient │  │  WsTransportClient    │
    │  (existing channels) │  │  (via WsRegistry)     │
    └──────────────────────┘  └───────────────────────┘
```

The routing invariant: `WsRegistry` is the single source of truth. `WsRegistry::get_route(node_id) → Some` routes via WebSocket; `None` falls back to gRPC (also for a session already asked to end). Full nodes never register in `WsRegistry` so always route via gRPC. Thin nodes register on connect and unregister on disconnect.

## Connection Endpoint

All WebSocket connections use a single endpoint:

```
ws://<node-addr>/ws
wss://<node-addr>/ws   (when TLS is configured)
```

## Authentication

JWT validation happens at HTTP upgrade time, before the WebSocket connection is established. If the JWT is invalid or missing (and auth is enabled), the server returns HTTP 401 and the connection is refused.

When auth is disabled (e.g., development mode with `NodeBuilder::with_auth_disabled()`), the upgrade always succeeds regardless of headers.

The tenant ID is extracted from the JWT at upgrade time and associated with the session for the lifetime of the connection.

### Session cutoff

A session does not outlive its token. With authentication on, the node ends it with a WebSocket close frame with code 1008 (policy violation):

| Reason | When |
|--------|------|
| `token expired` | The token's `exp` passed. The deadline is fixed at upgrade from the node clock, so later clock steps do not move it; a frame handler or revocation lookup still running at `exp` is dropped. |
| `token revoked` | A token with a `jti` (an API token) is rechecked against the revocation list every 60 seconds and was found revoked. The revocation cache has a 5 s TTL, so a revocation takes effect within about 65 s. |
| `stale session` | No heartbeat arrived within 3 x `heartbeat_interval_ms` (30 s by default); the node's 60 s reaper scan ends the session. Reconnect. |
| `session replaced` | Another connection of the same user took this node id (see below). Do not reconnect automatically: two tabs of one user with the same id would replace each other in a loop. |

Reconnect with a fresh token on `token expired`, `token revoked` and `stale session`; not on `session replaced` or `registration refused` (a bad or taken id). Two live connections of one user with the same client id and sub (two devices) replace each other, the later upgrade winning; give each device its own client id.

A recheck that fails (lookup error) keeps the session open and increments `plexspaces_ws_revocation_recheck_errors_total`. Session tokens carry no `jti`, so they end at `exp` only. With authentication off there is no cutoff.

Every session end is counted in `plexspaces_ws_sessions_closed_total{reason}` (`client`, `expired`, `revoked`, `stale`, `replaced`, `error`); see [Metrics](metrics.md) and [Security: WebSocket upgrade](security.md#websocket-upgrade-ws) for the design.

## Wire Protocol

All frames use **binary Protobuf** encoding of the `WsFrame` message (defined in `proto/plexspaces/v1/transport/websocket.proto`):

```protobuf
message WsFrame {
  string request_id = 1;   // echoed back in responses for correlation
  oneof payload {
    // Actor operations
    SendMessageRequest      tell               = 10;
    SendMessageResponse     tell_response      = 11;
    AskReplyRequest         ask                = 12;
    AskReplyResponse        ask_response       = 13;
    // Node operations
    NodeRegistration        node_register      = 20;
    WsNodeRegisterAck       node_register_ack  = 21;
    PingRequest             node_ping          = 22;
    PingResponse            node_ping_response = 23;
    SendHeartbeatRequest    heartbeat          = 24;
    SendHeartbeatResponse   heartbeat_ack      = 25;
    GetMetricsRequest       metrics_request    = 26;
    NodeMetrics             metrics_response   = 27;
    // Control
    WsError                 error              = 30;
  }
}
```

`request_id` is always echoed back in the response frame for client-side correlation.

## Handshake Sequence

Every WebSocket connection must complete a registration handshake before any other frames are accepted:

```
Client                              Server
  │                                   │
  │── HTTP Upgrade /ws ──────────────►│
  │◄─ 101 Switching Protocols ────────│
  │                                   │
  │── WsFrame{NodeRegister} ─────────►│  (must arrive within 10s)
  │                                   │  server registers in WsRegistry
  │◄─ WsFrame{NodeRegisterAck} ───────│  client may now send any frame
  │                                   │  NodeRegistry registration runs as a
  │                                   │  per-session background task after the ack
  │                                   │
  │── WsFrame{Tell/Ask/Heartbeat} ───►│
  │◄─ WsFrame{AskResponse/HbAck} ────│
```

**Key ordering guarantee:** `WsRegistry::register_or_replace()` runs **before** the `NodeRegisterAck` is sent. A client that has received the ack can immediately query `ServiceLocator.get_ws_registry()` and see its own session — no polling delay needed. The `NodeRegistry` (cluster membership) registration is a background task of the session that starts after the ack, so the node table can show the session a moment later.

**Session limits.** A node admits at most `max_thin_sessions_per_tenant` (default 256) sessions per tenant and `max_thin_sessions` (default 4096) in all (`NodeConfig`, 0 selects the default). An upgrade over the tenant limit is refused with HTTP 429, over the node limit with 503, before the handshake; retry later or close an idle session. A user who already holds a session may reconnect at the limit and replaces it; a registration that replaces nothing and does not fit is refused with a `WsError` (code 8, resource exhausted) after the handshake. See [Security](security.md#thin-node-registration).

### NodeRegistration frame

```protobuf
// ws_frame.payload = node_register
NodeRegistration {
  node_id:      string  // a suggested name; empty → server uses a ULID
  node_address: string  // ignored; the server stores ws://<assigned id>
  capabilities: map     // optional; "cluster" is dropped
}
```

The node never uses `node_id` verbatim. It assigns `thin:{tenant}:{node_id}` (a ULID in place of an empty `node_id`) and returns that id in the ack; use `assigned_node_id` wherever the id is needed (WsRegistry lookups, virtual-actor routing). See [Security](security.md#thin-node-registration).

### NodeRegisterAck frame

```protobuf
// ws_frame.payload = node_register_ack
WsNodeRegisterAck {
  success:          bool
  assigned_node_id: string  // the canonical ID for this session
  error_message:    string  // non-empty on failure
}
```

A client id outside `[A-Za-z0-9._-]` (for example one with `:` or `@`), longer than 128 bytes or only dots is refused with `success=false`, an empty `assigned_node_id`, `error_message = "invalid node_id: ..."` and a close frame (1008). An id that is already connected gets a `WsError` (code 9, "already registered") instead; a session over the caps gets code 8. See [Security](security.md#thin-node-registration).

## Thin Nodes

A node that connects via WebSocket is automatically assigned `NodeRoleThin`. Thin nodes:

- Appear in `list_connected_nodes()` as `NODE_ROLE_THIN`
- Are registered in `NodeRegistry` (cluster membership) for discovery
- Are **excluded** from SWIM indirect-ping intermediary selection (they have no inbound gRPC)
- Are unregistered from both `WsRegistry` and `NodeRegistry` on disconnect

## Tell (fire-and-forget)

```
Client                              Server
  │── WsFrame{tell: SendMessageRequest} ►│
  │                                       │  dispatched to actor
  │   (no response frame)                │
```

Send a `WsFrame` with `payload = tell` (a `SendMessageRequest`). The frame is dispatched to the target actor. No response is sent.

## Ask (request-reply)

```
Client                              Server
  │── WsFrame{ask: AskReplyRequest, request_id="abc"} ►│
  │                                                      │  dispatched to actor
  │◄─ WsFrame{ask_response: AskReplyResponse, request_id="abc"} │
```

The `request_id` in the outer `WsFrame` envelope is used to correlate the response. The client must use the same `request_id` in the `AskReplyRequest.request_id` field and the outer `WsFrame.request_id`. The server echoes both back.

On the server side, `WsActorTransportClient` registers a `oneshot::Sender` keyed by `request_id` before sending the frame. The WS receive loop resolves it when the `ask_response` arrives.

## Heartbeat

```
Client                              Server
  │── WsFrame{heartbeat: SendHeartbeatRequest} ►│
  │◄─ WsFrame{heartbeat_ack: SendHeartbeatResponse} ───│
```

The heartbeat ack echoes back the `request_id` for liveness verification.

## Disconnect

On WS close or error, the server:
1. Cancels all in-flight asks for that node id via `WsPendingAsks::cancel_for_node()` (the session still holds the id, so no successor's asks exist yet)
2. Unregisters the thin node from `NodeRegistry` (bounded, see [security.md](security.md))
3. Unregisters the session from `WsRegistry`, which frees the id for a reconnect

A session asked to end (reaper or replacement) is signalled first and is no longer routable: `get_route` returns `None` for it while it still holds the id.

## Memory per Connection

Measured with `websockets-capacity` (rust-embedded `perf_actor`, 1,500 idle thin-node connections, RSS growth per connection): **281-284 KB** with the library default 128 KiB read buffer, **172-174 KB** with the 16 KiB read buffer the server now sets (`read_buffer_size`, `ws_routes.rs`). tungstenite allocates that buffer eagerly per connection; the write buffer is lazy and the frame and message caps (256 KiB, 1 MiB) are unchanged. The admission caps (`max_thin_sessions_per_tenant` 256, `max_thin_sessions` 4096) are a denial-of-service control and apply to benchmarks too: `NodeBuilder::with_max_thin_sessions` raises them, and `perf_actor` reads `PERF_MAX_WS_SESSIONS` for that.

Heap profile (dhat, differential between connection counts) found the larger cost: node registration looked up duplicates by address with an object-registry `discover` over every node row, so each connection cost O(connections) work and transient memory (172 KB/conn at 1,500 connections, 463 KB at 5,000). The object registry now keeps a `grpc_address_key` column (canonical address, indexed with tenant/namespace/type), and `DiscoverOptions::grpc_address_key` makes both address lookups (`lookup_node_in_object_registry`, duplicate check in `persist_node_registration_with_registry`) index reads. Result (marginal RSS per connection, baseline included): **40.7 KB at 1,500 and 38.6 KB at 5,000** (flat; the 172/463 KB figures above are the same measure before the fix). The saving is memory and work per registration: one row is read instead of every node row. The index leads with `object_type, grpc_address_key` because system-scope lookups carry no tenant predicate. Migration 002 was edited in place (pre-release), so delete existing dev databases. The DynamoDB backend has no secondary index for the key and filters server-side.

Scale check (idle thin-node connections, one client machine): 15,000 connections cost 372 MB peak RSS, **22.5 KB/conn** marginal (the per-connection cost is flat or falling as the fixed baseline amortises: 40.7 KB at 1,500, 38.6 KB at 5,000). One client address is limited to about 16,000 connections by the ephemeral port range (49152-65535), so larger runs need several client addresses; nothing above 15,000 was measured. Extrapolation, not measurement: an 8 GB budget holds roughly 300,000 idle connections of memory, so 1,000,000 needs at least 3-4 nodes on memory alone, before CPU for heartbeats and traffic, which was not measured.

To reproduce: `bash load-test/k6/run.sh --lang rust-embedded --scenario websockets-capacity --start-server --no-auth` (`run.sh` raises the admission caps through `PERF_MAX_WS_SESSIONS`; see `load-test/README.md`, "Verifying the performance work"). The latest run opened 16,222 connections at 387 MB peak (21.7 KB per connection, marginal).

## WsRegistry

`WsRegistry` tracks live WebSocket sessions and is accessible via `ServiceLocator`:

```rust
let ws_reg = node.service_locator().get_ws_registry().await
    .expect("WsRegistry registered after Node::start()");

// Check if a thin node is connected
// (the id is the assigned one: "thin:{tenant}:{client id}")
let connected = ws_reg.is_connected("thin:acme:my-thin-node-id").await;

// List all thin node IDs
let thin_nodes: Vec<String> = ws_reg.list_thin_nodes().await;

// List all connected node IDs (including non-thin)
let all: Vec<String> = ws_reg.list_all_nodes().await;

// Count active sessions
let count: usize = ws_reg.session_count().await;
```

## Client Example (Rust)

```rust
use tokio_tungstenite::connect_async;
use prost::Message as ProstMessage;
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
use plexspaces_proto::node::v1::NodeRegistration;

let (ws_stream, _) = connect_async("ws://127.0.0.1:8080/ws").await?;
let (mut write, mut read) = ws_stream.split();

// Send registration
let reg = WsFrame {
    request_id: "handshake-1".to_string(),
    payload: Some(ws_frame::Payload::NodeRegister(NodeRegistration {
        node_id: "my-thin-node".to_string(),
        ..Default::default()
    })),
};
write.send(Message::Binary(reg.encode_to_vec().into())).await?;

// Receive ack
let msg = read.next().await.unwrap()?;
let ack = WsFrame::decode(msg.into_data().as_ref())?;
// ack.request_id == "handshake-1"
// ack.payload == Some(NodeRegisterAck { success: true, assigned_node_id: "thin:<tenant>:my-thin-node" })
```

## Node Ping and Resource Hints

Thin nodes can query a server node's live resource state with a `PingRequest`:

```
Client                              Server
  │── WsFrame{node_ping: PingRequest} ─────►│
  │◄─ WsFrame{node_ping_response: PingResponse} │
```

The `PingResponse` (proto field 9) carries a `NodeResourceHints` embedded message:

```protobuf
message NodeResourceHints {
  float  cpu_percent         = 1;  // 0–100; 0 = unavailable
  uint64 memory_available_mb = 2;  // MiB available
  uint32 available_cores     = 3;  // hardware_concurrency
}

message PingResponse {
  string            request_id        = 1;
  string            node_id           = 2;
  // ... other fields ...
  NodeResourceHints resources         = 9;
}
```

The server populates `resources` in real-time via `sysinfo` (CPU usage, available memory) and `std::thread::available_parallelism` (logical CPU count).

Thin nodes that want to advertise their own capabilities at connect time can include them in `NodeRegistration.resource_hints` (field 11):

```protobuf
message NodeRegistration {
  // ...
  NodeRole          node_role         = 10;
  NodeResourceHints resource_hints    = 11;  // startup estimate from thin nodes
}
```

## TypeScript WsThinClient SDK

The `@plexspaces/sdk` package ships a zero-dependency `WsThinClient` for browser and Node.js 22+ environments. All wire encoding is hand-rolled (no protobufjs, no grpc-web dependency).

### Stable Node IDs

By default `WsThinClient` generates a random ULID for `nodeId`. For applications
where virtual actors need to route messages to the same thin node reliably across
page refreshes (e.g. a chat client where messages should reach `alice` no matter
when she refreshes), pass a **deterministic node ID** derived from the user
identity:

```typescript
// Stable convention: "<username>.io"
// Same client id every session → the node assigns the same `thin:<tenant>:alice.io`, which is
// stable inside the tenant, so virtual actor routes to alice's thin node reliably.
const client = new WsThinClient({ wsUrl, nodeId: `${username}.io`, namespace });
```

With authentication on, a reconnect by the SAME user (the `sub` of the token) replaces the
old session: the node ends the old session (close frame 1008, "session replaced"), waits until
it is closed and unregistered (at most 40 seconds: the longest close plus a margin), then acks the new one, so no retry is
needed. A different user of the tenant, and any reconnect with authentication off (there is no
user to tell the owner from a stranger), is refused with the duplicate error while the old
session is alive; a session that stopped heartbeating is ended by the node's reaper (close frame
1008, "stale session") within its timeout plus one 60 second scan. For those cases wait briefly
and retry:

```typescript
try {
  await client.connect();
} catch (e) {
  if ((e as Error).message.includes('already registered')) {
    await new Promise(r => setTimeout(r, 1000));
    client = new WsThinClient(opts);
    await client.connect();
  }
}
```

### Quick Start

```typescript
import { WsThinClient, ThinClientOptions } from '@plexspaces/sdk';

const client = new WsThinClient({
  wsUrl: 'ws://localhost:8091/ws',
  jwtToken: 'eyJ...',     // optional
  nodeId: 'alice.io',     // stable: same node_id across page refreshes
  tenant: 'my-tenant',
  namespace: 'default',
});

// Connect and register as a thin node
const nodeId = await client.connect();
console.log('assigned node_id:', nodeId);  // the node's id: thin:<tenant>:<nodeId you sent>

// Fire-and-forget tell
await client.tell('MyActor//MyActorType::default@<leaderNodeId>', 'my_op', { key: 'value' });

// Request-reply ask (5s timeout)
const reply = await client.ask('MyActor//MyActorType::default@<leaderNodeId>', 'get_state', {});

// Subscribe to incoming messages (server → thin node)
client.onMessage((actorId, msgType, payload) => {
  console.log(`${msgType} from ${actorId}:`, payload);
});

// Query node resource stats
const ping = await client.pingNode(nodeId);
console.log(`CPU: ${ping.cpuPercent}%, RAM: ${ping.memoryAvailableMb}MB, cores: ${ping.availableCores}`);

// Build a canonical actor ID scoped to this thin node
const myId = client.localActorId('alice', 'ChatClient', 'chat');

await client.disconnect();
```

### Interface

```typescript
interface ThinClientOptions {
  wsUrl: string;           // "ws://host:port/ws"
  jwtToken?: string;       // appended as ?token=<jwt> if present
  nodeId?: string;         // ULID preferred; server assigns one if omitted
  tenant?: string;
  namespace?: string;
}

interface ThinNodePingResult {
  success: boolean;
  nodeId: string;
  cpuPercent: number;
  memoryAvailableMb: number;
  availableCores: number;
}

class WsThinClient {
  static newUlid(): string;                               // 26-char Crockford ULID
  constructor(opts: ThinClientOptions);
  connect(): Promise<string>;                             // returns assigned node_id
  tell(actorId: string, msgType: string, payload: unknown): Promise<void>;
  ask(actorId: string, msgType: string, payload: unknown, timeoutMs?: number): Promise<unknown>;
  onMessage(handler: (actorId: string, msgType: string, payload: unknown) => void): void;
  pingNode(targetNodeId: string): Promise<ThinNodePingResult>;
  heartbeat(): Promise<void>;
  localActorId(name: string, type: string, namespace?: string): string;
  get nodeId(): string;
  disconnect(): Promise<void>;
}
```

### Wire Protocol Details

| Direction | Frame field | WsFrame oneof | Payload type |
|-----------|-------------|----------------|--------------|
| client→server | `node_register` | field 20 | `NodeRegistration` |
| server→client | `node_register_ack` | field 21 | `WsNodeRegisterAck` |
| client→server | `tell` | field 10 | `SendMessageRequest` |
| server→client | `tell_response` | field 11 | `SendMessageResponse` |
| client→server | `ask` | field 12 | `AskReplyRequest` |
| server→client | `ask_response` | field 13 | `AskReplyResponse` |
| client→server | `heartbeat` | field 24 | `SendHeartbeatRequest` |
| server→client | `heartbeat_ack` | field 25 | `SendHeartbeatResponse` |
| client→server | `node_ping` | field 22 | `PingRequest` |
| server→client | `node_ping_response` | field 23 | `PingResponse` |
| client→server | `metrics_request` | field 26 | `GetMetricsRequest` |
| server→client | `metrics_response` | field 27 | `NodeMetrics` |
| server→client | `error` | field 30 | `WsError` |

The `WsThinClient` auto-heartbeats every 25 seconds to keep the session alive.

### Thin clients per language

- **TypeScript**: `sdks/typescript/src/ws_thin_client.ts`, the reference. Its `pingNode(targetNodeId)` pings the node the session is connected to: the server answers a `node_ping` with its own resource hints whatever node id is given, and the target only appears in the timeout message.
- **Rust**: `sdks/rust/plexspaces-sdk/src/ws_thin_client.rs`, implemented over `tokio-tungstenite` with the prost `WsFrame` types (`connect`, `tell`, `ask`, `on_message`, `ping_server`, `heartbeat`, `disconnect`; one reader and one writer task, pending asks fail when the session ends). It is tested against an in-process server speaking the frames above.
- **Go** (`sdks/go/plexspaces/ws_thin_client.go`, not built for TinyGo WASM): `NewWsThinClient`, `Connect`, `Tell`, `Ask`, `OnMessage`, `PingServer`, `Heartbeat`, `Disconnect`; frames are the generated `WsFrame` types (`make proto-go`), over `coder/websocket` (context-aware reads/writes, so timeouts and cancellation need no extra plumbing; gorilla would need manual deadlines). One reader goroutine resolves pending asks by request id; writes are serialized by a mutex.
- **Python** (`sdks/python/plexspaces/ws_thin_client.py`): asyncio client over `websockets` with the betterproto `WsFrame` types; install the optional extra `plexspaces[ws]` (WASM guests never import it). Same design as the Rust client: one reader task, pending futures removed on answer, timeout and session end.
- Go and Python request ids are ULIDs from a small in-file generator (no new dependency); all three native clients share the scenarios of the Rust tests (registration, refused registration, ask, error frame, timeout, pushed tell, ping, session end).

## Examples

| Example | What it demonstrates |
|---------|----------------------|
| [`examples/typescript/apps/ws_chat_room`](../examples/typescript/apps/ws_chat_room/) | Multi-tab browser chat; browser tabs as thin nodes; ChatRoomActor fan-out via `host.send()` |
| [`examples/typescript/apps/mersenne_prime`](../examples/typescript/apps/mersenne_prime/) | SETI@home-style computation; browsers as workers; Lucas-Lehmer BigInt via Web Worker |

## References

- [Architecture](architecture.md) — transport layer overview
- [Detailed Design](detailed-design.md#websocket-transport) — WsRegistry, WsTransportClient internals
- [Getting Started](getting-started.md) — quick start guide
- [Security](security.md) — JWT auth and tenant isolation
