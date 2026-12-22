// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// WsThinClient — Rust thin-node WebSocket client.

//! A thin node reaches the cluster over one WebSocket: it cannot accept inbound connections
//! (a browser tab, a device behind NAT), so the node routes tells and asks to it through the
//! session it opened. [`NodeClient`](crate::node_client::NodeClient) is the gRPC counterpart.
//!
//! # Protocol
//! The wire protocol is `proto/plexspaces/v1/transport/websocket.proto`; every binary message
//! is one prost-encoded `WsFrame`, the same frames the TypeScript client
//! (`sdks/typescript/src/ws_thin_client.ts`) speaks.
//!
//! 1. Connect to `ws://{host}:{port}/ws` (the JWT, when given, goes in `?token=`).
//! 2. Send `node_register` (role `NODE_ROLE_THIN`); the first answer is `node_register_ack`
//!    with the node id the session gets.
//! 3. `tell` and `ask` carry the target's canonical id in `actor_type` and the namespace parsed
//!    from it; the payload is JSON bytes. An ask is answered by an `ask_response` with the same
//!    request id, a `WsError` with that id, or its own timeout.
//! 4. A `heartbeat` every 25 s keeps the session alive.
//!
//! # Design decisions
//! - One reader task owns the socket's receive half and resolves pending asks by request id;
//!   one writer task owns the send half, so callers never hold a lock across a socket write.
//! - Pending entries are removed on answer, on timeout and when the session ends (every waiter
//!   then gets an error, never a hang).
//! - The server answers a ping with its own resource hints whatever node id is asked for, so
//!   the method is [`WsThinClient::ping_server`], not a ping of an arbitrary node.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures::{SinkExt, StreamExt};
use plexspaces_proto::actor::v1::{AskReplyRequest, SendMessageRequest};
use plexspaces_proto::node::v1::{
    NodeRegistration, NodeResourceHints, NodeRole, PingRequest, SendHeartbeatRequest,
};
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
use prost::Message as _;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

/// How long registration may take before the connect fails.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(10);
/// Interval of the keep-alive heartbeat.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
/// Longest wait for a ping answer.
const PING_TIMEOUT: Duration = Duration::from_secs(5);

/// Options for connecting a thin node via WebSocket.
#[derive(Debug, Clone)]
pub struct WsThinClientOptions {
    /// WebSocket URL, e.g. "ws://localhost:8091/ws"
    pub ws_url: String,
    /// JWT Bearer token (appended as ?token=<jwt>). None if auth is disabled.
    pub jwt_token: Option<String>,
    /// ULID preferred. Server assigns one if omitted or collision detected.
    pub node_id: Option<String>,
    /// Sent as `capabilities["tenant"]` during registration.
    pub tenant: String,
    /// Sent as `capabilities["namespace"]`; the default namespace of [`WsThinClient::local_actor_id`].
    pub namespace: String,
}

/// Resource hints from a PingResponse (proto fields 9–11 of PingResponse).
/// Maps to the cpu_percent / memory_available_mb / available_cores fields
/// added to proto/plexspaces/v1/node/node.proto.
#[derive(Debug, Clone, PartialEq)]
pub struct ThinNodePingResult {
    /// The node that answered.
    pub node_id: String,
    /// CPU use of the answering node, in percent.
    pub cpu_percent: f32,
    /// Memory the answering node has available, in MB.
    pub memory_available_mb: u64,
    /// Cores the answering node has available.
    pub available_cores: u32,
}

type Handler = Box<dyn Fn(&str, &str, serde_json::Value) + Send + Sync>;

/// Waiters of the requests in flight, by request id.
#[derive(Default)]
struct Pending {
    asks: HashMap<String, oneshot::Sender<Result<serde_json::Value>>>,
    pings: HashMap<String, oneshot::Sender<Result<ThinNodePingResult>>>,
}

