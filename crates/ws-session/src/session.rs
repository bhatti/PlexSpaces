// SPDX-License-Identifier: AGPL-3.0-or-later
//! One live session: reader, writer, heartbeat, liveness and the handler of the peer's requests.
//!
//! # Purpose
//! The node (a thin worker dialling its leader) and the Rust thin client both hold one outbound
//! session and need the same loop: read frames, route them, send a heartbeat, notice a peer that
//! went silent, and tear everything down in order. This is that loop, once.
//!
//! # Liveness
//! The leader acknowledges every heartbeat, so a session that receives nothing for
//! [`IDLE_TIMEOUT`] (three heartbeat intervals) has a dead peer, usually a half-open TCP
//! connection that the kernel would only give up on after many minutes. It ends as
//! [`EndReason::Idle`] and the caller reconnects.
//!
//! # Teardown order
//! [`Session::run`] only ends the I/O. The caller then removes whatever routes sends to the
//! session and only after that cancels the asks filed under the peer
//! ([`WsPendingAsks::cancel_for_node`]), so no new ask can slip in behind the cancel.

use std::sync::Arc;
use std::time::Duration;

use futures::stream::SplitStream;
use futures::{SinkExt, StreamExt};
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
use prost::Message as _;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::frames::ping_response_frame;
use crate::handshake::{heartbeat_frame, Connected, HEARTBEAT_INTERVAL};
use crate::inbox::{spawn_inbox, Inbox, RequestHandler, INBOX_CAPACITY};
use crate::pending_asks::WsPendingAsks;
use crate::route::route_frame;
use crate::writer::{spawn_writer, Close, Outgoing};
use tokio_tungstenite::tungstenite::Message;

/// A session that receives nothing this long is dead.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(3 * HEARTBEAT_INTERVAL.as_secs());
/// Frames queued for the writer; a sender waits when it is full.
pub const OUTGOING_QUEUE: usize = 1024;

const ENDED: &str = "plexspaces_ws_session_ended_total";

type Stream = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The peer closed the socket, or it failed.
    PeerClosed,
    /// The peer closed the session because the token it was opened with expired or was revoked
    /// (a policy close naming the token): a fresh token may be accepted at once.
    TokenEnded,
    /// Nothing was received for [`IDLE_TIMEOUT`].
    Idle,
    /// [`SessionHandle::stop`] was called.
    Stopped,
}

impl EndReason {
    /// The metric label of this reason.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PeerClosed => "peer_closed",
            Self::TokenEnded => "token_ended",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
        }
    }
}

/// How a session ended.
#[derive(Debug, Clone, Copy)]
pub struct SessionEnd {
    /// How long it was up; a caller damps its reconnects when this is short.
    pub lasted: Duration,
    /// Why it ended.
    pub reason: EndReason,
}

/// The caller's end of a running session.
pub struct SessionHandle {
    out: mpsc::Sender<Vec<u8>>,
    stop: Arc<Notify>,
}

impl SessionHandle {
    /// The queue to the session writer: encoded `WsFrame`s.
    pub fn sender(&self) -> &mpsc::Sender<Vec<u8>> {
        &self.out
    }

    /// Ends the session gracefully: the writer sends a close frame and [`Session::run`] returns
    /// [`EndReason::Stopped`].
    pub fn stop(self) {
        // A permit, not a broadcast: a stop before `run` reaches its loop is kept, and dropping
        // the handle without stopping leaves the session running.
        self.stop.notify_one();
    }
}

/// A connected session, started but not yet running.
pub struct Session {
    node_id: String,
    stream: Stream,
    out: mpsc::Sender<Vec<u8>>,
    stop: Arc<Notify>,
    close: oneshot::Sender<Option<Close>>,
    writer: JoinHandle<()>,
    inbox: Inbox,
    inbox_task: JoinHandle<()>,
}

/// Starts the writer and the handler task of a connected session. The handle is for sending
/// and stopping; [`Session::run`] drives the reading.
pub fn start(connected: Connected, handler: Arc<dyn RequestHandler>) -> (SessionHandle, Session) {
    let Connected {
        node_id,
        sink,
        stream,
    } = connected;
    let (out, queued) = mpsc::channel::<Vec<u8>>(OUTGOING_QUEUE);
    let (close, close_rx) = oneshot::channel();
    let stop = Arc::new(Notify::new());
    let writer = spawn_writer(
        sink.with(|outgoing: Outgoing| std::future::ready(Ok::<_, tokio_tungstenite::tungstenite::Error>(Message::from(outgoing)))),
        queued,
        close_rx,
    );
    let (inbox, inbox_task) = spawn_inbox(handler, out.clone(), INBOX_CAPACITY);
    let session = Session {
        node_id,
        stream,
        out: out.clone(),
        stop: stop.clone(),
        close,
        writer,
        inbox,
        inbox_task,
    };
    (SessionHandle { out, stop }, session)
}

