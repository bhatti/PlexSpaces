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

//! Workflow storage layer
//!
//! ## Purpose
//! Manages workflow definitions, executions, step history and signals in a SQL database.
//! Execution state lives in these tables; the executor records every step here.
//! [`SqlWorkflowStorage`] is one of the two implementations of [`WorkflowStorage`], the storage
//! contract (the other is the DynamoDB one); the public operations are that trait's methods,
//! and the inherent methods are constructors and private helpers.
//!
//! ## Design
//! - SQLite for testing/embedded use; PostgreSQL for production.
//! - Schema: file/Postgres use unified `db/migrations` at init; `:memory:` uses inline schema in this module.
//!   Pre-release: the schema is edited in place, so databases created by an earlier build must
//!   be recreated (sqlx also rejects the changed migration checksums).
//! - Database-agnostic SQL where possible; sqlx for type-safe queries.
//! - Rows are read by one parser per row kind ([`parse_execution_row`], [`parse_step_row`]);
//!   lists skip a row that does not parse, single reads report it.

use prost::Message as ProstMessage;
use serde_json::Value;
use sqlx::{
    postgres::{PgPool, PgRow},
    sqlite::{SqlitePool, SqliteRow},
    ColumnIndex, Decode, Row, Type,
};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use super::definition_codec::validate_definition;
use super::paging::{
    decode_key, encode_key, malformed_token, map_page, require_token_scope, scoped_fields,
    CursorPageRequest,
};
use super::{
    is_in_flight, require_claim_decision, require_definition_part, require_filter_scope,
    require_node_id, require_scope, require_token_part, skip_unreadable, unreadable_row,
    ClaimDecision, MonotonicIds, RecoveryScope, WorkflowStorage, FINAL_STATUS_STRINGS,
};
use crate::types::*;
use super::transient::{storage_error, storage_error_in};
use async_trait::async_trait;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::paging::{overfetch_limit, Page};

/// Columns every execution query selects, in the order [`parse_execution_row`] reads them.
/// The version is cast because PostgreSQL stores it as a 32-bit integer.
const EXECUTION_COLUMNS: &str = "execution_id, definition_id, definition_version, status, \
    current_step_id, input_json, output_json, error, node_id, CAST(version AS BIGINT), \
    last_heartbeat, tenant_id, namespace, CAST(resume_attempts AS BIGINT), not_before";

/// Columns every step query selects, in the order [`parse_step_row`] reads them.
const STEP_COLUMNS: &str = "step_execution_id, execution_id, step_id, status, input_json, \
    output_json, error, CAST(attempt AS BIGINT)";

/// Same as [`STEP_COLUMNS`], qualified with the alias `s` for queries that join the execution.
const STEP_COLUMNS_QUALIFIED: &str = "s.step_execution_id, s.execution_id, s.step_id, s.status, \
    s.input_json, s.output_json, s.error, CAST(s.attempt AS BIGINT)";

/// Executions whose labels are read by one query; keeps the `IN (...)` list far below the
/// bind-parameter limit of SQLite (32766) and PostgreSQL (65535).
const LABEL_LOOKUP_CHUNK: usize = 500;

/// The `LIMIT` of a page of `limit` rows: one more, to learn whether another page exists (see
/// [`Page::from_overfetch`]).
fn overfetch_bind(limit: usize) -> i64 {
    i64::try_from(overfetch_limit(limit)).unwrap_or(i64::MAX)
}

/// Whether `position` is a timestamp text that PostgreSQL accepts in `CAST(? AS TIMESTAMP)`:
/// the format the tokens carry, with a year PostgreSQL has (there is no year 0) and that a
/// four-digit text round trip keeps (1 to 9999). Parsing alone is not enough: chrono reads
/// years up to 262143 and year 0, which PostgreSQL rejects, and a rejected cast would surface
/// as a `Storage` (INTERNAL) error for a forged token instead of INVALID_ARGUMENT.
fn position_is_a_postgres_timestamp(position: &str) -> bool {
    use chrono::Datelike;
    chrono::NaiveDateTime::parse_from_str(position, "%Y-%m-%d %H:%M:%S%.f")
        .is_ok_and(|time| (1..=9999).contains(&time.year()))
}

