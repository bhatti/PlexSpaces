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

//! SQLite journal storage: single-node, edge and test deployments.
//!
//! ## Why
//! Embedded deployments need a durable journal with no external service. SQLite in
//! WAL mode gives that; `:memory:` gives hermetic tests. The pool (PRAGMAs, single
//! connection, migrations) comes from `plexspaces_db`; dialect-independent logic lives in
//! [`super::support`] and [`crate::storage::support`].
//!
//! ## Sequences
//! A storage-assigned sequence is computed inside the `INSERT ... SELECT` that stores the
//! row (`MAX(sequence) + 1` for the actor), so every writer of the database file agrees
//! without a process-local counter. The `UNIQUE(tenant_id, namespace, actor_id, sequence)`
//! index is the arbiter.
//!
//! ## Scope
//! Every statement filters on the caller's tenant and namespace by equality; the leading
//! columns of every key and index are `(tenant_id, namespace, actor_id)`.

use super::support::{
    collect_stats, db_err, encode_err, retrying, AppendError, ReminderDialect, SqlReminders, StatsDialect,
    ACTOR_TABLES,
};
use crate::storage::support::{
    actor_history, entry_type_name, proto_timestamp_to_unix_ms, sequence_bounds,
    unix_ms_to_proto_timestamp, HistoryBounds, PageWindow, Scope,
};
use crate::ReminderState;
use crate::{ActorEvent, ActorHistory, Checkpoint, JournalEntry, JournalStats};
use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::{PageRequest, PageResponse};
use plexspaces_service_traits::{JournalError, JournalResult, CheckpointStore, EventStore, JournalEntryStore, ReminderStore, ScopedPurge};
use prost::Message;
use sqlx::sqlite::{SqliteConnectOptions, SqliteRow};
use sqlx::{Executor, Pool, Row, Sqlite};
use std::collections::HashMap;
use std::str::FromStr;
use std::time::SystemTime;

const STATS_DIALECT: StatsDialect = StatsDialect {
    timestamp_ms: "timestamp",
    params: ["?", "?", "?"],
};

const REMINDER_DIALECT: ReminderDialect = ReminderDialect { placeholder: '?', active: "1" };

const EVENT_COLUMNS: &str =
    "id, actor_id, sequence, event_type, event_data, timestamp, caused_by, metadata";

/// Entry insert; `?5` is the explicit sequence, 0 meaning "next after the actor's maximum".
const INSERT_ENTRY_SQL: &str = "INSERT INTO journal_entries \
    (tenant_id, namespace, id, actor_id, sequence, timestamp, correlation_id, entry_type, entry_data) \
    SELECT ?1, ?2, ?3, ?4, CASE WHEN ?5 > 0 THEN ?5 ELSE COALESCE(MAX(sequence), 0) + 1 END, ?6, ?7, ?8, ?9 \
    FROM journal_entries WHERE tenant_id = ?1 AND namespace = ?2 AND actor_id = ?4 RETURNING sequence";

/// Event insert; same sequence rule as [`INSERT_ENTRY_SQL`].
const INSERT_EVENT_SQL: &str = "INSERT INTO actor_events \
    (tenant_id, namespace, id, actor_id, sequence, event_type, event_data, timestamp, caused_by, metadata) \
    SELECT ?1, ?2, ?3, ?4, CASE WHEN ?5 > 0 THEN ?5 ELSE COALESCE(MAX(sequence), 0) + 1 END, ?6, ?7, ?8, ?9, ?10 \
    FROM actor_events WHERE tenant_id = ?1 AND namespace = ?2 AND actor_id = ?4 RETURNING sequence";

/// SQLite-based journal storage.
///
/// ## Purpose
/// Persistent journal storage using SQLite, ideal for:
/// - Single-node deployments
/// - Edge computing
/// - Unit/integration tests
/// - Development environments
///
/// The store applies the unified SQLite migrations (`db/migrations/sqlite`) when it
/// connects, so it works on an empty file.
///
/// ## Example
/// ```rust,no_run
/// use plexspaces_journaling::{JournalStorage, sql::SqliteJournalStorage};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// // Persistent database
/// let storage = SqliteJournalStorage::new("/tmp/journal.db").await?;
///
/// // In-memory database (for testing) - RECOMMENDED for tests
/// let storage = SqliteJournalStorage::new(":memory:").await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct SqliteJournalStorage {
    pool: Pool<Sqlite>,
    reminders: SqlReminders<Sqlite>,
}

