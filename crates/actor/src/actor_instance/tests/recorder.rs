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

//! A metrics recorder that remembers which counter series were registered and counts increments
//! per series.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use metrics::{
    Counter, CounterFn, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit,
};

/// One counter handle: adds to the recorder-wide total and to its own series total.
struct Total {
    all: Arc<AtomicU64>,
    own: Arc<AtomicU64>,
}

impl CounterFn for Total {
    fn increment(&self, value: u64) {
        self.all.fetch_add(value, Ordering::SeqCst);
        self.own.fetch_add(value, Ordering::SeqCst);
    }

    fn absolute(&self, value: u64) {
        self.all.store(value, Ordering::SeqCst);
        self.own.store(value, Ordering::SeqCst);
    }
}

/// Registered series as (name, labels).
type Series = Vec<(String, Vec<(String, String)>)>;

/// Whether `labels` contain every `(key, value)` pair of `wanted`.
fn has_labels(labels: &[(String, String)], wanted: &[(&str, &str)]) -> bool {
    wanted
        .iter()
        .all(|(k, v)| labels.iter().any(|(lk, lv)| lk == k && lv == v))
}

/// Records every counter registration (one per `metrics::counter!` call, so the order of
/// registrations is the order of events); all counters share one increment total.
#[derive(Default)]
pub(super) struct RegistrationRecorder {
    total: Arc<AtomicU64>,
    counters: Mutex<Series>,
    counter_totals: Mutex<Vec<Arc<AtomicU64>>>,
}

impl RegistrationRecorder {
    /// Sum of all increments across all counters.
    pub(super) fn total(&self) -> u64 {
        self.total.load(Ordering::SeqCst)
    }

    /// Every counter registration seen so far.
    pub(super) fn counters(&self) -> Series {
        self.counters.lock().unwrap().clone()
    }

    /// Whether a counter named `name` was registered.
    pub(super) fn registered(&self, name: &str) -> bool {
        self.counters().iter().any(|(n, _)| n == name)
    }

    /// Sum of the increments of every counter series named `name` that carries all of `labels`.
    pub(super) fn counter_sum(&self, name: &str, labels: &[(&str, &str)]) -> u64 {
        let series = self.counters.lock().unwrap();
        let totals = self.counter_totals.lock().unwrap();
        series
            .iter()
            .zip(totals.iter())
            .filter(|((n, l), _)| n == name && has_labels(l, labels))
            .map(|(_, total)| total.load(Ordering::SeqCst))
            .sum()
    }

    /// The recorded lifecycle transitions as (from, to), in the order they happened.
    pub(super) fn transitions(&self) -> Vec<(String, String)> {
        self.counters()
            .into_iter()
            .filter(|(name, _)| name == "plexspaces_actor_state_transitions_total")
            .map(|(_, labels)| {
                let label = |key: &str| {
                    labels
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.clone())
                        .unwrap()
                };
                (label("from"), label("to"))
            })
            .collect()
    }
}

impl Recorder for RegistrationRecorder {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        let labels = key
            .labels()
            .map(|l| (l.key().to_string(), l.value().to_string()))
            .collect();
        let own = Arc::new(AtomicU64::new(0));
        self.counters
            .lock()
            .unwrap()
            .push((key.name().to_string(), labels));
        self.counter_totals.lock().unwrap().push(Arc::clone(&own));
        Counter::from_arc(Arc::new(Total {
            all: Arc::clone(&self.total),
            own,
        }))
    }

    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }

    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}