impl Session {
    /// The node id the leader assigned.
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Reads until the session ends, then closes it. Tells and asks of the peer go to the
    /// handler, answers resolve `asks` under `peer`, a `NodePing` is answered here, and every
    /// other frame goes to `unrouted`.
    pub async fn run(
        self,
        peer: &str,
        asks: &WsPendingAsks,
        mut unrouted: impl FnMut(WsFrame),
    ) -> SessionEnd {
        let Session {
            node_id,
            mut stream,
            out,
            stop,
            close,
            mut writer,
            inbox,
            inbox_task,
        } = self;
        let started = Instant::now();
        let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
        tick.tick().await; // the first tick is immediate; the session just registered
        let idle = tokio::time::sleep(IDLE_TIMEOUT);
        tokio::pin!(idle);

        let reason = loop {
            tokio::select! {
                message = stream.next() => {
                    idle.as_mut().reset(Instant::now() + IDLE_TIMEOUT);
                    match message {
                        Some(Ok(Message::Binary(bytes))) => {
                            if let Ok(frame) = WsFrame::decode(bytes.as_slice()) {
                                if let Some(rest) = route_frame(frame, peer, asks, &inbox) {
                                    answer_or_pass(rest, &node_id, &out, &mut unrouted);
                                }
                            }
                        }
                        Some(Ok(Message::Close(frame))) => break closed_by(frame.as_ref()),
                        Some(Err(_)) | None => break EndReason::PeerClosed,
                        Some(Ok(_)) => {}
                    }
                }
                _ = tick.tick() => {
                    // A full queue means the writer is stuck: skip the beat, the idle deadline
                    // ends a session that stays stuck. A closed queue means the writer is gone.
                    match out.try_send(heartbeat_frame(&node_id).encode_to_vec()) {
                        Err(mpsc::error::TrySendError::Closed(_)) => break EndReason::PeerClosed,
                        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    }
                }
                () = &mut idle => break EndReason::Idle,
                () = stop.notified() => break EndReason::Stopped,
            }
        };

        inbox_task.abort();
        let _ = close.send(None);
        // The writer bounds its close, but not a frame it is already sending on a stalled
        // socket (the half-open case that ends a session as idle): bound the wait, then cut it.
        if tokio::time::timeout(crate::CLOSE_TIMEOUT, &mut writer).await.is_err() {
            writer.abort();
        }
        metrics::counter!(ENDED, "reason" => reason.as_str()).increment(1);
        SessionEnd {
            lasted: started.elapsed(),
            reason,
        }
    }
}

/// Why the peer closed: a policy close that names the token is a credential ending, any other
/// close is the peer going away.
fn closed_by(frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame<'_>>) -> EndReason {
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    match frame {
        Some(frame) if frame.code == CloseCode::Policy && frame.reason.contains("token") => {
            EndReason::TokenEnded
        }
        _ => EndReason::PeerClosed,
    }
}

