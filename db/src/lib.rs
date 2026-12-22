// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Unified SQLite/PostgreSQL migrations, run once per database at node start, plus the shared
//! SQLite opener and [`SqlPool`].

mod sql_pool;
pub use sql_pool::{
    connect_sqlite_pool, is_in_memory, open_sqlite_pool, open_sqlite_pool_with, PoolError, SqlPool,
    SQLITE_BUSY_TIMEOUT,
};

use std::fmt;
use std::str::FromStr;

/// Error returned when migrations fail.
#[derive(Debug)]
pub struct MigrationError(pub String);

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for MigrationError {}

/// Returns true if the connection string refers to PostgreSQL.
fn is_postgres(connection_string: &str) -> bool {
    let s = connection_string.trim();
    s.starts_with("postgresql://") || s.starts_with("postgres://")
}

/// Normalizes a SQLite path or URL into a form sqlx can connect to.
fn normalize_sqlite_url(connection_string: &str) -> String {
    let s = connection_string.trim();
    if s.is_empty() {
        return "sqlite::memory:".to_string();
    }
    if s == ":memory:" || s.eq_ignore_ascii_case("sqlite::memory:") {
        return "sqlite::memory:".to_string();
    }
    if s.starts_with("sqlite://") || s.starts_with("sqlite:") {
        return s.to_string();
    }
    // Bare path: add the scheme (`mode=rwc` creates the file).
    if s.starts_with('/') {
        return format!("sqlite://{}?mode=rwc", s);
    }
    format!("sqlite:{}?mode=rwc", s)
}

/// Runs all pending migrations for `connection_string`: a `postgres://` or `postgresql://` URL, or
/// else SQLite (path, `:memory:` or `sqlite:` URL). Call once at startup, before any store that
/// uses the same database.
pub async fn run_migrations(connection_string: &str) -> Result<(), MigrationError> {
    if is_postgres(connection_string) {
        run_postgres_migrations(connection_string).await
    } else {
        let url = normalize_sqlite_url(connection_string);
        run_sqlite_migrations(&url).await
    }
}

/// Longest PostgreSQL identifier.
const MAX_SCHEMA_LEN: usize = 63;

/// Checks that `schema` is a plain PostgreSQL identifier. The name goes into a connection
/// option and a `CREATE SCHEMA` statement, so anything outside `[A-Za-z_][A-Za-z0-9_]*` is
/// refused rather than quoted.
fn validate_schema(schema: &str) -> Result<(), MigrationError> {
    let mut chars = schema.chars();
    let valid = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && schema.len() <= MAX_SCHEMA_LEN;
    if valid {
        Ok(())
    } else {
        Err(MigrationError(format!(
            "invalid PostgreSQL schema name '{schema}': use letters, digits and '_', starting with a \
             letter or '_', at most {MAX_SCHEMA_LEN} characters"
        )))
    }
}

/// `connection_string` with every connection placed in `schema` (`search_path`), so all tables,
/// including sqlx's `_sqlx_migrations`, live there and never collide with an application that
/// shares the database. Every store that opens a pool from the returned string is scoped the
/// same way.
///
/// # Errors
/// `schema` is not a plain identifier, the string is not a PostgreSQL URL, or it already sets
/// `options`.
///
/// The search path is the schema alone, so types from extensions installed in `public` do not
/// resolve; install such extensions into the PlexSpaces schema.
pub fn connection_string_in_schema(
    connection_string: &str,
    schema: &str,
) -> Result<String, MigrationError> {
    validate_schema(schema)?;
    if !is_postgres(connection_string) {
        return Err(MigrationError(
            "a schema applies to PostgreSQL databases only".to_string(),
        ));
    }
    let sets_options = connection_string
        .split_once('?')
        .is_some_and(|(_, query)| query.split('&').any(|pair| pair.starts_with("options=")));
    if sets_options {
        return Err(MigrationError(
            "the connection string already sets `options`; remove it and use the schema setting"
                .to_string(),
        ));
    }
    let separator = if connection_string.contains('?') { '&' } else { '?' };
    Ok(format!(
        "{connection_string}{separator}options=-c%20search_path%3D{schema}"
    ))
}

