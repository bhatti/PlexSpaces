// SPDX-License-Identifier: AGPL-3.0-or-later
//! The task that owns the send half of a session, for both ends of a WebSocket.
//!
//! The leader's socket is an axum one and the worker's a tungstenite one, with different message
//! types, so the writer speaks [`Outgoing`] and each end adapts its sink to it with
//! [`futures::SinkExt::with`]: the ordering, close and timeout rules live here once.

use std::time::Duration;

use futures::{Sink, SinkExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
use tokio_tungstenite::tungstenite::Message;

/// Longest the writer waits to send the close frame and close the socket.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// A close the node chose: the status code and the reason text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Close {
    /// WebSocket status code (1008 policy violation for a token or session ending).
    pub code: u16,
    /// Reason text the peer can read.
    pub reason: String,
}

/// What the writer hands its sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outgoing {
    /// One protobuf `WsFrame`, already encoded.
    Binary(Vec<u8>),
    /// The close frame (`None`: a normal close without a status).
    Close(Option<Close>),
}

impl From<Outgoing> for Message {
    fn from(outgoing: Outgoing) -> Self {
        match outgoing {
            Outgoing::Binary(bytes) => Message::Binary(bytes),
            Outgoing::Close(close) => Message::Close(close.map(|close| CloseFrame {
                code: CloseCode::from(close.code),
                reason: close.reason.into(),
            })),
        }
    }
}

/// Drains `frames` to the socket, in order, until the channel closes or `close` delivers; then
/// sends the close frame (the delivered one, or a plain close when the queue ended) and ends. A
/// `close` whose sender is dropped ends the writer without a close frame.
///
/// Decision: one task owns the sink and polls `close` ahead of the queue, so writes are ordered
/// and the close goes out first and last; callers never hold a lock across a socket write (a
/// slow peer fills the bounded channel and slows its producers instead). The close is bounded by
/// [`CLOSE_TIMEOUT`] so a dead socket cannot hold a reconnect or a teardown.
pub fn spawn_writer<W>(
    mut sink: W,
    mut frames: mpsc::Receiver<Vec<u8>>,
    mut close: oneshot::Receiver<Option<Close>>,
) -> JoinHandle<()>
where
    W: Sink<Outgoing> + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let closing = loop {
            tokio::select! {
                biased;
                requested = &mut close => match requested {
                    Ok(close) => break close,
                    Err(_) => return,
                },
                frame = frames.recv() => match frame {
                    Some(bytes) => {
                        if sink.send(Outgoing::Binary(bytes)).await.is_err() {
                            return;
                        }
                    }
                    None => break None,
                },
            }
        };
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
            let _ = sink.send(Outgoing::Close(closing)).await;
            let _ = sink.close().await;
        })
        .await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn recording_sink() -> (impl Sink<Outgoing, Error = std::convert::Infallible> + Unpin + Send, Arc<Mutex<Vec<Outgoing>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let sink = Box::pin(futures::sink::unfold((), move |(), item: Outgoing| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(item);
                Ok::<_, std::convert::Infallible>(())
            }
        }));
        (sink, seen)
    }

    #[tokio::test]
    async fn frames_go_out_in_order_then_a_plain_close_when_the_queue_ends() {
        let (sink, seen) = recording_sink();
        let (tx, rx) = mpsc::channel(4);
        let (_close, close_rx) = oneshot::channel();
        tx.send(vec![1]).await.unwrap();
        tx.send(vec![2]).await.unwrap();
        drop(tx);
        spawn_writer(sink, rx, close_rx).await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [Outgoing::Binary(vec![1]), Outgoing::Binary(vec![2]), Outgoing::Close(None)]
        );
    }

    #[tokio::test]
    async fn a_typed_close_goes_out_ahead_of_queued_frames_and_is_the_last_message() {
        let (sink, seen) = recording_sink();
        let (tx, rx) = mpsc::channel(4);
        let (close, close_rx) = oneshot::channel();
        tx.send(vec![1]).await.unwrap();
        let typed = Close { code: 1008, reason: "token expired".into() };
        close.send(Some(typed.clone())).unwrap();
        spawn_writer(sink, rx, close_rx).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), [Outgoing::Close(Some(typed))]);
    }

    #[tokio::test]
    async fn a_dropped_close_sender_ends_the_writer_without_a_close_frame() {
        let (sink, seen) = recording_sink();
        let (_tx, rx) = mpsc::channel(4);
        let (close, close_rx) = oneshot::channel();
        drop(close);
        spawn_writer(sink, rx, close_rx).await.unwrap();
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_typed_close_becomes_a_tungstenite_close_frame_with_its_code_and_reason() {
        let message = Message::from(Outgoing::Close(Some(Close { code: 1008, reason: "x".into() })));
        let Message::Close(Some(frame)) = message else { panic!("not a close") };
        assert_eq!((u16::from(frame.code), frame.reason.as_ref()), (1008, "x"));
    }
}
