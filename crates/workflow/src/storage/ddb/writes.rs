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

//! Conditional writes and update expressions.

use super::*;

impl DynamoDBWorkflowStorage {
    /// Helper: writes `item` to `table` in a transaction that requires the item at
    /// `(partition key, sort key)` of `parent_table` to exist, so that nothing is written for a
    /// missing parent (or one of another scope). Returns whether the item was written; `false`
    /// means the parent does not exist.
    pub(super) async fn put_if_exists(
        &self,
        parent_table: String,
        (parent_pk, parent_sk): (String, String),
        table: &str,
        item: Item,
    ) -> Result<bool, WorkflowError> {
        let parent_check = ConditionCheck::builder()
            .table_name(parent_table)
            .key("pk", AttributeValue::S(parent_pk))
            .key("sk", AttributeValue::S(parent_sk))
            .condition_expression("attribute_exists(pk)")
            .build()
            .map_err(|e| WorkflowError::Storage(format!("Invalid condition check: {}", e)))?;
        let put = Put::builder()
            .table_name(table)
            .set_item(Some(item))
            .build()
            .map_err(|e| WorkflowError::Storage(format!("Invalid put: {}", e)))?;

        match self
            .client
            .transact_write_items()
            .transact_items(
                TransactWriteItem::builder()
                    .condition_check(parent_check)
                    .build(),
            )
            .transact_items(TransactWriteItem::builder().put(put).build())
            .send()
            .await
        {
            Ok(_) => Ok(true),
            // The parent check is the first transact item
            Err(e) if Self::first_check_failed(&e) => Ok(false),
            Err(e) => Err(super::super::transient::transact_error(
                "DynamoDB transact_write_items failed",
                &e,
            )),
        }
    }

