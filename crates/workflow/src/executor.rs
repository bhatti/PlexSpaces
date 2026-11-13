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

use crate::heartbeat::{ExecutionHeartbeat, HeartbeatTask};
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

/// Longest delay between two checks of a signal; the delay doubles up to this cap.
const SIGNAL_POLL_MAX: Duration = Duration::from_secs(1);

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
/// Every function takes the storage as `&Arc<dyn WorkflowStorage>`, so one executor serves
/// every backend. The `Arc` (not a plain `&dyn`) lets the heartbeat variants and the runner
/// share one storage with the run; the tasks of a parallel or map step borrow it, they are not
/// spawned (see `run_tasks`).
///
/// ## TDD Implementation
/// Implements multi-step orchestration to pass all tests:
/// - Sequential step execution
/// - Data flow between steps
/// - Failure handling
/// - Retry with exponential backoff
/// - Empty workflows
/// - Custom step ordering
pub struct WorkflowExecutor;

impl WorkflowExecutor {
    /// Start workflow execution
    ///
    /// ## Implementation
    /// 1. Create execution in PENDING state
    /// 2. Update to RUNNING
    /// 3. Execute steps sequentially (or per custom ordering)
    /// 4. Handle failures and retries
    /// 5. Update final status (COMPLETED or FAILED)
    pub async fn start_execution(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
    ) -> Result<String, WorkflowError> {
        Self::start_execution_with_labels(
            storage,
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
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
    ) -> Result<String, WorkflowError> {
        Self::start(
            storage,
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
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
        heartbeat: &ExecutionHeartbeat,
    ) -> Result<String, WorkflowError> {
        Self::start(
            storage,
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
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        (definition_id, definition_version): (&str, &str),
        input: Value,
        labels: HashMap<String, String>,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<String, WorkflowError> {
        let created = Self::create_new(
            storage,
            ctx,
            (definition_id, definition_version),
            input,
            labels,
            heartbeat.map(ExecutionHeartbeat::node_id),
        )
        .await?;
        let execution_id = created.execution_id.clone();
        Self::run_new(storage, ctx, created, heartbeat).await?;
        Ok(execution_id)
    }

    /// Validates the definition and creates the execution (PENDING, owned by `owner` if any)
    /// without running it. The result is handed to [`Self::run_new`].
    pub(crate) async fn create_new(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        (definition_id, definition_version): (&str, &str),
        input: Value,
        labels: HashMap<String, String>,
        owner: Option<&str>,
    ) -> Result<NewExecution, WorkflowError> {
        let definition = storage
            .get_definition(ctx, definition_id, definition_version)
            .await?;
        // A definition stored before the rule existed, or by another backend, is refused
        // here too (see `validate_definition`)
        validate_definition(&definition)?;

        let execution_id = storage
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
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        created: NewExecution,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<(), WorkflowError> {
        let NewExecution {
            execution_id,
            definition,
            input,
        } = created;
        Self::run_created(storage, ctx, &execution_id, &definition, input, heartbeat)
            .await
            .map_err(|error| with_execution_id(error, &execution_id))
    }

    /// The run of [`Self::run_new`], without the id in its errors.
    async fn run_created(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        definition: &WorkflowDefinition,
        input: Value,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<(), WorkflowError> {
        // Update to RUNNING (no version check on initial start)
        storage
            .update_execution_status(ctx, execution_id, ExecutionStatus::ExecutionStatusRunning)
            .await?;
        let last_beat = Self::prove_ownership(storage, ctx, execution_id, heartbeat).await?;

        // Handle empty workflow
        if definition.steps.is_empty() {
            return storage
                .update_execution_status(
                    ctx,
                    execution_id,
                    ExecutionStatus::ExecutionStatusCompleted,
                )
                .await;
        }

        // A new execution has no history to resume from
        let steps = Self::execute_workflow_loop(
            storage,
            ctx,
            execution_id,
            definition,
            input,
            Arc::new(ResumeLog::empty()),
        );
        Self::supervised(steps, storage, ctx, execution_id, heartbeat.zip(last_beat)).await
    }

    /// The ownership proof of a heartbeat run: one beat before the first step (see
    /// [`ExecutionHeartbeat::prove_ownership`]); returns the time of the last good beat, which
    /// the keep-alive continues from. Without a heartbeat there is nothing to prove.
    async fn prove_ownership(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<Option<i64>, WorkflowError> {
        match heartbeat {
            Some(heartbeat) => heartbeat
                .prove_ownership(storage, ctx, execution_id)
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
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<(), WorkflowError> {
        Self::resume(storage, ctx, execution_id, None).await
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
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        heartbeat: &ExecutionHeartbeat,
    ) -> Result<(), WorkflowError> {
        Self::resume(storage, ctx, execution_id, Some(heartbeat)).await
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
        steps: F,
        storage: &Arc<dyn WorkflowStorage>,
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
        let mut beating = HeartbeatTask::spawn(heartbeat, storage, ctx, execution_id, last_beat_ms);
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
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        heartbeat: Option<&ExecutionHeartbeat>,
    ) -> Result<(), WorkflowError> {
        // The ownership proof comes first: a node that is not the owner must not even read
        // the history, let alone write a row
        let last_beat = Self::prove_ownership(storage, ctx, execution_id, heartbeat).await?;
        let execution = storage.get_execution(ctx, execution_id).await?;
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

        let definition = storage
            .get_definition(ctx, &execution.definition_id, &execution.definition_version)
            .await?;
        validate_definition(&definition)?;

        // Handle empty workflow
        if definition.steps.is_empty() {
            return storage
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
        let log = Arc::new(ResumeLog::load(storage.as_ref(), ctx, execution_id).await?);
        let steps = Self::execute_workflow_loop(
            storage,
            ctx,
            execution_id,
            &definition,
            initial_input,
            log,
        );
        Self::supervised(steps, storage, ctx, execution_id, heartbeat.zip(last_beat)).await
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
    /// * `storage` - Workflow storage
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
        storage: &Arc<dyn WorkflowStorage>,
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

            let outcome = match Self::execute_step(
                storage,
                ctx,
                execution_id,
                step,
                current_input.clone(),
                &log,
            )
            .await
            {
                Ok(outcome) => outcome,
                // A refused write means another writer finished or closed the same row: this
                // run lost the race and stops without touching the execution (marking it
                // FAILED would be refused anyway, or would fight the winner)
                Err(error @ WorkflowError::ConcurrentUpdate(_)) => return Err(error),
                Err(error) => {
                    return Self::fail_execution(storage, ctx, execution_id, step, &error).await;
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

        Self::complete_execution(storage, ctx, execution_id, current_input).await
    }

    /// Record `output` as the result of the execution and mark it completed.
    async fn complete_execution(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
    ) -> Result<(), WorkflowError> {
        storage
            .update_execution_output(ctx, execution_id, output)
            .await?;
        storage
            .update_execution_status(ctx, execution_id, ExecutionStatus::ExecutionStatusCompleted)
            .await
    }

    /// Mark the execution failed because `step` failed; the step's own record holds the error.
    async fn fail_execution(
        storage: &Arc<dyn WorkflowStorage>,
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
        storage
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
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        log: &ResumeLog,
        step_id: &str,
    ) -> Result<u32, WorkflowError> {
        let attempt = log.next_attempt(step_id);
        for interrupted in log.in_flight(step_id) {
            let closed = storage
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

    /// Begins a step that records a parent row (parallel, map, choice, wait, signal): the
    /// recorded output of its COMPLETED run if the log has one for this input, otherwise a
    /// fresh RUNNING row after closing the rows of an interrupted run.
    async fn begin_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: &Value,
        log: &ResumeLog,
    ) -> Result<Begun, WorkflowError> {
        if let Some(output) = log.reusable_output(&step.id, input) {
            return Ok(Begun::Reused(output));
        }
        let attempt = Self::supersede_interrupted(storage, ctx, log, &step.id).await?;
        let step_exec_id = storage
            .create_step_execution_with_attempt(ctx, execution_id, &step.id, input.clone(), attempt)
            .await?;
        Ok(Begun::Started(step_exec_id))
    }

    /// Execute a single step with retry logic
    ///
    /// ## Implementation
    /// - Detects step type (Task, Parallel, Map, etc.)
    /// - For Task: Simulates step execution (in real implementation, would invoke actor)
    /// - For Parallel: Executes branches concurrently
    /// - Respects retry policy if configured
    /// - Records step execution history
    ///
    /// ## Returns
    /// Step output on success
    ///
    /// ## Errors
    /// WorkflowError if step fails after all retries
    async fn execute_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &Arc<ResumeLog>,
    ) -> Result<StepOutcome, WorkflowError> {
        match step_type(step) {
            StepType::StepTypeChoice => {
                Self::execute_choice_step(storage, ctx, execution_id, step, input, log).await
            }
            StepType::StepTypeParallel => {
                Self::execute_parallel_step(storage, ctx, execution_id, step, input, log)
                    .await
                    .map(StepOutcome::data)
            }
            StepType::StepTypeMap => {
                Self::execute_map_step(storage, ctx, execution_id, step, input, log)
                    .await
                    .map(StepOutcome::data)
            }
            StepType::StepTypeWait => {
                Self::execute_wait_step(storage, ctx, execution_id, step, input, log)
                    .await
                    .map(StepOutcome::data)
            }
            StepType::StepTypeSignal => {
                Self::execute_signal_step(storage, ctx, execution_id, step, input, log)
                    .await
                    .map(StepOutcome::data)
            }
            // Regular task execution with retry logic
            _ => Self::execute_task_step(storage, ctx, execution_id, step, input, log)
                .await
                .map(StepOutcome::data),
        }
    }

    /// A non-negative whole number out of a JSON value.
    ///
    /// Values round-trip through protobuf numbers (f64), so a whole number may arrive as a
    /// float; negative, fractional, non-finite and inexact values are `None`, never a
    /// silently converted number.
    fn json_as_u64(v: &Value) -> Option<u64> {
        v.as_u64().or_else(|| {
            v.as_f64()
                .filter(|f| {
                    f.is_finite() && *f >= 0.0 && f.fract() == 0.0 && *f <= MAX_EXACT_INTEGER
                })
                .map(|f| f as u64)
        })
    }

    /// The non-negative whole number at `key` of a step config; `None` if absent or null.
    ///
    /// # Errors
    /// `InvalidDefinition` if the key holds anything but a non-negative whole number.
    fn config_u64(config: &Value, key: &str) -> Result<Option<u64>, WorkflowError> {
        match config.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => Self::json_as_u64(value).map(Some).ok_or_else(|| {
                WorkflowError::InvalidDefinition(format!(
                    "'{}' must be a non-negative whole number",
                    key
                ))
            }),
        }
    }

    /// Simulate step execution (TDD minimal implementation)
    ///
    /// ## Purpose
    /// For testing purposes, simulates different step behaviors based on config:
    /// - "succeed": Always succeeds
    /// - "fail": Always fails with error message
    /// - "flaky": Fails first N times, then succeeds (for retry testing)
    /// - default: Succeeds with generated output
    ///
    /// Real implementation will invoke actual actor methods
    fn simulate_step_execution(step: &Step, input: &Value, attempt: u32) -> Result<Value, String> {
        let config = step_config_value(step);
        let action = config.get("action").and_then(|v| v.as_str());

        match action {
            Some("fail") => Err(config
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Step failed")
                .to_string()),
            Some("flaky") => Self::simulate_flaky(step, &config, attempt),
            Some("generate") => Ok(json!({
                "generated_data": "test-data",
                "timestamp": chrono::Utc::now().to_rfc3339()
            })),
            Some("transform") => Ok(Self::simulate_transform(&config, input)),
            Some("multiply") => Self::simulate_multiply(&config, input),
            _ => Ok(Self::simulate_default(step, &config, input, action)),
        }
    }

    /// The "flaky" action: fails the first `fail_count` attempts, then succeeds.
    fn simulate_flaky(step: &Step, config: &Value, attempt: u32) -> Result<Value, String> {
        let fail_count = Self::config_u64(config, "fail_count")
            .map_err(|e| e.to_string())?
            .unwrap_or(0);
        if u64::from(attempt) <= fail_count {
            Err(format!("Flaky failure (attempt {})", attempt))
        } else {
            Ok(json!({
                "step_id": step.id,
                "action": "flaky",
                "succeeded_on_attempt": attempt
            }))
        }
    }

    /// The "transform" action: uppercases a string input, otherwise wraps the input.
    fn simulate_transform(config: &Value, input: &Value) -> Value {
        let operation = config
            .get("operation")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        match (operation, input.as_str()) {
            ("uppercase", Some(s)) => json!({ "result": s.to_uppercase() }),
            ("uppercase", None) => json!({
                "transformed_input": input,
                "transformation": "uppercase"
            }),
            _ => json!({
                "transformed_input": input,
                "transformation": "applied"
            }),
        }
    }

    /// The "multiply" action: the input times `factor` (default 1).
    fn simulate_multiply(config: &Value, input: &Value) -> Result<Value, String> {
        let factor = Self::config_u64(config, "factor")
            .map_err(|e| e.to_string())?
            .unwrap_or(1);
        let n = Self::json_as_u64(input)
            .ok_or_else(|| "multiply needs a non-negative whole number as input".to_string())?;
        let result = n
            .checked_mul(factor)
            .ok_or_else(|| "multiply overflowed".to_string())?;
        Ok(json!({ "result": result }))
    }

    /// The default action: the configured `output`, a fixed greeting for `say-hello`, or a
    /// generic success record.
    fn simulate_default(step: &Step, config: &Value, input: &Value, action: Option<&str>) -> Value {
        if let Some(custom_output) = config.get("output") {
            custom_output.clone()
        } else if step.id == "say-hello" {
            json!({ "greeting": "Hello, World!" })
        } else {
            json!({
                "step_id": step.id,
                "action": action.unwrap_or("default"),
                "input_received": input
            })
        }
    }

    /// Record `output` as the result of the step execution and return it.
    async fn complete_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        step_exec_id: &str,
        output: Value,
    ) -> Result<Value, WorkflowError> {
        storage
            .complete_step_execution(
                ctx,
                step_exec_id,
                StepStatus::StepStatusCompleted,
                Some(output.clone()),
                None,
            )
            .await?;
        Ok(output)
    }

    /// Record `message` as the failure of the step execution and return `error`.
    async fn fail_step<T>(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        step_exec_id: &str,
        message: &str,
        error: WorkflowError,
    ) -> Result<T, WorkflowError> {
        storage
            .complete_step_execution(
                ctx,
                step_exec_id,
                StepStatus::StepStatusFailed,
                None,
                Some(message.to_string()),
            )
            .await?;
        Err(error)
    }

    /// The output of a finished task, or the message the failed step records.
    fn task_outcome(result: Result<Value, WorkflowError>) -> Result<Value, String> {
        result.map_err(|error| error.to_string())
    }

    /// Run `task` after its optional delay.
    async fn run_prepared(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        task: PreparedTask,
        log: &ResumeLog,
    ) -> Result<Value, WorkflowError> {
        // A task whose COMPLETED row will be reused is skipped without waiting out its delay.
        // The predicate is the one `execute_task_step` applies (a COMPLETED row for another
        // input is not reused, so that task runs and waits as it would on a fresh start).
        let reused = log.is_reusable(&task.step.id, &task.input);
        if let Some(delay_ms) = task.delay_ms.filter(|_| !reused) {
            sleep(Duration::from_millis(delay_ms)).await;
        }
        Self::execute_task_step(storage, ctx, execution_id, &task.step, task.input, log).await
    }

    /// Run `tasks` concurrently; the outputs in task order, or the first failure in task order
    /// as `WorkflowError::Execution(message)`.
    ///
    /// A `ConcurrentUpdate` from any task (a write refused because another writer closed the
    /// row first) is returned AT ONCE, as it is: the other tasks are dropped, because this run
    /// lost the race and must not write another row.
    ///
    /// Decision: the tasks are futures in a `FuturesUnordered`, polled INSIDE the caller's own
    /// future, not spawned tasks. Dropping or aborting the execution drops every task
    /// synchronously, so when the run's task has been joined nothing else can still write step
    /// records; the node's runner relies on that to release ownership safely. The set polls
    /// only the tasks that were woken, so a step as wide as the width limit costs one poll per
    /// wake-up of a task, not one per task. Rejected: a `JoinSet` of spawned tasks (they end
    /// later and independently of the run), and a hand-written poll loop over all tasks (O(n)
    /// per wake-up, O(n^2) per step).
    /// Trade-off: the tasks share the run's task, so they interleave at their `await` points
    /// and do not use several threads (steps are I/O-bound by design); a task that blocks
    /// stalls the whole run (its heartbeat runs on a task of its own and keeps ticking), and a
    /// task that panics panics the run (the runner reports it `failed` and a resume recovers
    /// it) instead of being recorded as one failed branch.
    async fn run_tasks(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        tasks: Vec<PreparedTask>,
        log: &Arc<ResumeLog>,
    ) -> Result<Vec<Value>, WorkflowError> {
        let mut outcomes: Vec<Option<Result<Value, String>>> = vec![None; tasks.len()];
        let mut running: FuturesUnordered<_> = tasks
            .into_iter()
            .enumerate()
            .map(|(index, task)| async move {
                (index, Self::run_prepared(storage, ctx, execution_id, task, log).await)
            })
            .collect();
        while let Some((index, result)) = running.next().await {
            match result {
                // Returned at once; `running` (every other task) is dropped on return
                Err(lost @ WorkflowError::ConcurrentUpdate(_)) => return Err(lost),
                other => outcomes[index] = Some(Self::task_outcome(other)),
            }
        }
        drop(running);

        let mut outputs = Vec::with_capacity(outcomes.len());
        let mut first_error = None;
        for outcome in outcomes.into_iter().flatten() {
            match outcome {
                Ok(output) => outputs.push(output),
                Err(message) => {
                    first_error.get_or_insert(message);
                }
            }
        }
        first_error.map_or(Ok(outputs), |message| Err(WorkflowError::Execution(message)))
    }

    /// Records the failure of a parallel or map step whose tasks failed with `error` (the
    /// `Execution` error of [`Self::run_tasks`]) and returns it. A `ConcurrentUpdate` is
    /// returned as it is, with nothing recorded: the run lost the race (see `run_tasks`).
    async fn fail_task_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        step_exec_id: &str,
        error: WorkflowError,
    ) -> Result<Value, WorkflowError> {
        if matches!(error, WorkflowError::ConcurrentUpdate(_)) {
            return Err(error);
        }
        let message = match &error {
            WorkflowError::Execution(message) => message.clone(),
            other => other.to_string(),
        };
        Self::fail_step(storage, ctx, step_exec_id, &message, error).await
    }

    /// Execute parallel step - run all branches concurrently
    ///
    /// ## Implementation
    /// - Builds every branch step from the config before any branch runs, so a malformed
    ///   branch fails the step without leaving earlier branches running
    /// - Runs the branches concurrently (see [`Self::run_tasks`])
    /// - If any branch fails, the parallel step fails
    /// - Aggregates outputs from all successful branches
    ///
    /// ## Returns
    /// Aggregated output from all branches
    ///
    /// ## Errors
    /// WorkflowError if the config is invalid or any branch fails
    async fn execute_parallel_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &Arc<ResumeLog>,
    ) -> Result<Value, WorkflowError> {
        // A COMPLETED parent skips all its branches; an unfinished one reuses the COMPLETED
        // branches (see `execute_task_step`) and runs only the others
        let parent_step_exec_id =
            match Self::begin_step(storage, ctx, execution_id, step, &input, log).await? {
                Begun::Reused(output) => return Ok(output),
                Begun::Started(id) => id,
            };

        let branches = match Self::prepare_branches(step, &input) {
            Ok(branches) => branches,
            Err(error) => {
                let message = error.to_string();
                return Self::fail_step(storage, ctx, &parent_step_exec_id, &message, error).await;
            }
        };

        match Self::run_tasks(storage, ctx, execution_id, branches, log).await {
            Ok(outputs) => {
                let output = json!({ "branches": outputs });
                Self::complete_step(storage, ctx, &parent_step_exec_id, output).await
            }
            Err(error) => Self::fail_task_step(storage, ctx, &parent_step_exec_id, error).await,
        }
    }

    /// Build the task step of every branch in a parallel step's config.
    fn prepare_branches(step: &Step, input: &Value) -> Result<Vec<PreparedTask>, WorkflowError> {
        let config = step_config_value(step);
        let branches = config
            .get("branches")
            .and_then(|b| b.as_array())
            .ok_or_else(|| {
                WorkflowError::InvalidDefinition(
                    "Parallel step must have 'branches' array in config".to_string(),
                )
            })?;

        branches
            .iter()
            .map(|branch_config| {
                let branch_id = branch_config
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        WorkflowError::InvalidDefinition("Branch must have 'id' field".to_string())
                    })?;
                let branch_step = make_step(
                    branch_id,
                    format!("Branch: {}", branch_id),
                    StepType::StepTypeTask,
                    branch_config.clone(),
                    None,
                    None,
                    None,
                )?;
                Ok(PreparedTask {
                    step: branch_step,
                    input: input.clone(),
                    delay_ms: Self::config_u64(branch_config, "delay_ms")?,
                })
            })
            .collect()
    }

    /// Execute map step - apply iterator to each item in array
    ///
    /// ## Implementation
    /// - Builds every item step from the config before any item runs
    /// - Applies iterator operation to each item
    /// - Respects max_concurrency limit (processes in batches)
    /// - Preserves item order in results
    /// - If any item fails, the map step fails
    ///
    /// ## Returns
    /// Array of results (one per item)
    ///
    /// ## Errors
    /// WorkflowError if the config is invalid or any item processing fails
    async fn execute_map_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &Arc<ResumeLog>,
    ) -> Result<Value, WorkflowError> {
        // A COMPLETED parent skips all its items; an unfinished one reuses the COMPLETED
        // items (`{step}-item-{i}`, see `execute_task_step`) and runs only the others
        let parent_step_exec_id =
            match Self::begin_step(storage, ctx, execution_id, step, &input, log).await? {
                Begun::Reused(output) => return Ok(output),
                Begun::Started(id) => id,
            };

        let plan = match Self::plan_map(step) {
            Ok(plan) => plan,
            Err(error) => {
                let message = error.to_string();
                return Self::fail_step(storage, ctx, &parent_step_exec_id, &message, error).await;
            }
        };

        match Self::run_in_batches(storage, ctx, execution_id, plan, log).await {
            Ok(outputs) => {
                Self::complete_step(storage, ctx, &parent_step_exec_id, json!(outputs)).await
            }
            Err(error) => Self::fail_task_step(storage, ctx, &parent_step_exec_id, error).await,
        }
    }

    /// Build the task step of every item in a map step's config.
    fn plan_map(step: &Step) -> Result<MapPlan, WorkflowError> {
        let config = step_config_value(step);
        let items = config
            .get("items")
            .and_then(|i| i.as_array())
            .ok_or_else(|| {
                WorkflowError::InvalidDefinition(
                    "Map step must have 'items' array in config".to_string(),
                )
            })?;
        if items.is_empty() {
            return Ok(MapPlan {
                tasks: Vec::new(),
                max_concurrency: 1,
            });
        }

        let iterator = config.get("iterator").ok_or_else(|| {
            WorkflowError::InvalidDefinition(
                "Map step must have 'iterator' configuration".to_string(),
            )
        })?;
        // Default: DEFAULT_MAP_CONCURRENCY at once, not all items. Zero would never make progress.
        let max_concurrency = Self::config_u64(&config, "max_concurrency")?
            .unwrap_or(DEFAULT_MAP_CONCURRENCY as u64)
            .max(1);

        let tasks = items
            .iter()
            .enumerate()
            .map(|(index, item)| Self::map_item_task(&step.id, index, item, iterator))
            .collect::<Result<_, _>>()?;
        Ok(MapPlan {
            tasks,
            max_concurrency: usize::try_from(max_concurrency).unwrap_or(usize::MAX),
        })
    }

    /// The task step for one item of a map step; the item is its input.
    fn map_item_task(
        step_id: &str,
        index: usize,
        item: &Value,
        iterator: &Value,
    ) -> Result<PreparedTask, WorkflowError> {
        let mut item_config = iterator.clone();
        // An item can opt into failing
        if item.get("should_fail").and_then(|v| v.as_bool()) == Some(true) {
            if let Some(obj) = item_config.as_object_mut() {
                obj.insert("action".to_string(), json!("fail"));
                obj.insert("error".to_string(), json!("Item failed"));
            }
        }
        let delay_ms = Self::config_u64(&item_config, "delay_ms")?;
        let item_step = make_step(
            map_item_id(step_id, index),
            format!("Map Item {}", index),
            StepType::StepTypeTask,
            item_config,
            None,
            None,
            None,
        )?;
        Ok(PreparedTask {
            step: item_step,
            input: item.clone(),
            delay_ms,
        })
    }

    /// Run the items in batches of `max_concurrency`; the outputs in item order, or the first
    /// failure of the first batch that failed.
    async fn run_in_batches(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        plan: MapPlan,
        log: &Arc<ResumeLog>,
    ) -> Result<Vec<Value>, WorkflowError> {
        let mut pending = plan.tasks;
        let mut outputs = Vec::with_capacity(pending.len());

        while !pending.is_empty() {
            let batch_size = plan.max_concurrency.min(pending.len());
            let batch: Vec<_> = pending.drain(..batch_size).collect();
            let batch_outputs = Self::run_tasks(storage, ctx, execution_id, batch, log).await?;
            outputs.extend(batch_outputs);
        }
        Ok(outputs)
    }

    /// Execute choice step - conditional branching based on input
    ///
    /// ## Implementation
    /// - Evaluates choices in order until one matches
    /// - Supports operators: equals, greater_than, less_than
    /// - Supports JSONPath-style variable extraction ($.field_name)
    /// - Takes default path if no choice matches
    /// - Completes workflow if no match and no default
    ///
    /// ## Returns
    /// Input value (choice doesn't transform data, just controls flow)
    ///
    /// ## Errors
    /// WorkflowError if choice config is invalid; the step is recorded as failed
    async fn execute_choice_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &ResumeLog,
    ) -> Result<StepOutcome, WorkflowError> {
        let step_exec_id =
            match Self::begin_step(storage, ctx, execution_id, step, &input, log).await? {
                // A skipped choice re-derives its path from the decision it recorded
                Begun::Reused(decision) => {
                    return Ok(StepOutcome {
                        output: input,
                        decision: Some(decision),
                    })
                }
                Begun::Started(id) => id,
            };

        match Self::select_branch(&step_config_value(step), &input) {
            Ok(decision) => {
                Self::complete_step(storage, ctx, &step_exec_id, decision.clone()).await?;
                // Choice doesn't transform data
                Ok(StepOutcome {
                    output: input,
                    decision: Some(decision),
                })
            }
            Err(error) => {
                let message = error.to_string();
                Self::fail_step(storage, ctx, &step_exec_id, &message, error).await
            }
        }
    }

    /// The decision a choice step records: the first matching choice that names a `next`,
    /// else the `default`, else no branch. The decision's `choice_taken` names the successor.
    fn select_branch(config: &Value, input: &Value) -> Result<Value, WorkflowError> {
        let no_choices = Vec::new();
        let choices = config
            .get("choices")
            .and_then(|c| c.as_array())
            .unwrap_or(&no_choices);

        for choice in choices {
            let variable = Self::choice_str(choice, "variable")?;
            let operator = Self::choice_str(choice, "operator")?;
            let expected_value = choice.get("value").ok_or_else(|| {
                WorkflowError::InvalidDefinition("Choice must have 'value' field".to_string())
            })?;

            let actual_value = Self::extract_variable(input, variable);
            if !Self::evaluate_condition(&actual_value, operator, expected_value)? {
                continue;
            }
            if let Some(next_step) = choice.get("next").and_then(|n| n.as_str()) {
                return Ok(json!({
                    "choice_taken": next_step,
                    "condition": {
                        "variable": variable,
                        "operator": operator,
                        "value": expected_value
                    }
                }));
            }
        }

        Ok(match config.get("default").and_then(|d| d.as_str()) {
            Some(default_next) => json!({
                "choice_taken": default_next,
                "condition": "default"
            }),
            None => json!({
                "choice_taken": null,
                "condition": "no_match_no_default"
            }),
        })
    }

    /// The string field `field` of a choice.
    fn choice_str<'a>(choice: &'a Value, field: &str) -> Result<&'a str, WorkflowError> {
        choice.get(field).and_then(|v| v.as_str()).ok_or_else(|| {
            WorkflowError::InvalidDefinition(format!("Choice must have '{}' field", field))
        })
    }

    /// Extract variable from JSON value using JSONPath-style syntax
    ///
    /// Supports: $.field_name (extracts field from object)
    fn extract_variable(input: &Value, variable: &str) -> Value {
        let field = variable.strip_prefix("$.").unwrap_or(variable);
        input.get(field).cloned().unwrap_or(Value::Null)
    }

    /// Evaluate condition based on operator
    fn evaluate_condition(
        actual: &Value,
        operator: &str,
        expected: &Value,
    ) -> Result<bool, WorkflowError> {
        let numbers = actual.as_f64().zip(expected.as_f64());
        match operator {
            "equals" => Ok(actual == expected),
            "greater_than" => Ok(numbers.is_some_and(|(a, e)| a > e)),
            "less_than" => Ok(numbers.is_some_and(|(a, e)| a < e)),
            _ => Err(WorkflowError::InvalidDefinition(format!(
                "Unknown operator: {}",
                operator
            ))),
        }
    }

    /// Execute wait step - delays execution for a specified duration or until a timestamp
    ///
    /// ## Implementation
    /// - Supports duration in milliseconds (duration_ms) or seconds (duration_secs)
    /// - Supports waiting until a specific timestamp (until)
    /// - Past timestamps or zero duration complete immediately
    /// - Input passes through unchanged (no transformation)
    ///
    /// ## Returns
    /// Input value unchanged (passthrough)
    ///
    /// ## Errors
    /// WorkflowError if step config is invalid; the step is recorded as failed
    async fn execute_wait_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &ResumeLog,
    ) -> Result<Value, WorkflowError> {
        // A wait that was RUNNING at the crash restarts its full duration: the executor keeps
        // no record of how much of it had passed. A COMPLETED wait is skipped.
        let step_exec_id =
            match Self::begin_step(storage, ctx, execution_id, step, &input, log).await? {
                Begun::Reused(output) => return Ok(output),
                Begun::Started(id) => id,
            };

        let wait = match Self::wait_duration(&step_config_value(step), chrono::Utc::now()) {
            Ok(wait) => wait,
            Err(error) => {
                let message = error.to_string();
                return Self::fail_step(storage, ctx, &step_exec_id, &message, error).await;
            }
        };
        if !wait.is_zero() {
            sleep(wait).await;
        }

        // Passthrough
        Self::complete_step(storage, ctx, &step_exec_id, input).await
    }

    /// How long a wait step waits, given the time `now`.
    ///
    /// `duration_ms`, `duration_secs` (fractions allowed) and `until` (an RFC 3339 timestamp;
    /// one in the past waits zero) are tried in that order.
    ///
    /// # Errors
    /// `InvalidDefinition` for a duration that is negative, not a number or too large to
    /// represent, an unparsable timestamp, or a config with none of the three keys.
    fn wait_duration(
        config: &Value,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Duration, WorkflowError> {
        if let Some(duration_ms) = Self::config_u64(config, "duration_ms")? {
            return Ok(Duration::from_millis(duration_ms));
        }
        match config.get("duration_secs") {
            None | Some(Value::Null) => {}
            Some(secs) => {
                let secs = secs.as_f64().ok_or_else(|| {
                    WorkflowError::InvalidDefinition("'duration_secs' must be a number".to_string())
                })?;
                return Duration::try_from_secs_f64(secs).map_err(|e| {
                    WorkflowError::InvalidDefinition(format!(
                        "'duration_secs' is not a valid duration: {}",
                        e
                    ))
                });
            }
        }
        if let Some(until) = config.get("until").and_then(|v| v.as_str()) {
            let until_time = chrono::DateTime::parse_from_rfc3339(until).map_err(|_| {
                WorkflowError::InvalidDefinition(format!(
                    "Invalid timestamp format in Wait step: {}",
                    until
                ))
            })?;
            // A negative difference is a timestamp in the past: no wait
            return Ok(until_time
                .signed_duration_since(now)
                .to_std()
                .unwrap_or(Duration::ZERO));
        }
        Err(WorkflowError::InvalidDefinition(
            "Wait step requires 'duration_ms', 'duration_secs', or 'until' config".to_string(),
        ))
    }

    /// Execute signal step - waits for external signal (Awakeable pattern)
    ///
    /// ## Implementation
    /// - Polls for signal by name (config.signal_name) with a backoff capped at one second
    /// - Optional timeout (config.timeout_ms); without one the step waits until cancelled
    /// - Merges input with signal payload when received
    /// - Fails if timeout expires without signal
    ///
    /// ## Returns
    /// Merged input + signal payload
    ///
    /// ## Errors
    /// WorkflowError if timeout expires or config is invalid; the step is recorded as failed
    async fn execute_signal_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &ResumeLog,
    ) -> Result<Value, WorkflowError> {
        // A COMPLETED signal step is skipped and its merged output (which holds the payload
        // it consumed) feeds the next step. A signal consumed by a step that was RUNNING at
        // the crash is lost: the signal is gone from the storage, so the re-run waits for a
        // new one (the storage keeps no history of consumed signals to re-read).
        let step_exec_id =
            match Self::begin_step(storage, ctx, execution_id, step, &input, log).await? {
                Begun::Reused(output) => return Ok(output),
                Begun::Started(id) => id,
            };

        let config = step_config_value(step);
        let (signal_name, timeout) = match Self::signal_config(&config) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = error.to_string();
                return Self::fail_step(storage, ctx, &step_exec_id, &message, error).await;
            }
        };