/// Creates `schema` if needed and applies all pending PostgreSQL migrations inside it. Returns
/// the connection string scoped to the schema, for the stores that open their own pools.
///
/// For applications that migrate in their own deploy step and start the node with
/// `auto_migrate` off.
///
/// # Errors
/// The schema name or URL is invalid, the database is unreachable, or a migration fails.
pub async fn run_migrations_in_schema(
    connection_string: &str,
    schema: &str,
) -> Result<String, MigrationError> {
    let scoped = connection_string_in_schema(connection_string, schema)?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&scoped)
        .await
        .map_err(|e| MigrationError(format!("PostgreSQL connection failed: {e}")))?;
    // `schema` passed `validate_schema`: a plain identifier, so nothing can be injected.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA IF NOT EXISTS {schema}"
    )))
        .execute(&pool)
        .await
        .map_err(|e| MigrationError(format!("creating schema '{schema}' failed: {e}")))?;
    migrate_postgres(&pool).await?;
    pool.close().await;
    tracing::info!(schema, "PostgreSQL migrations completed");
    Ok(scoped)
}

/// Applies all pending SQLite migrations on `pool`.
///
/// For stores that open their own pool (embedded and test databases); an in-memory database only
/// exists on the connection that created it, so it must be migrated through that pool.
///
/// sqlx takes no lock for SQLite, so nodes (or tests) opening the same database file at once race:
/// the loser fails recording a version, or creating a table, that the winner just applied. Each
/// lost race means the winner finished at least one more migration, so retrying once per
/// migration (plus a final run) always converges.
pub async fn migrate_sqlite(pool: &sqlx::SqlitePool) -> Result<(), MigrationError> {
    let migrator = sqlx::migrate!("./migrations/sqlite");
    let mut lost_races = 0u32;
    loop {
        match migrator.run(pool).await {
            Ok(()) => return Ok(()),
            Err(e)
                if (lost_races as usize) < migrator.migrations.len()
                    && is_lost_migration_race(&e) =>
            {
                lost_races += 1;
                tokio::time::sleep(LOST_RACE_BACKOFF * lost_races).await;
            }
            Err(e) => return Err(MigrationError(format!("SQLite migration failed: {e}"))),
        }
    }
}

/// Pause per lost race before re-running the migrator.
const LOST_RACE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(5);

/// SQLite extended result codes of a unique or primary-key violation.
const SQLITE_CONSTRAINT_PRIMARYKEY: &str = "1555";
const SQLITE_CONSTRAINT_UNIQUE: &str = "2067";
/// Generic SQLite error; "already exists" is only distinguishable by message.
const SQLITE_ERROR: &str = "1";

/// Whether `error` is what the loser of a concurrent SQLite migration sees: recording a version
/// the winner already recorded, or creating an object the winner already created.
fn is_lost_migration_race(error: &sqlx::migrate::MigrateError) -> bool {
    let sqlx::migrate::MigrateError::Execute(sqlx::Error::Database(db)) = error else {
        return false;
    };
    match db.code().as_deref() {
        Some(SQLITE_CONSTRAINT_PRIMARYKEY | SQLITE_CONSTRAINT_UNIQUE) => true,
        Some(SQLITE_ERROR) => db.message().contains("already exists"),
        _ => false,
    }
}

/// Applies all pending PostgreSQL migrations on `pool`.
pub async fn migrate_postgres(pool: &sqlx::PgPool) -> Result<(), MigrationError> {
    sqlx::migrate!("./migrations/postgres")
        .run(pool)
        .await
        .map_err(|e| MigrationError(format!("PostgreSQL migration failed: {e}")))
}

