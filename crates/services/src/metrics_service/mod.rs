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

//! Metrics Service: unified Prometheus export via `metrics` + `metrics-exporter-prometheus`.
//!
//! Typed `Record*` RPCs map to R.E.D. series with namespace labels. Recording is synchronous
//! and allocation-light on the hot path; gRPC handlers return as soon as updates complete.
//!
//! ## Layout
//!
//! - `recorder`: the process-wide Prometheus recorder (a `OnceLock`, installed once at startup
//!   by [`install_metrics_recorder`]) and its renderer.
//! - `red`: the R.E.D. recorders of the typed `Record*` RPCs, folding caller strings into
//!   closed label sets.
//! - `user_series`: `RecordMetric` validation and the per-tenant series caps.
//! - `exposition`: parsing exposition text back into samples for `GetMetrics` and dashboards.
//! - `definitions`: the metric catalogue served by `ListMetricDefinitions`.
//! - `scope_admission`: the shared admission of an established request scope into a service's
//!   own bounded labels and those of the metrics service.
//! - `service`: [`MetricsServiceImpl`], the gRPC and in-process facets.

mod definitions;
mod exposition;
mod recorder;
mod red;
mod scope_admission;
mod service;
mod user_series;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use metrics_exporter_prometheus::PrometheusHandle;

pub use recorder::install_metrics_recorder;
pub(crate) use recorder::spawn_upkeep;
pub use red::ACTIVATION_TYPES;
pub use service::{MetricsServiceImpl, NO_BUILTIN_RECORDER};
pub use user_series::{MAX_USER_METRIC_SERIES, MAX_USER_METRIC_SERIES_PER_TENANT};

pub(crate) use definitions::unified_metric_definitions;
pub use exposition::MetricsVisibility;
pub(crate) use exposition::{metric_name_matches, parse_prometheus_text};
pub(crate) use scope_admission::admit_established_scope;
#[cfg(test)]
pub(crate) use test_support::RecordingMetricsAccess;
