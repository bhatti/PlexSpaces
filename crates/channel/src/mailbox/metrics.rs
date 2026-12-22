// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Prometheus counters for a mailbox.
//!
//! # Label policy
//! Every label has a bounded value set: `tenant_id` and `namespace` (known at construction),
//! `backend` (fixed enum of providers), `outcome` (the enums below), and `message_type` for control
//! messages (a fixed vocabulary; anything else collapses to `other`). Per-mailbox or per-message
//! identifiers and error strings are never labels, since they would create unbounded series.
//!
//! # Cost
//! Counter handles are resolved lazily, once per (mailbox, outcome), and cached in `OnceLock`s,
//! so the enqueue hot path is a cache hit plus one atomic add. With no recorder installed the
//! handles are no-ops.

use metrics::Counter;
use std::sync::OnceLock;

/// Result of one data-message enqueue, as exported on `plexspaces_mailbox_enqueue_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Queued.
    Accepted,
    /// Queued after evicting the oldest message (`DropOldest`).
    AcceptedEvictedOldest,
    /// Discarded because the queue was full (`DropNewest`).
    DroppedNewest,
    /// Failed with `Full`.
    RejectedFull,
    /// Skipped as a duplicate by the idempotency store.
    Duplicate,
    /// Discarded because a newer last-write-wins message is already queued.
    StaleOverwrite,
    /// Discarded because the actor's receiver no longer exists.
    ConsumerGone,
    /// Refused because the actor is draining for a graceful stop (`Closed`).
    RejectedClosed,
}

const OUTCOMES: [(Outcome, &str); 8] = [
    (Outcome::Accepted, "accepted"),
    (Outcome::AcceptedEvictedOldest, "accepted_evicted_oldest"),
    (Outcome::DroppedNewest, "dropped_newest"),
    (Outcome::RejectedFull, "rejected_full"),
    (Outcome::Duplicate, "duplicate"),
    (Outcome::StaleOverwrite, "stale_overwrite"),
    (Outcome::ConsumerGone, "consumer_gone"),
    (Outcome::RejectedClosed, "rejected_closed"),
];

/// What happened to a durable message after the mailbox read it back, as exported on
/// `plexspaces_mailbox_delivery_total`. In-memory mailboxes record only `Acked` and `Nacked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// Handed to the actor for the first time.
    Delivered,
    /// Handed to the actor again after a nack, a visibility timeout, or a restart.
    Redelivered,
    /// Read back but dropped because this process already holds an unacknowledged copy.
    SkippedInFlight,
    /// Read back but acked and skipped because its idempotency key had already completed.
    SkippedCompleted,
    /// The actor finished processing and the message was acknowledged.
    Acked,
    /// Processing failed; a durable message was returned to the channel (which requeues it or
    /// dead-letters it per its retry policy), an in-memory one was released.
    Nacked,
    /// The channel rejected an acknowledgement (the message will be redelivered).
    AckFailed,
    /// The channel rejected a negative acknowledgement (the message will be redelivered after its
    /// visibility timeout).
    NackFailed,
}

const DELIVERIES: [(Delivery, &str); 8] = [
    (Delivery::Delivered, "delivered"),
    (Delivery::Redelivered, "redelivered"),
    (Delivery::SkippedInFlight, "skipped_in_flight"),
    (Delivery::SkippedCompleted, "skipped_completed"),
    (Delivery::Acked, "acked"),
    (Delivery::Nacked, "nacked"),
    (Delivery::AckFailed, "ack_failed"),
    (Delivery::NackFailed, "nack_failed"),
];

const CTRL_KINDS: [&str; 5] = ["__DOWN__", "__EXIT__", "__PING__", "__PONG__", "other"];

/// Index into [`CTRL_KINDS`]; unknown control types share the `other` slot.
fn ctrl_kind_index(message_type: &str) -> usize {
    CTRL_KINDS[..CTRL_KINDS.len() - 1]
        .iter()
        .position(|k| *k == message_type)
        .unwrap_or(CTRL_KINDS.len() - 1)
}

/// Lazily-resolved counters for one mailbox. Shared by the sender and receiver halves.
pub(crate) struct MailboxMetrics {
    tenant_id: String,
    namespace: String,
    backend: &'static str,
    outcomes: [OnceLock<Counter>; OUTCOMES.len()],
    deliveries: [OnceLock<Counter>; DELIVERIES.len()],
    ctrl_enqueued: OnceLock<Counter>,
    ctrl_dequeued: [OnceLock<Counter>; CTRL_KINDS.len()],
    persist_failed: OnceLock<Counter>,
}

