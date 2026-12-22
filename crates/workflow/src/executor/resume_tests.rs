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

//! Tests of crash-recovery resume and of the executor heartbeat
//!
//! ## Purpose
//! Each test seeds the state a crashed node leaves behind through ordinary storage calls (an
//! execution, step rows that are COMPLETED, FAILED or still RUNNING) and resumes it with
//! the executor. Nothing here kills a process: a crash is only its footprint in the storage.
//!
//! ## Architecture Context
//! A recorded step output is a distinctive `{"seeded": ...}` value the simulated task never
//! produces, so a step that was skipped is told from one that ran again by its output and by
//! the absence of a new row. Time is virtual (`run_in_virtual_time`) or not involved; hang
//! guards are 30 s; failures are asserted by kind.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::ManualClock;
use plexspaces_test_utils::wait::{run_in_virtual_time, wait_until, HANG_GUARD};
use tracing::instrument::WithSubscriber;

use super::tests::{
    alive_tasks, drive_until_the_tasks_wait, full_history, in_memory_storage, settled_task_count,
};
use super::*;
use crate::simulated::SimulatedStepDispatcher;
use crate::storage::definition_codec::{make_workflow_definition, MAX_STEP_WIDTH};
use crate::storage::{ClaimDecision, CursorPageRequest, RecoveryScope};
use plexspaces_common::paging::Page;

fn executor(storage: &Arc<dyn WorkflowStorage>) -> WorkflowExecutor {
    WorkflowExecutor::new(storage.clone(), Arc::new(SimulatedStepDispatcher))
}

/// The node that owned the executions before the simulated crash.
const CRASHED_NODE: &str = "node-a";

/// A task step that succeeds with `output`.
fn task(id: &str, output: Value) -> Step {
    make_step(
        id,
        id,
        StepType::StepTypeTask,
        json!({"action": "succeed", "output": output}),
        None,
        None,
        None,
    )
    .unwrap()
}

/// A step of `step_type` with `config`.
fn step_of(id: &str, step_type: StepType, config: Value) -> Step {
    make_step(id, id, step_type, config, None, None, None).unwrap()
}

/// A retry policy with `max_attempts` and a negligible backoff.
fn retry(max_attempts: u32) -> RetryPolicy {
    RetryPolicy {
        max_attempts,
        backoff_multiplier: 1.0,
        initial_delay: Some(prost_types::Duration {
            seconds: 0,
            nanos: 1_000_000,
        }),
        max_delay: Some(prost_types::Duration {
            seconds: 1,
            nanos: 0,
        }),
        jitter_ratio: 0.0,
        ..Default::default()
    }
}

/// A step row as a crashed node left it.
struct Row {
    step_id: &'static str,
    input: Value,
    attempt: u32,
    status: StepStatus,
    output: Option<Value>,
    error: Option<&'static str>,
}

impl Row {
    fn new(step_id: &'static str, input: Value, status: StepStatus) -> Self {
        Self {
            step_id,
            input,
            attempt: 1,
            status,
            output: None,
            error: None,
        }
    }

    fn running(step_id: &'static str, input: Value) -> Self {
        Self::new(step_id, input, StepStatus::StepStatusRunning)
    }

    fn completed(step_id: &'static str, input: Value, output: Value) -> Self {
        Self {
            output: Some(output),
            ..Self::new(step_id, input, StepStatus::StepStatusCompleted)
        }
    }

    fn failed(step_id: &'static str, input: Value, error: &'static str) -> Self {
        Self {
            error: Some(error),
            ..Self::new(step_id, input, StepStatus::StepStatusFailed)
        }
    }

    fn attempt(mut self, attempt: u32) -> Self {
        self.attempt = attempt;
        self
    }
}

/// Saves a definition `wf:1.0` with `steps` and a RUNNING execution of it owned by `owner`.
async fn setup_owned_by(
    storage: &Arc<dyn WorkflowStorage>,
    steps: Vec<Step>,
    input: Value,
    owner: &str,
) -> (RequestContext, String) {
    let ctx = RequestContext::new_without_auth("tenant-a".into(), "ns".into());
    let definition = make_workflow_definition("wf", "Workflow", "1.0", steps);
    storage.save_definition(&ctx, &definition).await.unwrap();
    let execution_id = storage
        .create_execution_with_node(&ctx, "wf", "1.0", input, HashMap::new(), Some(owner))
        .await
        .unwrap();
    storage
        .update_execution_status(&ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();
    (ctx, execution_id)
}

/// [`setup_owned_by`] the crashed node.
async fn setup(
    storage: &Arc<dyn WorkflowStorage>,
    steps: Vec<Step>,
    input: Value,
) -> (RequestContext, String) {
    setup_owned_by(storage, steps, input, CRASHED_NODE).await
}

/// Writes `rows` to the history of `execution_id`, oldest first.
async fn seed(
    storage: &Arc<dyn WorkflowStorage>,
    ctx: &RequestContext,
    execution_id: &str,
    rows: Vec<Row>,
) {
    for row in rows {
        let step_exec_id = storage
            .create_step_execution_with_attempt(
                ctx,
                execution_id,
                row.step_id,
                row.input,
                row.attempt,
            )
            .await
            .unwrap();
        if row.status != StepStatus::StepStatusRunning {
            storage
                .complete_step_execution(
                    ctx,
                    &step_exec_id,
                    row.status,
                    row.output,
                    row.error.map(str::to_string),
                )
                .await
                .unwrap();
        }
    }
}

async fn history(
    storage: &Arc<dyn WorkflowStorage>,
    ctx: &RequestContext,
    execution_id: &str,
) -> Vec<StepExecution> {
    full_history(storage, ctx, execution_id).await.unwrap()
}

/// The rows of `step_id`, oldest first.
fn rows_of<'a>(history: &'a [StepExecution], step_id: &str) -> Vec<&'a StepExecution> {
    history
        .iter()
        .filter(|row| row.step_id == step_id)
        .collect()
}

/// `(attempt, status)` of each row.
fn attempts(rows: &[&StepExecution]) -> Vec<(u32, StepStatus)> {
    rows.iter()
        .map(|row| (row.attempt, row.step_status()))
        .collect()
}

async fn execution(
    storage: &Arc<dyn WorkflowStorage>,
    ctx: &RequestContext,
    execution_id: &str,
) -> WorkflowExecution {
    storage.get_execution(ctx, execution_id).await.unwrap()
}

/// Resumes `execution_id` without a heartbeat, failing the test if it hangs.
async fn resume(
    storage: &Arc<dyn WorkflowStorage>,
    ctx: &RequestContext,
    execution_id: &str,
) -> Result<(), WorkflowError> {
    tokio::time::timeout(
        HANG_GUARD,
        executor(storage).execute_from_state(ctx, execution_id),
    )
    .await
    .expect("the resume hung")
}

const COMPLETED: StepStatus = StepStatus::StepStatusCompleted;
const CANCELLED: StepStatus = StepStatus::StepStatusCancelled;
const FAILED: StepStatus = StepStatus::StepStatusFailed;
const RUNNING: StepStatus = StepStatus::StepStatusRunning;

/// A storage that delegates to another and counts, delays or fails what a test is about.
struct Probe {
    inner: Arc<dyn WorkflowStorage>,
    history_reads: AtomicUsize,
    heartbeats: AtomicUsize,
    fail_history: AtomicBool,
    fail_heartbeat: AtomicBool,
    /// Moved by 10 s on every heartbeat call, to make the executor's "silent for" reading
    /// deterministic
    clock: Option<Arc<ManualClock>>,
    /// The number (1-based) of the heartbeat call before which the node's executions are
    /// released, as if another node took them over; 0 = never
    lose_claim_at_beat: AtomicUsize,
    /// How many heartbeat calls were done when the first step row was created
    /// (`usize::MAX` until one is)
    heartbeats_at_first_step: AtomicUsize,
    /// Cancels the execution just before its next output write, as a user's cancel that
    /// lands while the run is finishing
    cancel_before_output: AtomicBool,
    /// Served by `get_definition` instead of the stored one: a definition that bypassed the
    /// save-time validation (written by an older build or another backend)
    definition_override: Mutex<Option<WorkflowDefinition>>,
    /// Completes the row a resume is about to close as CANCELLED, as the "crashed" node
    /// finishing after all just before the close
    finish_before_close: AtomicBool,
    /// Signal checks served by the fake below (no storage read)
    signal_checks: AtomicUsize,
    /// A fake signal source: its bell, and the payload the next check returns
    fake_signal: Mutex<Option<(Arc<tokio::sync::Notify>, Option<Value>)>>,
}

