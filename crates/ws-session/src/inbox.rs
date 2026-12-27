// SPDX-License-Identifier: AGPL-3.0-or-later
//! The requests a peer sends to this end of a session, handled one at a time, in order.
//!
//! # Purpose
//! A peer's `Tell` and `Ask` frames run on a task of their own, never on the reader task: a
//! handler that itself asks through the session needs the reader to read the answer, so a
//! handler running on the reader would wait for a frame only it can read. The queue is bounded
//! and the reader never waits on it: a full queue answers an ask with an error (the peer's sender
//! sees the overload at once) and drops a tell. A handler is cut off at the ask's timeout, and a
//! panic becomes an error answer instead of ending the loop.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt as _;
use plexspaces_proto::actor::v1::{AskReplyRequest, AskReplyResponse, SendMessageRequest};
use prost::Message as _;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::frames::{ask_response_frame, send_error};

/// Requests queued for the handler.
pub const INBOX_CAPACITY: usize = 1024;

/// How long a handler may run for a tell, or an ask that names no timeout. Without a bound one
/// handler that never returns would block every later request of the session.
pub const DEFAULT_HANDLER_DEADLINE: Duration = Duration::from_secs(30);

/// Requests the inbox refused or the handler failed; label `reason`: `overloaded`, `stopped`
/// (refused), `timeout`, `panic` (handler).
const REJECTED: &str = "plexspaces_ws_inbox_rejected_total";
const HANDLER_FAILURES: &str = "plexspaces_ws_handler_failures_total";

/// What the peer sent.
#[derive(Debug, Clone)]
pub enum Request {
    /// Fire and forget.
    Tell(SendMessageRequest),
    /// Waits for an answer.
    Ask(AskReplyRequest),
}

/// A request with the id the peer correlates its answer by.
#[derive(Debug, Clone)]
pub struct Delivery {
    /// The `WsFrame` request id.
    pub request_id: String,
    /// The request. Boxed so a queue slot is small: the channel allocates a block of slots up
    /// front, which for inline requests was ~14 KB for every idle session.
    pub request: Box<Request>,
}

/// Why a request failed: the message answers an ask; a tell's failure goes back as an error
/// frame carrying `code` (a gRPC status code number).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError {
    /// gRPC status code number sent with a failed tell.
    pub code: u32,
    /// What went wrong.
    pub message: String,
}

impl RequestError {
    /// gRPC `Internal`, the code of a failure with no better one.
    pub const INTERNAL: u32 = 13;

    /// An error with an explicit code.
    pub fn new(code: u32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<&str> for RequestError {
    fn from(message: &str) -> Self {
        Self::new(Self::INTERNAL, message)
    }
}

impl From<String> for RequestError {
    fn from(message: String) -> Self {
        Self::new(Self::INTERNAL, message)
    }
}

/// Handles the requests of a session.
#[async_trait]
pub trait RequestHandler: Send + Sync + 'static {
    /// Handles one request. For an ask the `Ok` reply is the answer; for a tell the `Ok` is
    /// dropped. An `Err` is the reason: it answers an ask and is sent to the peer as an error
    /// frame carrying its code for a tell.
    async fn handle(&self, request: Request) -> Result<AskReplyResponse, RequestError>;
}

/// The reader's end of the inbox.
#[derive(Clone)]
pub struct Inbox {
    queue: mpsc::Sender<Delivery>,
    out: mpsc::Sender<Vec<u8>>,
}

/// Starts the handler task. `out` carries its answers to the session writer.
pub fn spawn_inbox(
    handler: Arc<dyn RequestHandler>,
    out: mpsc::Sender<Vec<u8>>,
    capacity: usize,
) -> (Inbox, JoinHandle<()>) {
    let (queue, deliveries) = mpsc::channel(capacity);
    let task = tokio::spawn(run(handler, deliveries, out.clone()));
    (Inbox { queue, out }, task)
}

impl Inbox {
    /// Queues a request without waiting. A refused ask is answered at once; a refused tell is
    /// dropped (it is fire and forget).
    pub fn offer(&self, delivery: Delivery) {
        let request_id = delivery.request_id.clone();
        let is_ask = matches!(*delivery.request, Request::Ask(_));
        let refusal = match self.queue.try_send(delivery) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Full(_)) => "this node is overloaded",
            Err(mpsc::error::TrySendError::Closed(_)) => "the handler of this node stopped",
        };
        metrics::counter!(REJECTED, "reason" => if refusal.contains("overloaded") { "overloaded" } else { "stopped" })
            .increment(1);
        if is_ask {
            // Not awaited: the reader must not wait on the writer.
            let _ = self
                .out
                .try_send(ask_response_frame(request_id, Err(refusal.to_string())).encode_to_vec());
        }
    }
}

