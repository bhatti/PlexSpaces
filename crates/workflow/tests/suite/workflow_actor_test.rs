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

//! Workflow-Actor Integration Tests
//!
//! ## Purpose
//! Tests the integration between the workflow engine and the actor system.
//! Workflows can be executed as actor behaviors with full actor lifecycle support.
//!
//! ## Test Coverage
//! - Starting workflows via actor messages
//! - Querying workflow execution status
//! - Canceling running workflows
//! - Workflow execution with supervision
//! - Workflow state persistence in actor state

use super::paged::full_history;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_test_utils::wait::{run_in_virtual_time, wait_until, HANG_GUARD};
use plexspaces_workflow::*;
use serde_json::json;
use std::sync::Arc;

/// A runner over `storage` for node "node-1"; the actors start and cancel through it.
fn runner_over(storage: &Arc<dyn WorkflowStorage>) -> WorkflowRunner {
    WorkflowRunner::new(
        storage.clone(),
        "node-1",
        Arc::new(SystemClock),
        RunnerConfig::default(),
    )
    .unwrap()
}

/// Sends `message` (a `Start`) and waits until the detached run has ended: the runner holds no
/// live run any more. No sleep: the wait yields until the run's task is gone.
async fn start_and_finish(
    actor: &WorkflowActor,
    runner: &WorkflowRunner,
    message: WorkflowMessage,
) -> Result<WorkflowResponse, WorkflowError> {
    let response = actor.handle_message(message).await?;
    let finished = wait_until(HANG_GUARD, || async { runner.live_runs() == 0 }).await;
    assert!(finished, "the run did not end");
    Ok(response)
}

/// Test basic workflow execution as an actor behavior
#[tokio::test]
async fn test_workflow_actor_basic_execution() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition(
        "simple-workflow",
        "Simple Workflow",
        "1.0",
        vec![make_step(
            "step1",
            "Step 1",
            StepType::StepTypeTask,
            json!({"action": "succeed", "output": {"result": "done"}}),
            None,
            None,
            None,
        )?],
    );
    storage.save_definition(&ctx, &definition).await?;

    let runner = runner_over(&storage);
    let actor = WorkflowActor::new(ctx.clone(), "workflow-actor-1", runner.clone()).await?;

    let start_msg = WorkflowMessage::Start {
        definition_id: "simple-workflow".to_string(),
        definition_version: "1.0".to_string(),
        input: json!({}),
    };

    let response = start_and_finish(&actor, &runner, start_msg).await?;

    if let WorkflowResponse::Started { execution_id } = response {
        assert!(!execution_id.is_empty());

        let query_msg = WorkflowMessage::Query {
            execution_id: execution_id.clone(),
        };
        let status_response = actor.handle_message(query_msg).await?;

        if let WorkflowResponse::Status {
            status_code,
            output,
        } = status_response
        {
            assert_eq!(
                ExecutionStatus::try_from(status_code).unwrap(),
                ExecutionStatus::ExecutionStatusCompleted
            );
            assert!(output.is_some());
            let output_val = output.unwrap();
            assert_eq!(
                output_val.get("result").and_then(|v| v.as_str()),
                Some("done")
            );
        } else {
            panic!("Expected Status response");
        }
    } else {
        panic!("Expected Started response");
    }

    Ok(())
}

/// Test workflow actor with multi-step workflow
#[tokio::test]
async fn test_workflow_actor_multi_step() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition(
        "multi-step",
        "Multi Step",
        "1.0",
        vec![
            make_step(
                "generate",
                "Generate",
                StepType::StepTypeTask,
                json!({"action": "succeed", "output": {"data": "test-data"}}),
                None,
                None,
                None,
            )?,
            make_step(
                "process",
                "Process",
                StepType::StepTypeTask,
                json!({"action": "succeed", "output": {"processed": true}}),
                None,
                None,
                None,
            )?,
            make_step(
                "complete",
                "Complete",
                StepType::StepTypeTask,
                json!({"action": "succeed"}),
                None,
                None,
                None,
            )?,
        ],
    );
    storage.save_definition(&ctx, &definition).await?;

    let runner = runner_over(&storage);
    let actor = WorkflowActor::new(ctx.clone(), "workflow-actor-2", runner.clone()).await?;

    let start_msg = WorkflowMessage::Start {
        definition_id: "multi-step".to_string(),
        definition_version: "1.0".to_string(),
        input: json!({}),
    };

    let response = start_and_finish(&actor, &runner, start_msg).await?;

    if let WorkflowResponse::Started { execution_id } = response {
        let history = full_history(&*storage, &ctx, &execution_id).await?;
        assert_eq!(history.len(), 3);

        let step_ids: Vec<String> = history.iter().map(|s| s.step_id.clone()).collect();
        assert!(step_ids.contains(&"generate".to_string()));
        assert!(step_ids.contains(&"process".to_string()));
        assert!(step_ids.contains(&"complete".to_string()));
    } else {
        panic!("Expected Started response");
    }

    Ok(())
}