impl Probe {
    fn over(inner: Arc<dyn WorkflowStorage>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            history_reads: AtomicUsize::new(0),
            heartbeats: AtomicUsize::new(0),
            fail_history: AtomicBool::new(false),
            fail_heartbeat: AtomicBool::new(false),
            clock: None,
            lose_claim_at_beat: AtomicUsize::new(0),
            heartbeats_at_first_step: AtomicUsize::new(usize::MAX),
            cancel_before_output: AtomicBool::new(false),
            definition_override: Mutex::new(None),
            finish_before_close: AtomicBool::new(false),
            signal_checks: AtomicUsize::new(0),
            fake_signal: Mutex::new(None),
        })
    }

    /// Makes signal checks pure (no storage) and `bell` the storage's bell.
    fn fake_signals(&self, bell: Arc<tokio::sync::Notify>) {
        *self.fake_signal.lock().unwrap() = Some((bell, None));
    }

    /// The payload the next signal check returns.
    fn deliver_fake_signal(&self, payload: Value) {
        self.fake_signal
            .lock()
            .unwrap()
            .as_mut()
            .expect("fake signals on")
            .1 = Some(payload);
    }

    fn signal_checks(&self) -> usize {
        self.signal_checks.load(Ordering::SeqCst)
    }

    fn history_reads(&self) -> usize {
        self.history_reads.load(Ordering::SeqCst)
    }

    fn heartbeats(&self) -> usize {
        self.heartbeats.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl WorkflowStorage for Probe {
    async fn save_definition(
        &self,
        ctx: &RequestContext,
        def: &WorkflowDefinition,
    ) -> Result<(), WorkflowError> {
        self.inner.save_definition(ctx, def).await
    }

    async fn get_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        if let Some(definition) = self.definition_override.lock().unwrap().clone() {
            return Ok(definition);
        }
        self.inner.get_definition(ctx, id, version).await
    }

    async fn list_definition_versions(
        &self,
        ctx: &RequestContext,
        id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<String>, WorkflowError> {
        self.inner.list_definition_versions(ctx, id, page).await
    }

    async fn list_definitions(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowDefinition>, WorkflowError> {
        self.inner.list_definitions(ctx, name_prefix, page).await
    }

    async fn delete_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<(), WorkflowError> {
        self.inner.delete_definition(ctx, id, version).await
    }

    async fn create_execution_with_node(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
        node_id: Option<&str>,
    ) -> Result<String, WorkflowError> {
        self.inner
            .create_execution_with_node(
                ctx,
                definition_id,
                definition_version,
                input,
                labels,
                node_id,
            )
            .await
    }

    async fn get_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<WorkflowExecution, WorkflowError> {
        self.inner.get_execution(ctx, execution_id).await
    }

    async fn update_execution_status_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: ExecutionStatus,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        self.inner
            .update_execution_status_with_version(ctx, execution_id, status, expected_version)
            .await
    }

    async fn update_execution_output_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        self.inner
            .update_execution_output_with_version(ctx, execution_id, output, expected_version)
            .await
    }

    async fn complete_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
    ) -> Result<(), WorkflowError> {
        // The cancel lands before the completion write, like a cancel racing the final write
        if self.cancel_before_output.swap(false, Ordering::SeqCst) {
            self.inner
                .update_execution_status(
                    ctx,
                    execution_id,
                    ExecutionStatus::ExecutionStatusCancelled,
                )
                .await?;
        }
        self.inner
            .complete_execution(ctx, execution_id, output)
            .await
    }

    async fn update_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<(), WorkflowError> {
        if let Some(clock) = &self.clock {
            clock.advance(Duration::from_secs(10));
        }
        if self.lose_claim_at_beat.load(Ordering::SeqCst) == self.heartbeats() + 1 {
            self.inner.release_ownership(ctx, node_id).await?;
        }
        let result = if self.fail_heartbeat.load(Ordering::SeqCst) {
            Err(WorkflowError::Storage("injected heartbeat failure".into()))
        } else {
            self.inner
                .update_heartbeat(ctx, execution_id, node_id)
                .await
        };
        // Counted once the call is over, so a test that waits for a count never drops the
        // execution in the middle of a database call (which would discard the connection
        // and, with an in-memory database, the data)
        self.heartbeats.fetch_add(1, Ordering::SeqCst);
        result
    }

    async fn release_ownership(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, WorkflowError> {
        self.inner.release_ownership(ctx, node_id).await
    }

    async fn create_step_execution_with_attempt(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        input: Value,
        attempt: u32,
    ) -> Result<String, WorkflowError> {
        let _ = self.heartbeats_at_first_step.compare_exchange(
            usize::MAX,
            self.heartbeats(),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        self.inner
            .create_step_execution_with_attempt(ctx, execution_id, step_id, input, attempt)
            .await
    }

    async fn get_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
    ) -> Result<StepExecution, WorkflowError> {
        self.inner.get_step_execution(ctx, step_exec_id).await
    }

    async fn complete_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
        status: StepStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<(), WorkflowError> {
        if status == StepStatus::StepStatusCancelled
            && self.finish_before_close.swap(false, Ordering::SeqCst)
        {
            self.inner
                .complete_step_execution(
                    ctx,
                    step_exec_id,
                    StepStatus::StepStatusCompleted,
                    Some(json!({"finished": "late"})),
                    None,
                )
                .await?;
        }
        self.inner
            .complete_step_execution(ctx, step_exec_id, status, output, error)
            .await
    }

    async fn get_step_execution_history(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<StepExecution>, WorkflowError> {
        self.history_reads.fetch_add(1, Ordering::SeqCst);
        if self.fail_history.load(Ordering::SeqCst) {
            return Err(WorkflowError::Storage("injected history failure".into()));
        }
        self.inner
            .get_step_execution_history(ctx, execution_id, page)
            .await
    }

    async fn send_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
        payload: Value,
    ) -> Result<(), WorkflowError> {
        self.inner
            .send_signal(ctx, execution_id, signal_name, payload)
            .await
    }

    fn signal_bell(&self) -> Option<Arc<tokio::sync::Notify>> {
        self.fake_signal
            .lock()
            .unwrap()
            .as_ref()
            .map(|(bell, _)| bell.clone())
    }

    async fn check_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
    ) -> Result<Option<Value>, WorkflowError> {
        if let Some((_, payload)) = self.fake_signal.lock().unwrap().as_mut() {
            self.signal_checks.fetch_add(1, Ordering::SeqCst);
            return Ok(payload.take());
        }
        self.inner
            .check_signal(ctx, execution_id, signal_name)
            .await
    }

    async fn list_executions_by_status(
        &self,
        ctx: &RequestContext,
        statuses: Vec<ExecutionStatus>,
        node_id: Option<&str>,
        definition_id: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowExecution>, WorkflowError> {
        self.inner
            .list_executions_by_status(ctx, statuses, node_id, definition_id, page)
            .await
    }

    async fn list_stale_executions(
        &self,
        scope: &RecoveryScope,
        only_scope: Option<(&str, &str)>,
        stale_threshold_seconds: u64,
        statuses: Vec<ExecutionStatus>,
        page: CursorPageRequest,
    ) -> Result<Page<(RequestContext, WorkflowExecution)>, WorkflowError> {
        self.inner
            .list_stale_executions(scope, only_scope, stale_threshold_seconds, statuses, page)
            .await
    }

    async fn claim_stale_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        new_node_id: &str,
        stale_threshold_seconds: u64,
        decision: ClaimDecision<'_>,
    ) -> Result<u32, WorkflowError> {
        self.inner
            .claim_stale_execution(
                ctx,
                execution_id,
                new_node_id,
                stale_threshold_seconds,
                decision,
            )
            .await
    }
}

/// Collects the warnings and errors logged while a future runs.
#[derive(Clone, Default)]
struct WarnLog(Arc<Mutex<Vec<String>>>);

