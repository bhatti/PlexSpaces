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

//! `GetWorkflows`: empty node and the shared workflow storage.

use super::support::{create_dashboard_service, create_file_backed_test_node, create_test_node};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetWorkflowsRequest,
};
use plexspaces_workflow::storage::{SqlWorkflowStorage, WorkflowStorage};
use plexspaces_workflow::types::{ExecutionStatus, WorkflowDefinition};
use tonic::Request;

/// Tags a request with the tenant and namespace the workflow storage is read in.
fn scoped(
    request: GetWorkflowsRequest,
    tenant: &str,
    namespace: &str,
) -> Request<GetWorkflowsRequest> {
    let mut request = Request::new(request);
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", namespace.parse().unwrap());
    request
}

#[tokio::test]
async fn test_get_workflows_of_a_scope_without_executions_is_empty() {
    let (_db, node) = create_test_node("test-node-workflows").await;
    let service = create_dashboard_service(node.clone()).await;
    let request_id = ulid::Ulid::new().to_string();

    let request = scoped(
        GetWorkflowsRequest {
            request_id: request_id.clone(),
            node_id: String::new(),
            tenant_id: String::new(),
            definition_id: String::new(),
            status: 0, // every status
            page_size: 0,
            page_token: String::new(),
        },
        "test-tenant",
        "test-ns",
    );

    let response = service.get_workflows(request).await.unwrap().into_inner();

    assert!(response.workflows.is_empty());
    assert_eq!(response.request_id, request_id);
    assert_eq!(
        response.next_page_token, "",
        "an empty list is one page without a next token"
    );
}

#[tokio::test]
async fn test_get_workflows_without_tenant_and_namespace_is_permission_denied() {
    let (_db, node) = create_test_node("test-node-workflows-unscoped").await;
    let service = create_dashboard_service(node.clone()).await;

    // Workflow storage is read within one tenant and namespace; an unscoped (system-scope)
    // request is refused instead of listing every tenant's executions
    let request = Request::new(GetWorkflowsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        definition_id: String::new(),
        status: 0,
        page_size: 0,
        page_token: String::new(),
    });

    let error = service.get_workflows(request).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
}

#[tokio::test]
async fn test_get_workflows_reads_shared_storage_and_filters() {
    let (_db, node, connection_string) =
        create_file_backed_test_node("test-node-workflows-storage").await;
    let storage = SqlWorkflowStorage::new_sqlite(&connection_string)
        .await
        .unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    storage
        .save_definition(
            &ctx,
            &WorkflowDefinition {
                id: "order-approval".to_string(),
                name: "Order Approval".to_string(),
                version: "1.0.0".to_string(),
                steps: Vec::new(),
                default_timeout: None,
                default_retry: None,
                labels: std::collections::HashMap::new(),
                created_at: None,
                updated_at: None,
            },
        )
        .await
        .unwrap();
    let execution_id = storage
        .create_execution_with_node(
            &ctx,
            "order-approval",
            "1.0.0",
            serde_json::json!({"order_id": "123"}),
            std::collections::HashMap::new(),
            Some(node.id().as_str()),
        )
        .await
        .unwrap();
    storage
        .update_execution_status(&ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();

    let service = create_dashboard_service(node.clone()).await;
    let request = scoped(
        GetWorkflowsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: node.id().as_str().to_string(),
            tenant_id: String::new(),
            definition_id: "order-approval".to_string(),
            status: plexspaces_proto::workflow::v1::ExecutionStatus::ExecutionStatusRunning as i32,
            page_size: 0,
            page_token: String::new(),
        },
        ctx.tenant_id(),
        ctx.namespace(),
    );

    let response = service.get_workflows(request).await.unwrap().into_inner();
    assert_eq!(response.workflows.len(), 1);
    let workflow = response.workflows.first().unwrap();
    let execution = workflow.execution.as_ref().unwrap();
    assert_eq!(execution.execution_id, execution_id);
    assert_eq!(execution.definition_id, "order-approval");
    assert_eq!(
        execution.status,
        plexspaces_proto::workflow::v1::ExecutionStatus::ExecutionStatusRunning as i32
    );
    assert_eq!(execution.node_id, node.id().as_str());
    let definition = workflow.definition.as_ref().unwrap();
    assert_eq!(definition.id, "order-approval");
    assert_eq!(definition.name, "Order Approval");

    // A filter that matches nothing returns nothing
    let list = |definition_id: &str, node_id: &str, status: ExecutionStatus| {
        let request = scoped(
            GetWorkflowsRequest {
                request_id: ulid::Ulid::new().to_string(),
                node_id: node_id.to_string(),
                tenant_id: String::new(),
                definition_id: definition_id.to_string(),
                status: status as i32,
                page_size: 0,
                page_token: String::new(),
            },
            ctx.tenant_id(),
            ctx.namespace(),
        );
        service.get_workflows(request)
    };
    let running = || ExecutionStatus::ExecutionStatusRunning;
    let other_definition = list("other-definition", node.id().as_str(), running()).await;
    assert!(other_definition.unwrap().into_inner().workflows.is_empty());
    let other_node = list("order-approval", "other-node", running()).await;
    assert!(other_node.unwrap().into_inner().workflows.is_empty());
    let other_status = list(
        "order-approval",
        node.id().as_str(),
        ExecutionStatus::ExecutionStatusCompleted,
    )
    .await;
    assert!(other_status.unwrap().into_inner().workflows.is_empty());
}