    /// Writes the new step `item` of an execution in one transaction with the existence check
    /// of the execution, so that a missing or foreign execution never receives a step, and
    /// records the outcome in `operation`.
    pub(super) async fn write_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        item: Item,
        operation: Operation,
    ) -> Result<(), WorkflowError> {
        let parent = (
            Self::composite_key(ctx, execution_id)?,
            EXECUTION_SORT_KEY.to_string(),
        );
        let written = self
            .put_if_exists(
                self.executions_table(),
                parent,
                &self.step_executions_table(),
                item,
            )
            .await;
        match written {
            Ok(true) => {
                operation.finish("success");
                Ok(())
            }
            Ok(false) => Err(WorkflowError::NotFound(format!(
                "Execution {} not found",
                execution_id
            ))),
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, step_id = %step_id, "Failed to create step execution");
                operation.failed();
                Err(e)
            }
        }
    }

    /// Helper: the update expression of a status change: the status, its index keys, and the
    /// timestamps the new status implies. An in-flight status sets `recovery_shard` (bound as
    /// `:recovery_shard`), any other status removes it, which takes the item out of the
    /// recovery index. With `with_failure` (the exhaustion of a claim, see
    /// `claim_stale_execution`) the update also stores the reason, bound as `:error` under the
    /// name `#error` (`error` is a DynamoDB reserved word), and removes `node_id`.
    pub(super) fn status_update_expression(status: &ExecutionStatus, with_failure: bool) -> String {
        let mut expression = String::from(
            "SET #status = :status, version = version + :one, updated_at = :now, \
             status_scope = :status_scope",
        );
        if with_failure {
            expression.push_str(", #error = :error");
        }
        if is_in_flight(status) {
            expression.push_str(", recovery_shard = :recovery_shard");
        }
        if *status == ExecutionStatus::ExecutionStatusRunning {
            expression
                .push_str(", last_heartbeat = :now, started_at = if_not_exists(started_at, :now)");
        }
        if matches!(
            status,
            ExecutionStatus::ExecutionStatusCompleted
                | ExecutionStatus::ExecutionStatusFailed
                | ExecutionStatus::ExecutionStatusCancelled
                | ExecutionStatus::ExecutionStatusTimedOut
        ) {
            expression.push_str(", completed_at = :now");
        }
        // Decision: a FINAL status also removes `node_owner` in this
        // same conditional UpdateItem, so the sparse node_index holds the in-flight executions of
        // a node only. Reason: `release_ownership` and a node-filtered listing would otherwise
        // read the node's whole history (every execution it ever ran) from the index, and a
        // release has nothing to do for a finished execution. The `node_id` attribute stays (the
        // execution still reports who ran it); only the index key goes. Rejected: keeping the
        // key and filtering by status (reads the history before it drops it) and a separate
        // cleanup write (not atomic, can be missed).
        let mut removed = Vec::new();
        if !is_in_flight(status) {
            removed.push("recovery_shard");
        }
        if is_final(status) {
            removed.push("node_owner");
        }
        // Decision: the exhaustion of a claim also clears the owner, so the node that last ran
        // the execution fails its next heartbeat (its condition needs `node_id`) and stops; the
        // stored reason already says why. Rejected: keeping `node_id` as "who ran it" (the
        // zombie's heartbeat would still match and keep a failed run alive).
        if with_failure {
            removed.push("node_id");
        }
        if !removed.is_empty() {
            expression.push_str(" REMOVE ");
            expression.push_str(&removed.join(", "));
        }
        expression
    }

    /// Helper: the update that moves an execution to `status` (see
    /// [`Self::status_update_expression`]), without its conditions; with `failure` it also
    /// stores that text as the execution's error.
    pub(super) fn status_update(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: &ExecutionStatus,
        failure: Option<&str>,
    ) -> Result<UpdateItemFluentBuilder, WorkflowError> {
        let status_str = status.as_sql_str();
        let now_secs = Utc::now().timestamp();
        let mut update = self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key(
                "pk",
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            )
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(Self::status_update_expression(status, failure.is_some()))
            .expression_attribute_names("#status", "status")
            .expression_attribute_values(":status", AttributeValue::S(status_str.to_string()))
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(":now", AttributeValue::N(now_secs.to_string()))
            .expression_attribute_values(
                ":status_scope",
                AttributeValue::S(Self::status_scope(ctx, status)?),
            );
        if let Some(shard) = Self::recovery_shard(status, execution_id) {
            update =
                update.expression_attribute_values(":recovery_shard", AttributeValue::S(shard));
        }
        if let Some(failure) = failure {
            update = update
                .expression_attribute_names("#error", "error")
                .expression_attribute_values(":error", AttributeValue::S(failure.to_string()));
        }
        Ok(update)
    }

    /// Helper: the update that refreshes the heartbeat of an execution owned by `node_id`; its
    /// condition fails for another owner, for none, and for a missing execution.
    pub(super) fn heartbeat_update(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<UpdateItemFluentBuilder, WorkflowError> {
        let now_secs = Utc::now().timestamp();
        Ok(self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key(
                "pk",
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            )
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            // Only the recovery index key (last_heartbeat) moves; the status and node indexes
            // are keyed by values a heartbeat never writes, so a sweep over them is stable
            .update_expression("SET last_heartbeat = :now, updated_at = :now")
            .condition_expression("attribute_exists(node_id) AND node_id = :node_id")
            .expression_attribute_values(":now", AttributeValue::N(now_secs.to_string()))
            .expression_attribute_values(":node_id", AttributeValue::S(node_id.to_string())))
    }

    /// Helper: the update of a takeover that resumes the execution ([`CLAIM_UPDATE`]): the new
    /// owner and the time before which the execution is not claimed again. The caller binds the
    /// new attempt count and the values the condition needs (`:now`, the cutoff, the expected
    /// count).
    pub(super) fn resume_update(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        new_node_id: &str,
        not_before: i64,
    ) -> Result<UpdateItemFluentBuilder, WorkflowError> {
        Ok(self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key(
                "pk",
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            )
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(CLAIM_UPDATE)
            .expression_attribute_values(":node_id", AttributeValue::S(new_node_id.to_string()))
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(
                ":node_owner",
                AttributeValue::S(Self::node_owner(ctx, new_node_id)?),
            )
            .expression_attribute_values(":not_before", AttributeValue::N(not_before.to_string())))
    }

    /// Helper: the update that resets the attempt counter and the backoff of an execution owned
    /// by `node_id` once its `not_before` has passed: a heartbeat after the backoff proves the
    /// run outlived it. Its condition fails, harmlessly, for every beat before that. DynamoDB has
    /// no conditional expression inside one update, so this is a second write after the beat.
    pub(super) fn backoff_reset_update(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<UpdateItemFluentBuilder, WorkflowError> {
        Ok(self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key(
                "pk",
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            )
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(BACKOFF_RESET_UPDATE)
            .condition_expression(BACKOFF_RESET_CONDITION)
            .expression_attribute_values(":zero", AttributeValue::N("0".to_string()))
            .expression_attribute_values(
                ":now",
                AttributeValue::N(Utc::now().timestamp().to_string()),
            )
            .expression_attribute_values(":node_id", AttributeValue::S(node_id.to_string())))
    }

    /// Helper: sends the backoff reset after a successful beat. A failed condition is the normal
    /// case (no backoff, or not passed yet); any other failure is logged and left for the next
    /// beat, which repeats the reset: the beat itself succeeded.
    pub(super) async fn reset_backoff_after_beat(
        update: UpdateItemFluentBuilder,
        execution_id: &str,
    ) {
        match update.send().await {
            Ok(_) => {}
            Err(e) if Self::condition_failed(&e) => {}
            Err(e) => warn!(
                error = %e,
                execution_id = %execution_id,
                "Could not reset the resume attempts after a heartbeat; the next heartbeat retries"
            ),
        }
    }

    /// Helper: requires the execution item to exist, NOT to be in a final status, and with
    /// `expected_version` to have that version, for `update` to apply. The key embeds tenant
    /// and namespace; requiring the item keeps `update_item` from creating a phantom row for a
    /// missing or foreign execution. The final-status condition is the compare-and-set of
    /// [`is_final`](super::is_final): a finished execution is never written again (the SQL
    /// backend has the same predicate).
    pub(super) fn require_execution_item(
        update: UpdateItemFluentBuilder,
        expected_version: Option<u64>,
    ) -> UpdateItemFluentBuilder {
        let placeholders: Vec<String> = (0..FINAL_STATUS_STRINGS.len())
            .map(|i| format!(":final{i}"))
            .collect();
        let mut condition = format!(
            "attribute_exists(pk) AND NOT (#status IN ({}))",
            placeholders.join(", ")
        );
        let mut update = update.expression_attribute_names("#status", "status");
        for (placeholder, status) in placeholders.into_iter().zip(FINAL_STATUS_STRINGS) {
            update = update
                .expression_attribute_values(placeholder, AttributeValue::S(status.to_string()));
        }
        if let Some(version) = expected_version {
            condition.push_str(" AND version = :expected_version");
            update = update.expression_attribute_values(
                ":expected_version",
                AttributeValue::N(version.to_string()),
            );
        }
        update.condition_expression(condition)
    }

    /// The error for an execution update whose condition failed: `NotFound` if the execution
    /// is missing or belongs to another scope (both fail the same condition), otherwise
    /// `ConcurrentUpdate` with `conflict` (the version did not match, or the execution is
    /// already final).
    pub(super) async fn explain_failed_condition(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        conflict: String,
    ) -> WorkflowError {
        if let Err(error) = self.get_execution(ctx, execution_id).await {
            return error;
        }
        WorkflowError::ConcurrentUpdate(conflict)
    }
}
