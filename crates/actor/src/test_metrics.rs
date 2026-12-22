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

//! Test helper that records which label keys each metric series was emitted with.
//!
//! Metric tests assert the exact label key set per series name, so a per-instance label
//! (an actor id, a free-form error string) cannot slip back into a series.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use metrics_util::debugging::DebuggingRecorder;

/// Label key sets per series name: every distinct sorted list of label keys seen for it.
pub type SeriesKeys = BTreeMap<String, Vec<Vec<String>>>;

/// Runs `emit` under a fresh recorder and returns the label keys of every series it created.
pub fn series_label_keys(emit: impl FnOnce()) -> SeriesKeys {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, emit);

    let mut sets: BTreeMap<String, BTreeSet<Vec<String>>> = BTreeMap::new();
    for (key, ..) in snapshotter.snapshot().into_vec() {
        let mut keys: Vec<String> = key.key().labels().map(|l| l.key().to_string()).collect();
        keys.sort();
        sets.entry(key.key().name().to_string())
            .or_default()
            .insert(keys);
    }
    sets.into_iter()
        .map(|(name, keys)| (name, keys.into_iter().collect()))
        .collect()
}

/// Like [`series_label_keys`] for an async scenario, driven on a current-thread runtime so every
/// task emits on the recording thread.
pub fn series_label_keys_async<F: Future>(scenario: F) -> SeriesKeys {
    series_label_keys(|| block_on_current_thread(scenario))
}

/// Drives `scenario` on a fresh current-thread runtime, so every task it spawns emits metrics
/// on the calling thread (where the local recorder is installed).
fn block_on_current_thread<F: Future>(scenario: F) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(scenario);
}

/// Counter values per series: series name and sorted `(label key, label value)` pairs.
pub type CounterTotals = BTreeMap<(String, Vec<(String, String)>), u64>;

/// Like [`series_label_keys_async`] but returns the counter values, for tests that tell series
/// apart by a label value (for example the `source` of the health probe counters).
pub fn counter_totals_async<F: Future>(scenario: F) -> CounterTotals {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || block_on_current_thread(scenario));
    counter_totals(&snapshotter)
}

/// Like [`counter_totals_async`] with the runtime created paused (`start_paused`), so timers
/// advance virtually and exactly, for tests that assert counters of a time-driven scenario.
pub fn counter_totals_async_paused<F: Future>(scenario: F) -> CounterTotals {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime")
            .block_on(scenario);
    });
    counter_totals(&snapshotter)
}

/// The counter values recorded so far through `snapshotter`, for tests that install their own
/// recorder (for example with `metrics::set_default_local_recorder` under `start_paused`).
pub fn counter_totals(snapshotter: &metrics_util::debugging::Snapshotter) -> CounterTotals {
    use metrics_util::debugging::DebugValue;

    let mut totals = CounterTotals::new();
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        if let DebugValue::Counter(count) = value {
            let mut labels: Vec<(String, String)> = key
                .key()
                .labels()
                .map(|label| (label.key().to_string(), label.value().to_string()))
                .collect();
            labels.sort();
            *totals
                .entry((key.key().name().to_string(), labels))
                .or_default() += count;
        }
    }
    totals
}

/// Sum of the counter series `name` that carry the label `label_key` = `label_value`.
pub fn counter_sum(totals: &CounterTotals, name: &str, label_key: &str, label_value: &str) -> u64 {
    totals
        .iter()
        .filter(|((series, labels), _)| {
            series == name
                && labels
                    .iter()
                    .any(|(key, value)| key == label_key && value == label_value)
        })
        .map(|(_, count)| count)
        .sum()
}

/// The sorted key list `keys`, for expected values.
pub fn keys(keys: &[&str]) -> Vec<String> {
    let mut keys: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
    keys.sort();
    keys
}
