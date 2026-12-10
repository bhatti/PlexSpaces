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

//! Task steps: the retry loop around one dispatch.

use super::*;

impl WorkflowExecutor {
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
    pub(super) fn merge_json_objects(base: &Value, overlay: &Value) -> Value {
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
    pub(super) async fn execute_task_step(
        &self,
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
        let first_attempt = self.supersede_interrupted(ctx, log, &step.id).await?;
        let last_attempt = if first_attempt == 1 {
            max_attempts
        } else {
            max_attempts.max(first_attempt)
        };

        let mut last_error: Option<String> = None;
        for attempt in first_attempt..=last_attempt {
            match self
                .run_attempt(ctx, execution_id, step, &input, attempt)
                .await?
            {
                Ok(output) => return Ok(output),
                // A step that is not runnable as configured fails the same way every time
                Err(error @ StepDispatchError::InvalidStep(_)) => {
                    return Err(WorkflowError::Execution(format!(
                        "Step {} failed after {} attempts: {}",
                        step.id,
                        attempt - first_attempt + 1,
                        error
                    )));
                }
                Err(error) => last_error = Some(error.to_string()),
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
    pub(super) async fn run_attempt(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: &Value,
        attempt: u32,
    ) -> Result<Result<Value, StepDispatchError>, WorkflowError> {
        let step_exec_id = self
            .storage
            .create_step_execution_with_attempt(ctx, execution_id, &step.id, input.clone(), attempt)
            .await?;

        let call = StepCall {
            execution_id,
            step,
            input,
            attempt,
        };
        match self.dispatcher.dispatch(ctx, call).await {
            Ok(output) => {
                self.complete_step(ctx, &step_exec_id, output.clone())
                    .await?;
                Ok(Ok(output))
            }
            Err(error) => {
                self.storage
                    .complete_step_execution(
                        ctx,
                        &step_exec_id,
                        StepStatus::StepStatusFailed,
                        None,
                        Some(error.to_string()),
                    )
                    .await?;
                Ok(Err(error))
            }
        }
    }
}
