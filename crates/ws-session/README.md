# plexspaces-ws-session

The WebSocket session protocol shared by the node (a thin worker dialling its leader) and the Rust thin client. It links no node crate, so the SDK `client` feature can use it.

## Components

| Module | What it does |
|---|---|
| `handshake` | `connect` opens the session: token in the URL, `x-tenant-id` upgrade header, registration frame, acknowledgement. `heartbeat_frame`, `HEARTBEAT_INTERVAL`. |
| `pending_asks` | `WsPendingAsks`: correlates an ask with its answer by peer and request id; ends the asks of a peer whose session ended. |
| `inbox` | `spawn_inbox`: a bounded queue that runs a `RequestHandler` for peer tells and asks off the reader task. A full queue answers an ask with an overload error and drops a tell; a handler is cut off at the ask timeout and a panic becomes an error reply. |
| `route` | `route_frame`: answers resolve asks, tells and asks go to the inbox, anything else is returned to the caller. |
| `session` | `start` and `Session::run`: the one loop of a live session (reader, heartbeat every 25 s, idle detection after 75 s, bounded close, `NodePing` answers) used by the node's gateway and the Rust client; returns how long the session lasted and why it ended. |
| `writer` | `spawn_writer`: one task owning the socket sink, fed by a bounded queue. |
| `frames` | `ask_response_frame`, `send_error`. |

Teardown order: `run` only ends the I/O; the caller removes the route to the session and then cancels its asks (`cancel_for_node`). Metrics: `ws_session_ended_total`, `ws_inbox_rejected_total`, `ws_handler_failures_total`. Benchmarks: `cargo bench -p plexspaces-ws-session`.

Handlers never run on the reader task: a handler that asks through the same session needs the reader to read its answer.

See [WebSocket transport](../../docs/websocket.md) and [architecture](../../docs/architecture.md).
