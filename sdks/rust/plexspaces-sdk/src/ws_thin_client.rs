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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use plexspaces_ws_session::{
    connect, heartbeat_frame, start, Request, RequestError, RequestHandler, SessionHandle, SessionRequest,
    WsPendingAsks,
};
use plexspaces_proto::actor::v1::{AskReplyRequest, AskReplyResponse, SendMessageRequest};
use plexspaces_proto::node::v1::PingRequest;
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
use prost::Message as _;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// The node at the other end of the session: asks are filed under it.
const PEER: &str = "server";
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
    /// The tenant of the session. The server takes it from the token, or with authentication
    /// off from the `x-tenant-id` upgrade header this client sends (empty: the node's no-auth
    /// default tenant). Also sent as `capabilities["tenant"]` for information.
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

/// A message the server delivers to this thin node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    /// Canonical id of the actor the message is addressed to.
    pub actor_id: String,
    /// The message type the sender set.
    pub message_type: String,
    /// The payload bytes, as sent (JSON, protobuf, anything).
    pub payload: Vec<u8>,
    /// Whether the sender waits for an answer: the handler's reply goes back as the ask reply.
    pub is_ask: bool,
}

/// What the handler returns: the reply bytes of an ask, or `None` for a tell. An `Err` answers
/// an ask with that error.
type HandlerResult = Result<Option<Vec<u8>>>;

type Handler = Arc<
    dyn Fn(Incoming) -> std::pin::Pin<Box<dyn std::future::Future<Output = HandlerResult> + Send>>
        + Send
        + Sync,
>;

/// Waiters of the pings in flight, by request id.
#[derive(Default)]
struct Pending {
    pings: HashMap<String, oneshot::Sender<Result<ThinNodePingResult>>>,
}

impl Pending {
    /// Fails every waiter: the session is gone.
    fn fail_all(&mut self, reason: &str) {
        for (_, waiter) in self.pings.drain() {
            let _ = waiter.send(Err(anyhow!("{reason}")));
        }
    }
}

/// State shared between the client handle and its reader task.
struct Shared {
    pending: Mutex<Pending>,
    /// The asks in flight; the same correlation the node uses (`plexspaces-ws-session`).
    asks: WsPendingAsks,
    /// Set when the session ended: a new request fails at once instead of waiting for its timeout.
    closed: AtomicBool,
    handler: Mutex<Option<Handler>>,
}

impl Shared {
    /// Ends the session's waiters: every ask and ping in flight fails with `reason`, new ones fail.
    fn close(&self, reason: &str) {
        self.closed.store(true, Ordering::Release);
        self.asks.cancel_for_node(PEER, reason);
        self.pending().fail_all(reason);
    }

    /// Resolves the waiter of a ping from its answer, or of its error frame. The session routes
    /// everything else (tells, asks, ask answers) itself.
    fn answer_ping(&self, frame: WsFrame) {
        match frame.payload {
            Some(ws_frame::Payload::NodePingResponse(response)) => {
                let id = if response.request_id.is_empty() {
                    frame.request_id
                } else {
                    response.request_id.clone()
                };
                let waiter = self.pending().pings.remove(&id);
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
            Some(ws_frame::Payload::Error(error)) => {
                let waiter = self.pending().pings.remove(&error.request_id);
                if let Some(waiter) = waiter {
                    let _ = waiter.send(Err(anyhow!("server error {}: {}", error.code, error.message)));
                }
            }
            _ => {}
        }
    }

    /// The pending map; a poisoned lock still holds consistent data (no code panics inside it).
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn handler(&self) -> Option<Handler> {
        self.handler.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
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
    outgoing: mpsc::Sender<Vec<u8>>,
    /// Ends the session gracefully on `disconnect`.
    session: Option<SessionHandle>,
    shared: Arc<Shared>,
    /// The session loop (reader, heartbeat, writer and handler teardown).
    runner: Option<JoinHandle<()>>,
}

impl WsThinClient {
    /// Connect and complete the NodeRegistration handshake.
    /// Returns the client holding the server-assigned node id.
    pub async fn connect(opts: WsThinClientOptions) -> Result<Self> {
        let connected = connect(&SessionRequest {
            ws_url: &opts.ws_url,
            jwt_token: opts.jwt_token.as_deref(),
            node_id: opts.node_id.as_deref(),
            tenant: &opts.tenant,
            namespace: &opts.namespace,
        })
        .await?;
        let node_id = connected.node_id.clone();

        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending::default()),
            asks: WsPendingAsks::new(),
            closed: AtomicBool::new(false),
            handler: Mutex::new(None),
        });
        let (session, running) = start(connected, Arc::new(ClientHandler(shared.clone())));
        let outgoing = session.sender().clone();
        let runner = {
            let shared = shared.clone();
            tokio::spawn(async move {
                running
                    .run(PEER, &shared.asks, |frame| shared.answer_ping(frame))
                    .await;
                shared.close("WebSocket closed");
            })
        };

