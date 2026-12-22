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

//! Logic shared by the SQLite and PostgreSQL journal backends.
//!
//! ## Why
//! The two backends differ only in SQL dialect (placeholders, timestamp columns,
//! upsert syntax). Sequence allocation, reminder column mapping, scope handling and
//! statistics gathering are identical, so they live here exactly once.

use crate::fire_time::validate_fire_time;
use crate::storage::support::{journal_stats, system_time_to_unix_ms, EntryRange, Scope};
use crate::{JournalStats, ReminderRegistration, ReminderState};
use plexspaces_common::RequestContext;
use plexspaces_proto::prost_types::{Duration, Timestamp};
use plexspaces_service_traits::{JournalError, JournalResult};
use sqlx::query::Query;
use sqlx::{ColumnIndex, Database, Decode, Encode, Executor, IntoArguments, Pool, Row, Type};
use std::collections::HashMap;
use std::future::Future;
use std::time::SystemTime;

/// Tables holding per-actor state, in purge order.
pub(super) const ACTOR_TABLES: [&str; 4] = [
    "journal_entries",
    "checkpoints",
    "actor_events",
    "reminders",
];

/// Map a database error to `JournalError::Storage`.
pub(super) fn db_err(e: impl std::fmt::Display) -> JournalError {
    JournalError::Storage(e.to_string())
}

/// Map an encoding error to `JournalError::Serialization`.
pub(super) fn encode_err(e: impl std::fmt::Display) -> JournalError {
    JournalError::Serialization(e.to_string())
}

/// Split Unix milliseconds into the `(seconds, nanos)` pair stored in reminder columns.
pub(super) fn unix_ms_parts(ms: i64) -> (i64, i32) {
    (ms / 1000, ((ms % 1000) * 1_000_000) as i32)
}

/// Split an expected or new fire time in Unix milliseconds into the stored `(seconds, nanos)`
/// pair; a value beyond the `i64` range is a caller error, not a silent wrap.
pub(super) fn checked_unix_ms_parts(ms: u64) -> JournalResult<(i64, i32)> {
    i64::try_from(ms)
        .map(unix_ms_parts)
        .map_err(|_| JournalError::Configuration(format!("fire time {ms} ms is out of range")))
}

/// Attempts at an append whose storage-assigned sequence lost a race with another writer.
/// Each loser of a round makes progress only after the winner commits, so N concurrent
/// writers of one actor need up to N rounds; the cap bounds how many writers one actor serves.
const ALLOCATION_ATTEMPTS: usize = 32;

/// Longest jittered pause before a retry; the ceiling doubles from 1 ms up to this, so
/// colliding writers spread out instead of retrying in lock step.
const ALLOCATION_MAX_BACKOFF_MS: u64 = 64;

/// Most actors listed in `JournalStats::entries_by_actor`.
const STATS_ACTOR_LIMIT: i64 = 1000;

/// Why an append failed, and whether trying again can succeed.
pub(super) struct AppendError {
    error: JournalError,
    retryable: bool,
}

impl AppendError {
    /// Classify a database error raised while inserting `sequence` (0 = storage-assigned).
    ///
    /// A unique violation on an assigned sequence means another writer took the same
    /// maximum; the next attempt reads the new maximum. On an explicit sequence it is a
    /// genuine duplicate.
    pub(super) fn from_db(e: sqlx::Error, actor_id: &str, sequence: u64) -> Self {
        let unique = e
            .as_database_error()
            .is_some_and(|d| d.is_unique_violation());
        if unique {
            Self {
                error: JournalError::SequenceConflict {
                    actor_id: actor_id.to_string(),
                    sequence,
                },
                retryable: sequence == 0,
            }
        } else {
            Self {
                error: db_err(e),
                retryable: false,
            }
        }
    }

    /// A payload that could not be encoded; retrying cannot fix it.
    pub(super) fn encoding(error: JournalError) -> Self {
        Self {
            error,
            retryable: false,
        }
    }

    /// A database failure that retrying cannot fix (for example a failed `BEGIN`).
    pub(super) fn fatal(e: sqlx::Error) -> Self {
        Self {
            error: db_err(e),
            retryable: false,
        }
    }
}

/// Run `attempt` until it succeeds or fails with something other than a lost sequence race.
pub(super) async fn retrying<T, F, Fut>(mut attempt: F) -> JournalResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, AppendError>>,
{
    let mut last = None;
    for round in 0..ALLOCATION_ATTEMPTS {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(e) if e.retryable => last = Some(e.error),
            Err(e) => return Err(e.error),
        }
        let ceiling = (1_u64 << round.min(6)).min(ALLOCATION_MAX_BACKOFF_MS);
        let pause = (ulid::Ulid::new().random() % u128::from(ceiling + 1)) as u64;
        tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
    }
    Err(last.unwrap_or_else(|| JournalError::Storage("append attempts exhausted".to_string())))
}

/// A reminder in column form, shared by both dialects' bind and decode code.
pub(super) struct ReminderRow {
    pub tenant_id: String,
    pub namespace: String,
    pub actor_id: String,
    pub reminder_name: String,
    pub interval_seconds: Option<i64>,
    pub interval_nanos: Option<i32>,
    pub first_fire_seconds: Option<i64>,
    pub first_fire_nanos: Option<i32>,
    pub callback_data: Vec<u8>,
    pub max_occurrences: i32,
    pub last_fired_seconds: Option<i64>,
    pub last_fired_nanos: Option<i32>,
    pub next_fire_seconds: Option<i64>,
    pub next_fire_nanos: Option<i32>,
    pub fire_count: i32,
    pub delivery_attempts: i32,
    pub is_active: bool,
}