impl WarnLog {
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    /// Runs `work` and returns its output with the warning lines logged meanwhile.
    async fn capture<F: Future>(work: F) -> (F::Output, Vec<String>) {
        let log = WarnLog::default();
        let output = work.with_subscriber(log.clone()).await;
        (output, log.lines())
    }
}

/// Renders the fields of an event as `name=value` pairs.
struct FieldText(String);

impl tracing::field::Visit for FieldText {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={:?} ", field.name(), value);
    }
}

impl tracing::Subscriber for WarnLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = FieldText(String::new());
        event.record(&mut text);
        self.0.lock().unwrap().push(text.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

// ---------------------------------------------------------------------------------------
// Skipping completed work
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn completed_top_level_steps_are_skipped_and_feed_the_next_step() {
    let storage = in_memory_storage().await;
    let steps = vec![
        task("a", json!({"ran": "a"})),
        task("b", json!({"ran": "b"})),
        task("c", json!({"ran": "c"})),
    ];
    let (ctx, id) = setup(&storage, steps, json!({"n": 1})).await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::completed("a", json!({"n": 1}), json!({"seeded": true})),
            Row::completed("b", json!({"seeded": true}), json!({"seeded": "b"})),
        ],
    )
    .await;

    resume(&storage, &ctx, &id).await.unwrap();

    let history = history(&storage, &ctx, &id).await;
    // No new row for the skipped steps: the seeded outputs were not produced again
    assert_eq!(attempts(&rows_of(&history, "a")), vec![(1, COMPLETED)]);
    assert_eq!(attempts(&rows_of(&history, "b")), vec![(1, COMPLETED)]);
    let c = rows_of(&history, "c");
    assert_eq!(attempts(&c), vec![(1, COMPLETED)]);
    // The recorded output of the last skipped step was the input of the first one that ran
    assert_eq!(c[0].input_value(), Some(json!({"seeded": "b"})));
    let finished = execution(&storage, &ctx, &id).await;
    assert_eq!(
        finished.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    assert_eq!(finished.output_value(), Some(json!({"ran": "c"})));
}

#[tokio::test]
async fn a_completed_signal_and_wait_are_skipped_not_waited_for() {
    let storage = in_memory_storage().await;
    let steps = vec![
        step_of(
            "w",
            StepType::StepTypeWait,
            json!({"duration_ms": 3_600_000}),
        ),
        step_of("s", StepType::StepTypeSignal, json!({"signal_name": "go"})),
        task("t", json!({"ran": "t"})),
    ];
    let (ctx, id) = setup(&storage, steps, json!({"n": 1})).await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::completed("w", json!({"n": 1}), json!({"n": 1})),
            Row::completed("s", json!({"n": 1}), json!({"n": 1, "approved": true})),
        ],
    )
    .await;

    // Running either step would wait an hour (the signal never comes): the guard fails the test
    resume(&storage, &ctx, &id).await.unwrap();

    let history = history(&storage, &ctx, &id).await;
    assert_eq!(history.len(), 3);
    // The payload the signal step consumed before the crash reaches the next step
    assert_eq!(
        rows_of(&history, "t")[0].input_value(),
        Some(json!({"n": 1, "approved": true}))
    );
}

#[tokio::test]
async fn a_running_wait_restarts_its_full_duration() {
    let storage = in_memory_storage().await;
    let steps = vec![step_of(
        "w",
        StepType::StepTypeWait,
        json!({"duration_ms": 5_000}),
    )];
    let (ctx, id) = setup(&storage, steps, json!({"n": 1})).await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![Row::running("w", json!({"n": 1}))],
    )
    .await;
    let started = Instant::now();

    run_in_virtual_time(executor(&storage).execute_from_state(&ctx, &id))
        .await
        .unwrap();

    // Not shortened by the time the crashed attempt had already waited
    assert!(started.elapsed() >= Duration::from_millis(5_000));
    let history = history(&storage, &ctx, &id).await;
    assert_eq!(
        attempts(&rows_of(&history, "w")),
        vec![(1, CANCELLED), (2, COMPLETED)]
    );
}

// ---------------------------------------------------------------------------------------
// Interrupted attempts
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_running_row_is_cancelled_and_the_next_attempt_completes() {
    let storage = in_memory_storage().await;
    let (ctx, id) = setup(
        &storage,
        vec![task("a", json!({"ran": "a"}))],
        json!({"n": 1}),
    )
    .await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![Row::running("a", json!({"n": 1}))],
    )
    .await;

    resume(&storage, &ctx, &id).await.unwrap();

    let history = history(&storage, &ctx, &id).await;
    let a = rows_of(&history, "a");
    assert_eq!(attempts(&a), vec![(1, CANCELLED), (2, COMPLETED)]);
    assert_eq!(a[0].error, "interrupted; superseded by attempt 2");
    assert_eq!(a[1].output_value(), Some(json!({"ran": "a"})));
}

#[tokio::test]
async fn a_failed_step_in_the_history_runs_again_as_the_next_attempt() {
    let storage = in_memory_storage().await;
    let mut step = task("a", json!({"ran": "a"}));
    step.retry = Some(retry(3));
    let (ctx, id) = setup(&storage, vec![step], json!({"n": 1})).await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![Row::failed("a", json!({"n": 1}), "boom")],
    )
    .await;

    resume(&storage, &ctx, &id).await.unwrap();

    let history = history(&storage, &ctx, &id).await;
    assert_eq!(
        attempts(&rows_of(&history, "a")),
        vec![(1, FAILED), (2, COMPLETED)]
    );
}

#[tokio::test]
async fn an_interrupted_attempt_counts_against_max_attempts() {
    let storage = in_memory_storage().await;
    let mut step = step_of(
        "a",
        StepType::StepTypeTask,
        json!({"action": "fail", "error": "nope"}),
    );
    step.retry = Some(retry(3));
    let (ctx, id) = setup(&storage, vec![step], json!({"n": 1})).await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::failed("a", json!({"n": 1}), "boom"),
            Row::running("a", json!({"n": 1})).attempt(2),
        ],
    )
    .await;

    run_in_virtual_time(executor(&storage).execute_from_state(&ctx, &id))
        .await
        .unwrap();

    // One attempt of the three was left: attempt 3 fails the step, there is no attempt 4
    let history = history(&storage, &ctx, &id).await;
    let a = rows_of(&history, "a");
    assert_eq!(attempts(&a), vec![(1, FAILED), (2, CANCELLED), (3, FAILED)]);
    assert_eq!(a[1].error, "interrupted; superseded by attempt 3");
    let finished = execution(&storage, &ctx, &id).await;
    assert_eq!(
        finished.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
}

#[tokio::test]
async fn a_crash_on_the_last_allowed_attempt_still_leaves_one_attempt() {
    let storage = in_memory_storage().await;
    let mut step = task("a", json!({"ran": "a"}));
    step.retry = Some(retry(2));
    let (ctx, id) = setup(&storage, vec![step], json!({"n": 1})).await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::failed("a", json!({"n": 1}), "boom"),
            Row::running("a", json!({"n": 1})).attempt(2),
        ],
    )
    .await;

    resume(&storage, &ctx, &id).await.unwrap();

    let history = history(&storage, &ctx, &id).await;
    assert_eq!(
        attempts(&rows_of(&history, "a")),
        vec![(1, FAILED), (2, CANCELLED), (3, COMPLETED)]
    );
}

// ---------------------------------------------------------------------------------------
// Parallel, map and choice steps
// ---------------------------------------------------------------------------------------

fn branch(id: &str) -> Value {
    json!({"id": id, "action": "succeed", "output": {"ran": id}})
}

fn parallel_abc() -> Step {
    step_of(
        "p",
        StepType::StepTypeParallel,
        json!({"branches": [branch("a"), branch("b"), branch("c")]}),
    )
}

#[tokio::test]
async fn an_unfinished_parallel_step_reruns_only_its_unfinished_branches() {
    let storage = in_memory_storage().await;
    let (ctx, id) = setup(&storage, vec![parallel_abc()], json!({"n": 1})).await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::running("p", json!({"n": 1})),
            Row::completed("a", json!({"n": 1}), json!({"seeded": true})),
        ],
    )
    .await;

    resume(&storage, &ctx, &id).await.unwrap();

    let history = history(&storage, &ctx, &id).await;
    assert_eq!(
        attempts(&rows_of(&history, "p")),
        vec![(1, CANCELLED), (2, COMPLETED)]
    );
    assert_eq!(attempts(&rows_of(&history, "a")), vec![(1, COMPLETED)]);
    assert_eq!(attempts(&rows_of(&history, "b")), vec![(1, COMPLETED)]);
    assert_eq!(attempts(&rows_of(&history, "c")), vec![(1, COMPLETED)]);
    let finished = execution(&storage, &ctx, &id).await;
    assert_eq!(
        finished.output_value(),
        Some(json!({"branches": [{"seeded": true}, {"ran": "b"}, {"ran": "c"}]}))
    );
}

