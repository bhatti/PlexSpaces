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

//! The workflow table (`GetWorkflows`), read straight from the shared workflow storage.

use std::collections::HashMap;
use std::sync::Arc;
use tonic::{Request, Response, Status};

use plexspaces_actor::ServiceLocator as ServiceLocatorTrait;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::dashboard::v1::{GetWorkflowsRequest, GetWorkflowsResponse, WorkflowInfo};
use plexspaces_workflow::create_workflow_storage_from_runtime;
use plexspaces_workflow::storage::{CursorPageRequest, WorkflowStorage};
use plexspaces_workflow::types::{
    ExecutionStatus, WorkflowDefinition, WorkflowError, WorkflowExecution,
};

use super::scope::point_ctx;
use super::service::DashboardServiceImpl;

/// Opens the workflow storage the node's runtime configuration selects.
///
/// The backend is chosen by `plexspaces_workflow::create_workflow_storage_from_runtime`:
/// `runtime.workflow_provider` (sqlite, postgres, or dynamodb in a build with the services
/// crate's `ddb-backend` feature), or the shared `runtime.db` when no provider is set. The
/// result is the storage contract (`dyn WorkflowStorage`), so nothing here knows the backend.
///
/// Called once where the dashboard service is built; every dashboard instance of the node
/// shares the result, so `GetWorkflows` never opens a connection pool of its own.
///
/// Returns `None` if the runtime configuration names neither a workflow provider nor a
/// shared database.
///
/// # Errors
/// `WorkflowError::Storage` if the workflow configuration is unusable (a Redis provider,
/// DynamoDB without the feature) or the storage cannot be opened.
pub async fn open_workflow_storage(
    service_locator: &dyn ServiceLocatorTrait,
) -> Result<Option<Arc<dyn WorkflowStorage>>, WorkflowError> {
    let Some(runtime_config) = service_locator.get_runtime_config().await else {
        return Ok(None);
    };
    if runtime_config.workflow_provider.is_none() && runtime_config.db.is_none() {
        return Ok(None);
    }
    create_workflow_storage_from_runtime(&runtime_config)
        .await
        .map(Some)
}

impl DashboardServiceImpl {
    /// Lists the workflow executions of the caller's tenant and namespace.
    ///
    /// Fails closed: workflow storage is only ever read within one tenant and namespace, so a
    /// request without both is `PERMISSION_DENIED`, also on a node without authentication,
    /// where callers must send `x-tenant-id` and `x-namespace` (the HTTP gateway takes them
    /// from the headers of the same names).
    pub(super) async fn get_workflows_impl(
        &self,
        request: Request<GetWorkflowsRequest>,
    ) -> Result<Response<GetWorkflowsResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        // Rejects a requested tenant the caller may not see
        let scope = self
            .scope_of_request(&metadata, &extensions, &req.tenant_id)
            .await?;

        // Executions live in one (tenant, namespace): the caller's current namespace, authorized
        // against its grant (a restricted token that names none is refused).
        let ctx = point_ctx(&scope.caller, "")?;
        let storage = self.workflow_storage.as_deref().ok_or_else(|| {
            Status::failed_precondition("Workflow storage is not configured on this node")
        })?;
        let statuses = Self::workflow_statuses(req.status)?;
        let node_filter = (!req.node_id.is_empty()).then_some(req.node_id.as_str());
        // The paging is pushed down to the storage (keyset, one page per call): the whole list
        // is never read and sliced. The size is clamped here, the storage rejects what it
        // cannot serve.
        let page = CursorPageRequest::from_client(req.page_size, &req.page_token)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        // The definition filter is part of the storage query, so
        // pages are full except the last and a token never accompanies a page the filter emptied,
        // except when the storage's per-call read cap is hit (DynamoDB: the page is then short
        // but carries a cursor). The node filter lists the executions the node currently owns in
        // a non-final status only.
        let definition_filter =
            (!req.definition_id.is_empty()).then_some(req.definition_id.as_str());
        let page = storage
            .list_executions_by_status(&ctx, statuses, node_filter, definition_filter, page)
            .await
            .map_err(|error| match error {
                // Workflow storage is always read within one tenant and namespace
                WorkflowError::PermissionDenied => Status::permission_denied(
                    "a tenant and namespace are required to list workflow executions",
                ),
                // A bad page token; the message names the problem and nothing else
                WorkflowError::InvalidDefinition(message) => Status::invalid_argument(message),
                other => Self::internal_status(&ctx, "Failed to list workflow executions", &other),
            })?;

