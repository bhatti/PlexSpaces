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

//! The `WorkflowStorage` implementation.

use super::*;

#[async_trait]
impl WorkflowStorage for DynamoDBWorkflowStorage {
    async fn save_definition(
        &self,
        ctx: &RequestContext,
        def: &WorkflowDefinition,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("save_definition");
        let item = Self::definition_item(ctx, def, self.schema_version)?;
        // Step, branch and map item ids must be unique (see `validate_definition`)
        validate_definition(def)?;

        match self
            .client
            .put_item()
            .table_name(self.definitions_table())
            .set_item(Some(item))
            .send()
            .await
        {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) => {
                error!(error = %e, "Failed to save workflow definition");
                operation.failed();
                Err(super::super::transient::sdk_error(
                    "DynamoDB put_item failed",
                    &e,
                ))
            }
        }
    }

    async fn get_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        let (pk, sk) = Self::definition_key(ctx, id, version)?;
        match self.get_item(self.definitions_table(), pk, &sk).await? {
            Some(item) => Self::item_to_definition(&item),
            None => Err(WorkflowError::NotFound(format!(
                "Definition {}:{} not found",
                id, version
            ))),
        }
    }

    /// One page of the versions of a definition: a strongly consistent `Query` on the
    /// definition's partition with `Limit`: `sk > :after` after a token (a range condition on
    /// the immutable sort key, not an `ExclusiveStartKey`, so a version deleted between pages
    /// cannot invalidate the cursor) and `begins_with(sk, "DEF#")` for the first page; the order
    /// is the sort key, `DEF#{version}`, in byte order. The token's key is
    /// `[tenant, namespace, id, version]`.
    async fn list_definition_versions(
        &self,
        ctx: &RequestContext,
        id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<String>, WorkflowError> {
        Self::definition_partition(ctx, id)?;
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let start = after
            .map(|key| -> Result<String, WorkflowError> {
                let fields = scoped_fields(ctx, &key, 2)?;
                // The token must name this definition and a version that could be stored
                if fields[0] != id {
                    return Err(malformed_token());
                }
                Self::definition_sort_key(&fields[1]).map_err(|_| malformed_token())
            })
            .transpose()?;
        let read = self
            .definition_sort_keys(ctx, id, start.as_deref(), overfetch_limit(limit))
            .await?;
        let sort_keys: Vec<String> = read
            .items
            .iter()
            .map(|item| Self::string_attr(item, "sk").to_string())
            .collect();
        let page = Page::from_overfetch(sort_keys, limit, |sort_key| {
            let version = sort_key
                .strip_prefix(DEFINITION_SORT_PREFIX)
                .unwrap_or_default();
            encode_key(&[tenant_id, namespace, id, version])
        });
        Ok(map_page(page, |sort_key| {
            sort_key
                .strip_prefix(DEFINITION_SORT_PREFIX)
                .map(str::to_string)
        }))
    }

    /// One page of the definitions of the scope from the scope index, in (id, version) byte
    /// order (the index is keyed by the partition key, which ends in the id, and the table
    /// sort key `DEF#{version}` orders the versions of one id). The name prefix is a
    /// `FilterExpression` that [`query_items`] repeats until `limit + 1` definitions matched
    /// or the scope ended. The token's key is `[tenant, namespace, id, version]`.
    async fn list_definitions(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowDefinition>, WorkflowError> {
        let operation = Operation::start("list_definitions");
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after
            .map(|key| -> Result<String, WorkflowError> {
                let fields = scoped_fields(ctx, &key, 2)?;
                Self::definition_token_position(&fields)
            })
            .transpose()?;
        let read = self
            .definition_items(ctx, name_prefix, after, overfetch_limit(limit))
            .await?;
        // One stream through the shared merge: a read that was cut short (round cap) still
        // yields a cursor (the position DynamoDB reached), the short-page rule
        let order = |item: &Item| Self::string_attr(item, "definition_order").to_string();
        let stream = Stream {
            horizon: read.resume.as_ref().map(order),
            items: read
                .items
                .into_iter()
                .map(|item| (order(&item), item))
                .collect(),
        };
        let merged = merge(vec![stream], limit);
        let next = match merged
            .position
            .as_deref()
            .and_then(|order| order.split_once(KEY_DELIMITER))
        {
            Some((id, version)) => Some(encode_token(&encode_key(&[
                tenant_id, namespace, id, version,
            ]))),
            None => None,
        };
        let items = merged
            .emitted
            .into_iter()
            .filter_map(|(_, item)| {
                let id = Self::string_attr(&item, "pk").to_string();
                skip_unreadable("definition", &id, Self::item_to_definition(&item))
            })
            .collect();

        operation.finish("success");
        Ok(Page { items, next })
    }

    async fn delete_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("delete_definition");
        let pk = Self::definition_partition(ctx, id)?;
        // An empty version deletes every version, like the SQL backend
        let versions = if version.is_empty() {
            self.all_definition_versions(ctx, id).await?
        } else {
            vec![version.to_string()]
        };

        // Refuse before deleting anything, so a refused call leaves every version in place. The
        // SQL backend gets this from a foreign key; here it is a check against an eventually
        // consistent index followed by the delete, so an execution created between the two (or
        // not yet visible in the index) can still end up referencing a deleted definition. That
        // execution keeps its stored state; a later `execute_from_state` finds no definition.
        // Not made atomic on purpose: that would need a reference marker on every definition.
        for referenced_version in &versions {
            if self
                .definition_is_referenced(ctx, id, referenced_version)
                .await?
            {
                operation.finish("referenced");
                return Err(WorkflowError::InvalidDefinition(format!(
                    "Definition {}:{} is still referenced by executions and cannot be deleted",
                    id, referenced_version
                )));
            }
        }

        for sort_key in versions
            .iter()
            .map(|version| Self::definition_sort_key(version))
            .collect::<Result<Vec<_>, _>>()?
        {
            let deleted = self
                .client
                .delete_item()
                .table_name(self.definitions_table())
                .key("pk", AttributeValue::S(pk.clone()))
                .key("sk", AttributeValue::S(sort_key))
                .send()
                .await;
            if let Err(e) = deleted {
                error!(error = %e, definition_id = %id, version = %version, "Failed to delete definition");
                operation.failed();
                return Err(super::super::transient::sdk_error(
                    "DynamoDB delete_item failed",
                    &e,
                ));
            }
        }
        operation.finish("success");
        Ok(())
    }

    async fn create_execution_with_node(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
        node_id: Option<&str>,
    ) -> Result<String, WorkflowError> {
        let operation = Operation::start("create_execution");
        let execution_id = self.ids.next();

        check_json_value(&input)?;
        let input_json = serde_json::to_string(&input)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;

        let item = Self::execution_item(
            ctx,
            &execution_id,
            (definition_id, definition_version),
            input_json,
            node_id,
            &labels,
            Utc::now().timestamp(),
        )?;

        // The definition must exist in the caller's scope (the SQL backend has a foreign key);
        // checking it in the same transaction as the write leaves no window for a delete
        let definition_key = Self::definition_key(ctx, definition_id, definition_version)?;
        let written = self
            .put_if_exists(
                self.definitions_table(),
                definition_key,
                &self.executions_table(),
                item,
            )
            .await
            .inspect_err(|e| {
                error!(error = %e, execution_id = %execution_id, "Failed to create execution");
            });
        match written {
            Ok(true) => {
                operation.finish("success");
                Ok(execution_id)
            }
            Ok(false) => Err(WorkflowError::NotFound(format!(
                "Definition {}:{} not found",
                definition_id, definition_version
            ))),
            Err(e) => {
                operation.failed();
                Err(e)
            }
        }
    }

    async fn get_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<WorkflowExecution, WorkflowError> {
        let operation = Operation::start("get_execution");
        let pk = Self::composite_key(ctx, execution_id)?;

        match self
            .get_item(self.executions_table(), pk, EXECUTION_SORT_KEY)
            .await
        {
            Ok(Some(item)) => {
                let execution = Self::item_to_execution(&item)?;
                operation.finish("found");
                Ok(execution)
            }
            Ok(None) => {
                operation.finish("not_found");
                Err(WorkflowError::NotFound(format!(
                    "Execution {} not found",
                    execution_id
                )))
            }
            Err(e) => {
                operation.failed();
                Err(e)
            }
        }
    }

    async fn update_execution_status_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: ExecutionStatus,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("update_execution_status");
        let update = self.status_update(ctx, execution_id, &status, None)?;

        match Self::require_execution_item(update, expected_version)
            .send()
            .await
        {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(
                        execution_id = %execution_id,
                        expected_version = ?expected_version,
                        "Execution status condition not met"
                    );
                }
                let conflict = format!(
                    "Execution {} version mismatch or already finished (expected version: {:?})",
                    execution_id, expected_version
                );
                let error = self
                    .explain_failed_condition(ctx, execution_id, conflict)
                    .await;
                operation.finish("concurrent_update");
                Err(error)
            }
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to update execution status");
                operation.failed();
                Err(super::super::transient::sdk_error(
                    "DynamoDB update_item failed",
                    &e,
                ))
            }
        }
    }

    async fn update_execution_output_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("update_execution_output");
        let pk = Self::composite_key(ctx, execution_id)?;

        check_json_value(&output)?;
        let output_json = serde_json::to_string(&output)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;

        let update = self
            .client
            .update_item()
            .table_name(self.executions_table())
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S(EXECUTION_SORT_KEY.to_string()))
            .update_expression(
                "SET output_json = :output, version = version + :one, updated_at = :now",
            )
            .expression_attribute_values(":output", AttributeValue::S(output_json))
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(
                ":now",
                AttributeValue::N(Utc::now().timestamp().to_string()),
            );

        match Self::require_execution_item(update, expected_version)
            .send()
            .await
        {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                let conflict = format!(
                    "Execution {} version mismatch or already finished (concurrent update detected)",
                    execution_id
                );
                Err(self
                    .explain_failed_condition(ctx, execution_id, conflict)
                    .await)
            }
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to update execution output");
                operation.failed();
                Err(super::super::transient::sdk_error(
                    "DynamoDB update_item failed",
                    &e,
                ))
            }
        }
    }

    async fn complete_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("complete_execution");
        check_json_value(&output)?;
        let output_json = serde_json::to_string(&output)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        let status = ExecutionStatus::ExecutionStatusCompleted;
        // The COMPLETED status write plus the output in the same UpdateItem (its SET clause comes
        // before REMOVE), under the same not-final condition
        let expression = Self::status_update_expression(&status, false);
        let expression = match expression.split_once(" REMOVE ") {
            Some((set, remove)) => format!("{set}, output_json = :output REMOVE {remove}"),
            None => format!("{expression}, output_json = :output"),
        };
        let update = self
            .status_update(ctx, execution_id, &status, None)?
            .update_expression(expression)
            .expression_attribute_values(":output", AttributeValue::S(output_json));

        match Self::require_execution_item(update, None).send().await {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                let conflict = format!(
                    "Execution {} is already finished; a finished execution is not written again",
                    execution_id
                );
                let error = self
                    .explain_failed_condition(ctx, execution_id, conflict)
                    .await;
                operation.finish("concurrent_update");
                Err(error)
            }
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to complete execution");
                operation.failed();
                Err(super::super::transient::sdk_error(
                    "DynamoDB update_item failed",
                    &e,
                ))
            }
        }
    }

    async fn update_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("update_heartbeat");
        let update = self.heartbeat_update(ctx, execution_id, node_id)?;
        let reset = self.backoff_reset_update(ctx, execution_id, node_id)?;

        match update.send().await {
            Ok(_) => {
                Self::reset_backoff_after_beat(reset, execution_id).await;
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                // A missing or foreign execution fails the same condition; report it as NotFound
                self.get_execution(ctx, execution_id).await?;
                warn!(
                    execution_id = %execution_id,
                    node_id = %node_id,
                    "Heartbeat rejected: execution is owned by a different node"
                );
                Err(WorkflowError::ConcurrentUpdate(format!(
                    "Execution {} is not owned by node {}",
                    execution_id, node_id
                )))
            }
            Err(e) => {
                let error_code = e.code().unwrap_or("unknown").to_string();
                let error_message = e.message().map_or_else(|| e.to_string(), str::to_string);
                error!(
                    error = %e,
                    execution_id = %execution_id,
                    error_code = %error_code,
                    "Failed to update heartbeat"
                );
                operation.failed();
                Err(super::super::transient::sdk_classified(
                    format!(
                        "DynamoDB update_item failed: {} (code: {})",
                        error_message, error_code
                    ),
                    &e,
                ))
            }
        }
    }

    async fn create_step_execution_with_attempt(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        input: Value,
        attempt: u32,
    ) -> Result<String, WorkflowError> {
        let operation = Operation::start("create_step_execution");
        // The execution id inside the step id lets get/complete derive the item key
        let step_execution_id = format!("{}{}{}", execution_id, STEP_ID_SEPARATOR, self.ids.next());

        check_json_value(&input)?;
        let input_json = serde_json::to_string(&input)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        let item = Self::step_item(
            ctx,
            execution_id,
            &step_execution_id,
            step_id,
            input_json,
            attempt,
        )?;

        self.write_step(ctx, execution_id, step_id, item, operation)
            .await?;
        Ok(step_execution_id)
    }

    async fn get_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
    ) -> Result<StepExecution, WorkflowError> {
        let operation = Operation::start("get_step_execution");
        let not_found =
            || WorkflowError::NotFound(format!("Step execution {} not found", step_exec_id));

        // The scope is checked before the id, so an unusable scope is `PermissionDenied`
        // whatever the id looks like (the SQL backend does the same).
        require_scope(ctx)?;
        // The step item key is derived from the id: the pk is the tenant-scoped execution id
        // embedded in it, so a foreign or malformed id simply addresses no item.
        let execution_id = Self::execution_id_of_step(step_exec_id).ok_or_else(not_found)?;
        let pk = Self::composite_key(ctx, execution_id)?;

        let sk = format!("STEP#{}", step_exec_id);
        match self.get_item(self.step_executions_table(), pk, &sk).await {
            Ok(Some(item)) => {
                operation.finish("found");
                Self::item_to_step_execution(&item)
            }
            Ok(None) => {
                operation.finish("not_found");
                Err(not_found())
            }
            Err(e) => {
                operation.failed();
                Err(e)
            }
        }
    }

    async fn complete_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
        status: StepStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("complete_step_execution");

        // The scope first (see `get_step_execution`); the key is derived from the id, and a
        // foreign or malformed id addresses no item
        require_scope(ctx)?;
        let not_found =
            || WorkflowError::NotFound(format!("Step execution {} not found", step_exec_id));
        let execution_id = Self::execution_id_of_step(step_exec_id).ok_or_else(not_found)?;
        let pk = Self::composite_key(ctx, execution_id)?;
        let has_error = error.is_some();
        let (expression, values) = Self::step_completion(status, output, error)?;

        let mut update = self
            .client
            .update_item()
            .table_name(self.step_executions_table())
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S(format!("STEP#{}", step_exec_id)))
            .update_expression(expression)
            .expression_attribute_names("#status", "status")
            // update_item would otherwise create a phantom row for a missing step; the step
            // must still be RUNNING (compare-and-set, the same rule
            // as the SQL backend): a step that was closed meanwhile is `ConcurrentUpdate`
            .condition_expression("attribute_exists(pk) AND #status = :running")
            .expression_attribute_values(":running", AttributeValue::S("RUNNING".to_string()));
        if has_error {
            update = update.expression_attribute_names("#error", "error");
        }
        for (name, value) in values {
            update = update.expression_attribute_values(name, value);
        }
        match update.send().await {
            Ok(_) => {
                operation.finish("success");
                Ok(())
            }
            Err(e) if Self::condition_failed(&e) => {
                // Missing and no-longer-RUNNING fail the same condition
                self.get_step_execution(ctx, step_exec_id).await?;
                operation.finish("concurrent_update");
                Err(WorkflowError::ConcurrentUpdate(format!(
                    "Step execution {} is no longer RUNNING; it was closed by another writer",
                    step_exec_id
                )))
            }
            Err(e) => {
                error!(error = %e, step_exec_id = %step_exec_id, "Failed to complete step execution");
                operation.failed();
                Err(super::super::transient::sdk_error(
                    "DynamoDB update_item failed",
                    &e,
                ))
            }
        }
    }

    /// One page of the step history: a strongly consistent `Query` on the execution's partition,
    /// `begins_with(sk, "STEP#")` for the first page and `sk > :after` after a token (a range
    /// condition, not an `ExclusiveStartKey`), with `Limit`. The order is the sort
    /// key, `STEP#{step execution id}`, and the id is `{execution id}:{ULID}`. Decision: the
    /// order is the ULID order, not (`started_at`, id). Sorting by start time
    /// would need the whole partition read and sorted in memory, which is what paging removes;
    /// the ULIDs of one storage instance increase with creation, so the two orders agree for
    /// steps written by one instance, and differ only for steps of instances whose clocks are
    /// more than a second apart. The token's key is `[tenant, namespace, step execution id]`.
    async fn get_step_execution_history(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<StepExecution>, WorkflowError> {
        let operation = Operation::start("get_step_execution_history");
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after.map(|key| scoped_fields(ctx, &key, 1)).transpose()?;
        // The token must name a step of THIS execution (`{execution id}:{ULID}`); anything else
        // would be a range condition on another execution's key space
        if let Some(fields) = &after {
            require_token_part("id", &fields[0])?;
            if Self::execution_id_of_step(&fields[0]) != Some(execution_id) {
                return Err(malformed_token());
            }
        }
        // Step rows are keyed by the tenant-scoped execution id; resolving the
        // execution first makes a missing or foreign one NotFound, not an empty history.
        self.get_execution(ctx, execution_id).await?;

        let start = after.as_ref().map(|fields| fields[0].as_str());
        let items = self
            .step_items(ctx, execution_id, start, overfetch_limit(limit))
            .await?
            .items;
        let page = Page::from_overfetch(items, limit, |item| {
            encode_key(&[
                tenant_id,
                namespace,
                Self::string_attr(item, "step_execution_id"),
            ])
        });
        // A row that cannot be read FAILS the read, naming the row (as on SQL):
        // a resume replays this history, and a skipped COMPLETED row
        // would make it run that step again. With paging the page that holds it fails.
        let items = page
            .items
            .iter()
            .map(|item| {
                Self::item_to_step_execution(item).map_err(|error| {
                    let id = Self::string_attr(item, "step_execution_id");
                    unreadable_row("step_execution", id, &error)
                })
            })
            .collect::<Result<Vec<_>, _>>();
        match items {
            Ok(items) => {
                operation.finish("success");
                Ok(Page {
                    items,
                    next: page.next,
                })
            }
            Err(error) => {
                operation.failed();
                Err(error)
            }
        }
    }

    async fn send_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
        payload: Value,
    ) -> Result<(), WorkflowError> {
        let operation = Operation::start("send_signal");
        let signal_id = self.ids.next();
        let received_at = Utc::now().timestamp();
        // The id keeps signals received in the same second apart; it is a monotonic ULID, so
        // within one storage instance they sort in arrival order, like the SQL backend
        let sk = format!(
            "{}{}#{}",
            Self::signal_sk_prefix(signal_name),
            received_at,
            signal_id
        );

        check_json_value(&payload)?;
        let payload_json = serde_json::to_string(&payload)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;

        let item = HashMap::from([
            (
                "pk".to_string(),
                AttributeValue::S(Self::composite_key(ctx, execution_id)?),
            ),
            ("sk".to_string(), AttributeValue::S(sk)),
            ("signal_id".to_string(), AttributeValue::S(signal_id)),
            (
                "execution_id".to_string(),
                AttributeValue::S(execution_id.to_string()),
            ),
            (
                "signal_name".to_string(),
                AttributeValue::S(signal_name.to_string()),
            ),
            ("payload".to_string(), AttributeValue::S(payload_json)),
            (
                "received_at".to_string(),
                AttributeValue::N(received_at.to_string()),
            ),
        ]);

        // Verify the tenant-scoped execution exists and write the signal in one
        // transaction, so a missing or foreign execution never receives a signal.
        let parent = (
            Self::composite_key(ctx, execution_id)?,
            EXECUTION_SORT_KEY.to_string(),
        );
        let written = self
            .put_if_exists(self.executions_table(), parent, &self.signals_table(), item)
            .await;
        match written {
            Ok(true) => {
                operation.finish("success");
                self.signal_bell.notify_waiters();
                Ok(())
            }
            Ok(false) => Err(WorkflowError::NotFound(format!(
                "Execution {} not found",
                execution_id
            ))),
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, signal_name = %signal_name, "Failed to send signal");
                operation.failed();
                Err(e)
            }
        }
    }

    fn signal_bell(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(self.signal_bell.clone())
    }

    async fn check_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
    ) -> Result<Option<Value>, WorkflowError> {
        let operation = Operation::start("check_signal");
        // Signal rows are keyed by the tenant-scoped execution id; resolving the
        // execution first makes a missing or foreign one NotFound, not "no signal".
        self.get_execution(ctx, execution_id).await?;

        // A stored payload that is not valid JSON is consumed and skipped, like an
        // unreadable item in a list, so it cannot block the signals behind it
        let mut payload = None;
        while let Some((signal_id, payload_json)) = self
            .take_oldest_signal(ctx, execution_id, signal_name)
            .await?
        {
            let parsed = serde_json::from_str(&payload_json).map_err(|e| {
                WorkflowError::Serialization(format!("Invalid JSON in signal payload: {}", e))
            });
            payload = skip_unreadable("signal", &signal_id, parsed);
            if payload.is_some() {
                break;
            }
        }

        operation.finish(if payload.is_some() {
            "found"
        } else {
            "not_found"
        });
        Ok(payload)
    }

    /// One page of the executions of the scope, in (creation time, execution id) order, the SQL
    /// order. Without a `node_id` each status is one query of the status index (partition
    /// `status_scope`); with a `node_id` the owner's executions come from the node index
    /// (partition `node_owner`) and the statuses are a filter. Both indexes are sorted by the
    /// immutable `created_key`, so the streams of several statuses merge into ONE order
    /// ([`merge`]) and the token is ONE position, `[tenant, namespace, creation time, execution
    /// id]`, the same shape as SQL's. The definition id is a filter inside the same query.
    ///
    /// The continuation is a range condition on `created_key`, never an `ExclusiveStartKey`, so
    /// an execution that changed status or owner between pages cannot invalidate the cursor and
    /// an item is never returned twice. A query cut short by [`MAX_QUERY_ROUNDS`] gives a short
    /// page WITH a cursor (the position DynamoDB reached).
    async fn list_executions_by_status(
        &self,
        ctx: &RequestContext,
        statuses: Vec<ExecutionStatus>,
        node_id: Option<&str>,
        definition_id: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowExecution>, WorkflowError> {
        let operation = Operation::start("list_executions_by_status");
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after
            .map(|key| -> Result<String, WorkflowError> {
                let fields = scoped_fields(ctx, &key, 2)?;
                let created_at = fields[0].parse::<i64>().ok().filter(|time| *time >= 0);
                let created_at = created_at
                    .filter(|_| !fields[1].is_empty())
                    .ok_or_else(malformed_token)?;
                require_token_part("id", &fields[1])?;
                Ok(created_key(created_at, &fields[1]))
            })
            .transpose()?;
        // The filters are values the storage could hold, refused like on every other call
        node_id.map(require_node_id).transpose()?;
        definition_id
            .map(|id| require_definition_part("id", id))
            .transpose()?;

        // A status listed twice is read once, like the SQL `IN` list; none is an empty page
        let mut statuses = statuses;
        statuses.sort_by_key(|status| status.as_sql_str());
        statuses.dedup();
        if statuses.is_empty() {
            operation.finish("success");
            return Ok(Page {
                items: Vec::new(),
                next: None,
            });
        }

        let streams = self
            .execution_streams(
                ctx,
                &statuses,
                (node_id, definition_id),
                after.as_deref(),
                overfetch_limit(limit),
            )
            .await?;
        let merged = merge(streams, limit);
        let next =
            merged
                .position
                .as_deref()
                .and_then(created_key_parts)
                .map(|(created_at, id)| {
                    encode_token(&encode_key(&[
                        tenant_id,
                        namespace,
                        &created_at.to_string(),
                        id,
                    ]))
                });
        let items = merged
            .emitted
            .into_iter()
            .filter_map(|(_, item)| {
                let id = Self::string_attr(&item, "execution_id").to_string();
                skip_unreadable("execution", &id, Self::item_to_execution(&item))
            })
            .collect();

        operation.finish("success");
        Ok(Page { items, next })
    }

    /// One page of the stale scan, in the merged (heartbeat, tenant, namespace, execution id)
    /// order. The recovery index is read as one query per shard of each in-flight status; the
    /// streams are merged by [`merge`]. The token holds one cursor per shard that is not
    /// finished (see [`Self::recovery_page`] and [`Self::stale_cursors`]): keys DynamoDB
    /// itself returned. The confirming strongly consistent read
    /// covers the page only, and drops entries that are no longer stale, so a page can hold
    /// fewer than `limit` items while `next` is present; a heartbeat between two pages moves
    /// the entry in the index (documented on the trait).
    async fn list_stale_executions(
        &self,
        _scope: &RecoveryScope,
        only_scope: Option<(&str, &str)>,
        stale_threshold_seconds: u64,
        statuses: Vec<ExecutionStatus>,
        page: CursorPageRequest,
    ) -> Result<Page<(RequestContext, WorkflowExecution)>, WorkflowError> {
        let only_scope = require_filter_scope(only_scope)?;
        let (limit, after) = page.resolve_up_to(MAX_STALE_TOKEN_LEN)?;

        // Only in-flight executions are in the index, and only they can be stale
        let mut wanted: Vec<_> = statuses.into_iter().filter(is_in_flight).collect();
        wanted.sort_by_key(|status| status.as_sql_str());
        wanted.dedup();

        let cursors = after
            .map(|key| Self::stale_cursors(&key, only_scope, &wanted))
            .transpose()?;
        let operation = Operation::start("list_stale_executions");
        let threshold = i64::try_from(stale_threshold_seconds).unwrap_or(i64::MAX);
        let now = Utc::now().timestamp();
        let times = (now, now.saturating_sub(threshold));

        let (candidates, next) = self
            .recovery_page(&wanted, times, only_scope, cursors, limit)
            .await?;
        let stale = self.confirmed_stale(&candidates, &wanted, times).await?;

        operation.finish("success");
        Ok(Page {
            items: stale,
            next: next.map(|cursors| encode_token(&Self::stale_token_key(&cursors))),
        })
    }

    async fn claim_stale_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        new_node_id: &str,
        stale_threshold_seconds: u64,
        decision: ClaimDecision<'_>,
    ) -> Result<u32, WorkflowError> {
        require_claim_decision(&decision)?;
        let now_secs = Utc::now().timestamp();
        let threshold = i64::try_from(stale_threshold_seconds).unwrap_or(i64::MAX);
        let cutoff = now_secs.saturating_sub(threshold);
        let (update, expected_attempts) = match decision {
            ClaimDecision::Resume {
                expected_attempts,
                retry_delay_secs,
            } => {
                // Bounded by `MAX_RETRY_DELAY_SECS`, checked above
                let not_before =
                    now_secs.saturating_add(i64::try_from(retry_delay_secs).unwrap_or(0));
                let update = self
                    .resume_update(ctx, execution_id, new_node_id, not_before)?
                    .expression_attribute_values(
                        ":next_attempts",
                        AttributeValue::N(expected_attempts.saturating_add(1).to_string()),
                    );
                (update, expected_attempts)
            }
            ClaimDecision::Exhausted {
                expected_attempts,
                reason,
            } => {
                let failed = ExecutionStatus::ExecutionStatusFailed;
                let update = self.status_update(ctx, execution_id, &failed, Some(reason))?;
                (update, expected_attempts)
            }
        };
        let status_value =
            |status: ExecutionStatus| AttributeValue::S(status.as_sql_str().to_string());
        let result = update
            .condition_expression(CLAIM_CONDITION)
            .expression_attribute_names("#status", "status")
            .expression_attribute_values(":now", AttributeValue::N(now_secs.to_string()))
            .expression_attribute_values(":cutoff", AttributeValue::N(cutoff.to_string()))
            .expression_attribute_values(
                ":running",
                status_value(ExecutionStatus::ExecutionStatusRunning),
            )
            .expression_attribute_values(
                ":pending",
                status_value(ExecutionStatus::ExecutionStatusPending),
            )
            .expression_attribute_values(
                ":expected",
                AttributeValue::N(expected_attempts.to_string()),
            )
            .send()
            .await;

        match result {
            Ok(_) => Ok(match decision {
                ClaimDecision::Resume { .. } => expected_attempts.saturating_add(1),
                ClaimDecision::Exhausted { .. } => expected_attempts,
            }),
            Err(e) if Self::condition_failed(&e) => {
                // A missing or foreign execution fails the same condition; report it as NotFound
                self.get_execution(ctx, execution_id).await?;
                Err(WorkflowError::ConcurrentUpdate(format!(
                    "Execution {} is no longer stale, is backed off or was claimed first",
                    execution_id
                )))
            }
            Err(e) => {
                error!(error = %e, execution_id = %execution_id, "Failed to claim execution");
                Err(super::super::transient::sdk_error(
                    "DynamoDB update_item failed",
                    &e,
                ))
            }
        }
    }

    /// Releases the RUNNING executions `node_id` owns in the caller's scope (see
    /// [`WorkflowStorage::release_ownership`]).
    ///
    /// The owned executions come from the eventually consistent `node_index`, so one written
    /// moments ago may be missed; the stale scan recovers it once its heartbeat is old enough.
    /// Each execution is then released by its own conditional write (still RUNNING and still
    /// owned by `node_id`), so an execution that finished or changed hands in between is left
    /// alone and not counted. The writes are sequential: a node owns few executions at
    /// shutdown, and each write is independent.
    async fn release_ownership(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, WorkflowError> {
        let operation = Operation::start("release_ownership");
        require_scope(ctx)?;

        // The owned executions are read and released a bounded page at a time. The next page
        // continues at the LastEvaluatedKey DynamoDB returned (never
        // a key built by this code), so every execution of the node's partition is read once.
        let mut released = 0;
        let mut resume = None;
        loop {
            let read = self.running_of_node(ctx, node_id, resume.take()).await?;
            resume = read.resume;
            for item in &read.items {
                let execution_id = Self::string_attr(item, "execution_id");
                match self.release_item(ctx, execution_id, node_id).await {
                    Ok(true) => released += 1,
                    Ok(false) => {}
                    Err(e) => {
                        operation.failed();
                        return Err(e);
                    }
                }
            }
            if resume.is_none() {
                break;
            }
        }

        operation.finish("success");
        Ok(released)
    }
}
