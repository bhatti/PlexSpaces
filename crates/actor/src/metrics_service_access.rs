// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
//! MetricsServiceAccess — re-exported from `plexspaces-service-traits`.

pub use plexspaces_service_traits::metrics::{
    MetricScopeAdmission, MetricsServiceAccess, NoMetricScopes,
};

/// A metrics service that always exposes the same Prometheus text, for tests of the readers of
/// the exposition (the dashboard, `/metrics`, node metrics) that need a fixed, multi-tenant
/// recorder without installing the process-global one. Admits no scope.
///
/// Defined once here (feature `test-support`) so the crates that test those readers share it.
#[cfg(any(test, feature = "test-support"))]
pub struct FixedMetricsText(pub &'static str);

#[cfg(any(test, feature = "test-support"))]
impl MetricScopeAdmission for FixedMetricsText {
    fn admit_scope(&self, _tenant_id: &str, _namespace: &str) {}
}

#[cfg(any(test, feature = "test-support"))]
#[async_trait::async_trait]
impl MetricsServiceAccess for FixedMetricsText {
    async fn export_prometheus_text(&self) -> String {
        self.0.to_string()
    }
}
