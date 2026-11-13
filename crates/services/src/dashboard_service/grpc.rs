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

//! The gRPC `DashboardService` surface. Every handler delegates to the module that owns the
//! view, so this file stays a routing table.

use tonic::{Request, Response, Status};

use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetActorsRequest, GetActorsResponse,
    GetApplicationsRequest, GetApplicationsResponse, GetBlobPresignedUrlRequest,
    GetBlobPresignedUrlResponse, GetBlobsRequest, GetBlobsResponse, GetDashboardMetricsRequest,
    GetDashboardMetricsResponse, GetDependencyHealthRequest, GetDependencyHealthResponse,
    GetKeyValuesRequest, GetKeyValuesResponse, GetMetricsTableRequest, GetMetricsTableResponse,
    GetNodeDashboardRequest, GetNodeDashboardResponse, GetNodesRequest, GetNodesResponse,
    GetObjectsRequest, GetObjectsResponse, GetServiceLinksRequest, GetServiceLinksResponse,
    GetSummaryRequest, GetSummaryResponse, GetTupleSpacesRequest, GetTupleSpacesResponse,
    GetWorkflowsRequest, GetWorkflowsResponse,
};

use super::service::DashboardServiceImpl;

#[tonic::async_trait]
impl DashboardService for DashboardServiceImpl {
    async fn get_summary(
        &self,
        request: Request<GetSummaryRequest>,
    ) -> Result<Response<GetSummaryResponse>, Status> {
        self.get_summary_impl(request).await
    }

    async fn get_nodes(
        &self,
        request: Request<GetNodesRequest>,
    ) -> Result<Response<GetNodesResponse>, Status> {
        self.get_nodes_impl(request).await
    }

    async fn get_node_dashboard(
        &self,
        request: Request<GetNodeDashboardRequest>,
    ) -> Result<Response<GetNodeDashboardResponse>, Status> {
        self.get_node_dashboard_impl(request).await
    }

    async fn get_applications(
        &self,
        request: Request<GetApplicationsRequest>,
    ) -> Result<Response<GetApplicationsResponse>, Status> {
        self.get_applications_impl(request).await
    }

    async fn get_actors(
        &self,
        request: Request<GetActorsRequest>,
    ) -> Result<Response<GetActorsResponse>, Status> {
        self.get_actors_impl(request).await
    }

    async fn get_dependency_health(
        &self,
        request: Request<GetDependencyHealthRequest>,
    ) -> Result<Response<GetDependencyHealthResponse>, Status> {
        self.get_dependency_health_impl(request).await
    }

    async fn get_dashboard_metrics(
        &self,
        request: Request<GetDashboardMetricsRequest>,
    ) -> Result<Response<GetDashboardMetricsResponse>, Status> {
        self.get_dashboard_metrics_impl(request).await
    }

    async fn get_workflows(
        &self,
        request: Request<GetWorkflowsRequest>,
    ) -> Result<Response<GetWorkflowsResponse>, Status> {
        self.get_workflows_impl(request).await
    }

    async fn get_objects(
        &self,
        request: Request<GetObjectsRequest>,
    ) -> Result<Response<GetObjectsResponse>, Status> {
        self.get_objects_impl(request).await
    }

    async fn get_key_values(
        &self,
        request: Request<GetKeyValuesRequest>,
    ) -> Result<Response<GetKeyValuesResponse>, Status> {
        self.get_key_values_impl(request).await
    }

    async fn get_tuple_spaces(
        &self,
        request: Request<GetTupleSpacesRequest>,
    ) -> Result<Response<GetTupleSpacesResponse>, Status> {
        self.get_tuple_spaces_impl(request).await
    }

    async fn get_blobs(
        &self,
        request: Request<GetBlobsRequest>,
    ) -> Result<Response<GetBlobsResponse>, Status> {
        self.get_blobs_impl(request).await
    }

    async fn get_blob_presigned_url(
        &self,
        request: Request<GetBlobPresignedUrlRequest>,
    ) -> Result<Response<GetBlobPresignedUrlResponse>, Status> {
        self.get_blob_presigned_url_impl(request).await
    }

    async fn get_service_links(
        &self,
        request: Request<GetServiceLinksRequest>,
    ) -> Result<Response<GetServiceLinksResponse>, Status> {
        self.get_service_links_impl(request).await
    }

    async fn get_metrics_table(
        &self,
        request: Request<GetMetricsTableRequest>,
    ) -> Result<Response<GetMetricsTableResponse>, Status> {
        self.get_metrics_table_impl(request).await
    }
}
