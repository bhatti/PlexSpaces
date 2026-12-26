// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Consumer half of a mailbox, owned by exactly one actor task.
//!
//! # Two lanes
//! A [`MailboxReceiver`] reads two independent lanes. The **ctrl** lane carries lifecycle
//! signals (`__DOWN__`, `__EXIT__`, `__PING__`, ...) and is polled first (`biased`), so a signal
//! overtakes any backlog of data messages. The **data** lane carries application messages in the
//! order chosen by the mailbox's ordering strategy.
//!
//! # Data sources
//! - In-memory mailboxes read the shared [`MessageQueue`] directly.
//! - Durable mailboxes read a bounded channel fed by the pump task, which re-reads persisted
//!   messages from the backend (see `durable.rs`).
//!
//! `MailboxReceiver` is `!Clone` and `!Sync`, enforcing single-consumer at compile time. Every
//! receive operation is cancel-safe, so `dequeue()` can sit in a `tokio::select!`.

use crate::mailbox::metrics::MailboxMetrics;
use crate::mailbox::queue::MessageQueue;
use plexspaces_proto::common::v1::Message as ProtoMessage;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Prefix shared by all control messages (`__DOWN__`, `__EXIT__`, ...).
///
/// Mirrors `plexspaces_actor::CTRL_MSG_PREFIX`; the actor crate depends on this one, so the
/// constant cannot be imported without a dependency cycle.
const CTRL_MSG_PREFIX: &str = "__";

/// True when `message_type` routes to the ctrl lane.
#[inline]
pub(crate) fn is_ctrl_message(message_type: &str) -> bool {
    message_type.starts_with(CTRL_MSG_PREFIX)
}

/// Control lane receiver.
///
/// The lane carries `Box<ProtoMessage>`: Tokio allocates one 32-slot block per channel up front,
/// and a boxed message makes that block 32 pointers instead of 32 whole messages (most actors
/// never receive a control message).
pub(crate) struct CtrlLane {
    rx: mpsc::UnboundedReceiver<Box<ProtoMessage>>,
    /// Shared with the sender; decremented on every receive.
    size: Arc<AtomicUsize>,
}

impl CtrlLane {
    pub(crate) fn new(
        rx: mpsc::UnboundedReceiver<Box<ProtoMessage>>,
        size: Arc<AtomicUsize>,
    ) -> Self {
        Self { rx, size }
    }

    fn try_recv(&mut self) -> Option<ProtoMessage> {
        let message = self.rx.try_recv().ok()?;
        self.size.fetch_sub(1, Ordering::Relaxed);
        Some(*message)
    }

    /// `None` only when the sending half is gone.
    async fn recv(&mut self) -> Option<ProtoMessage> {
        let message = self.rx.recv().await?;
        self.size.fetch_sub(1, Ordering::Relaxed);
        Some(*message)
    }
}

/// Where data messages come from.
pub(crate) enum DataSource {
    /// In-memory: the shared queue itself.
    Queue(Arc<MessageQueue>),
    /// Durable: messages re-read from the backend by the pump task.
    Pumped {
        rx: mpsc::Receiver<ProtoMessage>,
        /// Depth counter shared with the queue; released as each message is delivered.
        depth: Arc<crate::mailbox::queue::Depth>,
    },
}

/// Data lane receiver.
pub(crate) struct DataLane {
    source: DataSource,
}

impl DataLane {
    pub(crate) fn new(source: DataSource) -> Self {
        Self { source }
    }

    /// The next data message if one is available right now.
    fn try_recv(&mut self) -> Option<ProtoMessage> {
        match &mut self.source {
            DataSource::Queue(queue) => queue.try_recv(),
            DataSource::Pumped { rx, depth } => {
                let message = rx.try_recv().ok()?;
                depth.release(1);
                Some(message)
            }
        }
    }

    /// `None` when the sending half is gone and nothing is left to deliver.
    async fn recv(&mut self) -> Option<ProtoMessage> {
        match &mut self.source {
            DataSource::Queue(queue) => queue.recv().await,
            DataSource::Pumped { rx, depth } => {
                let message = rx.recv().await?;
                depth.release(1);
                Some(message)
            }
        }
    }
}

/// Consumer half of the mailbox — owned exclusively by the actor message loop.
///
/// Created by [`Mailbox::new`](crate::mailbox::Mailbox::new) and returned alongside the sender half.
pub struct MailboxReceiver {
    ctrl: CtrlLane,
    data: DataLane,
    metrics: Arc<MailboxMetrics>,
}

impl Drop for MailboxReceiver {
    /// An in-memory mailbox has nowhere to deliver once its actor is gone. Durable mailboxes keep
    /// persisting: the messages are for the actor's next incarnation.
    fn drop(&mut self) {
        if let DataSource::Queue(queue) = &self.data.source {
            queue.abandon();
        }
    }
}

impl MailboxReceiver {
    pub(crate) fn new(ctrl: CtrlLane, data: DataLane, metrics: Arc<MailboxMetrics>) -> Self {
        Self {
            ctrl,
            data,
            metrics,
        }
    }

    /// The next message if one is queued right now, with the same order as
    /// [`dequeue`](Self::dequeue) (control before data). Never waits and never signals closure:
    /// a busy actor takes its backlog through here without the cost of building the waiting
    /// futures, and falls back to `dequeue` when this returns `None`.
    pub fn try_dequeue(&mut self) -> Option<ProtoMessage> {
        if let Some(message) = self.ctrl.try_recv() {
            self.metrics.ctrl_dequeued(&message.message_type);
            return Some(message);
        }
        self.data.try_recv()
    }

    /// Dequeue a message, waiting at most `timeout` (indefinitely when `None`).
    ///
    /// Control messages are always preferred over data messages. Returns `None` on timeout or
    /// when the mailbox has been dropped.
    pub async fn dequeue_with_timeout(
        &mut self,
        timeout: Option<Duration>,
    ) -> Option<ProtoMessage> {
        if let Some(message) = self.ctrl.try_recv() {
            self.metrics.ctrl_dequeued(&message.message_type);
            return Some(message);
        }
        let ctrl = &mut self.ctrl;
        let data = &mut self.data;
        let next = async {
            tokio::select! {
                biased;
                message = ctrl.recv() => message.map(|m| (m, true)),
                message = data.recv() => message.map(|m| (m, false)),
            }
        };
        let (message, from_ctrl) = match timeout {
            None => next.await,
            Some(limit) => tokio::time::timeout(limit, next).await.ok().flatten(),
        }?;
        if from_ctrl {
            self.metrics.ctrl_dequeued(&message.message_type);
        }
        Some(message)
    }

    /// Dequeue a message, waiting indefinitely.
    pub async fn dequeue(&mut self) -> Option<ProtoMessage> {
        self.dequeue_with_timeout(None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_prefix_routes_lifecycle_types_only() {
        for t in ["__DOWN__", "__EXIT__", "__PING__", "__anything"] {
            assert!(is_ctrl_message(t), "{t}");
        }
        for t in ["call", "cast", "timer", "_single", ""] {
            assert!(!is_ctrl_message(t), "{t}");
        }
    }
}