impl Pending {
    /// Fails every waiter: the session is gone.
    fn fail_all(&mut self, reason: &str) {
        for (_, waiter) in self.asks.drain() {
            let _ = waiter.send(Err(anyhow!("{reason}")));
        }
        for (_, waiter) in self.pings.drain() {
            let _ = waiter.send(Err(anyhow!("{reason}")));
        }
    }
}

/// State shared between the client handle and its reader task.
struct Shared {
    pending: Mutex<Pending>,
    handler: Mutex<Option<Handler>>,
}

/// WebSocket thin-node client.
///
/// ```no_run
/// # async fn run() -> anyhow::Result<()> {
/// use plexspaces_sdk::{WsThinClient, WsThinClientOptions};
/// let client = WsThinClient::connect(WsThinClientOptions {
///     ws_url: "ws://localhost:8091/ws".into(),
///     jwt_token: None,
///     node_id: None,
///     tenant: "acme".into(),
///     namespace: "chat".into(),
/// })
/// .await?;
/// let room = client.local_actor_id("room", "ChatRoom", "chat");
/// client.tell(&room, "send", serde_json::json!({ "text": "hello" })).await?;
/// client.disconnect().await?;
/// # Ok(()) }
/// ```
pub struct WsThinClient {
    node_id: String,
    namespace: String,
    outgoing: mpsc::UnboundedSender<Message>,
    shared: Arc<Shared>,
    tasks: Vec<JoinHandle<()>>,
}