impl ReminderRow {
    /// Flatten a `ReminderState` stored under `scope`; it must carry a registration, and one
    /// that names a scope must name this one.
    pub(super) fn from_state(scope: Scope<'_>, state: &ReminderState) -> JournalResult<Self> {
        let reg = state.registration.as_ref().ok_or_else(|| {
            JournalError::Configuration("ReminderState must have registration".to_string())
        })?;
        if (!reg.tenant_id.is_empty() && reg.tenant_id != scope.tenant)
            || (!reg.namespace.is_empty() && reg.namespace != scope.namespace)
        {
            return Err(JournalError::Configuration(
                "reminder registration scope differs from the request context".to_string(),
            ));
        }
        for fire_time in [&reg.first_fire_time, &state.next_fire_time]
            .into_iter()
            .flatten()
        {
            validate_fire_time(fire_time)?;
        }
        Ok(Self {
            tenant_id: scope.tenant.to_string(),
            namespace: scope.namespace.to_string(),
            actor_id: reg.actor_id.clone(),
            reminder_name: reg.reminder_name.clone(),
            interval_seconds: reg.interval.as_ref().map(|d| d.seconds),
            interval_nanos: reg.interval.as_ref().map(|d| d.nanos),
            first_fire_seconds: reg.first_fire_time.as_ref().map(|t| t.seconds),
            first_fire_nanos: reg.first_fire_time.as_ref().map(|t| t.nanos),
            callback_data: reg.callback_data.clone(),
            max_occurrences: reg.max_occurrences,
            last_fired_seconds: state.last_fired.as_ref().map(|t| t.seconds),
            last_fired_nanos: state.last_fired.as_ref().map(|t| t.nanos),
            next_fire_seconds: state.next_fire_time.as_ref().map(|t| t.seconds),
            // Fire times have millisecond resolution so the claim and advance compare-and-set
            // operations, which address a fire time in milliseconds, always match what is stored.
            next_fire_nanos: state
                .next_fire_time
                .as_ref()
                .map(|t| t.nanos - t.nanos % 1_000_000),
            fire_count: state.fire_count,
            // The column is a signed INTEGER; attempts are capped far below `i32::MAX`.
            delivery_attempts: i32::try_from(state.delivery_attempts).unwrap_or(i32::MAX),
            is_active: state.is_active,
        })
    }

    /// Decode the columns of `REMINDER_COLUMNS` order from a database row.
    pub(super) fn from_db_row<DB>(row: &<DB as Database>::Row) -> JournalResult<Self>
    where
        DB: Database,
        for<'r> i32: Decode<'r, DB> + Type<DB>,
        for<'r> bool: Decode<'r, DB> + Type<DB>,
        for<'r> String: Decode<'r, DB> + Type<DB>,
        for<'r> Option<i64>: Decode<'r, DB> + Type<DB>,
        for<'r> Option<i32>: Decode<'r, DB> + Type<DB>,
        for<'r> Option<Vec<u8>>: Decode<'r, DB> + Type<DB>,
        for<'a> &'a str: ColumnIndex<<DB as Database>::Row>,
    {
        Ok(Self {
            tenant_id: row.try_get("tenant_id").map_err(db_err)?,
            namespace: row.try_get("namespace").map_err(db_err)?,
            actor_id: row.try_get("actor_id").map_err(db_err)?,
            reminder_name: row.try_get("reminder_name").map_err(db_err)?,
            interval_seconds: row.try_get("interval_seconds").map_err(db_err)?,
            interval_nanos: row.try_get("interval_nanos").map_err(db_err)?,
            first_fire_seconds: row.try_get("first_fire_time_seconds").map_err(db_err)?,
            first_fire_nanos: row.try_get("first_fire_time_nanos").map_err(db_err)?,
            callback_data: row
                .try_get::<Option<Vec<u8>>, _>("callback_data")
                .map_err(db_err)?
                .unwrap_or_default(),
            max_occurrences: row.try_get("max_occurrences").map_err(db_err)?,
            last_fired_seconds: row.try_get("last_fired_seconds").map_err(db_err)?,
            last_fired_nanos: row.try_get("last_fired_nanos").map_err(db_err)?,
            next_fire_seconds: row.try_get("next_fire_time_seconds").map_err(db_err)?,
            next_fire_nanos: row.try_get("next_fire_time_nanos").map_err(db_err)?,
            fire_count: row.try_get("fire_count").map_err(db_err)?,
            delivery_attempts: row.try_get("delivery_attempts").map_err(db_err)?,
            is_active: row.try_get("is_active").map_err(db_err)?,
        })
    }