/// Connect options for a file path, a `sqlite:` URL or `:memory:`.
fn connect_options(path: &str) -> JournalResult<SqliteConnectOptions> {
    if path == ":memory:" {
        return SqliteConnectOptions::from_str("sqlite::memory:").map_err(db_err);
    }
    if path.starts_with("sqlite:") {
        return SqliteConnectOptions::from_str(path).map_err(db_err);
    }
    Ok(SqliteConnectOptions::new().filename(path))
}

/// The sequence a `RETURNING` insert reported. The rows are read to the end (`fetch_all`):
/// SQLite applies an autocommit insert only once its statement has run to completion, and
/// `fetch_one` would leave it pending, invisible to other connections.
fn stored_sequence(returned: &[i64]) -> Result<u64, AppendError> {
    match returned {
        [sequence] => Ok(*sequence as u64),
        _ => Err(AppendError::fatal(sqlx::Error::RowNotFound)),
    }
}

fn parse_metadata(raw: Option<String>) -> JournalResult<HashMap<String, String>> {
    raw.map_or_else(
        || Ok(HashMap::new()),
        |json| serde_json::from_str(&json).map_err(encode_err),
    )
}

fn row_to_event(row: &SqliteRow) -> JournalResult<ActorEvent> {
    Ok(ActorEvent {
        id: row.try_get("id").map_err(db_err)?,
        actor_id: row.try_get("actor_id").map_err(db_err)?,
        sequence: row.try_get::<i64, _>("sequence").map_err(db_err)? as u64,
        event_type: row.try_get("event_type").map_err(db_err)?,
        event_data: row.try_get("event_data").map_err(db_err)?,
        timestamp: unix_ms_to_proto_timestamp(row.try_get::<i64, _>("timestamp").map_err(db_err)?),
        caused_by: row
            .try_get::<Option<String>, _>("caused_by")
            .map_err(db_err)?
            .unwrap_or_default(),
        metadata: parse_metadata(row.try_get("metadata").map_err(db_err)?)?,
    })
}

