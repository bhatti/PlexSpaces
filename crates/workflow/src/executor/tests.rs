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

//! Unit tests of the executor.

use super::*;
use crate::dispatch::StepDispatchError;
use crate::simulated::SimulatedStepDispatcher;
use crate::storage::definition_codec::{make_workflow_definition, MAX_STEP_WIDTH};
use crate::storage::SqlWorkflowStorage;
use crate::types::WorkflowExecutionExt;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_test_utils::wait::{run_in_virtual_time, wait_until, HANG_GUARD};
use rand::rngs::StdRng;
use rand::SeedableRng;
use serde_json::json;

/// A fresh in-memory SQL storage behind the trait object the executor takes.
pub(super) async fn in_memory_storage() -> Arc<dyn WorkflowStorage> {
    Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap())
}

/// An executor over `storage` whose task steps run in the simulator.
fn executor(storage: &Arc<dyn WorkflowStorage>) -> WorkflowExecutor {
    WorkflowExecutor::new(storage.clone(), Arc::new(SimulatedStepDispatcher))
}

/// Every step execution of `execution_id`, oldest first, read three rows per page so that
/// even a short history crosses page boundaries.
pub(super) async fn full_history(
    storage: &Arc<dyn WorkflowStorage>,
    ctx: &RequestContext,
    execution_id: &str,
) -> Result<Vec<StepExecution>, WorkflowError> {
    let mut history = Vec::new();
    let mut request = crate::storage::CursorPageRequest::first(3);
    loop {
        let page = storage
            .get_step_execution_history(ctx, execution_id, request)
            .await?;
        history.extend(page.items);
        match crate::storage::CursorPageRequest::following(3, page.next) {
            Some(next) => request = next,
            None => return Ok(history),
        }
    }
}

#[tokio::test]
async fn test_executor_minimal() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let def = make_workflow_definition(
        "test",
        "Test",
        "1.0",
        vec![make_step(
            "step1",
            "Step 1",
            StepType::StepTypeTask,
            json!({}),
            None,
            None,
            None,
        )
        .unwrap()],
    );

    storage.save_definition(&ctx, &def).await.unwrap();

    let execution_id = executor(&storage)
        .start_execution(&ctx, "test", "1.0", json!({"test": "input"}))
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
}

#[tokio::test]
async fn test_workflow_not_found() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let result = executor(&storage)
        .start_execution(&ctx, "non-existent", "1.0", json!({}))
        .await;

    match result {
        Err(WorkflowError::NotFound(message)) => {
            assert!(message.contains("not found"), "{message}")
        }
        other => panic!("expected NotFound, got {other:?}"),
    }
}

#[tokio::test]
async fn test_parallel_step_missing_branches() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let def = make_workflow_definition(
        "parallel-invalid",
        "Parallel Invalid",
        "1.0",
        vec![make_step(
            "parallel-step",
            "Parallel Step",
            StepType::StepTypeParallel,
            json!({}),
            None,
            None,
            None,
        )
        .unwrap()],
    );
    storage.save_definition(&ctx, &def).await.unwrap();

    let execution_id = executor(&storage)
        .start_execution(&ctx, "parallel-invalid", "1.0", json!({}))
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
}

#[tokio::test]
async fn test_map_step_missing_items() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let def = make_workflow_definition(
        "map-invalid",
        "Map Invalid",
        "1.0",
        vec![make_step(
            "map-step",
            "Map Step",
            StepType::StepTypeMap,
            json!({}),
            None,
            None,
            None,
        )
        .unwrap()],
    );
    storage.save_definition(&ctx, &def).await.unwrap();

    let execution_id = executor(&storage)
        .start_execution(&ctx, "map-invalid", "1.0", json!({}))
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
}

#[tokio::test]
async fn test_map_step_missing_iterator() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let def = make_workflow_definition(
        "map-no-iterator",
        "Map No Iterator",
        "1.0",
        vec![make_step(
            "map-step",
            "Map Step",
            StepType::StepTypeMap,
            json!({"items": [1, 2, 3]}),
            None,
            None,
            None,
        )
        .unwrap()],
    );
    storage.save_definition(&ctx, &def).await.unwrap();

    let execution_id = executor(&storage)
        .start_execution(&ctx, "map-no-iterator", "1.0", json!({}))
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
}

/// What a scripted dispatcher saw of one attempt.
#[derive(Debug, PartialEq)]
struct SeenCall {
    tenant: String,
    execution_id_is_set: bool,
    step_id: String,
    attempt: u32,
}

/// A dispatcher that answers the attempts from a script, in order, and records them.
struct ScriptedDispatcher {
    script: std::sync::Mutex<std::collections::VecDeque<Result<Value, StepDispatchError>>>,
    seen: std::sync::Mutex<Vec<SeenCall>>,
}

