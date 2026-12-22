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

//! Workflow execution RPCs: start, get, list, cancel, signal, query and step history.

use plexspaces_actor::RequestContextExt;
use plexspaces_proto::json_value::prost_value_to_json;
use plexspaces_proto::v1::common::Empty;
use plexspaces_proto::workflow::v1::{
    CancelExecutionRequest, GetExecutionRequest, GetExecutionResponse, GetStepExecutionsRequest,
    GetStepExecutionsResponse, ListExecutionsRequest, ListExecutionsResponse,
    QueryExecutionRequest, QueryExecutionResponse, SignalExecutionRequest, StartExecutionRequest,
    StartExecutionResponse,
};
use plexspaces_workflow::types::*;
use serde_json::Value;
use tonic::{Request, Response, Status};

use super::service::WorkflowServiceImpl;

/// The JSON payload of a signal's `data` value; a string that is itself JSON is parsed.
fn signal_payload(data: Option<prost_types::Value>) -> Value {
    match data.map(|v| v.kind) {
        Some(Some(prost_types::value::Kind::StringValue(s))) => {
            serde_json::from_str(&s).unwrap_or(Value::String(s))
        }
        Some(kind) => prost_value_to_json(&prost_types::Value { kind }),
        None => Value::Null,
    }
}

/// The answer to a named query on an execution (`status`, `current_step`, `context`/`state`).
fn query_result(exec: &WorkflowExecution, query_name: &str) -> Result<prost_types::Value, Status> {
    let string_value = |s: String| prost_types::Value {
        kind: Some(prost_types::value::Kind::StringValue(s)),
    };
    match query_name {
        "status" => {
            // Return execution status as its proto enum name
            let status_str = ExecutionStatus::try_from(exec.status)
                .map(|s| format!("{:?}", s))
                .unwrap_or_else(|_| exec.status.to_string());
            Ok(string_value(status_str))
        }
        // Return current step ID
        "current_step" => Ok(string_value(exec.current_step_id.clone())),
        "context" | "state" => {
            // Return execution state as JSON string
            let state_json = serde_json::json!({
                "execution_id": exec.execution_id,
                "definition_id": exec.definition_id,
                "definition_version": exec.definition_version,
                "status": exec.status,
                "current_step_id": exec.current_step_id,
                "error": exec.error,
            });
            Ok(string_value(
                serde_json::to_string(&state_json).unwrap_or_default(),
            ))
        }
        _ => Err(Status::invalid_argument(format!(
            "Unknown query_name: {}. Supported: status, current_step, context",
            query_name
        ))),
    }
}

impl WorkflowServiceImpl {
    pub(super) async fn start_execution_impl(
        &self,
        request: Request<StartExecutionRequest>,
    ) -> Result<Response<StartExecutionResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        if req.definition_id.is_empty() {
            return Err(Status::invalid_argument("definition_id is required"));
        }

        let version = self
            .resolve_version(&ctx, &req.definition_id, &req.definition_version)
            .await?;

