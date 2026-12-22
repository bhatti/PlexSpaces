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

//! SQL tuple storage (SQLite and PostgreSQL), scoped by tenant and namespace.
//!
//! ## Purpose
//! Persists tuples in the shared `tuples` table. Every statement filters on `tenant_id` and
//! `namespace`, so spaces that share one database never see each other's tuples.
//!
//! ## Schema
//! Created by the unified migrations (`db/migrations`), which [`SqlStorage::new_sqlite`] also
//! applies to the database it opens.
//!
//! ```sql
//! CREATE TABLE tuples (
//!     id TEXT PRIMARY KEY,
//!     tuple_data TEXT NOT NULL,   -- JSON encoded
//!     created_at TEXT NOT NULL,   -- RFC 3339, UTC
//!     expires_at TEXT,            -- RFC 3339, UTC
//!     renewable BOOLEAN NOT NULL,
//!     tenant_id TEXT NOT NULL,
//!     namespace TEXT NOT NULL
//! );
//! ```
//!
//! ## Behavior
//! - **Take** claims each tuple with a single-row `DELETE`; only the caller whose delete affects
//!   the row receives the tuple, so concurrent takers never get the same one.
//! - **Read/Take** stream the scope's non-expired rows and match patterns in Rust, stopping as
//!   soon as the caller has what it needs (`take` stops at its limit, `exists` at the first match).
//! - **Renew** extends the lease in both the `expires_at` column and the JSON tuple, and only for
//!   a tuple that has not expired.
//! - **Blocking** operations poll with exponential backoff.

use super::{poll_for_tuples, TupleSpaceStorage, WatchEventMessage};
use crate::{Pattern, Tuple, TupleSpaceError};
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use futures::TryStreamExt;
use plexspaces_db::{on_pool, SqlPool};
use plexspaces_proto::tuplespace::v1::StorageStats;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::Row;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

/// Connections of a file-backed SQLite pool: WAL lets readers run beside the single writer.
const SQLITE_FILE_POOL_SIZE: u32 = 4;

/// SQLite connection settings; the pool settings (WAL, cache, busy timeout) are owned by
/// `plexspaces_db`.
#[derive(Debug, Clone)]
pub struct SqliteConfig {
    /// Path to the SQLite database file (use `:memory:` for in-memory)
    pub database_path: String,
}

/// PostgreSQL connection settings.
#[derive(Debug, Clone)]
pub struct PostgresConfig {
    /// PostgreSQL connection string
    pub connection_string: String,
    /// Connection pool size
    pub pool_size: u32,
}

/// A tuple row after decoding.
struct StoredTuple {
    id: String,
    tuple: Tuple,
}

/// A tuple prepared for insertion.
struct NewRow {
    id: String,
    data: String,
    created_at: String,
    expires_at: Option<String>,
    renewable: bool,
}

/// Kind of storage operation, for the per-kind counters.
#[derive(Debug, Clone, Copy)]
enum Operation {
    Read,
    Write,
    Take,
}

/// Operation counters (lock-free).
#[derive(Debug, Default)]
struct SqlOperationStats {
    total_operations: AtomicU64,
    read_operations: AtomicU64,
    write_operations: AtomicU64,
    take_operations: AtomicU64,
    total_latency_us: AtomicU64,
}

/// SQL-backed tuple storage for one tenant and namespace.
///
/// Create a root with [`SqlStorage::new_sqlite`] or [`SqlStorage::new_postgres`], then call
/// [`TupleSpaceStorage::scoped`] for each tenant and namespace. Scoped views share the pool.
#[derive(Clone)]
pub struct SqlStorage {
    pool: SqlPool,
    tenant_id: String,
    namespace: String,
    stats: Arc<SqlOperationStats>,
}

fn db_err(context: &str) -> impl Fn(sqlx::Error) -> TupleSpaceError + '_ {
    move |e| TupleSpaceError::BackendError(format!("{context}: {e}"))
}

/// Timestamps are fixed-width UTC so text comparison orders them correctly.
fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

impl SqlStorage {
    /// Connects to PostgreSQL; the node has already applied the unified migrations.
    pub async fn new_postgres(config: PostgresConfig) -> Result<Self, TupleSpaceError> {
        let pool = SqlPool::connect_postgres(&config.connection_string, config.pool_size)
            .await
            .map_err(|e| TupleSpaceError::ConnectionError(e.to_string()))?;
        Ok(Self::root(pool))
    }