impl ScriptedDispatcher {
    fn new(script: Vec<Result<Value, StepDispatchError>>) -> Arc<Self> {
        Arc::new(Self {
            script: std::sync::Mutex::new(script.into()),
            seen: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn attempts(&self) -> Vec<u32> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.attempt)
            .collect()
    }
}

#[async_trait::async_trait]
impl StepDispatcher for ScriptedDispatcher {
    async fn dispatch(
        &self,
        ctx: &RequestContext,
        call: StepCall<'_>,
    ) -> Result<Value, StepDispatchError> {
        self.seen.lock().unwrap().push(SeenCall {
            tenant: ctx.tenant_id().to_string(),
            execution_id_is_set: !call.execution_id.is_empty(),
            step_id: call.step.id.clone(),
            attempt: call.attempt,
        });
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .expect("the script covers every attempt")
    }
}

/// Runs a one-step task workflow with three attempts through `dispatcher`; returns the
/// execution, its step history and the run's result.
async fn run_scripted(
    dispatcher: Arc<ScriptedDispatcher>,
) -> (WorkflowExecution, Vec<StepExecution>) {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let policy = RetryPolicy {
        max_attempts: 3,
        backoff_multiplier: 2.0,
        initial_delay: Some(prost_types::Duration {
            seconds: 0,
            nanos: 10_000_000,
        }),
        max_delay: Some(prost_types::Duration {
            seconds: 1,
            nanos: 0,
        }),
        ..Default::default()
    };
    let step = make_step(
        "the-step",
        "The Step",
        StepType::StepTypeTask,
        json!({"actor": "a", "method": "m"}),
        None,
        None,
        Some(policy),
    )
    .unwrap();
    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![step]);
    storage.save_definition(&ctx, &def).await.unwrap();
    let executor = WorkflowExecutor::new(storage.clone(), dispatcher);
    let execution_id =
        run_in_virtual_time(executor.start_execution(&ctx, "wf", "1.0", json!({"n": 1})))
            .await
            .unwrap();
    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
    (execution, history)
}

#[tokio::test]
async fn test_an_invalid_step_is_not_retried() {
    let dispatcher = ScriptedDispatcher::new(vec![Err(StepDispatchError::InvalidStep(
        "no actor".to_string(),
    ))]);

    let (execution, history) = run_scripted(dispatcher.clone()).await;

    assert_eq!(dispatcher.attempts(), vec![1]);
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert_eq!(history[0].error, "no actor");
}

#[tokio::test]
async fn test_an_unreachable_target_is_retried_per_the_policy() {
    let dispatcher = ScriptedDispatcher::new(vec![
        Err(StepDispatchError::TargetUnavailable("down".to_string())),
        Err(StepDispatchError::TargetUnavailable("down".to_string())),
        Ok(json!({"done": true})),
    ]);

    let (execution, history) = run_scripted(dispatcher.clone()).await;

    assert_eq!(dispatcher.attempts(), vec![1, 2, 3]);
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    assert_eq!(execution.output_value(), Some(json!({"done": true})));
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].error, "down");
    assert_eq!(history[2].step_status(), StepStatus::StepStatusCompleted);
    let seen = dispatcher.seen.lock().unwrap();
    assert_eq!(
        seen[0],
        SeenCall {
            tenant: "test-tenant".to_string(),
            execution_id_is_set: true,
            step_id: "the-step".to_string(),
            attempt: 1,
        }
    );
}

#[tokio::test]
async fn test_a_failed_step_is_retried_until_the_attempts_are_used_up() {
    let failed = || Err(StepDispatchError::StepFailed("card declined".to_string()));
    let dispatcher = ScriptedDispatcher::new(vec![failed(), failed(), failed()]);

    let (execution, history) = run_scripted(dispatcher.clone()).await;

    assert_eq!(dispatcher.attempts(), vec![1, 2, 3]);
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(history.len(), 3);
    assert!(history.iter().all(|row| row.error == "card declined"));
}

#[tokio::test]
async fn test_task_retries_wait_for_the_policy_backoff() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let policy = RetryPolicy {
        max_attempts: 3,
        backoff_multiplier: 2.0,
        initial_delay: Some(prost_types::Duration {
            seconds: 0,
            nanos: 100_000_000,
        }),
        max_delay: Some(prost_types::Duration {
            seconds: 10,
            nanos: 0,
        }),
        jitter_ratio: 0.5,
        ..Default::default()
    };
    let step = make_step(
        "flaky",
        "Flaky",
        StepType::StepTypeTask,
        json!({"action": "flaky", "fail_count": 2}),
        None,
        None,
        Some(policy),
    )
    .unwrap();
    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![step]);
    storage.save_definition(&ctx, &def).await.unwrap();
    let started = Instant::now();

    let execution_id =
        run_in_virtual_time(executor(&storage).start_execution(&ctx, "wf", "1.0", json!({})))
            .await
            .unwrap();

    // Delays of at least half the schedule 100 ms, 200 ms (the jittered part is random)
    assert!(started.elapsed() >= Duration::from_millis(150));
    let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[2].step_status(), StepStatus::StepStatusCompleted);
}

