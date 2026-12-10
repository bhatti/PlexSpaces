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

//! Workflow execution engine
//!
//! ## Purpose
//! Orchestrates multi-step workflow execution with retry logic.
//! Following TDD principles - GREEN phase implementation.
//!
//! ## Resume and heartbeat
//! `execute_from_state` resumes an interrupted execution by replaying the walk from step 0
//! and skipping the steps the step history records as COMPLETED (see the `resume` module for
//! the rules and the input guard). A row a crashed attempt left RUNNING is closed as CANCELLED
//! ("interrupted; superseded by attempt N") and the step runs again as attempt N; delivery is
//! at-least-once for that step. For an execution a node owns, the `*_with_heartbeat` entry
//! points refresh the heartbeat while the steps run and stop the steps if another node
//! took the execution over (see [`crate::heartbeat`]).

use plexspaces_actor::RequestContext;
use plexspaces_common::compute_backoff;
use futures::stream::{FuturesUnordered, StreamExt};
use rand::Rng;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::time::{sleep, Duration, Instant};

use crate::dispatch::{StepCall, StepDispatchError, StepDispatcher};
use crate::heartbeat::{ExecutionHeartbeat, HeartbeatTask};
use crate::runner::RunnerConfig;
use crate::resume::{interrupted_message, ResumeLog};
use crate::storage::definition_codec::{
    make_step, map_item_id, step_config_value, step_next, step_type, validate_definition,
    DEFAULT_MAP_CONCURRENCY,
};
use crate::storage::{is_final, WorkflowStorage};
use crate::types::*;

/// `error` with the id of the execution named in a `ConcurrentUpdate` (every other kind is
/// returned as it is). A caller of `start_execution*` gets no id from a failed start, so a
/// lost claim or a refused write must say which execution it is about.
fn with_execution_id(error: WorkflowError, execution_id: &str) -> WorkflowError {
    match error {
        WorkflowError::ConcurrentUpdate(message) if !message.contains(execution_id) => {
            WorkflowError::ConcurrentUpdate(format!("Execution {execution_id}: {message}"))
        }
        other => other,
    }
}

/// An execution that exists in the storage (PENDING) and has not run yet: what
/// [`WorkflowExecutor::create_new`] hands to [`WorkflowExecutor::run_new`].
pub(crate) struct NewExecution {
    /// The id of the stored execution.
    pub(crate) execution_id: String,
    definition: WorkflowDefinition,
    input: Value,
}

/// Delay before the first re-check of a signal a step waits for.
const SIGNAL_POLL_INITIAL: Duration = Duration::from_millis(10);

/// Longest delay between two checks of a signal when the storage cannot ring a bell; the
/// delay doubles up to this cap.
const SIGNAL_POLL_MAX: Duration = Duration::from_secs(1);

/// The same cap when the storage rings a bell for signals it stores: only a signal stored by
/// another node is found by the poll, so it can be slow. Decision: ring + slow poll, not a
/// fast poll, so an idle wait costs one storage read per period instead of one per second.
const SIGNAL_POLL_MAX_WITH_BELL: Duration = Duration::from_secs(30);

/// Share of each signal poll delay that is randomized, so executions waiting for signals
/// started together do not query the storage in lockstep.
const SIGNAL_POLL_JITTER: f64 = 0.5;

/// Largest whole number a protobuf number (an f64) holds exactly.
const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;

/// A synthetic task step that a parallel or map step runs, with its input and optional delay.
struct PreparedTask {
    step: Step,
    input: Value,
    delay_ms: Option<u64>,
}

/// What a map step runs and how many items run at once.
struct MapPlan {
    tasks: Vec<PreparedTask>,
    max_concurrency: usize,
}

/// What a step hands to the loop: the data for the next step and, for a choice step, the
/// decision it recorded (whose `choice_taken` names the successor).
struct StepOutcome {
    output: Value,
    decision: Option<Value>,
}

impl StepOutcome {
    /// The outcome of a step that makes no decision.
    fn data(output: Value) -> Self {
        Self {
            output,
            decision: None,
        }
    }
}

/// How a step that records a parent row begins: skipped with its recorded output, or started
/// with the id of its fresh row.
enum Begun {
    Reused(Value),
    Started(String),
}

/// Position of the step loop between steps.
struct StepCursor {
    /// Index in the definition of the step the sequential ordering continues after
    index: usize,
    /// The last step was selected by a choice, so only an explicit `next` continues
    after_choice: bool,
}

