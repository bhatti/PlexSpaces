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

//! Dialect SQL fragments and the multi-statement operations behind the trait methods.

use super::*;

impl SqlWorkflowStorage {
    /// SQL for the Unix epoch as a heartbeat value: the integer `0` on SQLite (whose
    /// heartbeat comparison accepts epoch integers, see [`Self::last_seen_sql`]) and
    /// `to_timestamp(0)` for PostgreSQL's `TIMESTAMPTZ`.
    pub(super) fn epoch_sql(&self) -> &'static str {
        match self.db_type {
            DatabaseType::SQLite => "0",
            DatabaseType::PostgreSQL => "to_timestamp(0)",
        }
    }

    /// Moves the last heartbeat and the `not_before` of an execution `secs` seconds into the
    /// past (SQLite only): the stale predicate and the backoff read the DATABASE's clock, which
    /// no test clock reaches, so tests age the stored values instead of waiting.
    #[cfg(test)]
    pub(crate) async fn age_row(&self, execution_id: &str, secs: i64) {
        let SqlPool::Sqlite(pool) = &self.pool else {
            panic!("tests use SQLite");
        };
        let sql = format!(
            "UPDATE workflow_executions
             SET last_heartbeat = {} - ?, not_before = not_before - ?
             WHERE execution_id = ?",
            self.last_seen_sql()
        );
        sqlx::query(sqlx::AssertSqlSafe(&*sql))
            .bind(secs)
            .bind(secs)
            .bind(execution_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Get workflow execution as internal row with tenant isolation
    pub(crate) async fn get_execution_row_with_tenant(
        &self,
        execution_id: &str,
        tenant_id: &str,
        namespace: &str,
    ) -> Result<WorkflowExecutionRow, WorkflowError> {
        let row = self
            .fetch_optional(
                &format!(
                    "SELECT {EXECUTION_COLUMNS} FROM workflow_executions
                     WHERE execution_id = ? AND tenant_id = ? AND namespace = ?"
                ),
                &[
                    Bind::Text(execution_id),
                    Bind::Text(tenant_id),
                    Bind::Text(namespace),
                ],
                parse_execution_row,
                parse_execution_row,
            )
            .await?
            .ok_or_else(|| {
                WorkflowError::NotFound(format!("Execution {} not found", execution_id))
            })?;
        let mut rows = [row];
        self.attach_labels(&mut rows).await?;
        let [row] = rows;
        Ok(row)
    }

    /// Writes `status` and the timestamps it implies; returns the rows changed (0 for a
    /// missing or foreign execution, a version mismatch, or an execution that is already in a
    /// final status: the write is a compare-and-set, see [`super::is_final`]).
    pub(super) async fn write_status(
        &self,
        execution_id: &str,
        tenant_id: &str,
        namespace: &str,
        status: ExecutionStatus,
        expected_version: Option<u64>,
    ) -> Result<u64, WorkflowError> {
        let status = status.as_sql_str();
        let mut sql = format!(
            "UPDATE workflow_executions
             SET status = ?,
                 version = version + 1,
                 updated_at = CURRENT_TIMESTAMP,
                 last_heartbeat = CASE WHEN ? = 'RUNNING' THEN CURRENT_TIMESTAMP ELSE last_heartbeat END,
                 started_at = CASE WHEN started_at IS NULL AND ? = 'RUNNING' THEN CURRENT_TIMESTAMP ELSE started_at END,
                 completed_at = CASE WHEN ? IN ({FINAL}) THEN CURRENT_TIMESTAMP ELSE completed_at END
             WHERE execution_id = ? AND tenant_id = ? AND namespace = ?
               AND {NOT_FINAL}",
            FINAL = final_statuses_sql(),
            NOT_FINAL = not_final_sql(),
        );
        let mut binds = vec![
            Bind::Text(status),
            Bind::Text(status),
            Bind::Text(status),
            Bind::Text(status),
            Bind::Text(execution_id),
            Bind::Text(tenant_id),
            Bind::Text(namespace),
        ];
        if let Some(version) = expected_version {
            sql.push_str(" AND version = ?");
            binds.push(Bind::Int(version as i64));
        }
        self.execute(&sql, &binds).await
    }

    /// The error for an update of an execution that changed no row: NotFound if the execution
    /// is missing or foreign, otherwise ConcurrentUpdate (the version did not match, or the
    /// execution is already final and a final execution is never written again).
    pub(super) async fn explain_lost_update(
        &self,
        execution_id: &str,
        tenant_id: &str,
        namespace: &str,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        self.require_execution(execution_id, tenant_id, namespace)
            .await?;
        Err(WorkflowError::ConcurrentUpdate(match expected_version {
            Some(_) => format!(
                "Execution {} version mismatch or already finished (concurrent update detected)",
                execution_id
            ),
            None => format!(
                "Execution {} is already finished; a finished execution is not written again",
                execution_id
            ),
        }))
    }

    /// Get step execution as internal row, joined to its owning execution for tenant isolation
    pub(crate) async fn get_step_execution_row(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
    ) -> Result<StepExecutionRow, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        self.fetch_optional(
            &format!(
                "SELECT {STEP_COLUMNS_QUALIFIED}
                 FROM step_executions s
                 JOIN workflow_executions e ON e.execution_id = s.execution_id
                 WHERE s.step_execution_id = ? AND e.tenant_id = ? AND e.namespace = ?"
            ),
            &[
                Bind::Text(step_exec_id),
                Bind::Text(tenant_id),
                Bind::Text(namespace),
            ],
            parse_step_row,
            parse_step_row,
        )
        .await?
        .ok_or_else(|| {
            WorkflowError::NotFound(format!("Step execution {} not found", step_exec_id))
        })
    }

    /// One page of step executions as internal rows, after the token fields `after`
    /// (`[step execution id]`); a row that does not parse fails the read (see
    /// [`strict_step`]). `scope` is the tenant and namespace the execution was resolved in,
    /// which the token keys carry.
    pub(crate) async fn get_step_execution_history_rows(
        &self,
        execution_id: &str,
        (tenant_id, namespace): (&str, &str),
        limit: usize,
        after: Option<Vec<String>>,
    ) -> Result<Page<StepExecutionRow>, WorkflowError> {
        let step_id = self.byte_order("step_execution_id");
        let mut sql = format!("SELECT {STEP_COLUMNS} FROM step_executions WHERE execution_id = ?");
        let mut binds = vec![Bind::Text(execution_id)];
        if let Some(after) = &after {
            sql.push_str(&format!(" AND {step_id} > ?"));
            binds.push(Bind::Text(&after[0]));
        }
        sql.push_str(&format!(" ORDER BY {step_id} ASC LIMIT ?"));
        binds.push(Bind::Int(overfetch_bind(limit)));

        let fetched = self
            .fetch_rows(
                &sql,
                &binds,
                |row| step_keyed(row, tenant_id, namespace),
                |row| step_keyed(row, tenant_id, namespace),
            )
            .await?;
        let page = Keyed::page(fetched, limit);
        let items = page
            .items
            .into_iter()
            .map(strict_step)
            .collect::<Result<_, _>>()?;
        Ok(Page {
            items,
            next: page.next,
        })
    }

    /// Removes and returns the oldest signal of `signal_name` as `(signal_id, payload)`.
    ///
    /// One DELETE ... RETURNING picks and removes the row, so concurrent consumers never
    /// receive the same signal. Signals are ordered by arrival: `received_at`, then, because
    /// SQLite stores it with one-second resolution, the insertion order (`rowid`) breaks
    /// ties; the ULID `signal_id` is not monotonic within a millisecond, so it only breaks
    /// the ties of PostgreSQL's microsecond timestamps. PostgreSQL skips rows another consumer
    /// has locked, so a consumer takes the next signal instead of waiting.
    ///
    /// Signal rows carry no tenant column, so the statement itself requires the execution to
    /// belong to `tenant_id`/`namespace`; a foreign execution yields no signal even if a
    /// caller skipped the ownership check.
    pub(super) async fn take_oldest_signal(
        &self,
        execution_id: &str,
        tenant_id: &str,
        namespace: &str,
        signal_name: &str,
    ) -> Result<Option<(String, String)>, WorkflowError> {
        let skip_locked = match self.db_type {
            DatabaseType::SQLite => "",
            DatabaseType::PostgreSQL => " FOR UPDATE SKIP LOCKED",
        };
        let sql = format!(
            "DELETE FROM signals WHERE signal_id = (
                 SELECT signal_id FROM signals
                 WHERE execution_id = ? AND signal_name = ?
                   AND execution_id IN (
                       SELECT execution_id FROM workflow_executions
                       WHERE execution_id = ? AND tenant_id = ? AND namespace = ?)
                 ORDER BY received_at ASC, {} ASC
                 LIMIT 1{skip_locked})
             RETURNING signal_id, payload",
            self.tie_break("signal_id")
        );
        let binds = [
            Bind::Text(execution_id),
            Bind::Text(signal_name),
            Bind::Text(execution_id),
            Bind::Text(tenant_id),
            Bind::Text(namespace),
        ];
        let sql = self.dialect(&sql);
        let check_error = |e: sqlx::Error| storage_error_in("Failed to check signal", e);
        match &self.pool {
            SqlPool::Sqlite(pool) => {
                let row = bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), &binds)
                    .fetch_optional(pool)
                    .await
                    .map_err(check_error)?;
                row.map(|row| Ok((column(&row, 0)?, column(&row, 1)?)))
                    .transpose()
            }
            SqlPool::Postgres(pool) => {
                let row = bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), &binds)
                    .fetch_optional(pool)
                    .await
                    .map_err(check_error)?;
                row.map(|row| Ok((column(&row, 0)?, column(&row, 1)?)))
                    .transpose()
            }
        }
    }

    /// One page of the execution rows of a scope by status, after the token fields `after`
    /// (`[created_at as text, execution id]`).
    pub(crate) async fn list_execution_rows_by_status(
        &self,
        statuses: Vec<ExecutionStatus>,
        (node_id, definition_id): (Option<&str>, Option<&str>),
        (tenant_id, namespace): (&str, &str),
        limit: usize,
        after: Option<&[String]>,
    ) -> Result<Page<WorkflowExecutionRow>, WorkflowError> {
        if statuses.is_empty() {
            return Ok(Page {
                items: Vec::new(),
                next: None,
            });
        }
        let placeholders = vec!["?"; statuses.len()].join(",");
        let position = self.time_text_sql("created_at");
        let mut sql = format!(
            "SELECT {EXECUTION_COLUMNS}, {position} FROM workflow_executions
             WHERE tenant_id = ? AND namespace = ? AND status IN ({placeholders})"
        );
        let mut binds = vec![Bind::Text(tenant_id), Bind::Text(namespace)];
        binds.extend(
            statuses
                .iter()
                .map(|status| Bind::Text(status.as_sql_str())),
        );
        if let Some(node_id) = node_id {
            // Decision: a node-filtered listing holds the executions
            // the node CURRENTLY OWNS in a non-final status, identically to DynamoDB, whose node
            // index drops an execution when it reaches a final status (so the index does not
            // grow with the node's whole history). SQL could list the history, but two backends
            // answering one question differently would break the conformance contract.
            // Rejected: also clearing `node_id` of a finished row (it records who ran it).
            sql.push_str(&format!(" AND node_id = ? AND {}", not_final_sql()));
            binds.push(Bind::Text(node_id));
        }
        if let Some(definition_id) = definition_id {
            sql.push_str(" AND definition_id = ?");
            binds.push(Bind::Text(definition_id));
        }
        let id = self.byte_order("execution_id");
        if let Some(after) = after {
            let time = self.time_position_sql();
            sql.push_str(&format!(" AND (created_at, {id}) > ({time}, ?)"));
            binds.push(Bind::Text(&after[0]));
            binds.push(Bind::Text(&after[1]));
        }
        // Oldest first; executions created in the same second are told apart by their id,
        // which is increasing within one storage instance (see `MonotonicIds`). DynamoDB
        // orders by the same two keys within a status.
        sql.push_str(&format!(" ORDER BY created_at ASC, {id} ASC LIMIT ?"));
        binds.push(Bind::Int(overfetch_bind(limit)));
        self.fetch_execution_page(&sql, &binds, limit).await
    }

    /// One page of the stale executions, longest silent first, as rows that parse: those of
    /// every tenant, or of the `(tenant_id, namespace)` scope in `only_scope`, after the token
    /// fields `after` (`[tenant, namespace, last seen, execution id]`).
    pub(crate) async fn list_stale_execution_rows(
        &self,
        only_scope: Option<(&str, &str)>,
        stale_threshold_seconds: u64,
        statuses: Vec<ExecutionStatus>,
        limit: usize,
        after: Option<&[String]>,
    ) -> Result<Page<WorkflowExecutionRow>, WorkflowError> {
        // The stale scan is for recovery: only an execution in flight can be taken over, so
        // only PENDING and RUNNING are ever returned, whatever statuses were asked for
        // (DynamoDB's recovery index holds nothing else). A status listed twice counts once.
        let mut statuses: Vec<ExecutionStatus> =
            statuses.into_iter().filter(is_in_flight).collect();
        statuses.sort_by_key(|status| status.as_sql_str());
        statuses.dedup();
        if statuses.is_empty() {
            return Ok(Page {
                items: Vec::new(),
                next: None,
            });
        }
        let placeholders = vec!["?"; statuses.len()].join(",");
        let scope_predicate = if only_scope.is_some() {
            "tenant_id = ? AND namespace = ? AND "
        } else {
            ""
        };
        let last_seen = self.last_seen_key_sql();
        let order = [
            last_seen.clone(),
            self.byte_order("tenant_id"),
            self.byte_order("namespace"),
            self.byte_order("execution_id"),
        ]
        .join(", ");
        let mut sql = format!(
            "SELECT {EXECUTION_COLUMNS}, CAST({last_seen} AS TEXT) FROM workflow_executions
             WHERE {scope_predicate}status IN ({placeholders}) AND {} AND {}",
            self.stale_predicate(),
            self.not_backed_off_sql()
        );
        let mut binds: Vec<Bind> = Vec::new();
        if let Some((tenant_id, namespace)) = only_scope {
            binds.push(Bind::Text(tenant_id));
            binds.push(Bind::Text(namespace));
        }
        binds.extend(
            statuses
                .iter()
                .map(|status| Bind::Text(status.as_sql_str())),
        );
        binds.push(Self::threshold_bind(stale_threshold_seconds));
        let last_seen_after: Option<i64> = after
            .map(|fields| fields[2].parse())
            .transpose()
            .map_err(|_| malformed_token())?;
        if let (Some(after), Some(last_seen_after)) = (after, last_seen_after) {
            sql.push_str(&format!(" AND ({order}) > (CAST(? AS BIGINT), ?, ?, ?)"));
            binds.extend([
                Bind::Int(last_seen_after),
                Bind::Text(&after[0]),
                Bind::Text(&after[1]),
                Bind::Text(&after[3]),
            ]);
        }
        // Longest silent first; tenant, namespace and execution id settle ties, like DynamoDB
        sql.push_str(&format!(" ORDER BY {order} LIMIT ?"));
        binds.push(Bind::Int(overfetch_bind(limit)));
        self.fetch_execution_page(&sql, &binds, limit).await
    }

    /// SQL for when an execution was last seen alive, in WHOLE epoch seconds, as the integer
    /// that orders the stale scan and that its token carries. SQLite's expression is already
    /// whole seconds; PostgreSQL's epoch has microseconds, which a decimal token and a
    /// comparison would have to round-trip exactly, so the order uses their floor. The
    /// staleness test itself ([`Self::stale_predicate`]) keeps the exact value.
    pub(super) fn last_seen_key_sql(&self) -> String {
        match self.db_type {
            DatabaseType::SQLite => self.last_seen_sql().to_string(),
            DatabaseType::PostgreSQL => format!("CAST(FLOOR({}) AS BIGINT)", self.last_seen_sql()),
        }
    }

    /// SQL for when an execution was last seen alive, as epoch seconds: the heartbeat, or
    /// without one the last update.
    ///
    /// SQLite columns hold either epoch integers (column defaults) or `CURRENT_TIMESTAMP`
    /// text (every write), so each is converted by its stored type.
    pub(super) fn last_seen_sql(&self) -> &'static str {
        match self.db_type {
            DatabaseType::SQLite => {
                "(CASE typeof(COALESCE(last_heartbeat, updated_at))
                      WHEN 'integer' THEN COALESCE(last_heartbeat, updated_at)
                      ELSE CAST(strftime('%s', COALESCE(last_heartbeat, updated_at)) AS INTEGER)
                  END)"
            }
            DatabaseType::PostgreSQL => "EXTRACT(EPOCH FROM COALESCE(last_heartbeat, updated_at))",
        }
    }

    /// SQL condition, with one `?` for the threshold in seconds, that holds when an
    /// execution was last seen alive longer ago than the threshold.
    pub(super) fn stale_predicate(&self) -> String {
        match self.db_type {
            DatabaseType::SQLite => format!(
                "(CAST(strftime('%s', 'now') AS INTEGER) - {}) > ?",
                self.last_seen_sql()
            ),
            DatabaseType::PostgreSQL => {
                format!("(EXTRACT(EPOCH FROM NOW()) - {}) > ?", self.last_seen_sql())
            }
        }
    }

    /// SQL for the database's current time, in the type of the `not_before` column. The same
    /// clock as [`Self::stale_predicate`], so a row is never both stale and backed off by two
    /// clocks.
    pub(super) fn now_sql(&self) -> &'static str {
        match self.db_type {
            DatabaseType::SQLite => "CAST(strftime('%s', 'now') AS INTEGER)",
            DatabaseType::PostgreSQL => "NOW()",
        }
    }

    /// SQL condition that holds when an execution is not backed off: `not_before` unset or
    /// reached. Part of the stale scan and of the claim, so both agree on the same row.
    pub(super) fn not_backed_off_sql(&self) -> String {
        format!("(not_before IS NULL OR not_before <= {})", self.now_sql())
    }

    /// SQL for the `not_before` a claim sets: now plus one bound number of seconds.
    pub(super) fn not_before_after_sql(&self) -> &'static str {
        match self.db_type {
            DatabaseType::SQLite => "(CAST(strftime('%s', 'now') AS INTEGER) + ?)",
            DatabaseType::PostgreSQL => "(NOW() + CAST(? AS BIGINT) * INTERVAL '1 second')",
        }
    }

    /// The threshold as a bind; one beyond what the database can hold means "never stale".
    pub(super) fn threshold_bind(stale_threshold_seconds: u64) -> Bind<'static> {
        Bind::Int(i64::try_from(stale_threshold_seconds).unwrap_or(i64::MAX))
    }
}