/// A value bound to a statement built by [`SqlWorkflowStorage::dialect`].
#[derive(Clone, Copy)]
enum Bind<'a> {
    Text(&'a str),
    NullableText(Option<&'a str>),
    Int(i64),
    Bytes(&'a [u8]),
}

/// Binds `binds` in order to `query`, for either backend.
fn bind_values<'q, DB>(
    mut query: sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>,
    binds: &[Bind<'q>],
) -> sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>
where
    DB: sqlx::Database,
    &'q str: sqlx::Encode<'q, DB> + Type<DB>,
    Option<&'q str>: sqlx::Encode<'q, DB> + Type<DB>,
    i64: sqlx::Encode<'q, DB> + Type<DB>,
    &'q [u8]: sqlx::Encode<'q, DB> + Type<DB>,
{
    for bind in binds {
        query = match *bind {
            Bind::Text(text) => query.bind(text),
            Bind::NullableText(text) => query.bind(text),
            Bind::Int(int) => query.bind(int),
            Bind::Bytes(bytes) => query.bind(bytes),
        };
    }
    query
}

/// `connection` without the user info (`user:password@`) of a URL, for logs and errors.
fn redact_credentials(connection: &str) -> String {
    let Some((scheme, rest)) = connection.split_once("://") else {
        return connection.to_string();
    };
    let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
    match authority.rfind('@') {
        Some(at) => format!("{scheme}://***@{}", &rest[at + 1..]),
        None => connection.to_string(),
    }
}

/// Database type for workflow storage
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseType {
    /// PostgreSQL database
    PostgreSQL,
    /// SQLite database
    SQLite,
}

/// SQL connection pool (PostgreSQL or SQLite)
#[derive(Clone)]
enum SqlPool {
    /// PostgreSQL connection pool
    Postgres(PgPool),
    /// SQLite connection pool
    Sqlite(SqlitePool),
}

/// Workflow storage for definitions, executions, step history and signals
///
/// ## Purpose
/// Provides SQL persistence for workflow definitions and executions; the executor records
/// every status change, step attempt and signal here as it runs.
///
/// ## Database Support
/// - **SQLite**: For testing and embedded use cases
/// - **PostgreSQL**: For production multi-node deployments
#[derive(Clone)]
pub struct SqlWorkflowStorage {
    pool: SqlPool,
    db_type: DatabaseType,
    /// Execution and step ids; strictly increasing within this instance, so that rows ordered
    /// by id after a one-second timestamp tie come back in creation order (see
    /// [`MonotonicIds`]).
    ids: Arc<MonotonicIds>,
    /// Rung by `send_signal` for the steps waiting on a signal (see `signal_bell`).
    signal_bell: Arc<tokio::sync::Notify>,
}

/// The final statuses as a SQL list: `'COMPLETED', 'FAILED', ...`.
fn final_statuses_sql() -> String {
    FINAL_STATUS_STRINGS
        .iter()
        .map(|status| format!("'{status}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The predicate that keeps a write off a final execution (see [`super::is_final`]).
fn not_final_sql() -> String {
    format!("status NOT IN ({})", final_statuses_sql())
}

/// The workflow tables and indexes of a `:memory:` SQLite database, in creation order.
/// File-based databases get the same schema from the unified `db/migrations`.
const MEMORY_SCHEMA: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS workflow_definitions (
        id TEXT NOT NULL, version TEXT NOT NULL, name TEXT NOT NULL,
        tenant_id TEXT NOT NULL DEFAULT '', namespace TEXT NOT NULL DEFAULT '',
        definition_proto BLOB NOT NULL,
        created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
        updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
        PRIMARY KEY (tenant_id, namespace, id, version))"#,
    "CREATE INDEX IF NOT EXISTS idx_workflow_definitions_name ON workflow_definitions(name)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_definitions_created ON workflow_definitions(created_at DESC)",
    r#"CREATE TABLE IF NOT EXISTS workflow_executions (
        execution_id TEXT PRIMARY KEY, definition_id TEXT NOT NULL, definition_version TEXT NOT NULL,
        tenant_id TEXT NOT NULL DEFAULT '', namespace TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL,
        current_step_id TEXT, input_json TEXT, output_json TEXT, error TEXT, node_id TEXT,
        version INTEGER NOT NULL DEFAULT 1,
        last_heartbeat INTEGER,
        resume_attempts INTEGER NOT NULL DEFAULT 0, not_before INTEGER,
        metadata_json TEXT,
        created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
        started_at INTEGER, completed_at INTEGER,
        updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
        FOREIGN KEY (tenant_id, namespace, definition_id, definition_version)
            REFERENCES workflow_definitions(tenant_id, namespace, id, version))"#,
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_status ON workflow_executions(status)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_definition ON workflow_executions(definition_id)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_node ON workflow_executions(node_id)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_created ON workflow_executions(created_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_heartbeat ON workflow_executions(status, last_heartbeat) WHERE status IN ('RUNNING', 'PENDING')",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_version ON workflow_executions(execution_id, version)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_tenant ON workflow_executions(tenant_id, namespace)",
    // Keyset paging indexes (same as db/migrations/sqlite, where the choice of each is explained;
    // `scope_created` serves the default listing of every status)
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_created ON workflow_executions(tenant_id, namespace, created_at, execution_id)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_status_created ON workflow_executions(tenant_id, namespace, status, created_at, execution_id)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_node_created ON workflow_executions(tenant_id, namespace, node_id, created_at, execution_id)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_definition_created ON workflow_executions(tenant_id, namespace, definition_id, created_at, execution_id)",
    r#"CREATE TABLE IF NOT EXISTS workflow_execution_labels (
        execution_id TEXT NOT NULL, label_key TEXT NOT NULL, label_value TEXT NOT NULL,
        PRIMARY KEY (execution_id, label_key),
        FOREIGN KEY (execution_id) REFERENCES workflow_executions(execution_id))"#,
    "CREATE INDEX IF NOT EXISTS idx_workflow_execution_labels_key_value ON workflow_execution_labels(label_key, label_value)",
    r#"CREATE TABLE IF NOT EXISTS step_executions (
        step_execution_id TEXT PRIMARY KEY, execution_id TEXT NOT NULL, step_id TEXT NOT NULL,
        status TEXT NOT NULL, input_json TEXT, output_json TEXT, error TEXT,
        attempt INTEGER NOT NULL DEFAULT 1, metadata_json TEXT,
        started_at INTEGER, completed_at INTEGER,
        FOREIGN KEY (execution_id) REFERENCES workflow_executions(execution_id))"#,
    "CREATE INDEX IF NOT EXISTS idx_step_executions_execution ON step_executions(execution_id)",
    "CREATE INDEX IF NOT EXISTS idx_step_executions_status ON step_executions(status)",
    "CREATE INDEX IF NOT EXISTS idx_step_executions_started ON step_executions(started_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_step_executions_execution_order ON step_executions(execution_id, step_execution_id)",
    r#"CREATE TABLE IF NOT EXISTS signals (
        signal_id TEXT PRIMARY KEY NOT NULL, execution_id TEXT NOT NULL,
        signal_name TEXT NOT NULL, payload TEXT NOT NULL,
        received_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
        FOREIGN KEY (execution_id) REFERENCES workflow_executions(execution_id))"#,
    "CREATE INDEX IF NOT EXISTS idx_signals_execution_name ON signals(execution_id, signal_name, received_at)",
    "CREATE INDEX IF NOT EXISTS idx_signals_execution ON signals(execution_id)",
];

/// Creates the workflow tables of a `:memory:` SQLite database.
async fn run_workflow_memory_schema_sqlite(pool: &SqlitePool) -> Result<(), WorkflowError> {
    for statement in MEMORY_SCHEMA {
        sqlx::query(*statement)
            .execute(pool)
            .await
            .map_err(storage_error)?;
    }
    Ok(())
}

impl SqlWorkflowStorage {
    /// Create in-memory storage for testing
    ///
    /// ## TDD Note
    /// Minimal implementation to pass tests
    pub async fn new_in_memory() -> Result<Self, WorkflowError> {
        Self::new_sqlite("sqlite::memory:").await
    }

    /// Create SQLite storage (file-based or in-memory)
    ///
    /// ## Arguments
    /// * `connection_string` - SQLite connection string (e.g., "sqlite://workflow.db" or "sqlite::memory:")
    ///
    /// ## Returns
    /// SqlWorkflowStorage instance connected to SQLite database
    pub async fn new_sqlite(connection_string: &str) -> Result<Self, WorkflowError> {
        let conn_str = Self::sqlite_connection_string(connection_string)?;
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(connection = %redact_credentials(&conn_str), "Connecting to SQLite");
        }
        Self::create_database_file(&conn_str)?;
        let connect_error = |e: &dyn std::fmt::Display| {
            WorkflowError::Storage(format!(
                "Failed to connect to SQLite (conn_str: {}): {}",
                redact_credentials(&conn_str),
                e
            ))
        };
        let options = sqlx::sqlite::SqliteConnectOptions::from_str(&conn_str)
            .map_err(|e| connect_error(&e))?;
        let pool = plexspaces_db::connect_sqlite_pool(options, 1)
            .await
            .map_err(|e| connect_error(&e))?;

        // For :memory: create schema inline; file-based uses unified db/migrations at init.
        if conn_str.starts_with("sqlite::memory:") {
            run_workflow_memory_schema_sqlite(&pool).await?;
        }

        let storage = Self {
            pool: SqlPool::Sqlite(pool),
            db_type: DatabaseType::SQLite,
            ids: Arc::new(MonotonicIds::new()),
            signal_bell: Arc::new(tokio::sync::Notify::new()),
        };

        Ok(storage)
    }

    /// The sqlx connection string for `connection_string`: a `sqlite:` string as given,
    /// `:memory:` as the in-memory database, any other value as the absolute path of a file
    /// whose parent directory is created.
    fn sqlite_connection_string(connection_string: &str) -> Result<String, WorkflowError> {
        if connection_string.starts_with("sqlite:") {
            return Ok(connection_string.to_string());
        }
        if connection_string == ":memory:" {
            return Ok("sqlite::memory:".to_string());
        }
        let path = std::path::Path::new(connection_string);
        if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                WorkflowError::Storage(format!("Failed to create directory: {}", e))
            })?;
        }
        // sqlx resolves a relative path against its own working directory, so the path is
        // made absolute here
        let absolute = if path.is_absolute() {
            connection_string.to_string()
        } else {
            std::env::current_dir()
                .ok()
                .map(|cwd| cwd.join(connection_string))
                .map(|full_path| full_path.canonicalize().unwrap_or(full_path))
                .map(|full_path| full_path.to_string_lossy().to_string())
                .unwrap_or_else(|| connection_string.to_string())
        };
        Ok(format!("sqlite:{}", absolute))
    }

    /// The file a `sqlite:` connection string names, as sqlx reads it (`sqlite://workflow.db`
    /// and `sqlite:workflow.db` are the relative file `workflow.db`); `None` for an in-memory
    /// database.
    fn database_path(conn_str: &str) -> Option<&str> {
        if conn_str.starts_with("sqlite::memory:") {
            return None;
        }
        conn_str
            .strip_prefix("sqlite://")
            .or_else(|| conn_str.strip_prefix("sqlite:"))
    }

    /// Creates the database file of a file-based `conn_str` and its parent directory, so that
    /// a path that cannot be created fails here with the path in the message.
    fn create_database_file(conn_str: &str) -> Result<(), WorkflowError> {
        let Some(db_path) = Self::database_path(conn_str) else {
            return Ok(());
        };
        let db_path = std::path::Path::new(db_path);
        if let Some(parent) = db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty() && !parent.exists())
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                WorkflowError::Storage(format!("Failed to create directory for database: {}", e))
            })?;
        }
        if !db_path.exists() {
            std::fs::File::create(db_path).map_err(|e| {
                WorkflowError::Storage(format!(
                    "Failed to create database file {}: {}",
                    db_path.display(),
                    e
                ))
            })?;
        }
        Ok(())
    }

    /// Create PostgreSQL storage
    ///
    /// ## Arguments
    /// * `connection_string` - PostgreSQL connection string (e.g., "postgresql://user:pass@localhost/dbname")
    ///
    /// ## Returns
    /// SqlWorkflowStorage instance connected to PostgreSQL database
    pub async fn new_postgres(connection_string: &str) -> Result<Self, WorkflowError> {
        let pool = PgPool::connect(connection_string).await.map_err(|e| {
            WorkflowError::Storage(format!("Failed to connect to PostgreSQL: {}", e))
        })?;

        let storage = Self {
            pool: SqlPool::Postgres(pool),
            db_type: DatabaseType::PostgreSQL,
            ids: Arc::new(MonotonicIds::new()),
            signal_bell: Arc::new(tokio::sync::Notify::new()),
        };

        // Schema is created by unified db/migrations at init. Assume it exists.

        Ok(storage)
    }

    /// Get database type
    pub fn database_type(&self) -> DatabaseType {
        self.db_type
    }

    /// Writes a statement once for both backends: `?` placeholders become `$1, $2, ...` on
    /// PostgreSQL. The statement must not contain a literal `?`.
    fn dialect(&self, template: &str) -> String {
        match self.db_type {
            DatabaseType::SQLite => template.to_string(),
            DatabaseType::PostgreSQL => {
                let mut sql = String::with_capacity(template.len() + 8);
                let mut next = 1;
                for ch in template.chars() {
                    if ch == '?' {
                        sql.push_str(&format!("${}", next));
                        next += 1;
                    } else {
                        sql.push(ch);
                    }
                }
                sql
            }
        }
    }

    /// Runs `template` (see [`Self::dialect`]) with `binds` and returns the rows it changed.
    async fn execute(&self, template: &str, binds: &[Bind<'_>]) -> Result<u64, WorkflowError> {
        self.execute_raw(template, binds).await.map_err(storage_error)
    }

    /// Like [`Self::execute`], with the database error as it is, for a caller that gives one
    /// kind of failure (a constraint violation) a meaning of its own.
    async fn execute_raw(&self, template: &str, binds: &[Bind<'_>]) -> Result<u64, sqlx::Error> {
        let sql = self.dialect(template);
        match &self.pool {
            SqlPool::Sqlite(pool) => {
                let query = bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), binds);
                Ok(query.execute(pool).await?.rows_affected())
            }
            SqlPool::Postgres(pool) => {
                let query = bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), binds);
                Ok(query.execute(pool).await?.rows_affected())
            }
        }
    }

    /// Runs the SELECT `template` (see [`Self::dialect`]) and maps every row with the parser of
    /// the backend. A database error, or a row the parser rejects, is a `Storage` error; a
    /// parser that wants to keep an unreadable row returns it as a value.
    async fn fetch_rows<T>(
        &self,
        template: &str,
        binds: &[Bind<'_>],
        parse_sqlite: impl Fn(&SqliteRow) -> Result<T, WorkflowError>,
        parse_postgres: impl Fn(&PgRow) -> Result<T, WorkflowError>,
    ) -> Result<Vec<T>, WorkflowError> {
        let sql = self.dialect(template);
        match &self.pool {
            SqlPool::Sqlite(pool) => bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), binds)
                .fetch_all(pool)
                .await
                .map_err(storage_error)?
                .iter()
                .map(parse_sqlite)
                .collect(),
            SqlPool::Postgres(pool) => bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), binds)
                .fetch_all(pool)
                .await
                .map_err(storage_error)?
                .iter()
                .map(parse_postgres)
                .collect(),
        }
    }

    /// Runs the paged execution SELECT `template` (over [`EXECUTION_COLUMNS`] and the position
    /// column, ending in `LIMIT limit + 1`) and returns the page: at most `limit` rows that
    /// parse (one that does not is skipped with a warning) and the token of the last row read.
    /// Labels are read for the page only.
    async fn fetch_execution_page(
        &self,
        template: &str,
        binds: &[Bind<'_>],
        limit: usize,
    ) -> Result<Page<WorkflowExecutionRow>, WorkflowError> {
        let fetched = self
            .fetch_rows(template, binds, execution_keyed::<SqliteRow>, execution_keyed::<PgRow>)
            .await?;
        let mut page = map_page(Keyed::page(fetched, limit), |keyed| {
            skip_unreadable("execution", &keyed.id, keyed.row)
        });
        self.attach_labels(&mut page.items).await?;
        Ok(page)
    }

    /// The column `column` as it is compared and ordered in a keyset predicate: byte order on
    /// both databases (PostgreSQL would otherwise use the collation of the database, and the
    /// order must be the same in `ORDER BY` and in the comparison, or a page boundary falls
    /// between rows that sort differently).
    fn byte_order(&self, column: &str) -> String {
        match self.db_type {
            DatabaseType::SQLite => column.to_string(),
            DatabaseType::PostgreSQL => format!("{column} COLLATE \"C\""),
        }
    }

    /// SQL that renders the timestamp column `column` as text for a page token. SQLite stores
    /// either epoch integers (defaults) or `CURRENT_TIMESTAMP` text (every write), and the
    /// stored form round-trips through a bound parameter by column affinity, so the stored
    /// value is cast as it is. PostgreSQL renders UTC with microseconds, which round-trips
    /// exactly through [`Self::time_position_sql`] (a floating point epoch would not).
    fn time_text_sql(&self, column: &str) -> String {
        match self.db_type {
            DatabaseType::SQLite => format!("CAST({column} AS TEXT)"),
            DatabaseType::PostgreSQL => {
                format!("to_char({column} AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US')")
            }
        }
    }

    /// The placeholder that turns a token position written by [`Self::time_text_sql`] back into
    /// a value comparable with the timestamp column.
    fn time_position_sql(&self) -> &'static str {
        match self.db_type {
            DatabaseType::SQLite => "?",
            DatabaseType::PostgreSQL => "(CAST(? AS TIMESTAMP) AT TIME ZONE 'UTC')",
        }
    }

    /// Checks a time position of a token before it reaches a query: PostgreSQL fails a query
    /// whose parameter does not parse (an internal error for a forged token), and SQLite would
    /// compare unlike types, so the text is checked first on both. Every bad position is the shared malformed-token error (`INVALID_ARGUMENT`).
    fn check_time_position(&self, position: &str) -> Result<(), WorkflowError> {
        let valid = match self.db_type {
            // `created_at` is an epoch integer on SQLite (its column default), and DynamoDB's
            // creation time is the same number: a position that is not one is a malformed
            // token on every backend instead of a comparison of unlike types
            DatabaseType::SQLite => position.parse::<i64>().is_ok(),
            DatabaseType::PostgreSQL => position_is_a_postgres_timestamp(position),
        };
        valid.then_some(()).ok_or_else(malformed_token)
    }

    /// Reads the labels of `executions` from `workflow_execution_labels` into the rows, a
    /// bounded number of executions per query so that the statement stays within the
    /// parameter limit of either database. An execution without labels keeps an empty map.
    async fn attach_labels(
        &self,
        executions: &mut [WorkflowExecutionRow],
    ) -> Result<(), WorkflowError> {
        for chunk in executions.chunks_mut(LABEL_LOOKUP_CHUNK) {
            let ids: Vec<String> = chunk.iter().map(|row| row.execution_id.clone()).collect();
            let binds: Vec<Bind> = ids.iter().map(|id| Bind::Text(id)).collect();
            let sql = self.dialect(&format!(
                "SELECT execution_id, label_key, label_value FROM workflow_execution_labels
                 WHERE execution_id IN ({})",
                vec!["?"; ids.len()].join(",")
            ));
            let labels: Vec<(String, String, String)> = match &self.pool {
                SqlPool::Sqlite(pool) => bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), &binds)
                    .fetch_all(pool)
                    .await
                    .map_err(storage_error)?
                    .iter()
                    .map(|row| Ok((column(row, 0)?, column(row, 1)?, column(row, 2)?)))
                    .collect::<Result<_, WorkflowError>>()?,
                SqlPool::Postgres(pool) => bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), &binds)
                    .fetch_all(pool)
                    .await
                    .map_err(storage_error)?
                    .iter()
                    .map(|row| Ok((column(row, 0)?, column(row, 1)?, column(row, 2)?)))
                    .collect::<Result<_, WorkflowError>>()?,
            };
            let mut by_execution: HashMap<String, HashMap<String, String>> = HashMap::new();
            for (execution_id, key, value) in labels {
                by_execution.entry(execution_id).or_default().insert(key, value);
            }
            for row in chunk {
                row.labels = by_execution.remove(&row.execution_id).unwrap_or_default();
            }
        }
        Ok(())
    }

    /// Runs the SELECT `template` (see [`Self::dialect`]) and parses the first row with the
    /// parser of the backend; `None` if no row matches. A database error is a `Storage` error,
    /// so a failing query is never mistaken for a missing row.
    async fn fetch_optional<T>(
        &self,
        template: &str,
        binds: &[Bind<'_>],
        parse_sqlite: fn(&SqliteRow) -> Result<T, WorkflowError>,
        parse_postgres: fn(&PgRow) -> Result<T, WorkflowError>,
    ) -> Result<Option<T>, WorkflowError> {
        let sql = self.dialect(template);
        match &self.pool {
            SqlPool::Sqlite(pool) => bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), binds)
                .fetch_optional(pool)
                .await
                .map_err(storage_error)?
                .as_ref()
                .map(parse_sqlite)
                .transpose(),
            SqlPool::Postgres(pool) => bind_values(sqlx::query(sqlx::AssertSqlSafe(&*sql)), binds)
                .fetch_optional(pool)
                .await
                .map_err(storage_error)?
                .as_ref()
                .map(parse_postgres)
                .transpose(),
        }
    }

    /// Succeeds if the execution exists in the scope; `NotFound` if it is missing or belongs
    /// to another tenant or namespace. Reads one column, so an execution row that does not
    /// parse still counts as existing.
    async fn require_execution(
        &self,
        execution_id: &str,
        tenant_id: &str,
        namespace: &str,
    ) -> Result<(), WorkflowError> {
        self.fetch_optional(
            "SELECT 1 FROM workflow_executions
             WHERE execution_id = ? AND tenant_id = ? AND namespace = ?",
            &[
                Bind::Text(execution_id),
                Bind::Text(tenant_id),
                Bind::Text(namespace),
            ],
            |_| Ok(()),
            |_| Ok(()),
        )
        .await?
        .ok_or_else(|| WorkflowError::NotFound(format!("Execution {} not found", execution_id)))
    }

    /// The SQL ordering that breaks ties between rows stored in the same second: SQLite
    /// orders by insertion (`rowid`), because its timestamps have one-second resolution and a
    /// ULID is not monotonic within a millisecond; PostgreSQL's microsecond timestamps leave
    /// only rare ties, which `id_column` (a ULID) settles.
    fn tie_break(&self, id_column: &str) -> String {
        match self.db_type {
            DatabaseType::SQLite => "rowid".to_string(),
            DatabaseType::PostgreSQL => id_column.to_string(),
        }
    }

    /// Create file-based persistent storage (SQLite)
    ///
    /// ## Purpose
    /// Creates a SQLite database file that persists across restarts,
    /// enabling workflow recovery after node crashes or interruptions.
    ///
    /// ## Arguments
    /// * `path` - Path to SQLite database file (e.g., "workflow.db")
    ///
    /// ## Returns
    /// SqlWorkflowStorage instance connected to the file-based database
    ///
    /// ## Errors
    /// WorkflowError if database connection or migration fails
    pub async fn new_file(path: &str) -> Result<Self, WorkflowError> {
        Self::new_sqlite(path).await
    }
}

use rows::*;
mod queries;
mod rows;
mod storage_impl;

#[cfg(test)]
mod tests;
