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
impl WorkflowStorage for SqlWorkflowStorage {
    /// Save workflow definition (serialized as proto binary)
    async fn save_definition(
        &self,
        ctx: &RequestContext,
        def: &WorkflowDefinition,
    ) -> Result<(), WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        // The same rule as DynamoDB: an id or version that is empty or has the key delimiter
        // is refused on every backend
        require_definition_part("id", &def.id)?;
        require_definition_part("version", &def.version)?;
        // Step, branch and map item ids must be unique (see `validate_definition`)
        validate_definition(def)?;
        let definition_bytes = encode_definition(def)?;

        self.execute(
            "INSERT INTO workflow_definitions
                 (id, version, name, tenant_id, namespace, definition_proto)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT (tenant_id, namespace, id, version) DO UPDATE SET
                 name = excluded.name,
                 definition_proto = excluded.definition_proto,
                 updated_at = CURRENT_TIMESTAMP",
            &[
                Bind::Text(&def.id),
                Bind::Text(&def.version),
                Bind::Text(&def.name),
                Bind::Text(tenant_id),
                Bind::Text(namespace),
                Bind::Bytes(&definition_bytes),
            ],
        )
        .await?;
        Ok(())
    }

    /// Get workflow definition
    async fn get_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        require_definition_part("id", id)?;
        require_definition_part("version", version)?;
        let definition_bytes = self
            .fetch_optional(
                "SELECT definition_proto FROM workflow_definitions
                 WHERE id = ? AND version = ? AND tenant_id = ? AND namespace = ?",
                &[
                    Bind::Text(id),
                    Bind::Text(version),
                    Bind::Text(tenant_id),
                    Bind::Text(namespace),
                ],
                first_bytes,
                first_bytes,
            )
            .await?
            .ok_or_else(|| {
                WorkflowError::NotFound(format!("Definition {}:{} not found", id, version))
            })?;

        decode_definition(&definition_bytes)
    }

    /// One page of the versions of definition `id` in the caller's scope, ordered by version in
    /// byte order; empty if there is no such definition.
    ///
    /// Reads the version column only, so resolving "the latest version" does not decode every
    /// definition of the scope. Keyset: `version > :after`, the token's key being
    /// `[tenant, namespace, id, version]`.
    async fn list_definition_versions(
        &self,
        ctx: &RequestContext,
        id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<String>, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        require_definition_part("id", id)?;
        let (limit, after) = page.resolve()?;
        let after = after.map(|key| scoped_fields(ctx, &key, 2)).transpose()?;
        // The token must name this definition (DynamoDB reads another definition's key space
        // otherwise); the same on both backends
        if after.as_ref().is_some_and(|after| after[0] != id) {
            return Err(malformed_token());
        }
        // The version of the token must be one a save could have stored (no control character,
        // for one: PostgreSQL rejects a NUL parameter); the id is the checked `id` above
        if let Some(after) = &after {
            require_token_part("version", &after[1])?;
        }

        let version = self.byte_order("version");
        let mut sql = String::from(
            "SELECT version FROM workflow_definitions
             WHERE id = ? AND tenant_id = ? AND namespace = ?",
        );
        let mut binds = vec![Bind::Text(id), Bind::Text(tenant_id), Bind::Text(namespace)];
        if let Some(after) = &after {
            sql.push_str(&format!(" AND {version} > ?"));
            binds.push(Bind::Text(&after[1]));
        }
        sql.push_str(&format!(" ORDER BY {version} ASC LIMIT ?"));
        binds.push(Bind::Int(overfetch_bind(limit)));

        let fetched = self
            .fetch_rows(
                &sql,
                &binds,
                |row| version_keyed(row, tenant_id, namespace, id),
                |row| version_keyed(row, tenant_id, namespace, id),
            )
            .await?;
        let page = Keyed::page(fetched, limit);
        let items = page
            .items
            .into_iter()
            .map(|keyed| keyed.row)
            .collect::<Result<_, _>>()?;
        Ok(Page {
            items,
            next: page.next,
        })
    }

    /// One page of the workflow definitions of the caller's scope, ordered by id, then version,
    /// in byte order; `name_prefix` filters on the definition name. Keyset:
    /// `(id, version) > (:after_id, :after_version)`, the token's key being
    /// `[tenant, namespace, id, version]`.
    async fn list_definitions(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowDefinition>, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after.map(|key| scoped_fields(ctx, &key, 2)).transpose()?;
        // The same rule as DynamoDB's token check: the id and version of the token are values a
        // save could have stored
        if let Some(after) = &after {
            require_token_part("id", &after[0])?;
            require_token_part("version", &after[1])?;
        }

        let (id, version) = (self.byte_order("id"), self.byte_order("version"));
        let mut sql = String::from(
            "SELECT definition_proto, id, version FROM workflow_definitions
             WHERE tenant_id = ? AND namespace = ?",
        );
        let mut binds = vec![Bind::Text(tenant_id), Bind::Text(namespace)];
        // The prefix is literal and case-sensitive, like DynamoDB's `starts_with`: it is
        // compared with `substr` and `=`, not `LIKE`, which would read `%` and `_` as wildcards
        // and (on SQLite) ignore ASCII case. The length is in characters on both databases.
        if let Some(prefix) = name_prefix {
            let length = i64::try_from(prefix.chars().count()).unwrap_or(i64::MAX);
            sql.push_str(" AND substr(name, 1, CAST(? AS INTEGER)) = ?");
            binds.push(Bind::Int(length));
            binds.push(Bind::Text(prefix));
        }
        if let Some(after) = &after {
            sql.push_str(&format!(" AND ({id}, {version}) > (?, ?)"));
            binds.push(Bind::Text(&after[0]));
            binds.push(Bind::Text(&after[1]));
        }
        // Byte order on both databases and both backends (see `byte_order`)
        sql.push_str(&format!(" ORDER BY {id} ASC, {version} ASC LIMIT ?"));
        binds.push(Bind::Int(overfetch_bind(limit)));

        let fetched = self
            .fetch_rows(
                &sql,
                &binds,
                |row| definition_keyed(row, tenant_id, namespace),
                |row| definition_keyed(row, tenant_id, namespace),
            )
            .await?;
        Ok(map_page(Keyed::page(fetched, limit), |keyed| {
            skip_unreadable("definition", &keyed.id, keyed.row)
        }))
    }

    /// Delete a workflow definition; an empty `version` deletes all versions.
    async fn delete_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<(), WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        require_definition_part("id", id)?;
        // An empty version means every version; any other must be addressable
        if !version.is_empty() {
            require_definition_part("version", version)?;
        }

        // A definition that executions still reference is refused with `InvalidDefinition`
        // naming the referenced version, like DynamoDB, and nothing is deleted. The check gives
        // the message; the foreign key below is what makes it race-free (an execution created
        // between check and delete makes the DELETE fail as a whole, which is mapped the same
        // way, so a raw constraint error never reaches the caller).
        let mut reference_check = String::from(
            "SELECT definition_version FROM workflow_executions
             WHERE tenant_id = ? AND namespace = ? AND definition_id = ?",
        );
        let mut reference_binds =
            vec![Bind::Text(tenant_id), Bind::Text(namespace), Bind::Text(id)];
        let mut sql = String::from(
            "DELETE FROM workflow_definitions WHERE id = ? AND tenant_id = ? AND namespace = ?",
        );
        let mut binds = vec![Bind::Text(id), Bind::Text(tenant_id), Bind::Text(namespace)];
        if !version.is_empty() {
            reference_check.push_str(" AND definition_version = ?");
            reference_binds.push(Bind::Text(version));
            sql.push_str(" AND version = ?");
            binds.push(Bind::Text(version));
        }
        reference_check.push_str(" LIMIT 1");
        let still_referenced = |referenced_version: &str| {
            WorkflowError::InvalidDefinition(format!(
                "Definition {}:{} is still referenced by executions and cannot be deleted",
                id, referenced_version
            ))
        };
        if let Some(referenced_version) = self
            .fetch_optional(&reference_check, &reference_binds, first_text, first_text)
            .await?
        {
            return Err(still_referenced(&referenced_version));
        }
        match self.execute_raw(&sql, &binds).await {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(error)) if error.is_foreign_key_violation() => {
                Err(still_referenced(version))
            }
            Err(e) => Err(storage_error(e)),
        }
    }

    /// Create workflow execution with node ownership
    async fn create_execution_with_node(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
        node_id: Option<&str>,
    ) -> Result<String, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        require_definition_part("id", definition_id)?;
        require_definition_part("version", definition_version)?;
        // The same bound as DynamoDB's node index key, so a node id is accepted alike
        node_id.map(require_node_id).transpose()?;
        check_json_value(&input)?;
        let execution_id = self.ids.next();
        let input_json = serde_json::to_string(&input)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;

        // Selecting the identity from the definition row inserts the execution only if the
        // definition exists in the caller's scope, in one statement (the foreign key alone
        // would report a missing definition as a storage error). The labels are written in the
        // same transaction, so an execution never exists with only some of its labels.
        let insert = self.dialect(
            "INSERT INTO workflow_executions
                 (execution_id, definition_id, definition_version, status, input_json,
                  node_id, tenant_id, namespace, version, last_heartbeat)
             SELECT CAST(? AS TEXT), id, version, CAST(? AS TEXT), CAST(? AS TEXT),
                    CAST(? AS TEXT), tenant_id, namespace, 1, CURRENT_TIMESTAMP
             FROM workflow_definitions
             WHERE tenant_id = ? AND namespace = ? AND id = ? AND version = ?",
        );
        let insert_label = self.dialect(
            "INSERT INTO workflow_execution_labels (execution_id, label_key, label_value)
             VALUES (?, ?, ?)",
        );
        let binds = [
            Bind::Text(&execution_id),
            Bind::Text(ExecutionStatus::ExecutionStatusPending.as_sql_str()),
            Bind::Text(&input_json),
            Bind::NullableText(node_id),
            Bind::Text(tenant_id),
            Bind::Text(namespace),
            Bind::Text(definition_id),
            Bind::Text(definition_version),
        ];
        macro_rules! insert_in_transaction {
            ($pool:expr) => {{
                let mut transaction = $pool.begin().await.map_err(storage_error)?;
                let inserted = bind_values(sqlx::query(sqlx::AssertSqlSafe(&*insert)), &binds)
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?
                    .rows_affected();
                if inserted > 0 {
                    for (key, value) in &labels {
                        let label_binds = [
                            Bind::Text(&execution_id),
                            Bind::Text(key),
                            Bind::Text(value),
                        ];
                        bind_values(
                            sqlx::query(sqlx::AssertSqlSafe(&*insert_label)),
                            &label_binds,
                        )
                        .execute(&mut *transaction)
                        .await
                        .map_err(storage_error)?;
                    }
                    transaction.commit().await.map_err(storage_error)?;
                }
                inserted
            }};
        }
        let inserted = match &self.pool {
            SqlPool::Sqlite(pool) => insert_in_transaction!(pool),
            SqlPool::Postgres(pool) => insert_in_transaction!(pool),
        };
        if inserted == 0 {
            return Err(WorkflowError::NotFound(format!(
                "Definition {}:{} not found",
                definition_id, definition_version
            )));
        }

        Ok(execution_id)
    }

    /// Get workflow execution (returns proto WorkflowExecution)
    async fn get_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<WorkflowExecution, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        let row = self
            .get_execution_row_with_tenant(execution_id, tenant_id, namespace)
            .await?;
        row.try_into()
    }

    /// Update execution status with version check (optimistic locking).
    ///
    /// Tenant and namespace are part of the UPDATE predicate, so ownership is
    /// verified atomically with the write. An execution outside the caller's
    /// tenant/namespace is NotFound.
    async fn update_execution_status_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: ExecutionStatus,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        let rows_affected = self
            .write_status(execution_id, tenant_id, namespace, status, expected_version)
            .await?;
        if rows_affected == 0 {
            return self
                .explain_lost_update(execution_id, tenant_id, namespace, expected_version)
                .await;
        }
        Ok(())
    }

    /// Update heartbeat for a workflow execution.
    ///
    /// A foreign or missing execution is NotFound. An execution owned by a different node
    /// (or by none) is left untouched and reported as ConcurrentUpdate, so a node that has
    /// lost an execution to another node finds out on its next heartbeat.
    async fn update_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<(), WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        // A beat after `not_before` proves the run outlived its backoff: the counter and the
        // backoff are reset in the same write (both CASEs read the row as it was before)
        let outlived = format!(
            "not_before IS NOT NULL AND not_before <= {}",
            self.now_sql()
        );
        let rows_affected = self
            .execute(
                &format!(
                    "UPDATE workflow_executions
                     SET last_heartbeat = CURRENT_TIMESTAMP,
                         updated_at = CURRENT_TIMESTAMP,
                         resume_attempts = CASE WHEN {outlived} THEN 0 ELSE resume_attempts END,
                         not_before = CASE WHEN {outlived} THEN NULL ELSE not_before END
                     WHERE execution_id = ? AND tenant_id = ? AND namespace = ? AND node_id = ?"
                ),
                &[
                    Bind::Text(execution_id),
                    Bind::Text(tenant_id),
                    Bind::Text(namespace),
                    Bind::Text(node_id),
                ],
            )
            .await?;

        if rows_affected == 0 {
            self.require_execution(execution_id, tenant_id, namespace)
                .await?;
            return Err(WorkflowError::ConcurrentUpdate(format!(
                "Execution {} is not owned by node {}",
                execution_id, node_id
            )));
        }

        Ok(())
    }

    /// Update execution output with version check (optimistic locking).
    ///
    /// Tenant and namespace are part of the UPDATE predicate, so ownership is
    /// verified atomically with the write. An execution outside the caller's
    /// tenant/namespace is NotFound.
    async fn update_execution_output_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        check_json_value(&output)?;
        let output_json = serde_json::to_string(&output)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        let (tenant_id, namespace) = require_scope(ctx)?;

        // Compare-and-set: the output of a final execution is never replaced (a resume or a
        // zombie executor that finishes late must not overwrite what ended the execution)
        let mut sql = format!(
            "UPDATE workflow_executions
             SET output_json = ?,
                 version = version + 1,
                 updated_at = CURRENT_TIMESTAMP
             WHERE execution_id = ? AND tenant_id = ? AND namespace = ?
               AND {}",
            not_final_sql()
        );
        let mut binds = vec![
            Bind::Text(&output_json),
            Bind::Text(execution_id),
            Bind::Text(tenant_id),
            Bind::Text(namespace),
        ];
        if let Some(version) = expected_version {
            sql.push_str(" AND version = ?");
            binds.push(Bind::Int(version as i64));
        }

        if self.execute(&sql, &binds).await? == 0 {
            return self
                .explain_lost_update(execution_id, tenant_id, namespace, expected_version)
                .await;
        }

        Ok(())
    }

    /// Output and COMPLETED in one UPDATE: a crash leaves both or neither.
    async fn complete_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
    ) -> Result<(), WorkflowError> {
        check_json_value(&output)?;
        let output_json = serde_json::to_string(&output)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        let (tenant_id, namespace) = require_scope(ctx)?;
        let sql = format!(
            "UPDATE workflow_executions
             SET output_json = ?,
                 status = 'COMPLETED',
                 version = version + 1,
                 updated_at = CURRENT_TIMESTAMP,
                 completed_at = CURRENT_TIMESTAMP
             WHERE execution_id = ? AND tenant_id = ? AND namespace = ?
               AND {}",
            not_final_sql()
        );
        let binds = [
            Bind::Text(&output_json),
            Bind::Text(execution_id),
            Bind::Text(tenant_id),
            Bind::Text(namespace),
        ];
        if self.execute(&sql, &binds).await? == 0 {
            return self
                .explain_lost_update(execution_id, tenant_id, namespace, None)
                .await;
        }
        Ok(())
    }

    /// Create step execution with specific attempt number.
    ///
    /// Step rows carry no tenant column, so the row is inserted only if the owning
    /// execution matches the caller's tenant and namespace, in a single statement;
    /// otherwise NotFound.
    async fn create_step_execution_with_attempt(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        input: Value,
        attempt: u32,
    ) -> Result<String, WorkflowError> {
        check_json_value(&input)?;
        let step_exec_id = self.ids.next();
        let input_json = serde_json::to_string(&input)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        let (tenant_id, namespace) = require_scope(ctx)?;

        let rows_affected = self
            .execute(
                "INSERT INTO step_executions
                     (step_execution_id, execution_id, step_id, status, input_json, attempt,
                      started_at)
                 SELECT CAST(? AS TEXT), execution_id, CAST(? AS TEXT), CAST(? AS TEXT),
                        CAST(? AS TEXT), CAST(? AS BIGINT), CURRENT_TIMESTAMP
                 FROM workflow_executions
                 WHERE execution_id = ? AND tenant_id = ? AND namespace = ?",
                &[
                    Bind::Text(&step_exec_id),
                    Bind::Text(step_id),
                    Bind::Text(StepStatus::StepStatusRunning.as_sql_str()),
                    Bind::Text(&input_json),
                    Bind::Int(i64::from(attempt)),
                    Bind::Text(execution_id),
                    Bind::Text(tenant_id),
                    Bind::Text(namespace),
                ],
            )
            .await?;

        if rows_affected == 0 {
            return Err(WorkflowError::NotFound(format!(
                "Execution {} not found",
                execution_id
            )));
        }

        Ok(step_exec_id)
    }

    /// Get step execution by ID; a step of an execution outside the caller's
    /// tenant/namespace is NotFound
    async fn get_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
    ) -> Result<StepExecution, WorkflowError> {
        let row = self.get_step_execution_row(ctx, step_exec_id).await?;
        row.try_into()
    }

    /// Complete step execution with status, output, and/or error.
    ///
    /// The UPDATE applies only if the owning execution matches the caller's tenant
    /// and namespace AND the step is still RUNNING (compare-and-set): a step that was already closed is `ConcurrentUpdate`, so a zombie executor
    /// that finishes late cannot overwrite the CANCELLED row a resume closed it with. A
    /// foreign or missing step is NotFound.
    async fn complete_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
        status: StepStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<(), WorkflowError> {
        let status_str = status.as_sql_str();
        if let Some(output) = &output {
            check_json_value(output)?;
        }
        let output_json = output
            .map(|v| serde_json::to_string(&v))
            .transpose()
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        let (tenant_id, namespace) = require_scope(ctx)?;

        let rows_affected = self
            .execute(
                "UPDATE step_executions
                 SET status = ?,
                     output_json = ?,
                     error = ?,
                     completed_at = CURRENT_TIMESTAMP
                 WHERE step_execution_id = ?
                   AND status = 'RUNNING'
                   AND execution_id IN (
                       SELECT execution_id FROM workflow_executions
                       WHERE tenant_id = ? AND namespace = ?)",
                &[
                    Bind::Text(status_str),
                    Bind::NullableText(output_json.as_deref()),
                    Bind::NullableText(error.as_deref()),
                    Bind::Text(step_exec_id),
                    Bind::Text(tenant_id),
                    Bind::Text(namespace),
                ],
            )
            .await?;

        if rows_affected == 0 {
            // A step of the scope that is no longer RUNNING lost the race; anything else is
            // not there (for this caller)
            self.get_step_execution_row(ctx, step_exec_id).await?;
            return Err(WorkflowError::ConcurrentUpdate(format!(
                "Step execution {} is no longer RUNNING; it was closed by another writer",
                step_exec_id
            )));
        }

        Ok(())
    }

    /// One page of the step executions of a workflow execution, ordered by step execution id
    /// (a ULID, so creation order for one storage instance; the order of the DynamoDB backend;
    /// rejected: (start time, id), which needs a second index column and disagrees with
    /// DynamoDB). Keyset: `step_execution_id > :after`, the token's
    /// key being `[tenant, namespace, step execution id]`. A resume must not rely on the
    /// position of a row for "the latest attempt" (the resume log uses the attempt number).
    ///
    /// Step rows carry no tenant column, so ownership is resolved through the
    /// execution row; a foreign execution is NotFound.
    async fn get_step_execution_history(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<StepExecution>, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after.map(|key| scoped_fields(ctx, &key, 1)).transpose()?;
        if let Some(after) = &after {
            require_token_part("id", &after[0])?;
        }
        // Every query is filtered by this execution's id, so a step id of another execution only
        // moves the sweep. (DynamoDB step ids carry their execution id, `{execution}:{ulid}`, and
        // refuse such a token as malformed; both are an error-free or INVALID_ARGUMENT outcome.)
        self.require_execution(execution_id, tenant_id, namespace)
            .await?;
        let rows = self
            .get_step_execution_history_rows(execution_id, (tenant_id, namespace), limit, after)
            .await?;
        let items = rows
            .items
            .into_iter()
            .map(|row| {
                let id = row.step_execution_id.clone();
                StepExecution::try_from(row)
                    .map_err(|error| unreadable_row("step_execution", &id, &error))
            })
            .collect::<Result<_, _>>()?;
        Ok(Page {
            items,
            next: rows.next,
        })
    }

    /// Send a signal to a workflow execution.
    ///
    /// The signal is inserted only if the execution row matches the caller's
    /// tenant and namespace, in a single statement; otherwise NotFound.
    async fn send_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
        payload: Value,
    ) -> Result<(), WorkflowError> {
        check_json_value(&payload)?;
        let signal_id = self.ids.next();
        let payload_json = serde_json::to_string(&payload)
            .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
        let (tenant_id, namespace) = require_scope(ctx)?;

        let rows_affected = self
            .execute(
                "INSERT INTO signals (signal_id, execution_id, signal_name, payload, received_at)
                 SELECT CAST(? AS TEXT), execution_id, CAST(? AS TEXT), CAST(? AS TEXT),
                        CURRENT_TIMESTAMP
                 FROM workflow_executions
                 WHERE execution_id = ? AND tenant_id = ? AND namespace = ?",
                &[
                    Bind::Text(&signal_id),
                    Bind::Text(signal_name),
                    Bind::Text(&payload_json),
                    Bind::Text(execution_id),
                    Bind::Text(tenant_id),
                    Bind::Text(namespace),
                ],
            )
            .await
            .map_err(|e| match e {
                WorkflowError::Storage(message) => {
                    WorkflowError::Storage(format!("Failed to store signal: {}", message))
                }
                WorkflowError::StorageUnavailable(message) => WorkflowError::StorageUnavailable(
                    format!("Failed to store signal: {}", message),
                ),
                other => other,
            })?;

        if rows_affected == 0 {
            return Err(WorkflowError::NotFound(format!(
                "Execution {} not found",
                execution_id
            )));
        }

        self.signal_bell.notify_waiters();
        Ok(())
    }

    fn signal_bell(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(self.signal_bell.clone())
    }

    /// Check if a signal has been received for an execution (consumes it).
    ///
    /// Signal rows carry no tenant column, so ownership is resolved through the
    /// execution row first; a foreign or missing execution is NotFound.
    async fn check_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
    ) -> Result<Option<Value>, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        self.require_execution(execution_id, tenant_id, namespace)
            .await?;
        // A stored payload that is not valid JSON is consumed and skipped, like an
        // unreadable row in a list, so it cannot block the signals behind it
        while let Some((signal_id, payload_json)) = self
            .take_oldest_signal(execution_id, tenant_id, namespace, signal_name)
            .await?
        {
            let payload = serde_json::from_str(&payload_json).map_err(|e| {
                WorkflowError::Serialization(format!("Invalid JSON in signal payload: {}", e))
            });
            if let Some(payload) = skip_unreadable("signal", &signal_id, payload) {
                return Ok(Some(payload));
            }
        }
        Ok(None)
    }

    /// One page of the workflow executions of the caller's scope by status, ordered by
    /// (creation time, execution id). Keyset: `(created_at, execution_id) > (:time, :id)`, the
    /// token's key being `[tenant, namespace, created_at as text, execution id]`. The node and
    /// definition filters are part of the `WHERE`, so every page but the last is full.
    async fn list_executions_by_status(
        &self,
        ctx: &RequestContext,
        statuses: Vec<ExecutionStatus>,
        node_id: Option<&str>,
        definition_id: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowExecution>, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        let (limit, after) = page.resolve()?;
        let after = after.map(|key| scoped_fields(ctx, &key, 2)).transpose()?;
        if let Some(after) = &after {
            self.check_time_position(&after[0])?;
            require_token_part("id", &after[1])?;
        }
        // The filters are ids the storage could hold, refused like on every other call
        node_id.map(require_node_id).transpose()?;
        definition_id
            .map(|id| require_definition_part("id", id))
            .transpose()?;
        let rows = self
            .list_execution_rows_by_status(
                statuses,
                (node_id, definition_id),
                (tenant_id, namespace),
                limit,
                after.as_deref(),
            )
            .await?;
        Ok(map_page(rows, |row| {
            let id = row.execution_id.clone();
            skip_unreadable("execution", &id, WorkflowExecution::try_from(row))
        }))
    }

    /// One page of the stale workflow executions (not updated recently), longest silent first,
    /// ordered by (last seen in whole seconds, tenant, namespace, execution id). Keyset: the
    /// row value of those four columns compared with the token's key
    /// `[tenant, namespace, last seen, execution id]`.
    ///
    /// Recovery after a node dies must find the executions of every tenant it owned,
    /// so this is the one storage scan that is not tenant-scoped: it requires the
    /// [`RecoveryScope`] proof. `only_scope` is `Some((tenant_id, namespace))` to read just
    /// that scope, so a recovery service that serves one tenant never loads the others' rows;
    /// a token of another scope is then rejected. Each execution is returned with a context for
    /// its own tenant and namespace, which the follow-up calls (`claim_stale_execution`, ...)
    /// must use.
    async fn list_stale_executions(
        &self,
        _scope: &RecoveryScope,
        only_scope: Option<(&str, &str)>,
        stale_threshold_seconds: u64,
        statuses: Vec<ExecutionStatus>,
        page: CursorPageRequest,
    ) -> Result<Page<(RequestContext, WorkflowExecution)>, WorkflowError> {
        let only_scope = require_filter_scope(only_scope)?;
        let (limit, after) = page.resolve()?;
        let after = after
            .map(|key| {
                let fields = decode_key(&key, 4)?;
                require_token_part("id", &fields[3])?;
                if let Some((tenant, namespace)) = only_scope {
                    // tenant-source: the scope the scan was asked for, compared with the token's.
                    let scope = RequestContext::new_without_auth(tenant.into(), namespace.into());
                    require_token_scope(&scope, &fields[0], &fields[1])?;
                }
                Ok::<_, WorkflowError>(fields)
            })
            .transpose()?;
        let rows = self
            .list_stale_execution_rows(
                only_scope,
                stale_threshold_seconds,
                statuses,
                limit,
                after.as_deref(),
            )
            .await?;
        Ok(map_page(rows, |row| {
            let id = row.execution_id.clone();
            // Follow-up calls need a complete scope; a row without one cannot be recovered
            // tenant-source: the stored row's own tenant and namespace (`require_scope` below).
            let scope =
                RequestContext::new_without_auth(row.tenant_id.clone(), row.namespace.clone());
            let converted = require_scope(&scope)
                .and_then(|_| WorkflowExecution::try_from(row))
                .map(|execution| (scope.clone(), execution));
            skip_unreadable("execution", &id, converted)
        }))
    }

    /// Atomically take over an execution whose owner stopped heartbeating, or fail it as
    /// exhausted (see [`WorkflowStorage::claim_stale_execution`]).
    ///
    /// One UPDATE whose WHERE holds every condition (in flight, stale, not backed off, the
    /// attempt count the caller read), so of several recovering nodes exactly one wins and a
    /// live owner is never displaced. `ctx` is the scope the stale scan returned for the
    /// execution.
    async fn claim_stale_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        new_node_id: &str,
        stale_threshold_seconds: u64,
        decision: ClaimDecision<'_>,
    ) -> Result<u32, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        require_node_id(new_node_id)?;
        require_claim_decision(&decision)?;
        let (set, set_binds, expected_attempts) = match decision {
            ClaimDecision::Resume {
                expected_attempts,
                retry_delay_secs,
            } => (
                format!(
                    "node_id = ?, last_heartbeat = CURRENT_TIMESTAMP,
                     resume_attempts = resume_attempts + 1, not_before = {}",
                    self.not_before_after_sql()
                ),
                vec![
                    Bind::Text(new_node_id),
                    Bind::Int(i64::try_from(retry_delay_secs).unwrap_or(i64::MAX)),
                ],
                expected_attempts,
            ),
            // Decision: the exhaustion also clears the owner, so the node that last ran the
            // execution fails its next heartbeat (`node_id = ?` never matches NULL) and stops;
            // the reason already says why. Rejected: keeping `node_id` as "who ran it" (the
            // zombie's heartbeat would still match and keep a failed run alive).
            ClaimDecision::Exhausted {
                expected_attempts,
                reason,
            } => (
                "status = 'FAILED', error = ?, completed_at = CURRENT_TIMESTAMP, node_id = NULL"
                    .to_string(),
                vec![Bind::Text(reason)],
                expected_attempts,
            ),
        };
        let sql = format!(
            "UPDATE workflow_executions
             SET {set}, version = version + 1, updated_at = CURRENT_TIMESTAMP
             WHERE execution_id = ? AND tenant_id = ? AND namespace = ?
               AND status IN ('RUNNING', 'PENDING')
               AND {} AND {} AND resume_attempts = ?",
            self.stale_predicate(),
            self.not_backed_off_sql()
        );
        let mut binds = set_binds;
        binds.extend([
            Bind::Text(execution_id),
            Bind::Text(tenant_id),
            Bind::Text(namespace),
            Self::threshold_bind(stale_threshold_seconds),
            Bind::Int(i64::from(expected_attempts)),
        ]);
        if self.execute(&sql, &binds).await? == 0 {
            // Distinguishes a missing/foreign execution (NotFound) from a lost race
            self.require_execution(execution_id, tenant_id, namespace)
                .await?;
            return Err(WorkflowError::ConcurrentUpdate(format!(
                "Execution {} is no longer stale, is backed off or was claimed first",
                execution_id
            )));
        }
        Ok(match decision {
            ClaimDecision::Resume { .. } => expected_attempts.saturating_add(1),
            ClaimDecision::Exhausted { .. } => expected_attempts,
        })
    }

    /// Releases the RUNNING executions `node_id` owns in the caller's scope (see
    /// [`WorkflowStorage::release_ownership`]).
    ///
    /// One UPDATE clears the owner and resets the heartbeat to the epoch. The heartbeat is not
    /// set to NULL: the staleness check falls back to `updated_at` without a heartbeat, which
    /// this very statement refreshes, so the execution would not count as stale until the
    /// threshold passed. The version is incremented like every other write to the row. The
    /// attempt counter is reset and the backoff cleared: a graceful stop is not a failure.
    async fn release_ownership(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        require_node_id(node_id)?;
        let sql = format!(
            "UPDATE workflow_executions
             SET node_id = NULL,
                 version = version + 1,
                 last_heartbeat = {},
                 resume_attempts = 0,
                 not_before = NULL,
                 updated_at = CURRENT_TIMESTAMP
             WHERE tenant_id = ? AND namespace = ? AND status = 'RUNNING' AND node_id = ?",
            self.epoch_sql()
        );
        self.execute(
            &sql,
            &[
                Bind::Text(tenant_id),
                Bind::Text(namespace),
                Bind::Text(node_id),
            ],
        )
        .await
    }
}
