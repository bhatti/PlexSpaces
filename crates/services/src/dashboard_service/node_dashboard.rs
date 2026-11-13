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

//! The `GetNodeDashboard` and `GetDependencyHealth` RPCs: one node's summary, host metrics and
//! dependency health.

use std::collections::{HashMap, HashSet};
use tonic::{Request, Response, Status};

use plexspaces_proto::dashboard::v1::{
    GetDependencyHealthRequest, GetDependencyHealthResponse, GetNodeDashboardRequest,
    GetNodeDashboardResponse, NodeSummaryMetrics,
};
use plexspaces_proto::metrics::v1::{ComponentMetrics, SystemMetrics};
use plexspaces_proto::node::v1::{Node as ProtoNode, NodeMetrics as ProtoNodeMetrics};
use plexspaces_proto::system::v1::DetailedHealthCheck;

use super::applications::unpaged_applications_request;
use super::counts::TenantVisibility;
use super::scope::{tenant_view_of_node_metrics, RequestScope};
use super::service::DashboardServiceImpl;
use crate::host_metrics::{build_system_metrics, unix_now};

impl DashboardServiceImpl {
    pub(super) async fn get_node_dashboard_impl(
        &self,
        request: Request<GetNodeDashboardRequest>,
    ) -> Result<Response<GetNodeDashboardResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        if req.node_id.is_empty() {
            return Err(Status::invalid_argument("node_id is required"));
        }

        // A node dashboard is shown for the caller's own tenant: the system scope names none.
        let scope = self.scope_of_request(&metadata, &extensions, "").await?;
        let system_scope = scope.system_scope;
        let tenant_id = scope.tenant_id.clone().filter(|_| !system_scope);
        let (local_node_id, node_id, is_local) = self.resolve_requested_node(&req.node_id).await?;

        let (node, node_metrics) = self
            .node_with_metrics(&node_id, &local_node_id, system_scope)
            .await?;

        // One walk of the actor registry feeds both the summary and the system metrics: the
        // registry is scanned under its lock, so a second scan per request is pure cost, and
        // two scans could disagree about a registration made in between.
        let actors_by_type = self
            .actors_by_type_in_scope(&TenantVisibility {
                system_scope,
                tenant_id: tenant_id.as_deref(),
                caller: &scope.caller,
            })
            .await;
        let summary = self
            .node_summary(&node_id, &scope, actors_by_type.clone())
            .await?;

        let host_visible = system_scope && is_local;
        let system_metrics = self.system_metrics(host_visible, actors_by_type).await;
        // Dependency health describes THIS node only (see `get_dependency_health_impl`), so the
        // dashboard of another node carries none instead of this node's figures under its name.
        let dependency_health = if is_local {
            Some(self.get_dependency_health_internal(true).await)
        } else {
            None
        };