impl WsThinClient {
    /// Connect and complete the NodeRegistration handshake.
    /// Returns the client holding the server-assigned node id.
    pub async fn connect(opts: WsThinClientOptions) -> Result<Self> {
        let url = url_with_token(&opts.ws_url, opts.jwt_token.as_deref());
        let (socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .context("WebSocket connect failed")?;
        let (mut sink, mut stream) = socket.split();

        let requested_id = opts
            .node_id
            .clone()
            .unwrap_or_else(|| ulid::Ulid::new().to_string());
        sink.send(Message::Binary(
            registration_frame(&requested_id, &opts).encode_to_vec(),
        ))
        .await
        .context("sending the registration failed")?;
        let node_id = tokio::time::timeout(REGISTRATION_TIMEOUT, registration_ack(&mut stream))
            .await
            .map_err(|_| anyhow!("registration timed out"))??;

        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending::default()),
            handler: Mutex::new(None),
        });
        let (outgoing, mut queued) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(message) = queued.recv().await {
                let closing = matches!(message, Message::Close(_));
                if sink.send(message).await.is_err() || closing {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let reader = {
            let shared = shared.clone();
            tokio::spawn(async move {
                while let Some(Ok(message)) = stream.next().await {
                    if let Message::Binary(bytes) = message {
                        dispatch(&shared, &bytes);
                    }
                }
                shared
                    .pending
                    .lock()
                    .expect("pending map")
                    .fail_all("WebSocket closed");
            })
        };
        let heartbeat = {
            let (outgoing, node_id) = (outgoing.clone(), node_id.clone());
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
                tick.tick().await; // the first tick is immediate; the session just registered
                loop {
                    tick.tick().await;
                    if outgoing.send(heartbeat_frame(&node_id)).is_err() {
                        break;
                    }
                }
            })
        };

        Ok(Self {
            node_id,
            namespace: opts.namespace,
            outgoing,
            shared,
            tasks: vec![writer, reader, heartbeat],
        })
    }

    /// Fire-and-forget tell to a canonical actor ID.
    pub async fn tell(
        &self,
        actor_id: &str,
        msg_type: &str,
        payload: serde_json::Value,
    ) -> Result<()> {
        let frame = WsFrame {
            request_id: ulid::Ulid::new().to_string(),
            payload: Some(ws_frame::Payload::Tell(SendMessageRequest {
                namespace: namespace_of(actor_id)?.to_string(),
                actor_type: actor_id.to_string(),
                message_type: msg_type.to_string(),
                payload: serde_json::to_vec(&payload)?,
                ..Default::default()
            })),
        };
        self.send(frame)
    }

    /// Request-reply ask. Returns the response payload as JSON; fails when the server answers
    /// with an error, when the session ends, or when `timeout` passes.
    pub async fn ask(
        &self,
        actor_id: &str,
        msg_type: &str,
        payload: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let request_id = ulid::Ulid::new().to_string();
        let frame = WsFrame {
            request_id: request_id.clone(),
            payload: Some(ws_frame::Payload::Ask(AskReplyRequest {
                request_id: request_id.clone(),
                namespace: namespace_of(actor_id)?.to_string(),
                actor_type: actor_id.to_string(),
                // POST makes the server pass the payload bytes through unchanged.
                http_method: "POST".to_string(),
                message_type: msg_type.to_string(),
                payload: serde_json::to_vec(&payload)?,
                timeout: Some(plexspaces_proto::prost_types::Duration {
                    seconds: timeout.as_secs() as i64,
                    nanos: timeout.subsec_nanos() as i32,
                }),
                ..Default::default()
            })),
        };
        let (answer, answered) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .expect("pending map")
            .asks
            .insert(request_id.clone(), answer);
        if let Err(error) = self.send(frame) {
            self.shared
                .pending
                .lock()
                .expect("pending map")
                .asks
                .remove(&request_id);
            return Err(error);
        }
        match tokio::time::timeout(timeout, answered).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("WebSocket closed"),
            Err(_) => {
                self.shared
                    .pending
                    .lock()
                    .expect("pending map")
                    .asks
                    .remove(&request_id);
                bail!("ask timeout after {timeout:?} for {actor_id}")
            }
        }
    }

    /// Register a handler for incoming tell frames addressed to this thin node. It receives the
    /// target actor id, the message type and the JSON payload; it replaces an earlier handler.
    /// It runs on the reader task, so it must not block.
    pub fn on_message<F>(&self, handler: F)
    where
        F: Fn(&str, &str, serde_json::Value) + Send + Sync + 'static,
    {
        *self.shared.handler.lock().expect("handler") = Some(Box::new(handler));
    }

    /// The server-assigned node_id.
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Build a canonical actor ID on this thin node.
    /// Format: {name}//{type}::{namespace}@{node_id}
    pub fn local_actor_id(&self, name: &str, actor_type: &str, namespace: &str) -> String {
        let namespace = if namespace.is_empty() {
            &self.namespace
        } else {
            namespace
        };
        format!("{}//{actor_type}::{namespace}@{}", name, self.node_id())
    }

    /// Pings the node this session is connected to and returns the resource hints of its answer.
    /// The server answers for itself whatever node id is asked, hence no target argument.
    pub async fn ping_server(&self) -> Result<ThinNodePingResult> {
        let request_id = ulid::Ulid::new().to_string();
        let frame = WsFrame {
            request_id: request_id.clone(),
            payload: Some(ws_frame::Payload::NodePing(PingRequest {
                request_id: request_id.clone(),
                source_node_id: self.node_id.clone(),
                ..Default::default()
            })),
        };
        let (answer, answered) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .expect("pending map")
            .pings
            .insert(request_id.clone(), answer);
        if let Err(error) = self.send(frame) {
            self.shared
                .pending
                .lock()
                .expect("pending map")
                .pings
                .remove(&request_id);
            return Err(error);
        }
        match tokio::time::timeout(PING_TIMEOUT, answered).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("WebSocket closed"),
            Err(_) => {
                self.shared
                    .pending
                    .lock()
                    .expect("pending map")
                    .pings
                    .remove(&request_id);
                bail!("ping timeout")
            }
        }
    }

    /// Send a heartbeat frame to keep the WS session alive.
    pub async fn heartbeat(&self) -> Result<()> {
        self.outgoing
            .send(heartbeat_frame(&self.node_id))
            .map_err(|_| anyhow!("WebSocket closed"))
    }

    /// Disconnect: sends a close frame, waits for the writer to flush it and ends the tasks.
    pub async fn disconnect(mut self) -> Result<()> {
        let _ = self.outgoing.send(Message::Close(None));
        let mut tasks = std::mem::take(&mut self.tasks);
        let writer = tasks.remove(0);
        let _ = writer.await;
        for task in tasks {
            task.abort();
        }
        self.shared
            .pending
            .lock()
            .expect("pending map")
            .fail_all("disconnected");
        Ok(())
    }

    fn send(&self, frame: WsFrame) -> Result<()> {
        self.outgoing
            .send(Message::Binary(frame.encode_to_vec()))
            .map_err(|_| anyhow!("WsThinClient: not connected"))
    }
}