/// Saves the definition `wf` and one running execution of it for `ctx`.
async fn seed_running_execution(storage: &dyn WorkflowStorage, ctx: &RequestContext) -> String {
    storage
        .save_definition(
            ctx,
            &WorkflowDefinition {
                id: "wf".to_string(),
                name: format!("Workflow of {}", ctx.tenant_id()),
                version: "1.0.0".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let execution_id = storage
        .create_execution(
            ctx,
            "wf",
            "1.0.0",
            serde_json::json!({}),
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
    storage
        .update_execution_status(ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();
    execution_id
}

#[tokio::test]
async fn test_get_workflows_excludes_other_tenants_and_namespaces() {
    let (_db, node, connection_string) =
        create_file_backed_test_node("test-node-workflows-isolation").await;
    let storage = SqlWorkflowStorage::new_sqlite(&connection_string)
        .await
        .unwrap();
    let tenant_a = RequestContext::new_without_auth("tenant-a".into(), "ns".into());
    let tenant_b = RequestContext::new_without_auth("tenant-b".into(), "ns".into());
    let tenant_a_other_ns = RequestContext::new_without_auth("tenant-a".into(), "other-ns".into());
    let execution_a = seed_running_execution(&storage, &tenant_a).await;
    let execution_b = seed_running_execution(&storage, &tenant_b).await;
    let execution_a_other_ns = seed_running_execution(&storage, &tenant_a_other_ns).await;

    let service = create_dashboard_service(node.clone()).await;
    for (caller, expected, definition_name) in [
        (&tenant_a, &execution_a, "Workflow of tenant-a"),
        (&tenant_b, &execution_b, "Workflow of tenant-b"),
        (
            &tenant_a_other_ns,
            &execution_a_other_ns,
            "Workflow of tenant-a",
        ),
    ] {
        let request = scoped(
            GetWorkflowsRequest {
                request_id: ulid::Ulid::new().to_string(),
                node_id: String::new(),
                tenant_id: String::new(),
                definition_id: String::new(),
                status: 0,
                page_size: 0,
                page_token: String::new(),
            },
            caller.tenant_id(),
            caller.namespace(),
        );
        let response = service.get_workflows(request).await.unwrap().into_inner();

        // Only the caller's own execution, with the caller's own definition
        assert_eq!(response.workflows.len(), 1, "{}", caller.tenant_id());
        let workflow = &response.workflows[0];
        assert_eq!(&workflow.execution.as_ref().unwrap().execution_id, expected);
        assert_eq!(workflow.definition.as_ref().unwrap().name, definition_name);
    }
}
