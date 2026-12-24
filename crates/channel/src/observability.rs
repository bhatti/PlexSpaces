// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Per-channel telemetry: bounded-label metrics plus the counters behind [`ChannelStats`].
//!
//! Every backend reports through one [`ChannelTelemetry`], so metrics, structured logs and
//! `get_stats()` can never drift apart between backends.
//!
//! ## Metrics
//! One counter, `plexspaces_channel_backend_operations_total`, labelled with
//! `tenant_id`, `namespace`, `backend`, `operation` and `outcome`. `backend`, `operation` and
//! `outcome` are closed enums; channel names, message ids and error strings are never labels
//! (they appear only in log fields).
//!
//! Queue-contract events, all on that one counter:
//!
//! | operation | outcome | meaning (unit) |
//! |-----------|---------|----------------|
//! | `receive` | `ok` | a receive call claimed at least one message (calls) |
//! | `receive` | `redelivered` | claimed messages that had been delivered before (messages) |
//! | `expire` | `requeued` | claims whose visibility timeout expired and were released (messages) |
//! | `expire` | `dead_lettered` / `dropped` | expired claims out of retry budget (messages) |
//! | `nack` | `requeued` / `dead_lettered` / `dropped` | explicit nack outcomes (calls) |

use crate::scope::ChannelScope;
use metrics::Counter;
use plexspaces_proto::channel::v1::{ChannelProvider, ChannelStats};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// Metric emitted for every backend operation.
const OPERATIONS_METRIC: &str = "plexspaces_channel_backend_operations_total";

/// Channel operation a metric is recorded for. Closed set, so it is a safe metric label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelOperation {
    /// `Channel::send`.
    Send,
    /// `Channel::receive` / `try_receive`.
    Receive,
    /// `Channel::publish`.
    Publish,
    /// `Channel::subscribe`.
    Subscribe,
    /// `Channel::ack`.
    Ack,
    /// `Channel::nack`.
    Nack,
    /// A claim's visibility timeout expired without ack or nack.
    Expire,
    /// `Channel::release`: a claim given back untouched.
    Release,
}

/// Number of [`ChannelOperation`] variants (size of the counter table).
const OPERATION_COUNT: usize = 8;
/// Number of [`ChannelOutcome`] variants (size of the counter table).
const OUTCOME_COUNT: usize = 6;

impl ChannelOperation {
    /// Every operation, in declaration order.
    pub const ALL: [ChannelOperation; OPERATION_COUNT] = [
        Self::Send,
        Self::Receive,
        Self::Publish,
        Self::Subscribe,
        Self::Ack,
        Self::Nack,
        Self::Expire,
        Self::Release,
    ];

    /// The operation whose label is `label`, for callers that report operations as text.
    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.as_str() == label)
    }

    /// Label value of this operation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Receive => "receive",
            Self::Publish => "publish",
            Self::Subscribe => "subscribe",
            Self::Ack => "ack",
            Self::Nack => "nack",
            Self::Expire => "expire",
            Self::Release => "release",
        }
    }
}

/// Result of a channel operation. Closed set, so it is a safe metric label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelOutcome {
    /// The operation succeeded.
    Ok,
    /// The operation failed.
    Error,
    /// A nacked message was put back for redelivery.
    Requeued,
    /// A nacked message was moved to the dead-letter queue.
    DeadLettered,
    /// A nacked message was discarded (retries exhausted, dead-lettering disabled).
    Dropped,
    /// A claimed message had been delivered before (nacked or expired earlier).
    Redelivered,
}

impl ChannelOutcome {
    /// Label value of this outcome.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Requeued => "requeued",
            Self::DeadLettered => "dead_lettered",
            Self::Dropped => "dropped",
            Self::Redelivered => "redelivered",
        }
    }
}

/// Every value [`backend_label`] returns.
pub const BACKEND_LABELS: [&str; 10] = [
    "in_memory",
    "redis",
    "kafka",
    "sqlite",
    "nats",
    "udp",
    "sqs",
    "process_group",
    "postgres",
    "custom",
];