async fn run(
    handler: Arc<dyn RequestHandler>,
    mut deliveries: mpsc::Receiver<Delivery>,
    out: mpsc::Sender<Vec<u8>>,
) {
    while let Some(Delivery { request_id, request }) = deliveries.recv().await {
        let (is_ask, limit) = match &*request {
            Request::Tell(_) => (false, DEFAULT_HANDLER_DEADLINE),
            Request::Ask(ask) => (
                true,
                ask.timeout
                    .as_ref()
                    .map_or(DEFAULT_HANDLER_DEADLINE, proto_duration),
            ),
        };
        // Run in this task, not a spawned one: when the session ends and this task is aborted a
        // running handler is dropped with it instead of living on detached.
        let guarded = std::panic::AssertUnwindSafe(handler.handle(*request)).catch_unwind();
        let result = match tokio::time::timeout(limit, guarded).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                metrics::counter!(HANDLER_FAILURES, "reason" => "panic").increment(1);
                Err("the handler panicked".to_string().into())
            }
            Err(_) => {
                metrics::counter!(HANDLER_FAILURES, "reason" => "timeout").increment(1);
                Err("the handler timed out".to_string().into())
            }
        };
        let sent = match (is_ask, result) {
            (true, result) => out
                .send(
                    ask_response_frame(request_id, result.map_err(|error| error.message))
                        .encode_to_vec(),
                )
                .await
                .is_ok(),
            (false, Err(error)) => send_error(&out, &request_id, error.code, &error.message)
                .await
                .is_ok(),
            (false, Ok(_)) => true,
        };
        if !sent {
            break;
        }
    }
}

fn proto_duration(duration: &prost_types::Duration) -> Duration {
    Duration::new(duration.seconds.max(0) as u64, duration.nanos.max(0) as u32)
}

