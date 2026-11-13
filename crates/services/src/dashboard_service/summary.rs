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

//! The `GetSummary` RPC: cluster, node, tenant, application and actor totals.

use chrono::Utc;
use prost_types::Timestamp;
use std::collections::HashSet;
use tonic::{Request, Response, Status};

use plexspaces_proto::dashboard::v1::{GetSummaryRequest, GetSummaryResponse};
use plexspaces_proto::node::v1::Node as ProtoNode;

use super::applications::unpaged_applications_request;
use super::counts::TenantVisibility;
use super::service::DashboardServiceImpl;

/// Distinct clusters of `nodes`; a node without a cluster name belongs to the `default`
/// cluster, and no nodes means no clusters.
fn count_clusters(nodes: &[ProtoNode]) -> u32 {
    let clusters: HashSet<String> = nodes
        .iter()
        .map(|n| {
            if n.cluster_name.is_empty() {
                "default".to_string()
            } else {
                n.cluster_name.clone()
            }
        })
        .collect();
    clusters.len() as u32
}

impl DashboardServiceImpl {
    /// Get default "since" timestamp (now - 24 hours)
    pub(super) fn default_since() -> Timestamp {
        let now = Utc::now();
        let since = now - chrono::Duration::hours(24);
        Timestamp {
            seconds: since.timestamp(),
            nanos: since.timestamp_subsec_nanos() as i32,
        }
    }

    pub(super) async fn get_summary_impl(
        &self,
        request: Request<GetSummaryRequest>,
    ) -> Result<Response<GetSummaryResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let scope = self
            .scope_of_request(&metadata, &extensions, &req.tenant_id)
            .await?;
        let (system_scope, tenant_id) = (scope.system_scope, scope.tenant_id.clone());

        // Get since timestamp (default: now - 24 hours)
        let since = req.since.unwrap_or_else(Self::default_since);
        let until = Timestamp {
            seconds: Utc::now().timestamp(),
            nanos: Utc::now().timestamp_subsec_nanos() as i32,
        };

        // Node counts from NodeRegistry only (see `nodes_from_registry_for_dashboard`)
        let cluster_id = if req.cluster_id.is_empty() {
            None
        } else {
            Some(req.cluster_id.clone())
        };
        let all_nodes = self
            .nodes_from_registry_for_dashboard(cluster_id.clone(), &scope)
            .await?;
        let total_nodes = all_nodes.len() as u32;
        let total_clusters = count_clusters(&all_nodes);
        // Counted without reading live status: the summary needs numbers, not rows.
        let applications = self
            .application_totals_from_registry(
                &unpaged_applications_request(req.node_id.clone(), tenant_id.as_deref()),
                &scope,
            )
            .await?;

        let total_tenants = self
            .tenant_count(
                system_scope,
                tenant_id.as_deref(),
                applications.tenants,
                u32::from(total_nodes > 0),
            )
            .await;

        let total_applications = applications.count;
        let actors_by_type = self
            .actors_by_type_in_scope(&TenantVisibility {
                system_scope,
                tenant_id: tenant_id.as_deref(),
                caller: &scope.caller,
            })
            .await;

        Ok(Response::new(GetSummaryResponse {
            request_id: req.request_id.clone(),
            total_clusters,
            total_nodes,
            total_tenants,
            total_applications,
            actors_by_type,
            since: Some(since),
            until: Some(until),
        }))
    }
}