    /// Rebuild the `ReminderState` from its columns.
    pub(super) fn into_state(self) -> ReminderState {
        let timestamp = |secs: Option<i64>, nanos: Option<i32>| match (secs, nanos) {
            (Some(seconds), Some(nanos)) => Some(Timestamp { seconds, nanos }),
            _ => None,
        };
        let interval = match (self.interval_seconds, self.interval_nanos) {
            (Some(seconds), Some(nanos)) => Some(Duration { seconds, nanos }),
            _ => None,
        };
        ReminderState {
            registration: Some(ReminderRegistration {
                tenant_id: self.tenant_id,
                namespace: self.namespace,
                actor_id: self.actor_id,
                reminder_name: self.reminder_name,
                interval,
                first_fire_time: timestamp(self.first_fire_seconds, self.first_fire_nanos),
                callback_data: self.callback_data,
                max_occurrences: self.max_occurrences,
            }),
            last_fired: timestamp(self.last_fired_seconds, self.last_fired_nanos),
            next_fire_time: timestamp(self.next_fire_seconds, self.next_fire_nanos),
            fire_count: self.fire_count,
            delivery_attempts: u32::try_from(self.delivery_attempts).unwrap_or_default(),
            is_active: self.is_active,
        }
    }
}

/// Key columns of the `reminders` table; binds 1..=4 of every reminder statement.
const KEY_COLUMNS: [&str; 4] = ["tenant_id", "namespace", "actor_id", "reminder_name"];

/// Non-key columns written by `ReminderRow`, in bind order 5..=17.
const VALUE_COLUMNS: [&str; 13] = [
    "interval_seconds",
    "interval_nanos",
    "first_fire_time_seconds",
    "first_fire_time_nanos",
    "callback_data",
    "max_occurrences",
    "last_fired_seconds",
    "last_fired_nanos",
    "next_fire_time_seconds",
    "next_fire_time_nanos",
    "fire_count",
    "delivery_attempts",
    "is_active",
];

/// Where the dialects differ for reminder statements.
#[derive(Clone, Copy)]
pub(super) struct ReminderDialect {
    /// Positional placeholder prefix: `?` (`?5`) or `$` (`$5`).
    pub placeholder: char,
    /// SQL literal of an active `is_active` flag.
    pub active: &'static str,
}

/// Every reminder statement of one dialect, built once from the shared column lists so the two
/// backends cannot drift. Bind order: 1..=4 key, 5..=17 `VALUE_COLUMNS`, then the extras named on
/// each field.
#[derive(Clone)]
pub(super) struct ReminderSql {
    /// Insert or overwrite everything but the key and `created_at`; extras: 18 `created_at`,
    /// 19 `updated_at`.
    upsert: String,
    /// Overwrite the value columns of an existing reminder; extra: 18 `updated_at`.
    update: String,
    /// [`update`](Self::update) only while the reminder is active and its stored fire time is
    /// the expected one; extras: 18 `updated_at`, 19 expected seconds, 20 expected nanos.
    update_if_matches: String,
    /// Moves the fire time to the lease deadline and counts one delivery attempt if the fire
    /// time is the expected one; binds: 5 new seconds,
    /// 6 new nanos, 7 `updated_at`, 8 expected seconds, 9 expected nanos.
    claim: String,
    /// Unconditional delete by key.
    delete: String,
    /// Delete only while active and at the expected fire time; binds: 5 seconds, 6 nanos.
    delete_if_matches: String,
    /// Active reminders of one actor; binds 1..=3.
    load_active: String,
    /// Active reminders due at or before `(1 seconds, 2 nanos)`, earliest first, `3` rows at
    /// most. The row comparison matches the partial index on the fire-time columns.
    due: String,
}

impl ReminderSql {
    /// Builds the statements of `dialect`.
    pub(super) fn new(dialect: ReminderDialect) -> Self {
        let f = Fragments::new(dialect);
        Self {
            upsert: upsert_sql(&f),
            update: update_sql(&f),
            update_if_matches: update_if_matches_sql(&f),
            claim: claim_sql(&f),
            delete: delete_sql(&f),
            delete_if_matches: delete_if_matches_sql(&f),
            load_active: load_active_sql(&f),
            due: due_sql(&f),
        }
    }
}

fn placeholder(prefix: char, n: usize) -> String {
    format!("{prefix}{n}")
}

/// Dialect-resolved pieces shared by several reminder statements, built once per dialect.
/// One `<statement>_sql` function below owns each statement; placeholder numbers are the bind
/// order of [`SqlReminders`], documented by position in each function.
struct Fragments {
    placeholder: char,
    active: &'static str,
    /// Key then value columns, comma separated.
    columns: String,
    /// `tenant_id = $1 AND namespace = $2 AND actor_id = $3 AND reminder_name = $4`.
    key_filter: String,
}

impl Fragments {
    fn new(dialect: ReminderDialect) -> Self {
        let p = |n| placeholder(dialect.placeholder, n);
        Self {
            placeholder: dialect.placeholder,
            active: dialect.active,
            columns: [KEY_COLUMNS.as_slice(), VALUE_COLUMNS.as_slice()]
                .concat()
                .join(", "),
            key_filter: format!(
                "tenant_id = {} AND namespace = {} AND actor_id = {} AND reminder_name = {}",
                p(1),
                p(2),
                p(3),
                p(4)
            ),
        }
    }

    /// Placeholder for bind number `n`.
    fn p(&self, n: usize) -> String {
        placeholder(self.placeholder, n)
    }

    /// `column = placeholder` for every value column (binds 5..=17), then `updated_at` at
    /// `updated_at_bind`.
    fn sets(&self, updated_at_bind: usize) -> String {
        let mut assignments: Vec<String> = VALUE_COLUMNS
            .iter()
            .enumerate()
            .map(|(i, column)| format!("{column} = {}", self.p(5 + i)))
            .collect();
        assignments.push(format!("updated_at = {}", self.p(updated_at_bind)));
        assignments.join(", ")
    }
}