        // A storage error while waiting fails the step as well; it must not stay RUNNING
        let received =
            Self::wait_for_signal(storage, ctx, execution_id, signal_name, timeout).await;
        match received {
            Err(error) => {
                let message = error.to_string();
                Self::fail_step(storage, ctx, &step_exec_id, &message, error).await
            }
            Ok(Some(payload)) => {
                let merged = Self::merge_json_objects(&input, &payload);
                Self::complete_step(storage, ctx, &step_exec_id, merged).await
            }
            Ok(None) => {
                let message = format!(
                    "Signal '{}' not received within {}ms timeout",
                    signal_name,
                    timeout.map_or(0, |t| t.as_millis())
                );
                let error = WorkflowError::Execution(message.clone());
                Self::fail_step(storage, ctx, &step_exec_id, &message, error).await
            }
        }
    }

    /// The signal name and optional timeout of a signal step's config.
    fn signal_config(config: &Value) -> Result<(&str, Option<Duration>), WorkflowError> {
        let signal_name = config
            .get("signal_name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                WorkflowError::InvalidDefinition(
                    "Signal step requires 'signal_name' in config".to_string(),
                )
            })?;
        let timeout = Self::config_u64(config, "timeout_ms")?.map(Duration::from_millis);
        Ok((signal_name, timeout))
    }

    /// Delay before re-checking a signal after `checks` checks without one: starts at
    /// [`SIGNAL_POLL_INITIAL`], doubles, stays at [`SIGNAL_POLL_MAX`], and is reduced by up to
    /// [`SIGNAL_POLL_JITTER`] at random.
    fn signal_poll_delay(checks: u32, rng: &mut impl Rng) -> Duration {
        let policy = RetryPolicy {
            initial_delay: Some(prost_types::Duration {
                seconds: 0,
                nanos: SIGNAL_POLL_INITIAL.subsec_nanos() as i32,
            }),
            max_delay: Some(prost_types::Duration {
                seconds: SIGNAL_POLL_MAX.as_secs() as i64,
                nanos: 0,
            }),
            backoff_multiplier: 2.0,
            jitter_ratio: SIGNAL_POLL_JITTER,
            ..Default::default()
        };
        compute_backoff(&policy, checks.saturating_add(1), rng)
    }

    /// The delay before the check after `checks` empty ones, or `None` if the time `remaining`
    /// until the deadline (`None` for no deadline) is used up. The delay never runs past the
    /// deadline.
    fn next_signal_delay(
        checks: u32,
        remaining: Option<Duration>,
        rng: &mut impl Rng,
    ) -> Option<Duration> {
        let delay = Self::signal_poll_delay(checks, rng);
        match remaining {
            None => Some(delay),
            Some(remaining) if remaining.is_zero() => None,
            Some(remaining) => Some(delay.min(remaining)),
        }
    }

    /// Consume the signal `signal_name` as soon as it exists; `None` once `timeout` has passed
    /// without one. The signal is checked once more at the deadline, so a signal that arrives
    /// during the last delay is not missed.
    async fn wait_for_signal(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
        timeout: Option<Duration>,
    ) -> Result<Option<Value>, WorkflowError> {
        // A timeout too large for the clock to represent never expires
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        let mut checks = 0u32;
        loop {
            if let Some(payload) = storage.check_signal(ctx, execution_id, signal_name).await? {
                return Ok(Some(payload));
            }
            let remaining =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            // The generator is not `Send`, so it must be gone before the sleep below
            let next_delay = {
                let mut rng = rand::thread_rng();
                Self::next_signal_delay(checks, remaining, &mut rng)
            };
            let Some(delay) = next_delay else {
                return Ok(None);
            };
            checks = checks.saturating_add(1);
            sleep(delay).await;
        }
    }

    /// Merge two JSON objects (for Signal step output)
    ///
    /// ## Purpose
    /// Combines workflow input with signal payload.
    /// Signal payload values override input values for same keys.
    ///
    /// ## Arguments
    /// * `base` - Base JSON object (workflow input)
    /// * `overlay` - Overlay JSON object (signal payload)
    ///
    /// ## Returns
    /// Merged JSON object; `base` unchanged for a null overlay, which is a signal without a
    /// payload
    fn merge_json_objects(base: &Value, overlay: &Value) -> Value {
        match (base, overlay) {
            (_, Value::Null) => base.clone(),
            (Value::Object(base_map), Value::Object(overlay_map)) => {
                let mut result = base_map.clone();
                for (key, value) in overlay_map {
                    result.insert(key.clone(), value.clone());
                }
                Value::Object(result)
            }
            // A payload that is not an object cannot be merged into keys, so it replaces the data
            _ => overlay.clone(),
        }
    }

    /// Execute a task step with retry logic (also the unit a parallel branch or map item runs)
    ///
    /// ## Implementation
    /// - Records one step execution per attempt
    /// - Retries after the policy's backoff while attempts remain
    ///
    /// ## Returns
    /// The step output on success
    ///
    /// ## Errors
    /// WorkflowError if the step fails after all attempts
    async fn execute_task_step(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &ResumeLog,
    ) -> Result<Value, WorkflowError> {
        // The one skip rule for top-level tasks, parallel branches and map items alike
        if let Some(output) = log.reusable_output(&step.id, &input) {
            return Ok(output);
        }

        let retry_policy = step.retry.as_ref();
        let max_attempts = retry_policy.map(|p| p.max_attempts).unwrap_or(1);
        // Attempts a crashed run recorded count against the budget: the step continues at
        // the next attempt number. The recovery run is always granted that one attempt, even
        // if the interrupted one was the last the policy allows (a step without a retry
        // policy would otherwise never be resumable after a crash).
        let first_attempt = Self::supersede_interrupted(storage, ctx, log, &step.id).await?;
        let last_attempt = if first_attempt == 1 {
            max_attempts
        } else {
            max_attempts.max(first_attempt)
        };

        let mut last_error: Option<String> = None;
        for attempt in first_attempt..=last_attempt {
            match Self::run_attempt(storage, ctx, execution_id, step, &input, attempt).await? {
                Ok(output) => return Ok(output),
                Err(message) => last_error = Some(message),
            }
            if attempt < last_attempt {
                if let Some(policy) = retry_policy {
                    // The generator is not `Send`, so it must be gone before the sleep
                    let delay = compute_backoff(policy, attempt, &mut rand::thread_rng());
                    sleep(delay).await;
                }
            }
        }

        // All retries exhausted
        Err(WorkflowError::Execution(format!(
            "Step {} failed after {} attempts: {}",
            step.id,
            last_attempt,
            last_error.unwrap_or_else(|| "Unknown error".to_string())
        )))
    }

    /// Run one attempt of a task step and record it.
    ///
    /// The outer error is a storage failure; the inner result is the outcome of the attempt,
    /// whose failure message is also recorded on the attempt's step execution.
    async fn run_attempt(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: &Value,
        attempt: u32,
    ) -> Result<Result<Value, String>, WorkflowError> {
        let step_exec_id = storage
            .create_step_execution_with_attempt(ctx, execution_id, &step.id, input.clone(), attempt)
            .await?;

        match Self::simulate_step_execution(step, input, attempt) {
            Ok(output) => {
                Self::complete_step(storage, ctx, &step_exec_id, output.clone()).await?;
                Ok(Ok(output))
            }
            Err(message) => {
                storage
                    .complete_step_execution(
                        ctx,
                        &step_exec_id,
                        StepStatus::StepStatusFailed,
                        None,
                        Some(message.clone()),
                    )
                    .await?;
                Ok(Err(message))
            }
        }
    }
}

