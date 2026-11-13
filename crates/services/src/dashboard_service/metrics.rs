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

//! Metric views of the dashboard: `GetDashboardMetrics` over the local Prometheus recorder and
//! `GetMetricsTable`, which reads the local recorder or forwards to a peer.

use std::collections::HashMap;
use tonic::{Request, Response, Status};

use plexspaces_proto::dashboard::v1::{
    GetDashboardMetricsRequest, GetDashboardMetricsResponse, GetMetricsTableRequest,
    GetMetricsTableResponse,
};

use super::scope::RequestScope;
use super::service::DashboardServiceImpl;
use crate::metrics_service::MetricsVisibility;

/// The label filter a metrics request is answered with: the request's `namespace` joins it as a
/// `namespace` label (a `namespace` label the filter already holds wins), a namespace named
/// either way must be one `visibility` lists, and the tenant constraint is put in last, so a
/// filter can never name another tenant.
///
/// Decision: one function for the local view and the forwarded one, and the restriction is
/// applied BEFORE anything is forwarded. Rejected alternative: each path merging the namespace
/// itself (the two would have to be kept identical by hand, and a forwarded filter without the
/// tenant constraint would go to the peer).
///
/// # Errors
/// `PermissionDenied` for a namespace the caller's visibility does not list (identical for a
/// namespace with and without series).
fn visible_label_filter(
    visibility: &MetricsVisibility,
    namespace: String,
    mut label_filter: HashMap<String, String>,
) -> Result<HashMap<String, String>, Status> {
    if !namespace.is_empty() {
        label_filter
            .entry("namespace".to_string())
            .or_insert(namespace);
    }
    visibility.authorize_filter(&label_filter)?;
    Ok(visibility.restrict(label_filter))
}

/// A `GetDashboardMetrics` request with its defaults applied.
struct DashboardMetricsQuery {
    request_id: String,
    name_pattern: String,
    label_filter: HashMap<String, String>,
    include_definitions: bool,
    include_prometheus_text: bool,
    /// The series the caller may see; applied to the samples and to the exposition text.
    visibility: MetricsVisibility,
}

impl DashboardMetricsQuery {
    /// # Errors
    /// `PermissionDenied` when the request names a namespace (in `namespace` or the
    /// `namespace` label filter) that the caller's visibility does not list.
    fn from_request(
        req: GetDashboardMetricsRequest,
        visibility: MetricsVisibility,
    ) -> Result<Self, Status> {
        let name_pattern = if req.name_pattern.trim().is_empty() {
            "*".to_string()
        } else {
            req.name_pattern
        };
        let label_filter = visible_label_filter(&visibility, req.namespace, req.label_filter)?;
        Ok(Self {
            request_id: req.request_id,
            name_pattern,
            label_filter,
            include_definitions: req.include_definitions,
            include_prometheus_text: req.include_prometheus_text,
            visibility,
        })
    }

    /// The answer over the node's exposition text `exposition`.
    ///
    /// Decision: samples, definitions and text all derive from the one exposition string the
    /// node's metrics service (or, without one, its bare renderer) produced, instead of one
    /// code path per source. Rejected alternative: asking the metrics service for filtered
    /// samples and the renderer for text (two reads of the recorder that can disagree, and two
    /// answer builders to keep identical).
    fn answer(&self, exposition: &str) -> GetDashboardMetricsResponse {
        let metrics = self.visibility.filter_metrics(
            crate::metrics_service::parse_prometheus_text(
                exposition,
                &self.name_pattern,
                &self.label_filter,
            ),
        );
        let definitions = if self.include_definitions {
            crate::metrics_service::unified_metric_definitions()
                .into_iter()
                .filter(|d| crate::metrics_service::metric_name_matches(&self.name_pattern, &d.name))
                .collect()
        } else {
            vec![]
        };
        let prometheus_text = if self.include_prometheus_text {
            self.visibility.filter_text(exposition).into_owned()
        } else {
            String::new()
        };
        GetDashboardMetricsResponse {
            request_id: self.request_id.clone(),
            metrics,
            definitions,
            prometheus_text,
        }
    }
}

impl DashboardServiceImpl {
    /// The node's Prometheus exposition text, from its metrics service or, failing that, its
    /// bare renderer; `None` when neither is registered.
    pub(super) async fn prometheus_exposition(&self) -> Option<String> {
        if let Some(access) = self.service_locator.get_metrics_service_access().await {
            Some(access.export_prometheus_text().await)
        } else if let Some(renderer) = self.service_locator.get_metrics_prometheus_renderer().await
        {
            Some(renderer.render_prometheus_text())
        } else {
            None
        }
    }