impl Drop for WsThinClient {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// The URL with the token as a query parameter, percent-encoded.
fn url_with_token(url: &str, token: Option<&str>) -> String {
    let Some(token) = token else {
        return url.to_string();
    };
    let mut encoded = String::with_capacity(token.len());
    for byte in token.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}token={encoded}")
}

/// The namespace of a canonical id `{name}//{type}::{namespace}@{node}`.
fn namespace_of(actor_id: &str) -> Result<&str> {
    actor_id
        .split_once("::")
        .and_then(|(_, rest)| rest.rsplit_once('@'))
        .map(|(namespace, _)| namespace)
        .filter(|namespace| !namespace.is_empty())
        .ok_or_else(|| {
            anyhow!("'{actor_id}' is not a canonical actor id (name//type::namespace@node)")
        })
}

fn registration_frame(node_id: &str, opts: &WsThinClientOptions) -> WsFrame {
    let mut capabilities = HashMap::new();
    if !opts.tenant.is_empty() {
        capabilities.insert("tenant".to_string(), opts.tenant.clone());
    }
    if !opts.namespace.is_empty() {
        capabilities.insert("namespace".to_string(), opts.namespace.clone());
    }
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    capabilities.insert("cpu_cores".to_string(), cores.to_string());
    WsFrame {
        request_id: ulid::Ulid::new().to_string(),
        payload: Some(ws_frame::Payload::NodeRegister(NodeRegistration {
            node_id: node_id.to_string(),
            capabilities,
            node_role: NodeRole::NodeRoleThin as i32,
            resource_hints: Some(NodeResourceHints {
                available_cores: cores,
                ..Default::default()
            }),
            ..Default::default()
        })),
    }
}

fn heartbeat_frame(node_id: &str) -> Message {
    let request_id = ulid::Ulid::new().to_string();
    Message::Binary(
        WsFrame {
            request_id: request_id.clone(),
            payload: Some(ws_frame::Payload::Heartbeat(SendHeartbeatRequest {
                request_id,
                node_id: node_id.to_string(),
                capacity: None,
            })),
        }
        .encode_to_vec(),
    )
}

/// Reads frames until the registration answer; returns the node id the session was given.
async fn registration_ack<S>(stream: &mut S) -> Result<String>
where
    S: futures::Stream<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    while let Some(message) = stream.next().await {
        let Message::Binary(bytes) = message.context("WebSocket failed during registration")?
        else {
            continue;
        };
        match WsFrame::decode(bytes.as_slice())
            .context("undecodable frame")?
            .payload
        {
            Some(ws_frame::Payload::NodeRegisterAck(ack)) if ack.success => {
                return Ok(ack.assigned_node_id)
            }
            Some(ws_frame::Payload::NodeRegisterAck(ack)) => {
                bail!("registration failed: {}", ack.error_message)
            }
            Some(ws_frame::Payload::Error(error)) => {
                bail!("registration refused: {} ({})", error.message, error.code)
            }
            _ => {}
        }
    }
    bail!("WebSocket closed during registration")
}

