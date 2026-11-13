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
    PageRequest,
};
use super::{
    is_in_flight, require_claim_decision, require_definition_part, require_filter_scope,
    require_node_id, require_scope, require_token_part, skip_unreadable, unreadable_row,
    ClaimDecision, MonotonicIds, RecoveryScope, WorkflowStorage, FINAL_STATUS_STRINGS,
};
use crate::types::*;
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
    mut query: sqlx::query::Query<'q, DB, <DB as sqlx::database::HasArguments<'q>>::Arguments>,
    binds: &[Bind<'q>],
) -> sqlx::query::Query<'q, DB, <DB as sqlx::database::HasArguments<'q>>::Arguments>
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
}

/// Encode a WorkflowDefinition to proto binary bytes
fn encode_definition(def: &WorkflowDefinition) -> Result<Vec<u8>, WorkflowError> {
    let mut buf = Vec::new();
    def.encode(&mut buf)
        .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
    Ok(buf)
}

/// Decode a WorkflowDefinition from proto binary bytes
fn decode_definition(bytes: &[u8]) -> Result<WorkflowDefinition, WorkflowError> {
    WorkflowDefinition::decode(bytes).map_err(|e| WorkflowError::Serialization(e.to_string()))
}

/// Internal execution state stored in SQL (uses serde_json for flexibility)
#[derive(Debug, Clone)]
pub(crate) struct WorkflowExecutionRow {
    pub execution_id: String,
    pub definition_id: String,
    pub definition_version: String,
    pub status: ExecutionStatus,
    pub current_step_id: Option<String>,
    pub input: Option<Value>,
    pub output: Option<Value>,
    pub error: Option<String>,
    pub node_id: Option<String>,
    pub _version: u64,
    pub last_heartbeat: Option<chrono::DateTime<chrono::Utc>>,
    pub tenant_id: String,
    pub namespace: String,
    pub resume_attempts: u32,
    pub not_before: Option<chrono::DateTime<chrono::Utc>>,
    /// The labels given at creation. Not a column of the execution row: they live in
    /// `workflow_execution_labels` and are attached after the row is read
    /// (`attach_labels`).
    pub labels: HashMap<String, String>,
}

/// Internal step execution state stored in SQL
#[derive(Debug, Clone)]
pub(crate) struct StepExecutionRow {
    pub step_execution_id: String,
    pub execution_id: String,
    pub step_id: String,
    pub status: StepStatus,
    pub input: Option<Value>,
    pub output: Option<Value>,
    pub error: Option<String>,
    pub attempt: u32,
}

/// A stored time as the whole-second proto timestamp the API reports.
fn seconds_timestamp(time: chrono::DateTime<chrono::Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: time.timestamp(),
        nanos: 0,
    }
}

impl TryFrom<WorkflowExecutionRow> for WorkflowExecution {
    type Error = WorkflowError;

    fn try_from(row: WorkflowExecutionRow) -> Result<Self, Self::Error> {
        Ok(WorkflowExecution {
            execution_id: row.execution_id,
            definition_id: row.definition_id,
            definition_version: row.definition_version,
            status: row.status as i32,
            current_step_id: row.current_step_id.unwrap_or_default(),
            input: row.input.as_ref().map(json_value_to_prost_value).transpose()?,
            output: row.output.as_ref().map(json_value_to_prost_value).transpose()?,
            error: row.error.unwrap_or_default(),
            node_id: row.node_id.unwrap_or_default(),
            created_at: None,
            started_at: None,
            completed_at: None,
            updated_at: None,
            labels: row.labels,
            last_heartbeat: row.last_heartbeat.map(seconds_timestamp),
            resume_attempts: row.resume_attempts,
            not_before: row.not_before.map(seconds_timestamp),
        })
    }
}

impl TryFrom<StepExecutionRow> for StepExecution {
    type Error = WorkflowError;

    fn try_from(row: StepExecutionRow) -> Result<Self, Self::Error> {
        Ok(StepExecution {
            step_execution_id: row.step_execution_id,
            execution_id: row.execution_id,
            step_id: row.step_id,
            status: row.status as i32,
            input: row.input.as_ref().map(json_value_to_prost_value).transpose()?,
            output: row.output.as_ref().map(json_value_to_prost_value).transpose()?,
            error: row.error.unwrap_or_default(),
            attempt: row.attempt,
            started_at: None,
            completed_at: None,
        })
    }
}

/// Reads column `index`; a column of an unexpected type is a `Storage` error.
fn column<'r, R, T>(row: &'r R, index: usize) -> Result<T, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    T: Decode<'r, R::Database> + Type<R::Database>,
{
    row.try_get(index)
        .map_err(|e| WorkflowError::Storage(format!("Unreadable column {}: {}", index, e)))
}

/// Parses a stored JSON text column. Invalid text is an error naming the column, never a
/// silently missing value, and the message carries no payload.
fn parse_json_column(
    name: &str,
    text: Option<String>,
) -> Result<Option<Value>, WorkflowError> {
    text.map(|text| {
        serde_json::from_str(&text)
            .map_err(|e| WorkflowError::Serialization(format!("Invalid JSON in {}: {}", name, e)))
    })
    .transpose()
}

/// Parses a row selected with [`EXECUTION_COLUMNS`] for either backend.
fn parse_execution_row<R>(row: &R) -> Result<WorkflowExecutionRow, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<String>: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> i64: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<chrono::DateTime<chrono::Utc>>: Decode<'r, R::Database> + Type<R::Database>,
{
    let status: String = column(row, 3)?;
    let version: i64 = column(row, 9)?;
    let resume_attempts: i64 = column(row, 13)?;
    Ok(WorkflowExecutionRow {
        execution_id: column(row, 0)?,
        definition_id: column(row, 1)?,
        definition_version: column(row, 2)?,
        status: ExecutionStatus::from_sql_str(&status)?,
        current_step_id: column(row, 4)?,
        input: parse_json_column("input_json", column(row, 5)?)?,
        output: parse_json_column("output_json", column(row, 6)?)?,
        error: column(row, 7)?,
        node_id: column(row, 8)?,
        _version: u64::try_from(version)
            .map_err(|_| WorkflowError::Storage("Negative execution version".to_string()))?,
        last_heartbeat: column(row, 10)?,
        tenant_id: column(row, 11)?,
        namespace: column(row, 12)?,
        resume_attempts: u32::try_from(resume_attempts)
            .map_err(|_| WorkflowError::Storage("Resume attempts out of range".to_string()))?,
        not_before: column(row, 14)?,
        labels: HashMap::new(),
    })
}

/// Parses a row selected with [`STEP_COLUMNS`] for either backend.
fn parse_step_row<R>(row: &R) -> Result<StepExecutionRow, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<String>: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> i64: Decode<'r, R::Database> + Type<R::Database>,
{
    let status: String = column(row, 3)?;
    let attempt: i64 = column(row, 7)?;
    Ok(StepExecutionRow {
        step_execution_id: column(row, 0)?,
        execution_id: column(row, 1)?,
        step_id: column(row, 2)?,
        status: StepStatus::from_sql_str(&status)?,
        input: parse_json_column("input_json", column(row, 4)?)?,
        output: parse_json_column("output_json", column(row, 5)?)?,
        error: column(row, 6)?,
        attempt: u32::try_from(attempt)
            .map_err(|_| WorkflowError::Storage("Step attempt out of range".to_string()))?,
    })
}

/// The id in column `index` of a listed row for the skip log, or "" if even that column is
/// unreadable.
fn row_id_at<R>(row: &R, index: usize) -> String
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
{
    column(row, index).unwrap_or_default()
}

/// Index of the position column (creation time or last-seen time as text) that a paged
/// execution query selects after [`EXECUTION_COLUMNS`].
const EXECUTION_POSITION_COLUMN: usize = 15;

/// A listed row together with the encoded key of its position in the list, which is what the
/// next page's token is made of. The key is read from the raw row, so a row that does not parse
/// still has a position and the cursor can move past it.
struct Keyed<T> {
    /// Token key of this row: `[tenant, namespace, sort values..., id]`.
    key: Vec<u8>,
    /// The row's id, for the skip log and for errors.
    id: String,
    /// The parsed row, or why it did not parse.
    row: Result<T, WorkflowError>,
}

impl<T> Keyed<T> {
    /// The page of at most `limit` rows out of `fetched`, read with `limit + 1` rows (see
    /// [`Page::from_overfetch`]).
    fn page(fetched: Vec<Self>, limit: usize) -> Page<Self> {
        Page::from_overfetch(fetched, limit, |keyed| keyed.key.clone())
    }
}

/// Reads an execution row selected with [`EXECUTION_COLUMNS`] and the position column. The
/// position is the creation time or the last-seen time (see the two list queries); the key is
/// `[tenant, namespace, position, execution id]`, the scope read from the row because the stale
/// scan crosses tenants.
fn execution_keyed<R>(row: &R) -> Result<Keyed<WorkflowExecutionRow>, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<String>: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> i64: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<chrono::DateTime<chrono::Utc>>: Decode<'r, R::Database> + Type<R::Database>,
{
    let id: String = column(row, 0)?;
    let tenant: String = column(row, 11)?;
    let namespace: String = column(row, 12)?;
    let position: String = column(row, EXECUTION_POSITION_COLUMN)?;
    Ok(Keyed {
        key: encode_key(&[&tenant, &namespace, &position, &id]),
        row: parse_execution_row(row),
        id,
    })
}

