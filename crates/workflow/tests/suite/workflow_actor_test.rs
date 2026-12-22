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

//! Workflow control actor integration tests
//!
//! ## Purpose
//! Tests the control actor over whole workflows: the request and reply JSON a caller sees.
//!
//! ## Test Coverage
//! - Starting workflows and querying their status and output
//! - Canceling running workflows
//! - Signals and resume
//! - Retries of a failing step

use super::paged::full_history;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_test_utils::wait::{run_in_virtual_time, wait_until, HANG_GUARD};
use plexspaces_workflow::control_json::reply_to_json;
use plexspaces_workflow::simulated::SimulatedStepDispatcher;
use plexspaces_workflow::*;
use serde_json::{json, Value};
use std::sync::Arc;

/// A runner over `storage` for node "node-1"; the actors start and cancel through it.
fn runner_over(storage: &Arc<dyn WorkflowStorage>) -> WorkflowRunner {
    WorkflowRunner::new(
        storage.clone(),
        Arc::new(SimulatedStepDispatcher),
        "node-1",
        Arc::new(SystemClock),
        RunnerConfig::default(),
    )
    .unwrap()
}

/// Sends `request` as the payload of a call and returns the JSON of the reply.
async fn send(actor: &WorkflowControlActor, request: Value) -> Value {
    let payload = serde_json::to_vec(&request).unwrap();
    reply_to_json(&actor.handle_payload(&payload).await)
}

fn start_request(definition_id: &str) -> Value {
    json!({"start": {"definitionId": definition_id, "definitionVersion": "1.0", "input": {}}})
}

/// Starts `definition_id` and waits until the detached run has ended: the runner holds no live
/// run any more. No sleep: the wait yields until the run's task is gone. Returns the id.
async fn start_and_finish(
    actor: &WorkflowControlActor,
    runner: &WorkflowRunner,
    definition_id: &str,
) -> String {
    let reply = send(actor, start_request(definition_id)).await;
    let id = reply["started"]["executionId"]
        .as_str()
        .expect("a started reply")
        .to_string();
    let finished = wait_until(HANG_GUARD, || async { runner.live_runs() == 0 }).await;
    assert!(finished, "the run did not end");
    id
}

/// Test basic workflow execution through the control actor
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
    let actor = WorkflowControlActor::new(ctx.clone(), runner.clone());

    let id = start_and_finish(&actor, &runner, "simple-workflow").await;
    let status = send(&actor, json!({"query": {"executionId": id}})).await;

    assert_eq!(status["status"]["status"], "EXECUTION_STATUS_COMPLETED");
    assert_eq!(status["status"]["output"]["result"], "done");
    Ok(())
}

/// Test the control actor with a multi-step workflow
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
    let actor = WorkflowControlActor::new(ctx.clone(), runner.clone());

    let id = start_and_finish(&actor, &runner, "multi-step").await;

    let history = full_history(&*storage, &ctx, &id).await?;
    assert_eq!(history.len(), 3);
    let step_ids: Vec<String> = history.iter().map(|s| s.step_id.clone()).collect();
    assert!(step_ids.contains(&"generate".to_string()));
    assert!(step_ids.contains(&"process".to_string()));
    assert!(step_ids.contains(&"complete".to_string()));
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

/// Test control actor cancellation
#[tokio::test]
async fn test_workflow_actor_cancellation() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    save_long_workflow(&storage, &ctx).await?;

    let runner = runner_over(&storage);
    let actor = WorkflowControlActor::new(ctx.clone(), runner.clone());

    // The detached run goes through the workflow, including its 10 second wait, on the
    // paused clock
    let finished = run_in_virtual_time(start_and_finish(&actor, &runner, "long-workflow")).await;

    // A finished execution cannot be cancelled: its final status is never written again
    let refused = send(&actor, json!({"cancel": {"executionId": finished}})).await;
    assert_eq!(
        refused["failure"]["code"], "WORKFLOW_ERROR_CONCURRENT_UPDATE",
        "{refused}"
    );
    let kept = storage.get_execution(&ctx, &finished).await?;
    assert_eq!(
        kept.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );

    // A live run is stopped and cancelled: the cancel waits for the task, so no step can be
    // written after it returns
    let started = send(&actor, start_request("long-workflow")).await;
    let live = started["started"]["executionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(runner.live_runs(), 1);
    let cancelled = send(&actor, json!({"cancel": {"executionId": live}})).await;
    assert_eq!(cancelled, json!({"cancelled": {}}));
    assert_eq!(runner.live_runs(), 0);
    let stored = storage.get_execution(&ctx, &live).await?;
    assert_eq!(
        stored.execution_status(),
        ExecutionStatus::ExecutionStatusCancelled
    );

    // So is an execution that no run exists for (it was created elsewhere)
    let waiting = storage
        .create_execution(
            &ctx,
            "long-workflow",
            "1.0",
            json!({}),
            std::collections::HashMap::new(),
        )
        .await?;
    let cancelled = send(&actor, json!({"cancel": {"executionId": waiting}})).await;
    assert_eq!(cancelled, json!({"cancelled": {}}));
    let stored = storage.get_execution(&ctx, &waiting).await?;
    assert_eq!(
        stored.execution_status(),
        ExecutionStatus::ExecutionStatusCancelled
    );

    Ok(())
}

/// Test the control actor with a Signal step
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
    let actor = WorkflowControlActor::new(ctx.clone(), runner.clone());

    // An interrupted execution whose owner died: RUNNING with its ownership released, so it is
    // stale and the runner can claim it. (A `start` would run it detached to the end of the
    // signal step's 5 s timeout and FAIL it, and a failed execution is not resumed. A fresh
    // execution nobody owns is not stale: `resume` is a recovery, `start` begins executions.)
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

    let signalled = send(
        &actor,
        json!({"signal": {
            "executionId": execution_id, "signalName": "approval", "payload": {"approved": true}
        }}),
    )
    .await;
    assert_eq!(signalled, json!({"signalSent": {}}));

    // The resume runs the steps; the signal step finds its signal waiting
    let resumed = send(&actor, json!({"resume": {"executionId": execution_id}})).await;
    assert_eq!(resumed, json!({"resumed": {}}));
    // The resume is a detached run of the runner (claimed, heartbeating); wait for it to end
    runner.wait_until_idle().await;

    let execution = storage.get_execution(&ctx, &execution_id).await?;
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );

    Ok(())
}

/// Test the control actor with failure and retry
#[tokio::test]
async fn test_workflow_actor_failure_retry() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let retry_config = RetryPolicy {
        max_attempts: 3,
        backoff_multiplier: 2.0,
        initial_delay: Some(prost_types::Duration {
            seconds: 0,
            nanos: 10_000_000,
        }),
        max_delay: Some(prost_types::Duration {
            seconds: 0,
            nanos: 100_000_000,
        }),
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
    let actor = WorkflowControlActor::new(ctx.clone(), runner.clone());

    // The retries wait out their backoff on the paused clock
    let id = run_in_virtual_time(start_and_finish(&actor, &runner, "flaky-workflow")).await;

    let execution = storage.get_execution(&ctx, &id).await?;
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    let history = full_history(&*storage, &ctx, &id).await?;
    assert_eq!(history.len(), 3); // 3 attempts (2 failures + 1 success)

    Ok(())
}