#[tokio::test]
async fn a_completed_parallel_step_skips_all_its_branches() {
    let storage = in_memory_storage().await;
    let (ctx, id) = setup(&storage, vec![parallel_abc()], json!({"n": 1})).await;
    let recorded = json!({"branches": [{"seeded": 1}, {"seeded": 2}, {"seeded": 3}]});
    seed(
        &storage,
        &ctx,
        &id,
        vec![Row::completed("p", json!({"n": 1}), recorded.clone())],
    )
    .await;

    resume(&storage, &ctx, &id).await.unwrap();

    assert_eq!(history(&storage, &ctx, &id).await.len(), 1);
    assert_eq!(
        execution(&storage, &ctx, &id).await.output_value(),
        Some(recorded)
    );
}

#[tokio::test]
async fn an_unfinished_map_step_reuses_its_completed_items_in_any_order() {
    let storage = in_memory_storage().await;
    let map = step_of(
        "m",
        StepType::StepTypeMap,
        json!({"items": [10, 20, 30], "iterator": {"action": "succeed"}}),
    );
    let (ctx, id) = setup(&storage, vec![map], json!({"n": 1})).await;
    // Items 0 and 2 finished; item 1 did not (finished out of order)
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::running("m", json!({"n": 1})),
            Row::completed("m-item-2", json!(30), json!({"seeded": 2})),
            Row::completed("m-item-0", json!(10), json!({"seeded": 0})),
        ],
    )
    .await;

    resume(&storage, &ctx, &id).await.unwrap();

    let history = history(&storage, &ctx, &id).await;
    assert_eq!(
        attempts(&rows_of(&history, "m")),
        vec![(1, CANCELLED), (2, COMPLETED)]
    );
    for item in ["m-item-0", "m-item-1", "m-item-2"] {
        assert_eq!(
            attempts(&rows_of(&history, item)),
            vec![(1, COMPLETED)],
            "{item}"
        );
    }
    // Item order is the definition's, whatever the order they finished in
    let finished = execution(&storage, &ctx, &id).await;
    assert_eq!(
        finished.output_value(),
        Some(json!([
            {"seeded": 0},
            {"step_id": "m-item-1", "action": "succeed", "input_received": 20},
            {"seeded": 2}
        ]))
    );
}

#[tokio::test]
async fn a_skipped_choice_reads_its_decision_from_the_log() {
    let storage = in_memory_storage().await;
    let choice = step_of(
        "c",
        StepType::StepTypeChoice,
        json!({"choices": [{"variable": "$.x", "operator": "equals", "value": 1, "next": "b"}]}),
    );
    let steps = vec![
        task("a", json!({"x": 1})),
        choice,
        task("z", json!({"ran": "z"})),
        task("b", json!({"ran": "b"})),
    ];
    let (ctx, id) = setup(&storage, steps, json!({})).await;
    // The recorded decision (z) differs from what the config would pick for this input (b),
    // which tells a decision read from the log from one computed again
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::completed("a", json!({}), json!({"x": 1})),
            Row::completed(
                "c",
                json!({"x": 1}),
                json!({"choice_taken": "z", "condition": "default"}),
            ),
        ],
    )
    .await;

    resume(&storage, &ctx, &id).await.unwrap();

    let history = history(&storage, &ctx, &id).await;
    assert_eq!(attempts(&rows_of(&history, "a")), vec![(1, COMPLETED)]);
    assert_eq!(attempts(&rows_of(&history, "c")), vec![(1, COMPLETED)]);
    assert_eq!(attempts(&rows_of(&history, "z")), vec![(1, COMPLETED)]);
    assert!(rows_of(&history, "b").is_empty());
    let finished = execution(&storage, &ctx, &id).await;
    assert_eq!(finished.output_value(), Some(json!({"ran": "z"})));
}

// ---------------------------------------------------------------------------------------
// The replay guard, history reads, failures
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_recorded_input_that_differs_reruns_the_step_with_a_warning() {
    let storage = in_memory_storage().await;
    let (ctx, id) = setup(
        &storage,
        vec![task("a", json!({"ran": "a"}))],
        json!({"n": 1}),
    )
    .await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![Row::completed(
            "a",
            json!({"n": 999}),
            json!({"seeded": true}),
        )],
    )
    .await;

    let (resumed, warnings) = WarnLog::capture(resume(&storage, &ctx, &id)).await;

    resumed.unwrap();
    let history = history(&storage, &ctx, &id).await;
    assert_eq!(
        attempts(&rows_of(&history, "a")),
        vec![(1, COMPLETED), (2, COMPLETED)]
    );
    assert_eq!(
        execution(&storage, &ctx, &id).await.output_value(),
        Some(json!({"ran": "a"}))
    );
    assert!(
        warnings
            .iter()
            .any(|line| line.contains("step_id=a") && line.contains("differs")),
        "no replay-guard warning in {warnings:?}"
    );
}

#[tokio::test]
async fn a_resume_reads_the_history_once() {
    let storage = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = storage.clone();
    let choice = step_of(
        "c",
        StepType::StepTypeChoice,
        json!({"choices": [{"variable": "$.x", "operator": "equals", "value": 1, "next": "b"}]}),
    );
    // Branch ids must not repeat a step id (`validate_definition`)
    let parallel = step_of(
        "p",
        StepType::StepTypeParallel,
        json!({"branches": [branch("pa"), branch("pb")]}),
    );
    let steps = vec![
        task("a", json!({"x": 1})),
        choice,
        parallel,
        task("b", json!({"ran": "b"})),
    ];
    let (ctx, id) = setup(&dynamic, steps, json!({})).await;
    seed(
        &dynamic,
        &ctx,
        &id,
        vec![
            Row::completed("a", json!({}), json!({"x": 1})),
            Row::completed("c", json!({"x": 1}), json!({"choice_taken": "b"})),
        ],
    )
    .await;
    let before = storage.history_reads();

    resume(&dynamic, &ctx, &id).await.unwrap();

    assert_eq!(storage.history_reads() - before, 1);
}

#[tokio::test]
async fn a_new_execution_reads_no_history() {
    let storage = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = storage.clone();
    let (ctx, _) = setup(&dynamic, vec![task("a", json!({"ran": "a"}))], json!({})).await;

    executor(&dynamic)
        .start_execution(&ctx, "wf", "1.0", json!({}))
        .await
        .unwrap();

    assert_eq!(storage.history_reads(), 0);
}

#[tokio::test]
async fn an_unreadable_history_fails_the_resume_and_runs_nothing() {
    let storage = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = storage.clone();
    let (ctx, id) = setup(
        &dynamic,
        vec![task("a", json!({"ran": "a"}))],
        json!({"n": 1}),
    )
    .await;
    storage.fail_history.store(true, Ordering::SeqCst);

    let error = resume(&dynamic, &ctx, &id).await.unwrap_err();

    match error {
        WorkflowError::Storage(message) => {
            assert!(
                message.contains(&id),
                "the error names the execution: {message}"
            );
            assert!(message.contains("injected history failure"), "{message}");
        }
        other => panic!("expected a Storage error, got {other:?}"),
    }
    // Nothing started over from step 0
    assert!(full_history(&storage.inner, &ctx, &id)
        .await
        .unwrap()
        .is_empty());
    let unfinished = execution(&dynamic, &ctx, &id).await;
    assert_eq!(
        unfinished.execution_status(),
        ExecutionStatus::ExecutionStatusRunning
    );
}