/// Reads a definition row (`definition_proto`, `id`, `version`) of the scope; one that does not
/// decode keeps its position and carries the decode error.
fn definition_keyed<R>(
    row: &R,
    tenant: &str,
    namespace: &str,
) -> Result<Keyed<WorkflowDefinition>, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Vec<u8>: Decode<'r, R::Database> + Type<R::Database>,
{
    let id: String = column(row, 1)?;
    let version: String = column(row, 2)?;
    Ok(Keyed {
        key: encode_key(&[tenant, namespace, &id, &version]),
        row: column::<R, Vec<u8>>(row, 0).and_then(|bytes| decode_definition(&bytes)),
        id,
    })
}

/// Reads a version of definition `id` (column 0) of the scope.
fn version_keyed<R>(
    row: &R,
    tenant: &str,
    namespace: &str,
    id: &str,
) -> Result<Keyed<String>, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
{
    let version: String = column(row, 0)?;
    Ok(Keyed {
        key: encode_key(&[tenant, namespace, id, &version]),
        id: version.clone(),
        row: Ok(version),
    })
}

/// The first column of a row as bytes (the stored definition).
fn first_bytes<R>(row: &R) -> Result<Vec<u8>, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> Vec<u8>: Decode<'r, R::Database> + Type<R::Database>,
{
    column(row, 0)
}

/// The first column of a row as text.
fn first_text<R>(row: &R) -> Result<String, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
{
    column(row, 0)
}

/// Reads a step row selected with [`STEP_COLUMNS`]. The key is `[tenant, namespace, step
/// execution id]`; step rows carry no tenant, so the caller passes the scope it resolved the
/// execution in.
///
/// A row that does not parse FAILS the read with a `Storage` error naming the row (see
/// [`strict_step`]).
fn step_keyed<R>(
    row: &R,
    tenant: &str,
    namespace: &str,
) -> Result<Keyed<StepExecutionRow>, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> Option<String>: Decode<'r, R::Database> + Type<R::Database>,
    for<'r> i64: Decode<'r, R::Database> + Type<R::Database>,
{
    // An unreadable id keeps the row's slot; `parse_step_row` then fails the read (strict_step)
    let id = row_id_at(row, 0);
    Ok(Keyed {
        key: encode_key(&[tenant, namespace, &id]),
        row: parse_step_row(row),
        id,
    })
}