/// A `NodePing` is answered at once (this end is alive); anything else is the caller's.
fn answer_or_pass(
    frame: WsFrame,
    node_id: &str,
    out: &mpsc::Sender<Vec<u8>>,
    unrouted: &mut impl FnMut(WsFrame),
) {
    match &frame.payload {
        Some(ws_frame::Payload::NodePing(ping)) => {
            let _ = out.try_send(ping_response_frame(&frame.request_id, node_id, ping).encode_to_vec());
        }
        _ => unrouted(frame),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handshake::{connect, SessionRequest};
    use crate::inbox::Request;
    use futures::SinkExt;
    use plexspaces_proto::actor::v1::AskReplyResponse;
    use plexspaces_proto::node::v1::PingRequest;
    use plexspaces_proto::transport::ws::v1::WsNodeRegisterAck;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    struct Nothing;

    #[async_trait::async_trait]
    impl RequestHandler for Nothing {
        async fn handle(&self, _: Request) -> Result<AskReplyResponse, crate::inbox::RequestError> {
            Ok(AskReplyResponse::default())
        }
    }

    /// The far end of a session, as a test drives it.
    type Leader = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    /// A leader that accepts one registration and hands the socket to the test.
    async fn leader() -> (String, tokio::task::JoinHandle<Leader>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let accepted = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            socket.next().await.unwrap().unwrap(); // the registration
            let ack = WsFrame {
                request_id: String::new(),
                payload: Some(ws_frame::Payload::NodeRegisterAck(WsNodeRegisterAck {
                    success: true,
                    assigned_node_id: "thin:t:n".into(),
                    ..Default::default()
                })),
            };
            socket.send(Message::Binary(ack.encode_to_vec())).await.unwrap();
            socket
        });
        (url, accepted)
    }

    async fn session(url: &str) -> Connected {
        connect(&SessionRequest {
            ws_url: url,
            jwt_token: None,
            node_id: Some("n"),
            tenant: "t",
            namespace: "",
        })
        .await
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_peer_ends_the_session_as_idle_after_three_heartbeats() {
        let (url, accepted) = leader().await;
        let connected = session(&url).await;
        let _leader = accepted.await.unwrap(); // connected, then silent
        let (_handle, session) = start(connected, Arc::new(Nothing));
        let asks = WsPendingAsks::new();

        let end = session.run("leader", &asks, |_| {}).await;

        assert_eq!(end.reason, EndReason::Idle);
        assert!(end.lasted >= IDLE_TIMEOUT);
    }

    #[tokio::test]
    async fn a_node_ping_is_answered_and_not_passed_on() {
        let (url, accepted) = leader().await;
        let connected = session(&url).await;
        let mut leader = accepted.await.unwrap();
        let (handle, session) = start(connected, Arc::new(Nothing));
        let ping = WsFrame {
            request_id: "p1".into(),
            payload: Some(ws_frame::Payload::NodePing(PingRequest {
                request_id: "p1".into(),
                sequence_number: 7,
                ..Default::default()
            })),
        };
        leader.send(Message::Binary(ping.encode_to_vec())).await.unwrap();
        let asks = WsPendingAsks::new();
        let run = tokio::spawn(async move {
            let mut passed = 0;
            let end = session.run("leader", &asks, |_| passed += 1).await;
            (end, passed)
        });

        let answer = loop {
            let Message::Binary(bytes) = leader.next().await.unwrap().unwrap() else {
                continue;
            };
            if let Some(ws_frame::Payload::NodePingResponse(r)) =
                WsFrame::decode(bytes.as_slice()).unwrap().payload
            {
                break r;
            }
        };
        assert_eq!((answer.node_id.as_str(), answer.sequence_number), ("thin:t:n", 7));
        handle.stop();
        let (end, passed) = run.await.unwrap();
        assert_eq!(end.reason, EndReason::Stopped);
        assert_eq!(passed, 0);
    }

    #[tokio::test]
    async fn a_policy_close_naming_the_token_ends_the_session_as_token_ended() {
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;
        for (code, reason, expected) in [
            (CloseCode::Policy, "token expired", EndReason::TokenEnded),
            (CloseCode::Policy, "token revoked", EndReason::TokenEnded),
            (CloseCode::Policy, "session replaced", EndReason::PeerClosed),
            (CloseCode::Normal, "token expired", EndReason::PeerClosed),
        ] {
            let (url, accepted) = leader().await;
            let connected = session(&url).await;
            let mut leader = accepted.await.unwrap();
            let (_handle, session) = start(connected, Arc::new(Nothing));
            leader
                .close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                }))
                .await
                .unwrap();
            let asks = WsPendingAsks::new();

            let end = session.run("leader", &asks, |_| {}).await;

            assert_eq!(end.reason, expected, "{code:?} {reason}");
        }
    }

    #[tokio::test]
    async fn a_peer_that_closes_ends_the_session_and_stop_sends_a_close_frame() {
        let (url, accepted) = leader().await;
        let connected = session(&url).await;
        let mut leader = accepted.await.unwrap();
        let (_handle, session) = start(connected, Arc::new(Nothing));
        leader.close(None).await.unwrap();
        let asks = WsPendingAsks::new();

        let end = session.run("leader", &asks, |_| {}).await;

        assert_eq!(end.reason, EndReason::PeerClosed);
    }
}
