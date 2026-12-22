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

//! The step history an interrupted execution is resumed from
//!
//! [`ResumeLog`] is the snapshot of an execution's step history that the executor consults
//! while it replays the walk of a resumed execution: which steps already finished (and what
//! they produced), which rows a crashed node left RUNNING, and which attempt number the next
//! run of a step gets.
//!
//! The executor reads the history ONCE, when a resume starts, with the
//! [`RequestContext`] of the execution, so the tenant scope is the execution's own and a
//! foreign tenant's history can never be read or skipped on. A fresh start uses
//! [`ResumeLog::empty`] and reads nothing. Recovery's cross-tenant scan (`RecoveryScope`)
//! stays outside the executor: whoever resumes an execution hands the executor the context
//! the scan returned.
//!
//! ## Design decisions
//! - **Replay, not a cursor.** Resume walks the definition from step 0 again and skips every
//!   step that has a COMPLETED row (feeding its recorded output forward) instead of storing a
//!   "current step" cursor. The walk re-derives `next` and choice paths from the definition
//!   and the recorded decisions, so there is no second source of truth to keep in step with
//!   the history. Rejected: a persisted cursor (it could disagree with the history after a
//!   partial write) and replaying the whole run (side effects would repeat).
//! - **Keyed by step id.** Top-level steps, parallel branches (`branch.id`) and map items
//!   (`{step}-item-{i}`) share one namespace of ids, so one rule serves all three. A
//!   definition in which two of them share an id is refused (`validate_definition`, when it is
//!   saved and when an execution starts), so the input guard below is not needed to tell
//!   them apart.
//! - **Input guard.** A COMPLETED row is reused only if its recorded input equals the input
//!   the replay computes for the step. A mismatch means the definition (or an upstream
//!   output) is not what the earlier run saw, so the step runs again and a warning is
//!   logged. A definition that changed under the same version is caught only by this guard.
//! - **A snapshot.** The log is not updated while the resume runs: every step is visited at
//!   most once per walk, so no row the resume itself writes is ever looked up again.

use std::collections::HashMap;

use plexspaces_actor::RequestContext;
use serde_json::Value;

use crate::storage::{CursorPageRequest, WorkflowStorage};
use crate::types::{StepExecution, StepExecutionExt, StepStatus, WorkflowError};

/// Rows of the step history read per storage call when a resume loads its log. Decision: 500,
/// half the storage maximum, so a typical history is one call and a long one is a few bounded
/// calls. Rejected: the maximum (1000), which makes each call heavier for no fewer calls in
/// practice.
const RESUME_PAGE_SIZE: usize = 500;

/// Most step rows a resume loads. Decision: 100,000 rows, far above any real execution (a
/// step is a few rows even with retries) and low enough that the log fits in memory; an
/// execution beyond it fails the resume with a `Storage` error naming it, instead of exhausting
/// memory or silently resuming from a partial history (which would repeat side effects).
/// Rejected: no cap (an unbounded read) and a silent truncation.
const MAX_RESUME_ROWS: usize = 100_000;

/// The error text of a row a crashed attempt left RUNNING, closed as CANCELLED when attempt
/// `superseded_by` takes over.
pub(crate) fn interrupted_message(superseded_by: u32) -> String {
    format!("interrupted; superseded by attempt {superseded_by}")
}

/// Whether two JSON values are equal, comparing numbers by value.
///
/// Values round-trip through protobuf numbers (f64), so `1` may come back as `1.0`; the
/// two are the same number here, which `serde_json`'s own equality does not say. Two integers
/// are compared as integers (exactly: through an f64, 2^53 and 2^53 + 1 would be equal);
/// only when one of them is not an integer is the comparison done on f64 values.
pub(crate) fn json_equivalent(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(x), Some(y)) => x == y,
            _ => match (x.as_u64(), y.as_u64()) {
                (Some(x), Some(y)) => x == y,
                _ => x.as_f64() == y.as_f64(),
            },
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_equivalent(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, p)| y.get(key).is_some_and(|q| json_equivalent(p, q)))
        }
        _ => a == b,
    }
}

/// The step history of one execution, grouped by step id, in step execution id (ULID) order.
/// Nothing here relies on that order for correctness: the row to reuse and the next attempt
/// number are chosen by attempt number.
pub(crate) struct ResumeLog {
    execution_id: String,
    by_step: HashMap<String, Vec<StepExecution>>,
}

impl ResumeLog {
    /// The log of an execution with no history: nothing is skipped, every step is attempt 1.
    pub(crate) fn empty() -> Self {
        Self {
            execution_id: String::new(),
            by_step: HashMap::new(),
        }
    }

