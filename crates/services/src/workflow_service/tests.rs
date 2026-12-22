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

//! Tests of the workflow service RPCs over an in-memory workflow storage.

use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::workflow::v1::{
    workflow_service_server::WorkflowService, CancelExecutionRequest, CreateDefinitionRequest,
    DeleteDefinitionRequest, GetDefinitionRequest, GetExecutionRequest, GetStepExecutionsRequest,
    ListDefinitionsRequest, ListExecutionsRequest, QueryExecutionRequest, SignalExecutionRequest,
    StartExecutionRequest, UpdateDefinitionRequest, WorkflowDefinition as ProtoWorkflowDefinition,
};
use plexspaces_workflow::simulated::SimulatedStepDispatcher;
use plexspaces_workflow::storage::{SqlWorkflowStorage, WorkflowStorage};
use plexspaces_workflow::types::WorkflowError;
use plexspaces_workflow::types::{ExecutionStatus, WorkflowExecutionExt};
use plexspaces_workflow::{RunnerConfig, RunnerError, SystemClock, WorkflowRunner};
use prost_types::value::Kind;
use serde_json::json;
use std::sync::Arc;
use tonic::Request;

use super::WorkflowServiceImpl;

async fn create_test_service() -> WorkflowServiceImpl {
    let storage: Arc<dyn WorkflowStorage> =
        Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
    let runner = WorkflowRunner::new(
        storage,
        Arc::new(SimulatedStepDispatcher),
        "test-node",
        Arc::new(SystemClock),
        RunnerConfig::default(),
    )
    .unwrap();
    let locator = Arc::new(crate::ServiceLocatorImpl::new());
    // Freezing the auth switch (as the node does at start) keeps these tests independent of
    // PLEXSPACES_DISABLE_AUTH.
    locator.freeze_auth_disabled(false).unwrap();
    let service_locator: Arc<dyn plexspaces_actor::ServiceLocator> = locator;
    WorkflowServiceImpl::new(runner, service_locator)
}

/// Waits (yielding, no sleep) until the detached runs the service started have ended.
async fn wait_for_runs(service: &WorkflowServiceImpl) {
    let ended = plexspaces_test_utils::wait::wait_until(
        plexspaces_test_utils::wait::HANG_GUARD,
        || async { service.runner.live_runs() == 0 },
    )
    .await;
    assert!(ended, "the runs did not end");
}

/// Tags a request with the caller's tenant and namespace, as the auth interceptor would for a
/// token that reaches every namespace (`*`), so these tests exercise the service's own
/// isolation and not the namespace grant.
fn as_tenant<T>(body: T, tenant: &str, namespace: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", namespace.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-allowed-namespaces", "*".parse().unwrap());
    request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
    request
}

/// Tags a request with the default test tenant and namespace.
fn test_request<T>(body: T) -> Request<T> {
    as_tenant(body, "test-tenant", "test-ns")
}

fn proto_definition() -> ProtoWorkflowDefinition {
    ProtoWorkflowDefinition {
        id: "test-workflow".to_string(),
        name: "Test Workflow".to_string(),
        version: "1.0".to_string(),
        ..Default::default()
    }
}

fn start_request(input: Option<prost_types::Value>) -> StartExecutionRequest {
    StartExecutionRequest {
        definition_id: "test-workflow".to_string(),
        definition_version: "1.0".to_string(),
        input,
        execution_id: String::new(),
        labels: std::collections::HashMap::new(),
        request_id: ulid::Ulid::new().to_string(),
    }
}

fn get_execution_request(execution_id: &str) -> GetExecutionRequest {
    GetExecutionRequest {
        execution_id: execution_id.to_string(),
        request_id: ulid::Ulid::new().to_string(),
    }
}

/// Defines a workflow and starts an execution of it as `tenant`/`namespace`.
async fn start_execution_as(
    service: &WorkflowServiceImpl,
    tenant: &str,
    namespace: &str,
) -> String {
    service
        .create_definition(as_tenant(
            CreateDefinitionRequest {
                definition: Some(proto_definition()),
                request_id: ulid::Ulid::new().to_string(),
            },
            tenant,
            namespace,
        ))
        .await
        .unwrap();
    let execution_id = service
        .start_execution(as_tenant(start_request(None), tenant, namespace))
        .await
        .unwrap()
        .into_inner()
        .execution_id;
    // The start is detached: the execution has finished once the run is gone
    wait_for_runs(service).await;
    execution_id
}

/// Defines a workflow and creates an execution of it that has not run (PENDING), as
/// `tenant`/`namespace`. `start_execution` runs the workflow inline to its end, and a finished
/// execution cannot be cancelled, so a test that cancels needs one that is still open.
async fn pending_execution_as(
    service: &WorkflowServiceImpl,
    tenant: &str,
    namespace: &str,
) -> String {
    service
        .create_definition(as_tenant(
            CreateDefinitionRequest {
                definition: Some(proto_definition()),
                request_id: ulid::Ulid::new().to_string(),
            },
            tenant,
            namespace,
        ))
        .await
        .unwrap();
    let owner = RequestContext::new_without_auth(tenant.into(), namespace.into());
    service
        .storage
        .create_execution(
            &owner,
            "test-workflow",
            "1.0",
            json!({}),
            std::collections::HashMap::new(),
        )
        .await
        .unwrap()
}

/// Defines a workflow and starts an execution of it as the default test tenant.
async fn start_test_execution(service: &WorkflowServiceImpl) -> String {
    start_execution_as(service, "test-tenant", "test-ns").await
}