#[cfg(test)]
mod resume_tests;

#[cfg(test)]
mod tests {
    use super::*;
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

    /// Every step execution of `execution_id`, oldest first, read three rows per page so that
    /// even a short history crosses page boundaries.
    pub(super) async fn full_history(
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<Vec<StepExecution>, WorkflowError> {
        let mut history = Vec::new();
        let mut request = crate::storage::PageRequest::first(3);
        loop {
            let page = storage.get_step_execution_history(ctx, execution_id, request).await?;
            history.extend(page.items);
            match crate::storage::PageRequest::following(3, page.next) {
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

        let execution_id = WorkflowExecutor::start_execution(
            &storage,
            &ctx,
            "test",
            "1.0",
            json!({"test": "input"}),
        )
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

        let result =
            WorkflowExecutor::start_execution(&storage, &ctx, "non-existent", "1.0", json!({}))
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

        let execution_id =
            WorkflowExecutor::start_execution(&storage, &ctx, "parallel-invalid", "1.0", json!({}))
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

        let execution_id =
            WorkflowExecutor::start_execution(&storage, &ctx, "map-invalid", "1.0", json!({}))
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

        let execution_id =
            WorkflowExecutor::start_execution(&storage, &ctx, "map-no-iterator", "1.0", json!({}))
                .await
                .unwrap();

        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(
            execution.execution_status(),
            ExecutionStatus::ExecutionStatusFailed
        );
    }

    #[tokio::test]
    async fn test_task_retries_wait_for_the_policy_backoff() {
        let storage = in_memory_storage().await;
        let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
        let policy = RetryPolicy {
            max_attempts: 3,
            backoff_multiplier: 2.0,
            initial_delay: Some(prost_types::Duration { seconds: 0, nanos: 100_000_000 }),
            max_delay: Some(prost_types::Duration { seconds: 10, nanos: 0 }),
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

        let execution_id = run_in_virtual_time(WorkflowExecutor::start_execution(
            &storage,
            &ctx,
            "wf",
            "1.0",
            json!({}),
        ))
        .await
        .unwrap();

        // Delays of at least half the schedule 100 ms, 200 ms (the jittered part is random)
        assert!(started.elapsed() >= Duration::from_millis(150));
        let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[2].step_status(), StepStatus::StepStatusCompleted);
    }

    #[test]
    fn test_simulate_step_execution_actions() {
        let step_succeed = make_step(
            "test",
            "Test",
            StepType::StepTypeTask,
            json!({"action": "succeed"}),
            None,
            None,
            None,
        )
        .unwrap();
        let result = WorkflowExecutor::simulate_step_execution(&step_succeed, &json!({}), 1);
        assert!(result.is_ok());

        let step_fail = make_step(
            "test",
            "Test",
            StepType::StepTypeTask,
            json!({"action": "fail", "error": "Test error"}),
            None,
            None,
            None,
        )
        .unwrap();
        let result = WorkflowExecutor::simulate_step_execution(&step_fail, &json!({}), 1);
        assert_eq!(result.unwrap_err(), "Test error");

        let step_generate = make_step(
            "test",
            "Test",
            StepType::StepTypeTask,
            json!({"action": "generate"}),
            None,
            None,
            None,
        )
        .unwrap();
        let result = WorkflowExecutor::simulate_step_execution(&step_generate, &json!({}), 1);
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.get("generated_data").is_some());
        assert!(output.get("timestamp").is_some());

        let step_transform = make_step(
            "test",
            "Test",
            StepType::StepTypeTask,
            json!({"action": "transform", "operation": "uppercase"}),
            None,
            None,
            None,
        )
        .unwrap();
        let result = WorkflowExecutor::simulate_step_execution(&step_transform, &json!("hello"), 1);
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.get("result").and_then(|v| v.as_str()), Some("HELLO"));

        let step_multiply = make_step(
            "test",
            "Test",
            StepType::StepTypeTask,
            json!({"action": "multiply", "factor": 3}),
            None,
            None,
            None,
        )
        .unwrap();
        let result = WorkflowExecutor::simulate_step_execution(&step_multiply, &json!(5), 1);
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.get("result").and_then(|v| v.as_u64()), Some(15));
    }