    /// Reads the history of `execution_id` once, in the scope of `ctx`.
    ///
    /// The history is all or nothing: a stored row that cannot be
    /// read fails the load. It is not skipped, because a skipped COMPLETED row would make the
    /// resume run that step again.
    ///
    /// # Errors
    /// `NotFound` for a missing execution or one of another scope; `Storage` (naming the
    /// execution, and the row when one is unreadable) if the history cannot be read. A resume
    /// never falls back to running from step 0 when its history is unreadable: that would
    /// repeat finished side effects.
    pub(crate) async fn load(
        storage: &dyn WorkflowStorage,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<Self, WorkflowError> {
        Self::load_bounded(
            storage,
            ctx,
            execution_id,
            RESUME_PAGE_SIZE,
            MAX_RESUME_ROWS,
        )
        .await
    }

    /// [`Self::load`] with the page size and the row cap as parameters, so that the paging and
    /// the cap can be tested with small numbers.
    ///
    /// Reads the history page by page and keeps nothing until the last page is read: a page
    /// that fails (an unreadable row, a storage error) fails the whole load, so there is never
    /// a partial log (all or nothing). The cap is checked after each
    /// page, so at most `max_rows + page_size` rows are held when it trips.
    pub(crate) async fn load_bounded(
        storage: &dyn WorkflowStorage,
        ctx: &RequestContext,
        execution_id: &str,
        page_size: usize,
        max_rows: usize,
    ) -> Result<Self, WorkflowError> {
        let unreadable = |error: WorkflowError| match error {
            WorkflowError::Storage(message) => WorkflowError::Storage(format!(
                "Cannot read the step history of execution '{execution_id}' to resume it: {message}"
            )),
            WorkflowError::StorageUnavailable(message) => {
                WorkflowError::StorageUnavailable(format!(
                "Cannot read the step history of execution '{execution_id}' to resume it: {message}"
            ))
            }
            other => other,
        };
        let mut history = Vec::new();
        let mut request = CursorPageRequest::first(page_size);
        loop {
            let page = storage
                .get_step_execution_history(ctx, execution_id, request)
                .await
                .map_err(unreadable)?;
            history.extend(page.items);
            if history.len() > max_rows {
                return Err(WorkflowError::Storage(format!(
                    "Cannot resume execution '{execution_id}': its step history has more than \
                     {max_rows} rows, which is more than a resume loads into memory"
                )));
            }
            match CursorPageRequest::following(page_size, page.next) {
                Some(next) => request = next,
                None => return Ok(Self::from_history(execution_id, history)),
            }
        }
    }

    /// Groups `history` (oldest first) by step id.
    fn from_history(execution_id: &str, history: Vec<StepExecution>) -> Self {
        let mut by_step: HashMap<String, Vec<StepExecution>> = HashMap::new();
        for row in history {
            by_step.entry(row.step_id.clone()).or_default().push(row);
        }
        Self {
            execution_id: execution_id.to_string(),
            by_step,
        }
    }

    /// The rows of `step_id`, oldest first.
    pub(crate) fn rows(&self, step_id: &str) -> &[StepExecution] {
        self.by_step.get(step_id).map_or(&[], Vec::as_slice)
    }

    /// The COMPLETED row of `step_id` with the HIGHEST ATTEMPT NUMBER whose recorded input
    /// equals `input`, and whether the step has any COMPLETED row at all. The one predicate
    /// behind both [`Self::reusable_output`] and [`Self::is_reusable`].
    ///
    /// Decision: "latest" is the highest attempt, not the last position in
    /// the list. The list order is the step execution id (ULID) order on both backends, which
    /// follows the clock of the node that wrote each row; the attempt number is assigned by the
    /// executor and does not depend on any clock, so a skewed clock cannot make an older
    /// attempt win. Rejected: trusting the list position. Rows of equal attempt (not produced
    /// by the executor) fall back to the later one in the list.
    fn latest_reusable(&self, step_id: &str, input: &Value) -> (bool, Option<&StepExecution>) {
        let mut completed: Vec<&StepExecution> = self
            .rows(step_id)
            .iter()
            .rev()
            .filter(|row| row.step_status() == StepStatus::StepStatusCompleted)
            .collect();
        // Stable: rows of equal attempt keep their reversed list order (later first)
        completed.sort_by_key(|row| std::cmp::Reverse(row.attempt));
        let saw_completed = !completed.is_empty();
        let reusable = completed
            .into_iter()
            .find(|row| json_equivalent(&row.input_value().unwrap_or(Value::Null), input));
        (saw_completed, reusable)
    }

    /// Whether the step would be skipped for `input`: it has a COMPLETED row whose recorded
    /// input equals `input`. Logs nothing, so a caller can ask before [`Self::reusable_output`]
    /// does (a parallel branch or map item decides whether to wait out its delay).
    pub(crate) fn is_reusable(&self, step_id: &str, input: &Value) -> bool {
        self.latest_reusable(step_id, input).1.is_some()
    }

    /// The recorded output of the latest COMPLETED run of `step_id` whose recorded input
    /// equals `input`; `None` if the step must run.
    ///
    /// A COMPLETED row whose input differs is not reused and a warning is logged (the replay
    /// guard, see the module documentation).
    pub(crate) fn reusable_output(&self, step_id: &str, input: &Value) -> Option<Value> {
        let (saw_completed, reusable) = self.latest_reusable(step_id, input);
        if let Some(row) = reusable {
            return Some(row.output_value().unwrap_or(Value::Null));
        }
        if saw_completed {
            tracing::warn!(
                execution_id = %self.execution_id,
                step_id = %step_id,
                "Recorded input of the completed step differs from the recomputed input; \
                 running the step again"
            );
        }
        None
    }

    /// The attempt number the next run of `step_id` gets: one more than the highest recorded
    /// attempt, whatever became of it (finished, failed or interrupted).
    pub(crate) fn next_attempt(&self, step_id: &str) -> u32 {
        self.rows(step_id)
            .iter()
            .map(|row| row.attempt)
            .max()
            .map_or(1, |highest| highest.saturating_add(1))
    }

    /// The rows of `step_id` still RUNNING: attempts a crashed node never finished.
    pub(crate) fn in_flight(&self, step_id: &str) -> impl Iterator<Item = &StepExecution> {
        self.rows(step_id)
            .iter()
            .filter(|row| row.step_status() == StepStatus::StepStatusRunning)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(
        step: &str,
        status: StepStatus,
        attempt: u32,
        input: Value,
        output: Value,
    ) -> StepExecution {
        StepExecution {
            step_id: step.to_string(),
            status: status as i32,
            attempt,
            input: crate::types::json_value_to_prost_value(&input).ok(),
            output: crate::types::json_value_to_prost_value(&output).ok(),
            ..Default::default()
        }
    }

    #[test]
    fn numbers_are_compared_by_value_not_by_representation() {
        assert!(json_equivalent(
            &json!({"n": 1, "l": [2, 3]}),
            &json!({"n": 1.0, "l": [2.0, 3]})
        ));
        assert!(!json_equivalent(&json!({"n": 1}), &json!({"n": 2})));
        assert!(!json_equivalent(&json!({"n": 1}), &json!({"n": 1, "m": 1})));
        assert!(!json_equivalent(&json!([1]), &json!([1, 2])));
        assert!(!json_equivalent(&json!("1"), &json!(1)));
    }

    #[test]
    fn the_latest_completed_run_with_a_matching_input_is_reused() {
        let log = ResumeLog::from_history(
            "e",
            vec![
                row(
                    "s",
                    StepStatus::StepStatusCompleted,
                    1,
                    json!({"a": 1}),
                    json!("old"),
                ),
                row(
                    "s",
                    StepStatus::StepStatusCompleted,
                    2,
                    json!({"a": 2}),
                    json!("new"),
                ),
                row(
                    "s",
                    StepStatus::StepStatusFailed,
                    3,
                    json!({"a": 2}),
                    Value::Null,
                ),
            ],
        );
        assert_eq!(
            log.reusable_output("s", &json!({"a": 2.0})),
            Some(json!("new"))
        );
        assert_eq!(
            log.reusable_output("s", &json!({"a": 1})),
            Some(json!("old"))
        );
        // A mismatching input, an unknown step and a step with no completed row run again
        assert_eq!(log.reusable_output("s", &json!({"a": 3})), None);
        assert_eq!(log.reusable_output("other", &json!({})), None);
        // The delay-skip predicate of the executor is the same one, and logs nothing
        assert!(log.is_reusable("s", &json!({"a": 2})));
        assert!(
            !log.is_reusable("s", &json!({"a": 3})),
            "completed, but for another input"
        );
        assert!(!log.is_reusable("other", &json!({})));
    }

    #[test]
    fn the_highest_attempt_is_reused_whatever_its_position_in_the_list() {
        // A skewed clock can put attempt 2's row BEFORE attempt 1's in step-id order
        let log = ResumeLog::from_history(
            "e",
            vec![
                row(
                    "s",
                    StepStatus::StepStatusCompleted,
                    2,
                    json!({}),
                    json!("second"),
                ),
                row(
                    "s",
                    StepStatus::StepStatusCompleted,
                    1,
                    json!({}),
                    json!("first"),
                ),
            ],
        );
        assert_eq!(log.reusable_output("s", &json!({})), Some(json!("second")));
        assert!(log.is_reusable("s", &json!({})));
    }

    #[test]
    fn large_integers_are_compared_exactly() {
        // Equal as f64 (2^53 + 1 rounds to 2^53), different as integers
        let (a, b) = (
            json!(9_007_199_254_740_992_i64),
            json!(9_007_199_254_740_993_i64),
        );
        assert!(!json_equivalent(&a, &b));
        assert!(json_equivalent(&a, &json!(9_007_199_254_740_992_u64)));
        assert!(!json_equivalent(&json!(u64::MAX), &json!(u64::MAX - 1)));
        // An integer and the float of the same value are still the same number
        assert!(json_equivalent(&json!(7), &json!(7.0)));
        assert!(!json_equivalent(&json!(7), &json!(7.5)));
    }

    #[test]
    fn the_next_attempt_follows_the_highest_recorded_one() {
        let log = ResumeLog::from_history(
            "e",
            vec![
                row("s", StepStatus::StepStatusFailed, 1, json!({}), Value::Null),
                row(
                    "s",
                    StepStatus::StepStatusRunning,
                    2,
                    json!({}),
                    Value::Null,
                ),
            ],
        );
        assert_eq!(log.next_attempt("s"), 3);
        assert_eq!(log.next_attempt("unseen"), 1);
        assert_eq!(log.in_flight("s").count(), 1);
        assert_eq!(log.in_flight("unseen").count(), 0);
        assert_eq!(ResumeLog::empty().next_attempt("s"), 1);
    }

    #[test]
    fn the_interruption_message_names_the_superseding_attempt() {
        assert_eq!(
            interrupted_message(3),
            "interrupted; superseded by attempt 3"
        );
    }

    /// An in-memory storage with an execution that has `steps` step rows named `s0`, `s1`, ...
    async fn storage_with_steps(
        steps: usize,
    ) -> (crate::storage::SqlWorkflowStorage, RequestContext, String) {
        use crate::storage::definition_codec::make_workflow_definition;
        use plexspaces_actor::RequestContextExt;
        let storage = crate::storage::SqlWorkflowStorage::new_in_memory()
            .await
            .unwrap();
        let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
        let definition = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
        storage.save_definition(&ctx, &definition).await.unwrap();
        let id = storage
            .create_execution(&ctx, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();
        for index in 0..steps {
            let step = format!("s{index}");
            storage
                .create_step_execution(&ctx, &id, &step, json!({}))
                .await
                .unwrap();
        }
        (storage, ctx, id)
    }

    #[tokio::test]
    async fn a_history_longer_than_a_page_is_loaded_whole_and_in_order() {
        let (storage, ctx, id) = storage_with_steps(7).await;
        // Three rows per page: pages of 3, 3 and 1
        let log = ResumeLog::load_bounded(&storage, &ctx, &id, 3, 100)
            .await
            .unwrap();
        for index in 0..7 {
            assert_eq!(log.rows(&format!("s{index}")).len(), 1, "s{index}");
        }
        let all = ResumeLog::load(&storage, &ctx, &id).await.unwrap();
        assert_eq!(all.by_step.len(), 7);
        // A history of exactly a page, and an empty one, are one page each
        let (storage, ctx, id) = storage_with_steps(3).await;
        let exact = ResumeLog::load_bounded(&storage, &ctx, &id, 3, 100)
            .await
            .unwrap();
        assert_eq!(exact.by_step.len(), 3);
        let (storage, ctx, id) = storage_with_steps(0).await;
        assert!(ResumeLog::load_bounded(&storage, &ctx, &id, 3, 100)
            .await
            .unwrap()
            .by_step
            .is_empty());
    }

    #[tokio::test]
    async fn a_history_over_the_row_cap_fails_the_load_naming_the_execution() {
        let (storage, ctx, id) = storage_with_steps(5).await;
        // At the cap the load succeeds, one row over it fails
        assert!(ResumeLog::load_bounded(&storage, &ctx, &id, 2, 5)
            .await
            .is_ok());
        match ResumeLog::load_bounded(&storage, &ctx, &id, 2, 4).await {
            Err(WorkflowError::Storage(message)) => {
                assert!(
                    message.contains(&id),
                    "the error names the execution: {message}"
                );
                assert!(message.contains("more than 4 rows"), "{message}");
            }
            Ok(_) => panic!("a history over the cap must not load"),
            Err(other) => panic!("expected a Storage error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_missing_or_foreign_execution_is_not_found_not_an_empty_log() {
        use plexspaces_actor::RequestContextExt;
        let (storage, ctx, id) = storage_with_steps(2).await;
        let foreign = RequestContext::new_without_auth("other".into(), "ns".into());
        for (scope, target) in [(&ctx, "missing"), (&foreign, id.as_str())] {
            match ResumeLog::load_bounded(&storage, scope, target, 2, 10).await {
                Err(WorkflowError::NotFound(_)) => {}
                Ok(_) => panic!("{target}: loaded a log"),
                Err(other) => panic!("{target}: expected NotFound, got {other:?}"),
            }
        }
    }
}