#[tokio::test]
async fn test_create_definition() {
    let service = create_test_service().await;

    let req = test_request(CreateDefinitionRequest {
        definition: Some(proto_definition()),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.create_definition(req).await;
    assert!(result.is_ok());

    let response = result.unwrap().into_inner();
    assert!(response.definition.is_some());
    let def = response.definition.unwrap();
    assert_eq!(def.id, "test-workflow");
    assert_eq!(def.name, "Test Workflow");
    assert_eq!(def.version, "1.0");
}

#[tokio::test]
async fn test_get_definition() {
    let service = create_test_service().await;

    // First create a definition
    let create_req = test_request(CreateDefinitionRequest {
        definition: Some(proto_definition()),
        request_id: ulid::Ulid::new().to_string(),
    });
    service.create_definition(create_req).await.unwrap();

    // Then get it
    let get_req = test_request(GetDefinitionRequest {
        id: "test-workflow".to_string(),
        version: "1.0".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.get_definition(get_req).await;
    assert!(result.is_ok());

    let response = result.unwrap().into_inner();
    assert!(response.definition.is_some());
    let def = response.definition.unwrap();
    assert_eq!(def.id, "test-workflow");
}

#[tokio::test]
async fn test_get_definition_not_found() {
    let service = create_test_service().await;

    let get_req = test_request(GetDefinitionRequest {
        id: "nonexistent".to_string(),
        version: "1.0".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.get_definition(get_req).await;
    assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
}

#[tokio::test]
async fn test_list_definitions() {
    let service = create_test_service().await;

    // Create a few definitions
    for i in 1..=3 {
        let proto_def = ProtoWorkflowDefinition {
            id: format!("workflow-{}", i),
            name: format!("Workflow {}", i),
            version: "1.0".to_string(),
            ..Default::default()
        };

        let create_req = test_request(CreateDefinitionRequest {
            definition: Some(proto_def),
            request_id: ulid::Ulid::new().to_string(),
        });
        service.create_definition(create_req).await.unwrap();
    }

    // List all definitions
    let list_req = test_request(ListDefinitionsRequest {
        page_size: 0,
        page_token: String::new(),
        label_filter: std::collections::HashMap::new(),
        name_prefix: String::new(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.list_definitions(list_req).await;
    assert!(result.is_ok());

    let response = result.unwrap().into_inner();
    let mut ids: Vec<_> = response.definitions.iter().map(|d| d.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["workflow-1", "workflow-2", "workflow-3"]);
}

#[tokio::test]
async fn test_update_definition() {
    let service = create_test_service().await;

    // Create a definition
    let mut proto_def = proto_definition();
    let create_req = test_request(CreateDefinitionRequest {
        definition: Some(proto_def.clone()),
        request_id: ulid::Ulid::new().to_string(),
    });
    service.create_definition(create_req).await.unwrap();

    // Update it
    proto_def.name = "Updated Workflow".to_string();
    let update_req = test_request(UpdateDefinitionRequest {
        definition: Some(proto_def),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.update_definition(update_req).await;
    assert!(result.is_ok());

    let response = result.unwrap().into_inner();
    assert_eq!(response.definition.unwrap().name, "Updated Workflow");
}

#[tokio::test]
async fn test_delete_definition() {
    let service = create_test_service().await;

    // Create a definition
    let create_req = test_request(CreateDefinitionRequest {
        definition: Some(proto_definition()),
        request_id: ulid::Ulid::new().to_string(),
    });
    service.create_definition(create_req).await.unwrap();

    // Delete it
    let delete_req = test_request(DeleteDefinitionRequest {
        id: "test-workflow".to_string(),
        version: "1.0".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.delete_definition(delete_req).await;
    assert!(result.is_ok());

    // Verify it's deleted
    let get_req = test_request(GetDefinitionRequest {
        id: "test-workflow".to_string(),
        version: "1.0".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.get_definition(get_req).await;
    assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
}

#[tokio::test]
async fn test_start_execution() {
    let service = create_test_service().await;

    // First create a definition
    let create_req = test_request(CreateDefinitionRequest {
        definition: Some(proto_definition()),
        request_id: ulid::Ulid::new().to_string(),
    });
    service.create_definition(create_req).await.unwrap();

    // Start execution
    let result = service
        .start_execution(test_request(start_request(None)))
        .await;
    assert!(result.is_ok());

    let response = result.unwrap().into_inner();
    assert!(!response.execution_id.is_empty());
}

#[tokio::test]
async fn a_start_after_the_runner_closed_is_unavailable_and_creates_nothing() {
    let service = create_test_service().await;
    service
        .create_definition(test_request(CreateDefinitionRequest {
            definition: Some(proto_definition()),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap();
    service.runner.close().await;

    let refused = service
        .start_execution(test_request(start_request(None)))
        .await
        .unwrap_err();

    assert_eq!(refused.code(), tonic::Code::Unavailable);
    let listed = service
        .list_executions(test_request(ListExecutionsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(listed.executions.is_empty());
}

#[test]
fn runner_refusals_map_to_retryable_grpc_statuses() {
    let shutting_down = WorkflowServiceImpl::runner_error_to_status(RunnerError::ShuttingDown);
    assert_eq!(shutting_down.code(), tonic::Code::Unavailable);
    let at_capacity =
        WorkflowServiceImpl::runner_error_to_status(RunnerError::AtCapacity { limit: 2 });
    assert_eq!(at_capacity.code(), tonic::Code::ResourceExhausted);
    assert!(
        at_capacity.message().contains("limit of 2"),
        "{}",
        at_capacity.message()
    );
    // The same codes through the WorkflowError mapping (one mapping, no second copy)
    let direct =
        WorkflowServiceImpl::workflow_error_to_status(WorkflowError::AtCapacity("x".into()));
    assert_eq!(direct.code(), tonic::Code::ResourceExhausted);
}

#[test]
fn a_transient_storage_failure_is_unavailable_and_a_permanent_one_is_internal() {
    let transient = WorkflowServiceImpl::workflow_error_to_status(
        WorkflowError::StorageUnavailable("busy".into()),
    );
    assert_eq!(transient.code(), tonic::Code::Unavailable);
    let permanent =
        WorkflowServiceImpl::workflow_error_to_status(WorkflowError::Storage("bad".into()));
    assert_eq!(permanent.code(), tonic::Code::Internal);
}

/// A dispatcher whose steps wait until the test releases them.
struct BlockingDispatcher {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl plexspaces_workflow::StepDispatcher for BlockingDispatcher {
    async fn dispatch(
        &self,
        _ctx: &RequestContext,
        _call: plexspaces_workflow::StepCall<'_>,
    ) -> Result<serde_json::Value, plexspaces_workflow::StepDispatchError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(json!({}))
    }
}

#[tokio::test]
async fn a_start_at_the_runners_limit_is_resource_exhausted() {
    let dispatcher = Arc::new(BlockingDispatcher {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let storage: Arc<dyn WorkflowStorage> =
        Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
    let config = RunnerConfig {
        max_concurrent_runs: 1,
        ..RunnerConfig::default()
    };
    let runner = WorkflowRunner::new(
        storage,
        dispatcher.clone(),
        "test-node",
        Arc::new(SystemClock),
        config,
    )
    .unwrap();
    let locator = Arc::new(crate::ServiceLocatorImpl::new());
    locator.freeze_auth_disabled(false).unwrap();
    let service = WorkflowServiceImpl::new(runner, locator);
    let mut definition = proto_definition();
    definition.steps.push(plexspaces_proto::workflow::v1::Step {
        id: "work".into(),
        name: "work".into(),
        r#type: plexspaces_proto::workflow::v1::StepType::StepTypeTask as i32,
        ..Default::default()
    });
    service
        .create_definition(test_request(CreateDefinitionRequest {
            definition: Some(definition),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap();

    service
        .start_execution(test_request(start_request(None)))
        .await
        .unwrap();
    // The first run is inside its step, so the runner is full.
    dispatcher.started.notified().await;
    let refused = service
        .start_execution(test_request(start_request(None)))
        .await
        .unwrap_err();
    assert_eq!(
        refused.code(),
        tonic::Code::ResourceExhausted,
        "{refused:?}"
    );
    assert!(refused.message().contains("limit"), "{}", refused.message());

    dispatcher.release.notify_one();
    wait_for_runs(&service).await;
}

#[tokio::test]
async fn test_get_execution() {
    let service = create_test_service().await;
    let execution_id = start_test_execution(&service).await;

    let response = service
        .get_execution(test_request(get_execution_request(&execution_id)))
        .await
        .unwrap()
        .into_inner();

    // The definition has no steps, so the execution has already completed
    let execution = response.execution.unwrap();
    assert_eq!(execution.execution_id, execution_id);
    assert_eq!(execution.definition_id, "test-workflow");
    assert_eq!(
        execution.status,
        ExecutionStatus::ExecutionStatusCompleted as i32
    );
}

#[tokio::test]
async fn test_start_execution_labels_are_returned_by_get_execution() {
    let service = create_test_service().await;
    service
        .create_definition(test_request(CreateDefinitionRequest {
            definition: Some(proto_definition()),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap();
    let mut request = start_request(None);
    request.labels = [("team".to_string(), "payments".to_string())]
        .into_iter()
        .collect();

    let execution_id = service
        .start_execution(test_request(request.clone()))
        .await
        .unwrap()
        .into_inner()
        .execution_id;

    let execution = service
        .get_execution(test_request(get_execution_request(&execution_id)))
        .await
        .unwrap()
        .into_inner()
        .execution
        .unwrap();
    assert_eq!(execution.labels, request.labels);
}

#[tokio::test]
async fn test_start_execution_input_is_any_json_value() {
    let service = create_test_service().await;
    start_test_execution(&service).await;

    let cases = [
        // (input sent, input stored and read back)
        (None, Some(json!({}))),
        (
            Some(prost_types::Value {
                kind: Some(Kind::ListValue(prost_types::ListValue {
                    values: vec![
                        prost_types::Value {
                            kind: Some(Kind::NumberValue(1.0)),
                        },
                        prost_types::Value {
                            kind: Some(Kind::StringValue("x".to_string())),
                        },
                    ],
                })),
            }),
            Some(json!([1, "x"])),
        ),
        (
            Some(prost_types::Value {
                kind: Some(Kind::NumberValue(7.0)),
            }),
            Some(json!(7)),
        ),
        (
            // An explicit null is kept, not turned into the default {}
            Some(prost_types::Value {
                kind: Some(Kind::NullValue(0)),
            }),
            Some(serde_json::Value::Null),
        ),
    ];
    for (sent, stored) in cases {
        let execution_id = service
            .start_execution(test_request(start_request(sent)))
            .await
            .unwrap()
            .into_inner()
            .execution_id;
        let execution = service
            .get_execution(test_request(get_execution_request(&execution_id)))
            .await
            .unwrap()
            .into_inner()
            .execution
            .unwrap();
        assert_eq!(execution.input_value(), stored);
    }
}

#[tokio::test]
async fn test_list_executions() {
    let service = create_test_service().await;

    // Create definition and start a few executions
    let create_req = test_request(CreateDefinitionRequest {
        definition: Some(proto_definition()),
        request_id: ulid::Ulid::new().to_string(),
    });
    service.create_definition(create_req).await.unwrap();

    for _ in 0..3 {
        service
            .start_execution(test_request(start_request(None)))
            .await
            .unwrap();
    }
    wait_for_runs(&service).await;

    // List executions
    let list_req = test_request(ListExecutionsRequest {
        page_size: 0,
        page_token: String::new(),
        definition_id: "test-workflow".to_string(),
        status: 0, // All statuses
        label_filter: std::collections::HashMap::new(),
        started_after: None,
        started_before: None,
        request_id: ulid::Ulid::new().to_string(),
    });

    let response = service
        .list_executions(list_req)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.executions.len(), 3);
    assert!(response
        .executions
        .iter()
        .all(|e| e.definition_id == "test-workflow"
            && e.status == ExecutionStatus::ExecutionStatusCompleted as i32));
}

#[tokio::test]
async fn test_cancelling_a_finished_execution_is_refused() {
    let service = create_test_service().await;
    // The empty workflow ran to completion inside `start_execution`
    let execution_id = start_test_execution(&service).await;

    let cancel_req = test_request(CancelExecutionRequest {
        execution_id: execution_id.clone(),
        reason: "Too late".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });
    let refused = service.cancel_execution(cancel_req).await;

    assert_eq!(refused.unwrap_err().code(), tonic::Code::FailedPrecondition);
    let exec = service
        .get_execution(test_request(get_execution_request(&execution_id)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        exec.execution.unwrap().status,
        ExecutionStatus::ExecutionStatusCompleted as i32
    );
}

#[tokio::test]
async fn test_cancel_execution() {
    let service = create_test_service().await;
    let execution_id = pending_execution_as(&service, "test-tenant", "test-ns").await;

    // Cancel execution
    let cancel_req = test_request(CancelExecutionRequest {
        execution_id: execution_id.clone(),
        reason: "Test cancellation".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.cancel_execution(cancel_req).await;
    assert!(result.is_ok());

    // Verify status is cancelled
    let exec = service
        .get_execution(test_request(get_execution_request(&execution_id)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        exec.execution.unwrap().status,
        ExecutionStatus::ExecutionStatusCancelled as i32
    );
}

#[tokio::test]
async fn test_signal_execution() {
    let service = create_test_service().await;
    let execution_id = start_test_execution(&service).await;

    // Send signal
    let signal_req = test_request(SignalExecutionRequest {
        execution_id: execution_id.clone(),
        signal_name: "test-signal".to_string(),
        data: Some(prost_types::Value {
            kind: Some(Kind::StringValue("test-data".to_string())),
        }),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.signal_execution(signal_req).await;
    assert!(result.is_ok());

    // The signal is stored for the execution, with the data as its payload
    let owner = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let stored = service
        .storage
        .check_signal(&owner, &execution_id, "test-signal")
        .await
        .unwrap();
    assert_eq!(stored, Some(json!("test-data")));
    // and consumed by reading it
    assert_eq!(
        service
            .storage
            .check_signal(&owner, &execution_id, "test-signal")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn test_query_execution() {
    let service = create_test_service().await;
    let execution_id = start_test_execution(&service).await;

    // Query status
    let query_req = test_request(QueryExecutionRequest {
        execution_id: execution_id.clone(),
        query_name: "status".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let response = service
        .query_execution(query_req)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        response.result,
        Some(prost_types::Value {
            kind: Some(Kind::StringValue("ExecutionStatusCompleted".to_string()))
        })
    );

    // Query current_step: a workflow without steps has none
    let query_req = test_request(QueryExecutionRequest {
        execution_id,
        query_name: "current_step".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let response = service
        .query_execution(query_req)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        response.result,
        Some(prost_types::Value {
            kind: Some(Kind::StringValue(String::new()))
        })
    );
}

#[tokio::test]
async fn test_get_step_executions() {
    let service = create_test_service().await;
    let execution_id = start_test_execution(&service).await;

    // Get step executions
    let request_id = ulid::Ulid::new().to_string();
    let get_steps_req = test_request(GetStepExecutionsRequest {
        execution_id,
        page_size: 0,
        page_token: String::new(),
        request_id: request_id.clone(),
    });

    let response = service
        .get_step_executions(get_steps_req)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.request_id, request_id);
    // The definition has no steps, so no step executions are recorded.
    assert!(response.step_executions.is_empty());
}

#[tokio::test]
async fn test_invalid_requests() {
    let service = create_test_service().await;

    // Test empty definition_id
    let mut empty_definition = start_request(None);
    empty_definition.definition_id = String::new();

    let result = service
        .start_execution(test_request(empty_definition))
        .await;
    assert_eq!(result.unwrap_err().code(), tonic::Code::InvalidArgument);

    // Test empty execution_id
    let result = service
        .get_execution(test_request(get_execution_request("")))
        .await;
    assert_eq!(result.unwrap_err().code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn test_request_without_tenant_is_rejected() {
    let service = create_test_service().await;

    let get_req = Request::new(GetDefinitionRequest {
        id: "test-workflow".to_string(),
        version: "1.0".to_string(),
        request_id: ulid::Ulid::new().to_string(),
    });

    let result = service.get_definition(get_req).await;
    assert_eq!(result.unwrap_err().code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn test_request_without_namespace_is_permission_denied() {
    let service = create_test_service().await;
    let execution_id = start_execution_as(&service, "tenant-a", "ns").await;

    // A namespace-less caller must not be widened to every namespace of its tenant
    let definition = service
        .get_definition(as_tenant(
            GetDefinitionRequest {
                id: "test-workflow".to_string(),
                version: "1.0".to_string(),
                request_id: ulid::Ulid::new().to_string(),
            },
            "tenant-a",
            "",
        ))
        .await;
    assert_eq!(
        definition.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );

    let definitions = service
        .list_definitions(as_tenant(
            ListDefinitionsRequest {
                page_size: 0,
                page_token: String::new(),
                label_filter: std::collections::HashMap::new(),
                name_prefix: String::new(),
                request_id: ulid::Ulid::new().to_string(),
            },
            "tenant-a",
            "",
        ))
        .await;
    assert_eq!(
        definitions.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );

    let executions = service
        .list_executions(as_tenant(
            ListExecutionsRequest {
                page_size: 0,
                page_token: String::new(),
                definition_id: String::new(),
                status: 0,
                label_filter: std::collections::HashMap::new(),
                started_after: None,
                started_before: None,
                request_id: ulid::Ulid::new().to_string(),
            },
            "tenant-a",
            "",
        ))
        .await;
    assert_eq!(
        executions.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );

    let execution = service
        .get_execution(as_tenant(
            get_execution_request(&execution_id),
            "tenant-a",
            "",
        ))
        .await;
    assert_eq!(execution.unwrap_err().code(), tonic::Code::PermissionDenied);
}

#[tokio::test]
async fn test_tenants_cannot_see_each_others_workflows() {
    let service = create_test_service().await;
    let execution_id = start_execution_as(&service, "tenant-a", "ns").await;

    // Tenant A sees both.
    service
        .get_execution(as_tenant(
            get_execution_request(&execution_id),
            "tenant-a",
            "ns",
        ))
        .await
        .unwrap();

    // Tenant B sees neither, nor its listings.
    let get_definition = service
        .get_definition(as_tenant(
            GetDefinitionRequest {
                id: "test-workflow".to_string(),
                version: "1.0".to_string(),
                request_id: ulid::Ulid::new().to_string(),
            },
            "tenant-b",
            "ns",
        ))
        .await;
    assert_eq!(get_definition.unwrap_err().code(), tonic::Code::NotFound);

    let get_execution = service
        .get_execution(as_tenant(
            get_execution_request(&execution_id),
            "tenant-b",
            "ns",
        ))
        .await;
    assert_eq!(get_execution.unwrap_err().code(), tonic::Code::NotFound);

    assert!(listed_definitions(&service, "tenant-b", "ns")
        .await
        .is_empty());
    assert!(listed_executions(&service, "tenant-b", "ns")
        .await
        .is_empty());
    // Tenant A's own listings still show its workflow
    assert_eq!(
        listed_definitions(&service, "tenant-a", "ns").await.len(),
        1
    );
    assert_eq!(listed_executions(&service, "tenant-a", "ns").await.len(), 1);
}

/// The definitions `tenant`/`namespace` sees when it lists without a filter.
async fn listed_definitions(
    service: &WorkflowServiceImpl,
    tenant: &str,
    namespace: &str,
) -> Vec<ProtoWorkflowDefinition> {
    service
        .list_definitions(as_tenant(
            ListDefinitionsRequest {
                page_size: 0,
                page_token: String::new(),
                label_filter: std::collections::HashMap::new(),
                name_prefix: String::new(),
                request_id: ulid::Ulid::new().to_string(),
            },
            tenant,
            namespace,
        ))
        .await
        .unwrap()
        .into_inner()
        .definitions
}

/// The executions `tenant`/`namespace` sees when it lists without a filter.
async fn listed_executions(
    service: &WorkflowServiceImpl,
    tenant: &str,
    namespace: &str,
) -> Vec<plexspaces_proto::workflow::v1::WorkflowExecution> {
    service
        .list_executions(as_tenant(
            ListExecutionsRequest {
                page_size: 0,
                page_token: String::new(),
                definition_id: String::new(),
                status: 0,
                label_filter: std::collections::HashMap::new(),
                started_after: None,
                started_before: None,
                request_id: ulid::Ulid::new().to_string(),
            },
            tenant,
            namespace,
        ))
        .await
        .unwrap()
        .into_inner()
        .executions
}

fn cancel_request(
    execution_id: &str,
    tenant: &str,
    namespace: &str,
) -> Request<CancelExecutionRequest> {
    as_tenant(
        CancelExecutionRequest {
            execution_id: execution_id.to_string(),
            reason: "test".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        },
        tenant,
        namespace,
    )
}

fn signal_request(
    execution_id: &str,
    tenant: &str,
    namespace: &str,
) -> Request<SignalExecutionRequest> {
    as_tenant(
        SignalExecutionRequest {
            execution_id: execution_id.to_string(),
            signal_name: "approval".to_string(),
            data: None,
            request_id: ulid::Ulid::new().to_string(),
        },
        tenant,
        namespace,
    )
}

fn query_request(
    execution_id: &str,
    tenant: &str,
    namespace: &str,
) -> Request<QueryExecutionRequest> {
    as_tenant(
        QueryExecutionRequest {
            execution_id: execution_id.to_string(),
            query_name: "status".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        },
        tenant,
        namespace,
    )
}

fn step_executions_request(
    execution_id: &str,
    tenant: &str,
    namespace: &str,
) -> Request<GetStepExecutionsRequest> {
    as_tenant(
        GetStepExecutionsRequest {
            execution_id: execution_id.to_string(),
            page_size: 0,
            page_token: String::new(),
            request_id: ulid::Ulid::new().to_string(),
        },
        tenant,
        namespace,
    )
}

#[tokio::test]
async fn test_execution_rpcs_reject_other_tenants_and_namespaces() {
    let service = create_test_service().await;
    let execution_id = start_execution_as(&service, "tenant-a", "ns").await;

    // Another tenant and another namespace of the owning tenant.
    for (tenant, namespace) in [("tenant-b", "ns"), ("tenant-a", "other-ns")] {
        let cancel = service
            .cancel_execution(cancel_request(&execution_id, tenant, namespace))
            .await;
        assert_eq!(cancel.unwrap_err().code(), tonic::Code::NotFound);

        let signal = service
            .signal_execution(signal_request(&execution_id, tenant, namespace))
            .await;
        assert_eq!(signal.unwrap_err().code(), tonic::Code::NotFound);

        let query = service
            .query_execution(query_request(&execution_id, tenant, namespace))
            .await;
        assert_eq!(query.unwrap_err().code(), tonic::Code::NotFound);

        let steps = service
            .get_step_executions(step_executions_request(&execution_id, tenant, namespace))
            .await;
        assert_eq!(steps.unwrap_err().code(), tonic::Code::NotFound);
    }

    // The rejected cancellations left the owner's execution untouched.
    let execution = service
        .get_execution(as_tenant(
            get_execution_request(&execution_id),
            "tenant-a",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner()
        .execution
        .unwrap();
    assert_ne!(
        execution.status,
        ExecutionStatus::ExecutionStatusCancelled as i32
    );
}

#[tokio::test]
async fn test_execution_rpcs_succeed_for_owner() {
    let service = create_test_service().await;
    let execution_id = pending_execution_as(&service, "tenant-a", "ns").await;

    service
        .signal_execution(signal_request(&execution_id, "tenant-a", "ns"))
        .await
        .unwrap();
    service
        .query_execution(query_request(&execution_id, "tenant-a", "ns"))
        .await
        .unwrap();
    service
        .get_step_executions(step_executions_request(&execution_id, "tenant-a", "ns"))
        .await
        .unwrap();
    service
        .cancel_execution(cancel_request(&execution_id, "tenant-a", "ns"))
        .await
        .unwrap();

    let execution = service
        .get_execution(as_tenant(
            get_execution_request(&execution_id),
            "tenant-a",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner()
        .execution
        .unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::ExecutionStatusCancelled as i32
    );
}

#[tokio::test]
async fn test_execution_rpcs_without_tenant_are_rejected() {
    let service = create_test_service().await;
    let execution_id = start_execution_as(&service, "tenant-a", "ns").await;

    let cancel = service
        .cancel_execution(Request::new(CancelExecutionRequest {
            execution_id: execution_id.clone(),
            reason: "test".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await;
    assert_eq!(cancel.unwrap_err().code(), tonic::Code::InvalidArgument);

    let signal = service
        .signal_execution(Request::new(SignalExecutionRequest {
            execution_id: execution_id.clone(),
            signal_name: "approval".to_string(),
            data: None,
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await;
    assert_eq!(signal.unwrap_err().code(), tonic::Code::InvalidArgument);

    let query = service
        .query_execution(Request::new(QueryExecutionRequest {
            execution_id: execution_id.clone(),
            query_name: "status".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await;
    assert_eq!(query.unwrap_err().code(), tonic::Code::InvalidArgument);

    let steps = service
        .get_step_executions(Request::new(GetStepExecutionsRequest {
            execution_id,
            page_size: 0,
            page_token: String::new(),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await;
    assert_eq!(steps.unwrap_err().code(), tonic::Code::InvalidArgument);
}

/// Saves definition `id` in `version` for `tenant`/`namespace`.
async fn define_version(
    service: &WorkflowServiceImpl,
    tenant: &str,
    namespace: &str,
    id: &str,
    version: &str,
) {
    let definition = ProtoWorkflowDefinition {
        id: id.to_string(),
        name: format!("{id} {version}"),
        version: version.to_string(),
        ..Default::default()
    };
    service
        .create_definition(as_tenant(
            CreateDefinitionRequest {
                definition: Some(definition),
                request_id: ulid::Ulid::new().to_string(),
            },
            tenant,
            namespace,
        ))
        .await
        .unwrap();
}

fn get_definition_request(id: &str, version: &str) -> GetDefinitionRequest {
    GetDefinitionRequest {
        id: id.to_string(),
        version: version.to_string(),
        request_id: ulid::Ulid::new().to_string(),
    }
}

#[tokio::test]
async fn test_empty_version_resolves_to_the_highest_version() {
    let service = create_test_service().await;
    for version in ["1.2", "1.10", "1.9", "0.99"] {
        define_version(&service, "test-tenant", "test-ns", "wf", version).await;
    }
    // Another definition and another tenant's higher version do not count
    define_version(&service, "test-tenant", "test-ns", "other", "9.0").await;
    define_version(&service, "other-tenant", "test-ns", "wf", "7.0").await;

    let definition = service
        .get_definition(test_request(get_definition_request("wf", "")))
        .await
        .unwrap()
        .into_inner()
        .definition
        .unwrap();
    assert_eq!(definition.version, "1.10");

    // An explicit version is read as given
    let definition = service
        .get_definition(test_request(get_definition_request("wf", "1.2")))
        .await
        .unwrap()
        .into_inner()
        .definition
        .unwrap();
    assert_eq!(definition.version, "1.2");
}

#[tokio::test]
async fn test_start_execution_without_a_version_runs_the_highest_version() {
    let service = create_test_service().await;
    for version in ["2.0", "10.0"] {
        define_version(&service, "test-tenant", "test-ns", "wf", version).await;
    }
    let mut request = start_request(None);
    request.definition_id = "wf".to_string();
    request.definition_version = String::new();

    let execution_id = service
        .start_execution(test_request(request))
        .await
        .unwrap()
        .into_inner()
        .execution_id;

    let execution = service
        .get_execution(test_request(get_execution_request(&execution_id)))
        .await
        .unwrap()
        .into_inner()
        .execution
        .unwrap();
    assert_eq!(execution.definition_version, "10.0");
}

#[tokio::test]
async fn test_empty_version_of_an_unknown_definition_is_not_found() {
    let service = create_test_service().await;
    // Only another tenant has this definition
    define_version(&service, "other-tenant", "test-ns", "wf", "1.0").await;

    let get = service
        .get_definition(test_request(get_definition_request("wf", "")))
        .await;
    assert_eq!(get.unwrap_err().code(), tonic::Code::NotFound);

    let mut request = start_request(None);
    request.definition_id = "wf".to_string();
    request.definition_version = String::new();
    let start = service.start_execution(test_request(request)).await;
    assert_eq!(start.unwrap_err().code(), tonic::Code::NotFound);
}

#[test]
fn test_versions_are_ordered_by_segment() {
    use super::service::version_order;
    use std::cmp::Ordering::{Equal, Greater, Less};

    assert_eq!(version_order("1.10", "1.9"), Greater);
    assert_eq!(version_order("1.9", "1.10"), Less);
    assert_eq!(version_order("2", "10"), Less);
    assert_eq!(version_order("1.0", "1.0"), Equal);
    // A version that continues an equal prefix is higher
    assert_eq!(version_order("1.0.1", "1.0"), Greater);
    // A numeric segment is below a text one; text compares as text
    assert_eq!(version_order("1.0", "1.beta"), Less);
    assert_eq!(version_order("1.alpha", "1.beta"), Less);
}

#[test]
fn test_a_prerelease_ranks_below_its_release() {
    use super::service::version_order;
    use std::cmp::Ordering::{Equal, Greater, Less};

    assert_eq!(version_order("1.0-beta", "1.0"), Less);
    assert_eq!(version_order("1.0", "1.0-beta"), Greater);
    assert_eq!(version_order("1.0.0-rc.1", "1.0.0"), Less);
    // The release part decides first
    assert_eq!(version_order("1.0-beta", "0.9"), Greater);
    assert_eq!(version_order("2.0-alpha", "1.9"), Greater);
    // Pre-release tags compare among themselves; numeric identifiers by value
    assert_eq!(version_order("1.0-alpha", "1.0-beta"), Less);
    assert_eq!(version_order("1.0-rc.2", "1.0-rc.10"), Less);
    assert_eq!(version_order("1.0-rc", "1.0-rc.1"), Less);
    // Build metadata does not rank
    assert_eq!(version_order("1.0+build5", "1.0+build9"), Equal);
    assert_eq!(version_order("1.0-beta+x", "1.0-beta"), Equal);
}

#[tokio::test]
async fn test_an_empty_version_resolves_to_the_release_over_its_prerelease() {
    let service = create_test_service().await;
    for version in ["1.0", "1.1-beta", "1.0-rc1"] {
        define_version(&service, "test-tenant", "test-ns", "wf", version).await;
    }
    assert_eq!(latest_version(&service, "wf").await, "1.1-beta");
    define_version(&service, "test-tenant", "test-ns", "wf", "1.1").await;
    assert_eq!(latest_version(&service, "wf").await, "1.1");
}

/// The version `get_definition` resolves for an empty version of definition `id`.
async fn latest_version(service: &WorkflowServiceImpl, id: &str) -> String {
    service
        .get_definition(test_request(get_definition_request(id, "")))
        .await
        .unwrap()
        .into_inner()
        .definition
        .unwrap()
        .version
}

// ---------------------------------------------------------------------------------------
// Paging: page_size is clamped, the token continues the sweep, the end is an empty token
// ---------------------------------------------------------------------------------------

fn list_definitions_page(page_size: i32, page_token: &str) -> ListDefinitionsRequest {
    ListDefinitionsRequest {
        page_size,
        page_token: page_token.to_string(),
        label_filter: std::collections::HashMap::new(),
        name_prefix: String::new(),
        request_id: ulid::Ulid::new().to_string(),
    }
}

fn list_executions_page(
    definition_id: &str,
    page_size: i32,
    page_token: &str,
) -> ListExecutionsRequest {
    ListExecutionsRequest {
        page_size,
        page_token: page_token.to_string(),
        definition_id: definition_id.to_string(),
        status: 0,
        label_filter: std::collections::HashMap::new(),
        started_after: None,
        started_before: None,
        request_id: ulid::Ulid::new().to_string(),
    }
}

#[tokio::test]
async fn test_list_definitions_pages_with_next_page_token() {
    let service = create_test_service().await;
    for index in 0..5 {
        define_version(
            &service,
            "test-tenant",
            "test-ns",
            &format!("wf-{index}"),
            "1.0",
        )
        .await;
    }

    let mut ids = Vec::new();
    let mut sizes = Vec::new();
    let mut token = String::new();
    loop {
        let response = service
            .list_definitions(test_request(list_definitions_page(2, &token)))
            .await
            .unwrap()
            .into_inner();
        sizes.push(response.definitions.len());
        ids.extend(response.definitions.into_iter().map(|d| d.id));
        token = response.next_page_token;
        if token.is_empty() {
            break;
        }
    }
    assert_eq!(sizes, vec![2, 2, 1]);
    assert_eq!(ids, vec!["wf-0", "wf-1", "wf-2", "wf-3", "wf-4"]);

    // Exactly one page of everything ends with an empty token
    let all = service
        .list_definitions(test_request(list_definitions_page(5, "")))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        (all.definitions.len(), all.next_page_token.as_str()),
        (5, "")
    );
}

#[tokio::test]
async fn test_page_size_is_clamped_and_a_negative_one_is_refused() {
    let service = create_test_service().await;
    define_version(&service, "test-tenant", "test-ns", "wf", "1.0").await;

    // 0 is the default size and a size above the maximum is clamped: both are served
    for page_size in [0, 1, 1000, 1001, i32::MAX] {
        let response = service
            .list_definitions(test_request(list_definitions_page(page_size, "")))
            .await;
        assert_eq!(
            response.unwrap().into_inner().definitions.len(),
            1,
            "page_size {page_size}"
        );
    }
    for page_size in [-1, i32::MIN] {
        let refused = service
            .list_definitions(test_request(list_definitions_page(page_size, "")))
            .await;
        assert_eq!(
            refused.unwrap_err().code(),
            tonic::Code::InvalidArgument,
            "{page_size}"
        );
    }
}

#[tokio::test]
async fn test_a_bad_page_token_is_invalid_argument_and_a_foreign_one_too() {
    let service = create_test_service().await;
    for index in 0..3 {
        define_version(&service, "tenant-a", "ns", &format!("wf-{index}"), "1.0").await;
    }
    let token = service
        .list_definitions(as_tenant(list_definitions_page(1, ""), "tenant-a", "ns"))
        .await
        .unwrap()
        .into_inner()
        .next_page_token;
    assert!(!token.is_empty());

    for bad in ["garbage", "v1.zz", "v1.00"] {
        let refused = service
            .list_definitions(as_tenant(list_definitions_page(1, bad), "tenant-a", "ns"))
            .await;
        assert_eq!(
            refused.unwrap_err().code(),
            tonic::Code::InvalidArgument,
            "{bad}"
        );
    }
    // The token of tenant A, presented by tenant B or by another namespace of A
    for (tenant, namespace) in [("tenant-b", "ns"), ("tenant-a", "other")] {
        let refused = service
            .list_definitions(as_tenant(
                list_definitions_page(1, &token),
                tenant,
                namespace,
            ))
            .await
            .unwrap_err();
        assert_eq!(
            refused.code(),
            tonic::Code::InvalidArgument,
            "{tenant}/{namespace}"
        );
        assert!(
            refused.message().contains("another"),
            "{}",
            refused.message()
        );
    }
}

#[tokio::test]
async fn test_list_executions_pages_and_filters_by_definition_in_the_query() {
    let service = create_test_service().await;
    define_version(&service, "test-tenant", "test-ns", "wf-a", "1.0").await;
    define_version(&service, "test-tenant", "test-ns", "wf-b", "1.0").await;
    let owner = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let mut created = Vec::new();
    for definition in ["wf-a", "wf-b", "wf-a", "wf-b", "wf-a", "wf-a"] {
        let id = service
            .storage
            .create_execution(
                &owner,
                definition,
                "1.0",
                json!({}),
                std::collections::HashMap::new(),
            )
            .await
            .unwrap();
        created.push((definition, id));
    }

    // Unfiltered: three pages of two, in creation order, the last without a token
    let mut seen = Vec::new();
    let mut token = String::new();
    let mut tokens = 0;
    loop {
        let response = service
            .list_executions(test_request(list_executions_page("", 2, &token)))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.executions.len(), 2);
        seen.extend(response.executions.into_iter().map(|e| e.execution_id));
        token = response.next_page_token;
        if token.is_empty() {
            break;
        }
        tokens += 1;
    }
    assert_eq!(tokens, 2);
    assert_eq!(
        seen,
        created.iter().map(|(_, id)| id.clone()).collect::<Vec<_>>()
    );

    // Filtered by definition: the filter is part of the storage query, so every page but the
    // last is full and a token never accompanies a page the filter emptied. wf-a has four
    // executions: pages of 3 and 1; wf-b has two: one page of 2 without a token.
    for (definition, sizes) in [("wf-a", vec![3, 1]), ("wf-b", vec![2])] {
        let mut matches = Vec::new();
        let mut seen_sizes = Vec::new();
        let mut token = String::new();
        loop {
            let size = if definition == "wf-a" { 3 } else { 2 };
            let response = service
                .list_executions(test_request(list_executions_page(definition, size, &token)))
                .await
                .unwrap()
                .into_inner();
            assert!(response
                .executions
                .iter()
                .all(|e| e.definition_id == definition));
            seen_sizes.push(response.executions.len());
            matches.extend(response.executions.into_iter().map(|e| e.execution_id));
            token = response.next_page_token;
            if token.is_empty() {
                break;
            }
        }
        let expected: Vec<String> = created
            .iter()
            .filter(|(d, _)| *d == definition)
            .map(|(_, id)| id.clone())
            .collect();
        assert_eq!(matches, expected, "{definition}");
        assert_eq!(seen_sizes, sizes, "{definition}: full pages, then the rest");
    }
}

#[tokio::test]
async fn test_get_step_executions_pages_oldest_first() {
    let service = create_test_service().await;
    let id = pending_execution_as(&service, "test-tenant", "test-ns").await;
    let owner = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let mut steps = Vec::new();
    for index in 0..5 {
        let step = service
            .storage
            .create_step_execution(&owner, &id, &format!("s{index}"), json!({}))
            .await
            .unwrap();
        steps.push(step);
    }

    let mut seen = Vec::new();
    let mut token = String::new();
    loop {
        let response = service
            .get_step_executions(test_request(GetStepExecutionsRequest {
                execution_id: id.clone(),
                page_size: 2,
                page_token: token.clone(),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        seen.extend(
            response
                .step_executions
                .into_iter()
                .map(|s| s.step_execution_id),
        );
        token = response.next_page_token;
        if token.is_empty() {
            break;
        }
    }
    assert_eq!(seen, steps);
}

#[tokio::test]
async fn test_the_latest_version_is_found_across_storage_pages() {
    let service = create_test_service().await;
    // 1001 versions: more than one storage page of the maximum size (1000). In byte order the
    // last version is "1.999", in version order it is "1.1000".
    for minor in 0..=1000 {
        define_version(
            &service,
            "test-tenant",
            "test-ns",
            "wf",
            &format!("1.{minor}"),
        )
        .await;
    }
    assert_eq!(latest_version(&service, "wf").await, "1.1000");
}

mod namespace_auth {
    use super::*;
    use plexspaces_actor::namespace_test_callers::{assert_outcome, request, Case, CALLERS, OTHER};
    use plexspaces_proto::workflow::v1::workflow_service_server::WorkflowService;
    use tonic::Code;

    #[tokio::test]
    async fn every_caller_reaches_its_definitions_only_inside_its_grant() {
        for caller in CALLERS.iter() {
            for case in [Case::Own, Case::Empty] {
                let service = create_test_service().await;
                let result = service
                    .list_definitions(request(caller, case, list_definitions_page(10, "")))
                    .await;
                let label = format!("{} / {case:?}", caller.name);
                // The storage refuses an empty namespace for everyone with its own
                // `PermissionDenied` ("Permission denied"); past the grant check the call may
                // end there, with a message other than the grant's fixed one.
                assert_outcome(
                    &label,
                    result,
                    caller.is_denied(case),
                    &[Code::Ok, Code::PermissionDenied],
                );
            }
        }
    }

    /// `message` from `caller` with the `x-namespace` header `OTHER`.
    fn in_other<T>(
        caller: &plexspaces_actor::namespace_test_callers::Caller,
        message: T,
    ) -> Request<T> {
        let mut call = request(caller, Case::Own, message);
        call.metadata_mut()
            .insert("x-namespace", OTHER.parse().unwrap());
        call
    }

    #[tokio::test]
    async fn a_refused_mutation_creates_neither_a_definition_nor_an_execution() {
        let service = create_test_service().await;
        let (restricted, wildcard) = (&CALLERS[0], &CALLERS[1]);
        service
            .create_definition(in_other(
                wildcard,
                CreateDefinitionRequest {
                    definition: Some(proto_definition()),
                    request_id: ulid::Ulid::new().to_string(),
                },
            ))
            .await
            .unwrap();

        // A second definition and an execution of the first, both refused for the restricted caller.
        let refused_definition = ProtoWorkflowDefinition {
            id: "intruder".to_string(),
            ..proto_definition()
        };
        let created = service
            .create_definition(in_other(
                restricted,
                CreateDefinitionRequest {
                    definition: Some(refused_definition),
                    request_id: ulid::Ulid::new().to_string(),
                },
            ))
            .await;
        assert_outcome("create", created, true, &[]);
        let started = service
            .start_execution(in_other(restricted, start_request(None)))
            .await;
        assert_outcome("start", started, true, &[]);

        let definitions = service
            .list_definitions(in_other(wildcard, list_definitions_page(10, "")))
            .await
            .unwrap()
            .into_inner()
            .definitions;
        let ids: Vec<_> = definitions.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            ["test-workflow"],
            "the refused definition was not stored"
        );
        let executions = service
            .list_executions(in_other(wildcard, list_executions_page("", 10, "")))
            .await
            .unwrap()
            .into_inner()
            .executions;
        assert!(
            executions.is_empty(),
            "the refused execution was not started"
        );
    }

    #[tokio::test]
    async fn a_header_naming_another_namespace_is_refused_when_the_grant_lacks_it() {
        for caller in CALLERS.iter() {
            let service = create_test_service().await;
            let mut call = request(caller, Case::Own, list_definitions_page(10, ""));
            call.metadata_mut()
                .insert("x-namespace", OTHER.parse().unwrap());
            let denied = matches!(caller.name, "restricted" | "no claim");
            assert_outcome(
                caller.name,
                service.list_definitions(call).await,
                denied,
                &[Code::Ok],
            );
        }
    }
}

#[tokio::test]
async fn list_executions_refuses_filters_the_storage_cannot_apply() {
    let service = create_test_service().await;
    let mut request = ListExecutionsRequest::default();
    request
        .label_filter
        .insert("team".to_string(), "a".to_string());
    let status = service
        .list_executions(test_request(request))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);

    let request = ListExecutionsRequest {
        started_after: Some(prost_types::Timestamp {
            seconds: 1,
            nanos: 0,
        }),
        ..Default::default()
    };
    let status = service
        .list_executions(test_request(request))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}