        let workflows = Self::with_definitions(storage, &ctx, page.items).await?;

        Ok(Response::new(GetWorkflowsResponse {
            request_id: req.request_id.clone(),
            workflows,
            next_page_token: page.next.unwrap_or_default(),
        }))
    }

    /// Pairs each execution with its definition. Many executions share a few definitions, so
    /// each (id, version) is read once.
    async fn with_definitions(
        storage: &dyn WorkflowStorage,
        ctx: &RequestContext,
        executions: Vec<WorkflowExecution>,
    ) -> Result<Vec<WorkflowInfo>, Status> {
        let mut definitions: HashMap<(String, String), Option<WorkflowDefinition>> = HashMap::new();
        let mut workflows = Vec::with_capacity(executions.len());
        for execution in executions {
            let key = (
                execution.definition_id.clone(),
                execution.definition_version.clone(),
            );
            if !definitions.contains_key(&key) {
                let definition = match storage.get_definition(ctx, &key.0, &key.1).await {
                    Ok(definition) => Some(definition),
                    // The row is still worth showing without its definition
                    Err(WorkflowError::NotFound(_)) => None,
                    Err(other) => {
                        return Err(Self::internal_status(
                            ctx,
                            "Failed to read workflow definition",
                            &other,
                        ))
                    }
                };
                definitions.insert(key.clone(), definition);
            }
            workflows.push(WorkflowInfo {
                definition: definitions[&key].clone(),
                execution: Some(execution),
            });
        }
        Ok(workflows)
    }

    /// An internal error for the caller that says what failed and nothing else: storage errors
    /// can carry database, host and query details, which stay in the log.
    fn internal_status(ctx: &RequestContext, what: &str, error: &WorkflowError) -> Status {
        tracing::error!(
            error = %error,
            code = ?error.code(),
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace(),
            operation = what,
            "Workflow dashboard read failed"
        );
        match error {
            // Transient: the dashboard's client may retry.
            WorkflowError::StorageUnavailable(_) => Status::unavailable(what),
            _ => Status::internal(what),
        }
    }

    fn workflow_statuses(status: i32) -> Result<Vec<ExecutionStatus>, Status> {
        if status == 0 {
            return Ok(vec![
                ExecutionStatus::ExecutionStatusPending,
                ExecutionStatus::ExecutionStatusRunning,
                ExecutionStatus::ExecutionStatusCompleted,
                ExecutionStatus::ExecutionStatusFailed,
                ExecutionStatus::ExecutionStatusCancelled,
                ExecutionStatus::ExecutionStatusTimedOut,
            ]);
        }

        let status = ExecutionStatus::try_from(status)
            .map_err(|_| Status::invalid_argument("Invalid workflow status filter"))?;
        Ok(vec![status])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transient_storage_failure_is_unavailable_and_everything_else_internal() {
        let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
        let transient = DashboardServiceImpl::internal_status(
            &ctx,
            "read",
            &WorkflowError::StorageUnavailable("busy".into()),
        );
        assert_eq!(
            (transient.code(), transient.message()),
            (tonic::Code::Unavailable, "read")
        );
        let permanent = DashboardServiceImpl::internal_status(
            &ctx,
            "read",
            &WorkflowError::Storage("x".into()),
        );
        assert_eq!(permanent.code(), tonic::Code::Internal);
    }
}
