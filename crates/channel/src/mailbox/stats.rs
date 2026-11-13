// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Observability snapshot and lifetime counters for a mailbox.

use std::sync::atomic::{AtomicU64, Ordering};

/// Mailbox statistics for observability (public API).
#[derive(Debug, Clone)]
pub struct MailboxObservabilityStats {
    /// Current number of data messages in the data queue.
    pub data_queue_size: usize,
    /// Current number of control messages waiting in the ctrl queue.
    pub ctrl_queue_size: usize,
    /// Total data (non-ctrl) messages enqueued since creation.
    pub total_enqueued: usize,
    /// Total messages dequeued since creation.
    pub total_dequeued: usize,
    /// Total messages dropped due to backpressure (DropOldest / DropNewest) since creation.
    /// Non-zero values indicate the actor is falling behind its message rate.
    pub total_dropped: usize,
    /// Backend type (in_memory, redis, kafka, sqlite, etc.).
    pub backend_type: String,
    /// Whether this mailbox is durable.
    pub is_durable: bool,
}

impl MailboxObservabilityStats {
    /// Total pending messages across both data and ctrl queues.
    pub fn total_size(&self) -> usize {
        self.data_queue_size + self.ctrl_queue_size
    }
}

/// Lifetime counters behind [`MailboxObservabilityStats`].
#[derive(Debug, Default)]
pub(crate) struct Counters {
    enqueued: AtomicU64,
    dequeued: AtomicU64,
    dropped: AtomicU64,
}

impl Counters {
    pub(crate) fn record_enqueued(&self) {
        self.enqueued.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_dequeued(&self) {
        self.dequeued.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn enqueued(&self) -> usize {
        self.enqueued.load(Ordering::Relaxed) as usize
    }

    pub(crate) fn dequeued(&self) -> usize {
        self.dequeued.load(Ordering::Relaxed) as usize
    }

    pub(crate) fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_accumulate_independently() {
        let c = Counters::default();
        c.record_enqueued();
        c.record_enqueued();
        c.record_dequeued();
        c.record_dropped();
        assert_eq!((c.enqueued(), c.dequeued(), c.dropped()), (2, 1, 1));
    }

    #[test]
    fn total_size_adds_data_and_ctrl_depth() {
        let stats = MailboxObservabilityStats {
            data_queue_size: 3,
            ctrl_queue_size: 2,
            total_enqueued: 0,
            total_dequeued: 0,
            total_dropped: 0,
            backend_type: "in_memory".into(),
            is_durable: false,
        };
        assert_eq!(stats.total_size(), 5);
    }
}