/// The canonical backend label equal to `label`, for callers that report backends as text.
pub fn known_backend_label(label: &str) -> Option<&'static str> {
    BACKEND_LABELS.into_iter().find(|known| *known == label)
}

/// Metric label value for a provider.
pub fn backend_label(provider: &ChannelProvider) -> &'static str {
    match provider {
        ChannelProvider::ChannelProviderInMemory => "in_memory",
        ChannelProvider::ChannelProviderRedis => "redis",
        ChannelProvider::ChannelProviderKafka => "kafka",
        ChannelProvider::ChannelProviderSqlite => "sqlite",
        ChannelProvider::ChannelProviderNats => "nats",
        ChannelProvider::ChannelProviderUdp => "udp",
        ChannelProvider::ChannelProviderSqs => "sqs",
        ChannelProvider::ChannelProviderProcessGroup => "process_group",
        ChannelProvider::ChannelProviderPostgres => "postgres",
        ChannelProvider::ChannelProviderCustom => "custom",
    }
}

/// Telemetry of one channel instance.
///
/// Records the bounded-label operation counter and keeps the counters that
/// [`ChannelTelemetry::snapshot`] turns into [`ChannelStats`].
pub struct ChannelTelemetry {
    provider: i32,
    backend: &'static str,
    tenant_id: String,
    namespace: String,
    channel: String,
    /// One counter handle per (operation, outcome), resolved on first use. Both enums are
    /// closed, so the table is bounded; recording afterwards is an atomic add with no label
    /// cloning or registry lookup (this runs on every send, receive and ack).
    counters: [OnceLock<Counter>; OPERATION_COUNT * OUTCOME_COUNT],
    sent: AtomicU64,
    received: AtomicU64,
    failed: AtomicU64,
    send_micros: AtomicU64,
    send_samples: AtomicU64,
}

impl ChannelTelemetry {
    /// Creates the telemetry of channel `channel` of `provider` in `scope`.
    pub fn new(provider: ChannelProvider, scope: &ChannelScope, channel: &str) -> Self {
        Self {
            backend: backend_label(&provider),
            provider: provider as i32,
            tenant_id: scope.tenant_id().to_string(),
            namespace: scope.namespace().to_string(),
            channel: channel.to_string(),
            counters: std::array::from_fn(|_| OnceLock::new()),
            sent: AtomicU64::new(0),
            received: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            send_micros: AtomicU64::new(0),
            send_samples: AtomicU64::new(0),
        }
    }

    /// Increments the operation counter for `operation` / `outcome`.
    pub fn record(&self, operation: ChannelOperation, outcome: ChannelOutcome) {
        self.record_n(operation, outcome, 1);
    }

    /// Adds `count` to the operation counter for `operation` / `outcome`.
    pub fn record_n(&self, operation: ChannelOperation, outcome: ChannelOutcome, count: u64) {
        self.counters[operation as usize * OUTCOME_COUNT + outcome as usize]
            .get_or_init(|| {
                metrics::counter!(
                    OPERATIONS_METRIC,
                    "tenant_id" => self.tenant_id.clone(),
                    "namespace" => self.namespace.clone(),
                    "backend" => self.backend,
                    "operation" => operation.as_str(),
                    "outcome" => outcome.as_str(),
                )
            })
            .increment(count);
    }

    /// Records a completed send (or publish) that started at `start`.
    pub fn sent(&self, operation: ChannelOperation, start: Instant) {
        self.sent.fetch_add(1, Ordering::Relaxed);
        self.send_micros
            .fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
        self.send_samples.fetch_add(1, Ordering::Relaxed);
        self.record(operation, ChannelOutcome::Ok);
    }

    /// Records `count` messages handed to a consumer. Records nothing when `count` is zero.
    pub fn received(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.received.fetch_add(count as u64, Ordering::Relaxed);
        self.record(ChannelOperation::Receive, ChannelOutcome::Ok);
    }