/// Binds 1..=17 key and values, 18 `created_at`, 19 `updated_at`.
fn upsert_sql(f: &Fragments) -> String {
    let conflict = VALUE_COLUMNS
        .iter()
        .map(|column| format!("{column} = excluded.{column}"))
        .chain(["updated_at = excluded.updated_at".to_string()])
        .collect::<Vec<_>>()
        .join(", ");
    let binds = (1..=19).map(|n| f.p(n)).collect::<Vec<_>>().join(", ");
    let columns = &f.columns;
    format!(
        "INSERT INTO reminders ({columns}, created_at, updated_at) VALUES ({binds}) \
         ON CONFLICT (tenant_id, namespace, actor_id, reminder_name) DO UPDATE SET {conflict}"
    )
}

/// Binds 1..=17 key and values, 18 `updated_at`.
fn update_sql(f: &Fragments) -> String {
    format!("UPDATE reminders SET {} WHERE {}", f.sets(18), f.key_filter)
}

/// Binds 1..=17 key and values, 18 `updated_at`, 19 expected seconds, 20 expected nanos.
fn update_if_matches_sql(f: &Fragments) -> String {
    format!(
        "UPDATE reminders SET {} WHERE {} AND is_active = {} \
         AND next_fire_time_seconds = {} AND next_fire_time_nanos = {}",
        f.sets(18),
        f.key_filter,
        f.active,
        f.p(19),
        f.p(20)
    )
}

/// Binds 1..=4 key, 5 new seconds, 6 new nanos, 7 `updated_at`, 8 expected seconds,
/// 9 expected nanos.
fn claim_sql(f: &Fragments) -> String {
    format!(
        "UPDATE reminders SET next_fire_time_seconds = {}, next_fire_time_nanos = {}, \
         delivery_attempts = delivery_attempts + 1, updated_at = {} WHERE {} AND is_active = {} \
         AND next_fire_time_seconds = {} AND next_fire_time_nanos = {}",
        f.p(5),
        f.p(6),
        f.p(7),
        f.key_filter,
        f.active,
        f.p(8),
        f.p(9)
    )
}

/// Binds 1..=4 key.
fn delete_sql(f: &Fragments) -> String {
    format!("DELETE FROM reminders WHERE {}", f.key_filter)
}

/// Binds 1..=4 key, 5 expected seconds, 6 expected nanos.
fn delete_if_matches_sql(f: &Fragments) -> String {
    format!(
        "DELETE FROM reminders WHERE {} AND is_active = {} \
         AND next_fire_time_seconds = {} AND next_fire_time_nanos = {}",
        f.key_filter,
        f.active,
        f.p(5),
        f.p(6)
    )
}

/// Binds 1 tenant, 2 namespace, 3 actor id.
fn load_active_sql(f: &Fragments) -> String {
    format!(
        "SELECT {} FROM reminders \
         WHERE tenant_id = {} AND namespace = {} AND actor_id = {} AND is_active = {}",
        f.columns,
        f.p(1),
        f.p(2),
        f.p(3),
        f.active
    )
}

/// Binds 1 seconds, 2 nanos, 3 row limit.
fn due_sql(f: &Fragments) -> String {
    format!(
        "SELECT {} FROM reminders WHERE is_active = {} \
         AND (next_fire_time_seconds, next_fire_time_nanos) <= ({}, {}) \
         ORDER BY next_fire_time_seconds ASC, next_fire_time_nanos ASC LIMIT {}",
        f.columns,
        f.active,
        f.p(1),
        f.p(2),
        f.p(3)
    )
}

/// Rows a statement changed; sqlx offers no database-independent accessor.
pub(super) trait RowsChanged {
    /// Number of rows the statement inserted, updated or deleted.
    fn changed(&self) -> u64;
}

#[cfg(feature = "sqlite-backend")]
impl RowsChanged for sqlx::sqlite::SqliteQueryResult {
    fn changed(&self) -> u64 {
        self.rows_affected()
    }
}

#[cfg(feature = "postgres-backend")]
impl RowsChanged for sqlx::postgres::PgQueryResult {
    fn changed(&self) -> u64 {
        self.rows_affected()
    }
}

/// The reminder half of a SQL `JournalStorage`: every statement written once for both dialects.
pub(super) struct SqlReminders<DB: Database> {
    pool: Pool<DB>,
    sql: ReminderSql,
}

impl<DB: Database> Clone for SqlReminders<DB> {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            sql: self.sql.clone(),
        }
    }
}

