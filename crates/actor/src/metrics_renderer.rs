// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Abstraction for rendering the current process metrics as Prometheus text.
//!
//! Implementations live in higher layers (for example `plexspaces-services`) that own
//! `metrics-exporter-prometheus`. Core depends only on this trait so `NodeMetrics` overlays
//! can parse exposition without pulling the exporter into `plexspaces-actor`.

/// Renders Prometheus text exposition for the in-process `metrics` recorder.
///
/// # Purpose
///
/// Provides a single integration point for dashboards and `Node::metrics()` to read
/// operational counters that are recorded on hot paths via the `metrics` crate.
pub trait MetricsPrometheusRenderer: Send + Sync {
    /// Returns a Prometheus text exposition snapshot (possibly empty).
    fn render_prometheus_text(&self) -> String;
}

/// A renderer that always returns the same exposition text, for tests of the readers of the
/// exposition (the dashboard, `/metrics`) that need a fixed, multi-tenant recorder without
/// installing the process-global one.
///
/// Defined once here (feature `test-support`) so the crates that test those readers share it.
#[cfg(any(test, feature = "test-support"))]
pub struct FixedRenderer(pub &'static str);

#[cfg(any(test, feature = "test-support"))]
impl MetricsPrometheusRenderer for FixedRenderer {
    fn render_prometheus_text(&self) -> String {
        self.0.to_string()
    }
}