        // `input` is any JSON value; an unset input is `{}`, an explicit JSON null stays null
        let input = req
            .input
            .as_ref()
            .map(prost_value_to_json)
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));

        // OBSERVABILITY: Log workflow execution start
        tracing::info!(
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace(),
            definition_id = %req.definition_id,
            definition_version = %version,
            "Starting workflow execution"
        );

        // The runner creates the execution owned by this node and runs it detached, so the id
        // is returned while the execution is RUNNING (read `GetExecution` for the outcome). The
        // request's labels are recorded on the execution and returned by `GetExecution`.
        let execution_id = self
            .runner
            .start(
                &ctx,
                &req.definition_id,
                &version,
                input,
                req.labels.clone(),
            )
            .await
            .map_err(Self::runner_error_to_status)?;

        Ok(Response::new(StartExecutionResponse {
            request_id: req.request_id.clone(),
            execution_id,
        }))
    }

    pub(super) async fn get_execution_impl(
        &self,
        request: Request<GetExecutionRequest>,
    ) -> Result<Response<GetExecutionResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        if req.execution_id.is_empty() {
            return Err(Status::invalid_argument("execution_id is required"));
        }

        let exec = self
            .storage
            .get_execution(&ctx, &req.execution_id)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(GetExecutionResponse {
            request_id: req.request_id.clone(),
            execution: Some(exec),
        }))
    }

    pub(super) async fn list_executions_impl(
        &self,
        request: Request<ListExecutionsRequest>,
    ) -> Result<Response<ListExecutionsResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        // The storage cannot filter by label or start time yet; answering unfiltered pages would
        // pass every execution off as a match.
        if !req.label_filter.is_empty()
            || req.started_after.is_some()
            || req.started_before.is_some()
        {
            return Err(Status::invalid_argument(
                "label_filter, started_after and started_before are not supported yet",
            ));
        }

        // Build status filter using proto enum values
        let statuses = if req.status == 0 {
            // No status filter - list all statuses
            vec![
                ExecutionStatus::ExecutionStatusPending,
                ExecutionStatus::ExecutionStatusRunning,
                ExecutionStatus::ExecutionStatusCompleted,
                ExecutionStatus::ExecutionStatusFailed,
                ExecutionStatus::ExecutionStatusCancelled,
                ExecutionStatus::ExecutionStatusTimedOut,
            ]
        } else {
            let status = ExecutionStatus::try_from(req.status)
                .map_err(|_| Status::invalid_argument("Invalid execution status"))?;
            vec![status]
        };

        // One storage page per call; the client follows `next_page_token` (keyset paging).
        let page = Self::page_request(req.page_size, &req.page_token)?;
        // `definition_id` is a filter argument of the storage list, applied inside the query: every page but the last is full, and a `next_page_token`
        // never accompanies an empty page that the filter caused, EXCEPT when the storage's
        // per-call read cap is hit (DynamoDB: the page is then short but carries a cursor).
        // Rejected: filtering the page after the read in this service, which made pages short
        // or empty.
        let definition_id = (!req.definition_id.is_empty()).then_some(req.definition_id.as_str());
        let page = self
            .storage
            .list_executions_by_status(&ctx, statuses, None, definition_id, page)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(ListExecutionsResponse {
            request_id: req.request_id.clone(),
            executions: page.items,
            next_page_token: page.next.unwrap_or_default(),
        }))
    }

    pub(super) async fn cancel_execution_impl(
        &self,
        request: Request<CancelExecutionRequest>,
    ) -> Result<Response<Empty>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        if req.execution_id.is_empty() {
            return Err(Status::invalid_argument("execution_id is required"));
        }

        // OBSERVABILITY: Log workflow execution cancellation
        tracing::info!(
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace(),
            execution_id = %req.execution_id,
            reason = %req.reason,
            "Cancelling workflow execution"
        );

        // The runner stops the run if this node runs it (and waits for its task) before it
        // writes CANCELLED; an execution that runs on another node is only marked CANCELLED
        self.runner
            .cancel(&ctx, &req.execution_id)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(Empty {}))
    }

    pub(super) async fn signal_execution_impl(
        &self,
        request: Request<SignalExecutionRequest>,
    ) -> Result<Response<Empty>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        if req.execution_id.is_empty() {
            return Err(Status::invalid_argument("execution_id is required"));
        }
        if req.signal_name.is_empty() {
            return Err(Status::invalid_argument("signal_name is required"));
        }

        // Parse signal data from Value
        let payload = signal_payload(req.data);

        self.storage
            .send_signal(&ctx, &req.execution_id, &req.signal_name, payload)
            .await
            .map_err(Self::workflow_error_to_status)?;

        // The signal is stored for the execution; the workflow reads it by polling
        // (`check_signal`), a waiting actor is not woken by the RPC.

        Ok(Response::new(Empty {}))
    }

    pub(super) async fn query_execution_impl(
        &self,
        request: Request<QueryExecutionRequest>,
    ) -> Result<Response<QueryExecutionResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        if req.execution_id.is_empty() {
            return Err(Status::invalid_argument("execution_id is required"));
        }
        if req.query_name.is_empty() {
            return Err(Status::invalid_argument("query_name is required"));
        }

        let exec = self
            .storage
            .get_execution(&ctx, &req.execution_id)
            .await
            .map_err(Self::workflow_error_to_status)?;

        // Build query result based on query_name
        let result = query_result(&exec, req.query_name.as_str())?;

        Ok(Response::new(QueryExecutionResponse {
            request_id: req.request_id.clone(),
            result: Some(result),
        }))
    }

    pub(super) async fn get_step_executions_impl(
        &self,
        request: Request<GetStepExecutionsRequest>,
    ) -> Result<Response<GetStepExecutionsResponse>, Status> {
        let ctx = self.ctx_from_request(&request).await?;
        let req = request.into_inner();

        if req.execution_id.is_empty() {
            return Err(Status::invalid_argument("execution_id is required"));
        }

        // One storage page of the history (proto types), oldest first
        let page = Self::page_request(req.page_size, &req.page_token)?;
        let step_executions = self
            .storage
            .get_step_execution_history(&ctx, &req.execution_id, page)
            .await
            .map_err(Self::workflow_error_to_status)?;

        Ok(Response::new(GetStepExecutionsResponse {
            request_id: req.request_id.clone(),
            step_executions: step_executions.items,
            next_page_token: step_executions.next.unwrap_or_default(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::signal_payload;
    use prost_types::value::Kind;
    use serde_json::json;

    fn value(kind: Kind) -> prost_types::Value {
        prost_types::Value { kind: Some(kind) }
    }

    #[test]
    fn signal_data_strings_holding_json_are_parsed() {
        assert_eq!(
            signal_payload(Some(value(Kind::StringValue(r#"{"a":1}"#.into())))),
            json!({"a": 1})
        );
        assert_eq!(
            signal_payload(Some(value(Kind::StringValue("plain".into())))),
            json!("plain")
        );
        assert_eq!(signal_payload(None), serde_json::Value::Null);
    }

    #[test]
    fn signal_data_lists_are_kept() {
        let list = value(Kind::ListValue(prost_types::ListValue {
            values: vec![value(Kind::NumberValue(2.0))],
        }));
        assert_eq!(signal_payload(Some(list)), json!([2]));
    }
}
