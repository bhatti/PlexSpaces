// SPDX-License-Identifier: AGPL-3.0-or-later
//! The task that owns the send half of a session.

use std::time::Duration;

use futures::{Sink, SinkExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

/// Longest the writer waits to send the close frame and close the socket.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Drains `frames` to the socket, in order, until the channel closes or `close` fires; then sends
/// a close frame and ends.
///
/// Decision: one task owns the sink, so writes are ordered and callers never hold a lock across a
/// socket write (a slow peer fills the bounded channel and slows its producers instead).
pub fn spawn_writer<W>(
    mut sink: W,
    mut frames: mpsc::Receiver<Vec<u8>>,
    mut close: oneshot::Receiver<()>,
) -> JoinHandle<()>
where
    W: Sink<Message> + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = &mut close => break,
                frame = frames.recv() => match frame {
                    Some(bytes) => {
                        if sink.send(Message::Binary(bytes)).await.is_err() {
                            return;
                        }
                    }
                    None => break,
                },
            }
        }
        // A dead socket must not hold the reconnect path: give the close frame a bounded time.
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
            let _ = sink.send(Message::Close(None)).await;
            let _ = sink.close().await;
        })
        .await;
    })
}
