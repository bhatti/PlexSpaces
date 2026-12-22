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

//! One SQLite/PostgreSQL pool for the stores that write each statement once (key-value, locks,
//! channel, tuple space).
//!
//! Statements are written with `?` placeholders; [`on_pool!`] runs a body against whichever pool is
//! active, and a few helpers cover the column types that differ (timestamps, booleans, row
//! claiming). [`SqlPool::from_sqlite`] and [`SqlPool::from_postgres`] apply the unified migrations
//! (idempotent); [`SqlPool::connect_postgres`] assumes the node already migrated.

use crate::{migrate_postgres, migrate_sqlite};
use plexspaces_common::numbered_placeholders;
use sqlx::postgres::PgPoolOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{PgPool, SqlitePool};
use std::fmt;
use std::str::FromStr;

/// Error opening or migrating a [`SqlPool`].
#[derive(Debug)]
pub struct PoolError(pub String);

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PoolError {}

/// Connection pool of either supported database.
#[derive(Clone)]
pub enum SqlPool {
    /// PostgreSQL pool.
    Postgres(PgPool),
    /// SQLite pool.
    Sqlite(SqlitePool),
}

/// Runs the same body against whichever pool of `$pool_ref` (a `&SqlPool`) is active, binding
/// it as `$pool`, so every operation is written once.
///
/// ```ignore
/// let rows = plexspaces_db::on_pool!(&self.pool, pool => query.fetch_all(pool).await)?;
/// ```
#[macro_export]
macro_rules! on_pool {
    ($pool_ref:expr, $pool:ident => $body:expr) => {
        match $pool_ref {
            $crate::SqlPool::Postgres($pool) => $body,
            $crate::SqlPool::Sqlite($pool) => $body,
        }
    };
}

/// How long a SQLite connection waits for another connection's lock before failing with
/// `SQLITE_BUSY`.
///
/// A node opens several pools on one database file while it starts (key-value store, journal,
/// channels, object registry), and each switches the file to WAL and migrates, so they contend
/// for the write lock. A short timeout turned that contention into a fatal startup error.
pub const SQLITE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Connection attempts when another connection holds the file.
const MAX_BUSY_CONNECT_ATTEMPTS: u32 = 20;

/// Opens the pool, retrying while the database file is busy.
///
/// Switching a file to WAL needs a lock that SQLite's busy handler does not wait for, so
/// connections opened at the same moment (a node's stores at startup) can fail with
/// `SQLITE_BUSY` even with a busy timeout. A retry finds the file already in WAL mode.
async fn connect_retrying_busy(
    options: SqliteConnectOptions,
    max_connections: u32,
) -> Result<SqlitePool, PoolError> {
    let mut attempt = 0;
    loop {
        let mut pool_options = SqlitePoolOptions::new().max_connections(max_connections);
        if max_connections == 1 {
            // The only connection must never be recycled: an in-memory database lives and
            // dies with it, and a recycled connection would reopen the file mid-flight.
            pool_options = pool_options.idle_timeout(None).max_lifetime(None);
        }
        match pool_options.connect_with(options.clone()).await {
            Ok(pool) => return Ok(pool),
            Err(e) if attempt < MAX_BUSY_CONNECT_ATTEMPTS && is_busy(&e) => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(25 * u64::from(attempt))).await;
            }
            Err(e) => return Err(PoolError(format!("failed to connect to SQLite: {e}"))),
        }
    }
}

/// Whether `error` is `SQLITE_BUSY` (5) or `SQLITE_LOCKED` (6), or one of their extended codes.
fn is_busy(error: &sqlx::Error) -> bool {
    is_busy_code(error.as_database_error().and_then(|e| e.code()).as_deref())
}

/// Whether a SQLite result code, as sqlx reports it (decimal text), is a busy or locked code.
/// Extended codes (`SQLITE_BUSY_RECOVERY`, `SQLITE_LOCKED_SHAREDCACHE`, ...) carry the primary
/// code in their low byte.
fn is_busy_code(code: Option<&str>) -> bool {
    const SQLITE_BUSY: i32 = 5;
    const SQLITE_LOCKED: i32 = 6;
    code.and_then(|c| c.parse::<i32>().ok())
        .is_some_and(|c| matches!(c & 0xff, SQLITE_BUSY | SQLITE_LOCKED))
}

/// Whether `options` name a `:memory:` database, where every connection is its own database.
/// Callers that decide on pool size or migration for an in-memory database use this one test.
pub fn is_in_memory(options: &SqliteConnectOptions) -> bool {
    // Decision: read sqlx's own flag. sqlx exposes no getter, and `to_url_lossy` panics for the
    // names it generates for `sqlite::memory:` (`file:sqlx-in-memory-N` parses as host:port), so
    // the flag is read from the derived `Debug` output; the `is_in_memory_*` tests fail loudly if
    // an upgrade changes it. A bare `SqliteConnectOptions::new()` names the file `:memory:`
    // without the flag, and also dies with its connection.
    format!("{options:?}").contains("in_memory: true") || is_memory_filename(options.get_filename())
}