/// The step of a kept row of one execution's history. A row that does not parse FAILS the read
/// with a `Storage` error naming the row: a resume replays this
/// history, and a silently skipped COMPLETED row would make it run that step again, repeating
/// its side effects. Rejected: skipping with a warning, as the other lists do (those lists
/// show data to a person; this one drives a decision). With paging, the page that holds the row
/// fails.
fn strict_step(keyed: Keyed<StepExecutionRow>) -> Result<StepExecutionRow, WorkflowError> {
    keyed
        .row
        .map_err(|error| unreadable_row("step_execution", &keyed.id, &error))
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
        sqlx::query(statement)
            .execute(pool)
            .await
            .map_err(|e| WorkflowError::Storage(e.to_string()))?;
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
        self.execute_raw(template, binds)
            .await
            .map_err(|e| WorkflowError::Storage(e.to_string()))
    }

    /// Like [`Self::execute`], with the database error as it is, for a caller that gives one
    /// kind of failure (a constraint violation) a meaning of its own.
    async fn execute_raw(&self, template: &str, binds: &[Bind<'_>]) -> Result<u64, sqlx::Error> {
        let sql = self.dialect(template);
        match &self.pool {
            SqlPool::Sqlite(pool) => {
                let query = bind_values(sqlx::query(&sql), binds);
                Ok(query.execute(pool).await?.rows_affected())
            }
            SqlPool::Postgres(pool) => {
                let query = bind_values(sqlx::query(&sql), binds);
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
        let storage_error = |e: sqlx::Error| WorkflowError::Storage(e.to_string());
        match &self.pool {
            SqlPool::Sqlite(pool) => bind_values(sqlx::query(&sql), binds)
                .fetch_all(pool)
                .await
                .map_err(storage_error)?
                .iter()
                .map(parse_sqlite)
                .collect(),
            SqlPool::Postgres(pool) => bind_values(sqlx::query(&sql), binds)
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
        let storage_error = |e: sqlx::Error| WorkflowError::Storage(e.to_string());
        for chunk in executions.chunks_mut(LABEL_LOOKUP_CHUNK) {
            let ids: Vec<String> = chunk.iter().map(|row| row.execution_id.clone()).collect();
            let binds: Vec<Bind> = ids.iter().map(|id| Bind::Text(id)).collect();
            let sql = self.dialect(&format!(
                "SELECT execution_id, label_key, label_value FROM workflow_execution_labels
                 WHERE execution_id IN ({})",
                vec!["?"; ids.len()].join(",")
            ));
            let labels: Vec<(String, String, String)> = match &self.pool {
                SqlPool::Sqlite(pool) => bind_values(sqlx::query(&sql), &binds)
                    .fetch_all(pool)
                    .await
                    .map_err(storage_error)?
                    .iter()
                    .map(|row| Ok((column(row, 0)?, column(row, 1)?, column(row, 2)?)))
                    .collect::<Result<_, WorkflowError>>()?,
                SqlPool::Postgres(pool) => bind_values(sqlx::query(&sql), &binds)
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
        let storage_error = |e: sqlx::Error| WorkflowError::Storage(e.to_string());
        match &self.pool {
            SqlPool::Sqlite(pool) => bind_values(sqlx::query(&sql), binds)
                .fetch_optional(pool)
                .await
                .map_err(storage_error)?
                .as_ref()
                .map(parse_sqlite)
                .transpose(),
            SqlPool::Postgres(pool) => bind_values(sqlx::query(&sql), binds)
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
        page: PageRequest,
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
        let items = page.items.into_iter().map(|keyed| keyed.row).collect::<Result<_, _>>()?;
        Ok(Page { items, next: page.next })
    }

    /// One page of the workflow definitions of the caller's scope, ordered by id, then version,
    /// in byte order; `name_prefix` filters on the definition name. Keyset:
    /// `(id, version) > (:after_id, :after_version)`, the token's key being
    /// `[tenant, namespace, id, version]`.
    async fn list_definitions(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        page: PageRequest,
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

    /// Delete workflow definition
    ///
    /// ## Arguments
    /// * `ctx` - Request context for tenant isolation
    /// * `id` - Definition ID
    /// * `version` - Version to delete (empty = delete all versions)
    ///
    /// ## Returns
    /// Ok if deleted successfully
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
        let mut reference_binds = vec![Bind::Text(tenant_id), Bind::Text(namespace), Bind::Text(id)];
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
            Err(e) => Err(WorkflowError::Storage(e.to_string())),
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
        let storage_error = |e: sqlx::Error| WorkflowError::Storage(e.to_string());
        macro_rules! insert_in_transaction {
            ($pool:expr) => {{
                let mut transaction = $pool.begin().await.map_err(storage_error)?;
                let inserted = bind_values(sqlx::query(&insert), &binds)
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?
                    .rows_affected();
                if inserted > 0 {
                    for (key, value) in &labels {
                        let label_binds =
                            [Bind::Text(&execution_id), Bind::Text(key), Bind::Text(value)];
                        bind_values(sqlx::query(&insert_label), &label_binds)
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
        let outlived = format!("not_before IS NOT NULL AND not_before <= {}", self.now_sql());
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
        page: PageRequest,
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
        Ok(Page { items, next: rows.next })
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
                other => other,
            })?;

        if rows_affected == 0 {
            return Err(WorkflowError::NotFound(format!(
                "Execution {} not found",
                execution_id
            )));
        }

        Ok(())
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
        page: PageRequest,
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
        definition_id.map(|id| require_definition_part("id", id)).transpose()?;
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
        page: PageRequest,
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
            ClaimDecision::Resume { expected_attempts, retry_delay_secs } => (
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
            ClaimDecision::Exhausted { expected_attempts, reason } => (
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

impl SqlWorkflowStorage {
    /// SQL for the Unix epoch as a heartbeat value: the integer `0` on SQLite (whose
    /// heartbeat comparison accepts epoch integers, see [`Self::last_seen_sql`]) and
    /// `to_timestamp(0)` for PostgreSQL's `TIMESTAMPTZ`.
    fn epoch_sql(&self) -> &'static str {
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
        sqlx::query(&sql)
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
    async fn write_status(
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
    async fn explain_lost_update(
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
        let mut sql = format!(
            "SELECT {STEP_COLUMNS} FROM step_executions WHERE execution_id = ?"
        );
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
        let items = page.items.into_iter().map(strict_step).collect::<Result<_, _>>()?;
        Ok(Page { items, next: page.next })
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
    async fn take_oldest_signal(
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
        let check_error =
            |e: sqlx::Error| WorkflowError::Storage(format!("Failed to check signal: {}", e));
        match &self.pool {
            SqlPool::Sqlite(pool) => {
                let row = bind_values(sqlx::query(&sql), &binds)
                    .fetch_optional(pool)
                    .await
                    .map_err(check_error)?;
                row.map(|row| Ok((column(&row, 0)?, column(&row, 1)?))).transpose()
            }
            SqlPool::Postgres(pool) => {
                let row = bind_values(sqlx::query(&sql), &binds)
                    .fetch_optional(pool)
                    .await
                    .map_err(check_error)?;
                row.map(|row| Ok((column(&row, 0)?, column(&row, 1)?))).transpose()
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
            return Ok(Page { items: Vec::new(), next: None });
        }
        let placeholders = vec!["?"; statuses.len()].join(",");
        let position = self.time_text_sql("created_at");
        let mut sql = format!(
            "SELECT {EXECUTION_COLUMNS}, {position} FROM workflow_executions
             WHERE tenant_id = ? AND namespace = ? AND status IN ({placeholders})"
        );
        let mut binds = vec![Bind::Text(tenant_id), Bind::Text(namespace)];
        binds.extend(statuses.iter().map(|status| Bind::Text(status.as_sql_str())));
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
            return Ok(Page { items: Vec::new(), next: None });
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
        binds.extend(statuses.iter().map(|status| Bind::Text(status.as_sql_str())));
        binds.push(Self::threshold_bind(stale_threshold_seconds));
        let last_seen_after: Option<i64> =
            after.map(|fields| fields[2].parse()).transpose().map_err(|_| malformed_token())?;
        if let (Some(after), Some(last_seen_after)) = (after, last_seen_after) {
            sql.push_str(&format!(
                " AND ({order}) > (CAST(? AS BIGINT), ?, ?, ?)"
            ));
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
    fn last_seen_key_sql(&self) -> String {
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
    fn last_seen_sql(&self) -> &'static str {
        match self.db_type {
            DatabaseType::SQLite => {
                "(CASE typeof(COALESCE(last_heartbeat, updated_at))
                      WHEN 'integer' THEN COALESCE(last_heartbeat, updated_at)
                      ELSE CAST(strftime('%s', COALESCE(last_heartbeat, updated_at)) AS INTEGER)
                  END)"
            }
            DatabaseType::PostgreSQL => {
                "EXTRACT(EPOCH FROM COALESCE(last_heartbeat, updated_at))"
            }
        }
    }

    /// SQL condition, with one `?` for the threshold in seconds, that holds when an
    /// execution was last seen alive longer ago than the threshold.
    fn stale_predicate(&self) -> String {
        match self.db_type {
            DatabaseType::SQLite => format!(
                "(CAST(strftime('%s', 'now') AS INTEGER) - {}) > ?",
                self.last_seen_sql()
            ),
            DatabaseType::PostgreSQL => format!(
                "(EXTRACT(EPOCH FROM NOW()) - {}) > ?",
                self.last_seen_sql()
            ),
        }
    }

    /// SQL for the database's current time, in the type of the `not_before` column. The same
    /// clock as [`Self::stale_predicate`], so a row is never both stale and backed off by two
    /// clocks.
    fn now_sql(&self) -> &'static str {
        match self.db_type {
            DatabaseType::SQLite => "CAST(strftime('%s', 'now') AS INTEGER)",
            DatabaseType::PostgreSQL => "NOW()",
        }
    }

    /// SQL condition that holds when an execution is not backed off: `not_before` unset or
    /// reached. Part of the stale scan and of the claim, so both agree on the same row.
    fn not_backed_off_sql(&self) -> String {
        format!("(not_before IS NULL OR not_before <= {})", self.now_sql())
    }

    /// SQL for the `not_before` a claim sets: now plus one bound number of seconds.
    fn not_before_after_sql(&self) -> &'static str {
        match self.db_type {
            DatabaseType::SQLite => "(CAST(strftime('%s', 'now') AS INTEGER) + ?)",
            DatabaseType::PostgreSQL => "(NOW() + CAST(? AS BIGINT) * INTERVAL '1 second')",
        }
    }

    /// The threshold as a bind; one beyond what the database can hold means "never stale".
    fn threshold_bind(stale_threshold_seconds: u64) -> Bind<'static> {
        Bind::Int(i64::try_from(stale_threshold_seconds).unwrap_or(i64::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::super::definition_codec::make_workflow_definition;
    use super::*;
    use serde_json::json;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.into(), namespace.into())
    }

    /// The decision of the first takeover of an execution nobody took over before.
    fn first_resume() -> ClaimDecision<'static> {
        ClaimDecision::Resume {
            expected_attempts: 0,
            retry_delay_secs: 60,
        }
    }

    /// Moves every heartbeat into the past so staleness needs no real waiting.
    async fn backdate_heartbeats(storage: &SqlWorkflowStorage) {
        let SqlPool::Sqlite(pool) = &storage.pool else {
            panic!("tests use SQLite");
        };
        sqlx::query("UPDATE workflow_executions SET last_heartbeat = datetime('now', '-1 hour')")
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_recovery_scan_takes_over_stale_executions_of_every_tenant() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owners = [ctx("tenant-a", "ns1"), ctx("tenant-b", "ns2")];
        let running = vec![ExecutionStatus::ExecutionStatusRunning];
        let mut execution_ids = Vec::new();
        for owner in &owners {
            let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
            storage.save_definition(owner, &def).await.unwrap();
            let id = storage
                .create_execution_with_node(
                    owner,
                    "wf",
                    "1.0",
                    json!({}),
                    HashMap::new(),
                    Some("dead-node"),
                )
                .await
                .unwrap();
            storage
                .update_execution_status(owner, &id, ExecutionStatus::ExecutionStatusRunning)
                .await
                .unwrap();
            execution_ids.push(id);
        }
        backdate_heartbeats(&storage).await;

        // Only the system scope yields the cross-tenant proof
        assert!(matches!(
            RecoveryScope::from_system_context(&owners[0]),
            Err(WorkflowError::PermissionDenied)
        ));
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();

        let stale = storage
            .list_stale_executions(&recovery, None, 300, running.clone(), PageRequest::first(100))
            .await
            .unwrap()
            .items;
        assert_eq!(stale.len(), 2);

        // Each takeover runs in the scope the scan returned for that execution
        for (scope, execution) in &stale {
            let index = execution_ids
                .iter()
                .position(|id| *id == execution.execution_id)
                .unwrap();
            assert_eq!(scope.tenant_id(), owners[index].tenant_id());
            assert_eq!(scope.namespace(), owners[index].namespace());
            storage
                .claim_stale_execution(scope, &execution.execution_id, "live-node", 300, first_resume())
                .await
                .unwrap();
        }
        for (owner, id) in owners.iter().zip(&execution_ids) {
            let execution = storage.get_execution(owner, id).await.unwrap();
            assert_eq!(execution.node_id, "live-node");
        }

        // A takeover refreshes the heartbeat, so nothing is stale any more
        let stale = storage
            .list_stale_executions(&recovery, None, 300, running, PageRequest::first(100))
            .await
            .unwrap()
            .items;
        assert!(stale.is_empty());
    }

    #[tokio::test]
    async fn test_claim_stale_execution_displaces_only_a_stale_owner_within_scope() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns1");
        let foreign = ctx("tenant-b", "ns1");
        let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
        storage.save_definition(&owner, &def).await.unwrap();
        let id = storage
            .create_execution_with_node(
                &owner,
                "wf",
                "1.0",
                json!({}),
                HashMap::new(),
                Some("node-1"),
            )
            .await
            .unwrap();
        storage
            .update_execution_status(&owner, &id, ExecutionStatus::ExecutionStatusRunning)
            .await
            .unwrap();

        // A live owner (fresh heartbeat) is never displaced
        let live = storage.claim_stale_execution(&owner, &id, "node-2", 300, first_resume()).await;
        assert!(matches!(live, Err(WorkflowError::ConcurrentUpdate(_))), "{live:?}");
        assert_eq!(storage.get_execution(&owner, &id).await.unwrap().node_id, "node-1");

        backdate_heartbeats(&storage).await;

        // A foreign tenant cannot claim, and learns nothing about the execution
        let denied = storage.claim_stale_execution(&foreign, &id, "node-2", 300, first_resume()).await;
        assert!(matches!(denied, Err(WorkflowError::NotFound(_))), "{denied:?}");

        let attempts = storage
            .claim_stale_execution(&owner, &id, "node-2", 300, first_resume())
            .await
            .unwrap();
        assert_eq!(attempts, 1);
        assert_eq!(storage.get_execution(&owner, &id).await.unwrap().node_id, "node-2");

        // The winner's heartbeat is fresh, so a second claimant loses
        let lost = storage.claim_stale_execution(&owner, &id, "node-3", 300, first_resume()).await;
        assert!(matches!(lost, Err(WorkflowError::ConcurrentUpdate(_))), "{lost:?}");
        assert_eq!(storage.get_execution(&owner, &id).await.unwrap().node_id, "node-2");
    }

    #[tokio::test]
    async fn test_claim_stale_execution_ignores_finished_executions() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns1");
        let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
        storage.save_definition(&owner, &def).await.unwrap();
        let id = storage
            .create_execution_with_node(&owner, "wf", "1.0", json!({}), HashMap::new(), Some("n1"))
            .await
            .unwrap();
        storage
            .update_execution_status(&owner, &id, ExecutionStatus::ExecutionStatusCompleted)
            .await
            .unwrap();
        backdate_heartbeats(&storage).await;

        let result = storage.claim_stale_execution(&owner, &id, "n2", 300, first_resume()).await;
        assert!(matches!(result, Err(WorkflowError::ConcurrentUpdate(_))), "{result:?}");
    }

    #[tokio::test]
    async fn test_definitions_of_different_tenants_with_the_same_id_coexist() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
        storage
            .save_definition(&a, &make_workflow_definition("wf", "A's flow", "1.0", vec![]))
            .await
            .unwrap();
        // Same id and version under another tenant must not touch tenant A's row
        storage
            .save_definition(&b, &make_workflow_definition("wf", "B's flow", "1.0", vec![]))
            .await
            .unwrap();

        assert_eq!(storage.get_definition(&a, "wf", "1.0").await.unwrap().name, "A's flow");
        assert_eq!(storage.get_definition(&b, "wf", "1.0").await.unwrap().name, "B's flow");
        assert_eq!(storage.list_definitions(&a, None, PageRequest::first(100)).await.unwrap().items.len(), 1);
        assert_eq!(storage.list_definitions(&b, None, PageRequest::first(100)).await.unwrap().items.len(), 1);

        // Saving again as A replaces only A's definition
        storage
            .save_definition(&a, &make_workflow_definition("wf", "A's flow v2", "1.0", vec![]))
            .await
            .unwrap();
        assert_eq!(storage.get_definition(&a, "wf", "1.0").await.unwrap().name, "A's flow v2");
        assert_eq!(storage.get_definition(&b, "wf", "1.0").await.unwrap().name, "B's flow");

        // The same tenant in another namespace is a separate definition too
        let a_other = ctx("tenant-a", "other-ns");
        storage
            .save_definition(&a_other, &make_workflow_definition("wf", "A other", "1.0", vec![]))
            .await
            .unwrap();
        assert_eq!(storage.get_definition(&a, "wf", "1.0").await.unwrap().name, "A's flow v2");

        // Deleting B's definition leaves A's
        storage.delete_definition(&b, "wf", "1.0").await.unwrap();
        assert!(matches!(
            storage.get_definition(&b, "wf", "1.0").await,
            Err(WorkflowError::NotFound(_))
        ));
        assert_eq!(storage.get_definition(&a, "wf", "1.0").await.unwrap().name, "A's flow v2");
    }

    #[tokio::test]
    async fn test_execution_cannot_reference_another_tenants_definition() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
        storage
            .save_definition(&a, &make_workflow_definition("wf", "A's flow", "1.0", vec![]))
            .await
            .unwrap();

        let result = storage
            .create_execution(&b, "wf", "1.0", json!({}), HashMap::new())
            .await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))), "{result:?}");
    }

    #[tokio::test]
    async fn test_empty_tenant_or_namespace_is_refused_by_every_method() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns");
        storage
            .save_definition(&owner, &make_workflow_definition("wf", "Flow", "1.0", vec![]))
            .await
            .unwrap();
        let exec = storage
            .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();
        let step = storage
            .create_step_execution(&owner, &exec, "s", json!({}))
            .await
            .unwrap();
        let running = || ExecutionStatus::ExecutionStatusRunning;
        let definition = make_workflow_definition("x", "X", "1", vec![]);

        fn refused<T: std::fmt::Debug>(what: &str, result: Result<T, WorkflowError>) {
            assert!(
                matches!(result, Err(WorkflowError::PermissionDenied)),
                "{what}: {result:?}"
            );
        }

        for scope in [
            ctx("", "ns"),
            ctx("tenant-a", ""),
            ctx("", ""),
            RequestContext::system_admin(),
        ] {
            refused("save_definition", storage.save_definition(&scope, &definition).await);
            refused("get_definition", storage.get_definition(&scope, "wf", "1.0").await);
            refused("list_definitions", storage.list_definitions(&scope, None, PageRequest::first(10)).await);
            refused("delete_definition", storage.delete_definition(&scope, "wf", "1.0").await);
            refused(
                "create_execution",
                storage.create_execution(&scope, "wf", "1.0", json!({}), HashMap::new()).await,
            );
            refused(
                "create_execution_with_node",
                storage
                    .create_execution_with_node(&scope, "wf", "1.0", json!({}), HashMap::new(), None)
                    .await,
            );
            refused("get_execution", storage.get_execution(&scope, &exec).await);
            refused(
                "update_execution_status",
                storage.update_execution_status(&scope, &exec, running()).await,
            );
            refused(
                "update_execution_status_with_version",
                storage
                    .update_execution_status_with_version(&scope, &exec, running(), Some(1))
                    .await,
            );
            refused("update_heartbeat", storage.update_heartbeat(&scope, &exec, "n").await);
            refused(
                "update_execution_output",
                storage.update_execution_output(&scope, &exec, json!({})).await,
            );
            refused(
                "update_execution_output_with_version",
                storage
                    .update_execution_output_with_version(&scope, &exec, json!({}), Some(1))
                    .await,
            );
            refused(
                "create_step_execution",
                storage.create_step_execution(&scope, &exec, "s", json!({})).await,
            );
            refused(
                "create_step_execution_with_attempt",
                storage
                    .create_step_execution_with_attempt(&scope, &exec, "s", json!({}), 2)
                    .await,
            );
            refused("get_step_execution", storage.get_step_execution(&scope, &step).await);
            refused(
                "complete_step_execution",
                storage
                    .complete_step_execution(&scope, &step, StepStatus::StepStatusCompleted, None, None)
                    .await,
            );
            refused(
                "get_step_execution_history",
                storage.get_step_execution_history(&scope, &exec, PageRequest::first(10)).await,
            );
            refused("send_signal", storage.send_signal(&scope, &exec, "go", json!({})).await);
            refused("check_signal", storage.check_signal(&scope, &exec, "go").await);
            refused(
                "list_executions_by_status",
                storage
                    .list_executions_by_status(&scope, vec![running()], None, None, PageRequest::first(10))
                    .await,
            );
            refused(
                "claim_stale_execution",
                storage.claim_stale_execution(&scope, &exec, "n", 0, first_resume()).await,
            );
        }

        // Nothing was changed by the refused calls
        let untouched = storage.get_execution(&owner, &exec).await.unwrap();
        assert_eq!(untouched.execution_status(), ExecutionStatus::ExecutionStatusPending);
        let history = storage
            .get_step_execution_history(&owner, &exec, PageRequest::first(10))
            .await
            .unwrap();
        assert_eq!(history.items.len(), 1);
    }

    /// Stores `input_json` as the input of a new execution, bypassing the write-time check, as
    /// rows written by an older version could be.
    async fn insert_raw_execution(
        storage: &SqlWorkflowStorage,
        owner: &RequestContext,
        input_json: &str,
    ) -> String {
        let SqlPool::Sqlite(pool) = &storage.pool else {
            panic!("tests use SQLite");
        };
        let id = ulid::Ulid::new().to_string();
        sqlx::query(
            "INSERT INTO workflow_executions
             (execution_id, definition_id, definition_version, status, input_json,
              tenant_id, namespace)
             VALUES (?, 'wf', '1.0', 'RUNNING', ?, ?, ?)",
        )
        .bind(&id)
        .bind(input_json)
        .bind(owner.tenant_id())
        .bind(owner.namespace())
        .execute(pool)
        .await
        .unwrap();
        id
    }

    #[tokio::test]
    async fn test_list_skips_an_unreadable_row_instead_of_failing() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns");
        storage
            .save_definition(&owner, &make_workflow_definition("wf", "Flow", "1.0", vec![]))
            .await
            .unwrap();
        let good = insert_raw_execution(&storage, &owner, r#"{"n": 1}"#).await;
        let inexact = format!(r#"{{"n": {}}}"#, i64::MAX);
        let bad = insert_raw_execution(&storage, &owner, &inexact).await;

        let running = vec![ExecutionStatus::ExecutionStatusRunning];
        let listed = storage
            .list_executions_by_status(&owner, running.clone(), None, None, PageRequest::first(100))
            .await
            .unwrap();
        let ids: Vec<_> = listed.items.iter().map(|e| e.execution_id.as_str()).collect();
        assert_eq!(ids, vec![good.as_str()]);

        // The unreadable row is still reported when asked for directly
        assert!(matches!(
            storage.get_execution(&owner, &bad).await,
            Err(WorkflowError::Serialization(_))
        ));

        // The stale scan skips it the same way
        backdate_heartbeats(&storage).await;
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let stale = storage
            .list_stale_executions(&recovery, None, 300, running, PageRequest::first(100))
            .await
            .unwrap()
            .items;
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].1.execution_id, good);
    }

    #[tokio::test]
    async fn test_list_definitions_skips_an_undecodable_definition() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns");
        storage
            .save_definition(&owner, &make_workflow_definition("good", "Good", "1.0", vec![]))
            .await
            .unwrap();
        let SqlPool::Sqlite(pool) = &storage.pool else {
            panic!("tests use SQLite");
        };
        sqlx::query(
            "INSERT INTO workflow_definitions
             (id, version, name, tenant_id, namespace, definition_proto)
             VALUES ('bad', '1.0', 'Bad', ?, ?, ?)",
        )
        .bind(owner.tenant_id())
        .bind(owner.namespace())
        .bind(vec![0xffu8, 0xff, 0xff])
        .execute(pool)
        .await
        .unwrap();

        let listed = storage
            .list_definitions(&owner, None, PageRequest::first(100))
            .await
            .unwrap()
            .items;
        let ids: Vec<_> = listed.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["good"]);
        assert!(matches!(
            storage.get_definition(&owner, "bad", "1.0").await,
            Err(WorkflowError::Serialization(_))
        ));
    }

    #[tokio::test]
    async fn test_step_history_fails_on_an_unreadable_row_naming_it() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns");
        storage
            .save_definition(&owner, &make_workflow_definition("wf", "Flow", "1.0", vec![]))
            .await
            .unwrap();
        let exec = storage
            .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();
        let good = storage
            .create_step_execution(&owner, &exec, "s1", json!({"n": 1}))
            .await
            .unwrap();
        let bad = storage
            .create_step_execution(&owner, &exec, "s2", json!({"n": 1}))
            .await
            .unwrap();
        let SqlPool::Sqlite(pool) = &storage.pool else {
            panic!("tests use SQLite");
        };
        sqlx::query("UPDATE step_executions SET output_json = ? WHERE step_execution_id = ?")
            .bind(format!(r#"{{"n": {}}}"#, i64::MAX))
            .bind(&bad)
            .execute(pool)
            .await
            .unwrap();

        // The history is not returned without the row: a resume must not run from step 0
        let history = storage
            .get_step_execution_history(&owner, &exec, PageRequest::first(100))
            .await;
        match history {
            Err(WorkflowError::Storage(message)) => {
                assert!(message.contains(&bad), "the error names the row: {message}");
                assert!(!message.contains(&good), "{message}");
            }
            other => panic!("expected a Storage error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_inexact_integers_are_rejected_on_every_write() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns");
        storage
            .save_definition(&owner, &make_workflow_definition("wf", "Flow", "1.0", vec![]))
            .await
            .unwrap();
        let bad = json!({"nested": [i64::MAX]});

        let created = storage
            .create_execution(&owner, "wf", "1.0", bad.clone(), HashMap::new())
            .await;
        assert!(matches!(created, Err(WorkflowError::Serialization(_))), "{created:?}");

        let exec = storage
            .create_execution(&owner, "wf", "1.0", json!({"ok": 1}), HashMap::new())
            .await
            .unwrap();
        let output = storage.update_execution_output(&owner, &exec, bad.clone()).await;
        assert!(matches!(output, Err(WorkflowError::Serialization(_))), "{output:?}");
        let step_input = storage.create_step_execution(&owner, &exec, "s", bad.clone()).await;
        assert!(matches!(step_input, Err(WorkflowError::Serialization(_))), "{step_input:?}");
        let signal = storage.send_signal(&owner, &exec, "go", bad.clone()).await;
        assert!(matches!(signal, Err(WorkflowError::Serialization(_))), "{signal:?}");
        let step = storage
            .create_step_execution(&owner, &exec, "s", json!({}))
            .await
            .unwrap();
        let completed = storage
            .complete_step_execution(
                &owner,
                &step,
                StepStatus::StepStatusCompleted,
                Some(bad),
                None,
            )
            .await;
        assert!(matches!(completed, Err(WorkflowError::Serialization(_))), "{completed:?}");

        // Nothing was stored by the rejected writes, so every read still works
        let execution = storage.get_execution(&owner, &exec).await.unwrap();
        assert!(execution.output.is_none());
        assert_eq!(storage.check_signal(&owner, &exec, "go").await.unwrap(), None);
        let step_execution = storage.get_step_execution(&owner, &step).await.unwrap();
        assert!(step_execution.output.is_none());
    }

    #[tokio::test]
    async fn test_heartbeat_by_a_node_that_does_not_own_the_execution_is_reported() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns");
        storage
            .save_definition(&owner, &make_workflow_definition("wf", "Flow", "1.0", vec![]))
            .await
            .unwrap();
        let exec = storage
            .create_execution_with_node(&owner, "wf", "1.0", json!({}), HashMap::new(), Some("n1"))
            .await
            .unwrap();
        storage.update_heartbeat(&owner, &exec, "n1").await.unwrap();
        let other = storage.update_heartbeat(&owner, &exec, "n2").await;
        assert!(matches!(other, Err(WorkflowError::ConcurrentUpdate(_))), "{other:?}");
        let missing = storage.update_heartbeat(&owner, "no-such-id", "n1").await;
        assert!(matches!(missing, Err(WorkflowError::NotFound(_))), "{missing:?}");
    }

    fn sqlite_pool(storage: &SqlWorkflowStorage) -> &SqlitePool {
        let SqlPool::Sqlite(pool) = &storage.pool else {
            panic!("tests use SQLite");
        };
        pool
    }

    /// Stores an execution row directly, bypassing the write-time checks, as rows written by
    /// an older version or by hand could be. `heartbeat_sql` and `updated_at_sql` are SQL
    /// expressions for the two timestamp columns.
    async fn insert_raw_row(
        storage: &SqlWorkflowStorage,
        owner: &RequestContext,
        columns: (&str, &str),
        heartbeat_sql: &str,
        updated_at_sql: &str,
    ) -> String {
        let (status, input_json) = columns;
        let id = ulid::Ulid::new().to_string();
        sqlx::query(&format!(
            "INSERT INTO workflow_executions
             (execution_id, definition_id, definition_version, status, input_json,
              tenant_id, namespace, last_heartbeat, updated_at)
             VALUES (?, 'wf', '1.0', ?, ?, ?, ?, {heartbeat_sql}, {updated_at_sql})"
        ))
        .bind(&id)
        .bind(status)
        .bind(input_json)
        .bind(owner.tenant_id())
        .bind(owner.namespace())
        .execute(sqlite_pool(storage))
        .await
        .unwrap();
        id
    }

    async fn storage_with_definition(owner: &RequestContext) -> SqlWorkflowStorage {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        storage
            .save_definition(owner, &make_workflow_definition("wf", "Flow", "1.0", vec![]))
            .await
            .unwrap();
        storage
    }

    #[tokio::test]
    async fn test_stale_predicate_reads_integer_and_text_timestamps() {
        let owner = ctx("tenant-a", "ns");
        let storage = storage_with_definition(&owner).await;
        const NOW: &str = "CAST(strftime('%s', 'now') AS INTEGER)";
        // No heartbeat and an old update time (the column default is epoch seconds)
        let old_update = insert_raw_row(&storage, &owner, ("RUNNING", "{}"), "NULL", "1000").await;
        // No heartbeat and a fresh update time
        let fresh_update = insert_raw_row(&storage, &owner, ("RUNNING", "{}"), "NULL", NOW).await;
        // An old integer heartbeat wins over a fresh update time
        let old_heartbeat = insert_raw_row(&storage, &owner, ("PENDING", "{}"), "1000", NOW).await;
        // A heartbeat written as CURRENT_TIMESTAMP text, as every write does
        let fresh_text = insert_raw_row(&storage, &owner, ("RUNNING", "{}"), "CURRENT_TIMESTAMP", "1000").await;
        let old_text = insert_raw_row(
            &storage,
            &owner,
            ("RUNNING", "{}"),
            "datetime('now', '-1 hour')",
            "CURRENT_TIMESTAMP",
        )
        .await;

        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let statuses = vec![
            ExecutionStatus::ExecutionStatusRunning,
            ExecutionStatus::ExecutionStatusPending,
        ];
        let stale = storage
            .list_stale_executions(&recovery, None, 300, statuses, PageRequest::first(100))
            .await
            .unwrap()
            .items;
        let mut stale_ids: Vec<_> = stale.iter().map(|(_, e)| e.execution_id.clone()).collect();
        stale_ids.sort();
        let mut expected = vec![old_update.clone(), old_heartbeat, old_text.clone()];
        expected.sort();
        assert_eq!(stale_ids, expected);
        // Oldest first: the 1970 timestamps precede the one-hour-old one
        assert_eq!(stale.last().unwrap().1.execution_id, old_text);

        // The claim applies the same predicate
        storage.claim_stale_execution(&owner, &old_update, "n2", 300, first_resume()).await.unwrap();
        for fresh in [fresh_update, fresh_text] {
            let result = storage.claim_stale_execution(&owner, &fresh, "n2", 300, first_resume()).await;
            assert!(matches!(result, Err(WorkflowError::ConcurrentUpdate(_))), "{result:?}");
        }
    }

    #[tokio::test]
    async fn test_rows_that_do_not_parse_are_skipped_in_every_list() {
        let owner = ctx("tenant-a", "ns");
        let storage = storage_with_definition(&owner).await;
        let running = ExecutionStatus::ExecutionStatusRunning;
        let old = "datetime('now', '-1 hour')";
        let good = insert_raw_row(&storage, &owner, ("RUNNING", r#"{"n": 1}"#), old, old).await;
        let bad_json = insert_raw_row(&storage, &owner, ("RUNNING", "{oops"), old, old).await;
        let unknown_status =
            insert_raw_row(&storage, &owner, ("UNSPECIFIED", "{}"), old, old).await;

        let statuses = vec![running, ExecutionStatus::ExecutionStatusUnspecified];
        let listed = storage
            .list_executions_by_status(&owner, statuses.clone(), None, None, PageRequest::first(100))
            .await
            .unwrap();
        let ids: Vec<_> = listed.items.iter().map(|e| e.execution_id.as_str()).collect();
        assert_eq!(ids, vec![good.as_str()]);

        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let stale = storage
            .list_stale_executions(&recovery, None, 300, statuses, PageRequest::first(100))
            .await
            .unwrap()
            .items;
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].1.execution_id, good);

        // A direct read reports the row instead of hiding it or inventing a value
        let direct = storage.get_execution(&owner, &bad_json).await;
        assert!(matches!(direct, Err(WorkflowError::Serialization(_))), "{direct:?}");
        let direct = storage.get_execution(&owner, &unknown_status).await;
        assert!(matches!(direct, Err(WorkflowError::InvalidDefinition(_))), "{direct:?}");
    }

    #[tokio::test]
    async fn test_a_resume_log_is_all_or_nothing_when_a_later_page_has_an_unreadable_row() {
        let owner = ctx("tenant-a", "ns");
        let storage = storage_with_definition(&owner).await;
        let exec = storage
            .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();
        let mut steps = Vec::new();
        for index in 0..5 {
            let step = format!("s{index}");
            steps.push(storage.create_step_execution(&owner, &exec, &step, json!({})).await.unwrap());
        }
        // Page size 2: the fifth row is on the third page; the first two pages read fine
        sqlx::query("UPDATE step_executions SET output_json = '{oops' WHERE step_execution_id = ?")
            .bind(&steps[4])
            .execute(sqlite_pool(&storage))
            .await
            .unwrap();

        match crate::resume::ResumeLog::load_bounded(&storage, &owner, &exec, 2, 100).await {
            Err(WorkflowError::Storage(message)) => {
                assert!(message.contains(&exec), "the error names the execution: {message}");
                assert!(message.contains(&steps[4]), "and the row: {message}");
                assert!(!message.contains("oops"), "never the payload: {message}");
            }
            Ok(_) => panic!("a log with an unreadable row must not load, not even partly"),
            Err(other) => panic!("expected a Storage error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_a_token_with_a_bad_time_or_id_never_fails_a_query() {
        // A position that is no timestamp is the shared malformed-token error on both SQL
        // dialects (INVALID_ARGUMENT), never a failed query or a comparison of unlike types
        let (storage, owner, exec) = storage_with_execution().await;
        for position in ["", "not-a-time", "9999999999999999999999"] {
            let key = encode_key(&["tenant-a", "ns", position, "id"]);
            let token = plexspaces_common::paging::encode_token(&key);
            let page = PageRequest::continuing(5, &token);
            let listed = storage
                .list_executions_by_status(
                    &owner,
                    vec![ExecutionStatus::ExecutionStatusRunning],
                    None,
                    None,
                    page.clone(),
                )
                .await;
            assert!(
                matches!(&listed, Err(WorkflowError::InvalidDefinition(m)) if m.contains("malformed")),
                "{position:?}: {listed:?}"
            );
            // The history key is `[tenant, namespace, step execution id]`
            let key = encode_key(&["tenant-a", "ns", position]);
            let page = PageRequest::continuing(5, &plexspaces_common::paging::encode_token(&key));
            let history = storage.get_step_execution_history(&owner, &exec, page).await;
            if position.is_empty() {
                // An empty step id could never have been issued (step 8a-4: the id fields of a
                // token follow the id rule)
                assert!(
                    matches!(&history, Err(WorkflowError::InvalidDefinition(m)) if m.contains("malformed")),
                    "{history:?}"
                );
            } else {
                assert!(history.unwrap().items.is_empty(), "{position:?}");
            }
        }
        // The stale scan reads its position as a number and says so when it is not one
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let key = encode_key(&["tenant-a", "ns", "soon", "id"]);
        let page = PageRequest::continuing(5, &plexspaces_common::paging::encode_token(&key));
        let scan = storage
            .list_stale_executions(
                &recovery,
                None,
                300,
                vec![ExecutionStatus::ExecutionStatusRunning],
                page,
            )
            .await;
        assert!(matches!(scan, Err(WorkflowError::InvalidDefinition(_))), "{scan:?}");
    }

    #[tokio::test]
    async fn test_step_rows_with_invalid_json_or_status_fail_the_history_read() {
        let owner = ctx("tenant-a", "ns");
        let storage = storage_with_definition(&owner).await;
        let exec = storage
            .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();
        storage
            .create_step_execution(&owner, &exec, "good", json!({}))
            .await
            .unwrap();
        let bad_output = storage
            .create_step_execution(&owner, &exec, "bad-output", json!({}))
            .await
            .unwrap();
        let pool = sqlite_pool(&storage);
        sqlx::query("UPDATE step_executions SET output_json = '{oops' WHERE step_execution_id = ?")
            .bind(&bad_output)
            .execute(pool)
            .await
            .unwrap();

        let history = storage
            .get_step_execution_history(&owner, &exec, PageRequest::first(100))
            .await;
        match history {
            Err(WorkflowError::Storage(message)) => assert!(message.contains(&bad_output), "{message}"),
            other => panic!("expected a Storage error, got {other:?}"),
        }
        let direct = storage.get_step_execution(&owner, &bad_output).await;
        assert!(matches!(direct, Err(WorkflowError::Serialization(_))), "{direct:?}");

        // An unknown status fails the read the same way
        sqlx::query("UPDATE step_executions SET output_json = NULL WHERE step_execution_id = ?")
            .bind(&bad_output)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE step_executions SET status = 'MYSTERY' WHERE step_execution_id = ?")
            .bind(&bad_output)
            .execute(pool)
            .await
            .unwrap();
        let history = storage
            .get_step_execution_history(&owner, &exec, PageRequest::first(100))
            .await;
        match history {
            Err(WorkflowError::Storage(message)) => assert!(message.contains(&bad_output), "{message}"),
            other => panic!("expected a Storage error, got {other:?}"),
        }
    }

    /// Stores a signal directly so that its timestamp and id are chosen by the test.
    async fn insert_raw_signal(
        storage: &SqlWorkflowStorage,
        execution_id: &str,
        signal_id: &str,
        payload: &str,
    ) {
        sqlx::query(
            "INSERT INTO signals (signal_id, execution_id, signal_name, payload, received_at)
             VALUES (?, ?, 'go', ?, 1000)",
        )
        .bind(signal_id)
        .bind(execution_id)
        .bind(payload)
        .execute(sqlite_pool(storage))
        .await
        .unwrap();
    }

    async fn storage_with_execution() -> (SqlWorkflowStorage, RequestContext, String) {
        let owner = ctx("tenant-a", "ns");
        let storage = storage_with_definition(&owner).await;
        let exec = storage
            .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();
        (storage, owner, exec)
    }

    #[tokio::test]
    async fn test_signals_of_the_same_second_are_consumed_in_arrival_order() {
        let (storage, owner, exec) = storage_with_execution().await;
        // Same timestamp; the ids are in the opposite order of arrival, as ULIDs of one
        // millisecond can be
        insert_raw_signal(&storage, &exec, "01B", r#"{"n": 1}"#).await;
        insert_raw_signal(&storage, &exec, "01A", r#"{"n": 2}"#).await;

        let first = storage.check_signal(&owner, &exec, "go").await.unwrap();
        let second = storage.check_signal(&owner, &exec, "go").await.unwrap();
        let third = storage.check_signal(&owner, &exec, "go").await.unwrap();
        assert_eq!((first, second, third), (Some(json!({"n": 1})), Some(json!({"n": 2})), None));
    }

    #[tokio::test]
    async fn test_earlier_signals_are_consumed_before_later_ones() {
        let (storage, owner, exec) = storage_with_execution().await;
        // Arrived in the later second but inserted first
        sqlx::query(
            "INSERT INTO signals (signal_id, execution_id, signal_name, payload, received_at)
             VALUES ('01A', ?, 'go', '{\"n\": 2}', 2000), ('01B', ?, 'go', '{\"n\": 1}', 1000)",
        )
        .bind(&exec)
        .bind(&exec)
        .execute(sqlite_pool(&storage))
        .await
        .unwrap();

        let first = storage.check_signal(&owner, &exec, "go").await.unwrap();
        let second = storage.check_signal(&owner, &exec, "go").await.unwrap();
        assert_eq!((first, second), (Some(json!({"n": 1})), Some(json!({"n": 2}))));
    }

    #[tokio::test]
    async fn test_concurrent_consumers_receive_distinct_signals() {
        let (storage, owner, exec) = storage_with_execution().await;
        insert_raw_signal(&storage, &exec, "01A", r#"{"n": 1}"#).await;
        insert_raw_signal(&storage, &exec, "01B", r#"{"n": 2}"#).await;

        let barrier = tokio::sync::Barrier::new(2);
        let consume = || async {
            barrier.wait().await;
            storage.check_signal(&owner, &exec, "go").await.unwrap()
        };
        let (a, b) = tokio::join!(consume(), consume());

        let mut received = vec![a.unwrap(), b.unwrap()];
        received.sort_by_key(|payload| payload["n"].as_i64());
        assert_eq!(received, vec![json!({"n": 1}), json!({"n": 2})]);
        assert_eq!(storage.check_signal(&owner, &exec, "go").await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_a_signal_with_an_unparsable_payload_is_consumed_and_skipped() {
        let (storage, owner, exec) = storage_with_execution().await;
        insert_raw_signal(&storage, &exec, "01A", "{oops").await;
        insert_raw_signal(&storage, &exec, "01B", r#"{"n": 2}"#).await;

        let received = storage.check_signal(&owner, &exec, "go").await.unwrap();
        assert_eq!(received, Some(json!({"n": 2})));
        // The unparsable signal is gone too; it does not come back
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM signals")
            .fetch_one(sqlite_pool(&storage))
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }

    /// A migrated SQLite file that is removed with its WAL files when dropped.
    struct TempDatabase(std::path::PathBuf);

    impl TempDatabase {
        async fn new() -> Self {
            let path = std::env::temp_dir().join(format!("workflow-{}.db", ulid::Ulid::new()));
            plexspaces_db::run_migrations(path.to_str().unwrap()).await.unwrap();
            Self(path)
        }

        async fn open(&self) -> SqlWorkflowStorage {
            SqlWorkflowStorage::new_sqlite(self.0.to_str().unwrap()).await.unwrap()
        }
    }

    impl Drop for TempDatabase {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let mut file = self.0.clone().into_os_string();
                file.push(suffix);
                let _ = std::fs::remove_file(file);
            }
        }
    }

    #[tokio::test]
    async fn test_two_claimants_on_separate_connections_exactly_one_wins() {
        let database = TempDatabase::new().await;
        // Two storages on one file are two connections
        let (first, second) = (database.open().await, database.open().await);
        let owner = ctx("tenant-a", "ns");
        first
            .save_definition(&owner, &make_workflow_definition("wf", "Flow", "1.0", vec![]))
            .await
            .unwrap();
        let exec = first
            .create_execution_with_node(&owner, "wf", "1.0", json!({}), HashMap::new(), Some("dead"))
            .await
            .unwrap();
        first
            .update_execution_status(&owner, &exec, ExecutionStatus::ExecutionStatusRunning)
            .await
            .unwrap();
        backdate_heartbeats(&first).await;

        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let claim = |storage: SqlWorkflowStorage, node: &'static str| {
            let (owner, exec, barrier) = (owner.clone(), exec.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                (node, storage.claim_stale_execution(&owner, &exec, node, 300, first_resume()).await)
            })
        };
        let (a, b) = tokio::join!(claim(first.clone(), "node-a"), claim(second, "node-b"));
        let results = [a.unwrap(), b.unwrap()];

        // The file runs in WAL mode with a busy timeout, so the connection that waits for the
        // write lock waits instead of failing with "database is locked"; the loser then finds
        // the heartbeat fresh. Anything but ConcurrentUpdate is a failure of the statement.
        let winners: Vec<_> = results.iter().filter(|(_, r)| r.is_ok()).collect();
        assert_eq!(winners.len(), 1, "{results:?}");
        let losers: Vec<_> = results.iter().filter(|(_, r)| r.is_err()).collect();
        assert_eq!(losers.len(), 1, "{results:?}");
        assert!(
            matches!(losers[0].1, Err(WorkflowError::ConcurrentUpdate(_))),
            "{results:?}"
        );
        let owner_now = first.get_execution(&owner, &exec).await.unwrap().node_id;
        assert_eq!(owner_now, winners[0].0);
    }

    #[tokio::test]
    async fn test_delete_definition_without_a_version_deletes_every_version() {
        let owner = ctx("tenant-a", "ns");
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        for version in ["1.0", "2.0"] {
            let definition = make_workflow_definition("wf", "Flow", version, vec![]);
            storage.save_definition(&owner, &definition).await.unwrap();
        }
        let other = make_workflow_definition("other", "Other", "1.0", vec![]);
        storage.save_definition(&owner, &other).await.unwrap();

        storage.delete_definition(&owner, "wf", "").await.unwrap();

        let left = storage
            .list_definitions(&owner, None, PageRequest::first(100))
            .await
            .unwrap()
            .items;
        let ids: Vec<_> = left.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["other"]);
    }

    #[tokio::test]
    async fn test_execution_of_a_missing_definition_is_not_found() {
        let owner = ctx("tenant-a", "ns");
        let storage = storage_with_definition(&owner).await;
        for (id, version) in [("nope", "1.0"), ("wf", "9.9")] {
            let result = storage
                .create_execution(&owner, id, version, json!({}), HashMap::new())
                .await;
            assert!(matches!(result, Err(WorkflowError::NotFound(_))), "{result:?}");
        }
    }

    #[tokio::test]
    async fn test_claim_ignores_a_threshold_too_large_for_the_database() {
        let owner = ctx("tenant-a", "ns");
        let storage = storage_with_definition(&owner).await;
        let old = "datetime('now', '-1 hour')";
        let id = insert_raw_row(&storage, &owner, ("RUNNING", "{}"), old, old).await;

        // u64::MAX must not wrap into a negative threshold that makes everything stale
        let result = storage.claim_stale_execution(&owner, &id, "n2", u64::MAX, first_resume()).await;
        assert!(matches!(result, Err(WorkflowError::ConcurrentUpdate(_))), "{result:?}");
    }

    #[tokio::test]
    async fn test_recovery_scan_can_be_limited_to_one_scope() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owners = [ctx("tenant-a", "ns1"), ctx("tenant-a", "ns2"), ctx("tenant-b", "ns1")];
        let mut ids = Vec::new();
        for owner in &owners {
            storage
                .save_definition(owner, &make_workflow_definition("wf", "Flow", "1.0", vec![]))
                .await
                .unwrap();
            let id = storage
                .create_execution_with_node(
                    owner, "wf", "1.0", json!({}), HashMap::new(), Some("dead"),
                )
                .await
                .unwrap();
            storage
                .update_execution_status(owner, &id, ExecutionStatus::ExecutionStatusRunning)
                .await
                .unwrap();
            ids.push(id);
        }
        backdate_heartbeats(&storage).await;
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let running = vec![ExecutionStatus::ExecutionStatusRunning];

        let only_a1 = storage
            .list_stale_executions(
                &recovery,
                Some(("tenant-a", "ns1")),
                300,
                running.clone(),
                PageRequest::first(100),
            )
            .await
            .unwrap()
            .items;
        let found: Vec<_> = only_a1.iter().map(|(_, e)| e.execution_id.as_str()).collect();
        assert_eq!(found, vec![ids[0].as_str()]);

        let nobody = storage
            .list_stale_executions(
                &recovery,
                Some(("tenant-c", "ns1")),
                300,
                running.clone(),
                PageRequest::first(100),
            )
            .await
            .unwrap()
            .items;
        assert!(nobody.is_empty());

        // A filter with an empty part would match rows that belong to no tenant
        for filter in [("", "ns1"), ("tenant-a", ""), ("", "")] {
            let refused = storage
                .list_stale_executions(
                    &recovery,
                    Some(filter),
                    300,
                    running.clone(),
                    PageRequest::first(100),
                )
                .await;
            assert!(matches!(refused, Err(WorkflowError::PermissionDenied)), "{refused:?}");
        }
    }

    #[tokio::test]
    async fn test_a_failing_query_is_a_storage_error_not_a_missing_row() {
        let (storage, owner, exec) = storage_with_execution().await;
        let step = storage.create_step_execution(&owner, &exec, "s", json!({})).await.unwrap();
        sqlite_pool(&storage).close().await;

        let definition = storage.get_definition(&owner, "wf", "1.0").await;
        assert!(matches!(definition, Err(WorkflowError::Storage(_))), "{definition:?}");
        let execution = storage.get_execution(&owner, &exec).await;
        assert!(matches!(execution, Err(WorkflowError::Storage(_))), "{execution:?}");
        let step_execution = storage.get_step_execution(&owner, &step).await;
        assert!(matches!(step_execution, Err(WorkflowError::Storage(_))), "{step_execution:?}");
        let signal = storage.check_signal(&owner, &exec, "go").await;
        assert!(matches!(signal, Err(WorkflowError::Storage(_))), "{signal:?}");
        let versions = storage
            .list_definition_versions(&owner, "wf", PageRequest::first(10))
            .await;
        assert!(matches!(versions, Err(WorkflowError::Storage(_))), "{versions:?}");
    }

    #[tokio::test]
    async fn test_a_signal_is_not_taken_for_another_tenants_execution() {
        let (storage, owner, exec) = storage_with_execution().await;
        storage.send_signal(&owner, &exec, "go", json!({"n": 1})).await.unwrap();

        let foreign = storage.take_oldest_signal(&exec, "tenant-b", "ns", "go").await.unwrap();
        assert_eq!(foreign, None);
        let other_namespace = storage.take_oldest_signal(&exec, "tenant-a", "x", "go").await.unwrap();
        assert_eq!(other_namespace, None);
        // Nothing was consumed by the foreign attempts
        let received = storage.check_signal(&owner, &exec, "go").await.unwrap();
        assert_eq!(received, Some(json!({"n": 1})));
    }

    #[tokio::test]
    async fn test_step_history_keeps_the_order_of_steps_started_in_the_same_second() {
        let (storage, owner, exec) = storage_with_execution().await;
        let mut created = Vec::new();
        for index in 0..20 {
            let id = storage
                .create_step_execution(&owner, &exec, &format!("s{index}"), json!({}))
                .await
                .unwrap();
            created.push(id);
        }

        let history = storage
            .get_step_execution_history(&owner, &exec, PageRequest::first(100))
            .await
            .unwrap()
            .items;
        let listed: Vec<_> = history.iter().map(|s| s.step_execution_id.clone()).collect();
        assert_eq!(listed, created);
    }

    #[tokio::test]
    async fn test_definition_id_and_version_must_not_be_empty() {
        let owner = ctx("tenant-a", "ns");
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        for (id, version) in [("", "1.0"), ("wf", ""), ("", "")] {
            let result = storage
                .save_definition(&owner, &make_workflow_definition(id, "Flow", version, vec![]))
                .await;
            assert!(matches!(result, Err(WorkflowError::InvalidDefinition(_))), "{result:?}");
        }
        let listed = storage
            .list_definitions(&owner, None, PageRequest::first(10))
            .await
            .unwrap();
        assert!(listed.items.is_empty());
    }

    #[tokio::test]
    async fn test_definition_versions_are_listed_for_one_definition_in_the_scope() {
        let owner = ctx("tenant-a", "ns");
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        for (id, version) in [("wf", "1.0"), ("wf", "2.0"), ("other", "9.0")] {
            let definition = make_workflow_definition(id, "Flow", version, vec![]);
            storage.save_definition(&owner, &definition).await.unwrap();
        }
        let foreign = ctx("tenant-b", "ns");
        let theirs = make_workflow_definition("wf", "Flow", "3.0", vec![]);
        storage.save_definition(&foreign, &theirs).await.unwrap();

        let versions = storage
            .list_definition_versions(&owner, "wf", PageRequest::first(10))
            .await
            .unwrap()
            .items;
        assert_eq!(versions, vec!["1.0".to_string(), "2.0".to_string()]);
        let missing = storage
            .list_definition_versions(&owner, "missing", PageRequest::first(10))
            .await
            .unwrap();
        assert!(missing.items.is_empty());
    }

    #[test]
    fn test_postgres_time_positions_are_bounded_to_years_postgres_accepts() {
        for ok in ["2026-11-05 10:11:12.123456", "0001-01-01 00:00:00.000000", "9999-12-31 23:59:59.999999"] {
            assert!(position_is_a_postgres_timestamp(ok), "{ok}");
        }
        for bad in [
            "",
            "0",
            "garbage",
            "0000-01-01 00:00:00.000000",
            "10000-01-01 00:00:00.000000",
            "262143-01-01 00:00:00.000000",
            "2026-02-30 00:00:00.000000",
            "2026-11-05T10:11:12",
        ] {
            assert!(!position_is_a_postgres_timestamp(bad), "{bad}");
        }
    }

    #[test]
    fn test_the_database_file_is_read_from_sqlite_connection_strings_like_sqlx_does() {
        let path = SqlWorkflowStorage::database_path;
        assert_eq!(path("sqlite://workflow.db"), Some("workflow.db"));
        assert_eq!(path("sqlite:workflow.db"), Some("workflow.db"));
        assert_eq!(path("sqlite:///var/data/workflow.db"), Some("/var/data/workflow.db"));
        assert_eq!(path("sqlite:/var/data/workflow.db"), Some("/var/data/workflow.db"));
        assert_eq!(path("sqlite::memory:"), None);
    }

    #[test]
    fn test_a_file_database_is_created_with_its_directory() {
        let directory = plexspaces_test_utils::test_db::TestDb::new();
        let file = directory.dir().join("nested").join("workflow.db");
        let connection = format!("sqlite://{}", file.display());

        SqlWorkflowStorage::create_database_file(&connection).unwrap();

        assert!(file.exists());
    }

    #[test]
    fn test_credentials_are_removed_from_connection_strings() {
        assert_eq!(
            redact_credentials("postgres://user:secret@db.example:5432/workflows"),
            "postgres://***@db.example:5432/workflows"
        );
        assert_eq!(redact_credentials("postgres://db.example/workflows"), "postgres://db.example/workflows");
        // An '@' in a path is not user info
        assert_eq!(redact_credentials("sqlite:///tmp/a@b/workflow.db"), "sqlite:///tmp/a@b/workflow.db");
        assert_eq!(redact_credentials("sqlite::memory:"), "sqlite::memory:");
    }

    #[tokio::test]
    async fn test_release_ownership_makes_running_executions_of_the_node_claimable_at_once() {
        let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
        let owner = ctx("tenant-a", "ns");
        let foreign = ctx("tenant-b", "ns");
        for scope in [&owner, &foreign] {
            let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
            storage.save_definition(scope, &def).await.unwrap();
        }
        async fn create(storage: &SqlWorkflowStorage, scope: &RequestContext, node: &str) -> String {
            storage
                .create_execution_with_node(scope, "wf", "1.0", json!({}), HashMap::new(), Some(node))
                .await
                .unwrap()
        }
        let running = || ExecutionStatus::ExecutionStatusRunning;
        let mine = create(&storage, &owner, "node-1").await;
        let other_node = create(&storage, &owner, "node-2").await;
        let pending = create(&storage, &owner, "node-1").await;
        let foreign_scope = create(&storage, &foreign, "node-1").await;
        for (scope, id) in [(&owner, &mine), (&owner, &other_node), (&foreign, &foreign_scope)] {
            storage.update_execution_status(scope, id, running()).await.unwrap();
        }
        let version_before = storage.get_execution_row_with_tenant(&mine, "tenant-a", "ns").await.unwrap()._version;

        // Nothing is stale yet: every heartbeat is fresh
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let statuses = vec![running(), ExecutionStatus::ExecutionStatusPending];
        assert!(storage
            .list_stale_executions(&recovery, None, 300, statuses.clone(), PageRequest::first(100))
            .await
            .unwrap()
            .items
            .is_empty());

        assert_eq!(storage.release_ownership(&owner, "node-1").await.unwrap(), 1);

        // Only the RUNNING execution of node-1 in the caller's scope was released: it is
        // stale for any threshold, has no owner and a newer version
        let stale = storage
            .list_stale_executions(&recovery, None, 300, statuses, PageRequest::first(100))
            .await
            .unwrap()
            .items;
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].1.execution_id, mine);
        let released = storage.get_execution(&owner, &mine).await.unwrap();
        assert_eq!(released.node_id, "");
        assert_eq!(released.status, running() as i32);
        let row = storage.get_execution_row_with_tenant(&mine, "tenant-a", "ns").await.unwrap();
        assert_eq!(row._version, version_before + 1);
        for (scope, id, node) in [
            (&owner, &other_node, "node-2"),
            (&owner, &pending, "node-1"),
            (&foreign, &foreign_scope, "node-1"),
        ] {
            assert_eq!(storage.get_execution(scope, id).await.unwrap().node_id, node);
        }

        // The former owner no longer heartbeats it, another node takes it over immediately,
        // and releasing again finds nothing
        let lost = storage.update_heartbeat(&owner, &mine, "node-1").await;
        assert!(matches!(lost, Err(WorkflowError::ConcurrentUpdate(_))), "{lost:?}");
        storage.claim_stale_execution(&owner, &mine, "node-3", 300, first_resume()).await.unwrap();
        assert_eq!(storage.get_execution(&owner, &mine).await.unwrap().node_id, "node-3");
        assert_eq!(storage.release_ownership(&owner, "node-1").await.unwrap(), 0);
        assert!(matches!(
            storage.release_ownership(&ctx("", "ns"), "node-1").await,
            Err(WorkflowError::PermissionDenied)
        ));
    }
}
