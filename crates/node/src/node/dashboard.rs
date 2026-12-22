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

//! The dashboard service instances of a node, which exist only with the `dashboard` feature.
//!
//! Keeping the feature switch in this one module lets the gRPC and HTTP assembly modules handle
//! the dashboard as plain optional values instead of repeating `cfg` blocks around each use.

use plexspaces_actor::PlexSpacesHealthReporter;
use plexspaces_services::host_metrics::HostMetricsSampler;
use plexspaces_services::ServiceLocatorImpl;
use std::sync::Arc;

/// Dashboard service instances: one for gRPC and one shared with the HTTP gateway.
///
/// They are separate instances over the same `ServiceLocator`, so they see the same data.
pub(super) struct DashboardServices {
    /// Instance served over gRPC; consumed when the gRPC server is assembled.
    #[cfg(feature = "dashboard")]
    pub(super) grpc: Option<plexspaces_dashboard::DashboardServiceImpl>,
    /// Instance behind the HTTP gateway.
    pub(super) http: Option<Arc<plexspaces_services::dashboard_service::DashboardServiceImpl>>,
}

/// Health reporter access wrapper that avoids a circular dependency between the dashboard
/// and the node crates.
#[cfg(feature = "dashboard")]
struct HealthReporterAccessImpl {
    health_reporter: Arc<PlexSpacesHealthReporter>,
}

#[cfg(feature = "dashboard")]
#[async_trait::async_trait]
impl plexspaces_dashboard::HealthReporterAccess for HealthReporterAccessImpl {
    async fn get_detailed_health(
        &self,
        include_non_critical: bool,
    ) -> plexspaces_proto::system::v1::DetailedHealthCheck {
        self.health_reporter
            .get_detailed_health(include_non_critical)
            .await
    }
}

#[cfg(feature = "dashboard")]
impl DashboardServices {
    /// Creates both dashboard instances with access to the health reporter. They share the one
    /// workflow storage the node opened once for itself and its workflow runner
    /// (`workflow_runner.rs`); without one the node still serves, and `GetWorkflows` answers that
    /// no workflow storage is configured.
    pub(super) async fn new(
        service_locator: Arc<ServiceLocatorImpl>,
        health_reporter: Arc<PlexSpacesHealthReporter>,
        host_metrics: Arc<HostMetricsSampler>,
        process_sampler: Arc<std::sync::Mutex<plexspaces_actor::ProcessResourceSampler>>,
        workflow_storage: Option<Arc<dyn plexspaces_workflow::WorkflowStorage>>,
        node_started_at: tokio::time::Instant,
        metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    ) -> Self {
        use plexspaces_dashboard::DashboardServiceImpl;
        let health_access = Arc::new(HealthReporterAccessImpl { health_reporter });

        // Create gRPC instance
        let grpc_instance = DashboardServiceImpl::with_health_reporter(
            service_locator.clone(),
            health_access.clone(),
            host_metrics.clone(),
            process_sampler.clone(),
            workflow_storage.clone(),
            node_started_at,
            metrics.clone(),
        );

        // Create HTTP instance (wrapped in Arc for sharing)
        let http_instance = Arc::new(DashboardServiceImpl::with_health_reporter(
            service_locator,
            health_access,
            host_metrics,
            process_sampler,
            workflow_storage,
            node_started_at,
            metrics,
        ));

        DashboardServices {
            grpc: Some(grpc_instance),
            http: Some(http_instance),
        }
    }
}

#[cfg(not(feature = "dashboard"))]
impl DashboardServices {
    /// Without the feature there is no dashboard.
    pub(super) async fn new(
        _service_locator: Arc<ServiceLocatorImpl>,
        _health_reporter: Arc<PlexSpacesHealthReporter>,
        _host_metrics: Arc<HostMetricsSampler>,
        _process_sampler: Arc<std::sync::Mutex<plexspaces_actor::ProcessResourceSampler>>,
        _workflow_storage: Option<Arc<dyn plexspaces_workflow::WorkflowStorage>>,
        _node_started_at: tokio::time::Instant,
        _metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    ) -> Self {
        DashboardServices { http: None }
    }
}