/// Workflow executor - orchestrates workflow execution
///
/// An executor holds its storage and its step dispatcher, so one executor serves one backend
/// and one way of running task steps. The `Arc` (not a plain `&dyn`) lets the heartbeat
/// variants and the runner share one storage with the run; the tasks of a parallel or map step
/// borrow the executor, they are not spawned (see `run_tasks`).
///
/// ## TDD Implementation
/// Implements multi-step orchestration to pass all tests:
/// - Sequential step execution
/// - Data flow between steps
/// - Failure handling
/// - Retry with exponential backoff
/// - Empty workflows
/// - Custom step ordering
pub struct WorkflowExecutor {
    storage: Arc<dyn WorkflowStorage>,
    // Decision: the executor owns the dispatcher, a task step never reaches an actor itself,
    // so the workflow crate stays free of actor routing and tests inject a fake.
    dispatcher: Arc<dyn StepDispatcher>,
    // Node-level fan-out caps (release config), applied when a parallel or map step runs.
    fan_out: FanOutLimits,
}

/// The most a parallel or map step may fan out to; a step above a cap fails as invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FanOutLimits {
    /// Most items of one map step that run at once.
    pub max_map_concurrency: usize,
    /// Most items one map step may have.
    pub max_map_items: usize,
    /// Most branches one parallel step may have.
    pub max_parallel_branches: usize,
}

impl Default for FanOutLimits {
    fn default() -> Self {
        let config = RunnerConfig::default();
        Self {
            max_map_concurrency: config.max_map_concurrency,
            max_map_items: config.max_map_items,
            max_parallel_branches: config.max_parallel_branches,
        }
    }
}

impl WorkflowExecutor {
    /// An executor over `storage` that runs task steps through `dispatcher`, with the default
    /// fan-out limits.
    pub fn new(storage: Arc<dyn WorkflowStorage>, dispatcher: Arc<dyn StepDispatcher>) -> Self {
        Self {
            storage,
            dispatcher,
            fan_out: FanOutLimits::default(),
        }
    }

    /// The same executor with other fan-out limits.
    pub fn with_fan_out_limits(mut self, fan_out: FanOutLimits) -> Self {
        self.fan_out = fan_out;
        self
    }

    /// Start workflow execution
    ///
    /// ## Implementation
    /// 1. Create execution in PENDING state
    /// 2. Update to RUNNING
    /// 3. Execute steps sequentially (or per custom ordering)
    /// 4. Handle failures and retries
    /// 5. Update final status (COMPLETED or FAILED)
    pub async fn start_execution(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
    ) -> Result<String, WorkflowError> {
        self.start_execution_with_labels(
            ctx,
            definition_id,
            definition_version,
            input,
            HashMap::new(),
        )
        .await
    }

    /// Like [`start_execution`](Self::start_execution), recording `labels` on the execution.
    /// The labels are stored with it and returned by every read of the execution (get, status
    /// listing, recovery scan), on every storage backend.
    pub async fn start_execution_with_labels(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
    ) -> Result<String, WorkflowError> {
        self.start(
            ctx,
            (definition_id, definition_version),
            input,
            labels,
            None,
        )
        .await
    }

    /// Like [`start_execution_with_labels`](Self::start_execution_with_labels), for a node
    /// that owns the execution: the execution is created owned by `heartbeat`'s node and the
    /// executor refreshes its heartbeat while the steps run.
    ///
    /// # Errors
    /// As `start_execution`, plus `ConcurrentUpdate` if the heartbeat finds that another
    /// node owns the execution; the steps then stop (see [`ExecutionHeartbeat`]). The
    /// message of a `ConcurrentUpdate` names the execution id, since a failed start returns
    /// no id.
    pub async fn start_execution_with_heartbeat(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
        heartbeat: &ExecutionHeartbeat,
    ) -> Result<String, WorkflowError> {
        self.start(
            ctx,
            (definition_id, definition_version),
            input,
            labels,
            Some(heartbeat),
        )
        .await
    }