/// Saves `long-workflow:1.0` (a quick task, then a 10 second wait) in `ctx`.
async fn save_long_workflow(
    storage: &Arc<dyn WorkflowStorage>,
    ctx: &RequestContext,
) -> Result<(), Box<dyn std::error::Error>> {
    let definition = make_workflow_definition(
        "long-workflow",
        "Long Workflow",
        "1.0",
        vec![
            make_step(
                "step1",
                "Step 1",
                StepType::StepTypeTask,
                json!({"action": "succeed"}),
                None,
                None,
                None,
            )?,
            make_step(
                "wait",
                "Wait",
                StepType::StepTypeWait,
                json!({"duration_ms": 10000}),
                None,
                None,
                None,
            )?,
        ],
    );
    storage.save_definition(ctx, &definition).await?;
    Ok(())
}

/// Test workflow actor cancellation
#[tokio::test]
async fn test_workflow_actor_cancellation() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    save_long_workflow(&storage, &ctx).await?;

    let runner = runner_over(&storage);
    let actor = WorkflowActor::new(ctx.clone(), "workflow-actor-3", runner.clone()).await?;

    let start_msg = WorkflowMessage::Start {
        definition_id: "long-workflow".to_string(),
        definition_version: "1.0".to_string(),
        input: json!({}),
    };

    // The detached run goes through the workflow, including its 10 second wait, on the
    // paused clock
    let response = run_in_virtual_time(start_and_finish(&actor, &runner, start_msg)).await?;
    let WorkflowResponse::Started { execution_id: finished } = response else {
        panic!("Expected Started response");
    };

    // A finished execution cannot be cancelled: its final status is never written again
    let refused = actor
        .handle_message(WorkflowMessage::Cancel { execution_id: finished.clone() })
        .await;
    assert!(matches!(refused, Err(WorkflowError::ConcurrentUpdate(_))), "{refused:?}");
    let kept = storage.get_execution(&ctx, &finished).await?;
    assert_eq!(kept.execution_status(), ExecutionStatus::ExecutionStatusCompleted);

    // A live run is stopped and cancelled: the cancel waits for the task, so no step can be
    // written after it returns
    let WorkflowResponse::Started { execution_id: live } = actor
        .handle_message(WorkflowMessage::Start {
            definition_id: "long-workflow".to_string(),
            definition_version: "1.0".to_string(),
            input: json!({}),
        })
        .await?
    else {
        panic!("Expected Started response");
    };
    assert_eq!(runner.live_runs(), 1);
    let cancel_response = actor
        .handle_message(WorkflowMessage::Cancel { execution_id: live.clone() })
        .await?;
    assert!(matches!(cancel_response, WorkflowResponse::Cancelled), "{cancel_response:?}");
    assert_eq!(runner.live_runs(), 0);
    let cancelled = storage.get_execution(&ctx, &live).await?;
    assert_eq!(cancelled.execution_status(), ExecutionStatus::ExecutionStatusCancelled);

    // So is an execution that no run exists for (it was created elsewhere)
    let waiting = storage
        .create_execution(&ctx, "long-workflow", "1.0", json!({}), std::collections::HashMap::new())
        .await?;
    let cancel_response = actor
        .handle_message(WorkflowMessage::Cancel { execution_id: waiting.clone() })
        .await?;
    assert!(matches!(cancel_response, WorkflowResponse::Cancelled), "{cancel_response:?}");
    let cancelled = storage.get_execution(&ctx, &waiting).await?;
    assert_eq!(cancelled.execution_status(), ExecutionStatus::ExecutionStatusCancelled);

    Ok(())
}