    /// Opens (creating if needed) a SQLite database and applies the unified migrations.
    pub async fn new_sqlite(config: SqliteConfig) -> Result<Self, TupleSpaceError> {
        let in_memory = config.database_path == ":memory:";
        let url = if in_memory {
            "sqlite::memory:".to_string()
        } else {
            format!("sqlite:{}", config.database_path)
        };
        let options = SqliteConnectOptions::from_str(&url)
            .map_err(|e| TupleSpaceError::InvalidConfiguration(format!("SQLite path: {e}")))?;
        // File databases get a small pool; the opener keeps an in-memory one to one connection.
        let pool = SqlPool::open_sqlite_with(options, SQLITE_FILE_POOL_SIZE)
            .await
            .map_err(|e| {
                TupleSpaceError::ConnectionError(format!("SQLite connection failed: {e}"))
            })?;
        Ok(Self::root(pool))
    }

    fn root(pool: SqlPool) -> Self {
        Self {
            pool,
            tenant_id: String::new(),
            namespace: String::new(),
            stats: Arc::new(SqlOperationStats::default()),
        }
    }

    /// Statement text for the active database; templates are written with `?` placeholders.
    fn sql(&self, template: &str) -> String {
        self.pool.sql(template)
    }

    fn record_operation(&self, op: Operation, started: std::time::Instant) {
        self.stats.total_operations.fetch_add(1, Relaxed);
        self.stats
            .total_latency_us
            .fetch_add(started.elapsed().as_micros() as u64, Relaxed);
        match op {
            Operation::Read => &self.stats.read_operations,
            Operation::Write => &self.stats.write_operations,
            Operation::Take => &self.stats.take_operations,
        }
        .fetch_add(1, Relaxed);
    }

    fn new_row(tuple: &Tuple) -> Result<NewRow, TupleSpaceError> {
        let (expires_at, renewable) = tuple.lease().map_or((None, false), |l| {
            (Some(timestamp(l.expires_at())), l.is_renewable())
        });
        Ok(NewRow {
            id: ulid::Ulid::new().to_string(),
            data: serde_json::to_string(tuple).map_err(|e| {
                TupleSpaceError::SerializationError(format!("Serialization failed: {e}"))
            })?,
            created_at: timestamp(Utc::now()),
            expires_at,
            renewable,
        })
    }

    fn insert_sql(&self) -> String {
        self.sql(
            "INSERT INTO tuples (id, tuple_data, created_at, expires_at, renewable, tenant_id, namespace) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
    }

    /// Streams the non-expired tuples of this scope that match `pattern`, oldest first, to
    /// `visit` until it returns `false`. Rows are fetched and decoded one at a time, so a caller
    /// that stops early never reads (or parses) the rest.
    async fn scan_each(
        &self,
        pattern: &Pattern,
        mut visit: impl FnMut(StoredTuple) -> bool + Send,
    ) -> Result<(), TupleSpaceError> {
        let sql = self.sql(
            "SELECT id, tuple_data FROM tuples \
             WHERE tenant_id = ? AND namespace = ? AND (expires_at IS NULL OR expires_at > ?) \
             ORDER BY created_at, id",
        );
        let now = timestamp(Utc::now());
        on_pool!(&self.pool, pool => {
            let mut rows = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&self.tenant_id)
                .bind(&self.namespace)
                .bind(&now)
                .fetch(pool);
            while let Some(row) = rows.try_next().await.map_err(db_err("Query failed"))? {
                let id: String = row.try_get("id").map_err(db_err("Failed to get id"))?;
                let data: String = row
                    .try_get("tuple_data")
                    .map_err(db_err("Failed to get tuple_data"))?;
                let tuple: Tuple = serde_json::from_str(&data).map_err(|e| {
                    TupleSpaceError::SerializationError(format!("Deserialization failed: {e}"))
                })?;
                if tuple.matches(pattern) && !visit(StoredTuple { id, tuple }) {
                    break;
                }
            }
            Ok(())
        })
    }

