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
//! The handle lives in a module-level `OnceLock` because the `metrics` facade installs a single
//! global recorder per process; service startup calls [`install_metrics_recorder`] before
//! registering other services (see `service_locator::initialize_services_impl`).

use std::sync::OnceLock;

use metrics_exporter_prometheus::PrometheusHandle;
use plexspaces_proto::node::v1::MetricsConfig;

static PROM_HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// Each quantile is a separate series per label set, so histograms default to p50/p90.
const DEFAULT_QUANTILES: [f64; 2] = [0.5, 0.9];

/// Builder with the configured (or default) summary quantiles applied to every histogram.
///
/// # Panics
///
/// Panics if the quantiles are invalid (see
/// [`plexspaces_common::metrics_config::validate_metrics_quantiles`]); release files are
/// validated at parse time, so this only fires for hand-built specs.
pub(super) fn prometheus_builder(
    config: &MetricsConfig,
) -> metrics_exporter_prometheus::PrometheusBuilder {
    let quantiles = if config.quantiles.is_empty() {
        DEFAULT_QUANTILES.as_slice()
    } else {
        config.quantiles.as_slice()
    };
    plexspaces_common::metrics_config::validate_metrics_quantiles(quantiles)
        .unwrap_or_else(|e| panic!("invalid metrics config: {e}"));
    metrics_exporter_prometheus::PrometheusBuilder::new()
        .set_quantiles(quantiles)
        .unwrap_or_else(|e| panic!("invalid metrics quantiles {quantiles:?}: {e}"))
}

/// Install the global Prometheus recorder once per process; returns a handle for scrape/render.
///
/// The recorder is process-global, so the first caller's `config` wins; later calls return the
/// existing handle.
///
/// # Panics
///
/// Panics if installation fails (for example a non-Prometheus global recorder was already
/// installed).
pub fn install_metrics_recorder(config: &MetricsConfig) -> PrometheusHandle {
    PROM_HANDLE
        .get_or_init(|| {
            prometheus_builder(config)
                .install_recorder()
                .unwrap_or_else(|e| panic!("failed to install metrics recorder: {e}"))
        })
        .clone()
}

/// Bridges [`PrometheusHandle`] to [`plexspaces_actor::MetricsPrometheusRenderer`].
pub struct PrometheusHandleRenderer(PrometheusHandle);

impl PrometheusHandleRenderer {
    /// Creates a renderer that shares the same underlying recorder as [`super::MetricsServiceImpl`].
    pub fn new(handle: PrometheusHandle) -> Self {
        Self(handle)
    }
}

impl plexspaces_actor::MetricsPrometheusRenderer for PrometheusHandleRenderer {
    fn render_prometheus_text(&self) -> String {
        self.0.render()
    }
}