impl SqliteJournalStorage {
    /// Create a new SQLite journal storage, creating the file and schema when missing.
    ///
    /// ## Arguments
    /// - `path`: Database file path, a `sqlite:` URL, or ":memory:" for an in-memory database
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_journaling::sql::SqliteJournalStorage;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// // Persistent database
    /// let storage = SqliteJournalStorage::new("/tmp/journal.db").await?;
    ///
    /// // In-memory database (RECOMMENDED for tests)
    /// let storage = SqliteJournalStorage::new(":memory:").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(path: &str) -> JournalResult<Self> {
        let pool = plexspaces_db::open_sqlite_pool(connect_options(path)?)
            .await
            .map_err(|e| {
                tracing::error!(db_path = %path, error = %e, "Failed to open journal database");
                db_err(e)
            })?;
        tracing::info!(db_path = %path, "Journal storage connected");
        Ok(Self { reminders: SqlReminders::new(pool.clone(), REMINDER_DIALECT), pool })
    }

    /// Insert `entry`, returning the stored sequence.
    async fn insert_entry<'e, E>(
        executor: E,
        scope: Scope<'_>,
        entry: &JournalEntry,
    ) -> Result<u64, AppendError>
    where
        E: Executor<'e, Database = Sqlite>,
    {
        let sequences: Vec<i64> = sqlx::query_scalar(INSERT_ENTRY_SQL)
            .bind(scope.tenant)
            .bind(scope.namespace)
            .bind(&entry.id)
            .bind(&entry.actor_id)
            .bind(entry.sequence as i64)
            .bind(proto_timestamp_to_unix_ms(&entry.timestamp).map_err(AppendError::encoding)?)
            .bind(&entry.correlation_id)
            .bind(entry_type_name(entry))
            .bind(entry.encode_to_vec())
            .fetch_all(executor)
            .await
            .map_err(|e| AppendError::from_db(e, &entry.actor_id, entry.sequence))?;
        stored_sequence(&sequences)
    }

    /// Insert `event`, returning the stored sequence.
    async fn insert_event<'e, E>(
        executor: E,
        scope: Scope<'_>,
        event: &ActorEvent,
    ) -> Result<u64, AppendError>
    where
        E: Executor<'e, Database = Sqlite>,
    {
        let metadata = serde_json::to_string(&event.metadata)
            .map_err(|e| AppendError::encoding(encode_err(e)))?;
        let sequences: Vec<i64> = sqlx::query_scalar(INSERT_EVENT_SQL)
            .bind(scope.tenant)
            .bind(scope.namespace)
            .bind(&event.id)
            .bind(&event.actor_id)
            .bind(event.sequence as i64)
            .bind(&event.event_type)
            .bind(&event.event_data)
            .bind(proto_timestamp_to_unix_ms(&event.timestamp).map_err(AppendError::encoding)?)
            .bind(&event.caused_by)
            .bind(metadata)
            .fetch_all(executor)
            .await
            .map_err(|e| AppendError::from_db(e, &event.actor_id, event.sequence))?;
        stored_sequence(&sequences)
    }

    /// One transaction inserting every entry; rolled back as a whole on any failure.
    async fn insert_entries(
        &self,
        scope: Scope<'_>,
        entries: &[JournalEntry],
    ) -> Result<Vec<u64>, AppendError> {
        let mut tx = self.pool.begin().await.map_err(AppendError::fatal)?;
        let mut sequences = Vec::with_capacity(entries.len());
        for entry in entries {
            sequences.push(Self::insert_entry(&mut *tx, scope, entry).await?);
        }
        tx.commit().await.map_err(AppendError::fatal)?;
        Ok(sequences)
    }

    /// One transaction inserting every event; rolled back as a whole on any failure.
    async fn insert_events(
        &self,
        scope: Scope<'_>,
        events: &[ActorEvent],
    ) -> Result<Vec<u64>, AppendError> {
        let mut tx = self.pool.begin().await.map_err(AppendError::fatal)?;
        let mut sequences = Vec::with_capacity(events.len());
        for event in events {
            sequences.push(Self::insert_event(&mut *tx, scope, event).await?);
        }
        tx.commit().await.map_err(AppendError::fatal)?;
        Ok(sequences)
    }

    async fn history_bounds(&self, scope: Scope<'_>, actor_id: &str) -> JournalResult<HistoryBounds> {
        let row = sqlx::query(
            "SELECT MAX(sequence) as max_seq, MIN(timestamp) as min_ts, MAX(timestamp) as max_ts \
             FROM actor_events WHERE tenant_id = ? AND namespace = ? AND actor_id = ?",
        )
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(HistoryBounds::from_aggregate(
            row.try_get("max_seq").map_err(db_err)?,
            row.try_get("min_ts").map_err(db_err)?,
            row.try_get("max_ts").map_err(db_err)?,
        ))
    }

}

#[async_trait]
impl JournalEntryStore for SqliteJournalStorage {
    async fn append_entry(&self, ctx: &RequestContext, entry: &JournalEntry) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        retrying(|| Self::insert_entry(&self.pool, scope, entry)).await
    }

    async fn append_batch(
        &self,
        ctx: &RequestContext,
        entries: &[JournalEntry],
    ) -> JournalResult<(u64, u64, usize)> {
        let scope = Scope::of(ctx)?;
        if entries.is_empty() {
            return Ok((0, 0, 0));
        }
        let sequences = retrying(|| self.insert_entries(scope, entries)).await?;
        let (first, last) = sequence_bounds(&sequences);
        Ok((first, last, sequences.len()))
    }

    async fn replay_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
    ) -> JournalResult<Vec<JournalEntry>> {
        let scope = Scope::of(ctx)?;
        let rows = sqlx::query(
            "SELECT sequence, entry_data FROM journal_entries \
             WHERE tenant_id = ? AND namespace = ? AND actor_id = ? AND sequence >= ? \
             ORDER BY sequence ASC",
        )
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .bind(from_sequence as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|row| {
                let bytes: Vec<u8> = row.try_get("entry_data").map_err(db_err)?;
                let mut entry = JournalEntry::decode(&bytes[..]).map_err(encode_err)?;
                // The payload was encoded before a storage-assigned sequence existed.
                entry.sequence = row.try_get::<i64, _>("sequence").map_err(db_err)? as u64;
                Ok(entry)
            })
            .collect()
    }

    async fn truncate_to(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        sequence: u64,
    ) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        let result = sqlx::query(
            "DELETE FROM journal_entries \
             WHERE tenant_id = ? AND namespace = ? AND actor_id = ? AND sequence <= ?",
        )
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .bind(sequence as i64)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    async fn get_stats(
        &self,
        ctx: &RequestContext,
        actor_id: Option<&str>,
    ) -> JournalResult<JournalStats> {
        collect_stats(&self.pool, &STATS_DIALECT, Scope::of(ctx)?, actor_id).await
    }

    /// Folds the WAL into the database file and truncates it.
    async fn flush(&self) -> JournalResult<()> {
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }
}

