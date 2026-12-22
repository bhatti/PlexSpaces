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

//! gRPC front of the background task service (`TaskService`).
//!
//! A thin wrapper over [`BackgroundTaskService`]: one service call per RPC. Submitting, reading,
//! cancelling and listing tasks need a tenant member; queues come from node configuration, so
//! nothing here needs an admin.
//!
//! Every RPC goes through `TaskServiceImpl::scoped`, the one place that authenticates the
//! request, refuses a caller without a tenant, and finds the node's task service. The scope of
//! every call is the caller's tenant and namespace; a task of another scope is `NOT_FOUND`.

use plexspaces_actor::grpc_request_context::authorized_request_context;
use plexspaces_actor::{FallbackStatus, RequestContext, RequestContextExt, ServiceLocator};
use plexspaces_common::paging::page_window;
use plexspaces_common::task_service::{BackgroundTaskService, TaskServiceError};
use plexspaces_proto::common::v1::PageResponse;
use plexspaces_proto::tasks::v1::{
    task_service_server::TaskService, CancelTaskRequest, CancelTaskResponse, GetTaskRequest,
    GetTaskResponse, ListTasksRequest, ListTasksResponse, SubmitTaskRequest, SubmitTaskResponse,
    TaskStatus,
};
use std::sync::Arc;
use tonic::{Request, Response, Status};

const MAX_REQUEST_ID_LEN: usize = 40;

/// gRPC server for [`BackgroundTaskService`] operations.
pub struct TaskServiceImpl {
    /// Authenticates requests and provides the registered task service.
    service_locator: Arc<dyn ServiceLocator>,
}

impl TaskServiceImpl {
    /// Creates the service; the task service is looked up on each request.
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }

    /// The authenticated caller's context and the node's task service.
    async fn scoped(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<(RequestContext, Arc<dyn BackgroundTaskService>), Status> {
        // The one chokepoint of every RPC: the scope is the context's namespace alone, so an
        // empty one (a restricted token that sent no `x-namespace`) is refused here.
        let ctx = authorized_request_context(
            metadata,
            extensions,
            &std::collections::HashMap::new(),
            &self.service_locator,
            FallbackStatus::Unauthenticated,
            "",
        )
        .await?;
        if ctx.tenant_id().is_empty() {
            return Err(Status::unauthenticated("a tenant is required"));
        }
        let tasks = self
            .service_locator
            .get_task_service()
            .await
            .ok_or_else(|| Status::unavailable("no task queues are configured on this node"))?;
        Ok((ctx, tasks))
    }
}

fn request_id(id: &str) -> Result<(), Status> {
    if id.len() > MAX_REQUEST_ID_LEN {
        return Err(Status::invalid_argument(format!(
            "request_id is longer than {MAX_REQUEST_ID_LEN} characters"
        )));
    }
    Ok(())
}

/// The gRPC status of a task failure.
fn status(error: TaskServiceError) -> Status {
    let message = error.to_string();
    match error {
        TaskServiceError::NotFound | TaskServiceError::QueueNotFound(_) => {
            Status::not_found(message)
        }
        TaskServiceError::QueueFull | TaskServiceError::QuotaExceeded(_) => {
            Status::resource_exhausted(message)
        }
        TaskServiceError::InvalidSpec(_) => Status::invalid_argument(message),
        TaskServiceError::AlreadyFinished => Status::failed_precondition(message),
        TaskServiceError::StoreUnavailable(_) => Status::unavailable(message),
        TaskServiceError::Backend(_) => Status::internal(message),
    }
}

#[tonic::async_trait]
impl TaskService for TaskServiceImpl {
    async fn submit_task(
        &self,
        request: Request<SubmitTaskRequest>,
    ) -> Result<Response<SubmitTaskResponse>, Status> {
        let (ctx, tasks) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let spec = req
            .spec
            .ok_or_else(|| Status::invalid_argument("spec is required"))?;
        let task_id = tasks.submit(&ctx, spec).await.map_err(status)?;
        Ok(Response::new(SubmitTaskResponse {
            request_id: req.request_id,
            task_id,
        }))
    }

    async fn get_task(
        &self,
        request: Request<GetTaskRequest>,
    ) -> Result<Response<GetTaskResponse>, Status> {
        let (ctx, tasks) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let task = tasks.get(&ctx, &req.task_id).await.map_err(status)?;
        Ok(Response::new(GetTaskResponse {
            request_id: req.request_id,
            task: Some(task),
        }))
    }

    async fn cancel_task(
        &self,
        request: Request<CancelTaskRequest>,
    ) -> Result<Response<CancelTaskResponse>, Status> {
        let (ctx, tasks) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let task_status = tasks.cancel(&ctx, &req.task_id).await.map_err(status)?;
        Ok(Response::new(CancelTaskResponse {
            request_id: req.request_id,
            status: task_status as i32,
        }))
    }

    async fn list_tasks(
        &self,
        request: Request<ListTasksRequest>,
    ) -> Result<Response<ListTasksResponse>, Status> {
        let (ctx, tasks) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let page = req.page.unwrap_or_default();
        let (offset, limit) = page_window(page.offset, page.limit)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let filter = match TaskStatus::try_from(req.status_filter) {
            Ok(TaskStatus::TaskStatusUnspecified) => None,
            Ok(status) => Some(status),
            Err(_) => return Err(Status::invalid_argument("unknown status_filter")),
        };
        let (records, has_next) = tasks
            .list(&ctx, offset, limit, filter)
            .await
            .map_err(status)?;
        Ok(Response::new(ListTasksResponse {
            request_id: req.request_id,
            tasks: records,
            page: Some(PageResponse {
                offset: offset as i32,
                limit: limit as i32,
                has_next,
                total_size_known: false,
                ..Default::default()
            }),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::tasks::v1::TaskServiceErrorCode as Code;

    #[test]
    fn every_error_maps_to_one_status_and_one_proto_code() {
        let table = [
            (
                TaskServiceError::NotFound,
                tonic::Code::NotFound,
                Code::TaskServiceErrorCodeNotFound,
            ),
            (
                TaskServiceError::QueueNotFound("q".into()),
                tonic::Code::NotFound,
                Code::TaskServiceErrorCodeQueueNotFound,
            ),
            (
                TaskServiceError::QueueFull,
                tonic::Code::ResourceExhausted,
                Code::TaskServiceErrorCodeQueueFull,
            ),
            (
                TaskServiceError::QuotaExceeded("q".into()),
                tonic::Code::ResourceExhausted,
                Code::TaskServiceErrorCodeQuotaExceeded,
            ),
            (
                TaskServiceError::InvalidSpec("x".into()),
                tonic::Code::InvalidArgument,
                Code::TaskServiceErrorCodeInvalidSpec,
            ),
            (
                TaskServiceError::AlreadyFinished,
                tonic::Code::FailedPrecondition,
                Code::TaskServiceErrorCodeAlreadyFinished,
            ),
            (
                TaskServiceError::StoreUnavailable("x".into()),
                tonic::Code::Unavailable,
                Code::TaskServiceErrorCodeStoreUnavailable,
            ),
            (
                TaskServiceError::Backend("x".into()),
                tonic::Code::Internal,
                Code::TaskServiceErrorCodeBackend,
            ),
        ];
        for (error, grpc, code) in table {
            assert_eq!(error.code(), code);
            assert_eq!(status(error).code(), grpc);
        }
    }

    #[test]
    fn a_long_request_id_is_refused() {
        assert_eq!(
            request_id(&"x".repeat(41)).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
        assert!(request_id(&"x".repeat(40)).is_ok());
    }
}