/// Routes one received frame to its waiter or to the message handler; an undecodable or
/// unknown frame is skipped (forward compatible).
fn dispatch(shared: &Shared, bytes: &[u8]) {
    let Ok(frame) = WsFrame::decode(bytes) else {
        return;
    };
    match frame.payload {
        Some(ws_frame::Payload::AskResponse(response)) => {
            let id = if response.request_id.is_empty() {
                &frame.request_id
            } else {
                &response.request_id
            };
            let waiter = shared.pending.lock().expect("pending map").asks.remove(id);
            if let Some(waiter) = waiter {
                let _ = waiter.send(if response.success {
                    Ok(json_of(&response.payload))
                } else if response.error_message.is_empty() {
                    Err(anyhow!("ask failed"))
                } else {
                    Err(anyhow!("{}", response.error_message))
                });
            }
        }
        Some(ws_frame::Payload::NodePingResponse(response)) => {
            let id = if response.request_id.is_empty() {
                &frame.request_id
            } else {
                &response.request_id
            };
            let waiter = shared.pending.lock().expect("pending map").pings.remove(id);
            if let Some(waiter) = waiter {
                let hints = response.resources.unwrap_or_default();
                let _ = waiter.send(Ok(ThinNodePingResult {
                    node_id: response.node_id,
                    cpu_percent: hints.cpu_percent,
                    memory_available_mb: hints.memory_available_mb,
                    available_cores: hints.available_cores,
                }));
            }
        }
        Some(ws_frame::Payload::Tell(incoming)) => {
            if let Some(handler) = shared.handler.lock().expect("handler").as_ref() {
                handler(
                    &incoming.actor_type,
                    &incoming.message_type,
                    json_of(&incoming.payload),
                );
            }
        }
        Some(ws_frame::Payload::Error(error)) => {
            let mut pending = shared.pending.lock().expect("pending map");
            let reason = || anyhow!("server error {}: {}", error.code, error.message);
            if let Some(waiter) = pending.asks.remove(&error.request_id) {
                let _ = waiter.send(Err(reason()));
            } else if let Some(waiter) = pending.pings.remove(&error.request_id) {
                let _ = waiter.send(Err(reason()));
            }
        }
        // Tell and heartbeat acknowledgements and frames this client does not use.
        _ => {}
    }
}

