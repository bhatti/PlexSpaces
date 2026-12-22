// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Integration tests for SqlWorkflowStorage
//!
//! Tests all SQL operations with SQLite to ensure:
//! - All queries work correctly
//! - Optimistic locking prevents race conditions
//! - A recovery claim never displaces a live owner
//! - Health monitoring (heartbeat) works

use super::paged::{all_executions, all_stale, full_history};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_workflow::*;
use serde_json::json;
use std::collections::HashMap;

#[tokio::test]
async fn test_create_and_get_execution() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(
            &ctx,
            "test-workflow",
            "1.0",
            json!({"input": "test"}),
            HashMap::new(),
        )
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();

    assert_eq!(execution.execution_id, execution_id);
    assert_eq!(execution.definition_id, "test-workflow");
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusPending
    );
}

#[tokio::test]
async fn test_create_execution_with_node() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution_with_node(
            &ctx,
            "test-workflow",
            "1.0",
            json!({"input": "test"}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();

    assert_eq!(execution.node_id, "node-1");
}

#[tokio::test]
async fn test_update_execution_status() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    storage
        .update_execution_status(&ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusRunning
    );
}

#[tokio::test]
async fn test_optimistic_locking_version_check() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    // Update with correct version (version=1) should succeed
    storage
        .update_execution_status_with_version(
            &ctx,
            &execution_id,
            ExecutionStatus::ExecutionStatusRunning,
            Some(1),
        )
        .await
        .unwrap();

    // Update with wrong version (still 1 but now version is 2) should fail
    let result = storage
        .update_execution_status_with_version(
            &ctx,
            &execution_id,
            ExecutionStatus::ExecutionStatusCompleted,
            Some(1),
        )
        .await;

    assert!(matches!(result, Err(WorkflowError::ConcurrentUpdate(_))));
}

#[tokio::test]
async fn test_create_execution_with_node_records_the_owner() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution_with_node(
            &ctx,
            "test-workflow",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(execution.node_id, "node-1");
    assert!(execution.last_heartbeat.is_some());
}

#[tokio::test]
async fn test_update_heartbeat() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution_with_node(
            &ctx,
            "test-workflow",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    // Update heartbeat — should succeed without error
    storage
        .update_heartbeat(&ctx, &execution_id, "node-1")
        .await
        .unwrap();

    // Verify execution still exists and is owned by node-1
    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(execution.node_id, "node-1");
}

#[tokio::test]
async fn test_list_executions_by_status() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let def1 = make_workflow_definition("workflow-1", "Workflow 1", "1.0", vec![]);
    storage.save_definition(&ctx, &def1).await.unwrap();

    let def2 = make_workflow_definition("workflow-2", "Workflow 2", "1.0", vec![]);
    storage.save_definition(&ctx, &def2).await.unwrap();

    let exec1 = storage
        .create_execution_with_node(
            &ctx,
            "workflow-1",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    let exec2 = storage
        .create_execution_with_node(
            &ctx,
            "workflow-2",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    storage
        .update_execution_status(&ctx, &exec1, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();

    let running = all_executions(
        &storage,
        &ctx,
        vec![ExecutionStatus::ExecutionStatusRunning],
        None,
    )
    .await
    .unwrap();

    assert_eq!(running.len(), 1);
    assert_eq!(running[0].execution_id, exec1);

    let pending = all_executions(
        &storage,
        &ctx,
        vec![ExecutionStatus::ExecutionStatusPending],
        None,
    )
    .await
    .unwrap();

    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].execution_id, exec2);
}

#[tokio::test]
async fn test_list_executions_by_node() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let def1 = make_workflow_definition("workflow-1", "Workflow 1", "1.0", vec![]);
    storage.save_definition(&ctx, &def1).await.unwrap();

    let def2 = make_workflow_definition("workflow-2", "Workflow 2", "1.0", vec![]);
    storage.save_definition(&ctx, &def2).await.unwrap();

    let exec1 = storage
        .create_execution_with_node(
            &ctx,
            "workflow-1",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    let _exec2 = storage
        .create_execution_with_node(
            &ctx,
            "workflow-2",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-2"),
        )
        .await
        .unwrap();

    let node1_execs = all_executions(
        &storage,
        &ctx,
        vec![ExecutionStatus::ExecutionStatusPending],
        Some("node-1"),
    )
    .await
    .unwrap();

    assert_eq!(node1_execs.len(), 1);
    assert_eq!(node1_execs[0].execution_id, exec1);
}

