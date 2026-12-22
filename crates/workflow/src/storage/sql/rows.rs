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

//! Row decoding, token keys and definition codecs.

use super::*;

/// Encode a WorkflowDefinition to proto binary bytes
pub(super) fn encode_definition(def: &WorkflowDefinition) -> Result<Vec<u8>, WorkflowError> {
    let mut buf = Vec::new();
    def.encode(&mut buf)
        .map_err(|e| WorkflowError::Serialization(e.to_string()))?;
    Ok(buf)
}

/// Decode a WorkflowDefinition from proto binary bytes
pub(super) fn decode_definition(bytes: &[u8]) -> Result<WorkflowDefinition, WorkflowError> {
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
pub(super) fn seconds_timestamp(time: chrono::DateTime<chrono::Utc>) -> prost_types::Timestamp {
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
            input: row
                .input
                .as_ref()
                .map(json_value_to_prost_value)
                .transpose()?,
            output: row
                .output
                .as_ref()
                .map(json_value_to_prost_value)
                .transpose()?,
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
            input: row
                .input
                .as_ref()
                .map(json_value_to_prost_value)
                .transpose()?,
            output: row
                .output
                .as_ref()
                .map(json_value_to_prost_value)
                .transpose()?,
            error: row.error.unwrap_or_default(),
            attempt: row.attempt,
            started_at: None,
            completed_at: None,
        })
    }
}

/// Reads column `index`; a column of an unexpected type is a `Storage` error.
pub(super) fn column<'r, R, T>(row: &'r R, index: usize) -> Result<T, WorkflowError>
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
pub(super) fn parse_json_column(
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
pub(super) fn parse_execution_row<R>(row: &R) -> Result<WorkflowExecutionRow, WorkflowError>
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
pub(super) fn parse_step_row<R>(row: &R) -> Result<StepExecutionRow, WorkflowError>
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
pub(super) fn row_id_at<R>(row: &R, index: usize) -> String
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
{
    column(row, index).unwrap_or_default()
}

/// Index of the position column (creation time or last-seen time as text) that a paged
/// execution query selects after [`EXECUTION_COLUMNS`].
pub(super) const EXECUTION_POSITION_COLUMN: usize = 15;

/// A listed row together with the encoded key of its position in the list, which is what the
/// next page's token is made of. The key is read from the raw row, so a row that does not parse
/// still has a position and the cursor can move past it.
pub(super) struct Keyed<T> {
    /// Token key of this row: `[tenant, namespace, sort values..., id]`.
    pub(super) key: Vec<u8>,
    /// The row's id, for the skip log and for errors.
    pub(super) id: String,
    /// The parsed row, or why it did not parse.
    pub(super) row: Result<T, WorkflowError>,
}

impl<T> Keyed<T> {
    /// The page of at most `limit` rows out of `fetched`, read with `limit + 1` rows (see
    /// [`Page::from_overfetch`]).
    pub(super) fn page(fetched: Vec<Self>, limit: usize) -> Page<Self> {
        Page::from_overfetch(fetched, limit, |keyed| keyed.key.clone())
    }
}

/// Reads an execution row selected with [`EXECUTION_COLUMNS`] and the position column. The
/// position is the creation time or the last-seen time (see the two list queries); the key is
/// `[tenant, namespace, position, execution id]`, the scope read from the row because the stale
/// scan crosses tenants.
pub(super) fn execution_keyed<R>(row: &R) -> Result<Keyed<WorkflowExecutionRow>, WorkflowError>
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
pub(super) fn definition_keyed<R>(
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
pub(super) fn version_keyed<R>(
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
pub(super) fn first_bytes<R>(row: &R) -> Result<Vec<u8>, WorkflowError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> Vec<u8>: Decode<'r, R::Database> + Type<R::Database>,
{
    column(row, 0)
}

/// The first column of a row as text.
pub(super) fn first_text<R>(row: &R) -> Result<String, WorkflowError>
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
pub(super) fn step_keyed<R>(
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
pub(super) fn strict_step(
    keyed: Keyed<StepExecutionRow>,
) -> Result<StepExecutionRow, WorkflowError> {
    keyed
        .row
        .map_err(|error| unreadable_row("step_execution", &keyed.id, &error))
}
