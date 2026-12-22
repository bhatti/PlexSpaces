// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! In-process access to the unified metrics pipeline.

use async_trait::async_trait;

/// Lets trusted node code give a `(tenant_id, namespace)` its own metric series.
///
/// The typed `Record*` RPCs of the metrics service label by tenant and namespace, which are
/// request input, so only scopes admitted through this trait get their own series; all others
/// share one `__other__` series. Call it only where the node itself establishes a verified
/// scope (an actor registering, an application starting, a tuple space being opened for an
/// authenticated tenant), never with unverified request input: admitted scopes are never
/// evicted, so admitting input would let a caller use up the slots.
pub trait MetricScopeAdmission: Send + Sync {
    /// Gives `namespace` in `tenant_id` its own series, within the metrics service's caps.
    fn admit_scope(&self, tenant_id: &str, namespace: &str);
}

/// Admission for components that run without a metrics service (unit tests, tools): admits
/// nothing, so their traffic stays under the shared `__other__` series.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoMetricScopes;

impl MetricScopeAdmission for NoMetricScopes {
    fn admit_scope(&self, _tenant_id: &str, _namespace: &str) {}
}

/// Local metrics API mirroring read paths of gRPC `MetricsService`.
///
/// Implemented by `plexspaces_services::metrics_service::MetricsServiceImpl`.
#[async_trait]
pub trait MetricsServiceAccess: MetricScopeAdmission {
    /// Full Prometheus text exposition for this process.
    ///
    /// Decision: the text is the only read path. Readers that need samples or definitions
    /// derive them from this text with the service's own `parse_prometheus_text` and
    /// `MetricsVisibility`, so one visibility rule applies to the samples and to the text.
    /// Rejected alternative: separate unfiltered sample and definition getters (a reader could
    /// skip the visibility rule).
    async fn export_prometheus_text(&self) -> String;

    /// Whether the node's own Prometheus recorder is installed. False when the application owns
    /// the process-wide recorder; the built-in exposition then has nothing to show.
    fn has_builtin_recorder(&self) -> bool {
        true
    }
}