#[tokio::test]
async fn test_step_with_invalid_next_reference() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let def = make_workflow_definition(
        "invalid-next",
        "Invalid Next",
        "1.0",
        vec![make_step(
            "step1",
            "Step 1",
            StepType::StepTypeTask,
            json!({"action": "succeed"}),
            Some("non-existent-step".to_string()),
            None,
            None,
        )
        .unwrap()],
    );
    storage.save_definition(&ctx, &def).await.unwrap();

    let execution_id = executor(&storage)
        .start_execution(&ctx, "invalid-next", "1.0", json!({}))
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
}

#[tokio::test]
async fn test_parallel_branch_missing_id() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());

    let def = make_workflow_definition(
        "parallel-no-id",
        "Parallel No ID",
        "1.0",
        vec![make_step(
            "parallel-step",
            "Parallel Step",
            StepType::StepTypeParallel,
            json!({"branches": [{"action": "succeed"}]}),
            None,
            None,
            None,
        )
        .unwrap()],
    );
    storage.save_definition(&ctx, &def).await.unwrap();

    let execution_id = executor(&storage)
        .start_execution(&ctx, "parallel-no-id", "1.0", json!({}))
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
}

/// A storage and the tenant context of a single-step workflow `wf:1.0`.
async fn single_step_workflow(
    step_type: StepType,
    config: Value,
) -> (Arc<dyn WorkflowStorage>, RequestContext) {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let step = make_step("the-step", "The Step", step_type, config, None, None, None).unwrap();
    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![step]);
    storage.save_definition(&ctx, &def).await.unwrap();
    (storage, ctx)
}

/// Runs a single-step workflow and returns the execution and its step history.
async fn run_single_step(
    step_type: StepType,
    config: Value,
    input: Value,
) -> (WorkflowExecution, Vec<StepExecution>) {
    let (storage, ctx) = single_step_workflow(step_type, config).await;
    let execution_id = executor(&storage)
        .start_execution(&ctx, "wf", "1.0", input)
        .await
        .unwrap();
    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
    (execution, history)
}