        Ok(Self {
            node_id,
            namespace: opts.namespace,
            outgoing,
            session: Some(session),
            shared,
            runner: Some(runner),
        })
    }

    /// Fire-and-forget tell of a JSON payload to a canonical actor ID.
    pub async fn tell(
        &self,
        actor_id: &str,
        msg_type: &str,
        payload: serde_json::Value,
    ) -> Result<()> {
        self.tell_bytes(actor_id, msg_type, serde_json::to_vec(&payload)?)
            .await
    }

    /// Fire-and-forget tell of raw payload bytes (for example a protobuf message) to a canonical
    /// actor ID; the bytes go on the wire unchanged.
    pub async fn tell_bytes(
        &self,
        actor_id: &str,
        msg_type: &str,
        payload: Vec<u8>,
    ) -> Result<()> {
        let frame = WsFrame {
            request_id: ulid::Ulid::new().to_string(),
            payload: Some(ws_frame::Payload::Tell(SendMessageRequest {
                namespace: namespace_of(actor_id)?.to_string(),
                actor_type: actor_id.to_string(),
                message_type: msg_type.to_string(),
                payload,
                ..Default::default()
            })),
        };
        self.send(frame).await
    }

    /// Request-reply ask with a JSON payload. Returns the response payload as JSON; fails as
    /// [`Self::ask_bytes`] does.
    pub async fn ask(
        &self,
        actor_id: &str,
        msg_type: &str,
        payload: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let answer = self
            .ask_bytes(actor_id, msg_type, serde_json::to_vec(&payload)?, timeout)
            .await?;
        Ok(json_of(&answer))
    }

    /// Request-reply ask with raw payload bytes. Returns the response payload bytes; fails when
    /// the server answers with an error, when the session ends, or when `timeout` passes.
    pub async fn ask_bytes(
        &self,
        actor_id: &str,
        msg_type: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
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
                payload,
                timeout: Some(plexspaces_proto::prost_types::Duration {
                    seconds: timeout.as_secs() as i64,
                    nanos: timeout.subsec_nanos() as i32,
                }),
                ..Default::default()
            })),
        };
        let request_id = frame.request_id.clone();
        // Register before the closed check: an ask registered after `close` cancelled the rest
        // sees the flag, one registered before it is cancelled.
        let answered = self.shared.asks.register(PEER.to_string(), request_id.clone());
        if self.shared.closed.load(Ordering::Acquire) {
            self.shared.asks.remove(&request_id);
            bail!("WebSocket closed");
        }
        if let Err(error) = self.send(frame).await {
            self.shared.asks.remove(&request_id);
            return Err(error);
        }
        match tokio::time::timeout(timeout, answered).await {
            Ok(Ok(response)) if response.success => Ok(response.payload),
            Ok(Ok(response)) if response.error_message.is_empty() => bail!("ask failed"),
            Ok(Ok(response)) => bail!("{}", response.error_message),
            Ok(Err(_)) => bail!("WebSocket closed"),
            Err(_) => {
                self.shared.asks.remove(&request_id);
                bail!("ask timeout after {timeout:?} for {actor_id}")
            }
        }
    }

    /// Registers the handler of messages the server delivers to this node, replacing an earlier
    /// one. Messages are handled one at a time, in arrival order; while the handler is busy the
    /// queue fills and the reader waits. An ask is answered with the handler's `Some(bytes)`
    /// (or its error); with no handler it is answered with an error and a tell is dropped.
    pub fn on_message<F, Fut>(&self, handler: F)
    where
        F: Fn(Incoming) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Option<Vec<u8>>>> + Send + 'static,
    {
        *self.shared.handler.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(Arc::new(move |incoming| Box::pin(handler(incoming))));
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
        self.shared.pending().pings.insert(request_id.clone(), answer);
        if self.shared.closed.load(Ordering::Acquire) {
            self.shared.pending().pings.remove(&request_id);
            bail!("WebSocket closed");
        }
        if let Err(error) = self.send(frame).await {
            self.shared.pending().pings.remove(&request_id);
            return Err(error);
        }
        match tokio::time::timeout(PING_TIMEOUT, answered).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("WebSocket closed"),
            Err(_) => {
                self.shared.pending().pings.remove(&request_id);
                bail!("ping timeout")
            }
        }
    }

    /// Send a heartbeat frame to keep the WS session alive.
    pub async fn heartbeat(&self) -> Result<()> {
        self.outgoing
            .send(heartbeat_frame(&self.node_id).encode_to_vec())
            .await
            .map_err(|_| anyhow!("WebSocket closed"))
    }

    /// Disconnect: sends a close frame, waits for the writer to flush it and ends the tasks.
    /// Messages still queued for the handler are dropped unanswered.
    pub async fn disconnect(mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            session.stop();
        }
        if let Some(runner) = self.runner.take() {
            let _ = runner.await;
        }
        self.shared.close("disconnected");
        Ok(())
    }

    async fn send(&self, frame: WsFrame) -> Result<()> {
        self.outgoing
            .send(frame.encode_to_vec())
            .await
            .map_err(|_| anyhow!("WsThinClient: not connected"))
    }
}

