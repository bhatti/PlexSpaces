// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Metrics of the `channels` WASM host interface.
//!
//! ## Purpose
//! One place that records every channel host call, shared by the native-actor and
//! `actor-world` host implementations, so both emit identical series.
//!
//! ## Cardinality
//! The channel name is chosen by the guest and unbounded, so it is never a label. Series are
//! keyed by `tenant_id`, `namespace`, a fixed `operation` and a fixed `outcome` only:
//! * `plexspaces_wasm_channel_operations_total{tenant_id,namespace,operation,outcome}`
//! * `plexspaces_wasm_channel_operation_duration_seconds{tenant_id,namespace,operation}`
//!   (recorded for operations that touch the channel service)

use crate::HostFunctions;
use metrics::Counter;
use std::sync::OnceLock;

/// A channel host call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelOperation {
    /// `channel-send`
    Send,
    /// `channel-receive`
    Receive,
    /// `channel-publish`
    Publish,
    /// `channel-subscribe`
    Subscribe,
    /// `channel-unsubscribe`
    Unsubscribe,
    /// `channel-ack`
    Ack,
    /// `channel-nack`
    Nack,
}

impl ChannelOperation {
    const ALL: [Self; 7] = [
        Self::Send,
        Self::Receive,
        Self::Publish,
        Self::Subscribe,
        Self::Unsubscribe,
        Self::Ack,
        Self::Nack,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Receive => "receive",
            Self::Publish => "publish",
            Self::Subscribe => "subscribe",
            Self::Unsubscribe => "unsubscribe",
            Self::Ack => "ack",
            Self::Nack => "nack",
        }
    }
}

/// How a channel host call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelOutcome {
    /// The call succeeded.
    Success,
    /// A receive found no message before its timeout.
    Empty,
    /// The call failed.
    Error,
    /// The call is not supported by the host and was refused (`channel-ack`, `channel-nack`,
    /// `channel-subscribe`, `channel-unsubscribe`). Distinct from `Error` so a guest that keeps
    /// calling an unsupported operation is visible without being mistaken for backend failures.
    Unsupported,
}

impl ChannelOutcome {
    const ALL: [Self; 4] = [Self::Success, Self::Empty, Self::Error, Self::Unsupported];

    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Empty => "empty",
            Self::Error => "error",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Why `channel-ack` and `channel-nack` are refused: `channel-receive` consumes the message
/// (at-most-once), so there is nothing left to settle. Telling the guest beats a no-op that
/// reports success while a nack(requeue) silently loses the message.
pub(crate) const ACK_UNSUPPORTED: &str = "channel-ack and channel-nack are not supported: channel-receive consumes the message (at-most-once delivery), so there is nothing left to settle";

/// Why `channel-subscribe` and `channel-unsubscribe` are refused: the guest ABI has no way to
/// deliver pushed messages to a guest.
pub(crate) const SUBSCRIBE_UNSUPPORTED: &str = "channel-subscribe is not supported: the guest ABI has no push delivery; poll the queue with channel-receive";

const SERIES: usize = ChannelOperation::ALL.len() * ChannelOutcome::ALL.len();

/// Counter handles of one actor's channel series, resolved on first use.
///
/// Resolving a counter hashes its labels and clones their strings; doing that on every host
/// call would put allocations on the messaging hot path. The label set is bounded (tenant and
/// namespace of the actor, 7 operations, 4 outcomes; never the guest-chosen channel name), so
/// at most 28 handles exist per actor and each is resolved at most once.
pub(crate) struct ChannelMetricHandles {
    counters: [OnceLock<Counter>; SERIES],
}

impl Default for ChannelMetricHandles {
    fn default() -> Self {
        Self {
            counters: std::array::from_fn(|_| OnceLock::new()),
        }
    }
}

impl ChannelMetricHandles {
    fn counter(&self, host: &HostFunctions, operation: ChannelOperation, outcome: ChannelOutcome) -> &Counter {
        let index = operation as usize * ChannelOutcome::ALL.len() + outcome as usize;
        self.counters[index].get_or_init(|| {
            metrics::counter!(
                "plexspaces_wasm_channel_operations_total",
                "tenant_id" => host.tenant_id.clone(),
                "namespace" => host.default_namespace.clone(),
                "operation" => operation.as_str(),
                "outcome" => outcome.as_str()
            )
        })
    }
}

/// Records one finished channel host call for the tenant and namespace of `host`.
pub(crate) fn record(host: &HostFunctions, operation: ChannelOperation, outcome: ChannelOutcome) {
    host.channel_metric_handles()
        .counter(host, operation, outcome)
        .increment(1);
}

/// Records a finished channel-service call (`Ok` is success, `Err` is an error).
pub(crate) fn record_result<T>(host: &HostFunctions, operation: ChannelOperation, result: &Result<T, String>) {
    let outcome = if result.is_ok() {
        ChannelOutcome::Success
    } else {
        ChannelOutcome::Error
    };
    record(host, operation, outcome);
}

#[cfg(test)]
mod tests {
    use super::*;
    use metrics::{
        Counter, CounterFn, Gauge, Histogram, HistogramFn, Key, KeyName, Metadata, Recorder,
        SharedString, Unit,
    };
    use std::sync::{Arc, Mutex};