#[async_trait]
impl CheckpointStore for SqliteJournalStorage {
    async fn get_latest_checkpoint(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Checkpoint> {
        let scope = Scope::of(ctx)?;
        let row = sqlx::query(
            "SELECT actor_id, sequence, timestamp, state_data, compression, metadata, state_schema_version \
             FROM checkpoints WHERE tenant_id = ? AND namespace = ? AND actor_id = ? \
             ORDER BY sequence DESC LIMIT 1",
        )
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .ok_or_else(|| JournalError::CheckpointNotFound(actor_id.to_string()))?;

        Ok(Checkpoint {
            actor_id: row.try_get("actor_id").map_err(db_err)?,
            sequence: row.try_get::<i64, _>("sequence").map_err(db_err)? as u64,
            timestamp: unix_ms_to_proto_timestamp(row.try_get("timestamp").map_err(db_err)?),
            state_data: row.try_get("state_data").map_err(db_err)?,
            compression: row.try_get("compression").map_err(db_err)?,
            metadata: parse_metadata(row.try_get("metadata").map_err(db_err)?)?,
            state_schema_version: row.try_get::<i32, _>("state_schema_version").map_err(db_err)? as u32,
        })
    }

    async fn save_checkpoint(
        &self,
        ctx: &RequestContext,
        checkpoint: &Checkpoint,
    ) -> JournalResult<()> {
        let scope = Scope::of(ctx)?;
        let metadata = serde_json::to_string(&checkpoint.metadata).map_err(encode_err)?;
        sqlx::query(
            "INSERT OR REPLACE INTO checkpoints \
             (tenant_id, namespace, actor_id, sequence, timestamp, state_data, compression, metadata, state_schema_version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(&checkpoint.actor_id)
        .bind(checkpoint.sequence as i64)
        .bind(proto_timestamp_to_unix_ms(&checkpoint.timestamp)?)
        .bind(&checkpoint.state_data)
        .bind(checkpoint.compression)
        .bind(metadata)
        .bind(checkpoint.state_schema_version as i32)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn prune_checkpoints(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        retain: u32,
    ) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        let result = sqlx::query(
            "DELETE FROM checkpoints WHERE tenant_id = ?1 AND namespace = ?2 AND actor_id = ?3 \
             AND sequence NOT IN (SELECT sequence FROM checkpoints \
             WHERE tenant_id = ?1 AND namespace = ?2 AND actor_id = ?3 ORDER BY sequence DESC LIMIT ?4)",
        )
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .bind(i64::from(retain))
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }
}

#[async_trait]
impl ScopedPurge for SqliteJournalStorage {
    async fn purge_actor(&self, ctx: &RequestContext, actor_id: &str) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let mut deleted = 0;
        for table in ACTOR_TABLES {
            deleted += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE tenant_id = ? AND namespace = ? AND actor_id = ?"
            )))
            .bind(scope.tenant)
            .bind(scope.namespace)
            .bind(actor_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
        }
        tx.commit().await.map_err(db_err)?;
        Ok(deleted)
    }

    async fn purge_namespace(&self, ctx: &RequestContext) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let mut deleted = 0;
        for table in ACTOR_TABLES {
            deleted += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE tenant_id = ? AND namespace = ?"
            )))
            .bind(scope.tenant)
            .bind(scope.namespace)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
        }
        tx.commit().await.map_err(db_err)?;
        Ok(deleted)
    }
}

