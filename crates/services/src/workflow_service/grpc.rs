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

//! The gRPC `WorkflowService` surface: a routing table over the definition and execution
//! handlers.

use plexspaces_proto::v1::common::Empty;
use plexspaces_proto::workflow::v1::{
    workflow_service_server::WorkflowService, CancelExecutionRequest, CreateDefinitionRequest,
    CreateDefinitionResponse, DeleteDefinitionRequest, GetDefinitionRequest, GetDefinitionResponse,
    GetExecutionRequest, GetExecutionResponse, GetStepExecutionsRequest, GetStepExecutionsResponse,
    ListDefinitionsRequest, ListDefinitionsResponse, ListExecutionsRequest, ListExecutionsResponse,
    QueryExecutionRequest, QueryExecutionResponse, SignalExecutionRequest, StartExecutionRequest,
    StartExecutionResponse, UpdateDefinitionRequest, UpdateDefinitionResponse,
};
use tonic::{Request, Response, Status};

use super::service::WorkflowServiceImpl;

#[tonic::async_trait]
impl WorkflowService for WorkflowServiceImpl {
    async fn create_definition(
        &self,
        request: Request<CreateDefinitionRequest>,
    ) -> Result<Response<CreateDefinitionResponse>, Status> {
        self.create_definition_impl(request).await
    }

    async fn get_definition(
        &self,
        request: Request<GetDefinitionRequest>,
    ) -> Result<Response<GetDefinitionResponse>, Status> {
        self.get_definition_impl(request).await
    }

    async fn list_definitions(
        &self,
        request: Request<ListDefinitionsRequest>,
    ) -> Result<Response<ListDefinitionsResponse>, Status> {
        self.list_definitions_impl(request).await
    }

    async fn update_definition(
        &self,
        request: Request<UpdateDefinitionRequest>,
    ) -> Result<Response<UpdateDefinitionResponse>, Status> {
        self.update_definition_impl(request).await
    }

    async fn delete_definition(
        &self,
        request: Request<DeleteDefinitionRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.delete_definition_impl(request).await
    }

    async fn start_execution(
        &self,
        request: Request<StartExecutionRequest>,
    ) -> Result<Response<StartExecutionResponse>, Status> {
        self.start_execution_impl(request).await
    }

    async fn get_execution(
        &self,
        request: Request<GetExecutionRequest>,
    ) -> Result<Response<GetExecutionResponse>, Status> {
        self.get_execution_impl(request).await
    }

    async fn list_executions(
        &self,
        request: Request<ListExecutionsRequest>,
    ) -> Result<Response<ListExecutionsResponse>, Status> {
        self.list_executions_impl(request).await
    }

    async fn cancel_execution(
        &self,
        request: Request<CancelExecutionRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.cancel_execution_impl(request).await
    }

    async fn signal_execution(
        &self,
        request: Request<SignalExecutionRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.signal_execution_impl(request).await
    }

    async fn query_execution(
        &self,
        request: Request<QueryExecutionRequest>,
    ) -> Result<Response<QueryExecutionResponse>, Status> {
        self.query_execution_impl(request).await
    }

    async fn get_step_executions(
        &self,
        request: Request<GetStepExecutionsRequest>,
    ) -> Result<Response<GetStepExecutionsResponse>, Status> {
        self.get_step_executions_impl(request).await
    }
}