    /// Records the label names and values of every registered key.
    #[derive(Clone, Default)]
    struct KeyRecorder {
        keys: Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>,
    }

    struct Noop;
    impl CounterFn for Noop {
        fn increment(&self, _: u64) {}
        fn absolute(&self, _: u64) {}
    }
    impl HistogramFn for Noop {
        fn record(&self, _: f64) {}
    }

    impl KeyRecorder {
        fn note(&self, key: &Key) {
            let labels = key
                .labels()
                .map(|l| (l.key().to_string(), l.value().to_string()))
                .collect();
            self.keys.lock().unwrap().push((key.name().to_string(), labels));
        }
    }

    impl Recorder for KeyRecorder {
        fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
            self.note(key);
            Counter::from_arc(Arc::new(Noop))
        }
        fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
            Gauge::noop()
        }
        fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
            self.note(key);
            Histogram::from_arc(Arc::new(Noop))
        }
    }

    #[test]
    fn series_carry_tenant_namespace_operation_and_outcome_but_never_the_channel() {
        let recorder = KeyRecorder::default();
        let host = HostFunctions::new().with_tenant("tenant-1".to_string(), "ns-1".to_string());
        metrics::with_local_recorder(&recorder, || {
            record(&host, ChannelOperation::Receive, ChannelOutcome::Empty);
        });
        let keys = recorder.keys.lock().unwrap();
        assert_eq!(keys.len(), 1, "only the recorded series is registered: {keys:?}");
        let (name, labels) = &keys[0];
        assert_eq!(name, "plexspaces_wasm_channel_operations_total");
        let label_names: Vec<_> = labels.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(label_names, ["tenant_id", "namespace", "operation", "outcome"]);
        assert!(labels.contains(&("tenant_id".to_string(), "tenant-1".to_string())));
        assert!(labels.contains(&("outcome".to_string(), "empty".to_string())));
    }

    #[test]
    fn handles_are_resolved_once_per_series() {
        let recorder = KeyRecorder::default();
        let host = HostFunctions::new().with_tenant("tenant-1".to_string(), "ns-1".to_string());
        metrics::with_local_recorder(&recorder, || {
            for _ in 0..100 {
                record(&host, ChannelOperation::Send, ChannelOutcome::Success);
            }
            record(&host, ChannelOperation::Send, ChannelOutcome::Error);
            record(&host, ChannelOperation::Ack, ChannelOutcome::Unsupported);
        });
        // One registration per distinct series, not per call.
        assert_eq!(recorder.keys.lock().unwrap().len(), 3);
    }

    #[test]
    fn every_operation_and_outcome_has_its_own_slot() {
        let mut slots = std::collections::HashSet::new();
        for operation in ChannelOperation::ALL {
            for outcome in ChannelOutcome::ALL {
                assert!(slots.insert(operation as usize * ChannelOutcome::ALL.len() + outcome as usize));
            }
        }
        assert_eq!(slots.len(), SERIES);
        assert!(slots.iter().all(|&slot| slot < SERIES));
    }
}