impl MailboxMetrics {
    pub(crate) fn new(tenant_id: String, namespace: String, backend: &'static str) -> Self {
        Self {
            tenant_id,
            namespace,
            backend,
            outcomes: std::array::from_fn(|_| OnceLock::new()),
            deliveries: std::array::from_fn(|_| OnceLock::new()),
            ctrl_enqueued: OnceLock::new(),
            ctrl_dequeued: std::array::from_fn(|_| OnceLock::new()),
            persist_failed: OnceLock::new(),
        }
    }

    /// Record the outcome of a data-message enqueue.
    pub(crate) fn enqueue(&self, outcome: Outcome) {
        let slot = OUTCOMES
            .iter()
            .position(|(o, _)| *o == outcome)
            .unwrap_or(0);
        self.outcomes[slot]
            .get_or_init(|| {
                metrics::counter!(
                    "plexspaces_mailbox_enqueue_total",
                    "tenant_id" => self.tenant_id.clone(),
                    "namespace" => self.namespace.clone(),
                    "backend" => self.backend,
                    "outcome" => OUTCOMES[slot].1
                )
            })
            .increment(1);
    }

    /// Record what happened to a message on its way to, or back from, the actor.
    pub(crate) fn delivery(&self, delivery: Delivery) {
        let slot = DELIVERIES
            .iter()
            .position(|(d, _)| *d == delivery)
            .unwrap_or(0);
        self.deliveries[slot]
            .get_or_init(|| {
                metrics::counter!(
                    "plexspaces_mailbox_delivery_total",
                    "tenant_id" => self.tenant_id.clone(),
                    "namespace" => self.namespace.clone(),
                    "backend" => self.backend,
                    "outcome" => DELIVERIES[slot].1
                )
            })
            .increment(1);
    }

    /// Record a staged message the durable writer could not persist and had to drop.
    pub(crate) fn persist_failed(&self) {
        self.persist_failed
            .get_or_init(|| {
                metrics::counter!(
                    "plexspaces_mailbox_persist_failed_total",
                    "tenant_id" => self.tenant_id.clone(),
                    "namespace" => self.namespace.clone(),
                    "backend" => self.backend
                )
            })
            .increment(1);
    }

    /// Record a control message accepted by the ctrl lane.
    pub(crate) fn ctrl_enqueued(&self) {
        self.ctrl_enqueued
            .get_or_init(|| {
                metrics::counter!(
                    "plexspaces_mailbox_ctrl_enqueued_total",
                    "tenant_id" => self.tenant_id.clone(),
                    "namespace" => self.namespace.clone(),
                    "backend" => self.backend
                )
            })
            .increment(1);
    }

    /// Record a control message handed to the actor.
    pub(crate) fn ctrl_dequeued(&self, message_type: &str) {
        let slot = ctrl_kind_index(message_type);
        self.ctrl_dequeued[slot]
            .get_or_init(|| {
                metrics::counter!(
                    "plexspaces_mailbox_ctrl_dequeued_total",
                    "tenant_id" => self.tenant_id.clone(),
                    "namespace" => self.namespace.clone(),
                    "backend" => self.backend,
                    "message_type" => CTRL_KINDS[slot]
                )
            })
            .increment(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_ctrl_types_get_their_own_slot_and_unknown_ones_share_other() {
        assert_eq!(ctrl_kind_index("__DOWN__"), 0);
        assert_eq!(ctrl_kind_index("__PONG__"), 3);
        assert_eq!(ctrl_kind_index("__made_up_by_a_user__"), 4);
        assert_eq!(ctrl_kind_index("__another__"), 4);
    }

    #[test]
    fn every_outcome_has_a_distinct_label() {
        let mut labels: Vec<_> = OUTCOMES.iter().map(|(_, l)| *l).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), OUTCOMES.len());
    }

    #[test]
    fn every_delivery_has_a_distinct_label() {
        let mut labels: Vec<_> = DELIVERIES.iter().map(|(_, l)| *l).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), DELIVERIES.len());
    }

    #[test]
    fn recording_without_a_recorder_is_a_noop() {
        let m = MailboxMetrics::new("t".into(), "ns".into(), "in_memory");
        for (outcome, _) in OUTCOMES {
            m.enqueue(outcome);
        }
        for (delivery, _) in DELIVERIES {
            m.delivery(delivery);
        }
        m.ctrl_enqueued();
        m.persist_failed();
        m.ctrl_dequeued("__DOWN__");
        m.ctrl_dequeued("__weird__");
    }
}
