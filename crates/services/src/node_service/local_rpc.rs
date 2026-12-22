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

//! Node-local RPCs: metrics, capacity, deployed applications and health. They answer only for
//! the node that receives them.

use std::time::SystemTime;

use prost_types::Timestamp;
use tonic::{Request, Response, Status};

use plexspaces_proto::node::v1::{
    CalculateCapacityRequest, GetHealthRequest, GetHealthResponse, GetMetricsRequest,
    ListNodeApplicationsRequest, ListNodeApplicationsResponse, NodeApplicationInfo, NodeCapacity,
    NodeHealthStatus, NodeMetrics,
};

use super::service::NodeServiceImpl;

/// An application row of this node, with the status as its enum name.
fn node_application_info(
    info: plexspaces_proto::application::v1::ApplicationInfo,
) -> NodeApplicationInfo {
    // Convert status enum value to string
    let status_str =
        match plexspaces_proto::application::v1::ApplicationStatus::try_from(info.status) {
            Ok(s) => format!("{:?}", s),
            Err(_) => "Unknown".to_string(),
        };
    NodeApplicationInfo {
        name: info.name,
        version: info.version,
        status: status_str,
        started_at: info.deployed_at, // Use deployed_at as started_at
        actor_count: info
            .metrics
            .as_ref()
            .map(|m| m.actor_counts.get("total").copied().unwrap_or(0) as i32)
            .unwrap_or(0),
        metadata: std::collections::HashMap::new(), // ApplicationInfo doesn't have metadata field
    }
}

impl NodeServiceImpl {
    pub(super) async fn get_metrics_rpc(
        &self,
        request: Request<GetMetricsRequest>,
    ) -> Result<Response<NodeMetrics>, Status> {
        let _ctx = self.extract_context(&request).await?;
        let req = request.into_inner();

        // Only return metrics for local node
        self.ensure_local_node(&req.node_id)?;

        let metrics = self.get_metrics_internal().await;
        Ok(Response::new(metrics))
    }

    pub(super) async fn calculate_capacity_rpc(
        &self,
        request: Request<CalculateCapacityRequest>,
    ) -> Result<Response<NodeCapacity>, Status> {
        let _ctx = self.extract_context(&request).await?;
        let req = request.into_inner();

        // Only return capacity for local node
        self.ensure_local_node(&req.node_id)?;

        let capacity = self.calculate_capacity_internal().await;
        Ok(Response::new(capacity))
    }

    pub(super) async fn list_node_applications_rpc(
        &self,
        request: Request<ListNodeApplicationsRequest>,
    ) -> Result<Response<ListNodeApplicationsResponse>, Status> {
        let ctx = self.extract_context(&request).await?;
        let req = request.into_inner();

        // Only return applications for local node
        self.ensure_local_node(&req.node_id)?;

        // Get application list from ApplicationManager
        let app_manager = self
            .service_locator
            .application_manager()
            .await
            .ok_or_else(|| Status::internal("ApplicationManager not available"))?;

        // The caller's own tenant's applications only.
        let app_names = app_manager.list_applications(&ctx).await;
        let mut applications = Vec::new();

        for name in app_names {
            if let Some(info) = app_manager.get_application_info(&ctx, &name).await {
                applications.push(node_application_info(info));
            }
        }

        let total_count = applications.len() as i32;
        Ok(Response::new(ListNodeApplicationsResponse {
            request_id: req.request_id.clone(),
            applications,
            next_page_token: String::new(),
            total_count,
        }))
    }

    pub(super) async fn get_health_rpc(
        &self,
        request: Request<GetHealthRequest>,
    ) -> Result<Response<GetHealthResponse>, Status> {
        let _ctx = self.extract_context(&request).await?;
        let req = request.into_inner();

        // Only return health for local node
        self.ensure_local_node(&req.node_id)?;

        // Check if shutdown is requested
        let is_shutting_down = self.service_locator.is_shutdown_requested();

        let (status, message) = if is_shutting_down {
            (
                NodeHealthStatus::NodeHealthStatusDegraded as i32,
                "Node is shutting down".to_string(),
            )
        } else {
            (
                NodeHealthStatus::NodeHealthStatusHealthy as i32,
                "Healthy".to_string(),
            )
        };

        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();

        Ok(Response::new(GetHealthResponse {
            request_id: req.request_id.clone(),
            status,
            message,
            last_checked: Some(Timestamp {
                seconds: now.as_secs() as i64,
                nanos: now.subsec_nanos() as i32,
            }),
            details: std::collections::HashMap::new(),
        }))
    }
}