/// The frame of a delivery's answer, for tests that read the writer channel.
#[cfg(test)]
fn answer_of(bytes: Vec<u8>) -> AskReplyResponse {
    use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
    match WsFrame::decode(bytes.as_slice()).unwrap().payload {
        Some(ws_frame::Payload::AskResponse(answer)) => answer,
        other => panic!("expected an AskResponse, got {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::transport::ws::v1::WsFrame;

    struct Echo;

    #[async_trait]
    impl RequestHandler for Echo {
        async fn handle(&self, request: Request) -> Result<AskReplyResponse, RequestError> {
            let Request::Ask(ask) = request else {
                return Ok(AskReplyResponse::default());
            };
            match ask.message_type.as_str() {
                "slow" => std::future::pending().await,
                "panic" => panic!("boom"),
                "fail" => Err("bad question".to_string().into()),
                _ => Ok(AskReplyResponse {
                    success: true,
                    payload: ask.payload,
                    ..Default::default()
                }),
            }
        }
    }

    fn ask(id: &str, kind: &str, timeout: Option<Duration>) -> Delivery {
        Delivery {
            request_id: id.into(),
            request: Box::new(Request::Ask(AskReplyRequest {
                message_type: kind.into(),
                payload: vec![0, 159, 255],
                timeout: timeout.map(|t| prost_types::Duration {
                    seconds: t.as_secs() as i64,
                    nanos: t.subsec_nanos() as i32,
                }),
                ..Default::default()
            })),
        }
    }

    #[test]
    fn a_queue_slot_stays_small() {
        // The channel allocates 32 slots per block up front; an inline request made it 456 B each.
        assert!(std::mem::size_of::<Delivery>() <= 64);
    }

    #[tokio::test]
    async fn asks_are_answered_in_order_with_the_bytes_unchanged() {
        let (out, mut sent) = mpsc::channel(8);
        let (inbox, _task) = spawn_inbox(Arc::new(Echo), out, 8);

        inbox.offer(ask("a", "echo", None));
        inbox.offer(ask("b", "echo", None));

        let (a, b) = (answer_of(sent.recv().await.unwrap()), answer_of(sent.recv().await.unwrap()));
        assert_eq!((a.request_id.as_str(), b.request_id.as_str()), ("a", "b"));
        assert_eq!(a.payload, vec![0, 159, 255]);
    }

    #[tokio::test]
    async fn an_error_a_panic_and_a_timeout_each_answer_the_ask_and_the_queue_moves_on() {
        let (out, mut sent) = mpsc::channel(8);
        let (inbox, _task) = spawn_inbox(Arc::new(Echo), out, 8);

        inbox.offer(ask("e", "fail", None));
        inbox.offer(ask("p", "panic", None));
        inbox.offer(ask("t", "slow", Some(Duration::from_millis(1))));
        inbox.offer(ask("ok", "echo", None));

        let mut reasons = Vec::new();
        for _ in 0..4 {
            let answer = answer_of(sent.recv().await.unwrap());
            reasons.push((answer.request_id, answer.success, answer.error_message));
        }
        assert_eq!(
            reasons,
            vec![
                ("e".into(), false, "bad question".into()),
                ("p".into(), false, "the handler panicked".into()),
                ("t".into(), false, "the handler timed out".into()),
                ("ok".into(), true, String::new()),
            ]
        );
    }

    #[tokio::test]
    async fn a_full_queue_refuses_an_ask_at_once_and_drops_a_tell() {
        let (out, mut sent) = mpsc::channel(8);
        // No task drains the queue: it is built by hand so it stays full.
        let (queue, _deliveries) = mpsc::channel(1);
        let inbox = Inbox { queue, out };

        inbox.offer(ask("a1", "echo", None));
        inbox.offer(Delivery {
            request_id: "t".into(),
            request: Box::new(Request::Tell(SendMessageRequest::default())),
        });
        inbox.offer(ask("a2", "echo", None));

        let refused = answer_of(sent.try_recv().expect("the refusal is sent without waiting"));
        assert_eq!((refused.request_id.as_str(), refused.success), ("a2", false));
        assert!(refused.error_message.contains("overloaded"));
        assert!(sent.try_recv().is_err(), "nothing else is sent");
    }

    #[tokio::test]
    async fn a_tell_that_fails_is_reported_as_an_error_frame() {
        struct Failing;
        #[async_trait]
        impl RequestHandler for Failing {
            async fn handle(&self, _: Request) -> Result<AskReplyResponse, RequestError> {
                Err("no such actor".into())
            }
        }
        let (out, mut sent) = mpsc::channel(8);
        let (inbox, _task) = spawn_inbox(Arc::new(Failing), out, 8);

        inbox.offer(Delivery {
            request_id: "t1".into(),
            request: Box::new(Request::Tell(SendMessageRequest::default())),
        });

        let frame = WsFrame::decode(sent.recv().await.unwrap().as_slice()).unwrap();
        let Some(plexspaces_proto::transport::ws::v1::ws_frame::Payload::Error(error)) =
            frame.payload
        else {
            panic!("expected an error frame");
        };
        assert_eq!((error.request_id.as_str(), error.message.as_str()), ("t1", "no such actor"));
    }
}