#[tokio::test]
async fn test_list_stale_executions() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("workflow-1", "Workflow 1", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let exec1 = storage
        .create_execution_with_node(
            &ctx,
            "workflow-1",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    storage
        .update_execution_status(&ctx, &exec1, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();

    // Should not be stale immediately
    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    let stale = all_stale(
        &storage,
        &recovery,
        None,
        300,
        vec![ExecutionStatus::ExecutionStatusRunning],
    )
    .await
    .unwrap();

    assert_eq!(stale.len(), 0);
}

#[tokio::test]
async fn test_save_and_get_definition() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);

    storage.save_definition(&ctx, &definition).await.unwrap();

    let retrieved = storage
        .get_definition(&ctx, "test-workflow", "1.0")
        .await
        .unwrap();

    assert_eq!(retrieved.id, "test-workflow");
    assert_eq!(retrieved.name, "Test Workflow");
}

#[tokio::test]
async fn test_send_and_check_signal() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    storage
        .send_signal(&ctx, &execution_id, "approval", json!({"approved": true}))
        .await
        .unwrap();

    let signal = storage
        .check_signal(&ctx, &execution_id, "approval")
        .await
        .unwrap();

    assert!(signal.is_some());
    assert_eq!(signal.unwrap()["approved"], true);

    // Signal should be consumed (removed)
    let signal2 = storage
        .check_signal(&ctx, &execution_id, "approval")
        .await
        .unwrap();

    assert!(signal2.is_none());
}

#[tokio::test]
async fn test_step_execution_lifecycle() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    let step_exec_id = storage
        .create_step_execution(&ctx, &execution_id, "step-1", json!({"input": "test"}))
        .await
        .unwrap();

    storage
        .complete_step_execution(
            &ctx,
            &step_exec_id,
            StepStatus::StepStatusCompleted,
            Some(json!({"output": "result"})),
            None,
        )
        .await
        .unwrap();

    let step_exec = storage
        .get_step_execution(&ctx, &step_exec_id)
        .await
        .unwrap();

    assert_eq!(step_exec.step_status(), StepStatus::StepStatusCompleted);
    assert_eq!(step_exec.attempt, 1);
}

#[tokio::test]
async fn test_step_execution_with_retry() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    let step_exec_id1 = storage
        .create_step_execution_with_attempt(&ctx, &execution_id, "step-1", json!({}), 1)
        .await
        .unwrap();

    storage
        .complete_step_execution(
            &ctx,
            &step_exec_id1,
            StepStatus::StepStatusFailed,
            None,
            Some("Error".to_string()),
        )
        .await
        .unwrap();

    let step_exec_id2 = storage
        .create_step_execution_with_attempt(&ctx, &execution_id, "step-1", json!({}), 2)
        .await
        .unwrap();

    storage
        .complete_step_execution(
            &ctx,
            &step_exec_id2,
            StepStatus::StepStatusCompleted,
            Some(json!({"result": "success"})),
            None,
        )
        .await
        .unwrap();

    let history = full_history(&storage, &ctx, &execution_id).await.unwrap();

    assert_eq!(history.len(), 2);
    assert_eq!(history[0].attempt, 1);
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert_eq!(history[1].attempt, 2);
    assert_eq!(history[1].step_status(), StepStatus::StepStatusCompleted);
}

#[tokio::test]
async fn test_update_execution_output() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    storage
        .update_execution_output(&ctx, &execution_id, json!({"result": "success"}))
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    let output = execution
        .output_value()
        .expect("Execution should have output");
    assert_eq!(output["result"], "success");
}