/// Second signal, independent of sqlx's `Debug` format: the names sqlx gives an in-memory
/// database (`:memory:`, or `file:sqlx-in-memory-N` for `sqlite::memory:`).
fn is_memory_filename(filename: &std::path::Path) -> bool {
    let name = filename.to_string_lossy();
    name == ":memory:" || name.starts_with("file:sqlx-in-memory-")
}

/// Opens a SQLite pool of up to `max_connections` connections with the production PRAGMAs,
/// without touching the schema, for stores that own a schema other than the unified migrations.
///
/// The PRAGMAs are connect options, so they hold for every connection the pool ever opens.
/// An in-memory database always gets exactly one connection, whatever `max_connections` says.
pub async fn connect_sqlite_pool(
    options: SqliteConnectOptions,
    max_connections: u32,
) -> Result<SqlitePool, PoolError> {
    // Production SQLite PRAGMAs (ref: micrologics.org/blog/sqlite-in-production-*).
    // Automatic checkpoint every 1000 pages (~4 MB). It is a PASSIVE checkpoint run by the
    // committing connection: it never waits for readers or writers, but it is what keeps the
    // WAL from growing for as long as the process lives (disabling it left the file growing
    // until the next restart, and `journal_size_limit` only truncates after a checkpoint).
    let max_connections = if is_in_memory(&options) {
        1
    } else {
        max_connections.max(1)
    };
    let options = options
        .create_if_missing(true)
        .pragma("journal_mode", "WAL")
        .pragma("synchronous", "NORMAL")
        .busy_timeout(SQLITE_BUSY_TIMEOUT)
        .pragma("cache_size", "-64000")
        .pragma("mmap_size", "1073741824")
        .pragma("journal_size_limit", "67108864")
        .pragma("wal_autocheckpoint", "1000");
    connect_retrying_busy(options, max_connections).await
}

/// Like [`connect_sqlite_pool`], then applies the unified migrations (idempotent).
pub async fn open_sqlite_pool_with(
    options: SqliteConnectOptions,
    max_connections: u32,
) -> Result<SqlitePool, PoolError> {
    let pool = connect_sqlite_pool(options, max_connections).await?;
    migrate_sqlite(&pool)
        .await
        .map_err(|e| PoolError(e.to_string()))?;
    Ok(pool)
}

/// Opens a single-connection SQLite pool with the production PRAGMAs and applies the unified
/// migrations, for stores that need the raw `sqlx` pool rather than a [`SqlPool`].
pub async fn open_sqlite_pool(options: SqliteConnectOptions) -> Result<SqlitePool, PoolError> {
    open_sqlite_pool_with(options, 1).await
}

impl SqlPool {
    /// Opens a SQLite database with the production PRAGMAs and applies the unified migrations.
    ///
    /// The pool has one connection, so `:memory:` databases are not split across connections.
    pub async fn open_sqlite(options: SqliteConnectOptions) -> Result<Self, PoolError> {
        Self::open_sqlite_with(options, 1).await
    }

    /// Like [`SqlPool::open_sqlite`] with up to `max_connections` connections for a file
    /// database (an in-memory database always gets one).
    pub async fn open_sqlite_with(
        options: SqliteConnectOptions,
        max_connections: u32,
    ) -> Result<Self, PoolError> {
        open_sqlite_pool_with(options, max_connections)
            .await
            .map(Self::Sqlite)
    }

    /// Like [`SqlPool::open_sqlite`] for any `sqlx` SQLite URL, e.g. `sqlite::memory:` or
    /// `sqlite:///tmp/x.db`.
    pub async fn open_sqlite_url(database_url: &str) -> Result<Self, PoolError> {
        // sqlx treats any string without a `sqlite:` prefix as a file name, so a PostgreSQL URL
        // passed by mistake would silently create a file called `postgres:`; refuse other schemes.
        if database_url.contains("://") && !database_url.starts_with("sqlite:") {
            return Err(PoolError(
                "invalid SQLite URL: unsupported scheme".to_string(),
            ));
        }
        // The URL may hold credentials, so neither it nor the parser's message is echoed.
        let options = SqliteConnectOptions::from_str(database_url)
            .map_err(|_| PoolError("invalid SQLite URL".to_string()))?;
        Self::open_sqlite(options).await
    }