    /// Records `count` claimed messages that had been delivered before. Records nothing for 0.
    pub fn redelivered(&self, count: usize) {
        if count > 0 {
            self.record_n(
                ChannelOperation::Receive,
                ChannelOutcome::Redelivered,
                count as u64,
            );
        }
    }

    /// Records claims whose visibility timeout expired: `requeued` were released for
    /// redelivery, `dead_lettered` and `dropped` were out of retry budget.
    pub fn expired(&self, requeued: u64, dead_lettered: u64, dropped: u64) {
        self.failed
            .fetch_add(requeued + dead_lettered + dropped, Ordering::Relaxed);
        for (outcome, count) in [
            (ChannelOutcome::Requeued, requeued),
            (ChannelOutcome::DeadLettered, dead_lettered),
            (ChannelOutcome::Dropped, dropped),
        ] {
            if count > 0 {
                self.record_n(ChannelOperation::Expire, outcome, count);
            }
        }
    }

    /// Records a failed operation. Failed sends also count towards `messages_failed`.
    pub fn failed(&self, operation: ChannelOperation) {
        if matches!(
            operation,
            ChannelOperation::Send | ChannelOperation::Publish
        ) {
            self.failed.fetch_add(1, Ordering::Relaxed);
        }
        self.record(operation, ChannelOutcome::Error);
    }

