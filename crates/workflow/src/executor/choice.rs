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

//! Choice steps.

use super::*;

impl WorkflowExecutor {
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
    pub(super) async fn execute_choice_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &ResumeLog,
    ) -> Result<StepOutcome, WorkflowError> {
        let step_exec_id =
            match self.begin_step(ctx, execution_id, step, &input, log).await? {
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
                self.complete_step(ctx, &step_exec_id, decision.clone())
                    .await?;
                // Choice doesn't transform data
                Ok(StepOutcome {
                    output: input,
                    decision: Some(decision),
                })
            }
            Err(error) => {
                let message = error.to_string();
                self.fail_step(ctx, &step_exec_id, &message, error).await
            }
        }
    }

    /// The decision a choice step records: the first matching choice that names a `next`,
    /// else the `default`, else no branch. The decision's `choice_taken` names the successor.
    pub(super) fn select_branch(config: &Value, input: &Value) -> Result<Value, WorkflowError> {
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
    pub(super) fn choice_str<'a>(choice: &'a Value, field: &str) -> Result<&'a str, WorkflowError> {
        choice.get(field).and_then(|v| v.as_str()).ok_or_else(|| {
            WorkflowError::InvalidDefinition(format!("Choice must have '{}' field", field))
        })
    }

    /// Extract variable from JSON value using JSONPath-style syntax
    ///
    /// Supports: $.field_name (extracts field from object)
    pub(super) fn extract_variable(input: &Value, variable: &str) -> Value {
        let field = variable.strip_prefix("$.").unwrap_or(variable);
        input.get(field).cloned().unwrap_or(Value::Null)
    }

    /// Evaluate condition based on operator
    pub(super) fn evaluate_condition(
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

}