    /// Adopts a SQLite pool owned by the node and applies the unified migrations (idempotent).
    pub async fn from_sqlite(pool: SqlitePool) -> Result<Self, PoolError> {
        migrate_sqlite(&pool)
            .await
            .map_err(|e| PoolError(e.to_string()))?;
        Ok(Self::Sqlite(pool))
    }

    /// Adopts a PostgreSQL pool owned by the node and applies the unified migrations
    /// (idempotent).
    pub async fn from_postgres(pool: PgPool) -> Result<Self, PoolError> {
        migrate_postgres(&pool)
            .await
            .map_err(|e| PoolError(e.to_string()))?;
        Ok(Self::Postgres(pool))
    }

    /// Connects to PostgreSQL without migrating: the node has already applied the schema.
    pub async fn connect_postgres(
        connection_string: &str,
        pool_size: u32,
    ) -> Result<Self, PoolError> {
        let pool = PgPoolOptions::new()
            .max_connections(pool_size.max(1))
            .connect(connection_string)
            .await
            .map_err(|e| PoolError(format!("failed to connect to PostgreSQL: {e}")))?;
        Ok(Self::Postgres(pool))
    }

    /// Statement text for the active database; templates are written with `?` placeholders.
    pub fn sql(&self, template: &str) -> String {
        match self {
            Self::Postgres(_) => numbered_placeholders(template),
            Self::Sqlite(_) => template.to_string(),
        }
    }

