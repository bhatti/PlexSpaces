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

//! Parallel and map steps.

use super::*;

impl WorkflowExecutor {
    /// Execute parallel step - run all branches concurrently
    ///
    /// - Builds every branch step from the config before any branch runs, so a malformed
    ///   branch fails the step without leaving earlier branches running
    /// - Runs the branches concurrently (see [`Self::run_tasks`])
    /// - If any branch fails, the parallel step fails
    /// - Aggregates outputs from all successful branches
    ///
    /// # Returns
    /// Aggregated output from all branches
    ///
    /// # Errors
    /// WorkflowError if the config is invalid or any branch fails
    pub(super) async fn execute_parallel_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &Arc<ResumeLog>,
    ) -> Result<Value, WorkflowError> {
        // A COMPLETED parent skips all its branches; an unfinished one reuses the COMPLETED
        // branches (see `execute_task_step`) and runs only the others
        let parent_step_exec_id = match self
            .begin_step(ctx, execution_id, step, &input, log)
            .await?
        {
            Begun::Reused(output) => return Ok(output),
            Begun::Started(id) => id,
        };

        let branches =
            match Self::prepare_branches(step, &input, self.fan_out.max_parallel_branches) {
                Ok(branches) => branches,
                Err(error) => {
                    let message = error.to_string();
                    return self
                        .fail_step(ctx, &parent_step_exec_id, &message, error)
                        .await;
                }
            };

        match self.run_tasks(ctx, execution_id, branches, log).await {
            Ok(outputs) => {
                let output = json!({ "branches": outputs });
                self.complete_step(ctx, &parent_step_exec_id, output).await
            }
            Err(error) => self.fail_task_step(ctx, &parent_step_exec_id, error).await,
        }
    }

    /// Build the task step of every branch in a parallel step's config.
    pub(super) fn prepare_branches(
        step: &Step,
        input: &Value,
        max_branches: usize,
    ) -> Result<Vec<PreparedTask>, WorkflowError> {
        let config = step_config_value(step);
        let branches = config
            .get("branches")
            .and_then(|b| b.as_array())
            .ok_or_else(|| {
                WorkflowError::InvalidDefinition(
                    "Parallel step must have 'branches' array in config".to_string(),
                )
            })?;
        if branches.len() > max_branches {
            return Err(WorkflowError::InvalidDefinition(format!(
                "Parallel step '{}' has {} branches, above the node limit of {}",
                step.id,
                branches.len(),
                max_branches
            )));
        }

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
    /// - Builds every item step from the config before any item runs
    /// - Applies iterator operation to each item
    /// - Respects max_concurrency limit (processes in batches)
    /// - Preserves item order in results
    /// - If any item fails, the map step fails
    ///
    /// # Returns
    /// Array of results (one per item)
    ///
    /// # Errors
    /// WorkflowError if the config is invalid or any item processing fails
    pub(super) async fn execute_map_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &Arc<ResumeLog>,
    ) -> Result<Value, WorkflowError> {
        // A COMPLETED parent skips all its items; an unfinished one reuses the COMPLETED
        // items (`{step}-item-{i}`, see `execute_task_step`) and runs only the others
        let parent_step_exec_id = match self
            .begin_step(ctx, execution_id, step, &input, log)
            .await?
        {
            Begun::Reused(output) => return Ok(output),
            Begun::Started(id) => id,
        };

        let plan = match Self::plan_map(step, self.fan_out) {
            Ok(plan) => plan,
            Err(error) => {
                let message = error.to_string();
                return self
                    .fail_step(ctx, &parent_step_exec_id, &message, error)
                    .await;
            }
        };

        match self.run_in_batches(ctx, execution_id, plan, log).await {
            Ok(outputs) => {
                self.complete_step(ctx, &parent_step_exec_id, json!(outputs))
                    .await
            }
            Err(error) => self.fail_task_step(ctx, &parent_step_exec_id, error).await,
        }
    }

    /// Build the task step of every item in a map step's config.
    pub(super) fn plan_map(step: &Step, limits: FanOutLimits) -> Result<MapPlan, WorkflowError> {
        let config = step_config_value(step);
        let items = config
            .get("items")
            .and_then(|i| i.as_array())
            .ok_or_else(|| {
                WorkflowError::InvalidDefinition(
                    "Map step must have 'items' array in config".to_string(),
                )
            })?;
        if items.len() > limits.max_map_items {
            return Err(WorkflowError::InvalidDefinition(format!(
                "Map step '{}' has {} items, above the node limit of {}",
                step.id,
                items.len(),
                limits.max_map_items
            )));
        }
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
        // Decision: a step asking for more than the node allows is refused, not clamped, so the
        // author sees the limit instead of a silently slower map.
        if max_concurrency > limits.max_map_concurrency as u64 {
            return Err(WorkflowError::InvalidDefinition(format!(
                "Map step '{}' asks for concurrency {}, above the node limit of {}",
                step.id, max_concurrency, limits.max_map_concurrency
            )));
        }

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
    pub(super) fn map_item_task(
        step_id: &str,
        index: usize,
        item: &Value,
        iterator: &Value,
    ) -> Result<PreparedTask, WorkflowError> {
        let item_config = iterator.clone();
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
    pub(super) async fn run_in_batches(
        &self,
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
            let batch_outputs = self.run_tasks(ctx, execution_id, batch, log).await?;
            outputs.extend(batch_outputs);
        }
        Ok(outputs)
    }
}