        Ok(Response::new(GetNodeDashboardResponse {
            request_id: req.request_id.clone(),
            node: Some(node),
            node_metrics,
            system_metrics: Some(system_metrics),
            summary: Some(summary),
            dependency_health,
        }))
    }

    /// This node's id, the id of the node a request names and whether that is this node:
    /// "local" and this node's id name the same node, like on the other node-targeted views.
    ///
    /// # Errors
    /// `Internal` when the node has no configuration to take its id from.
    async fn resolve_requested_node(
        &self,
        requested: &str,
    ) -> Result<(String, String, bool), Status> {
        let local_node_id = self
            .service_locator
            .get_node_config()
            .await
            .filter(|c| !c.id.is_empty())
            .map(|c| c.id)
            .ok_or_else(|| Status::internal("NodeConfig not registered in ServiceLocator"))?;
        let is_local = Self::is_local_node_id(&local_node_id, requested);
        let node_id = if is_local { local_node_id.clone() } else { requested.to_string() };
        Ok((local_node_id, node_id, is_local))
    }

    /// Application and tenant totals of a node, as the request's scope sees them, with the
    /// actor counts `actors_by_type` already taken in that scope.
    async fn node_summary(
        &self,
        node_id: &str,
        scope: &RequestScope,
        actors_by_type: HashMap<String, u32>,
    ) -> Result<NodeSummaryMetrics, Status> {
        // The system scope lists no single tenant here; a tenant lists its own.
        let tenant_id = scope.tenant_id.as_deref().filter(|_| !scope.system_scope);
        // Counted without reading live status: the node dashboard needs a number, not rows.
        let total_applications = self
            .application_totals_from_registry(
                &unpaged_applications_request(node_id.to_string(), tenant_id),
                scope,
            )
            .await?
            .count;

        // Count tenants from DB (authoritative source); a tenant never learns how many others exist
        let total_tenants = self
            .tenant_count(scope.system_scope, tenant_id, HashSet::new(), 0)
            .await;

        Ok(NodeSummaryMetrics {
            total_tenants,
            total_applications,
            actors_by_type,
        })
    }

    /// The node row and its metrics, local or fetched from the peer; outside the system scope
    /// both are cut down to what a tenant may see.
    async fn node_with_metrics(
        &self,
        node_id: &str,
        local_node_id: &str,
        system_scope: bool,
    ) -> Result<(ProtoNode, Option<ProtoNodeMetrics>), Status> {
        let (mut node, mut node_metrics) = if Self::is_local_node_id(local_node_id, node_id) {
            // The row already carries the one snapshot of the local metrics.
            let node = self.node_to_proto().await?;
            let metrics = node.metrics.clone();
            (node, metrics)
        } else {
            self.remote_node_with_metrics(node_id).await?
        };

        if !system_scope {
            node.metrics = node.metrics.take().map(tenant_view_of_node_metrics);
            node.cluster_name.clear();
            node_metrics = node_metrics.map(tenant_view_of_node_metrics);
        }
        Ok((node, node_metrics))
    }

    /// `GetDependencyHealth`: the health of the dependencies of THIS node (database, storage,
    /// peers). The request names this node (by its id, `local` or nothing) and the response
    /// carries this node's real id.
    ///
    /// Decision: no caller scope is read (no tenant data), and another node is
    /// `InvalidArgument` (docs/services.md, "Scoping decisions").
    ///
    /// # Errors
    /// `InvalidArgument` when `node_id` names another node.
    pub(super) async fn get_dependency_health_impl(
        &self,
        request: Request<GetDependencyHealthRequest>,
    ) -> Result<Response<GetDependencyHealthResponse>, Status> {
        let req = request.into_inner();
        let local_id = self.local_node_id_string().await;
        if !Self::is_local_node_id(&local_id, &req.node_id) {
            return Err(Status::invalid_argument(
                "dependency health is available for this node only",
            ));
        }

        let health_check = self
            .get_dependency_health_internal(req.include_non_critical)
            .await;

        Ok(Response::new(GetDependencyHealthResponse {
            request_id: req.request_id.clone(),
            health_check: Some(health_check),
            node_id: local_id,
        }))
    }

    /// Get dependency health status
    async fn get_dependency_health_internal(
        &self,
        include_non_critical: bool,
    ) -> DetailedHealthCheck {
        // Use health reporter access if available
        if let Some(health_access) = &self.health_reporter_access {
            health_access
                .get_detailed_health(include_non_critical)
                .await
        } else {
            // Fallback: return empty health check if health reporter not available
            DetailedHealthCheck {
                overall_status: plexspaces_proto::system::v1::HealthStatus::HealthStatusUnhealthy
                    as i32,
                component_checks: vec![],
                dependency_checks: vec![],
                critical_dependencies_healthy: false,
                non_critical_dependencies_healthy: false,
            }
        }
    }

    /// The `system_metrics` of a node dashboard.
    ///
    /// Visibility rule: host CPU, memory, disk and network describe the whole machine and so
    /// every tenant on it. The caller passes `host_visible` only for the system scope and only
    /// when the request names this node; a tenant caller gets just the actor counts of its own
    /// tenant, and a remote node's dashboard never shows this machine's numbers.
    /// `active_actors_by_type` is the count already taken in the request's scope. The VM, tuple
    /// space, subscription and transaction counters are not tracked and stay unset (zero).
    async fn system_metrics(
        &self,
        host_visible: bool,
        active_actors_by_type: HashMap<String, u32>,
    ) -> SystemMetrics {
        let host = if host_visible {
            self.host_metrics.snapshot_async().await
        } else {
            None
        };
        let components = ComponentMetrics {
            active_actors_by_type,
            ..Default::default()
        };
        build_system_metrics(host.as_deref(), Some(components), unix_now())
    }
}