async fn running_execution(storage: &SqlWorkflowStorage, ctx: &RequestContext) -> String {
    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(ctx, &definition).await.unwrap();
    let id = storage
        .create_execution(ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    storage
        .update_execution_status(ctx, &id, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn test_complete_execution_writes_output_and_status_together() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let id = running_execution(&storage, &ctx).await;
    let before = storage.get_execution(&ctx, &id).await.unwrap();

    storage
        .complete_execution(&ctx, &id, json!({"result": "ok"}))
        .await
        .unwrap();

    let after = storage.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        after.status,
        ExecutionStatus::ExecutionStatusCompleted as i32
    );
    assert_eq!(after.output_value().unwrap()["result"], "ok");
    assert!(before.output.is_none());
}

#[tokio::test]
async fn test_complete_execution_never_overwrites_a_final_execution() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let id = running_execution(&storage, &ctx).await;
    storage
        .update_execution_status(&ctx, &id, ExecutionStatus::ExecutionStatusCancelled)
        .await
        .unwrap();

    // A zombie executor that finishes late
    let late = storage
        .complete_execution(&ctx, &id, json!({"late": true}))
        .await;

    assert!(
        matches!(late, Err(WorkflowError::ConcurrentUpdate(_))),
        "{late:?}"
    );
    let after = storage.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        after.status,
        ExecutionStatus::ExecutionStatusCancelled as i32
    );
    assert!(after.output.is_none());
}

#[tokio::test]
async fn test_complete_execution_of_an_unknown_execution_is_not_found() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let result = storage.complete_execution(&ctx, "missing", json!({})).await;

    assert!(
        matches!(result, Err(WorkflowError::NotFound(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_complete_execution_refuses_another_tenant() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = RequestContext::new_without_auth("tenant-a".into(), "ns1".into());
    let foreign = RequestContext::new_without_auth("tenant-b".into(), "ns1".into());
    let id = running_execution(&storage, &owner).await;

    let result = storage
        .complete_execution(&foreign, &id, json!({"leak": true}))
        .await;

    assert!(
        matches!(result, Err(WorkflowError::NotFound(_))),
        "{result:?}"
    );
    let after = storage.get_execution(&owner, &id).await.unwrap();
    assert_eq!(after.status, ExecutionStatus::ExecutionStatusRunning as i32);
    assert!(after.output.is_none());
}

#[tokio::test]
async fn test_concurrent_update_detection() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    // Node A updates with version 1 (should succeed)
    storage
        .update_execution_status_with_version(
            &ctx,
            &execution_id,
            ExecutionStatus::ExecutionStatusRunning,
            Some(1),
        )
        .await
        .unwrap();

    // Node A tries to update again with stale version (should fail)
    let result = storage
        .update_execution_status_with_version(
            &ctx,
            &execution_id,
            ExecutionStatus::ExecutionStatusCompleted,
            Some(1),
        )
        .await;

    assert!(matches!(result, Err(WorkflowError::ConcurrentUpdate(_))));
}

#[tokio::test]
async fn test_update_execution_output_with_version() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    // Update output with correct version (should succeed)
    storage
        .update_execution_output_with_version(
            &ctx,
            &execution_id,
            json!({"result": "success"}),
            Some(1),
        )
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    let output = execution
        .output_value()
        .expect("Execution should have output");
    assert_eq!(output["result"], "success");

    // Update with wrong version (should fail)
    let result = storage
        .update_execution_output_with_version(
            &ctx,
            &execution_id,
            json!({"result": "fail"}),
            Some(1),
        )
        .await;

    assert!(matches!(result, Err(WorkflowError::ConcurrentUpdate(_))));
}

#[tokio::test]
async fn test_recovery_scenario_live_owner_keeps_its_execution() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution_with_node(
            &ctx,
            "test-workflow",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    storage
        .update_execution_status(&ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();

    // Find RUNNING executions on node-1
    let running = all_executions(
        &storage,
        &ctx,
        vec![ExecutionStatus::ExecutionStatusRunning],
        Some("node-1"),
    )
    .await
    .unwrap();

    assert_eq!(running.len(), 1);
    assert_eq!(running[0].execution_id, execution_id);

    // Node-1 heartbeats, so node-2 must not take the execution over
    let result = storage
        .claim_stale_execution(
            &ctx,
            &execution_id,
            "node-2",
            300,
            ClaimDecision::Resume {
                expected_attempts: 0,
                retry_delay_secs: 60,
            },
        )
        .await;
    assert!(
        matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
        "{result:?}"
    );

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(execution.node_id, "node-1");
}

#[tokio::test]
async fn test_recovery_scenario_concurrent_status_updates() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution_with_node(
            &ctx,
            "test-workflow",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    // Two writers read version 1; the first write wins
    storage
        .update_execution_status_with_version(
            &ctx,
            &execution_id,
            ExecutionStatus::ExecutionStatusRunning,
            Some(1),
        )
        .await
        .unwrap();

    // The second writer still holds version 1 and loses
    let result = storage
        .update_execution_status_with_version(
            &ctx,
            &execution_id,
            ExecutionStatus::ExecutionStatusFailed,
            Some(1),
        )
        .await;

    assert!(matches!(result, Err(WorkflowError::ConcurrentUpdate(_))));
    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusRunning
    );
}

#[tokio::test]
async fn test_heartbeat_updates_health_monitoring() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution_with_node(
            &ctx,
            "test-workflow",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    storage
        .update_execution_status(&ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();

    for _ in 0..3 {
        storage
            .update_heartbeat(&ctx, &execution_id, "node-1")
            .await
            .unwrap();
    }

    // Verify execution is still running
    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusRunning
    );
}

#[tokio::test]
async fn test_get_nonexistent_execution() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let result = storage.get_execution(&ctx, "nonexistent-id").await;
    assert!(matches!(result, Err(WorkflowError::NotFound(_))));
}