#[tokio::test]
async fn test_parallel_step_with_a_malformed_branch_runs_no_branch() {
    // The valid branch comes first: it must not start before the malformed one is seen
    let (execution, history) = run_single_step(
        StepType::StepTypeParallel,
        json!({"branches": [
            {"id": "valid-branch", "action": "succeed"},
            {"action": "succeed"}
        ]}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(
        history.len(),
        1,
        "only the parent step may have a record: {history:?}"
    );
    assert_eq!(history[0].step_id, "the-step");
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert!(history[0].error.contains("Branch must have 'id' field"));
}

#[tokio::test]
async fn test_parallel_step_runs_all_branches_in_order() {
    let (execution, history) = run_single_step(
        StepType::StepTypeParallel,
        json!({"branches": [
            {"id": "a", "output": {"v": 1}},
            {"id": "b", "output": {"v": 2}}
        ]}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    assert_eq!(history.len(), 3);
    let parent = history.iter().find(|s| s.step_id == "the-step").unwrap();
    assert_eq!(
        parent.output_value(),
        Some(json!({"branches": [{"v": 1}, {"v": 2}]}))
    );
}

#[tokio::test]
async fn test_map_step_with_invalid_config_records_the_failure() {
    let (execution, history) = run_single_step(
        StepType::StepTypeMap,
        json!({"items": [1, 2, 3]}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(history.len(), 1, "no item may have run: {history:?}");
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert!(history[0].error.contains("iterator"));
}

#[tokio::test]
async fn test_map_step_preserves_item_order_across_batches() {
    let (execution, history) = run_single_step(
        StepType::StepTypeMap,
        json!({"items": [1, 2, 3], "max_concurrency": 2, "iterator": {"action": "succeed"}}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    let parent = history.iter().find(|s| s.step_id == "the-step").unwrap();
    let outputs = parent.output_value().unwrap();
    let received: Vec<_> = outputs
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["input_received"].clone())
        .collect();
    assert_eq!(received, vec![json!(1), json!(2), json!(3)]);
}

#[tokio::test]
async fn test_map_step_with_zero_concurrency_still_runs() {
    let (execution, _) = run_single_step(
        StepType::StepTypeMap,
        json!({"items": [1, 2], "max_concurrency": 0, "iterator": {"action": "succeed"}}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
}

#[tokio::test]
async fn test_map_step_failure_fails_the_step_and_the_execution() {
    let (execution, history) = run_single_step(
        StepType::StepTypeMap,
        json!({"items": [1, {"should_fail": true}], "iterator": {"action": "succeed"}}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    let parent = history.iter().find(|s| s.step_id == "the-step").unwrap();
    assert_eq!(parent.step_status(), StepStatus::StepStatusFailed);
}

#[tokio::test]
async fn test_step_output_beyond_exact_integers_fails_the_execution() {
    // 2^52 * 4 = 2^54 cannot be stored exactly, so the step cannot be completed
    let (execution, history) = run_single_step(
        StepType::StepTypeTask,
        json!({"action": "multiply", "factor": 4}),
        json!(1u64 << 52),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert!(execution.output.is_none());
    assert_eq!(history.len(), 1);
    assert!(history[0].output.is_none());
}

fn task_step(id: &str) -> Step {
    make_step(id, id, StepType::StepTypeTask, json!({}), None, None, None).unwrap()
}

#[tokio::test]
async fn test_choice_selects_the_named_step_and_skips_the_others() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let steps = vec![
        make_step(
            "decide",
            "Decide",
            StepType::StepTypeChoice,
            json!({
                "choices": [{
                    "variable": "$.n",
                    "operator": "greater_than",
                    "value": 5,
                    "next": "big"
                }],
                "default": "small"
            }),
            None,
            None,
            None,
        )
        .unwrap(),
        task_step("small"),
        task_step("big"),
    ];
    storage
        .save_definition(
            &ctx,
            &make_workflow_definition("wf", "Workflow", "1.0", steps),
        )
        .await
        .unwrap();

    let execution_id = executor(&storage)
        .start_execution(&ctx, "wf", "1.0", json!({"n": 9}))
        .await
        .unwrap();

    let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
    let ran: Vec<_> = history.iter().map(|s| s.step_id.as_str()).collect();
    assert_eq!(ran, vec!["decide", "big"]);
}

#[tokio::test]
async fn test_choice_with_a_malformed_choice_fails_the_step() {
    let (execution, history) = run_single_step(
        StepType::StepTypeChoice,
        json!({"choices": [{"operator": "equals", "value": 1, "next": "x"}]}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert!(history[0]
        .error
        .contains("Choice must have 'variable' field"));
}

#[test]
fn test_conditions_compare_numbers_and_reject_unknown_operators() {
    let eval = WorkflowExecutor::evaluate_condition;
    assert!(eval(&json!(3), "greater_than", &json!(2)).unwrap());
    assert!(!eval(&json!(2), "greater_than", &json!(2)).unwrap());
    assert!(eval(&json!(1.5), "less_than", &json!(2)).unwrap());
    assert!(!eval(&json!("a"), "less_than", &json!(2)).unwrap());
    assert!(eval(&json!("a"), "equals", &json!("a")).unwrap());
    assert!(matches!(
        eval(&json!(1), "unknown", &json!(1)),
        Err(WorkflowError::InvalidDefinition(_))
    ));
}

#[test]
fn test_whole_numbers_only_convert_to_u64() {
    let convert = WorkflowExecutor::json_as_u64;
    assert_eq!(convert(&json!(7)), Some(7));
    assert_eq!(convert(&json!(7.0)), Some(7));
    assert_eq!(convert(&json!(-1)), None);
    assert_eq!(convert(&json!(-1.0)), None);
    assert_eq!(convert(&json!(1.5)), None);
    assert_eq!(convert(&json!(1e300)), None);
    assert_eq!(convert(&json!("7")), None);
}

#[test]
fn test_config_numbers_are_checked_not_defaulted() {
    let config = json!({"ok": 5, "negative": -5, "text": "5", "nothing": null});
    assert_eq!(
        WorkflowExecutor::config_u64(&config, "ok").unwrap(),
        Some(5)
    );
    assert_eq!(
        WorkflowExecutor::config_u64(&config, "missing").unwrap(),
        None
    );
    assert_eq!(
        WorkflowExecutor::config_u64(&config, "nothing").unwrap(),
        None
    );
    for key in ["negative", "text"] {
        assert!(
            matches!(
                WorkflowExecutor::config_u64(&config, key),
                Err(WorkflowError::InvalidDefinition(_))
            ),
            "{key}"
        );
    }
}

#[test]
fn test_wait_duration_reads_each_unit() {
    let now = chrono::Utc::now();
    let wait = |config: Value| WorkflowExecutor::wait_duration(&config, now);
    assert_eq!(
        wait(json!({"duration_ms": 250})).unwrap(),
        Duration::from_millis(250)
    );
    assert_eq!(
        wait(json!({"duration_secs": 1.5})).unwrap(),
        Duration::from_millis(1500)
    );

    let in_ten_secs = (now + chrono::Duration::seconds(10)).to_rfc3339();
    assert_eq!(
        wait(json!({"until": in_ten_secs})).unwrap(),
        Duration::from_secs(10)
    );
    let ten_secs_ago = (now - chrono::Duration::seconds(10)).to_rfc3339();
    assert_eq!(
        wait(json!({"until": ten_secs_ago})).unwrap(),
        Duration::ZERO
    );
}

#[test]
fn test_wait_duration_rejects_values_that_cannot_be_waited_for() {
    let now = chrono::Utc::now();
    for config in [
        json!({}),
        json!({"duration_ms": -1}),
        json!({"duration_secs": -1.0}),
        json!({"duration_secs": 1e300}),
        json!({"duration_secs": "soon"}),
        json!({"until": "tomorrow"}),
    ] {
        assert!(
            matches!(
                WorkflowExecutor::wait_duration(&config, now),
                Err(WorkflowError::InvalidDefinition(_))
            ),
            "{config}"
        );
    }
}

#[tokio::test]
async fn test_wait_step_with_an_invalid_duration_fails_the_step() {
    let (execution, history) = run_single_step(
        StepType::StepTypeWait,
        json!({"duration_secs": -1.0}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert!(history[0].error.contains("duration_secs"));
}

#[tokio::test]
async fn test_wait_step_waits_the_configured_time_and_passes_the_input_through() {
    let (storage, ctx) =
        single_step_workflow(StepType::StepTypeWait, json!({"duration_ms": 5000})).await;
    let started = Instant::now();

    let execution_id =
        run_in_virtual_time(executor(&storage).start_execution(&ctx, "wf", "1.0", json!({"k": 1})))
            .await
            .unwrap();

    assert!(started.elapsed() >= Duration::from_millis(5000));
    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    assert_eq!(execution.output_value(), Some(json!({"k": 1})));
}

/// The longest delay after `checks` empty checks: the schedule without jitter.
fn signal_poll_cap(checks: u32) -> Duration {
    let doublings = 1u32.checked_shl(checks).unwrap_or(u32::MAX);
    SIGNAL_POLL_INITIAL
        .saturating_mul(doublings)
        .min(SIGNAL_POLL_MAX)
}

#[test]
fn test_signal_polling_backs_off_to_a_cap_within_the_jitter() {
    let mut rng = StdRng::seed_from_u64(7);
    for checks in (0..20).chain([1000]) {
        let cap = signal_poll_cap(checks);
        let delay = WorkflowExecutor::signal_poll_delay(checks, SIGNAL_POLL_MAX, &mut rng);
        assert!(
            delay <= cap,
            "{delay:?} after {checks} checks exceeds {cap:?}"
        );
        assert!(
            delay >= cap / 2,
            "{delay:?} after {checks} checks is below half of {cap:?}"
        );
    }
    assert_eq!(signal_poll_cap(0), SIGNAL_POLL_INITIAL);
    assert_eq!(signal_poll_cap(1000), SIGNAL_POLL_MAX);
}

#[test]
fn test_signal_polling_with_a_bell_backs_off_to_thirty_seconds() {
    let mut rng = StdRng::seed_from_u64(7);
    let delay = WorkflowExecutor::signal_poll_delay(1000, SIGNAL_POLL_MAX_WITH_BELL, &mut rng);
    let cap = Duration::from_secs(30);
    assert!(
        delay <= cap && delay >= cap / 2,
        "{delay:?} is not within the jitter of {cap:?}"
    );
    assert_eq!(SIGNAL_POLL_MAX_WITH_BELL, cap);
}

#[test]
fn test_signal_polling_delays_are_randomized() {
    let mut rng = StdRng::seed_from_u64(7);
    let delays: std::collections::HashSet<_> = (0..50)
        .map(|_| WorkflowExecutor::signal_poll_delay(9, SIGNAL_POLL_MAX, &mut rng))
        .collect();
    assert!(delays.len() > 1, "every delay was {delays:?}");
}

#[tokio::test]
async fn test_signal_step_without_a_signal_name_fails_the_step() {
    let (execution, history) =
        run_single_step(StepType::StepTypeSignal, json!({}), json!({})).await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert!(history[0].error.contains("signal_name"));
}

#[tokio::test]
async fn test_signal_step_with_an_invalid_timeout_fails_the_step() {
    let (execution, history) = run_single_step(
        StepType::StepTypeSignal,
        json!({"signal_name": "go", "timeout_ms": -5}),
        json!({}),
    )
    .await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert!(history[0].error.contains("timeout_ms"));
}

/// A pending execution of the single-step workflow `wf:1.0`.
async fn pending_execution(storage: &Arc<dyn WorkflowStorage>, ctx: &RequestContext) -> String {
    storage
        .create_execution(ctx, "wf", "1.0", json!({"base": 1}), HashMap::new())
        .await
        .unwrap()
}

#[tokio::test]
async fn test_signal_step_times_out_when_no_signal_arrives() {
    let (storage, ctx) = single_step_workflow(
        StepType::StepTypeSignal,
        json!({"signal_name": "go", "timeout_ms": 5000}),
    )
    .await;
    let execution_id = pending_execution(&storage, &ctx).await;
    let started = Instant::now();

    // The clock moves in steps, so only the lower bound of the wait is asserted; the
    // delays near the deadline are covered by `test_signal_delay_never_runs_past_the_deadline`
    run_in_virtual_time(executor(&storage).execute_from_state(&ctx, &execution_id))
        .await
        .unwrap();

    assert!(started.elapsed() >= Duration::from_millis(5000));
    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
    assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
    assert_eq!(
        history[0].error,
        "Signal 'go' not received within 5000ms timeout"
    );
}

#[tokio::test]
async fn test_signal_step_with_a_zero_timeout_checks_once_and_fails() {
    let (storage, ctx) = single_step_workflow(
        StepType::StepTypeSignal,
        json!({"signal_name": "go", "timeout_ms": 0}),
    )
    .await;
    let execution_id = pending_execution(&storage, &ctx).await;

    executor(&storage)
        .execute_from_state(&ctx, &execution_id)
        .await
        .unwrap();

    let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
    assert_eq!(
        history[0].error,
        "Signal 'go' not received within 0ms timeout"
    );
    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
}

#[test]
fn test_signal_delay_never_runs_past_the_deadline() {
    let mut rng = StdRng::seed_from_u64(3);
    let mut delay = |checks, remaining| {
        WorkflowExecutor::next_signal_delay(checks, SIGNAL_POLL_MAX, remaining, &mut rng)
    };
    // No deadline: the backoff schedule applies
    let first = delay(0, None).unwrap();
    assert!(first >= SIGNAL_POLL_INITIAL / 2 && first <= SIGNAL_POLL_INITIAL);
    let capped = delay(50, None).unwrap();
    assert!(capped >= SIGNAL_POLL_MAX / 2 && capped <= SIGNAL_POLL_MAX);
    // A deadline closer than the next delay shortens it
    assert_eq!(
        delay(50, Some(Duration::from_millis(3))),
        Some(Duration::from_millis(3))
    );
    let far = delay(0, Some(Duration::from_secs(60))).unwrap();
    assert!(far >= SIGNAL_POLL_INITIAL / 2 && far <= SIGNAL_POLL_INITIAL);
    // At the deadline the wait is over
    assert_eq!(delay(0, Some(Duration::ZERO)), None);
}

#[test]
fn test_a_signal_without_a_payload_leaves_the_data_unchanged() {
    let base = json!({"k": 1});
    assert_eq!(
        WorkflowExecutor::merge_json_objects(&base, &Value::Null),
        base
    );
    assert_eq!(
        WorkflowExecutor::merge_json_objects(&base, &json!({"k": 2, "extra": true})),
        json!({"k": 2, "extra": true})
    );
    // A payload that is not an object replaces the data
    assert_eq!(
        WorkflowExecutor::merge_json_objects(&base, &json!(5)),
        json!(5)
    );
}

#[tokio::test]
async fn test_signal_step_returns_the_signal_sent_while_it_runs() {
    let (storage, ctx) =
        single_step_workflow(StepType::StepTypeSignal, json!({"signal_name": "go"})).await;
    let execution_id = pending_execution(&storage, &ctx).await;

    // Sent once the step has started, so the signal arrives while the step waits for it
    let sender = async {
        let started = wait_until(HANG_GUARD, || async {
            !full_history(&storage, &ctx, &execution_id)
                .await
                .unwrap()
                .is_empty()
        })
        .await;
        assert!(started, "the signal step never started");
        storage
            .send_signal(&ctx, &execution_id, "go", json!({"approved": true}))
            .await
            .unwrap();
    };
    let (run, ()) = tokio::time::timeout(HANG_GUARD, async {
        let executor = executor(&storage);
        tokio::join!(executor.execute_from_state(&ctx, &execution_id), sender)
    })
    .await
    .expect("the signal step never finished");
    run.unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    assert_eq!(
        execution.output_value(),
        Some(json!({"base": 1, "approved": true}))
    );
}

#[tokio::test]
async fn test_storing_a_signal_rings_the_bell_of_the_waiters() {
    let (storage, ctx) =
        single_step_workflow(StepType::StepTypeSignal, json!({"signal_name": "go"})).await;
    let execution_id = pending_execution(&storage, &ctx).await;
    let bell = storage.signal_bell().expect("the SQL storage rings a bell");
    let notified = bell.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    storage
        .send_signal(&ctx, &execution_id, "go", json!({}))
        .await
        .unwrap();

    tokio::time::timeout(HANG_GUARD, notified)
        .await
        .expect("the bell was not rung");
}

#[tokio::test]
async fn test_a_signal_without_a_payload_keeps_the_step_input() {
    let (storage, ctx) =
        single_step_workflow(StepType::StepTypeSignal, json!({"signal_name": "go"})).await;
    let execution_id = pending_execution(&storage, &ctx).await;
    storage
        .send_signal(&ctx, &execution_id, "go", Value::Null)
        .await
        .unwrap();

    executor(&storage)
        .execute_from_state(&ctx, &execution_id)
        .await
        .unwrap();

    let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    assert_eq!(execution.output_value(), Some(json!({"base": 1})));
}

/// The number of tasks alive on the runtime of the calling test.
pub(super) fn alive_tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

/// Lets the short tasks sqlx spawns to return a connection to its pool finish, so that the
/// count of live tasks is the baseline of the tasks a step spawns.
pub(super) async fn settled_task_count() -> usize {
    // Settled = the count stayed the same over many yields; a fixed few were too few under load
    let mut count = alive_tasks();
    let mut stable = 0;
    for _ in 0..100_000 {
        tokio::task::yield_now().await;
        let now = alive_tasks();
        stable = if now == count { stable + 1 } else { 0 };
        count = now;
        if stable >= 64 {
            break;
        }
    }
    count
}

/// Polls `run` once, failing if it finished (its tasks wait out an hour-long delay).
async fn poll_once<F>(run: &mut std::pin::Pin<Box<F>>)
where
    F: std::future::Future<Output = Result<(), WorkflowError>>,
{
    tokio::select! {
        biased;
        finished = &mut *run => panic!("the execution ended: {finished:?}"),
        _ = tokio::task::yield_now() => {}
    }
}

/// The delay of the tasks in the drop tests below. The clock is virtual: the tests move it
/// past this delay AFTER the drop.
const DROP_TEST_DELAY_MS: u64 = 60_000;

/// Drives `run` until the parent step has a row, then a bounded number of polls further, so
/// that every task of the step is waiting out its delay (a yield loop, no sleep).
///
/// The history read is polled TOGETHER with the run: the in-memory database has one
/// connection, which a run suspended in the middle of a query holds until it is polled
/// again.
pub(super) async fn drive_until_the_tasks_wait<F>(
    run: &mut std::pin::Pin<Box<F>>,
    storage: &Arc<dyn WorkflowStorage>,
    ctx: &RequestContext,
    execution_id: &str,
) where
    F: std::future::Future<Output = Result<(), WorkflowError>>,
{
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let rows = tokio::select! {
                biased;
                finished = &mut *run => panic!("the execution ended: {finished:?}"),
                rows = full_history(storage, ctx, execution_id) => rows.unwrap(),
            };
            if !rows.is_empty() {
                break;
            }
            poll_once(run).await;
        }
    })
    .await
    .expect("the step never started");
    for _ in 0..16 {
        poll_once(run).await;
    }
}

/// Asserts that the tasks of a parallel or map step are polled inside the execution's own
/// future (no spawned task outlives or outruns the run) and that dropping the execution
/// future leaves nothing that could still write a record: the clock is moved past the
/// tasks' delay AFTER the drop, and the step history must be exactly what it was before
/// (a task that survived the drop would write its row at that moment).
async fn assert_dropping_the_execution_leaves_no_task_behind(step_type: StepType, config: Value) {
    run_in_virtual_time(async {
        let (storage, ctx) = single_step_workflow(step_type, config).await;
        let execution_id = pending_execution(&storage, &ctx).await;
        let baseline = settled_task_count().await;
        let executor = executor(&storage);
        let mut run = Box::pin(executor.execute_from_state(&ctx, &execution_id));
        drive_until_the_tasks_wait(&mut run, &storage, &ctx, &execution_id).await;
        // The tasks run inside the future: the runtime has no task beyond the baseline
        assert!(
            settled_task_count().await <= baseline,
            "a task was spawned for the tasks"
        );
        let before = full_history(&storage, &ctx, &execution_id).await.unwrap();
        assert_eq!(
            before.len(),
            1,
            "only the parent step may have a record: {before:?}"
        );
        assert_eq!(before[0].step_id, "the-step");
        assert_eq!(before[0].step_status(), StepStatus::StepStatusRunning);

        drop(run);
        tokio::time::advance(Duration::from_millis(DROP_TEST_DELAY_MS * 2)).await;
        assert!(
            settled_task_count().await <= baseline,
            "a task outlived the execution"
        );
        let after = full_history(&storage, &ctx, &execution_id).await.unwrap();
        assert_eq!(
            after, before,
            "a task wrote a record after the execution was dropped"
        );
    })
    .await;
}

#[tokio::test]
async fn test_dropping_a_parallel_step_drops_its_branches() {
    assert_dropping_the_execution_leaves_no_task_behind(
        StepType::StepTypeParallel,
        json!({"branches": [
            {"id": "a", "action": "succeed", "delay_ms": DROP_TEST_DELAY_MS},
            {"id": "b", "action": "succeed", "delay_ms": DROP_TEST_DELAY_MS}
        ]}),
    )
    .await;
}

#[tokio::test]
async fn test_dropping_a_map_step_drops_its_items() {
    assert_dropping_the_execution_leaves_no_task_behind(
        StepType::StepTypeMap,
        json!({
            "items": [1, 2],
            "max_concurrency": 2,
            "iterator": {"action": "succeed", "delay_ms": DROP_TEST_DELAY_MS}
        }),
    )
    .await;
}

#[tokio::test]
async fn test_a_map_step_runs_at_most_the_default_concurrency_when_none_is_set() {
    let config = json!({
        "items": vec![1; DEFAULT_MAP_CONCURRENCY + 1],
        "iterator": {"action": "succeed"}
    });
    let step = make_step("m", "m", StepType::StepTypeMap, config, None, None, None).unwrap();
    let plan = WorkflowExecutor::plan_map(&step, FanOutLimits::default()).unwrap();
    assert_eq!(plan.tasks.len(), DEFAULT_MAP_CONCURRENCY + 1);
    assert_eq!(plan.max_concurrency, DEFAULT_MAP_CONCURRENCY);
}

#[tokio::test]
async fn test_a_map_step_above_the_node_fan_out_limits_is_refused() {
    let limits = FanOutLimits {
        max_map_concurrency: 4,
        max_map_items: 3,
        max_parallel_branches: 2,
    };
    let step =
        |config| make_step("m", "m", StepType::StepTypeMap, config, None, None, None).unwrap();

    let many = step(json!({"items": [1, 2, 3, 4], "iterator": {"action": "succeed"}}));
    assert!(matches!(
        WorkflowExecutor::plan_map(&many, limits),
        Err(WorkflowError::InvalidDefinition(m)) if m.contains("items") && m.contains('3')
    ));
    let wide = step(json!({"items": [1], "max_concurrency": 5, "iterator": {"action": "succeed"}}));
    assert!(matches!(
        WorkflowExecutor::plan_map(&wide, limits),
        Err(WorkflowError::InvalidDefinition(m)) if m.contains("concurrency")
    ));
    let fits =
        step(json!({"items": [1, 2, 3], "max_concurrency": 4, "iterator": {"action": "succeed"}}));
    assert_eq!(
        WorkflowExecutor::plan_map(&fits, limits)
            .unwrap()
            .tasks
            .len(),
        3
    );

    let branches = json!({"branches": [{"id": "a"}, {"id": "b"}, {"id": "c"}]});
    let parallel = make_step(
        "p",
        "p",
        StepType::StepTypeParallel,
        branches,
        None,
        None,
        None,
    )
    .unwrap();
    assert!(matches!(
        WorkflowExecutor::prepare_branches(&parallel, &json!({}), limits.max_parallel_branches),
        Err(WorkflowError::InvalidDefinition(m)) if m.contains("branches")
    ));
}

#[tokio::test]
async fn test_saving_a_step_wider_than_the_limit_is_refused() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let config = json!({"items": vec![1; MAX_STEP_WIDTH + 1], "iterator": {"action": "succeed"}});
    let step = make_step(
        "the-step",
        "The Step",
        StepType::StepTypeMap,
        config,
        None,
        None,
        None,
    )
    .unwrap();
    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![step]);

    match storage.save_definition(&ctx, &def).await {
        Err(WorkflowError::InvalidDefinition(message)) => {
            assert!(
                message.contains("'the-step'") && message.contains("items"),
                "{message}"
            )
        }
        other => panic!("expected InvalidDefinition, got {other:?}"),
    }
}