/// A payload as JSON; text that is not JSON stays a string, an empty payload is `null`.
fn json_of(payload: &[u8]) -> serde_json::Value {
    if payload.is_empty() {
        return serde_json::Value::Null;
    }
    serde_json::from_slice(payload).unwrap_or_else(|_| {
        serde_json::Value::String(String::from_utf8_lossy(payload).into_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::actor::v1::AskReplyResponse;
    use plexspaces_proto::node::v1::PingResponse;
    use plexspaces_proto::transport::ws::v1::{WsError, WsNodeRegisterAck};
    use tokio::net::TcpListener;

    const ROOM: &str = "room//ChatRoom::chat@server-node";

    /// What the test server does with the first ask it receives.
    #[derive(Clone, Copy)]
    enum OnAsk {
        Answer,
        Fail,
        Ignore,
        /// Drops the connection without answering.
        Close,
    }

    /// A one-session server speaking the thin-node protocol. Frames it receives come back on
    /// the returned channel; it pushes one incoming tell for every heartbeat it receives.
    async fn server(on_ask: OnAsk, accept: bool) -> (String, mpsc::UnboundedReceiver<WsFrame>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let (seen, seen_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(Message::Binary(bytes))) = socket.next().await {
                let frame = WsFrame::decode(bytes.as_slice()).unwrap();
                let reply = |payload| WsFrame {
                    request_id: frame.request_id.clone(),
                    payload: Some(payload),
                };
                let answer = match frame.payload.clone() {
                    Some(ws_frame::Payload::NodeRegister(_)) => Some(reply(
                        ws_frame::Payload::NodeRegisterAck(WsNodeRegisterAck {
                            success: accept,
                            assigned_node_id: "assigned-1".into(),
                            error_message: if accept { String::new() } else { "full".into() },
                        }),
                    )),
                    Some(ws_frame::Payload::Ask(ask)) => match on_ask {
                        OnAsk::Answer => {
                            Some(reply(ws_frame::Payload::AskResponse(AskReplyResponse {
                                request_id: ask.request_id,
                                success: true,
                                payload: br#"{"echo":"pong"}"#.to_vec(),
                                ..Default::default()
                            })))
                        }
                        OnAsk::Fail => Some(reply(ws_frame::Payload::Error(WsError {
                            request_id: ask.request_id,
                            code: 5,
                            message: "no such actor".into(),
                        }))),
                        OnAsk::Ignore => None,
                        OnAsk::Close => return,
                    },
                    Some(ws_frame::Payload::Heartbeat(_)) => {
                        Some(reply(ws_frame::Payload::Tell(SendMessageRequest {
                            actor_type: "me//Client::chat@assigned-1".into(),
                            message_type: "notice".into(),
                            payload: br#"{"n":1}"#.to_vec(),
                            ..Default::default()
                        })))
                    }
                    Some(ws_frame::Payload::NodePing(ping)) => {
                        Some(reply(ws_frame::Payload::NodePingResponse(PingResponse {
                            request_id: ping.request_id,
                            node_id: "server-node".into(),
                            resources: Some(NodeResourceHints {
                                cpu_percent: 12.5,
                                memory_available_mb: 2048,
                                available_cores: 8,
                            }),
                            ..Default::default()
                        })))
                    }
                    _ => None,
                };
                seen.send(frame).ok();
                if let Some(answer) = answer {
                    socket
                        .send(Message::Binary(answer.encode_to_vec()))
                        .await
                        .unwrap();
                }
            }
        });
        (url, seen_rx)
    }

    fn options(url: String) -> WsThinClientOptions {
        WsThinClientOptions {
            ws_url: url,
            jwt_token: None,
            node_id: None,
            tenant: "acme".into(),
            namespace: "chat".into(),
        }
    }

    #[tokio::test]
    async fn connect_registers_as_a_thin_node_and_takes_the_assigned_id() {
        let (url, mut seen) = server(OnAsk::Answer, true).await;

        let client = WsThinClient::connect(options(url)).await.unwrap();

        assert_eq!(client.node_id(), "assigned-1");
        let Some(ws_frame::Payload::NodeRegister(registration)) =
            seen.recv().await.unwrap().payload
        else {
            panic!("the first frame must be the registration");
        };
        assert_eq!(registration.node_role, NodeRole::NodeRoleThin as i32);
        assert_eq!(registration.capabilities["tenant"], "acme");
        assert_eq!(registration.capabilities["namespace"], "chat");
        assert_eq!(
            client.local_actor_id("me", "Client", ""),
            "me//Client::chat@assigned-1"
        );
    }

    #[tokio::test]
    async fn a_refused_registration_fails_the_connect_with_the_reason() {
        let (url, _seen) = server(OnAsk::Answer, false).await;

        let error = WsThinClient::connect(options(url))
            .await
            .err()
            .unwrap()
            .to_string();

        assert!(error.contains("registration failed: full"), "{error}");
    }

    #[tokio::test]
    async fn an_ask_returns_the_json_of_its_answer_and_carries_the_routing_fields() {
        let (url, mut seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();

        let reply = client
            .ask(
                ROOM,
                "ping",
                serde_json::json!({ "n": 1 }),
                Duration::from_secs(5),
            )
            .await
            .unwrap();

        assert_eq!(reply, serde_json::json!({ "echo": "pong" }));
        seen.recv().await.unwrap(); // the registration
        let Some(ws_frame::Payload::Ask(ask)) = seen.recv().await.unwrap().payload else {
            panic!("an ask frame");
        };
        assert_eq!(
            (
                ask.namespace.as_str(),
                ask.actor_type.as_str(),
                ask.message_type.as_str()
            ),
            ("chat", ROOM, "ping")
        );
        assert_eq!(ask.http_method, "POST");
        assert_eq!(ask.payload, br#"{"n":1}"#);
    }

    #[tokio::test]
    async fn an_error_frame_fails_the_ask_it_names() {
        let (url, _seen) = server(OnAsk::Fail, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();

        let error = client
            .ask(ROOM, "ping", serde_json::json!({}), Duration::from_secs(5))
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("server error 5: no such actor"), "{error}");
    }

    #[tokio::test]
    async fn an_ask_nobody_answers_times_out_and_leaves_nothing_pending() {
        let (url, _seen) = server(OnAsk::Ignore, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();
        // Pause only after the real WebSocket handshake: a paused clock
        // auto-advances while connect waits on socket I/O and would fire the
        // registration timeout early.
        tokio::time::pause();

        let error = client
            .ask(ROOM, "ping", serde_json::json!({}), Duration::from_secs(2))
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("ask timeout"), "{error}");
        assert!(client.shared.pending.lock().unwrap().asks.is_empty());
    }

    #[tokio::test]
    async fn an_ask_to_an_id_that_is_not_canonical_is_refused_before_sending() {
        let (url, _seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();

        let error = client
            .ask(
                "room",
                "ping",
                serde_json::json!({}),
                Duration::from_secs(1),
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("not a canonical actor id"), "{error}");
    }

    #[tokio::test]
    async fn a_tell_the_server_pushes_reaches_the_handler() {
        let (url, _seen) = server(OnAsk::Answer, true).await;
        let (delivered, mut received) = mpsc::unbounded_channel();
        let client = WsThinClient::connect(options(url)).await.unwrap();
        client.on_message(move |actor, kind, payload| {
            delivered
                .send((actor.to_string(), kind.to_string(), payload))
                .ok();
        });

        // The server pushes a tell for each heartbeat, so the handler is set before it.
        client.heartbeat().await.unwrap();

        let (actor, kind, payload) = tokio::time::timeout(Duration::from_secs(30), received.recv())
            .await
            .expect("the pushed tell must arrive")
            .unwrap();
        assert_eq!(
            (actor.as_str(), kind.as_str()),
            ("me//Client::chat@assigned-1", "notice")
        );
        assert_eq!(payload, serde_json::json!({ "n": 1 }));
    }

    #[tokio::test]
    async fn ping_server_returns_the_resource_hints() {
        let (url, _seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();

        let result = client.ping_server().await.unwrap();

        assert_eq!(
            result,
            ThinNodePingResult {
                node_id: "server-node".into(),
                cpu_percent: 12.5,
                memory_available_mb: 2048,
                available_cores: 8,
            }
        );
    }

    #[tokio::test]
    async fn a_session_that_ends_fails_the_asks_in_flight() {
        let (url, _seen) = server(OnAsk::Close, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();

        let error = client
            .ask(ROOM, "ping", serde_json::json!({}), Duration::from_secs(30))
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(error, "WebSocket closed");
    }

    #[test]
    fn the_token_is_percent_encoded_into_the_query() {
        assert_eq!(url_with_token("ws://h/ws", None), "ws://h/ws");
        assert_eq!(
            url_with_token("ws://h/ws", Some("a.b-c_d")),
            "ws://h/ws?token=a.b-c_d"
        );
        assert_eq!(
            url_with_token("ws://h/ws?x=1", Some("a b+")),
            "ws://h/ws?x=1&token=a%20b%2B"
        );
    }

    #[test]
    fn the_namespace_comes_from_the_canonical_id() {
        assert_eq!(namespace_of(ROOM).unwrap(), "chat");
        assert!(namespace_of("room").is_err());
        assert!(namespace_of("room//T::@node").is_err());
    }
}