#[async_trait]
impl EventStore for SqliteJournalStorage {
    async fn last_event_sequence(&self, ctx: &RequestContext, actor_id: &str) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        let last: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sequence), 0) FROM actor_events \
             WHERE tenant_id = ? AND namespace = ? AND actor_id = ?",
        )
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(last as u64)
    }

    async fn truncate_events_to(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        sequence: u64,
    ) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        let result = sqlx::query(
            "DELETE FROM actor_events \
             WHERE tenant_id = ? AND namespace = ? AND actor_id = ? AND sequence <= ?",
        )
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .bind(sequence as i64)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    async fn append_event(&self, ctx: &RequestContext, event: &ActorEvent) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        retrying(|| Self::insert_event(&self.pool, scope, event)).await
    }

    async fn append_events_batch(
        &self,
        ctx: &RequestContext,
        events: &[ActorEvent],
    ) -> JournalResult<(u64, u64, usize)> {
        let scope = Scope::of(ctx)?;
        if events.is_empty() {
            return Ok((0, 0, 0));
        }
        let sequences = retrying(|| self.insert_events(scope, events)).await?;
        let (first, last) = sequence_bounds(&sequences);
        Ok((first, last, sequences.len()))
    }

    async fn replay_events_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
    ) -> JournalResult<Vec<ActorEvent>> {
        let scope = Scope::of(ctx)?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {EVENT_COLUMNS} FROM actor_events \
             WHERE tenant_id = ? AND namespace = ? AND actor_id = ? AND sequence >= ? \
             ORDER BY sequence ASC"
        )))
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .bind(from_sequence as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.iter().map(row_to_event).collect()
    }

    async fn replay_events_from_paginated(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
        page_request: &PageRequest,
    ) -> JournalResult<(Vec<ActorEvent>, PageResponse)> {
        let scope = Scope::of(ctx)?;
        let window = PageWindow::from_request(page_request)?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {EVENT_COLUMNS} FROM actor_events \
             WHERE tenant_id = ? AND namespace = ? AND actor_id = ? AND sequence >= ? \
             ORDER BY sequence ASC LIMIT ? OFFSET ?"
        )))
        .bind(scope.tenant)
        .bind(scope.namespace)
        .bind(actor_id)
        .bind(from_sequence as i64)
        .bind(window.size + 1)
        .bind(window.skip)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let events = rows.iter().map(row_to_event).collect::<JournalResult<Vec<_>>>()?;
        Ok(window.finish(events))
    }

    async fn get_actor_history(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<ActorHistory> {
        let events = self.replay_events_from(ctx, actor_id, 0).await?;
        let bounds = HistoryBounds::from_events(&events);
        Ok(actor_history(actor_id, events, bounds, None))
    }

    async fn get_actor_history_paginated(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        page_request: &PageRequest,
    ) -> JournalResult<ActorHistory> {
        let bounds = self.history_bounds(Scope::of(ctx)?, actor_id).await?;
        let (events, page) = self
            .replay_events_from_paginated(ctx, actor_id, 0, page_request)
            .await?;
        Ok(actor_history(actor_id, events, bounds, Some(page)))
    }
}

#[async_trait]
impl ReminderStore for SqliteJournalStorage {
    async fn register_reminder(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
    ) -> JournalResult<()> {
        self.reminders.register(ctx, reminder_state).await
    }

    async fn unregister_reminder(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
    ) -> JournalResult<()> {
        self.reminders.unregister(ctx, actor_id, reminder_name).await
    }

    async fn unregister_reminder_if_matches(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        self.reminders
            .unregister_if_matches(ctx, actor_id, reminder_name, expected_next_fire_ms)
            .await
    }

    async fn load_reminders(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Vec<ReminderState>> {
        self.reminders.load(ctx, actor_id).await
    }

    async fn update_reminder(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
    ) -> JournalResult<()> {
        self.reminders.update(ctx, reminder_state).await
    }

    async fn claim_due_reminder(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
        new_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        self.reminders
            .claim(ctx, actor_id, reminder_name, expected_next_fire_ms, new_next_fire_ms)
            .await
    }

    async fn update_reminder_if_matches(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        self.reminders
            .update_if_matches(ctx, reminder_state, expected_next_fire_ms)
            .await
    }

    async fn query_due_reminders(
        &self,
        before_time: SystemTime,
        limit: usize,
    ) -> JournalResult<Vec<ReminderState>> {
        self.reminders.query_due(before_time, limit).await
    }
}