    /// Creates the execution (owned by the heartbeat's node, if any) and runs it.
    ///
    /// Design decision: a start is two steps, [`Self::create_new`] and
    /// [`Self::run_new`], and this function is just the two in a row. The node-level
    /// `WorkflowRunner` calls the steps apart (it needs the execution id BEFORE the run so
    /// that it can return the id at once and run detached), so there is one start path for
    /// the runner and for direct callers. Rejected: a second copy of the start sequence in
    /// the runner.
    async fn start(
        &self,
        ctx: &RequestContext,
        (definition_id, definition_version): (&str, &str),
        input: Value,
        labels: HashMap<String, String>,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<String, WorkflowError> {
        let created = self
            .create_new(
                ctx,
                (definition_id, definition_version),
                input,
                labels,
                heartbeat.map(ExecutionHeartbeat::node_id),
            )
            .await?;
        let execution_id = created.execution_id.clone();
        self.run_new(ctx, created, heartbeat).await?;
        Ok(execution_id)
    }

    /// Validates the definition and creates the execution (PENDING, owned by `owner` if any)
    /// without running it. The result is handed to [`Self::run_new`].
    pub(crate) async fn create_new(
        &self,
        ctx: &RequestContext,
        (definition_id, definition_version): (&str, &str),
        input: Value,
        labels: HashMap<String, String>,
        owner: Option<&str>,
    ) -> Result<NewExecution, WorkflowError> {
        let definition = self
            .storage
            .get_definition(ctx, definition_id, definition_version)
            .await?;
        // A definition stored before the rule existed, or by another backend, is refused
        // here too (see `validate_definition`)
        validate_definition(&definition)?;

        let execution_id = self
            .storage
            .create_execution_with_node(
                ctx,
                definition_id,
                definition_version,
                input.clone(),
                labels,
                owner,
            )
            .await?;
        Ok(NewExecution {
            execution_id,
            definition,
            input,
        })
    }

    /// Runs an execution [`Self::create_new`] created.
    ///
    /// A failure carries the execution id where the error kind allows (a lost claim): from
    /// here on the caller of a combined start cannot learn the id except from the error.
    pub(crate) async fn run_new(
        &self,
        ctx: &RequestContext,
        created: NewExecution,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<(), WorkflowError> {
        let NewExecution {
            execution_id,
            definition,
            input,
        } = created;
        self.run_created(ctx, &execution_id, &definition, input, heartbeat)
            .await
            .map_err(|error| with_execution_id(error, &execution_id))
    }

    /// The run of [`Self::run_new`], without the id in its errors.
    async fn run_created(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        definition: &WorkflowDefinition,
        input: Value,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<(), WorkflowError> {
        // Update to RUNNING (no version check on initial start)
        self.storage
            .update_execution_status(ctx, execution_id, ExecutionStatus::ExecutionStatusRunning)
            .await?;
        let last_beat = self.prove_ownership(ctx, execution_id, heartbeat).await?;

        // Handle empty workflow
        if definition.steps.is_empty() {
            return self
                .storage
                .update_execution_status(
                    ctx,
                    execution_id,
                    ExecutionStatus::ExecutionStatusCompleted,
                )
                .await;
        }

        // A new execution has no history to resume from
        let steps = self.execute_workflow_loop(
            ctx,
            execution_id,
            definition,
            input,
            Arc::new(ResumeLog::empty()),
        );
        self.supervised(steps, ctx, execution_id, heartbeat.zip(last_beat))
            .await
    }

    /// The ownership proof of a heartbeat run: one beat before the first step (see
    /// [`ExecutionHeartbeat::prove_ownership`]); returns the time of the last good beat, which
    /// the keep-alive continues from. Without a heartbeat there is nothing to prove.
    async fn prove_ownership(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<Option<i64>, WorkflowError> {
        match heartbeat {
            Some(heartbeat) => heartbeat
                .prove_ownership(&self.storage, ctx, execution_id)
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    /// Resume an existing workflow execution
    ///
    /// ## Purpose
    /// Continue an execution that was interrupted (a node crashed or shut down mid-run) or
    /// that is paused, from the step history in the storage. The walk is replayed from the
    /// first step: every step with a COMPLETED row is skipped and its recorded output feeds
    /// the next step, so only unfinished steps run. A completed step is reused only if its
    /// recorded input equals the input the replay computes; otherwise it runs again and a
    /// warning is logged (a definition changed under the same version is caught only by this
    /// guard). The rules live in the `resume` module.
    ///
    /// ## Crash semantics
    /// - A row a crashed attempt left RUNNING is closed as CANCELLED ("interrupted;
    ///   superseded by attempt N") and the step runs again as attempt N, the highest
    ///   recorded attempt plus one. The interrupted attempt counts against the step's
    ///   `max_attempts`; the resumed step is always granted at least that one attempt.
    /// - The step that was in flight runs again, so delivery is at-least-once: side effects
    ///   of an interrupted attempt must be idempotent.
    /// - The history is read once. If it cannot be read the resume fails with a `Storage`
    ///   error; it never starts over from step 0.
    ///
    /// ## Single caller only
    /// This function does not heartbeat and takes no claim. It is for a caller that already
    /// knows nobody else runs the execution (a single-node embedding, a test, or a recovery
    /// service that just claimed it). It is NOT safe to run concurrently with another resume
    /// of the same execution: both would read the same history and create rows for the same
    /// attempt. The storage fences only the final writes (a step already closed or an
    /// execution already finished is not written again), which stops the second run from
    /// overwriting the first but does not prevent its duplicate rows and side effects. Use
    /// [`execute_from_state_with_heartbeat`](Self::execute_from_state_with_heartbeat), the
    /// multi-node-safe variant, for an execution a node owns.
    ///
    /// An execution that is already final (COMPLETED, FAILED, CANCELLED, TIMED_OUT) is
    /// refused with `WorkflowError::Execution` and left untouched.
    ///
    /// ## Arguments
    /// * `storage` - Workflow storage
    /// * `ctx` - Tenant/namespace context of the execution (a foreign tenant's execution is
    ///   `NotFound`)
    /// * `execution_id` - Existing execution ID
    ///
    /// ## Returns
    /// Ok if the walk ended (the execution is COMPLETED, or FAILED if a step failed)
    ///
    /// ## Errors
    /// WorkflowError if the execution, its definition or its history cannot be read or a
    /// storage write fails; `Execution` if the execution is already final; `InvalidDefinition`
    /// for a definition with repeated step ids; `ConcurrentUpdate` if a final write of this
    /// run was refused because another writer finished or closed the same row first (the run
    /// stops; this is a lost race, not a failure of the workflow)
    pub async fn execute_from_state(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<(), WorkflowError> {
        self.resume(ctx, execution_id, None).await
    }

    /// Like [`execute_from_state`](Self::execute_from_state) for an execution owned by the
    /// node of `heartbeat` (for example one it just claimed with `claim_stale_execution`):
    /// the executor refreshes the heartbeat while the steps run.
    ///
    /// The heartbeat beats ONCE before the history is read (the ownership proof: a node that
    /// does not own the execution stops before it writes a row) and then every interval. This
    /// is the multi-node-safe resume: of two nodes resuming one execution only the owner gets
    /// past the first beat. Read the limits of the fence in [`crate::heartbeat`]: the zombie
    /// window of up to one interval plus a database call, the interval-versus-threshold rule,
    /// and that the side effects of a step are not fenced.
    ///
    /// # Errors
    /// As `execute_from_state`, plus `ConcurrentUpdate` if the heartbeat finds that another
    /// node owns the execution now (expected when a takeover races a slow run: log it, do not
    /// count it as a failure). The steps then stop, so a displaced node does not run steps
    /// next to the node that took over; the steps in flight are aborted and their rows stay
    /// RUNNING for the new owner's resume to close.
    pub async fn execute_from_state_with_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        heartbeat: &ExecutionHeartbeat,
    ) -> Result<(), WorkflowError> {
        self.resume(ctx, execution_id, Some(heartbeat)).await
    }

    /// Runs `steps` and, if there is a heartbeat, keeps the execution's heartbeat fresh in a
    /// task of its own (see [`HeartbeatTask`]). The branches of a parallel or map step run
    /// inside `steps`, so a branch that computes or blocks stalls `steps` but not the
    /// heartbeat. The task is aborted and awaited when the run ends, so it never outlives
    /// it; if the run is dropped instead, the task's guard aborts it. A lost claim reaches
    /// the run through the task's channel: `steps` is dropped (and with it every branch) and
    /// the error is returned.
    ///
    /// `heartbeat` is the heartbeat and the time of its last good beat (the ownership proof
    /// that preceded the run).
    async fn supervised<F>(
        &self,
        steps: F,
        ctx: &RequestContext,
        execution_id: &str,
        heartbeat: Option<(&ExecutionHeartbeat, i64)>,
    ) -> Result<(), WorkflowError>
    where
        F: std::future::Future<Output = Result<(), WorkflowError>>,
    {
        let Some((heartbeat, last_beat_ms)) = heartbeat else {
            return steps.await;
        };
        let mut beating = HeartbeatTask::spawn(heartbeat, &self.storage, ctx, execution_id, last_beat_ms);
        let result = tokio::select! {
            // A run that finished at the same moment wins: its records are already written
            biased;
            finished = steps => finished,
            lost = beating.lost() => Err(lost),
        };
        // `steps` is dropped by now: only after the join nothing of this run is left
        beating.stop().await;
        result
    }

    /// The resume shared by the two public entry points.
    async fn resume(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<(), WorkflowError> {
        // The ownership proof comes first: a node that is not the owner must not even read
        // the history, let alone write a row
        let last_beat = self.prove_ownership(ctx, execution_id, heartbeat).await?;
        let execution = self.storage.get_execution(ctx, execution_id).await?;
        let status = execution.execution_status();
        if is_final(&status) {
            // Decision: a finished execution is refused, not replayed.
            // Its final status can never change (compare-and-set), so a replay of a FAILED
            // or CANCELLED one would only re-run the steps after the failure and repeat their
            // side effects. Rejected: letting the walk run and fail at its final write.
            return Err(WorkflowError::Execution(format!(
                "Execution {} is already {}; only an unfinished execution can be resumed",
                execution_id,
                status.as_sql_str()
            )));
        }

        let definition = self
            .storage
            .get_definition(ctx, &execution.definition_id, &execution.definition_version)
            .await?;
        validate_definition(&definition)?;

        // Handle empty workflow
        if definition.steps.is_empty() {
            return self
                .storage
                .update_execution_status(
                    ctx,
                    execution_id,
                    ExecutionStatus::ExecutionStatusCompleted,
                )
                .await;
        }

        // An input that was never set runs as `{}`, as for `start_execution`
        let initial_input = execution.input_value().unwrap_or(json!({}));
        // The one read of the history; a failure fails the resume (see `ResumeLog::load`)
        let log = Arc::new(ResumeLog::load(self.storage.as_ref(), ctx, execution_id).await?);
        let steps =
            self.execute_workflow_loop(ctx, execution_id, &definition, initial_input, log);
        self.supervised(steps, ctx, execution_id, heartbeat.zip(last_beat))
            .await
    }

    /// Execute the workflow step-by-step loop
    ///
    /// ## Purpose
    /// Extracted common logic for executing workflow steps sequentially or via custom ordering.
    /// Used by both `start_execution()` and `execute_from_state()`.
    ///
    /// ## Implementation
    /// - Builds step lookup map for fast access by ID
    /// - Tracks visited steps to prevent infinite loops
    /// - Handles Choice step branching
    /// - Supports custom ordering via `step.next` field
    /// - Falls back to sequential ordering
    ///
    /// ## Arguments
    /// * `ctx` - Tenant/namespace context that owns the execution
    /// * `execution_id` - Workflow execution ID
    /// * `definition` - Workflow definition
    /// * `initial_input` - Starting input for workflow
    /// * `log` - The history to resume from (empty for a new execution); steps it records as
    ///   completed are skipped
    ///
    /// ## Returns
    /// Ok if workflow completes successfully
    ///
    /// ## Errors
    /// WorkflowError if step execution fails
    async fn execute_workflow_loop(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        definition: &WorkflowDefinition,
        initial_input: Value,
        log: Arc<ResumeLog>,
    ) -> Result<(), WorkflowError> {
        let mut current_input = initial_input;
        let mut cursor = StepCursor {
            index: 0,
            after_choice: false,
        };
        let step_map: HashMap<String, &Step> =
            definition.steps.iter().map(|s| (s.id.clone(), s)).collect();

        // Revisiting a step ends the loop, which guards against cyclic `next` references
        let mut visited = std::collections::HashSet::new();
        let mut current_step_id = definition.steps[0].id.clone();

        while visited.insert(current_step_id.clone()) {
            let step = step_map.get(&current_step_id).ok_or_else(|| {
                WorkflowError::InvalidDefinition(format!(
                    "Step '{}' not found in workflow definition",
                    current_step_id
                ))
            })?;

            let outcome = match self
                .execute_step(ctx, execution_id, step, current_input.clone(), &log)
                .await
            {
                Ok(outcome) => outcome,
                // A refused write means another writer finished or closed the same row: this
                // run lost the race and stops without touching the execution (marking it
                // FAILED would be refused anyway, or would fight the winner)
                Err(error @ WorkflowError::ConcurrentUpdate(_)) => return Err(error),
                Err(error) => {
                    return self.fail_execution(ctx, execution_id, step, &error).await;
                }
            };
            current_input = outcome.output;

            let next_id = Self::next_step_id(
                definition,
                &step_map,
                step,
                outcome.decision.as_ref(),
                &mut cursor,
            );
            match next_id {
                Some(next_step_id) => current_step_id = next_step_id,
                None => break,
            }
        }

        self.complete_execution(ctx, execution_id, current_input)
            .await
    }

    /// Record `output` as the result of the execution and mark it completed.
    async fn complete_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
    ) -> Result<(), WorkflowError> {
        // One write: a crash cannot leave an output without its COMPLETED status
        self.storage.complete_execution(ctx, execution_id, output).await
    }

    /// Mark the execution failed because `step` failed; the step's own record holds the error.
    async fn fail_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        error: &WorkflowError,
    ) -> Result<(), WorkflowError> {
        tracing::warn!(
            execution_id = %execution_id,
            step_id = %step.id,
            error = %error,
            "Workflow step failed; marking the execution failed"
        );
        self.storage
            .update_execution_status(ctx, execution_id, ExecutionStatus::ExecutionStatusFailed)
            .await
    }

    /// The step the loop continues with after `step` succeeded; `None` ends the workflow.
    ///
    /// A choice step names its successor in the `choice_taken` of its decision (the output it
    /// recorded, or, for a skipped choice on resume, the one recorded by the earlier run). On
    /// a choice-selected path only an explicit `next` continues. Otherwise `next` gives a
    /// custom order and, without it, the definition order applies. A reference to an unknown
    /// step ends the workflow.
    ///
    /// The decision comes from the step's outcome, so choosing the successor reads no storage:
    /// a fresh run and a resume derive the path the same way, and a resume needs no second
    /// look at the history.
    fn next_step_id(
        definition: &WorkflowDefinition,
        step_map: &HashMap<String, &Step>,
        step: &Step,
        decision: Option<&Value>,
        cursor: &mut StepCursor,
    ) -> Option<String> {
        if step_type(step) == StepType::StepTypeChoice {
            let chosen = decision
                .and_then(|decision| decision.get("choice_taken"))
                .and_then(Value::as_str);
            let next_id = chosen.filter(|id| step_map.contains_key(*id))?;
            cursor.index = definition
                .steps
                .iter()
                .position(|s| s.id == next_id)
                .unwrap_or(cursor.index);
            cursor.after_choice = true;
            return Some(next_id.to_string());
        }
        if cursor.after_choice {
            let next = step_next(step).filter(|id| step_map.contains_key(*id));
            if next.is_some() {
                cursor.after_choice = false;
            }
            return next.map(str::to_string);
        }
        if let Some(next_id) = step_next(step) {
            return step_map.contains_key(next_id).then(|| next_id.to_string());
        }
        cursor.index += 1;
        definition.steps.get(cursor.index).map(|s| s.id.clone())
    }

    /// Closes the rows a crashed attempt left RUNNING for `step_id` as CANCELLED and returns
    /// the attempt number the step runs as now.
    ///
    /// The number is the highest recorded attempt plus one, whatever became of those attempts,
    /// so attempt numbers stay unique per step and the history reads as a timeline. The
    /// interrupted attempt is not deleted: it is evidence, and it counts against the step's
    /// `max_attempts`. Without history this writes nothing and returns 1.
    async fn supersede_interrupted(
        &self,
        ctx: &RequestContext,
        log: &ResumeLog,
        step_id: &str,
    ) -> Result<u32, WorkflowError> {
        let attempt = log.next_attempt(step_id);
        for interrupted in log.in_flight(step_id) {
            let closed = self
                .storage
                .complete_step_execution(
                    ctx,
                    &interrupted.step_execution_id,
                    StepStatus::StepStatusCancelled,
                    None,
                    Some(interrupted_message(attempt)),
                )
                .await;
            match closed {
                Ok(()) => {}
                // Decision: the close is a compare-and-set on RUNNING. A
                // refusal means the row was closed meanwhile (the "crashed" attempt finished
                // after all, or another resume closed it): it completed meanwhile, so it is
                // left as it is and never overwritten. The step still runs as `attempt`, the
                // number above every recorded one. Rejected: failing the resume (the new
                // attempt is safe and the writer that closed the row is already fenced).
                Err(WorkflowError::ConcurrentUpdate(_)) => {
                    tracing::warn!(
                        step_id = %step_id,
                        step_execution_id = %interrupted.step_execution_id,
                        "The interrupted attempt was closed meanwhile; leaving it as it is"
                    );
                }
                Err(error) => return Err(error),
            }
        }
        Ok(attempt)
    }

}

mod choice;
mod parallel_map;
mod steps;
mod task;
mod wait_signal;

#[cfg(test)]
mod resume_tests;

#[cfg(test)]
mod tests;