impl Drop for WsThinClient {
    fn drop(&mut self) {
        if let Some(runner) = &self.runner {
            runner.abort();
        }
    }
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

/// Runs the registered `on_message` handler for what the server sends.
struct ClientHandler(Arc<Shared>);

#[async_trait::async_trait]
impl RequestHandler for ClientHandler {
    async fn handle(&self, request: Request) -> Result<AskReplyResponse, RequestError> {
        let (incoming, is_ask) = match request {
            Request::Tell(tell) => (
                Incoming {
                    actor_id: tell.actor_type,
                    message_type: tell.message_type,
                    payload: tell.payload,
                    is_ask: false,
                },
                false,
            ),
            Request::Ask(ask) => (
                Incoming {
                    actor_id: ask.actor_type,
                    message_type: ask.message_type,
                    payload: ask.payload,
                    is_ask: true,
                },
                true,
            ),
        };
        let handler = self
            .0
            .handler()
            .ok_or_else(|| RequestError::from("no handler registered on this thin node".to_string()))?;
        let reply = handler(incoming)
            .await
            .map_err(|error| RequestError::from(error.to_string()))?;
        Ok(AskReplyResponse {
            success: is_ask,
            payload: reply.unwrap_or_default(),
            ..Default::default()
        })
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
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    use futures::SinkExt;
    use plexspaces_proto::node::v1::{NodeResourceHints, NodeRole};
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
                let is_heartbeat = matches!(frame.payload, Some(ws_frame::Payload::Heartbeat(_)));
                seen.send(frame).ok();
                if let Some(answer) = answer {
                    socket
                        .send(Message::Binary(answer.encode_to_vec()))
                        .await
                        .unwrap();
                }
                // A heartbeat also makes the server ask the client, to test the reply path.
                if is_heartbeat {
                    let ask = WsFrame {
                        request_id: "server-ask-1".into(),
                        payload: Some(ws_frame::Payload::Ask(AskReplyRequest {
                            request_id: "server-ask-1".into(),
                            actor_type: "me//Client::chat@assigned-1".into(),
                            message_type: "question".into(),
                            payload: vec![0, 159, 255],
                            ..Default::default()
                        })),
                    };
                    socket
                        .send(Message::Binary(ask.encode_to_vec()))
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
    async fn the_upgrade_names_the_tenant_in_the_tenant_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let (tenant, seen) = oneshot::channel();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tenant = Some(tenant);
            let _socket = tokio_tungstenite::accept_hdr_async(
                tcp,
                |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 response| {
                    let value = request.headers().get("x-tenant-id").map(|v| v.to_str().unwrap().to_string());
                    if let Some(tenant) = tenant.take() {
                        tenant.send(value).ok();
                    }
                    Ok(response)
                },
            )
            .await;
        });

        // The server never answers the registration, so connect fails once the socket drops;
        // the header was captured at the upgrade.
        let _ = WsThinClient::connect(options(url)).await;

        assert_eq!(seen.await.unwrap().as_deref(), Some("acme"));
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
        assert!(client.shared.asks.len() == 0);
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
        client.on_message(move |incoming| {
            let delivered = delivered.clone();
            async move {
                delivered.send(incoming).ok();
                Ok(None)
            }
        });

        // The server pushes a tell for each heartbeat, so the handler is set before it.
        client.heartbeat().await.unwrap();

        let tell = tokio::time::timeout(Duration::from_secs(30), received.recv())
            .await
            .expect("the pushed tell must arrive")
            .unwrap();
        assert_eq!(
            tell,
            Incoming {
                actor_id: "me//Client::chat@assigned-1".into(),
                message_type: "notice".into(),
                payload: br#"{"n":1}"#.to_vec(),
                is_ask: false,
            }
        );
    }

