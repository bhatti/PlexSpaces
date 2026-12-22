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
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public
// General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! The process-wide Prometheus recorder and its render handle.
//!
//! The handle lives in a module-level slot because the `metrics` facade installs a single
//! global recorder per process; service startup calls [`install_metrics_recorder`] before
//! registering other services (see `service_locator::initialize_services_impl`). An application
//! that installed its own recorder sets `MetricsConfig.external_recorder` and the node installs
//! none.
//!
//! The Prometheus recorder buffers histogram samples until they are drained, and a scrape is
//! the only drain, so [`run_upkeep`] must run without one or memory grows with traffic.

use std::sync::Mutex;
use std::time::Duration;

use metrics_exporter_prometheus::PrometheusHandle;
use plexspaces_actor::ServiceInitError;
use plexspaces_proto::node::v1::MetricsConfig;

/// Held for the whole check-and-install so two nodes starting together cannot both install, or
/// one of them see a failure that the other's success caused.
static PROM_HANDLE: Mutex<Option<PrometheusHandle>> = Mutex::new(None);

/// How often the recorder's histogram buffers are drained.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(1);

/// Each quantile is a separate series per label set, so histograms default to p50/p90.
const DEFAULT_QUANTILES: [f64; 2] = [0.5, 0.9];

/// Builder with the configured (or default) summary quantiles applied to every histogram.
///
/// # Errors
///
/// [`ServiceInitError::ConfigInvalid`] if the quantiles are invalid (see
/// [`plexspaces_common::metrics_config::validate_metrics_quantiles`]); release files are
/// validated at parse time, so this only fires for hand-built specs.
pub(super) fn prometheus_builder(
    config: &MetricsConfig,
) -> Result<metrics_exporter_prometheus::PrometheusBuilder, ServiceInitError> {
    let quantiles = if config.quantiles.is_empty() {
        DEFAULT_QUANTILES.as_slice()
    } else {
        config.quantiles.as_slice()
    };
    plexspaces_common::metrics_config::validate_metrics_quantiles(quantiles)
        .map_err(|e| ServiceInitError::ConfigInvalid(format!("invalid metrics config: {e}")))?;
    metrics_exporter_prometheus::PrometheusBuilder::new()
        .set_quantiles(quantiles)
        .map_err(|e| {
            ServiceInitError::ConfigInvalid(format!("invalid metrics quantiles {quantiles:?}: {e}"))
        })
}

/// Installs the global Prometheus recorder once per process and returns a handle for scrape and
/// render; `None` when `config.external_recorder` says the application owns the recorder.
///
/// The recorder is process-global, so the first caller's `config` wins; later calls return the
/// existing handle.
///
/// # Errors
///
/// [`ServiceInitError::MetricsRecorderUnavailable`] when another recorder already owns the
/// process and `external_recorder` is not set.
pub fn install_metrics_recorder(
    config: &MetricsConfig,
) -> Result<Option<PrometheusHandle>, ServiceInitError> {
    if config.external_recorder {
        return Ok(None);
    }
    let mut installed = PROM_HANDLE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(handle) = installed.as_ref() {
        return Ok(Some(handle.clone()));
    }
    let handle = prometheus_builder(config)?.install_recorder().map_err(|e| {
        ServiceInitError::MetricsRecorderUnavailable(format!(
            "{e}; set `runtime.metrics.external_recorder` when the application installs the recorder"
        ))
    })?;
    *installed = Some(handle.clone());
    Ok(Some(handle))
}

/// Drains `handle`'s histogram buffers every [`UPKEEP_INTERVAL`] until the task is dropped or
/// aborted. A task per node is enough: upkeep is idempotent and safe to run concurrently.
pub(crate) fn spawn_upkeep(handle: PrometheusHandle) -> tokio::task::JoinHandle<()> {
    spawn_every_interval(move || handle.run_upkeep())
}

/// Runs `job` once per [`UPKEEP_INTERVAL`] (the first run is immediate).
fn spawn_every_interval(job: impl Fn() + Send + 'static) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(UPKEEP_INTERVAL);
        loop {
            tick.tick().await;
            job();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use metrics::Recorder;

    #[tokio::test(start_paused = true)]
    async fn the_job_runs_once_per_interval_until_aborted() {
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = runs.clone();
        let task = spawn_every_interval(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let seen = || runs.load(std::sync::atomic::Ordering::SeqCst);

        tokio::task::yield_now().await;
        assert_eq!(seen(), 1, "the first run is immediate");
        for expected in 2..=5 {
            tokio::time::advance(UPKEEP_INTERVAL).await;
            tokio::task::yield_now().await;
            assert_eq!(seen(), expected, "one run per interval, no scrape involved");
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::advance(UPKEEP_INTERVAL * 3).await;
        assert_eq!(seen(), 5, "an aborted task never runs again");
    }

    #[tokio::test(start_paused = true)]
    async fn the_node_upkeep_task_keeps_a_recorders_samples_readable() {
        let recorder = prometheus_builder(&MetricsConfig::default())
            .unwrap()
            .build_recorder();
        let handle = recorder.handle();
        let key = metrics::Key::from_name("upkeep_test_seconds");
        let meta = metrics::Metadata::new("t", metrics::Level::INFO, None);
        let histogram = recorder.register_histogram(&key, &meta);
        let task = spawn_upkeep(handle.clone());
        for _ in 0..1_000 {
            histogram.record(0.25);
        }
        tokio::time::advance(UPKEEP_INTERVAL * 3).await;
        tokio::task::yield_now().await;
        assert!(handle.render().contains("upkeep_test_seconds_count 1000"));
        task.abort();
    }
}
