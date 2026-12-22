// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Tenant isolation tests for workflow storage.
//!
//! Verifies that workflows created by one tenant cannot be accessed by another.

use super::paged::{all_definitions, all_executions, all_stale, full_history};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_workflow::storage::definition_codec::make_workflow_definition;
use plexspaces_workflow::storage::{RecoveryScope, SqlWorkflowStorage, WorkflowStorage};
use plexspaces_workflow::{ClaimDecision, ExecutionStatus, StepStatus, WorkflowError};
use serde_json::json;
use std::collections::HashMap;

/// The decision of the first takeover of an execution.
fn first_resume() -> ClaimDecision<'static> {
    ClaimDecision::Resume {
        expected_attempts: 0,
        retry_delay_secs: 60,
    }
}

fn ctx(tenant: &str, ns: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.into(), ns.into())
}

#[tokio::test]
async fn test_workflow_definitions_isolated_by_tenant() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();

    let tenant_a = ctx("tenant-a", "ns1");
    let tenant_b = ctx("tenant-b", "ns1");

    let def = make_workflow_definition("shared-name", "Workflow", "1.0", vec![]);

    storage.save_definition(&tenant_a, &def).await.unwrap();

    // Tenant A can access their own definition
    let result = storage
        .get_definition(&tenant_a, "shared-name", "1.0")
        .await;
    assert!(result.is_ok());

    // Tenant B cannot access tenant A's definition
    let result = storage
        .get_definition(&tenant_b, "shared-name", "1.0")
        .await;
    assert!(
        matches!(result, Err(WorkflowError::NotFound(_))),
        "Tenant B should not see tenant A's workflow: {result:?}"
    );
}

#[tokio::test]
async fn test_workflow_list_definitions_filtered_by_tenant() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();

    let tenant_a = ctx("tenant-a", "ns1");
    let tenant_b = ctx("tenant-b", "ns1");

    let def_a = make_workflow_definition("wf-a", "Workflow A", "1.0", vec![]);
    let def_b = make_workflow_definition("wf-b", "Workflow B", "1.0", vec![]);

    storage.save_definition(&tenant_a, &def_a).await.unwrap();
    storage.save_definition(&tenant_b, &def_b).await.unwrap();

    // Tenant A sees only their workflow
    let list_a = all_definitions(&storage, &tenant_a, None).await.unwrap();
    assert_eq!(list_a.len(), 1);
    assert_eq!(list_a[0].id, "wf-a");

    // Tenant B sees only their workflow
    let list_b = all_definitions(&storage, &tenant_b, None).await.unwrap();
    assert_eq!(list_b.len(), 1);
    assert_eq!(list_b[0].id, "wf-b");
}

#[tokio::test]
async fn test_workflow_executions_isolated_by_tenant() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();

    let tenant_a = ctx("tenant-a", "ns1");
    let tenant_b = ctx("tenant-b", "ns1");

    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
    storage.save_definition(&tenant_a, &def).await.unwrap();

    let exec_id = storage
        .create_execution(&tenant_a, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    // Tenant A can access their execution
    let result = storage.get_execution(&tenant_a, &exec_id).await;
    assert!(result.is_ok());

    // Tenant B cannot access tenant A's execution
    let result = storage.get_execution(&tenant_b, &exec_id).await;
    assert!(
        matches!(result, Err(WorkflowError::NotFound(_))),
        "Tenant B should not see tenant A's execution: {result:?}"
    );
}

#[tokio::test]
async fn test_workflow_delete_respects_tenant() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();

    let tenant_a = ctx("tenant-a", "ns1");
    let tenant_b = ctx("tenant-b", "ns1");

    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
    storage.save_definition(&tenant_a, &def).await.unwrap();

    // Tenant B cannot delete tenant A's definition: in B's scope there is nothing to delete,
    // which is not an error
    storage
        .delete_definition(&tenant_b, "wf", "1.0")
        .await
        .unwrap();
    // Verify tenant A's definition still exists
    let still_exists = storage.get_definition(&tenant_a, "wf", "1.0").await;
    assert!(
        still_exists.is_ok(),
        "Tenant A's definition should still exist after B's delete attempt"
    );
}

#[tokio::test]
async fn test_namespace_isolation_within_tenant() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();

    let ns1 = ctx("tenant-a", "ns1");
    let ns2 = ctx("tenant-a", "ns2");

    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
    storage.save_definition(&ns1, &def).await.unwrap();

    // Same tenant, different namespace cannot access
    let result = storage.get_definition(&ns2, "wf", "1.0").await;
    assert!(
        matches!(result, Err(WorkflowError::NotFound(_))),
        "Different namespace should not see the workflow: {result:?}"
    );
}

/// Contexts that must not reach tenant-a/ns1's executions: another tenant and
/// another namespace of the same tenant.
fn foreign_contexts() -> Vec<RequestContext> {
    vec![ctx("tenant-b", "ns1"), ctx("tenant-a", "ns2")]
}

