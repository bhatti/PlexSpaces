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

//! The [`DashboardServiceImpl`] type and its constructors. The behavior lives in the sibling
//! modules, each of which adds an `impl DashboardServiceImpl` block for its own concern.

use std::sync::Arc;

use plexspaces_actor::{
    ProcessResourceSampler, ServiceLocator as ServiceLocatorTrait, ServiceLocator,
};
use crate::host_metrics::HostMetricsSampler;
use plexspaces_proto::system::v1::DetailedHealthCheck;
use plexspaces_workflow::storage::WorkflowStorage;

/// Trait for accessing detailed health information
///
/// ## Purpose
/// Abstracts health reporter access to avoid circular dependency between dashboard and node crates.
/// Dashboard can use this trait to get dependency health without importing node crate.
#[async_trait::async_trait]
pub trait HealthReporterAccess: Send + Sync {
    /// Get detailed health check with dependency information
    async fn get_detailed_health(&self, include_non_critical: bool) -> DetailedHealthCheck;
}

/// Dashboard Service implementation
pub struct DashboardServiceImpl {
    /// Service locator for accessing all services
    pub(super) service_locator: Arc<dyn ServiceLocator>,

    /// A trait object because the health reporter lives in the node crate, above this one.
    pub(super) health_reporter_access: Arc<dyn HealthReporterAccess>,

    /// Optional tenant repository for accurate tenant count in summary.
    pub(super) tenant_repo: tokio::sync::RwLock<Option<Arc<dyn crate::user_service::TenantRepository>>>,

    /// Reused process sampler for local node dashboard metrics.
    pub(super) process_sampler: Arc<std::sync::Mutex<ProcessResourceSampler>>,

    /// The node's start instant, injected so every service of the node reports one uptime.
    pub(super) started_at: tokio::time::Instant,

    /// The node-wide host sampler, shared with the system service. Its figures are served in the
    /// system scope for the local node only (see `system_metrics`).
    pub(super) host_metrics: Arc<HostMetricsSampler>,

    /// The workflow storage `GetWorkflows` reads, opened once where the service is built (see
    /// [`open_workflow_storage`](super::open_workflow_storage)); `None` when the node has none.
    pub(super) workflow_storage: Option<Arc<dyn WorkflowStorage>>,

    /// The node's metrics service: the source of the Prometheus text every metric view reads.
    pub(super) metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,

    /// The peers the dashboard cannot reach right now (log state changes, not every failure).
    pub(super) peer_health: super::peer_health::PeerHealth,
}

impl DashboardServiceImpl {
    /// Builds the dashboard over the node's own start instant and samplers, so it reports what
    /// the node service reports. Without `workflow_storage`, `GetWorkflows` answers
    /// `FAILED_PRECONDITION`.
    pub fn with_health_reporter(
        service_locator: Arc<dyn ServiceLocatorTrait>,
        health_reporter_access: Arc<dyn HealthReporterAccess>,
        host_metrics: Arc<HostMetricsSampler>,
        process_sampler: Arc<std::sync::Mutex<ProcessResourceSampler>>,
        workflow_storage: Option<Arc<dyn WorkflowStorage>>,
        started_at: tokio::time::Instant,
        metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    ) -> Self {
        Self {
            service_locator,
            health_reporter_access,
            tenant_repo: tokio::sync::RwLock::new(None),
            process_sampler,
            started_at,
            host_metrics,
            workflow_storage,
            metrics,
            peer_health: Default::default(),
        }
    }

    /// Injected after construction (the repository is owned by the user service); the summary's
    /// tenant count reads it.
    pub async fn set_tenant_repo(&self, repo: Arc<dyn crate::user_service::TenantRepository>) {
        *self.tenant_repo.write().await = Some(repo);
    }

    /// The locator the handlers resolve every other service through.
    pub fn service_locator(&self) -> &Arc<dyn ServiceLocatorTrait> {
        &self.service_locator
    }
}
