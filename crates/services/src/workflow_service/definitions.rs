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

//! Workflow definition RPCs: create, get, list, update and delete.

use plexspaces_proto::v1::common::Empty;
use plexspaces_proto::workflow::v1::{
    CreateDefinitionRequest, CreateDefinitionResponse, DeleteDefinitionRequest,
    GetDefinitionRequest, GetDefinitionResponse, ListDefinitionsRequest, ListDefinitionsResponse,
    UpdateDefinitionRequest, UpdateDefinitionResponse,
};
use tonic::{Request, Response, Status};

use super::service::WorkflowServiceImpl;

impl WorkflowServiceImpl {
    pub(super) async fn create_definition_impl(
        &self,
        request: Request<CreateDefinitionRequest>,
    ) -> Result<Response<CreateDefinitionResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();
        let def = req
            .definition
            .ok_or_else(|| Status::invalid_argument("definition is required"))?;

        self.storage
            .save_definition(&ctx, &def)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(CreateDefinitionResponse {
            request_id: req.request_id.clone(),
            definition: Some(def),
        }))
    }

    pub(super) async fn get_definition_impl(
        &self,
        request: Request<GetDefinitionRequest>,
    ) -> Result<Response<GetDefinitionResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        if req.id.is_empty() {
            return Err(Status::invalid_argument("id is required"));
        }

        let version = self.resolve_version(&ctx, &req.id, &req.version).await?;

        let def = self
            .storage
            .get_definition(&ctx, &req.id, &version)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(GetDefinitionResponse {
            request_id: req.request_id.clone(),
            definition: Some(def),
        }))
    }

    pub(super) async fn list_definitions_impl(
        &self,
        request: Request<ListDefinitionsRequest>,
    ) -> Result<Response<ListDefinitionsResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        let name_prefix = if req.name_prefix.is_empty() {
            None
        } else {
            Some(req.name_prefix.as_str())
        };

        // One storage page per call; the client follows `next_page_token` (keyset paging).
        // `label_filter` is still not applied (it was not before paging either).
        let page = Self::page_request(req.page_size, &req.page_token)?;
        let definitions = self
            .storage
            .list_definitions(&ctx, name_prefix, page)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(ListDefinitionsResponse {
            request_id: req.request_id.clone(),
            definitions: definitions.items,
            next_page_token: definitions.next.unwrap_or_default(),
        }))
    }

    pub(super) async fn update_definition_impl(
        &self,
        request: Request<UpdateDefinitionRequest>,
    ) -> Result<Response<UpdateDefinitionResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();
        let def = req
            .definition
            .ok_or_else(|| Status::invalid_argument("definition is required"))?;

        self.storage
            .save_definition(&ctx, &def)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(UpdateDefinitionResponse {
            request_id: req.request_id.clone(),
            definition: Some(def),
        }))
    }

    pub(super) async fn delete_definition_impl(
        &self,
        request: Request<DeleteDefinitionRequest>,
    ) -> Result<Response<Empty>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        if req.id.is_empty() {
            return Err(Status::invalid_argument("id is required"));
        }

        self.storage
            .delete_definition(&ctx, &req.id, &req.version)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(Empty {}))
    }
}