/// Creates an execution owned by tenant-a/ns1 with one recorded step.
async fn seed_owned_execution(storage: &SqlWorkflowStorage) -> String {
    let owner = ctx("tenant-a", "ns1");
    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
    storage.save_definition(&owner, &def).await.unwrap();
    let exec_id = storage
        .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    storage
        .create_step_execution(&owner, &exec_id, "step-1", json!({}))
        .await
        .unwrap();
    exec_id
}

#[tokio::test]
async fn test_update_execution_status_rejects_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_owned_execution(&storage).await;

    for foreign in foreign_contexts() {
        let result = storage
            .update_execution_status(
                &foreign,
                &exec_id,
                ExecutionStatus::ExecutionStatusCancelled,
            )
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );

        // A version-guarded update must not reveal that the execution exists
        let result = storage
            .update_execution_status_with_version(
                &foreign,
                &exec_id,
                ExecutionStatus::ExecutionStatusCancelled,
                Some(1),
            )
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }

    let execution = storage.get_execution(&owner, &exec_id).await.unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::ExecutionStatusPending as i32
    );

    storage
        .update_execution_status(&owner, &exec_id, ExecutionStatus::ExecutionStatusCancelled)
        .await
        .unwrap();
    let execution = storage.get_execution(&owner, &exec_id).await.unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::ExecutionStatusCancelled as i32
    );
}

#[tokio::test]
async fn test_update_execution_status_missing_execution_is_not_found() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");

    let result = storage
        .update_execution_status(&owner, "missing", ExecutionStatus::ExecutionStatusCancelled)
        .await;
    assert!(
        matches!(result, Err(WorkflowError::NotFound(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_send_signal_rejects_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_owned_execution(&storage).await;

    for foreign in foreign_contexts() {
        let result = storage
            .send_signal(&foreign, &exec_id, "approval", json!({"approved": true}))
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }

    // The rejected signals were not stored
    assert_eq!(
        storage
            .check_signal(&owner, &exec_id, "approval")
            .await
            .unwrap(),
        None
    );

    storage
        .send_signal(&owner, &exec_id, "approval", json!({"approved": true}))
        .await
        .unwrap();
    assert_eq!(
        storage
            .check_signal(&owner, &exec_id, "approval")
            .await
            .unwrap(),
        Some(json!({"approved": true}))
    );
}

#[tokio::test]
async fn test_send_signal_missing_execution_is_not_found() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");

    let result = storage
        .send_signal(&owner, "missing", "approval", json!({}))
        .await;
    assert!(
        matches!(result, Err(WorkflowError::NotFound(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_get_step_execution_history_rejects_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_owned_execution(&storage).await;

    for foreign in foreign_contexts() {
        let result = full_history(&storage, &foreign, &exec_id).await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }

    let history = full_history(&storage, &owner, &exec_id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].step_id, "step-1");
}

/// Creates an execution of tenant-a/ns1 that node `node` owns.
async fn seed_node_owned_execution(storage: &SqlWorkflowStorage, node: &str) -> String {
    let owner = ctx("tenant-a", "ns1");
    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
    storage.save_definition(&owner, &def).await.unwrap();
    storage
        .create_execution_with_node(&owner, "wf", "1.0", json!({}), HashMap::new(), Some(node))
        .await
        .unwrap()
}

#[tokio::test]
async fn test_claim_stale_execution_rejects_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_node_owned_execution(&storage, "node-1").await;

    for foreign in foreign_contexts() {
        let result = storage
            .claim_stale_execution(&foreign, &exec_id, "node-2", 300, first_resume())
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }
    let execution = storage.get_execution(&owner, &exec_id).await.unwrap();
    assert_eq!(execution.node_id, "node-1");

    // The owner's execution has a live heartbeat: that is a lost claim, not NotFound
    let result = storage
        .claim_stale_execution(&owner, &exec_id, "node-2", 300, first_resume())
        .await;
    assert!(
        matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
        "{result:?}"
    );
    let execution = storage.get_execution(&owner, &exec_id).await.unwrap();
    assert_eq!(execution.node_id, "node-1");
}

#[tokio::test]
async fn test_update_heartbeat_rejects_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_node_owned_execution(&storage, "node-1").await;

    for foreign in foreign_contexts() {
        let result = storage.update_heartbeat(&foreign, &exec_id, "node-1").await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }

    storage
        .update_heartbeat(&owner, &exec_id, "node-1")
        .await
        .unwrap();
}

#[tokio::test]
async fn test_update_execution_output_rejects_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_owned_execution(&storage).await;

    for foreign in foreign_contexts() {
        let result = storage
            .update_execution_output(&foreign, &exec_id, json!({"leak": true}))
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );

        // A version-guarded update must not reveal that the execution exists
        let result = storage
            .update_execution_output_with_version(
                &foreign,
                &exec_id,
                json!({"leak": true}),
                Some(1),
            )
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }
    let execution = storage.get_execution(&owner, &exec_id).await.unwrap();
    assert!(execution.output.is_none());

    storage
        .update_execution_output(&owner, &exec_id, json!({"result": "ok"}))
        .await
        .unwrap();
    let execution = storage.get_execution(&owner, &exec_id).await.unwrap();
    assert!(execution.output.is_some());
}

#[tokio::test]
async fn test_create_step_execution_rejects_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_owned_execution(&storage).await;

    for foreign in foreign_contexts() {
        let result = storage
            .create_step_execution(&foreign, &exec_id, "step-2", json!({}))
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );

        let result = storage
            .create_step_execution_with_attempt(&foreign, &exec_id, "step-2", json!({}), 2)
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }
    let history = full_history(&storage, &owner, &exec_id).await.unwrap();
    assert_eq!(history.len(), 1);

    storage
        .create_step_execution(&owner, &exec_id, "step-2", json!({}))
        .await
        .unwrap();
    storage
        .create_step_execution_with_attempt(&owner, &exec_id, "step-2", json!({}), 2)
        .await
        .unwrap();
    let history = full_history(&storage, &owner, &exec_id).await.unwrap();
    assert_eq!(history.len(), 3);
}