    /// Records an acknowledged message.
    pub fn acked(&self, message_id: &str) {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(channel = %self.channel, message_id, backend = self.backend, "message acknowledged");
        }
        self.record(ChannelOperation::Ack, ChannelOutcome::Ok);
    }

    /// Records a nack with the given `outcome` (requeued or dropped).
    pub fn nacked(&self, message_id: &str, outcome: ChannelOutcome, delivery_count: u32) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                channel = %self.channel,
                message_id,
                outcome = outcome.as_str(),
                delivery_count,
                backend = self.backend,
                "message nacked"
            );
        }
        self.record(ChannelOperation::Nack, outcome);
    }

    /// Records a message moved to the dead-letter queue.
    pub fn dead_lettered(&self, message_id: &str, delivery_count: u32, reason: &str) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            channel = %self.channel,
            message_id,
            delivery_count,
            reason,
            backend = self.backend,
            "message dead-lettered"
        );
        self.record(ChannelOperation::Nack, ChannelOutcome::DeadLettered);
    }

    /// Statistics snapshot; `pending` is the backend's current queue depth.
    pub fn snapshot(&self, pending: u64) -> ChannelStats {
        let samples = self.send_samples.load(Ordering::Relaxed);
        let avg_latency_us = self
            .send_micros
            .load(Ordering::Relaxed)
            .checked_div(samples)
            .unwrap_or(0);
        ChannelStats {
            name: self.channel.clone(),
            provider: self.provider,
            messages_sent: self.sent.load(Ordering::Relaxed),
            messages_received: self.received.load(Ordering::Relaxed),
            messages_pending: pending,
            messages_failed: self.failed.load(Ordering::Relaxed),
            avg_latency_us,
            backend_stats: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn telemetry() -> ChannelTelemetry {
        ChannelTelemetry::new(
            ChannelProvider::ChannelProviderRedis,
            &ChannelScope::new("t", "n"),
            "q",
        )
    }

    #[test]
    fn snapshot_reports_counters_and_pending() {
        let t = telemetry();
        t.sent(ChannelOperation::Send, Instant::now());
        t.sent(ChannelOperation::Send, Instant::now());
        t.received(0);
        t.received(1);
        t.failed(ChannelOperation::Send);
        t.nacked("m", ChannelOutcome::Requeued, 1);
        t.dead_lettered("m", 3, "max_retries_exceeded");
        let stats = t.snapshot(5);
        assert_eq!(stats.name, "q");
        assert_eq!(stats.provider, ChannelProvider::ChannelProviderRedis as i32);
        assert_eq!(
            (
                stats.messages_sent,
                stats.messages_received,
                stats.messages_pending
            ),
            (2, 1, 5)
        );
        assert_eq!(stats.messages_failed, 3);
    }

    #[test]
    fn labels_of_the_queue_contract_events_are_closed_and_stable() {
        assert_eq!(ChannelOperation::Expire.as_str(), "expire");
        assert_eq!(ChannelOutcome::Redelivered.as_str(), "redelivered");
        let t = telemetry();
        t.redelivered(0);
        t.redelivered(2);
        t.expired(1, 1, 1);
        t.expired(0, 0, 0);
        assert_eq!(t.snapshot(0).messages_failed, 3);
    }

    #[test]
    fn counter_table_covers_every_operation_and_outcome() {
        // The table index is `operation * OUTCOME_COUNT + outcome`: the last variants must fit.
        assert_eq!(ChannelOperation::Release as usize + 1, OPERATION_COUNT);
        assert_eq!(ChannelOutcome::Redelivered as usize + 1, OUTCOME_COUNT);
        for (index, operation) in ChannelOperation::ALL.into_iter().enumerate() {
            assert_eq!(operation as usize, index);
            assert_eq!(
                ChannelOperation::from_label(operation.as_str()),
                Some(operation)
            );
        }
        assert_eq!(ChannelOperation::from_label("dlq"), None);
    }

    #[test]
    fn backend_labels_list_every_provider_and_nothing_else() {
        let provider_labels: Vec<&str> = (0..i32::from(u8::MAX))
            .filter_map(|n| ChannelProvider::try_from(n).ok())
            .map(|provider| backend_label(&provider))
            .collect();
        assert_eq!(provider_labels, BACKEND_LABELS);
        assert_eq!(known_backend_label("redis"), Some("redis"));
        assert_eq!(known_backend_label("redis-prod-7"), None);
    }

    #[test]
    fn counters_accumulate_per_operation_and_outcome_through_cached_handles() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let t = telemetry();
            t.record(ChannelOperation::Ack, ChannelOutcome::Ok);
            t.record(ChannelOperation::Ack, ChannelOutcome::Ok);
            t.record_n(ChannelOperation::Receive, ChannelOutcome::Redelivered, 3);
        });
        let mut seen = std::collections::HashMap::new();
        for (key, _, _, value) in snapshotter.snapshot().into_vec() {
            let labels: std::collections::HashMap<_, _> = key
                .key()
                .labels()
                .map(|l| (l.key().to_string(), l.value().to_string()))
                .collect();
            if let DebugValue::Counter(n) = value {
                seen.insert((labels["operation"].clone(), labels["outcome"].clone()), n);
            }
        }
        assert_eq!(seen[&("ack".to_string(), "ok".to_string())], 2);
        assert_eq!(seen[&("receive".to_string(), "redelivered".to_string())], 3);
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn average_latency_is_zero_before_any_send() {
        assert_eq!(telemetry().snapshot(0).avg_latency_us, 0);
    }

    #[test]
    fn every_provider_has_a_distinct_bounded_label() {
        use std::collections::HashSet;
        let labels: HashSet<_> = [
            ChannelProvider::ChannelProviderInMemory,
            ChannelProvider::ChannelProviderRedis,
            ChannelProvider::ChannelProviderKafka,
            ChannelProvider::ChannelProviderSqlite,
            ChannelProvider::ChannelProviderNats,
            ChannelProvider::ChannelProviderUdp,
            ChannelProvider::ChannelProviderSqs,
            ChannelProvider::ChannelProviderProcessGroup,
            ChannelProvider::ChannelProviderPostgres,
            ChannelProvider::ChannelProviderCustom,
        ]
        .into_iter()
        .map(|p| backend_label(&p))
        .collect();
        assert_eq!(labels.len(), 10);
    }
}
