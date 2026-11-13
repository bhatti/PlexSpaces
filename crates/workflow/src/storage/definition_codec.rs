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

//! Backend-neutral helpers for building and reading workflow definitions
//!
//! ## Purpose
//! Constructors and accessors for [`WorkflowDefinition`] and [`Step`] that convert between the
//! protobuf representation (a step's config is a protobuf `Value`, its successor is the first
//! `depends_on` entry) and the `serde_json` values the executor and tests work with.
//!
//! ## Architecture Context
//! These functions know nothing about persistence. They lived in the SQL backend until the
//! storage became a trait ([`WorkflowStorage`](super::WorkflowStorage)); the executor, the
//! services, the SQL and DynamoDB backends and the tests all use them from here, so no
//! consumer depends on a particular backend to build a definition.

use serde_json::Value;
use std::collections::HashMap;

use crate::types::*;
use plexspaces_proto::json_value::prost_value_to_json;

/// Get the step type as StepType enum
pub fn step_type(step: &Step) -> StepType {
    StepType::try_from(step.r#type).unwrap_or(StepType::StepTypeTask)
}

/// Get config as a serde_json::Value from a Step's config field
pub fn step_config_value(step: &Step) -> Value {
    step.config
        .as_ref()
        .map(prost_value_to_json)
        .unwrap_or(Value::Object(serde_json::Map::new()))
}

/// Get the next step ID from a Step's depends_on field (first entry)
pub fn step_next(step: &Step) -> Option<&str> {
    step.depends_on.first().map(|s| s.as_str())
}

/// Create a Step from components
///
/// # Errors
/// `WorkflowError::Serialization` if `config` holds an integer beyond +/-2^53, which a protobuf
/// number cannot store exactly.
pub fn make_step(
    id: impl Into<String>,
    name: impl Into<String>,
    step_type: StepType,
    config: Value,
    next: Option<String>,
    on_error: Option<String>,
    retry: Option<RetryPolicy>,
) -> Result<Step, WorkflowError> {
    Ok(Step {
        id: id.into(),
        name: name.into(),
        r#type: step_type as i32,
        config: Some(json_value_to_prost_value(&config)?),
        depends_on: next.into_iter().collect(),
        on_error: on_error.unwrap_or_default(),
        retry,
        timeout: None,
    })
}

/// The id of the task a map step runs for item `index`. The executor records the item under
/// this id and [`validate_definition`] reserves it.
pub fn map_item_id(step_id: &str, index: usize) -> String {
    format!("{}-item-{}", step_id, index)
}

/// The most branches one parallel step, or items one map step, may have. The executor holds a
/// future per branch or item and starts a storage write for each, so an unbounded step is an
/// unbounded memory and connection demand taken from a definition author. Decision: a
/// definition above the limit is refused (`InvalidDefinition`) at save time and when an
/// execution starts or resumes, the same on every backend, rather than truncating or queueing
/// silently. A larger fan-out belongs in several steps or in child executions.
pub const MAX_STEP_WIDTH: usize = 1_000;

/// How many items of a map step run at once when the step sets no `max_concurrency`. Decision:
/// a bounded default instead of "all items", so a map over many items does not open that many
/// storage writes at once. A step that wants more sets `max_concurrency` (up to the width).
pub const DEFAULT_MAP_CONCURRENCY: usize = 64;

/// Refuses a definition in which two steps would be recorded under one id, or in which a
/// parallel or map step is wider than [`MAX_STEP_WIDTH`].
///
/// Top-level steps, the branches of parallel steps and the items of map steps share ONE id
/// namespace: the step history is keyed by step id, and a resume decides what to skip and
/// which attempt comes next from the rows of an id. Two steps with one id would read each
/// other's rows (a COMPLETED row of the first would skip the second). The ids that must be
/// distinct are
/// - the `id` of every top-level step,
/// - the `id` of every branch of a parallel step (a branch without an `id` is left alone: the
///   executor fails that step when it runs), and
/// - the id [`map_item_id`] gives each item of a map step (`"{step}-item-{i}"`): a step or
///   branch literally named like an item of an existing map step is refused. A map's own item
///   ids are distinct by construction (they carry the index), so a repeated item id can only
///   come from a collision with another step.
///
/// Decision: refuse at save time AND when an execution starts: save time gives the author the
/// error at once, start time covers definitions stored before the rule existed or written by
/// another backend. Rejected: relying on the resume input guard alone (it only notices a
/// collision when the inputs differ, and then re-runs steps silently).
///
/// # Errors
/// `WorkflowError::InvalidDefinition` naming the repeated id and the two places that use it,
/// or the step that is wider than the limit.
pub fn validate_definition(def: &WorkflowDefinition) -> Result<(), WorkflowError> {
    let mut owners: HashMap<String, String> = HashMap::new();
    let mut claim = |id: String, owner: String| -> Result<(), WorkflowError> {
        match owners.get(&id) {
            Some(first) => Err(WorkflowError::InvalidDefinition(format!(
                "Definition {}:{} uses the step id '{}' twice ({} and {}); step, branch and map \
                 item ids share one namespace and must be unique",
                def.id, def.version, id, first, owner
            ))),
            None => {
                owners.insert(id, owner);
                Ok(())
            }
        }
    };
    for step in &def.steps {
        claim(step.id.clone(), format!("step '{}'", step.id))?;
    }
    for step in &def.steps {
        let config = step_config_value(step);
        match step_type(step) {
            StepType::StepTypeParallel => {
                let branches = config.get("branches").and_then(Value::as_array);
                check_width(def, step, "branches", branches.map_or(0, Vec::len))?;
                for branch in branches.into_iter().flatten() {
                    if let Some(id) = branch.get("id").and_then(Value::as_str) {
                        claim(id.to_string(), format!("a branch of step '{}'", step.id))?;
                    }
                }
            }
            StepType::StepTypeMap => {
                let items = config.get("items").and_then(Value::as_array).map_or(0, Vec::len);
                check_width(def, step, "items", items)?;
                for index in 0..items {
                    claim(
                        map_item_id(&step.id, index),
                        format!("item {} of map step '{}'", index, step.id),
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `InvalidDefinition` if `count` (the `what` of `step`) is above [`MAX_STEP_WIDTH`].
fn check_width(
    def: &WorkflowDefinition,
    step: &Step,
    what: &str,
    count: usize,
) -> Result<(), WorkflowError> {
    if count > MAX_STEP_WIDTH {
        return Err(WorkflowError::InvalidDefinition(format!(
            "Definition {}:{} step '{}' has {} {}; a parallel or map step may have at most {}",
            def.id, def.version, step.id, count, what, MAX_STEP_WIDTH
        )));
    }
    Ok(())
}

/// Create a WorkflowDefinition from components
pub fn make_workflow_definition(
    id: impl Into<String>,
    name: impl Into<String>,
    version: impl Into<String>,
    steps: Vec<Step>,
) -> WorkflowDefinition {
    WorkflowDefinition {
        id: id.into(),
        name: name.into(),
        version: version.into(),
        steps,
        default_timeout: None,
        default_retry: None,
        labels: HashMap::new(),
        created_at: None,
        updated_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn definition_with(step_type: StepType, config: Value) -> WorkflowDefinition {
        let step = make_step("wide", "Wide", step_type, config, None, None, None).unwrap();
        make_workflow_definition("wf", "Workflow", "1.0", vec![step])
    }

    fn branches(count: usize) -> Value {
        let branches: Vec<_> = (0..count).map(|i| json!({"id": format!("b{i}")})).collect();
        json!({ "branches": branches })
    }

    fn items(count: usize) -> Value {
        json!({ "items": vec![1; count], "iterator": {"action": "succeed"} })
    }

    fn assert_too_wide(result: Result<(), WorkflowError>, what: &str) {
        match result {
            Err(WorkflowError::InvalidDefinition(message)) => {
                assert!(message.contains(what) && message.contains("'wide'"), "{message}");
                assert!(message.contains(&MAX_STEP_WIDTH.to_string()), "{message}");
            }
            other => panic!("expected InvalidDefinition, got {other:?}"),
        }
    }

    #[test]
    fn a_step_exactly_as_wide_as_the_limit_is_valid() {
        let parallel = definition_with(StepType::StepTypeParallel, branches(MAX_STEP_WIDTH));
        let map = definition_with(StepType::StepTypeMap, items(MAX_STEP_WIDTH));
        assert!(matches!(validate_definition(&parallel), Ok(())));
        assert!(matches!(validate_definition(&map), Ok(())));
    }

    #[test]
    fn a_parallel_step_with_too_many_branches_is_invalid() {
        let wide = definition_with(StepType::StepTypeParallel, branches(MAX_STEP_WIDTH + 1));
        assert_too_wide(validate_definition(&wide), "branches");
    }

    #[test]
    fn a_map_step_with_too_many_items_is_invalid() {
        let wide = definition_with(StepType::StepTypeMap, items(MAX_STEP_WIDTH + 1));
        assert_too_wide(validate_definition(&wide), "items");
    }
}

const _: () = assert!(DEFAULT_MAP_CONCURRENCY >= 1 && DEFAULT_MAP_CONCURRENCY <= MAX_STEP_WIDTH);
