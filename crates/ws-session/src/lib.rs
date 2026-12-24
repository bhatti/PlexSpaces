// SPDX-License-Identifier: AGPL-3.0-or-later
//! The WebSocket session protocol, shared by the node and the thin clients.
//!
//! # Purpose
//! A thin node is a worker that may sit behind a firewall: it accepts no inbound connection and
//! dials ONE WebSocket out to its leader, and everything (tells, asks, replies, heartbeats)
//! rides that session in both directions (`docs/websocket.md`). This crate holds the parts of
//! the protocol that do not need a node, so the embedded node (`plexspaces-node`) and the lean
//! client SDK (`plexspaces-sdk` with `client`) use one implementation:
//!
//! - [`handshake`]: the upgrade request, `node_register` and its ack, the heartbeat frame;
//! - [`pending_asks`]: correlation of the asks in flight with their `AskResponse` frames;
//! - [`frames`]: the frames both ends build the same way;
//! - [`route`]: where a received frame goes;
//! - [`writer`]: the task that owns the send half;
//! - [`inbox`]: the requests the peer sends, handled in order off the reader task;
//! - [`session`]: the loop that ties these together for one live session.
//!
//! Wire format: `proto/plexspaces/v1/transport/websocket.proto`.

pub mod frames;
pub mod handshake;
pub mod inbox;
pub mod pending_asks;
pub mod route;
pub mod session;
pub mod writer;

pub use frames::{ask_response_frame, ping_response_frame, send_error};
pub use session::{start, EndReason, Session, SessionEnd, SessionHandle, IDLE_TIMEOUT};
pub use inbox::{spawn_inbox, Delivery, Inbox, Request, RequestError, RequestHandler, INBOX_CAPACITY};
pub use handshake::{connect, heartbeat_frame, Connected, SessionRequest, HEARTBEAT_INTERVAL};
pub use pending_asks::WsPendingAsks;
pub use route::route_frame;
pub use tokio_tungstenite::tungstenite::Message;
pub use writer::{spawn_writer, Close, Outgoing, CLOSE_TIMEOUT};