    /// The first `limit` non-expired tuples in this scope that match `pattern`, oldest first.
    async fn scan(
        &self,
        pattern: &Pattern,
        limit: usize,
    ) -> Result<Vec<StoredTuple>, TupleSpaceError> {
        let mut matching = Vec::new();
        if limit == 0 {
            return Ok(matching);
        }
        self.scan_each(pattern, |stored| {
            matching.push(stored);
            matching.len() < limit
        })
        .await?;
        Ok(matching)
    }

    async fn read_now(&self, pattern: &Pattern) -> Result<Vec<Tuple>, TupleSpaceError> {
        Ok(self
            .scan(pattern, usize::MAX)
            .await?
            .into_iter()
            .map(|s| s.tuple)
            .collect())
    }

    /// Removes up to `limit` matching tuples, each claimed by its own `DELETE`.
    ///
    /// Candidates are read before any delete runs (a stream would hold the only connection of an
    /// in-memory pool). A candidate another taker deleted first is skipped and the scan repeats
    /// for the shortfall; the repeat sees only rows that are still there, so it ends.
    async fn claim(&self, pattern: &Pattern, limit: usize) -> Result<Vec<Tuple>, TupleSpaceError> {
        let delete: Arc<str> = self
            .sql("DELETE FROM tuples WHERE id = ? AND tenant_id = ? AND namespace = ?")
            .into();
        let mut claimed = Vec::new();
        while claimed.len() < limit {
            let candidates = self.scan(pattern, limit - claimed.len()).await?;
            if candidates.is_empty() {
                break;
            }
            for candidate in candidates {
                let removed = on_pool!(&self.pool, pool => sqlx::query(sqlx::AssertSqlSafe(Arc::clone(&delete)))
                    .bind(&candidate.id)
                    .bind(&self.tenant_id)
                    .bind(&self.namespace)
                    .execute(pool)
                    .await
                    .map(|r| r.rows_affected()))
                .map_err(db_err("Delete failed"))?;
                if removed == 1 {
                    claimed.push(candidate.tuple);
                }
            }
        }
        Ok(claimed)
    }
}

#[async_trait]
impl TupleSpaceStorage for SqlStorage {
    fn scoped(&self, tenant: &str, namespace: &str) -> Arc<dyn TupleSpaceStorage> {
        Arc::new(Self {
            pool: self.pool.clone(),
            tenant_id: tenant.to_string(),
            namespace: namespace.to_string(),
            stats: Arc::new(SqlOperationStats::default()),
        })
    }