    /// The answer to the ask the server pushes after a heartbeat (the tell comes first).
    async fn the_pushed_ask_answer(seen: &mut mpsc::UnboundedReceiver<WsFrame>) -> (String, AskReplyResponse) {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(30), seen.recv())
                .await
                .expect("the ask must be answered")
                .unwrap();
            if let Some(ws_frame::Payload::AskResponse(answer)) = frame.payload {
                return (frame.request_id, answer);
            }
        }
    }

    #[tokio::test]
    async fn an_ask_the_server_pushes_is_answered_with_the_handler_bytes_after_the_earlier_tell() {
        let (url, mut seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();
        let (handled, mut order) = mpsc::unbounded_channel();
        client.on_message(move |incoming| {
            let handled = handled.clone();
            async move {
                handled.send(incoming.message_type.clone()).ok();
                Ok(incoming.is_ask.then_some(incoming.payload))
            }
        });

        client.heartbeat().await.unwrap();

        let (request_id, answer) = the_pushed_ask_answer(&mut seen).await;
        assert_eq!(request_id, "server-ask-1");
        assert!(answer.success);
        assert_eq!(answer.payload, vec![0, 159, 255], "bytes must not be altered");
        assert_eq!(order.recv().await.unwrap(), "notice");
        assert_eq!(order.recv().await.unwrap(), "question");
    }

    #[tokio::test]
    async fn a_handler_error_answers_the_ask_with_its_message() {
        let (url, mut seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();
        client.on_message(|_| async { Err(anyhow!("bad question")) });

        client.heartbeat().await.unwrap();

        let (_, answer) = the_pushed_ask_answer(&mut seen).await;
        assert!(!answer.success);
        assert_eq!(answer.error_message, "bad question");
    }

    #[tokio::test]
    async fn a_panicking_handler_answers_with_an_error_and_keeps_handling() {
        let (url, mut seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();
        client.on_message(|incoming| async move {
            assert!(!incoming.is_ask, "the handler panics on an ask");
            Ok(None)
        });

        client.heartbeat().await.unwrap();
        let (_, first) = the_pushed_ask_answer(&mut seen).await;
        client.heartbeat().await.unwrap();
        let (_, second) = the_pushed_ask_answer(&mut seen).await;

        // The second ask is also answered: the loop survived the first panic.
        assert!(!first.success && !second.success);
        assert!(second.error_message.contains("panicked"));
    }

    #[tokio::test]
    async fn an_ask_after_the_session_ended_fails_at_once() {
        let (url, _seen) = server(OnAsk::Close, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();
        // The server closes on the first ask; the failed ask also proves the session ended.
        let _ = client
            .ask_bytes("me//Client::chat@n1", "x", vec![], Duration::from_secs(30))
            .await;

        let error = client
            .ask_bytes("me//Client::chat@n1", "x", vec![], Duration::from_secs(30))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("closed"), "{error}");
    }

    #[tokio::test]
    async fn an_ask_without_a_handler_is_answered_with_an_error() {
        let (url, mut seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();

        client.heartbeat().await.unwrap();

        let (_, answer) = the_pushed_ask_answer(&mut seen).await;
        assert!(!answer.success);
        assert!(answer.error_message.contains("no handler"));
    }

    #[tokio::test]
    async fn ask_bytes_returns_the_answer_bytes() {
        let (url, _seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();

        let answer = client
            .ask_bytes("me//Client::chat@n1", "ping", vec![1, 2, 3], Duration::from_secs(30))
            .await
            .unwrap();

        assert_eq!(answer, br#"{"echo":"pong"}"#.to_vec());
    }

    #[tokio::test]
    async fn tell_bytes_sends_the_payload_unchanged() {
        let (url, mut seen) = server(OnAsk::Answer, true).await;
        let client = WsThinClient::connect(options(url)).await.unwrap();

        client.tell_bytes("me//Client::chat@n1", "raw", vec![0, 159, 255]).await.unwrap();

        let tell = loop {
            let frame = seen.recv().await.unwrap();
            if let Some(ws_frame::Payload::Tell(tell)) = frame.payload {
                break tell;
            }
        };
        assert_eq!(tell.payload, vec![0, 159, 255]);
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
    fn the_namespace_comes_from_the_canonical_id() {
        assert_eq!(namespace_of(ROOM).unwrap(), "chat");
        assert!(namespace_of("room").is_err());
        assert!(namespace_of("room//T::@node").is_err());
    }
}