impl<DB> SqlReminders<DB>
where
    DB: Database,
    DB::QueryResult: RowsChanged,
    <DB as Database>::Arguments: IntoArguments<DB>,
    for<'c> &'c Pool<DB>: Executor<'c, Database = DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> &'q [u8]: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'q> i32: Encode<'q, DB> + Type<DB>,
    for<'q> bool: Encode<'q, DB> + Type<DB>,
    for<'q> Option<i64>: Encode<'q, DB> + Type<DB>,
    for<'q> Option<i32>: Encode<'q, DB> + Type<DB>,
    for<'r> i32: Decode<'r, DB> + Type<DB>,
    for<'r> bool: Decode<'r, DB> + Type<DB>,
    for<'r> String: Decode<'r, DB> + Type<DB>,
    for<'r> Option<i64>: Decode<'r, DB> + Type<DB>,
    for<'r> Option<i32>: Decode<'r, DB> + Type<DB>,
    for<'r> Option<Vec<u8>>: Decode<'r, DB> + Type<DB>,
    for<'a> &'a str: ColumnIndex<<DB as Database>::Row>,
{
    /// Reminder statements of `dialect` over `pool`.
    pub(super) fn new(pool: Pool<DB>, dialect: ReminderDialect) -> Self {
        Self {
            pool,
            sql: ReminderSql::new(dialect),
        }
    }

    /// Binds the key and value columns of `row` (binds 1..=17).
    fn bind_row<'q>(
        query: Query<'q, DB, <DB as Database>::Arguments>,
        row: &'q ReminderRow,
    ) -> Query<'q, DB, <DB as Database>::Arguments> {
        query
            .bind(row.tenant_id.as_str())
            .bind(row.namespace.as_str())
            .bind(row.actor_id.as_str())
            .bind(row.reminder_name.as_str())
            .bind(row.interval_seconds)
            .bind(row.interval_nanos)
            .bind(row.first_fire_seconds)
            .bind(row.first_fire_nanos)
            .bind(row.callback_data.as_slice())
            .bind(row.max_occurrences)
            .bind(row.last_fired_seconds)
            .bind(row.last_fired_nanos)
            .bind(row.next_fire_seconds)
            .bind(row.next_fire_nanos)
            .bind(row.fire_count)
            .bind(row.delivery_attempts)
            .bind(row.is_active)
    }

    /// Runs `sql` with the 17 reminder binds of `state`, then `stamps`, then `expected`
    /// (fire-time seconds and nanos); returns the rows changed.
    async fn write(
        &self,
        scope: Scope<'_>,
        state: &ReminderState,
        sql: &str,
        stamps: &[i64],
        expected: Option<(i64, i32)>,
    ) -> JournalResult<u64> {
        let row = ReminderRow::from_state(scope, state)?;
        let mut query = Self::bind_row(sqlx::query(sqlx::AssertSqlSafe(sql)), &row);
        for stamp in stamps {
            query = query.bind(*stamp);
        }
        if let Some((seconds, nanos)) = expected {
            query = query.bind(seconds).bind(nanos);
        }
        let result = query.execute(&self.pool).await.map_err(db_err)?;
        Ok(result.changed())
    }

    async fn fetch<'q>(
        &self,
        query: Query<'q, DB, <DB as Database>::Arguments>,
    ) -> JournalResult<Vec<ReminderState>> {
        let rows = query.fetch_all(&self.pool).await.map_err(db_err)?;
        rows.iter()
            .map(|row| Ok(ReminderRow::from_db_row::<DB>(row)?.into_state()))
            .collect()
    }

    /// Runs a statement keyed by the four key columns plus, when `expected` is given, its
    /// fire-time seconds and nanos binds.
    async fn delete_keyed(
        &self,
        sql: &str,
        scope: Scope<'_>,
        actor_id: &str,
        reminder_name: &str,
        expected: Option<(i64, i32)>,
    ) -> JournalResult<u64> {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(scope.tenant)
            .bind(scope.namespace)
            .bind(actor_id)
            .bind(reminder_name);
        if let Some((seconds, nanos)) = expected {
            query = query.bind(seconds).bind(nanos);
        }
        let result = query.execute(&self.pool).await.map_err(db_err)?;
        Ok(result.changed())
    }

    /// Insert or overwrite a reminder, keeping `created_at` of an existing one.
    pub(super) async fn register(
        &self,
        ctx: &RequestContext,
        state: &ReminderState,
    ) -> JournalResult<()> {
        let now = system_time_to_unix_ms(SystemTime::now());
        self.write(Scope::of(ctx)?, state, &self.sql.upsert, &[now, now], None)
            .await
            .map(|_| ())
    }

    /// Delete a reminder.
    pub(super) async fn unregister(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
    ) -> JournalResult<()> {
        self.delete_keyed(
            &self.sql.delete,
            Scope::of(ctx)?,
            actor_id,
            reminder_name,
            None,
        )
        .await
        .map(|_| ())
    }

    /// Delete an active reminder still scheduled at `expected_next_fire_ms`.
    pub(super) async fn unregister_if_matches(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        let expected = checked_unix_ms_parts(expected_next_fire_ms)?;
        let changed = self
            .delete_keyed(
                &self.sql.delete_if_matches,
                Scope::of(ctx)?,
                actor_id,
                reminder_name,
                Some(expected),
            )
            .await?;
        Ok(changed > 0)
    }

    /// Active reminders of one actor.
    pub(super) async fn load(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Vec<ReminderState>> {
        let scope = Scope::of(ctx)?;
        self.fetch(
            sqlx::query(sqlx::AssertSqlSafe(self.sql.load_active.as_str()))
                .bind(scope.tenant)
                .bind(scope.namespace)
                .bind(actor_id),
        )
        .await
    }

    /// Overwrite an existing reminder.
    pub(super) async fn update(
        &self,
        ctx: &RequestContext,
        state: &ReminderState,
    ) -> JournalResult<()> {
        let now = system_time_to_unix_ms(SystemTime::now());
        self.write(Scope::of(ctx)?, state, &self.sql.update, &[now], None)
            .await
            .map(|_| ())
    }

    /// Lease a reminder: move its fire time from `expected_next_fire_ms` to `new_next_fire_ms`.
    pub(super) async fn claim(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
        new_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        let scope = Scope::of(ctx)?;
        let (expected_seconds, expected_nanos) = checked_unix_ms_parts(expected_next_fire_ms)?;
        let (new_seconds, new_nanos) = checked_unix_ms_parts(new_next_fire_ms)?;
        let result = sqlx::query(sqlx::AssertSqlSafe(self.sql.claim.as_str()))
            .bind(scope.tenant)
            .bind(scope.namespace)
            .bind(actor_id)
            .bind(reminder_name)
            .bind(new_seconds)
            .bind(new_nanos)
            .bind(system_time_to_unix_ms(SystemTime::now()))
            .bind(expected_seconds)
            .bind(expected_nanos)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(result.changed() > 0)
    }

    /// Overwrite an active reminder still scheduled at `expected_next_fire_ms`.
    pub(super) async fn update_if_matches(
        &self,
        ctx: &RequestContext,
        state: &ReminderState,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        let expected = checked_unix_ms_parts(expected_next_fire_ms)?;
        let now = system_time_to_unix_ms(SystemTime::now());
        let changed = self
            .write(
                Scope::of(ctx)?,
                state,
                &self.sql.update_if_matches,
                &[now],
                Some(expected),
            )
            .await?;
        Ok(changed > 0)
    }

    /// Up to `limit` active reminders due at or before `before_time`, earliest first, of every scope.
    pub(super) async fn query_due(
        &self,
        before_time: SystemTime,
        limit: usize,
    ) -> JournalResult<Vec<ReminderState>> {
        let (seconds, nanos) = unix_ms_parts(system_time_to_unix_ms(before_time));
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.fetch(
            sqlx::query(sqlx::AssertSqlSafe(self.sql.due.as_str()))
                .bind(seconds)
                .bind(nanos)
                .bind(limit),
        )
        .await
    }
}