#[tokio::test]
async fn another_tenant_cannot_resume_or_read_the_history_of_an_execution() {
    let storage = in_memory_storage().await;
    let (ctx, id) = setup(
        &storage,
        vec![task("a", json!({"ran": "a"}))],
        json!({"n": 1}),
    )
    .await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![Row::completed(
            "a",
            json!({"n": 1}),
            json!({"seeded": true}),
        )],
    )
    .await;
    let foreign = RequestContext::new_without_auth("tenant-b".into(), "ns".into());

    let resumed = resume(&storage, &foreign, &id).await;
    let loaded = ResumeLog::load(storage.as_ref(), &foreign, &id).await;

    assert!(
        matches!(resumed, Err(WorkflowError::NotFound(_))),
        "{resumed:?}"
    );
    assert!(matches!(loaded, Err(WorkflowError::NotFound(_))));
    // The owner's history is untouched and its execution unfinished
    assert_eq!(history(&storage, &ctx, &id).await.len(), 1);
    let unfinished = execution(&storage, &ctx, &id).await;
    assert_eq!(
        unfinished.execution_status(),
        ExecutionStatus::ExecutionStatusRunning
    );
}

// ---------------------------------------------------------------------------------------
// Heartbeat
// ---------------------------------------------------------------------------------------

fn heartbeat_of(node: &str, clock: Arc<ManualClock>) -> ExecutionHeartbeat {
    ExecutionHeartbeat::new(node, clock).with_interval(Duration::from_secs(1))
}

