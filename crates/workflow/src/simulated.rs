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

//! A step dispatcher for tests
//!
//! [`SimulatedStepDispatcher`] runs task steps without an actor, driven by the step's `action`
//! config, so tests of the executor, the runner and the storage backends can exercise retries,
//! failures and data flow.
//!
//! ## Actions
//! - `fail`: fails with the config's `error` (default "Step failed")
//! - `flaky`: fails the first `fail_count` attempts, then succeeds
//! - `generate`: a fixed record with a timestamp
//! - `transform`: with `operation: "uppercase"` uppercases a string input
//! - `multiply`: the input times `factor` (default 1)
//! - anything else: the config's `output`, or a record naming the step and its input

use async_trait::async_trait;
use plexspaces_actor::RequestContext;
use serde_json::{json, Value};

use crate::dispatch::{StepCall, StepDispatchError, StepDispatcher};
use crate::executor::WorkflowExecutor;
use crate::storage::definition_codec::step_config_value;
use crate::types::Step;

/// Runs task steps by simulation, see the module docs. Every failure is a `StepFailed`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SimulatedStepDispatcher;

impl SimulatedStepDispatcher {
    /// The simulated result of one attempt.
    fn simulate(step: &Step, input: &Value, attempt: u32) -> Result<Value, String> {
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
        let fail_count = WorkflowExecutor::config_u64(config, "fail_count")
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
        let factor = WorkflowExecutor::config_u64(config, "factor")
            .map_err(|e| e.to_string())?
            .unwrap_or(1);
        let n = WorkflowExecutor::json_as_u64(input)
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::definition_codec::make_step;
    use crate::types::StepType;

    fn step(config: Value) -> Step {
        make_step(
            "test",
            "Test",
            StepType::StepTypeTask,
            config,
            None,
            None,
            None,
        )
        .unwrap()
    }

    fn simulate(config: Value, input: Value, attempt: u32) -> Result<Value, String> {
        SimulatedStepDispatcher::simulate(&step(config), &input, attempt)
    }

    #[test]
    fn test_simulate_step_execution_actions() {
        assert!(simulate(json!({"action": "succeed"}), json!({}), 1).is_ok());

        let failed = simulate(
            json!({"action": "fail", "error": "Test error"}),
            json!({}),
            1,
        );
        assert_eq!(failed.unwrap_err(), "Test error");

        let output = simulate(json!({"action": "generate"}), json!({}), 1).unwrap();
        assert!(output.get("generated_data").is_some());
        assert!(output.get("timestamp").is_some());

        let config = json!({"action": "transform", "operation": "uppercase"});
        let output = simulate(config, json!("hello"), 1).unwrap();
        assert_eq!(output.get("result").and_then(|v| v.as_str()), Some("HELLO"));

        let output = simulate(json!({"action": "multiply", "factor": 3}), json!(5), 1).unwrap();
        assert_eq!(output.get("result").and_then(|v| v.as_u64()), Some(15));
    }

    #[test]
    fn test_simulate_step_execution_flaky() {
        let config = json!({"action": "flaky", "fail_count": 2});
        let first = simulate(config.clone(), json!({}), 1);
        assert_eq!(first.unwrap_err(), "Flaky failure (attempt 1)");
        let second = simulate(config.clone(), json!({}), 2);
        assert_eq!(second.unwrap_err(), "Flaky failure (attempt 2)");
        let output = simulate(config, json!({}), 3).unwrap();
        assert_eq!(
            output.get("succeeded_on_attempt").and_then(|v| v.as_u64()),
            Some(3)
        );
    }

    #[test]
    fn test_multiply_rejects_input_and_results_it_cannot_represent() {
        let multiply = json!({"action": "multiply", "factor": 2});
        let negative = simulate(multiply.clone(), json!(-3), 1);
        assert!(negative.unwrap_err().contains("non-negative whole number"));
        let text = simulate(multiply, json!("3"), 1);
        assert_eq!(
            text.unwrap_err(),
            "multiply needs a non-negative whole number as input"
        );
        let huge = json!({"action": "multiply", "factor": 1u64 << 52});
        let overflow = simulate(huge, json!(1u64 << 52), 1);
        assert_eq!(overflow.unwrap_err(), "multiply overflowed");
    }

    #[test]
    fn test_flaky_step_with_an_invalid_fail_count_fails() {
        let result = simulate(json!({"action": "flaky", "fail_count": -1}), json!({}), 1);
        assert!(result.unwrap_err().contains("fail_count"));
    }

    #[tokio::test]
    async fn test_dispatch_reports_a_simulated_failure_as_step_failed() {
        use plexspaces_actor::RequestContextExt;
        let ctx = RequestContext::new_without_auth("t".into(), "n".into());
        let step = step(json!({"action": "fail", "error": "boom"}));
        let input = json!({});
        let call = StepCall {
            execution_id: "e",
            step: &step,
            input: &input,
            attempt: 1,
        };
        let error = SimulatedStepDispatcher
            .dispatch(&ctx, call)
            .await
            .unwrap_err();
        assert!(matches!(error, StepDispatchError::StepFailed(text) if text == "boom"));
    }
}

#[async_trait]
impl StepDispatcher for SimulatedStepDispatcher {
    async fn dispatch(
        &self,
        _ctx: &RequestContext,
        call: StepCall<'_>,
    ) -> Result<Value, StepDispatchError> {
        // A map item can opt into failing; the item is the step input.
        if call.input.get("should_fail").and_then(Value::as_bool) == Some(true) {
            return Err(StepDispatchError::StepFailed("Item failed".to_string()));
        }
        Self::simulate(call.step, call.input, call.attempt).map_err(StepDispatchError::StepFailed)
    }
}