    async fn write(&self, tuple: Tuple) -> Result<String, TupleSpaceError> {
        let started = std::time::Instant::now();
        let row = Self::new_row(&tuple)?;
        let sql = self.insert_sql();
        on_pool!(&self.pool, pool => sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&row.id)
            .bind(&row.data)
            .bind(&row.created_at)
            .bind(&row.expires_at)
            .bind(row.renewable)
            .bind(&self.tenant_id)
            .bind(&self.namespace)
            .execute(pool)
            .await
            .map(|_| ()))
        .map_err(db_err("Insert failed"))?;
        self.record_operation(Operation::Write, started);
        Ok(row.id)
    }

    async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<Vec<String>, TupleSpaceError> {
        let rows = tuples
            .iter()
            .map(Self::new_row)
            .collect::<Result<Vec<_>, _>>()?;
        let sql: Arc<str> = self.insert_sql().into();
        on_pool!(&self.pool, pool => async {
            let mut tx = pool.begin().await?;
            for row in &rows {
                sqlx::query(sqlx::AssertSqlSafe(Arc::clone(&sql)))
                    .bind(&row.id)
                    .bind(&row.data)
                    .bind(&row.created_at)
                    .bind(&row.expires_at)
                    .bind(row.renewable)
                    .bind(&self.tenant_id)
                    .bind(&self.namespace)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await
        }
        .await)
        .map_err(db_err("Batch insert failed"))?;
        Ok(rows.into_iter().map(|r| r.id).collect())
    }

    async fn read(
        &self,
        pattern: Pattern,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError> {
        let started = std::time::Instant::now();
        let found = match timeout {
            None => self.read_now(&pattern).await?,
            Some(t) => poll_for_tuples(t, || self.read_now(&pattern)).await?,
        };
        self.record_operation(Operation::Read, started);
        Ok(found)
    }

    async fn take(
        &self,
        pattern: Pattern,
        limit: usize,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError> {
        let started = std::time::Instant::now();
        let taken = match timeout {
            None => self.claim(&pattern, limit).await?,
            Some(t) => poll_for_tuples(t, || self.claim(&pattern, limit)).await?,
        };
        self.record_operation(Operation::Take, started);
        Ok(taken)
    }

    async fn count(&self, pattern: Pattern) -> Result<usize, TupleSpaceError> {
        let mut count = 0;
        self.scan_each(&pattern, |_| {
            count += 1;
            true
        })
        .await?;
        Ok(count)
    }

    async fn exists(&self, pattern: Pattern) -> Result<bool, TupleSpaceError> {
        Ok(!self.scan(&pattern, 1).await?.is_empty())
    }

    async fn renew_lease(
        &self,
        tuple_id: &str,
        new_ttl: Option<Duration>,
    ) -> Result<DateTime<Utc>, TupleSpaceError> {
        // An expired tuple is gone as far as callers are concerned, so it cannot be renewed.
        let select = self.sql(
            "SELECT tuple_data FROM tuples WHERE id = ? AND tenant_id = ? AND namespace = ? \
             AND (expires_at IS NULL OR expires_at > ?)",
        );
        let data: String = on_pool!(&self.pool, pool => {
            let row = sqlx::query(sqlx::AssertSqlSafe(select))
                .bind(tuple_id)
                .bind(&self.tenant_id)
                .bind(&self.namespace)
                .bind(timestamp(Utc::now()))
                .fetch_optional(pool)
                .await
                .map_err(db_err("Query failed"))?
                .ok_or(TupleSpaceError::NotFound)?;
            row.try_get("tuple_data").map_err(db_err("Failed to get tuple_data"))?
        });
        let tuple: Tuple = serde_json::from_str(&data).map_err(|e| {
            TupleSpaceError::SerializationError(format!("Deserialization failed: {e}"))
        })?;
        let lease = tuple.lease().ok_or_else(|| {
            TupleSpaceError::LeaseError("No lease associated with tuple".to_string())
        })?;
        if !lease.is_renewable() {
            return Err(TupleSpaceError::LeaseError(
                "Lease is not renewable".to_string(),
            ));
        }
        let extension = match new_ttl {
            Some(ttl) => chrono::Duration::milliseconds(ttl.as_millis() as i64),
            None => chrono::Duration::seconds(lease.ttl_seconds() as i64),
        };
        let mut renewed = lease.clone();
        renewed
            .renew(extension)
            .map_err(TupleSpaceError::LeaseError)?;
        let new_expiry = renewed.expires_at();
        // The JSON tuple carries the lease too: keep it in step with the `expires_at` column.
        let data = serde_json::to_string(&tuple.with_lease(renewed)).map_err(|e| {
            TupleSpaceError::SerializationError(format!("Serialization failed: {e}"))
        })?;

        let update = self.sql(
            "UPDATE tuples SET tuple_data = ?, expires_at = ? \
             WHERE id = ? AND tenant_id = ? AND namespace = ? \
             AND (expires_at IS NULL OR expires_at > ?)",
        );
        let updated = on_pool!(&self.pool, pool => sqlx::query(sqlx::AssertSqlSafe(update))
            .bind(&data)
            .bind(timestamp(new_expiry))
            .bind(tuple_id)
            .bind(&self.tenant_id)
            .bind(&self.namespace)
            .bind(timestamp(Utc::now()))
            .execute(pool)
            .await
            .map(|r| r.rows_affected()))
        .map_err(db_err("Update failed"))?;
        // The tuple was taken or expired between the read and the update.
        if updated != 1 {
            return Err(TupleSpaceError::NotFound);
        }
        Ok(new_expiry)
    }

    async fn clear(&self) -> Result<(), TupleSpaceError> {
        let sql = self.sql("DELETE FROM tuples WHERE tenant_id = ? AND namespace = ?");
        on_pool!(&self.pool, pool => sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&self.tenant_id)
            .bind(&self.namespace)
            .execute(pool)
            .await
            .map(|_| ()))
        .map_err(db_err("Clear failed"))
    }

    async fn stats(&self) -> Result<StorageStats, TupleSpaceError> {
        let now = timestamp(Utc::now());
        let purge = self.sql(
            "DELETE FROM tuples WHERE tenant_id = ? AND namespace = ? \
             AND expires_at IS NOT NULL AND expires_at <= ?",
        );
        on_pool!(&self.pool, pool => sqlx::query(sqlx::AssertSqlSafe(purge))
            .bind(&self.tenant_id)
            .bind(&self.namespace)
            .bind(&now)
            .execute(pool)
            .await
            .map(|_| ()))
        .map_err(db_err("Cleanup failed"))?;

        let count = self.sql("SELECT COUNT(*) FROM tuples WHERE tenant_id = ? AND namespace = ?");
        let tuple_count: i64 = on_pool!(&self.pool, pool => sqlx::query(sqlx::AssertSqlSafe(count))
            .bind(&self.tenant_id)
            .bind(&self.namespace)
            .fetch_one(pool)
            .await
            .and_then(|row| row.try_get::<i64, _>(0)))
        .map_err(db_err("Count query failed"))?;

        let total_ops = self.stats.total_operations.load(Relaxed);
        let avg_latency_ms = if total_ops > 0 {
            ((self.stats.total_latency_us.load(Relaxed) as f64 / total_ops as f64) / 1000.0) as f32
        } else {
            0.0
        };
        Ok(StorageStats {
            tuple_count: tuple_count as u64,
            memory_bytes: 0,
            total_operations: total_ops,
            read_operations: self.stats.read_operations.load(Relaxed),
            write_operations: self.stats.write_operations.load(Relaxed),
            take_operations: self.stats.take_operations.load(Relaxed),
            avg_latency_ms,
        })
    }

    async fn subscribe_watch_events(
        &self,
    ) -> Result<tokio::sync::mpsc::Receiver<WatchEventMessage>, TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "SQL storage has no cross-node watch events".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::conformance;
    use super::*;
    use crate::{Lease, PatternField, TupleField};

    async fn sqlite_root() -> Arc<dyn TupleSpaceStorage> {
        let config = SqliteConfig {
            database_path: ":memory:".to_string(),
        };
        Arc::new(SqlStorage::new_sqlite(config).await.unwrap())
    }

    fn int_tuple(v: i64) -> Tuple {
        Tuple::new(vec![TupleField::Integer(v)])
    }

    fn wildcard() -> Pattern {
        Pattern::new(vec![PatternField::Wildcard])
    }

    #[tokio::test]
    async fn sqlite_scopes_are_isolated() {
        conformance::scopes_are_isolated(sqlite_root().await).await;
    }

    #[tokio::test]
    async fn sqlite_clear_is_scoped() {
        conformance::clear_is_scoped(sqlite_root().await).await;
    }

    #[tokio::test]
    async fn sqlite_take_honors_limit() {
        conformance::take_honors_limit(sqlite_root().await).await;
    }

    #[tokio::test]
    async fn sqlite_concurrent_takers_claim_distinct_tuples() {
        conformance::concurrent_takers_claim_distinct_tuples(sqlite_root().await).await;
    }

    #[tokio::test]
    async fn sqlite_basic_operations() {
        conformance::basic_operations(sqlite_root().await).await;
    }

    #[tokio::test]
    async fn sqlite_blocking_take_waits_for_a_tuple() {
        conformance::blocking_take_waits_for_a_tuple(sqlite_root().await).await;
    }

    #[tokio::test]
    async fn pattern_matching_filters_results() {
        let space = sqlite_root().await.scoped("t", "n");
        space
            .write(Tuple::new(vec![
                TupleField::String("job".into()),
                TupleField::Integer(1),
            ]))
            .await
            .unwrap();
        space
            .write(Tuple::new(vec![
                TupleField::String("log".into()),
                TupleField::Integer(2),
            ]))
            .await
            .unwrap();

        let jobs = Pattern::new(vec![
            PatternField::Exact(TupleField::String("job".into())),
            PatternField::Wildcard,
        ]);
        assert_eq!(space.read(jobs, None).await.unwrap().len(), 1);
        assert_eq!(
            space.count(wildcard()).await.unwrap(),
            0,
            "arity must match"
        );
    }

    #[tokio::test]
    async fn stats_count_operations() {
        let space = sqlite_root().await.scoped("t", "n");
        space.write(int_tuple(1)).await.unwrap();
        space
            .read(Pattern::new(vec![PatternField::Wildcard]), None)
            .await
            .unwrap();
        space
            .take(Pattern::new(vec![PatternField::Wildcard]), 1, None)
            .await
            .unwrap();

        let stats = space.stats().await.unwrap();
        assert_eq!(
            (
                stats.write_operations,
                stats.read_operations,
                stats.take_operations
            ),
            (1, 1, 1)
        );
        assert_eq!(stats.tuple_count, 0);
    }

    #[tokio::test]
    async fn expired_tuples_are_invisible() {
        let space = sqlite_root().await.scoped("t", "n");
        space
            .write(int_tuple(1).with_lease(Lease::new(chrono::Duration::milliseconds(-1))))
            .await
            .unwrap();
        space.write(int_tuple(2)).await.unwrap();

        let visible = space.read(wildcard(), None).await.unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(
            space.stats().await.unwrap().tuple_count,
            1,
            "stats purge expired rows"
        );
    }

    #[tokio::test]
    async fn renew_lease_extends_expiry() {
        let space = sqlite_root().await.scoped("t", "n");
        let lease = Lease::new(chrono::Duration::seconds(60)).renewable();
        let before = lease.expires_at();
        let id = space.write(int_tuple(1).with_lease(lease)).await.unwrap();

        let renewed = space
            .renew_lease(&id, Some(Duration::from_secs(3600)))
            .await
            .unwrap();

        assert!(renewed > before);
    }

    #[tokio::test]
    async fn renew_lease_rejects_non_renewable_and_missing() {
        let space = sqlite_root().await.scoped("t", "n");
        let id = space
            .write(int_tuple(1).with_lease(Lease::new(chrono::Duration::seconds(60))))
            .await
            .unwrap();

        assert!(matches!(
            space.renew_lease(&id, None).await,
            Err(TupleSpaceError::LeaseError(_))
        ));
        assert!(matches!(
            space.renew_lease("missing", None).await,
            Err(TupleSpaceError::NotFound)
        ));
    }

    #[tokio::test]
    async fn renew_lease_cannot_reach_another_scope() {
        let root = sqlite_root().await;
        let owner = root.scoped("owner", "n");
        let other = root.scoped("other", "n");
        let id = owner
            .write(int_tuple(1).with_lease(Lease::new(chrono::Duration::seconds(60)).renewable()))
            .await
            .unwrap();

        assert!(matches!(
            other.renew_lease(&id, None).await,
            Err(TupleSpaceError::NotFound)
        ));
    }

    #[tokio::test]
    async fn blocking_read_returns_when_a_tuple_arrives() {
        let space = sqlite_root().await.scoped("t", "n");
        let reader = {
            let space = Arc::clone(&space);
            tokio::spawn(async move { space.read(wildcard(), Some(Duration::from_secs(5))).await })
        };
        tokio::task::yield_now().await;
        space.write(int_tuple(7)).await.unwrap();

        let found = reader.await.unwrap().unwrap();
        assert_eq!(found.len(), 1);
    }

    #[tokio::test]
    async fn blocking_take_returns_when_a_tuple_arrives() {
        let space = sqlite_root().await.scoped("t", "n");
        let taker = {
            let space = Arc::clone(&space);
            tokio::spawn(async move {
                space
                    .take(wildcard(), 1, Some(Duration::from_secs(5)))
                    .await
            })
        };
        tokio::task::yield_now().await;
        space.write(int_tuple(7)).await.unwrap();

        assert_eq!(taker.await.unwrap().unwrap().len(), 1);
        assert_eq!(space.count(wildcard()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn blocking_read_times_out_empty() {
        let space = sqlite_root().await.scoped("t", "n");
        // Pause only after the pool is connected: connecting needs real time.
        tokio::time::pause();
        let found = space
            .read(wildcard(), Some(Duration::from_secs(30)))
            .await
            .unwrap();
        assert!(found.is_empty());
    }

    #[tokio::test]
    async fn renew_lease_rejects_an_expired_tuple() {
        let space = sqlite_root().await.scoped("t", "n");
        let expired = Lease::new(chrono::Duration::milliseconds(-1)).renewable();
        let id = space.write(int_tuple(1).with_lease(expired)).await.unwrap();

        assert!(matches!(
            space.renew_lease(&id, Some(Duration::from_secs(60))).await,
            Err(TupleSpaceError::NotFound)
        ));
        assert_eq!(
            space.count(wildcard()).await.unwrap(),
            0,
            "it stays expired"
        );
    }

    #[tokio::test]
    async fn renew_lease_requires_a_lease() {
        let space = sqlite_root().await.scoped("t", "n");
        let id = space.write(int_tuple(1)).await.unwrap();
        assert!(matches!(
            space.renew_lease(&id, None).await,
            Err(TupleSpaceError::LeaseError(_))
        ));
    }

    #[tokio::test]
    async fn renew_lease_updates_the_tuple_and_the_expiry_column_together() {
        let root = SqlStorage::new_sqlite(SqliteConfig {
            database_path: ":memory:".to_string(),
        })
        .await
        .unwrap();
        let space = root.scoped("t", "n");
        let id = space
            .write(int_tuple(1).with_lease(Lease::new(chrono::Duration::seconds(60)).renewable()))
            .await
            .unwrap();

        let renewed = space
            .renew_lease(&id, Some(Duration::from_secs(3600)))
            .await
            .unwrap();

        let tuples = space.read(wildcard(), None).await.unwrap();
        let lease = tuples[0].lease().expect("lease is kept");
        assert_eq!(
            lease.expires_at(),
            renewed,
            "JSON lease matches the returned expiry"
        );
        assert!(lease.is_renewable());
        let sql = root.sql("SELECT expires_at FROM tuples WHERE id = ?");
        let stored: String = on_pool!(&root.pool, pool => sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap());
        assert_eq!(
            stored,
            timestamp(renewed),
            "column matches the returned expiry"
        );
    }

    #[tokio::test]
    async fn take_and_exists_stop_at_what_they_need() {
        let space = sqlite_root().await.scoped("t", "n");
        for v in 0..5 {
            space.write(int_tuple(v)).await.unwrap();
        }
        assert!(space.exists(wildcard()).await.unwrap());
        assert_eq!(space.count(wildcard()).await.unwrap(), 5);
        assert_eq!(space.take(wildcard(), 2, None).await.unwrap().len(), 2);
        assert_eq!(space.take(wildcard(), 0, None).await.unwrap().len(), 0);
        assert_eq!(space.count(wildcard()).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn file_database_concurrent_takers_claim_distinct_tuples() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tuples.db").to_string_lossy().to_string();
        let root = SqlStorage::new_sqlite(SqliteConfig {
            database_path: path,
        })
        .await
        .unwrap();
        conformance::concurrent_takers_claim_distinct_tuples(Arc::new(root)).await;
    }

    #[tokio::test]
    async fn file_database_persists_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tuples.db").to_string_lossy().to_string();
        let open = || {
            SqlStorage::new_sqlite(SqliteConfig {
                database_path: path.clone(),
            })
        };

        open()
            .await
            .unwrap()
            .scoped("t", "n")
            .write(int_tuple(5))
            .await
            .unwrap();

        let reopened = open().await.unwrap().scoped("t", "n");
        assert_eq!(reopened.count(wildcard()).await.unwrap(), 1);
    }

    /// PostgreSQL tests need a server with the tuples table, e.g.
    /// `PLEXSPACES_TEST_POSTGRES_URL=postgres://user:pass@localhost/db cargo test -- --ignored`.
    async fn postgres_root() -> Arc<dyn TupleSpaceStorage> {
        let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
            .expect("PLEXSPACES_TEST_POSTGRES_URL must be set");
        plexspaces_db::run_migrations(&url).await.unwrap();
        Arc::new(
            SqlStorage::new_postgres(PostgresConfig {
                connection_string: url,
                pool_size: 5,
            })
            .await
            .unwrap(),
        )
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn postgres_conforms() {
        let root = postgres_root().await;
        conformance::scopes_are_isolated(Arc::clone(&root)).await;
        conformance::clear_is_scoped(Arc::clone(&root)).await;
        conformance::take_honors_limit(Arc::clone(&root)).await;
        conformance::concurrent_takers_claim_distinct_tuples(Arc::clone(&root)).await;
        conformance::basic_operations(Arc::clone(&root)).await;
        conformance::blocking_take_waits_for_a_tuple(root).await;
    }
}