#[tokio::test]
async fn the_executor_heartbeats_while_the_steps_run() {
    let storage = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = storage.clone();
    let steps = vec![step_of(
        "w",
        StepType::StepTypeWait,
        json!({"duration_ms": 10_000}),
    )];
    let (ctx, id) = setup(&dynamic, steps, json!({})).await;
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

    run_in_virtual_time(
        executor(&dynamic).execute_from_state_with_heartbeat(&ctx, &id, &heartbeat),
    )
    .await
    .unwrap();

    // One beat per second of the ten-second wait
    assert!(
        storage.heartbeats() >= 9,
        "only {} heartbeats",
        storage.heartbeats()
    );
    let finished = execution(&dynamic, &ctx, &id).await;
    assert_eq!(
        finished.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
}

#[tokio::test]
async fn dropping_the_execution_stops_its_heartbeat() {
    let storage = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = storage.clone();
    let steps = vec![step_of(
        "w",
        StepType::StepTypeWait,
        json!({"duration_ms": 3_600_000}),
    )];
    let (ctx, id) = setup(&dynamic, steps, json!({})).await;
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

    run_in_virtual_time(async {
        let baseline = settled_task_count().await;
        let executor = executor(&dynamic);
        let mut run = Box::pin(executor.execute_from_state_with_heartbeat(&ctx, &id, &heartbeat));
        while storage.heartbeats() < 2 {
            tokio::select! {
                biased;
                finished = &mut run => panic!("the execution ended: {finished:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
        drop(run);
        let beats_when_dropped = storage.heartbeats();

        // Ten more seconds of virtual time bring no further heartbeat, and no task is left
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(storage.heartbeats(), beats_when_dropped);
        assert!(
            settled_task_count().await <= baseline,
            "a task outlived the execution"
        );
    })
    .await;

    // The interrupted wait is left RUNNING: the footprint of a crash, which a resume closes
    let history = history(&dynamic, &ctx, &id).await;
    assert_eq!(attempts(&rows_of(&history, "w")), vec![(1, RUNNING)]);
}

#[tokio::test]
async fn a_node_that_does_not_own_the_execution_stops_before_its_first_step() {
    let storage = in_memory_storage().await;
    let steps = vec![
        task("a", json!({"ran": "a"})),
        step_of("w", StepType::StepTypeWait, json!({"duration_ms": 60_000})),
        task("c", json!({"ran": "c"})),
    ];
    // Another node owns the execution, as after a takeover this node did not notice
    let (ctx, id) = setup_owned_by(&storage, steps, json!({}), "node-b").await;
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

    let result = run_in_virtual_time(
        executor(&storage).execute_from_state_with_heartbeat(&ctx, &id, &heartbeat),
    )
    .await;

    // The ownership proof (the first beat) refuses it before any row is written
    assert!(
        matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
        "{result:?}"
    );
    assert!(
        history(&storage, &ctx, &id).await.is_empty(),
        "a step ran without the claim"
    );
    let unfinished = execution(&storage, &ctx, &id).await;
    assert_eq!(
        unfinished.execution_status(),
        ExecutionStatus::ExecutionStatusRunning
    );
    assert_eq!(unfinished.node_id, "node-b");
}

#[tokio::test]
async fn the_first_beat_happens_before_the_first_step() {
    let storage = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = storage.clone();
    let (ctx, id) = setup(&dynamic, vec![task("a", json!({"ran": "a"}))], json!({})).await;
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

    run_in_virtual_time(
        executor(&dynamic).execute_from_state_with_heartbeat(&ctx, &id, &heartbeat),
    )
    .await
    .unwrap();

    // Exactly one beat (the proof) was done when the first step row was created
    assert_eq!(storage.heartbeats_at_first_step.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_claim_lost_during_the_run_stops_it_between_steps() {
    let probe = Probe::over(in_memory_storage().await);
    // The second beat (one interval in, during the wait) finds the execution released
    probe.lose_claim_at_beat.store(2, Ordering::SeqCst);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let steps = vec![
        task("a", json!({"ran": "a"})),
        step_of("w", StepType::StepTypeWait, json!({"duration_ms": 60_000})),
        task("c", json!({"ran": "c"})),
    ];
    let (ctx, id) = setup(&dynamic, steps, json!({})).await;
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

    let result = run_in_virtual_time(
        executor(&dynamic).execute_from_state_with_heartbeat(&ctx, &id, &heartbeat),
    )
    .await;

    assert!(
        matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
        "{result:?}"
    );
    let history = history(&dynamic, &ctx, &id).await;
    assert_eq!(attempts(&rows_of(&history, "a")), vec![(1, COMPLETED)]);
    assert_eq!(attempts(&rows_of(&history, "w")), vec![(1, RUNNING)]);
    assert!(
        rows_of(&history, "c").is_empty(),
        "a step ran after the claim was lost"
    );
    let unfinished = execution(&dynamic, &ctx, &id).await;
    assert_eq!(
        unfinished.execution_status(),
        ExecutionStatus::ExecutionStatusRunning
    );
}

#[tokio::test]
async fn a_claim_lost_during_a_parallel_step_aborts_its_branches() {
    let probe = Probe::over(in_memory_storage().await);
    probe.lose_claim_at_beat.store(2, Ordering::SeqCst);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let slow = |id: &str| json!({"id": id, "action": "succeed", "delay_ms": 3_600_000});
    let parallel = step_of(
        "p",
        StepType::StepTypeParallel,
        json!({"branches": [slow("slow-a"), slow("slow-b")]}),
    );
    let (ctx, id) = setup(&dynamic, vec![parallel], json!({})).await;
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

    let result = run_in_virtual_time(async {
        let baseline = settled_task_count().await;
        let result = executor(&dynamic)
            .execute_from_state_with_heartbeat(&ctx, &id, &heartbeat)
            .await;
        // The branches are polled inside the run's future (no spawned task): they were dropped
        // with it and none is left to write a row
        let aborted = wait_until(HANG_GUARD, || async { alive_tasks() <= baseline }).await;
        (result, aborted)
    })
    .await;

    let (result, aborted) = result;
    match result {
        Err(WorkflowError::ConcurrentUpdate(message)) => {
            assert!(
                message.contains(CRASHED_NODE),
                "names the node that lost it: {message}"
            )
        }
        other => panic!("expected ConcurrentUpdate, got {other:?}"),
    }
    assert!(aborted, "the branch tasks outlived the run");
    let history = history(&dynamic, &ctx, &id).await;
    assert_eq!(attempts(&rows_of(&history, "p")), vec![(1, RUNNING)]);
    assert!(
        rows_of(&history, "slow-a").is_empty() && rows_of(&history, "slow-b").is_empty(),
        "a branch wrote a row after the claim was lost: {history:?}"
    );
}

#[tokio::test]
async fn a_lost_claim_at_start_names_the_execution() {
    let probe = Probe::over(in_memory_storage().await);
    probe.lose_claim_at_beat.store(1, Ordering::SeqCst);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let ctx = RequestContext::new_without_auth("tenant-a".into(), "ns".into());
    let definition = make_workflow_definition("wf", "Workflow", "1.0", vec![task("a", json!({}))]);
    dynamic.save_definition(&ctx, &definition).await.unwrap();
    let heartbeat = heartbeat_of("node-x", Arc::new(ManualClock::new()));

    let result = executor(&dynamic)
        .start_execution_with_heartbeat(&ctx, "wf", "1.0", json!({}), HashMap::new(), &heartbeat)
        .await;

    // The start returned no id, so the error must carry the execution it is about
    let started = dynamic
        .list_executions_by_status(
            &ctx,
            vec![ExecutionStatus::ExecutionStatusRunning],
            None,
            None,
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items;
    assert_eq!(started.len(), 1);
    match result {
        Err(WorkflowError::ConcurrentUpdate(message)) => {
            assert!(message.contains(&started[0].execution_id), "{message}")
        }
        other => panic!("expected ConcurrentUpdate, got {other:?}"),
    }
}

#[tokio::test]
async fn of_two_nodes_resuming_one_execution_only_the_owner_runs_it() {
    let storage = in_memory_storage().await;
    let steps = vec![
        task("a", json!({"ran": "a"})),
        task("b", json!({"ran": "b"})),
    ];
    let (ctx, id) = setup(&storage, steps, json!({})).await;
    let owner = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));
    let rival = heartbeat_of("node-b", Arc::new(ManualClock::new()));

    let executor = executor(&storage);
    let (first, second) = tokio::time::timeout(HANG_GUARD, async {
        tokio::join!(
            executor.execute_from_state_with_heartbeat(&ctx, &id, &owner),
            executor.execute_from_state_with_heartbeat(&ctx, &id, &rival),
        )
    })
    .await
    .expect("the resumes hung");

    first.unwrap();
    assert!(
        matches!(second, Err(WorkflowError::ConcurrentUpdate(_))),
        "{second:?}"
    );
    // One set of rows, written by the owner alone
    let history = history(&storage, &ctx, &id).await;
    assert_eq!(attempts(&rows_of(&history, "a")), vec![(1, COMPLETED)]);
    assert_eq!(attempts(&rows_of(&history, "b")), vec![(1, COMPLETED)]);
    assert_eq!(history.len(), 2);
    let finished = execution(&storage, &ctx, &id).await;
    assert_eq!(
        finished.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
}

#[tokio::test]
async fn a_failed_heartbeat_is_logged_and_retried_without_killing_the_run() {
    let clock = Arc::new(ManualClock::new());
    let probe = Probe {
        clock: Some(clock.clone()),
        ..Arc::into_inner(Probe::over(in_memory_storage().await)).unwrap()
    };
    probe.fail_heartbeat.store(true, Ordering::SeqCst);
    let storage = Arc::new(probe);
    let dynamic: Arc<dyn WorkflowStorage> = storage.clone();
    let steps = vec![step_of(
        "w",
        StepType::StepTypeWait,
        json!({"duration_ms": 3_000}),
    )];
    let (ctx, id) = setup(&dynamic, steps, json!({})).await;
    let heartbeat = heartbeat_of(CRASHED_NODE, clock);

    let (result, warnings) = WarnLog::capture(run_in_virtual_time(
        executor(&dynamic).execute_from_state_with_heartbeat(&ctx, &id, &heartbeat),
    ))
    .await;

    result.unwrap();
    assert!(storage.heartbeats() >= 2);
    let finished = execution(&dynamic, &ctx, &id).await;
    assert_eq!(
        finished.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    // Each warning carries the scope and how long the execution has been silent
    let beat_warnings: Vec<_> = warnings
        .iter()
        .filter(|l| l.contains("Heartbeat failed"))
        .collect();
    assert!(beat_warnings.len() >= 2, "{warnings:?}");
    assert!(
        beat_warnings[0].contains("tenant_id=tenant-a"),
        "{beat_warnings:?}"
    );
    assert!(
        beat_warnings[0].contains("namespace=ns"),
        "{beat_warnings:?}"
    );
    assert!(
        beat_warnings[0].contains(&format!("execution_id={id}")),
        "{beat_warnings:?}"
    );
    assert!(
        beat_warnings[0].contains("silent_ms=10000"),
        "{beat_warnings:?}"
    );
    assert!(
        beat_warnings[1].contains("silent_ms=20000"),
        "{beat_warnings:?}"
    );
}

#[tokio::test]
async fn an_execution_started_with_a_heartbeat_is_owned_by_its_node() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("tenant-a".into(), "ns".into());
    let definition = make_workflow_definition(
        "wf",
        "Workflow",
        "1.0",
        vec![task("a", json!({"ran": "a"}))],
    );
    storage.save_definition(&ctx, &definition).await.unwrap();
    let heartbeat = heartbeat_of("node-x", Arc::new(ManualClock::new()));

    let id = executor(&storage)
        .start_execution_with_heartbeat(&ctx, "wf", "1.0", json!({}), HashMap::new(), &heartbeat)
        .await
        .unwrap();

    let finished = execution(&storage, &ctx, &id).await;
    assert_eq!(finished.node_id, "node-x");
    assert_eq!(
        finished.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
}

// ---------------------------------------------------------------------------------------
// Graceful shutdown
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_released_execution_is_claimed_at_once_and_resumed_by_the_new_owner() {
    let storage = in_memory_storage().await;
    let (ctx, id) = setup(
        &storage,
        vec![
            task("a", json!({"ran": "a"})),
            task("b", json!({"ran": "b"})),
        ],
        json!({"n": 1}),
    )
    .await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::completed("a", json!({"n": 1}), json!({"seeded": true})),
            Row::running("b", json!({"seeded": true})),
        ],
    )
    .await;

    // Graceful shutdown of the first node
    assert_eq!(
        storage.release_ownership(&ctx, CRASHED_NODE).await.unwrap(),
        1
    );

    // A second node finds it stale under any threshold, claims it and resumes it
    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    let stale = storage
        .list_stale_executions(
            &recovery,
            Some(("tenant-a", "ns")),
            3_600,
            vec![ExecutionStatus::ExecutionStatusRunning],
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items;
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].1.execution_id, id);
    let resume = ClaimDecision::Resume {
        expected_attempts: 0,
        retry_delay_secs: 60,
    };
    storage
        .claim_stale_execution(&stale[0].0, &id, "node-b", 3_600, resume)
        .await
        .unwrap();
    let heartbeat = heartbeat_of("node-b", Arc::new(ManualClock::new()));
    executor(&storage)
        .execute_from_state_with_heartbeat(&stale[0].0, &id, &heartbeat)
        .await
        .unwrap();

    let history = history(&storage, &ctx, &id).await;
    assert_eq!(attempts(&rows_of(&history, "a")), vec![(1, COMPLETED)]);
    assert_eq!(
        attempts(&rows_of(&history, "b")),
        vec![(1, CANCELLED), (2, COMPLETED)]
    );
    let finished = execution(&storage, &ctx, &id).await;
    assert_eq!(
        finished.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    assert_eq!(finished.node_id, "node-b");
}

// ---------------------------------------------------------------------------------------
// Write fencing
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_final_execution_is_refused_by_both_resumes_and_left_untouched() {
    for final_status in [
        ExecutionStatus::ExecutionStatusCompleted,
        ExecutionStatus::ExecutionStatusFailed,
        ExecutionStatus::ExecutionStatusCancelled,
    ] {
        let storage = in_memory_storage().await;
        let (ctx, id) = setup(&storage, vec![task("a", json!({"ran": "a"}))], json!({})).await;
        storage
            .update_execution_status(&ctx, &id, final_status.clone())
            .await
            .unwrap();
        let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

        let plain = resume(&storage, &ctx, &id).await;
        let beating = executor(&storage)
            .execute_from_state_with_heartbeat(&ctx, &id, &heartbeat)
            .await;

        for refused in [plain, beating] {
            match refused {
                Err(WorkflowError::Execution(message)) => {
                    assert!(message.contains(&id), "{message}");
                    assert!(message.contains(final_status.as_sql_str()), "{message}");
                }
                other => panic!("{final_status:?}: expected an Execution error, got {other:?}"),
            }
        }
        assert!(
            history(&storage, &ctx, &id).await.is_empty(),
            "{final_status:?}: a step ran"
        );
        let untouched = execution(&storage, &ctx, &id).await;
        assert_eq!(untouched.execution_status(), final_status);
    }
}

#[tokio::test]
async fn a_zombies_late_completion_of_a_superseded_step_is_refused() {
    let storage = in_memory_storage().await;
    let (ctx, id) = setup(
        &storage,
        vec![task("a", json!({"ran": "a"}))],
        json!({"n": 1}),
    )
    .await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![Row::running("a", json!({"n": 1}))],
    )
    .await;
    let zombie_row = history(&storage, &ctx, &id).await[0]
        .step_execution_id
        .clone();
    resume(&storage, &ctx, &id).await.unwrap();

    // The crashed node was only slow: it now reports its attempt as completed
    let late = storage
        .complete_step_execution(
            &ctx,
            &zombie_row,
            COMPLETED,
            Some(json!({"zombie": true})),
            None,
        )
        .await;

    assert!(
        matches!(late, Err(WorkflowError::ConcurrentUpdate(_))),
        "{late:?}"
    );
    let history = history(&storage, &ctx, &id).await;
    assert_eq!(
        attempts(&rows_of(&history, "a")),
        vec![(1, CANCELLED), (2, COMPLETED)]
    );
    let superseded = &rows_of(&history, "a")[0];
    assert_eq!(superseded.error, "interrupted; superseded by attempt 2");
    assert!(
        superseded.output_value().is_none(),
        "the zombie's output was written"
    );
}

#[tokio::test]
async fn a_refused_close_of_an_interrupted_row_leaves_it_as_it_is_and_the_resume_goes_on() {
    let probe = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let (ctx, id) = setup(
        &dynamic,
        vec![task("a", json!({"ran": "a"}))],
        json!({"n": 1}),
    )
    .await;
    seed(
        &dynamic,
        &ctx,
        &id,
        vec![Row::running("a", json!({"n": 1}))],
    )
    .await;
    // The row looked RUNNING when the history was read; it is completed before the close
    probe.finish_before_close.store(true, Ordering::SeqCst);

    resume(&dynamic, &ctx, &id).await.unwrap();

    // Never overwritten: the row keeps the completion that beat the close, and the step ran
    // again as the next attempt
    let history = history(&dynamic, &ctx, &id).await;
    assert_eq!(
        attempts(&rows_of(&history, "a")),
        vec![(1, COMPLETED), (2, COMPLETED)]
    );
    assert_eq!(
        rows_of(&history, "a")[0].output_value(),
        Some(json!({"finished": "late"}))
    );
    let finished = execution(&dynamic, &ctx, &id).await;
    assert_eq!(
        finished.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
}

#[tokio::test]
async fn the_final_write_of_a_run_cannot_overwrite_a_cancelled_execution() {
    let probe = Probe::over(in_memory_storage().await);
    // A cancel lands while the run is finishing, before it records its output
    probe.cancel_before_output.store(true, Ordering::SeqCst);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let (ctx, id) = setup(&dynamic, vec![task("a", json!({"ran": "a"}))], json!({})).await;

    let result = resume(&dynamic, &ctx, &id).await;

    assert!(
        matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
        "{result:?}"
    );
    let cancelled = execution(&dynamic, &ctx, &id).await;
    assert_eq!(
        cancelled.execution_status(),
        ExecutionStatus::ExecutionStatusCancelled
    );
    assert!(
        cancelled.output_value().is_none(),
        "the run's output replaced the cancelled state"
    );
}

// ---------------------------------------------------------------------------------------
// Definition validation
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn definitions_with_repeated_ids_are_refused_on_save() {
    let storage = in_memory_storage().await;
    let ctx = RequestContext::new_without_auth("tenant-a".into(), "ns".into());
    let map = |items: usize| {
        step_of(
            "m",
            StepType::StepTypeMap,
            json!({"items": vec![1; items], "iterator": {"action": "succeed"}}),
        )
    };
    let invalid = [
        (
            "duplicate step ids",
            vec![task("a", json!({})), task("a", json!({}))],
        ),
        (
            "duplicate branch ids",
            vec![step_of(
                "p",
                StepType::StepTypeParallel,
                json!({"branches": [branch("x"), branch("x")]}),
            )],
        ),
        (
            "a branch named like a step",
            vec![
                task("x", json!({})),
                step_of(
                    "p",
                    StepType::StepTypeParallel,
                    json!({"branches": [branch("x")]}),
                ),
            ],
        ),
        (
            "a step named like a map item",
            vec![map(2), task("m-item-1", json!({}))],
        ),
        (
            "a branch named like a map item",
            vec![
                map(2),
                step_of(
                    "p",
                    StepType::StepTypeParallel,
                    json!({"branches": [branch("m-item-0")]}),
                ),
            ],
        ),
    ];
    for (what, steps) in invalid {
        let definition = make_workflow_definition("wf", "Workflow", "1.0", steps);
        let saved = storage.save_definition(&ctx, &definition).await;
        match saved {
            Err(WorkflowError::InvalidDefinition(message)) => {
                assert!(message.contains("share one namespace"), "{what}: {message}")
            }
            other => panic!("{what}: expected InvalidDefinition, got {other:?}"),
        }
    }
    assert!(storage
        .list_definitions(&ctx, None, CursorPageRequest::first(100))
        .await
        .unwrap()
        .items
        .is_empty());

    // A near miss is fine: a step named like an item index the map does not have
    let fine = vec![map(2), task("m-item-2", json!({}))];
    storage
        .save_definition(
            &ctx,
            &make_workflow_definition("wf", "Workflow", "1.0", fine),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_stored_step_wider_than_the_limit_is_refused_when_an_execution_starts_or_resumes() {
    let probe = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let (ctx, id) = setup(&dynamic, vec![task("a", json!({}))], json!({})).await;
    let wide = |step_type, config| {
        make_workflow_definition(
            "wf",
            "Workflow",
            "1.0",
            vec![step_of("wide", step_type, config)],
        )
    };
    let branches: Vec<_> = (0..=MAX_STEP_WIDTH)
        .map(|i| json!({"id": format!("b{i}")}))
        .collect();
    let items = json!({"items": vec![1; MAX_STEP_WIDTH + 1], "iterator": {"action": "succeed"}});
    for definition in [
        wide(StepType::StepTypeParallel, json!({ "branches": branches })),
        wide(StepType::StepTypeMap, items),
    ] {
        // Stored by an older build: it never went through `save_definition`
        *probe.definition_override.lock().unwrap() = Some(definition);

        let started = executor(&dynamic)
            .start_execution(&ctx, "wf", "1.0", json!({}))
            .await;
        let resumed = resume(&dynamic, &ctx, &id).await;

        for refused in [started.map(|_| ()), resumed] {
            match refused {
                Err(WorkflowError::InvalidDefinition(message)) => {
                    assert!(message.contains("'wide'"), "{message}")
                }
                other => panic!("expected InvalidDefinition, got {other:?}"),
            }
        }
    }
    // Nothing ran
    assert!(history(&dynamic, &ctx, &id).await.is_empty());
}

#[tokio::test]
async fn the_heartbeat_ticks_on_its_own_task_while_the_run_future_is_not_polled() {
    let probe = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let steps = vec![step_of(
        "w",
        StepType::StepTypeWait,
        json!({"duration_ms": 3_600_000}),
    )];
    let (ctx, id) = setup(&dynamic, steps, json!({})).await;
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

    run_in_virtual_time(async {
        let executor = executor(&dynamic);
        let mut run = Box::pin(executor.execute_from_state_with_heartbeat(&ctx, &id, &heartbeat));
        drive_until_the_tasks_wait(&mut run, &dynamic, &ctx, &id).await;
        let beats = probe.heartbeats();

        // The run future stands for a branch that never yields: it is not polled again. Only
        // the clock moves, and the heartbeat, a task of its own, keeps beating
        for round in 1..=3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            for _ in 0..200_000 {
                if probe.heartbeats() >= beats + round {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(
                probe.heartbeats(),
                beats + round,
                "no beat in round {round}"
            );
        }
        drop(run);
    })
    .await;
}

#[tokio::test]
async fn a_claim_lost_while_the_run_is_not_polled_stops_it_at_its_next_poll() {
    let probe = Probe::over(in_memory_storage().await);
    // The proof is beat 1; the first beat of the heartbeat task (beat 2) finds the claim gone
    probe.lose_claim_at_beat.store(2, Ordering::SeqCst);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let steps = vec![step_of(
        "w",
        StepType::StepTypeWait,
        json!({"duration_ms": 3_600_000}),
    )];
    let (ctx, id) = setup(&dynamic, steps, json!({})).await;
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new()));

    let result = run_in_virtual_time(async {
        let baseline = settled_task_count().await;
        let executor = executor(&dynamic);
        let mut run = Box::pin(executor.execute_from_state_with_heartbeat(&ctx, &id, &heartbeat));
        drive_until_the_tasks_wait(&mut run, &dynamic, &ctx, &id).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..200_000 {
            if probe.heartbeats() >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(probe.heartbeats(), 2, "the heartbeat task did not beat");

        // The run learns of it at its next poll, through the channel of the heartbeat task
        let result = run.await;
        assert!(
            settled_task_count().await <= baseline,
            "the heartbeat task was left behind"
        );
        result
    })
    .await;

    match result {
        Err(WorkflowError::ConcurrentUpdate(message)) => {
            assert!(
                message.contains(CRASHED_NODE),
                "names the node that lost it: {message}"
            )
        }
        other => panic!("expected ConcurrentUpdate, got {other:?}"),
    }
    let history = history(&dynamic, &ctx, &id).await;
    assert_eq!(attempts(&rows_of(&history, "w")), vec![(1, RUNNING)]);
}

#[tokio::test]
async fn the_lease_of_a_heartbeat_is_held_until_its_task_has_ended() {
    let storage = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = storage.clone();
    let lease = Arc::new(());
    let heartbeat = heartbeat_of(CRASHED_NODE, Arc::new(ManualClock::new())).holding(lease.clone());
    // The token and the one inside `heartbeat`
    assert_eq!(Arc::strong_count(&lease), 2);

    // A finished run has awaited its heartbeat task: the task's clone is gone on return
    let steps = vec![task("a", json!({"ran": "a"}))];
    let (ctx, id) = setup(&dynamic, steps, json!({})).await;
    run_in_virtual_time(
        executor(&dynamic).execute_from_state_with_heartbeat(&ctx, &id, &heartbeat),
    )
    .await
    .unwrap();
    assert_eq!(
        Arc::strong_count(&lease),
        2,
        "the heartbeat task still holds the lease"
    );

    // A dropped run aborts the task: the lease is released once the runtime has dropped it
    let waiting = in_memory_storage().await;
    let steps = vec![step_of(
        "w",
        StepType::StepTypeWait,
        json!({"duration_ms": 3_600_000}),
    )];
    let (ctx, id) = setup(&waiting, steps, json!({})).await;
    run_in_virtual_time(async {
        let executor = executor(&waiting);
        let mut run = Box::pin(executor.execute_from_state_with_heartbeat(&ctx, &id, &heartbeat));
        drive_until_the_tasks_wait(&mut run, &waiting, &ctx, &id).await;
        assert_eq!(
            Arc::strong_count(&lease),
            3,
            "the heartbeat task holds a clone while it lives"
        );
        drop(run);
        let released = wait_until(HANG_GUARD, || async { Arc::strong_count(&lease) == 2 }).await;
        assert!(
            released,
            "the aborted heartbeat task never dropped its lease"
        );
    })
    .await;
}

#[tokio::test]
async fn a_stored_definition_with_repeated_ids_is_refused_when_an_execution_starts_or_resumes() {
    let probe = Probe::over(in_memory_storage().await);
    let dynamic: Arc<dyn WorkflowStorage> = probe.clone();
    let (ctx, id) = setup(&dynamic, vec![task("a", json!({}))], json!({})).await;
    // The stored definition is replaced by one that never went through `save_definition`
    let invalid = make_workflow_definition(
        "wf",
        "Workflow",
        "1.0",
        vec![task("a", json!({})), task("a", json!({}))],
    );
    *probe.definition_override.lock().unwrap() = Some(invalid);
    let before = dynamic
        .list_executions_by_status(
            &ctx,
            vec![ExecutionStatus::ExecutionStatusPending],
            None,
            None,
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items
        .len();

    let started = executor(&dynamic)
        .start_execution(&ctx, "wf", "1.0", json!({}))
        .await;
    let resumed = resume(&dynamic, &ctx, &id).await;

    assert!(
        matches!(started, Err(WorkflowError::InvalidDefinition(_))),
        "{started:?}"
    );
    assert!(
        matches!(resumed, Err(WorkflowError::InvalidDefinition(_))),
        "{resumed:?}"
    );
    // The refused start created no execution, and nothing ran
    let after = dynamic
        .list_executions_by_status(
            &ctx,
            vec![ExecutionStatus::ExecutionStatusPending],
            None,
            None,
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items
        .len();
    assert_eq!(after, before);
    assert!(history(&dynamic, &ctx, &id).await.is_empty());
}

// ---------------------------------------------------------------------------------------
// The delay of a reused branch
// ---------------------------------------------------------------------------------------

/// Resumes a parallel step whose branch `x` (delay 20 s) has a COMPLETED row for
/// `recorded_input`, and returns the virtual time the resume took and the branch's rows.
async fn resume_delayed_branch(recorded_input: Value) -> (Duration, Vec<(u32, StepStatus)>) {
    let storage = in_memory_storage().await;
    let delayed = json!({"id": "x", "action": "succeed", "delay_ms": 20_000});
    let parallel = step_of(
        "p",
        StepType::StepTypeParallel,
        json!({"branches": [delayed]}),
    );
    let (ctx, id) = setup(&storage, vec![parallel], json!({"n": 1})).await;
    seed(
        &storage,
        &ctx,
        &id,
        vec![
            Row::running("p", json!({"n": 1})),
            Row::completed("x", recorded_input, json!({"seeded": true})),
        ],
    )
    .await;

    // The clock is read inside the paused-clock future, so `took` is virtual time
    let took = run_in_virtual_time(async {
        let started = Instant::now();
        executor(&storage)
            .execute_from_state(&ctx, &id)
            .await
            .unwrap();
        started.elapsed()
    })
    .await;
    let history = history(&storage, &ctx, &id).await;
    (took, attempts(&rows_of(&history, "x")))
}

#[tokio::test]
async fn a_reused_branch_skips_its_delay_but_one_that_must_rerun_waits_it_out() {
    // The recorded input matches: the row is reused and the 20 s delay is skipped
    let (took, rows) = resume_delayed_branch(json!({"n": 1})).await;
    assert!(
        took < Duration::from_secs(10),
        "waited {took:?} for a branch that was skipped"
    );
    assert_eq!(rows, vec![(1, COMPLETED)]);

    // A COMPLETED row for another input is not reusable: the branch runs again, delay included
    let (took, rows) = resume_delayed_branch(json!({"n": 999})).await;
    assert!(took >= Duration::from_secs(20), "waited only {took:?}");
    assert_eq!(rows, vec![(1, COMPLETED), (2, COMPLETED)]);
}

/// Yields to the other tasks until `done`; false if it never holds. No clock is involved.
async fn yield_until(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..10_000 {
        if done() {
            return true;
        }
        tokio::task::yield_now().await;
    }
    false
}

#[tokio::test]
async fn a_signal_wait_is_woken_by_the_bell_and_not_by_a_poll() {
    let probe = Probe::over(in_memory_storage().await);
    let bell = Arc::new(tokio::sync::Notify::new());
    probe.fake_signals(bell.clone());
    let storage: Arc<dyn WorkflowStorage> = probe.clone();
    let ctx = RequestContext::new_without_auth("t".to_string(), "ns".to_string());
    // Paused and never advanced: no poll timer can fire, so only the bell can wake the wait.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let waiter = tokio::spawn({
        let executor = executor(&storage);
        async move { executor.wait_for_signal(&ctx, "e1", "go", None).await }
    });
    assert!(
        yield_until(|| probe.signal_checks() == 1).await,
        "the wait never checked"
    );

    probe.deliver_fake_signal(json!({"ok": true}));
    bell.notify_waiters();

    assert!(
        yield_until(|| waiter.is_finished()).await,
        "the bell did not wake the wait"
    );
    assert_eq!(waiter.await.unwrap().unwrap(), Some(json!({"ok": true})));
    assert_eq!(probe.signal_checks(), 2);
    assert_eq!(started.elapsed(), Duration::ZERO);
}