    pub(super) async fn get_dashboard_metrics_impl(
        &self,
        request: Request<GetDashboardMetricsRequest>,
    ) -> Result<Response<GetDashboardMetricsResponse>, Status> {
        // The recorder is node-wide, so a tenant gets only its own series, narrowed to the
        // namespaces its grant lists (the rule `GetMetrics` and `/metrics` share); only the
        // system scope (a node without authentication) sees everything, node-level series
        // included.
        let (metadata, extensions, req) = request.into_parts();
        let scope = self.scope_of_request(&metadata, &extensions, "").await?;
        let query =
            DashboardMetricsQuery::from_request(req, MetricsVisibility::of_caller(&scope.caller))?;

        let exposition = self.prometheus_exposition().await.ok_or_else(|| {
            Status::failed_precondition(
                "metrics service not registered (no Prometheus recorder on this node)",
            )
        })?;
        Ok(Response::new(query.answer(&exposition)))
    }

    pub(super) async fn get_metrics_table_impl(
        &self,
        request: Request<GetMetricsTableRequest>,
    ) -> Result<Response<GetMetricsTableResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let local_id = self.local_node_id_string().await;

        if Self::is_local_node_id(&local_id, &req.node_id) {
            // Re-use GetDashboardMetrics internally
            let dash_req = GetDashboardMetricsRequest {
                request_id: ulid::Ulid::new().to_string(),
                namespace: req.namespace,
                name_pattern: req.name_pattern,
                label_filter: req.label_filter,
                include_definitions: true,
                include_prometheus_text: false,
            };
            let mut inner_request = tonic::Request::new(dash_req);
            *inner_request.metadata_mut() = metadata;
            // The authentication layer's marker travels with the request it processed.
            *inner_request.extensions_mut() = extensions;
            let resp = self.get_dashboard_metrics_impl(inner_request).await?;
            let inner = resp.into_inner();
            Ok(Response::new(GetMetricsTableResponse {
                request_id: req.request_id.clone(),
                metrics: inner.metrics,
                definitions: inner.definitions,
            }))
        } else {
            let scope = self.scope_of_request(&metadata, &extensions, "").await?;
            self.remote_metrics_table(&scope, req).await
        }
    }

    /// Remote node — forward via MetricsService gRPC client.
    ///
    /// The peer receives a delegated call (wildcard grant) and answers with the whole tenant's
    /// series, so the same visibility rule as the local view filters the rows here, and a
    /// namespace the caller may not see is denied before anything is forwarded.
    async fn remote_metrics_table(
        &self,
        scope: &RequestScope,
        req: GetMetricsTableRequest,
    ) -> Result<Response<GetMetricsTableResponse>, Status> {
        let visibility = MetricsVisibility::of_caller(&scope.caller);
        let label_filter = visible_label_filter(&visibility, req.namespace, req.label_filter)?;
        let channel = self
            .get_remote_channel(
                &req.node_id,
                plexspaces_actor::grpc_connection_manager::ServiceType::ServiceNameMetricsService,
            )
            .await?;
        let mut client =
            plexspaces_actor::grpc_client!(plexspaces_proto::metrics::v1::metrics_service_client::MetricsServiceClient, channel);
        let get_req = plexspaces_proto::metrics::v1::GetMetricsRequest {
            request_id: ulid::Ulid::new().to_string(),
            name_pattern: req.name_pattern,
            label_filter,
        };
        let mut remote_req = tonic::Request::new(get_req);
        *remote_req.metadata_mut() = Self::remote_metadata(&scope.caller);
        let resp = Self::peer_call(
            "Remote metrics",
            &req.node_id,
            client.get_metrics(remote_req),
        )
        .await?;
        Ok(Response::new(peer_metrics_table(
            &visibility,
            req.request_id,
            resp.into_inner().metrics,
        )))
    }
}

/// The table the dashboard shows from a peer's answer: the peer answers a delegated call with
/// every series of the tenant, so the rows are cut down here to what `visibility` (the
/// caller's) lists. Pure, so the composition of the peer's answer with the dashboard filter is
/// tested without a peer.
pub(super) fn peer_metrics_table(
    visibility: &MetricsVisibility,
    request_id: String,
    answer: Vec<plexspaces_proto::metrics::v1::Metric>,
) -> GetMetricsTableResponse {
    GetMetricsTableResponse {
        request_id,
        metrics: visibility.filter_metrics(answer),
        definitions: vec![],
    }
}
