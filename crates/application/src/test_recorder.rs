// SPDX-License-Identifier: AGPL-3.0-or-later

//! In-process metrics recorder for asserting emitted series and their label sets.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Label names a bounded application series may carry.
const ALLOWED_LABELS: [&str; 3] = ["tenant_id", "namespace", "error_type"];

type SeriesId = (String, String, String);

/// Gauge and counter values by `(name, tenant_id, namespace)`.
#[derive(Default)]
pub(crate) struct GaugeRecorder {
    gauges: Mutex<HashMap<SeriesId, Arc<RecordedValue>>>,
    counters: Mutex<HashMap<SeriesId, Arc<RecordedValue>>>,
}

#[derive(Default)]
pub(crate) struct RecordedValue(Mutex<f64>);

impl metrics::GaugeFn for RecordedValue {
    fn increment(&self, value: f64) {
        *self.0.lock().unwrap() += value;
    }
    fn decrement(&self, value: f64) {
        *self.0.lock().unwrap() -= value;
    }
    fn set(&self, value: f64) {
        *self.0.lock().unwrap() = value;
    }
}

impl metrics::CounterFn for RecordedValue {
    fn increment(&self, value: u64) {
        *self.0.lock().unwrap() += value as f64;
    }
    fn absolute(&self, value: u64) {
        *self.0.lock().unwrap() = value as f64;
    }
}

fn series_id(key: &metrics::Key) -> SeriesId {
    let label = |name: &str| {
        key.labels()
            .find(|l| l.key() == name)
            .map(|l| l.value().to_string())
            .unwrap_or_default()
    };
    // Any other label (such as the application name) would be unbounded.
    assert!(
        key.labels().all(|l| ALLOWED_LABELS.contains(&l.key())),
        "unbounded label on {}",
        key.name()
    );
    (
        key.name().to_string(),
        label("tenant_id"),
        label("namespace"),
    )
}

impl metrics::Recorder for GaugeRecorder {
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        let counter = Arc::clone(
            self.counters
                .lock()
                .unwrap()
                .entry(series_id(key))
                .or_default(),
        );
        metrics::Counter::from_arc(counter)
    }
    fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        let gauge = Arc::clone(
            self.gauges
                .lock()
                .unwrap()
                .entry(series_id(key))
                .or_default(),
        );
        metrics::Gauge::from_arc(gauge)
    }
    fn register_histogram(
        &self,
        key: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        series_id(key);
        metrics::Histogram::noop()
    }
}

impl GaugeRecorder {
    pub(crate) fn value(&self, name: &str, tenant: &str, namespace: &str) -> Option<f64> {
        let id = (name.to_string(), tenant.to_string(), namespace.to_string());
        self.gauges
            .lock()
            .unwrap()
            .get(&id)
            .map(|g| *g.0.lock().unwrap())
    }

    /// Sum over all `error_type` values of the counter in one scope.
    pub(crate) fn counter(&self, name: &str, tenant: &str, namespace: &str) -> Option<f64> {
        let id = (name.to_string(), tenant.to_string(), namespace.to_string());
        self.counters
            .lock()
            .unwrap()
            .get(&id)
            .map(|c| *c.0.lock().unwrap())
    }

    pub(crate) fn scopes_of(&self, name: &str) -> Vec<(String, String)> {
        let mut scopes: Vec<_> = self
            .gauges
            .lock()
            .unwrap()
            .keys()
            .filter(|(n, ..)| n == name)
            .map(|(_, t, ns)| (t.clone(), ns.clone()))
            .collect();
        scopes.sort();
        scopes
    }
}

/// Runs `scenario` on a current-thread runtime so every emit lands in `recorder`.
pub(crate) fn with_gauge_recorder<F: std::future::Future>(
    recorder: &GaugeRecorder,
    scenario: F,
) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    metrics::with_local_recorder(recorder, || runtime.block_on(scenario))
}