/// Test workflow actor with Signal step
#[tokio::test]
async fn test_workflow_actor_with_signal() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let definition = make_workflow_definition(
        "signal-workflow",
        "Signal Workflow",
        "1.0",
        vec![
            make_step(
                "start",
                "Start",
                StepType::StepTypeTask,
                json!({"action": "succeed"}),
                None,
                None,
                None,
            )?,
            make_step(
                "wait-approval",
                "Wait for Approval",
                StepType::StepTypeSignal,
                json!({"signal_name": "approval", "timeout_ms": 5000}),
                None,
                None,
                None,
            )?,
            make_step(
                "complete",
                "Complete",
                StepType::StepTypeTask,
                json!({"action": "succeed"}),
                None,
                None,
                None,
            )?,
        ],
    );
    storage.save_definition(&ctx, &definition).await?;

    let runner = runner_over(&storage);
    let actor = WorkflowActor::new(ctx.clone(), "workflow-actor-4", runner.clone()).await?;

    // An interrupted execution whose owner died: RUNNING with its ownership released, so it is
    // stale and the runner can claim it. (A `Start` would run it detached to the end of the
    // signal step's 5 s timeout and FAIL it, and a failed execution is not resumed. A fresh
    // execution nobody owns is not stale: `Resume` is a recovery, `Start` begins executions.)
    let execution_id = storage
        .create_execution_with_node(
            &ctx,
            "signal-workflow",
            "1.0",
            json!({}),
            std::collections::HashMap::new(),
            Some("dead-node"),
        )
        .await?;
    storage
        .update_execution_status(&ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
        .await?;
    storage.release_ownership(&ctx, "dead-node").await?;

    let signal_msg = WorkflowMessage::Signal {
        execution_id: execution_id.clone(),
        signal_name: "approval".to_string(),
        payload: json!({"approved": true}),
    };
    let signal_response = actor.handle_message(signal_msg).await?;
    assert!(matches!(signal_response, WorkflowResponse::SignalSent), "{signal_response:?}");

    // The resume runs the steps; the signal step finds its signal waiting
    let resume_msg = WorkflowMessage::Resume {
        execution_id: execution_id.clone(),
    };
    actor.handle_message(resume_msg).await?;
    // The resume is a detached run of the runner (claimed, heartbeating); wait for it to end
    runner.wait_until_idle().await;

    let execution = storage.get_execution(&ctx, &execution_id).await?;
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );

    Ok(())
}

/// Test workflow actor with failure and retry
#[tokio::test]
async fn test_workflow_actor_failure_retry() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let retry_config = RetryPolicy {
        max_attempts: 3,
        backoff_multiplier: 2.0,
        initial_delay: Some(prost_types::Duration { seconds: 0, nanos: 10_000_000 }),
        max_delay: Some(prost_types::Duration { seconds: 0, nanos: 100_000_000 }),
        retryable_errors: vec![],
        ..Default::default()
    };

    let definition = make_workflow_definition(
        "flaky-workflow",
        "Flaky Workflow",
        "1.0",
        vec![make_step(
            "flaky-step",
            "Flaky Step",
            StepType::StepTypeTask,
            json!({"action": "flaky", "fail_count": 2}),
            None,
            None,
            Some(retry_config),
        )?],
    );
    storage.save_definition(&ctx, &definition).await?;

    let runner = runner_over(&storage);
    let actor = WorkflowActor::new(ctx.clone(), "workflow-actor-5", runner.clone()).await?;

    let start_msg = WorkflowMessage::Start {
        definition_id: "flaky-workflow".to_string(),
        definition_version: "1.0".to_string(),
        input: json!({}),
    };

    // The retries wait out their backoff on the paused clock
    let response = run_in_virtual_time(start_and_finish(&actor, &runner, start_msg)).await?;

    if let WorkflowResponse::Started { execution_id } = response {
        let execution = storage.get_execution(&ctx, &execution_id).await?;
        assert_eq!(
            execution.execution_status(),
            ExecutionStatus::ExecutionStatusCompleted
        );

        let history = full_history(&*storage, &ctx, &execution_id).await?;
        assert_eq!(history.len(), 3); // 3 attempts (2 failures + 1 success)
    } else {
        panic!("Expected Started response");
    }

    Ok(())
}