    #[test]
    fn test_simulate_step_execution_flaky() {
        let step = make_step(
            "test",
            "Test",
            StepType::StepTypeTask,
            json!({"action": "flaky", "fail_count": 2}),
            None,
            None,
            None,
        )
        .unwrap();

        // First attempt should fail
        let result = WorkflowExecutor::simulate_step_execution(&step, &json!({}), 1);
        assert_eq!(result.unwrap_err(), "Flaky failure (attempt 1)");

        // Second attempt should fail
        let result = WorkflowExecutor::simulate_step_execution(&step, &json!({}), 2);
        assert_eq!(result.unwrap_err(), "Flaky failure (attempt 2)");

        // Third attempt should succeed
        let result = WorkflowExecutor::simulate_step_execution(&step, &json!({}), 3);
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(
            output.get("succeeded_on_attempt").and_then(|v| v.as_u64()),
            Some(3)
        );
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

        let execution_id =
            WorkflowExecutor::start_execution(&storage, &ctx, "invalid-next", "1.0", json!({}))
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

        let execution_id =
            WorkflowExecutor::start_execution(&storage, &ctx, "parallel-no-id", "1.0", json!({}))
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
        let execution_id = WorkflowExecutor::start_execution(&storage, &ctx, "wf", "1.0", input)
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
        assert_eq!(history.len(), 1, "only the parent step may have a record: {history:?}");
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusCompleted);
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusCompleted);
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusCompleted);
    }

    #[tokio::test]
    async fn test_map_step_failure_fails_the_step_and_the_execution() {
        let (execution, history) = run_single_step(
            StepType::StepTypeMap,
            json!({"items": [1, {"should_fail": true}], "iterator": {"action": "succeed"}}),
            json!({}),
        )
        .await;

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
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
            .save_definition(&ctx, &make_workflow_definition("wf", "Workflow", "1.0", steps))
            .await
            .unwrap();

        let execution_id =
            WorkflowExecutor::start_execution(&storage, &ctx, "wf", "1.0", json!({"n": 9}))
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
        assert!(history[0].error.contains("Choice must have 'variable' field"));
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
        assert_eq!(WorkflowExecutor::config_u64(&config, "ok").unwrap(), Some(5));
        assert_eq!(WorkflowExecutor::config_u64(&config, "missing").unwrap(), None);
        assert_eq!(WorkflowExecutor::config_u64(&config, "nothing").unwrap(), None);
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
    fn test_multiply_rejects_input_and_results_it_cannot_represent() {
        let step = |config: Value| {
            make_step("m", "m", StepType::StepTypeTask, config, None, None, None).unwrap()
        };
        let multiply = step(json!({"action": "multiply", "factor": 2}));
        let negative = WorkflowExecutor::simulate_step_execution(&multiply, &json!(-3), 1);
        assert!(negative.unwrap_err().contains("non-negative whole number"));
        let text = WorkflowExecutor::simulate_step_execution(&multiply, &json!("3"), 1);
        assert_eq!(
            text.unwrap_err(),
            "multiply needs a non-negative whole number as input"
        );
        let huge = step(json!({"action": "multiply", "factor": 1u64 << 52}));
        let overflow = WorkflowExecutor::simulate_step_execution(&huge, &json!(1u64 << 52), 1);
        assert_eq!(overflow.unwrap_err(), "multiply overflowed");
    }

    #[test]
    fn test_flaky_step_with_an_invalid_fail_count_fails() {
        let step = make_step(
            "f",
            "f",
            StepType::StepTypeTask,
            json!({"action": "flaky", "fail_count": -1}),
            None,
            None,
            None,
        )
        .unwrap();
        let result = WorkflowExecutor::simulate_step_execution(&step, &json!({}), 1);
        assert!(result.unwrap_err().contains("fail_count"));
    }

    #[test]
    fn test_wait_duration_reads_each_unit() {
        let now = chrono::Utc::now();
        let wait = |config: Value| WorkflowExecutor::wait_duration(&config, now);
        assert_eq!(wait(json!({"duration_ms": 250})).unwrap(), Duration::from_millis(250));
        assert_eq!(wait(json!({"duration_secs": 1.5})).unwrap(), Duration::from_millis(1500));

        let in_ten_secs = (now + chrono::Duration::seconds(10)).to_rfc3339();
        assert_eq!(wait(json!({"until": in_ten_secs})).unwrap(), Duration::from_secs(10));
        let ten_secs_ago = (now - chrono::Duration::seconds(10)).to_rfc3339();
        assert_eq!(wait(json!({"until": ten_secs_ago})).unwrap(), Duration::ZERO);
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
        assert!(history[0].error.contains("duration_secs"));
    }

    #[tokio::test]
    async fn test_wait_step_waits_the_configured_time_and_passes_the_input_through() {
        let (storage, ctx) =
            single_step_workflow(StepType::StepTypeWait, json!({"duration_ms": 5000})).await;
        let started = Instant::now();

        let execution_id = run_in_virtual_time(WorkflowExecutor::start_execution(
            &storage,
            &ctx,
            "wf",
            "1.0",
            json!({"k": 1}),
        ))
        .await
        .unwrap();

        assert!(started.elapsed() >= Duration::from_millis(5000));
        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusCompleted);
        assert_eq!(execution.output_value(), Some(json!({"k": 1})));
    }

    /// The longest delay after `checks` empty checks: the schedule without jitter.
    fn signal_poll_cap(checks: u32) -> Duration {
        let doublings = 1u32.checked_shl(checks).unwrap_or(u32::MAX);
        SIGNAL_POLL_INITIAL.saturating_mul(doublings).min(SIGNAL_POLL_MAX)
    }

    #[test]
    fn test_signal_polling_backs_off_to_a_cap_within_the_jitter() {
        let mut rng = StdRng::seed_from_u64(7);
        for checks in (0..20).chain([1000]) {
            let cap = signal_poll_cap(checks);
            let delay = WorkflowExecutor::signal_poll_delay(checks, &mut rng);
            assert!(delay <= cap, "{delay:?} after {checks} checks exceeds {cap:?}");
            assert!(delay >= cap / 2, "{delay:?} after {checks} checks is below half of {cap:?}");
        }
        assert_eq!(signal_poll_cap(0), SIGNAL_POLL_INITIAL);
        assert_eq!(signal_poll_cap(1000), SIGNAL_POLL_MAX);
    }

    #[test]
    fn test_signal_polling_delays_are_randomized() {
        let mut rng = StdRng::seed_from_u64(7);
        let delays: std::collections::HashSet<_> = (0..50)
            .map(|_| WorkflowExecutor::signal_poll_delay(9, &mut rng))
            .collect();
        assert!(delays.len() > 1, "every delay was {delays:?}");
    }

    #[tokio::test]
    async fn test_signal_step_without_a_signal_name_fails_the_step() {
        let (execution, history) =
            run_single_step(StepType::StepTypeSignal, json!({}), json!({})).await;

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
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

        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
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
        run_in_virtual_time(WorkflowExecutor::execute_from_state(
            &storage,
            &ctx,
            &execution_id,
        ))
        .await
        .unwrap();

        assert!(started.elapsed() >= Duration::from_millis(5000));
        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
        let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
        assert_eq!(history[0].step_status(), StepStatus::StepStatusFailed);
        assert_eq!(history[0].error, "Signal 'go' not received within 5000ms timeout");
    }

    #[tokio::test]
    async fn test_signal_step_with_a_zero_timeout_checks_once_and_fails() {
        let (storage, ctx) = single_step_workflow(
            StepType::StepTypeSignal,
            json!({"signal_name": "go", "timeout_ms": 0}),
        )
        .await;
        let execution_id = pending_execution(&storage, &ctx).await;

        WorkflowExecutor::execute_from_state(&storage, &ctx, &execution_id)
            .await
            .unwrap();

        let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
        assert_eq!(history[0].error, "Signal 'go' not received within 0ms timeout");
        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusFailed);
    }

    #[test]
    fn test_signal_delay_never_runs_past_the_deadline() {
        let mut rng = StdRng::seed_from_u64(3);
        let mut delay = |checks, remaining| {
            WorkflowExecutor::next_signal_delay(checks, remaining, &mut rng)
        };
        // No deadline: the backoff schedule applies
        let first = delay(0, None).unwrap();
        assert!(first >= SIGNAL_POLL_INITIAL / 2 && first <= SIGNAL_POLL_INITIAL);
        let capped = delay(50, None).unwrap();
        assert!(capped >= SIGNAL_POLL_MAX / 2 && capped <= SIGNAL_POLL_MAX);
        // A deadline closer than the next delay shortens it
        assert_eq!(delay(50, Some(Duration::from_millis(3))), Some(Duration::from_millis(3)));
        let far = delay(0, Some(Duration::from_secs(60))).unwrap();
        assert!(far >= SIGNAL_POLL_INITIAL / 2 && far <= SIGNAL_POLL_INITIAL);
        // At the deadline the wait is over
        assert_eq!(delay(0, Some(Duration::ZERO)), None);
    }

    #[test]
    fn test_a_signal_without_a_payload_leaves_the_data_unchanged() {
        let base = json!({"k": 1});
        assert_eq!(WorkflowExecutor::merge_json_objects(&base, &Value::Null), base);
        assert_eq!(
            WorkflowExecutor::merge_json_objects(&base, &json!({"k": 2, "extra": true})),
            json!({"k": 2, "extra": true})
        );
        // A payload that is not an object replaces the data
        assert_eq!(WorkflowExecutor::merge_json_objects(&base, &json!(5)), json!(5));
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
            tokio::join!(
                WorkflowExecutor::execute_from_state(&storage, &ctx, &execution_id),
                sender
            )
        })
        .await
        .expect("the signal step never finished");
        run.unwrap();

        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusCompleted);
        assert_eq!(execution.output_value(), Some(json!({"base": 1, "approved": true})));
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

        WorkflowExecutor::execute_from_state(&storage, &ctx, &execution_id)
            .await
            .unwrap();

        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(execution.execution_status(), ExecutionStatus::ExecutionStatusCompleted);
        assert_eq!(execution.output_value(), Some(json!({"base": 1})));
    }

    /// The number of tasks alive on the runtime of the calling test.
    pub(super) fn alive_tasks() -> usize {
        tokio::runtime::Handle::current().metrics().num_alive_tasks()
    }

    /// Lets the short tasks sqlx spawns to return a connection to its pool finish, so that the
    /// count of live tasks is the baseline of the tasks a step spawns.
    pub(super) async fn settled_task_count() -> usize {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        alive_tasks()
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
            let mut run =
                Box::pin(WorkflowExecutor::execute_from_state(&storage, &ctx, &execution_id));
            drive_until_the_tasks_wait(&mut run, &storage, &ctx, &execution_id).await;
            // The tasks run inside the future: the runtime has no task beyond the baseline
            assert!(settled_task_count().await <= baseline, "a task was spawned for the tasks");
            let before = full_history(&storage, &ctx, &execution_id).await.unwrap();
            assert_eq!(before.len(), 1, "only the parent step may have a record: {before:?}");
            assert_eq!(before[0].step_id, "the-step");
            assert_eq!(before[0].step_status(), StepStatus::StepStatusRunning);

            drop(run);
            tokio::time::advance(Duration::from_millis(DROP_TEST_DELAY_MS * 2)).await;
            assert!(settled_task_count().await <= baseline, "a task outlived the execution");
            let after = full_history(&storage, &ctx, &execution_id).await.unwrap();
            assert_eq!(after, before, "a task wrote a record after the execution was dropped");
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
        let plan = WorkflowExecutor::plan_map(&step).unwrap();
        assert_eq!(plan.tasks.len(), DEFAULT_MAP_CONCURRENCY + 1);
        assert_eq!(plan.max_concurrency, DEFAULT_MAP_CONCURRENCY);
    }

    #[tokio::test]
    async fn test_saving_a_step_wider_than_the_limit_is_refused() {
        let storage = in_memory_storage().await;
        let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
        let config = json!({"items": vec![1; MAX_STEP_WIDTH + 1], "iterator": {"action": "succeed"}});
        let step =
            make_step("the-step", "The Step", StepType::StepTypeMap, config, None, None, None).unwrap();
        let def = make_workflow_definition("wf", "Workflow", "1.0", vec![step]);

        match storage.save_definition(&ctx, &def).await {
            Err(WorkflowError::InvalidDefinition(message)) => {
                assert!(message.contains("'the-step'") && message.contains("items"), "{message}")
            }
            other => panic!("expected InvalidDefinition, got {other:?}"),
        }
    }
}