    /// Placeholder for an epoch-millisecond argument written to a timestamp column
    /// (`TIMESTAMPTZ` on PostgreSQL, integer on SQLite).
    pub fn ms_in(&self) -> &'static str {
        match self {
            Self::Postgres(_) => "TO_TIMESTAMP(CAST(? AS DOUBLE PRECISION) / 1000.0)",
            Self::Sqlite(_) => "?",
        }
    }

    /// Expression reading timestamp column `column` as epoch milliseconds.
    pub fn ms_out(&self, column: &str) -> String {
        match self {
            Self::Postgres(_) => format!("CAST(EXTRACT(EPOCH FROM {column}) * 1000 AS BIGINT)"),
            Self::Sqlite(_) => column.to_string(),
        }
    }

    /// Literal for a boolean column, so a partial-index predicate such as `dead_lettered = 0`
    /// (SQLite integer) or `= FALSE` (PostgreSQL) matches the query text the planner sees.
    pub fn bool_lit(&self, value: bool) -> &'static str {
        match (self, value) {
            (Self::Postgres(_), true) => "TRUE",
            (Self::Postgres(_), false) => "FALSE",
            (Self::Sqlite(_), true) => "1",
            (Self::Sqlite(_), false) => "0",
        }
    }

    /// Suffix for a `SELECT` that picks rows to claim: concurrent claimers skip rows another
    /// transaction has locked instead of waiting (PostgreSQL); SQLite serialises writers, so
    /// it needs none.
    pub fn skip_locked(&self) -> &'static str {
        match self {
            Self::Postgres(_) => " FOR UPDATE SKIP LOCKED",
            Self::Sqlite(_) => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn memory() -> SqlPool {
        SqlPool::open_sqlite_url("sqlite::memory:").await.unwrap()
    }

    #[test]
    fn is_in_memory_is_true_for_every_way_of_naming_a_memory_database() {
        use std::str::FromStr;
        for memory in [
            "sqlite::memory:",
            "sqlite://shared?mode=memory&cache=shared",
        ] {
            let options = SqliteConnectOptions::from_str(memory).unwrap();
            assert!(is_in_memory(&options), "{memory}");
        }
        assert!(is_in_memory(&SqliteConnectOptions::new().in_memory(true)));
        assert!(is_in_memory(
            &SqliteConnectOptions::new().filename(":memory:")
        ));
    }

    #[test]
    fn the_generated_memory_name_alone_is_enough_to_be_in_memory() {
        // The name is the second signal: it holds even if the `Debug` text changes.
        assert!(is_memory_filename(std::path::Path::new(
            "file:sqlx-in-memory-7"
        )));
        assert!(!is_memory_filename(std::path::Path::new("data.db")));
    }

    #[test]
    fn is_in_memory_is_false_for_a_file_database() {
        use std::str::FromStr;
        let options = SqliteConnectOptions::from_str("sqlite:///tmp/plexspaces-test.db").unwrap();
        assert!(!is_in_memory(&options));
        assert!(!is_in_memory(
            &SqliteConnectOptions::new().filename("data.db")
        ));
    }

    #[test]
    fn busy_detection_masks_extended_result_codes() {
        for busy in ["5", "6", "261", "262", "517", "773"] {
            assert!(is_busy_code(Some(busy)), "{busy} is a busy or locked code");
        }
        for other in ["1", "19", "2067", "1555", "not-a-number", ""] {
            assert!(!is_busy_code(Some(other)), "{other} is not busy");
        }
        assert!(!is_busy_code(None));
    }

    #[tokio::test]
    async fn invalid_sqlite_urls_are_rejected() {
        let err = SqlPool::open_sqlite_url("postgres://nope")
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("invalid SQLite URL"), "{err}");

        // The error never carries the URL: it may hold credentials.
        let err = SqlPool::open_sqlite_url("postgres://admin:hunter2@db/x")
            .await
            .err()
            .unwrap();
        assert!(!err.to_string().contains("hunter2"), "{err}");
    }

    #[tokio::test]
    async fn sqlite_pool_is_migrated_and_runs_a_statement_through_on_pool() {
        let pool = memory().await;
        let sql = pool.sql("SELECT COUNT(*) FROM channel_messages WHERE tenant_id = ?");
        let count: i64 = on_pool!(&pool, p => sqlx::query_scalar(sqlx::AssertSqlSafe(&*sql)).bind("t").fetch_one(p).await).unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn fragments_follow_the_active_database() {
        let sqlite = memory().await;
        assert_eq!(sqlite.sql("a = ? AND b = ?"), "a = ? AND b = ?");
        assert_eq!(sqlite.ms_in(), "?");
        assert_eq!(sqlite.ms_out("timestamp"), "timestamp");
        assert_eq!(sqlite.skip_locked(), "");
        assert_eq!((sqlite.bool_lit(true), sqlite.bool_lit(false)), ("1", "0"));

        let postgres = SqlPool::Postgres(
            PgPoolOptions::new()
                .connect_lazy("postgres://u@localhost/d")
                .unwrap(),
        );
        assert_eq!(postgres.sql("a = ? AND b = ?"), "a = $1 AND b = $2");
        assert!(postgres.ms_in().starts_with("TO_TIMESTAMP"));
        assert!(postgres
            .ms_out("timestamp")
            .contains("EXTRACT(EPOCH FROM timestamp)"));
        assert_eq!(postgres.skip_locked(), " FOR UPDATE SKIP LOCKED");
        assert_eq!(
            (postgres.bool_lit(true), postgres.bool_lit(false)),
            ("TRUE", "FALSE")
        );
    }

    #[tokio::test]
    async fn sqlite_pool_keeps_a_bounded_automatic_wal_checkpoint() {
        let pool = memory().await;
        let pages: i64 = on_pool!(&pool, p => sqlx::query_scalar("PRAGMA wal_autocheckpoint").fetch_one(p).await).unwrap();
        assert_eq!(pages, 1000);
    }

    /// Reads the three PRAGMAs that must hold on every pooled connection.
    async fn pragmas(conn: &mut sqlx::SqliteConnection) -> (String, i64, i64) {
        let mode = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let busy = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let checkpoint = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        (mode, busy, checkpoint)
    }

    #[tokio::test]
    async fn every_connection_of_a_file_pool_has_the_production_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new().filename(dir.path().join("multi.db"));
        let pool = open_sqlite_pool_with(options, 4).await.unwrap();
        // Hold all four at once so each is a distinct connection.
        let mut conns = Vec::new();
        for _ in 0..4 {
            conns.push(pool.acquire().await.unwrap());
        }
        let expected = (
            "wal".to_string(),
            SQLITE_BUSY_TIMEOUT.as_millis() as i64,
            1000,
        );
        for conn in &mut conns {
            assert_eq!(pragmas(conn).await, expected);
        }
    }

    #[tokio::test]
    async fn pragmas_survive_connection_recycling() {
        let dir = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new().filename(dir.path().join("recycle.db"));
        let pool = connect_sqlite_pool(options, 2).await.unwrap();
        let first = pool.acquire().await.unwrap();
        let second = pool.acquire().await.unwrap();
        // Closing the connections forces fresh ones to open on the next acquire.
        first.close().await.unwrap();
        second.close().await.unwrap();
        let mut fresh = pool.acquire().await.unwrap();
        assert_eq!(
            pragmas(&mut fresh).await.1,
            SQLITE_BUSY_TIMEOUT.as_millis() as i64
        );
    }

    #[tokio::test]
    async fn in_memory_pool_stays_a_single_connection() {
        let options = SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
        let pool = open_sqlite_pool_with(options, 8).await.unwrap();
        assert_eq!(pool.options().get_max_connections(), 1);
        // One connection means the migrated schema is visible to every later statement.
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channel_messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn connect_without_migrating_leaves_the_schema_alone() {
        let options = SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
        let pool = connect_sqlite_pool(options, 1).await.unwrap();
        let tables: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn pool_errors_display_their_message() {
        assert_eq!(PoolError("boom".into()).to_string(), "boom");
    }
}