/// Runs SQLite migrations. Use `run_migrations()` to select SQLite vs PostgreSQL automatically.
pub async fn run_sqlite_migrations(connection_string: &str) -> Result<(), MigrationError> {
    let options = sqlx::sqlite::SqliteConnectOptions::from_str(connection_string)
        .map_err(|e| MigrationError(format!("SQLite connection failed: {e}")))?;
    let pool = open_sqlite_pool(options)
        .await
        .map_err(|e| MigrationError(format!("SQLite connection failed: {e}")))?;
    pool.close().await;
    tracing::info!("SQLite migrations completed");
    Ok(())
}

/// Runs PostgreSQL migrations. Use `run_migrations()` to select SQLite vs PostgreSQL automatically.
pub async fn run_postgres_migrations(connection_string: &str) -> Result<(), MigrationError> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(connection_string)
        .await
        .map_err(|e| MigrationError(format!("PostgreSQL connection failed: {}", e)))?;
    migrate_postgres(&pool).await?;
    pool.close().await;
    tracing::info!("PostgreSQL migrations completed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn test_is_postgres() {
        assert!(is_postgres("postgres://localhost/db"));
        assert!(is_postgres("postgresql://user:pass@host/db"));
        assert!(!is_postgres("sqlite:///tmp/db.sqlite"));
        assert!(!is_postgres("/tmp/db.sqlite"));
        assert!(!is_postgres(":memory:"));
    }

    #[test]
    fn test_normalize_sqlite_url() {
        assert_eq!(normalize_sqlite_url(":memory:"), "sqlite::memory:");
        assert_eq!(
            normalize_sqlite_url("/tmp/db.sqlite"),
            "sqlite:///tmp/db.sqlite?mode=rwc"
        );
        assert_eq!(
            normalize_sqlite_url("sqlite:///path?mode=rwc"),
            "sqlite:///path?mode=rwc"
        );
    }

    /// Several nodes migrating one database file at the same instant must all end up migrated.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_sqlite_migrations_on_one_file_all_succeed() {
        const NODES: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("race.db").display());
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(NODES));
        let migrators: Vec<_> = (0..NODES)
            .map(|_| {
                let (url, start) = (url.clone(), start.clone());
                tokio::spawn(async move {
                    let pool = sqlx::sqlite::SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect(&url)
                        .await
                        .unwrap();
                    start.wait().await;
                    migrate_sqlite(&pool).await
                })
            })
            .collect();
        for migrator in migrators {
            migrator.await.unwrap().expect("lost races are retried");
        }
    }

    #[tokio::test]
    async fn test_sqlite_migrations_create_all_expected_tables() {
        let temp_file = NamedTempFile::new().unwrap();
        let db_url = format!("sqlite://{}?mode=rwc", temp_file.path().display());

        run_sqlite_migrations(&db_url).await.unwrap();

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&db_url)
            .await
            .unwrap();

        let expected_tables = [
            "kv_store",
            "object_registrations",
            "locks",
            "journal_entries",
            "checkpoints",
            "actor_events",
            "reminders",
            "scheduling_requests",
            "channel_messages",
            "blob_metadata",
            "workflow_definitions",
            "workflow_executions",
            "workflow_execution_labels",
            "step_executions",
            "signals",
            "tuples",
            "users",
            "tenants",
            "api_tokens",
        ];

        for table_name in expected_tables {
            let row = sqlx::query(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
            )
            .bind(table_name)
            .fetch_optional(&pool)
            .await
            .unwrap();

            assert!(
                row.is_some(),
                "expected unified SQLite migrations to create table '{}'",
                table_name
            );
        }

        let tuples_index = sqlx::query(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_expires_at' LIMIT 1",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert!(
            tuples_index.is_some(),
            "expected tuples expiry index to exist"
        );

        pool.close().await;
    }
    async fn insert_channel_row(
        pool: &sqlx::SqlitePool,
        tenant: &str,
        namespace: &str,
    ) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
        sqlx::query(
            "INSERT INTO channel_messages (tenant_id, namespace, channel_name, id, message, \
             created_at) VALUES (?, ?, 'q', 'm1', x'00', 0)",
        )
        .bind(tenant)
        .bind(namespace)
        .execute(pool)
        .await
    }

    #[tokio::test]
    async fn sqlite_channel_messages_are_keyed_by_scope_and_id() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        migrate_sqlite(&pool).await.unwrap();
        for (tenant, namespace) in [("t1", "ns"), ("t2", "ns"), ("t1", "other")] {
            insert_channel_row(&pool, tenant, namespace)
                .await
                .expect("the same message id may exist in another scope");
        }
        let duplicate = insert_channel_row(&pool, "t1", "ns").await.unwrap_err();
        assert!(
            duplicate
                .as_database_error()
                .is_some_and(|e| e.is_unique_violation()),
            "an id is unique within its channel: {duplicate:?}"
        );
        let claim_columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('channel_messages') WHERE name IN ('visible_at', 'claim_token', 'delivery_count')",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(claim_columns.len(), 3);
    }

    /// Applies every migration to an empty PostgreSQL database, twice (idempotent), then checks
    /// the channel key. Needs `PLEXSPACES_TEST_POSTGRES_URL`.
    #[tokio::test]
    #[ignore = "needs PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn postgres_migrations_apply_from_scratch_and_key_channels_by_scope() {
        let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
            .expect("PLEXSPACES_TEST_POSTGRES_URL must be set for this test");
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        migrate_postgres(&pool).await.unwrap();
        migrate_postgres(&pool).await.unwrap();
        let key: Vec<String> = sqlx::query_scalar(
            "SELECT a.attname FROM pg_index i JOIN pg_attribute a ON a.attrelid = i.indrelid \
             AND a.attnum = ANY(i.indkey) WHERE i.indrelid = 'channel_messages'::regclass \
             AND i.indisprimary ORDER BY a.attname",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(key, ["channel_name", "id", "namespace", "tenant_id"]);
    }

    #[test]
    fn a_schema_is_added_as_a_search_path_option() {
        assert_eq!(
            connection_string_in_schema("postgres://u:p@h/db", "plexspaces").unwrap(),
            "postgres://u:p@h/db?options=-c%20search_path%3Dplexspaces"
        );
        assert_eq!(
            connection_string_in_schema("postgres://h/db?sslmode=require", "px_1").unwrap(),
            "postgres://h/db?sslmode=require&options=-c%20search_path%3Dpx_1"
        );
    }

    #[test]
    fn a_schema_name_that_is_not_a_plain_identifier_is_refused() {
        for bad in ["", "1abc", "a-b", "a b", "a;drop", "a\"b", &"x".repeat(64)] {
            assert!(
                connection_string_in_schema("postgres://h/db", bad).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_schema_needs_postgres_and_no_options_of_its_own() {
        assert!(connection_string_in_schema("sqlite:///tmp/a.db", "px").is_err());
        assert!(connection_string_in_schema("postgres://h/db?options=-c%20x%3Dy", "px").is_err());
    }

    /// Two schemas in one database each get their own migrations table, and the application's
    /// own tables are not touched. Needs `PLEXSPACES_TEST_POSTGRES_URL`.
    #[tokio::test]
    #[ignore = "needs PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn schemas_keep_their_migrations_apart_in_one_postgres_database() {
        let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
            .expect("PLEXSPACES_TEST_POSTGRES_URL must be set for this test");
        let (a, b) = ("px_schema_a", "px_schema_b");
        for schema in [a, b] {
            let scoped = run_migrations_in_schema(&url, schema).await.unwrap();
            // A second run has nothing to apply.
            run_migrations_in_schema(&url, schema).await.unwrap();
            let pool = sqlx::PgPool::connect(&scoped).await.unwrap();
            let recorded: (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM {schema}._sqlx_migrations"
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(recorded.0 > 0);
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    #[test]
    fn only_a_real_options_parameter_counts_as_already_set() {
        assert!(connection_string_in_schema("postgres://h/db?application_options=1", "px").is_ok());
        assert!(connection_string_in_schema("postgres://u:options=x@h/db", "px").is_ok());
    }
}
