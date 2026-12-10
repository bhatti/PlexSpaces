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

//! Step bookkeeping and the shared task-running helpers.

use super::*;

impl WorkflowExecutor {
    /// Begins a step that records a parent row (parallel, map, choice, wait, signal): the
    /// recorded output of its COMPLETED run if the log has one for this input, otherwise a
    /// fresh RUNNING row after closing the rows of an interrupted run.
    pub(super) async fn begin_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: &Value,
        log: &ResumeLog,
    ) -> Result<Begun, WorkflowError> {
        if let Some(output) = log.reusable_output(&step.id, input) {
            return Ok(Begun::Reused(output));
        }
        let attempt = self.supersede_interrupted(ctx, log, &step.id).await?;
        let step_exec_id = self
            .storage
            .create_step_execution_with_attempt(ctx, execution_id, &step.id, input.clone(), attempt)
            .await?;
        Ok(Begun::Started(step_exec_id))
    }

    /// Execute a single step with retry logic
    ///
    /// ## Implementation
    /// - Detects step type (Task, Parallel, Map, etc.)
    /// - For Task: Runs the step through the step dispatcher
    /// - For Parallel: Executes branches concurrently
    /// - Respects retry policy if configured
    /// - Records step execution history
    ///
    /// ## Returns
    /// Step output on success
    ///
    /// ## Errors
    /// WorkflowError if step fails after all retries
    pub(super) async fn execute_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &Arc<ResumeLog>,
    ) -> Result<StepOutcome, WorkflowError> {
        match step_type(step) {
            StepType::StepTypeChoice => {
                self.execute_choice_step(ctx, execution_id, step, input, log)
                    .await
            }
            StepType::StepTypeParallel => self
                .execute_parallel_step(ctx, execution_id, step, input, log)
                .await
                .map(StepOutcome::data),
            StepType::StepTypeMap => self
                .execute_map_step(ctx, execution_id, step, input, log)
                .await
                .map(StepOutcome::data),
            StepType::StepTypeWait => self
                .execute_wait_step(ctx, execution_id, step, input, log)
                .await
                .map(StepOutcome::data),
            StepType::StepTypeSignal => self
                .execute_signal_step(ctx, execution_id, step, input, log)
                .await
                .map(StepOutcome::data),
            // Regular task execution with retry logic
            _ => self
                .execute_task_step(ctx, execution_id, step, input, log)
                .await
                .map(StepOutcome::data),
        }
    }

    /// A non-negative whole number out of a JSON value.
    ///
    /// Values round-trip through protobuf numbers (f64), so a whole number may arrive as a
    /// float; negative, fractional, non-finite and inexact values are `None`, never a
    /// silently converted number.
    pub(crate) fn json_as_u64(v: &Value) -> Option<u64> {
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
    pub(crate) fn config_u64(config: &Value, key: &str) -> Result<Option<u64>, WorkflowError> {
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

    /// Record `output` as the result of the step execution and return it.
    pub(super) async fn complete_step(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
        output: Value,
    ) -> Result<Value, WorkflowError> {
        self.storage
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
    pub(super) async fn fail_step<T>(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
        message: &str,
        error: WorkflowError,
    ) -> Result<T, WorkflowError> {
        self.storage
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
    pub(super) fn task_outcome(result: Result<Value, WorkflowError>) -> Result<Value, String> {
        result.map_err(|error| error.to_string())
    }

    /// Run `task` after its optional delay.
    pub(super) async fn run_prepared(
        &self,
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
        self.execute_task_step(ctx, execution_id, &task.step, task.input, log)
            .await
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
    pub(super) async fn run_tasks(
        &self,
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
                (index, self.run_prepared(ctx, execution_id, task, log).await)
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
    pub(super) async fn fail_task_step(
        &self,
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
        self.fail_step(ctx, step_exec_id, &message, error).await
    }

}