#[tokio::test]
async fn test_get_and_complete_step_execution_reject_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_owned_execution(&storage).await;
    let step_exec_id = full_history(&storage, &owner, &exec_id).await.unwrap()[0]
        .step_execution_id
        .clone();

    for foreign in foreign_contexts() {
        let result = storage.get_step_execution(&foreign, &step_exec_id).await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );

        let result = storage
            .complete_step_execution(
                &foreign,
                &step_exec_id,
                StepStatus::StepStatusCompleted,
                Some(json!({"leak": true})),
                None,
            )
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }
    let step = storage
        .get_step_execution(&owner, &step_exec_id)
        .await
        .unwrap();
    assert_eq!(step.status, StepStatus::StepStatusRunning as i32);
    assert!(step.output.is_none());

    storage
        .complete_step_execution(
            &owner,
            &step_exec_id,
            StepStatus::StepStatusCompleted,
            Some(json!({"result": "ok"})),
            None,
        )
        .await
        .unwrap();
    let step = storage
        .get_step_execution(&owner, &step_exec_id)
        .await
        .unwrap();
    assert_eq!(step.status, StepStatus::StepStatusCompleted as i32);
}

#[tokio::test]
async fn test_check_signal_rejects_foreign_context() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_owned_execution(&storage).await;
    storage
        .send_signal(&owner, &exec_id, "approval", json!({"approved": true}))
        .await
        .unwrap();

    for foreign in foreign_contexts() {
        let result = storage.check_signal(&foreign, &exec_id, "approval").await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }

    // The foreign attempts did not consume the signal
    assert_eq!(
        storage
            .check_signal(&owner, &exec_id, "approval")
            .await
            .unwrap(),
        Some(json!({"approved": true}))
    );
}

#[tokio::test]
async fn test_update_heartbeat_by_another_node_is_a_conflict() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let exec_id = seed_node_owned_execution(&storage, "node-1").await;

    let result = storage.update_heartbeat(&owner, &exec_id, "node-2").await;
    assert!(
        matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_recovery_scope_requires_the_system_scope() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    seed_owned_execution(&storage).await;

    for tenant_scope in [ctx("tenant-a", "ns1")]
        .into_iter()
        .chain(foreign_contexts())
    {
        let result = RecoveryScope::from_system_context(&tenant_scope);
        assert!(
            matches!(result, Err(WorkflowError::PermissionDenied)),
            "{result:?}"
        );
    }

    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    // The execution is fresh, so a scan with a long threshold finds nothing
    let stale = all_stale(
        &storage,
        &recovery,
        None,
        3600,
        vec![ExecutionStatus::ExecutionStatusPending],
    )
    .await
    .unwrap();
    assert!(stale.is_empty());
}

#[tokio::test]
async fn test_unscoped_contexts_cannot_read_across_tenants() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let exec_id = seed_owned_execution(&storage).await;
    let pending = vec![ExecutionStatus::ExecutionStatusPending];

    // An empty tenant or namespace must never widen a read to other tenants' rows
    let unscoped_contexts = [
        ctx("", "ns1"),
        ctx("tenant-a", ""),
        ctx("", ""),
        RequestContext::system_admin(),
    ];
    for unscoped in unscoped_contexts {
        let listed = all_executions(&storage, &unscoped, pending.clone(), None).await;
        assert!(
            matches!(listed, Err(WorkflowError::PermissionDenied)),
            "{listed:?}"
        );
        let definitions = all_definitions(&storage, &unscoped, None).await;
        assert!(
            matches!(definitions, Err(WorkflowError::PermissionDenied)),
            "{definitions:?}"
        );
        let definition = storage.get_definition(&unscoped, "wf", "1.0").await;
        assert!(
            matches!(definition, Err(WorkflowError::PermissionDenied)),
            "{definition:?}"
        );
        let execution = storage.get_execution(&unscoped, &exec_id).await;
        assert!(
            matches!(execution, Err(WorkflowError::PermissionDenied)),
            "{execution:?}"
        );
    }
}