/// SQL fragments that differ between dialects for the statistics queries.
pub(super) struct StatsDialect {
    /// Expression yielding `journal_entries.timestamp` as Unix milliseconds.
    pub timestamp_ms: &'static str,
    /// Positional placeholders for tenant, namespace and actor id (`?` or `$1..$3`).
    pub params: [&'static str; 3],
}

/// Count entries and checkpoints of `scope`, optionally restricted to one actor.
pub(super) async fn collect_stats<DB>(
    pool: &Pool<DB>,
    dialect: &StatsDialect,
    scope: Scope<'_>,
    actor_id: Option<&str>,
) -> JournalResult<JournalStats>
where
    DB: Database,
    <DB as Database>::Arguments: IntoArguments<DB>,
    for<'c> &'c Pool<DB>: Executor<'c, Database = DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB> + Type<DB>,
    for<'r> Option<i64>: Decode<'r, DB> + Type<DB>,
    for<'r> String: Decode<'r, DB> + Type<DB>,
    for<'a> &'a str: ColumnIndex<<DB as Database>::Row>,
{
    let filter = stats_filter(dialect, actor_id);
    let ts = dialect.timestamp_ms;
    let range_sql = format!(
        "SELECT COUNT(*) as count, MIN({ts}) as oldest, MAX({ts}) as newest \
         FROM journal_entries{filter}"
    );
    let checkpoint_sql = format!("SELECT COUNT(*) as count FROM checkpoints{filter}");

    // Query order: entry range, checkpoints, then the per-actor breakdown.
    let range_row = fetch_scoped_row(pool, &range_sql, scope, actor_id).await?;
    let count: i64 = range_row.get("count");
    let range = EntryRange {
        count: count as u64,
        oldest_ms: range_row.get::<Option<i64>, _>("oldest"),
        newest_ms: range_row.get::<Option<i64>, _>("newest"),
    };
    let checkpoints: i64 = fetch_scoped_row(pool, &checkpoint_sql, scope, actor_id)
        .await?
        .get("count");

    // A single actor's breakdown is its own entry count; only a scope-wide request needs the
    // grouped query.
    let by_actor = match actor_id {
        Some(aid) => HashMap::from([(aid.to_string(), range.count)]),
        None => actor_breakdown(pool, dialect, scope).await?,
    };
    Ok(journal_stats(range, checkpoints as u64, by_actor))
}

/// The ` WHERE` clause shared by the entry and checkpoint statistics queries: the scope, plus
/// the actor when `actor_id` is given.
fn stats_filter(dialect: &StatsDialect, actor_id: Option<&str>) -> String {
    let [tenant_param, namespace_param, actor_param] = dialect.params;
    match actor_id {
        Some(_) => format!(
            " WHERE tenant_id = {tenant_param} AND namespace = {namespace_param} AND actor_id = {actor_param}"
        ),
        None => format!(" WHERE tenant_id = {tenant_param} AND namespace = {namespace_param}"),
    }
}

/// Runs a single-row statement built with [`stats_filter`]; binds tenant, namespace, then the
/// actor when `actor_id` is given.
async fn fetch_scoped_row<DB>(
    pool: &Pool<DB>,
    sql: &str,
    scope: Scope<'_>,
    actor_id: Option<&str>,
) -> JournalResult<DB::Row>
where
    DB: Database,
    <DB as Database>::Arguments: IntoArguments<DB>,
    for<'c> &'c Pool<DB>: Executor<'c, Database = DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
{
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(scope.tenant)
        .bind(scope.namespace);
    if let Some(aid) = actor_id {
        query = query.bind(aid);
    }
    query.fetch_one(pool).await.map_err(db_err)
}

/// Entry counts of the busiest [`STATS_ACTOR_LIMIT`] actors of `scope`.
async fn actor_breakdown<DB>(
    pool: &Pool<DB>,
    dialect: &StatsDialect,
    scope: Scope<'_>,
) -> JournalResult<HashMap<String, u64>>
where
    DB: Database,
    <DB as Database>::Arguments: IntoArguments<DB>,
    for<'c> &'c Pool<DB>: Executor<'c, Database = DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB> + Type<DB>,
    for<'r> String: Decode<'r, DB> + Type<DB>,
    for<'a> &'a str: ColumnIndex<<DB as Database>::Row>,
{
    let [tenant_param, namespace_param, _] = dialect.params;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT actor_id, COUNT(*) as count FROM journal_entries \
         WHERE tenant_id = {tenant_param} AND namespace = {namespace_param} \
         GROUP BY actor_id ORDER BY count DESC, actor_id LIMIT {STATS_ACTOR_LIMIT}"
    )))
    .bind(scope.tenant)
    .bind(scope.namespace)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    Ok(rows
        .iter()
        .map(|row| {
            (
                row.get::<String, _>("actor_id"),
                row.get::<i64, _>("count") as u64,
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sql(placeholder: char, active: &'static str) -> ReminderSql {
        ReminderSql::new(ReminderDialect {
            placeholder,
            active,
        })
    }

    #[test]
    fn reminder_statements_follow_the_dialect_and_share_one_shape() {
        let (lite, pg) = (sql('?', "1"), sql('$', "TRUE"));
        assert!(
            lite.claim.contains("next_fire_time_seconds = ?8")
                && lite.claim.contains("is_active = 1")
        );
        assert!(
            pg.claim.contains("next_fire_time_seconds = $8")
                && pg.claim.contains("is_active = TRUE")
        );
        for (statement, placeholder) in [(&lite, '?'), (&pg, '$')] {
            assert!(
                statement.due.contains(&format!(
                    "(next_fire_time_seconds, next_fire_time_nanos) <= ({placeholder}1, {placeholder}2)"
                )),
                "the due scan uses a row comparison the index can serve"
            );
            assert!(
                statement.delete_if_matches.contains("is_active ="),
                "only active reminders are leased"
            );
            assert!(statement.update_if_matches.contains("is_active ="));
            let conflict = &statement.upsert[statement.upsert.find("DO UPDATE SET").unwrap()..];
            assert!(
                !conflict.contains("created_at"),
                "an upsert keeps created_at"
            );
            assert!(conflict.contains("updated_at = excluded.updated_at"));
        }
    }

    const COLUMNS: &str = "tenant_id, namespace, actor_id, reminder_name, interval_seconds, \
        interval_nanos, first_fire_time_seconds, first_fire_time_nanos, callback_data, \
        max_occurrences, last_fired_seconds, last_fired_nanos, next_fire_time_seconds, \
        next_fire_time_nanos, fire_count, delivery_attempts, is_active";

    const CONFLICT: &str = "interval_seconds = excluded.interval_seconds, \
        interval_nanos = excluded.interval_nanos, \
        first_fire_time_seconds = excluded.first_fire_time_seconds, \
        first_fire_time_nanos = excluded.first_fire_time_nanos, \
        callback_data = excluded.callback_data, max_occurrences = excluded.max_occurrences, \
        last_fired_seconds = excluded.last_fired_seconds, \
        last_fired_nanos = excluded.last_fired_nanos, \
        next_fire_time_seconds = excluded.next_fire_time_seconds, \
        next_fire_time_nanos = excluded.next_fire_time_nanos, \
        fire_count = excluded.fire_count, delivery_attempts = excluded.delivery_attempts, \
        is_active = excluded.is_active, updated_at = excluded.updated_at";

    /// Pins every statement byte for byte: placeholder numbering is the bind order of the
    /// callers, so any drift must fail here rather than at a database.
    #[test]
    fn sqlite_reminder_statements_are_pinned() {
        let s = sql('?', "1");
        let sets = "interval_seconds = ?5, interval_nanos = ?6, first_fire_time_seconds = ?7, \
            first_fire_time_nanos = ?8, callback_data = ?9, max_occurrences = ?10, \
            last_fired_seconds = ?11, last_fired_nanos = ?12, next_fire_time_seconds = ?13, \
            next_fire_time_nanos = ?14, fire_count = ?15, delivery_attempts = ?16, \
            is_active = ?17, updated_at = ?18";
        let key = "tenant_id = ?1 AND namespace = ?2 AND actor_id = ?3 AND reminder_name = ?4";
        assert_eq!(
            s.upsert,
            format!(
                "INSERT INTO reminders ({COLUMNS}, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, \
                 ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19) \
                 ON CONFLICT (tenant_id, namespace, actor_id, reminder_name) DO UPDATE SET {CONFLICT}"
            )
        );
        assert_eq!(s.update, format!("UPDATE reminders SET {sets} WHERE {key}"));
        assert_eq!(
            s.update_if_matches,
            format!(
                "UPDATE reminders SET {sets} WHERE {key} AND is_active = 1 \
                 AND next_fire_time_seconds = ?19 AND next_fire_time_nanos = ?20"
            )
        );
        assert_eq!(
            s.claim,
            format!(
                "UPDATE reminders SET next_fire_time_seconds = ?5, next_fire_time_nanos = ?6, \
                 delivery_attempts = delivery_attempts + 1, updated_at = ?7 WHERE {key} AND is_active = 1 \
                 AND next_fire_time_seconds = ?8 AND next_fire_time_nanos = ?9"
            )
        );
        assert_eq!(s.delete, format!("DELETE FROM reminders WHERE {key}"));
        assert_eq!(
            s.delete_if_matches,
            format!(
                "DELETE FROM reminders WHERE {key} AND is_active = 1 \
                 AND next_fire_time_seconds = ?5 AND next_fire_time_nanos = ?6"
            )
        );
        assert_eq!(
            s.load_active,
            format!(
                "SELECT {COLUMNS} FROM reminders \
                 WHERE tenant_id = ?1 AND namespace = ?2 AND actor_id = ?3 AND is_active = 1"
            )
        );
        assert_eq!(
            s.due,
            format!(
                "SELECT {COLUMNS} FROM reminders WHERE is_active = 1 \
                 AND (next_fire_time_seconds, next_fire_time_nanos) <= (?1, ?2) \
                 ORDER BY next_fire_time_seconds ASC, next_fire_time_nanos ASC LIMIT ?3"
            )
        );
    }

    /// See [`sqlite_reminder_statements_are_pinned`]; PostgreSQL numbers placeholders `$n`.
    #[test]
    fn postgres_reminder_statements_are_pinned() {
        let s = sql('$', "TRUE");
        let sets = "interval_seconds = $5, interval_nanos = $6, first_fire_time_seconds = $7, \
            first_fire_time_nanos = $8, callback_data = $9, max_occurrences = $10, \
            last_fired_seconds = $11, last_fired_nanos = $12, next_fire_time_seconds = $13, \
            next_fire_time_nanos = $14, fire_count = $15, delivery_attempts = $16, \
            is_active = $17, updated_at = $18";
        let key = "tenant_id = $1 AND namespace = $2 AND actor_id = $3 AND reminder_name = $4";
        assert_eq!(
            s.upsert,
            format!(
                "INSERT INTO reminders ({COLUMNS}, created_at, updated_at) VALUES ($1, $2, $3, $4, \
                 $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19) \
                 ON CONFLICT (tenant_id, namespace, actor_id, reminder_name) DO UPDATE SET {CONFLICT}"
            )
        );
        assert_eq!(s.update, format!("UPDATE reminders SET {sets} WHERE {key}"));
        assert_eq!(
            s.update_if_matches,
            format!(
                "UPDATE reminders SET {sets} WHERE {key} AND is_active = TRUE \
                 AND next_fire_time_seconds = $19 AND next_fire_time_nanos = $20"
            )
        );
        assert_eq!(
            s.claim,
            format!(
                "UPDATE reminders SET next_fire_time_seconds = $5, next_fire_time_nanos = $6, \
                 delivery_attempts = delivery_attempts + 1, updated_at = $7 WHERE {key} AND is_active = TRUE \
                 AND next_fire_time_seconds = $8 AND next_fire_time_nanos = $9"
            )
        );
        assert_eq!(s.delete, format!("DELETE FROM reminders WHERE {key}"));
        assert_eq!(
            s.delete_if_matches,
            format!(
                "DELETE FROM reminders WHERE {key} AND is_active = TRUE \
                 AND next_fire_time_seconds = $5 AND next_fire_time_nanos = $6"
            )
        );
        assert_eq!(
            s.load_active,
            format!(
                "SELECT {COLUMNS} FROM reminders \
                 WHERE tenant_id = $1 AND namespace = $2 AND actor_id = $3 AND is_active = TRUE"
            )
        );
        assert_eq!(
            s.due,
            format!(
                "SELECT {COLUMNS} FROM reminders WHERE is_active = TRUE \
                 AND (next_fire_time_seconds, next_fire_time_nanos) <= ($1, $2) \
                 ORDER BY next_fire_time_seconds ASC, next_fire_time_nanos ASC LIMIT $3"
            )
        );
    }

    fn lost_race() -> AppendError {
        AppendError {
            error: JournalError::SequenceConflict {
                actor_id: "a".to_string(),
                sequence: 0,
            },
            retryable: true,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn lost_sequence_races_are_retried_with_backoff_until_one_wins() {
        let calls = AtomicUsize::new(0);
        let won = retrying(|| async {
            if calls.fetch_add(1, Ordering::SeqCst) + 1 < ALLOCATION_ATTEMPTS {
                Err(lost_race())
            } else {
                Ok(7)
            }
        })
        .await;
        assert_eq!(won.unwrap(), 7);
        assert_eq!(calls.load(Ordering::SeqCst), ALLOCATION_ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_attempts_report_the_sequence_conflict() {
        let calls = AtomicUsize::new(0);
        let lost: JournalResult<u64> = retrying(|| async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(lost_race())
        })
        .await;
        assert!(matches!(lost, Err(JournalError::SequenceConflict { .. })));
        assert_eq!(calls.load(Ordering::SeqCst), ALLOCATION_ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn other_failures_are_not_retried() {
        let calls = AtomicUsize::new(0);
        let failed: JournalResult<u64> = retrying(|| async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(AppendError::encoding(JournalError::Serialization(
                "bad".to_string(),
            )))
        })
        .await;
        assert!(matches!(failed, Err(JournalError::Serialization(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