#[tokio::test]
async fn test_get_nonexistent_definition() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let result = storage.get_definition(&ctx, "nonexistent", "1.0").await;
    assert!(matches!(result, Err(WorkflowError::NotFound(_))));
}

#[tokio::test]
async fn test_get_nonexistent_step_execution() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let result = storage.get_step_execution(&ctx, "nonexistent-id").await;
    assert!(matches!(result, Err(WorkflowError::NotFound(_))));
}

#[tokio::test]
async fn test_multiple_signals_same_name() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    storage
        .send_signal(&ctx, &execution_id, "approval", json!({"id": 1}))
        .await
        .unwrap();
    storage
        .send_signal(&ctx, &execution_id, "approval", json!({"id": 2}))
        .await
        .unwrap();
    storage
        .send_signal(&ctx, &execution_id, "approval", json!({"id": 3}))
        .await
        .unwrap();

    let signal1 = storage
        .check_signal(&ctx, &execution_id, "approval")
        .await
        .unwrap();
    assert_eq!(signal1.unwrap()["id"], 1);

    let signal2 = storage
        .check_signal(&ctx, &execution_id, "approval")
        .await
        .unwrap();
    assert_eq!(signal2.unwrap()["id"], 2);

    let signal3 = storage
        .check_signal(&ctx, &execution_id, "approval")
        .await
        .unwrap();
    assert_eq!(signal3.unwrap()["id"], 3);

    let signal4 = storage
        .check_signal(&ctx, &execution_id, "approval")
        .await
        .unwrap();
    assert!(signal4.is_none());
}

#[tokio::test]
async fn test_list_executions_empty() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let running = all_executions(
        &storage,
        &ctx,
        vec![ExecutionStatus::ExecutionStatusRunning],
        None,
    )
    .await
    .unwrap();

    assert_eq!(running.len(), 0);
}

#[tokio::test]
async fn test_list_stale_executions_empty() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();

    let stale = all_stale(
        &storage,
        &recovery,
        None,
        300,
        vec![ExecutionStatus::ExecutionStatusRunning],
    )
    .await
    .unwrap();

    assert_eq!(stale.len(), 0);
}

#[tokio::test]
async fn test_step_execution_history_empty() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition("test-workflow", "Test Workflow", "1.0", vec![]);
    storage.save_definition(&ctx, &definition).await.unwrap();

    let execution_id = storage
        .create_execution(&ctx, "test-workflow", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    let history = full_history(&storage, &ctx, &execution_id).await.unwrap();

    assert_eq!(history.len(), 0);
}
