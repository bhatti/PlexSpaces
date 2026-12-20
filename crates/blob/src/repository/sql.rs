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

//! SQL-based repository implementation for blob metadata

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{Pool, Row, TypeInfo, ValueRef};
use std::sync::Arc;

use super::{validate_page, BlobRepository, ListFilters};
use crate::helpers::{datetime_to_timestamp, timestamp_to_datetime};
use crate::{BlobError, BlobResult};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::storage::v1::BlobMetadata;

/// SQL-based blob metadata repository
pub struct SqlBlobRepository {
    pool: Arc<Pool<sqlx::Any>>,
}

impl SqlBlobRepository {
    /// Create new SQL repository with automatic migration
    /// This ensures migrations are automatically applied when the repository is created
    /// For in-memory SQLite (sqlite::memory:), migrations are always applied
    ///
    /// IMPORTANT: For in-memory SQLite, ensure the pool uses max_connections=1
    /// to avoid connection-specific database issues
    pub async fn new(pool: Pool<sqlx::Any>) -> Result<Self, sqlx::Error> {
        // Auto-apply migrations using the pool
        // For in-memory SQLite with max_connections=1, all operations use the same connection
        Self::migrate(&pool).await?;

        Ok(Self {
            pool: Arc::new(pool),
        })
    }

    /// Run migrations to create blob_metadata table
    /// Detects database type and uses appropriate migration path
    /// For in-memory SQLite, uses a single connection for all operations to ensure consistency
    async fn migrate(pool: &Pool<sqlx::Any>) -> Result<(), sqlx::Error> {
        let (is_sqlite, db_version) = Self::detect_database(pool).await;
        if is_sqlite {
            return Self::migrate_sqlite(pool, &db_version).await;
        }
        // Schema is created by unified db/migrations at init. Assume it exists.
        tracing::info!(
            db = %db_version,
            table = "blob_metadata",
            "Blob storage (PostgreSQL) initialized"
        );
        Ok(())
    }

    /// Returns `(is_sqlite, display name)`. A failing `sqlite_version()` query means PostgreSQL,
    /// whatever the error, so detection never fails.
    async fn detect_database(pool: &Pool<sqlx::Any>) -> (bool, String) {
        match sqlx::query_scalar::<_, String>("SELECT sqlite_version()")
            .fetch_optional(pool)
            .await
        {
            Ok(Some(version)) => (true, format!("SQLite {}", version)),
            Ok(None) => (true, "SQLite".to_string()),
            Err(_) => (false, "PostgreSQL".to_string()),
        }
    }

    /// Creates the table and indexes on SQLite.
    ///
    /// One connection serves the whole migration: an in-memory SQLite database exists per
    /// connection, so a pool-level execute per statement could hit different databases.
    async fn migrate_sqlite(pool: &Pool<sqlx::Any>, db_version: &str) -> Result<(), sqlx::Error> {
        use tracing::{error, info};

        let mut conn = pool.acquire().await.map_err(|e| {
            error!("Blob migration failed to acquire connection: {}", e);
            e
        })?;

        sqlx::query(SQLITE_CREATE_TABLE)
            .execute(&mut *conn)
            .await
            .map_err(|e| {
                error!("Blob migration CREATE TABLE failed: {}", e);
                e
            })?;

        for (idx_name, idx_sql) in SQLITE_INDEXES {
            sqlx::query(sqlx::AssertSqlSafe(idx_sql))
                .execute(&mut *conn)
                .await
                .map_err(|e| {
                    error!("Blob migration failed to create index {}: {}", idx_name, e);
                    e
                })?;
        }

        info!(
            db = %db_version,
            table = "blob_metadata",
            "Blob storage migration completed"
        );
        Ok(())
    }
}

const SQLITE_CREATE_TABLE: &str = r#"
                CREATE TABLE IF NOT EXISTS blob_metadata (
                    blob_id TEXT PRIMARY KEY,
                    tenant_id TEXT NOT NULL,
                    namespace TEXT NOT NULL,
                    name TEXT NOT NULL,
                    sha256 TEXT NOT NULL,
                    content_type TEXT,
                    content_length INTEGER NOT NULL,
                    etag TEXT,
                    blob_group TEXT,
                    kind TEXT,
                    metadata_json TEXT,
                    tags_json TEXT,
                    expires_at INTEGER,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                )
                "#;

/// SQLite indexes as `(name for error logs, statement)`.
const SQLITE_INDEXES: [(&str, &str); 4] = [
    ("idx_blob_metadata_tenant_namespace",
     "CREATE INDEX IF NOT EXISTS idx_blob_metadata_tenant_namespace ON blob_metadata(tenant_id, namespace)"),
    ("idx_blob_metadata_sha256",
     "CREATE INDEX IF NOT EXISTS idx_blob_metadata_sha256 ON blob_metadata(tenant_id, namespace, sha256)"),
    ("idx_blob_metadata_expires_at",
     "CREATE INDEX IF NOT EXISTS idx_blob_metadata_expires_at ON blob_metadata(expires_at) WHERE expires_at IS NOT NULL"),
    ("idx_blob_metadata_scope_name",
     "CREATE UNIQUE INDEX IF NOT EXISTS idx_blob_metadata_scope_name ON blob_metadata(tenant_id, namespace, name)"),
];

/// Columns read back into [`BlobMetadata`].
///
/// The integer columns are read as text and parsed (see [`integer`]) because the Any driver
/// decodes every SQLite integer value as 32 bits, which truncates epoch milliseconds and sizes
/// above 2 GiB. PostgreSQL BIGINT casts to text identically.
const COLUMNS: &str = "blob_id, tenant_id, namespace, name, sha256, content_type, \
    CAST(content_length AS TEXT) AS content_length, etag, blob_group, kind, \
    metadata_json, tags_json, CAST(expires_at AS TEXT) AS expires_at, \
    CAST(created_at AS TEXT) AS created_at, CAST(updated_at AS TEXT) AS updated_at";

/// Reads an integer column selected through `CAST(... AS TEXT)`; `None` for SQL NULL.
fn integer(row: &sqlx::any::AnyRow, column: &str) -> BlobResult<Option<i64>> {
    // The Any driver reports a NULL column through its type (`ValueRef::is_null` is always
    // false), and a `String` read rejects that type, so NULL is detected before decoding.
    if row.try_get_raw(column)?.type_info().name() == "NULL" {
        return Ok(None);
    }
    let text: String = row.try_get(column)?;
    text.parse()
        .map(Some)
        .map_err(|e| BlobError::InternalError(format!("Invalid {column} '{text}': {e}")))
}

fn required_integer(row: &sqlx::any::AnyRow, column: &str) -> BlobResult<i64> {
    integer(row, column)?
        .ok_or_else(|| BlobError::InternalError(format!("{column} is NULL")))
}

/// Escapes `\`, `%` and `_` so a prefix can be used in a `LIKE ... ESCAPE '\'` pattern.
fn like_prefix(prefix: &str) -> String {
    let mut pattern = String::with_capacity(prefix.len() + 1);
    for c in prefix.chars() {
        if matches!(c, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

/// WHERE clause and string binds for a listing scoped to `ctx` and narrowed by `filters`.
///
/// Placeholders `$1` and `$2` are the tenant and namespace; filter binds follow in order.
fn list_conditions(ctx: &RequestContext, filters: &ListFilters) -> (String, Vec<String>) {
    let mut clauses = vec!["tenant_id = $1".to_string(), "namespace = $2".to_string()];
    let mut binds = vec![ctx.tenant_id().to_string(), ctx.namespace().to_string()];
    let mut push = |clause: &dyn Fn(usize) -> String, values: Vec<String>| {
        clauses.push(clause(binds.len() + 1));
        binds.extend(values);
    };
    if let Some(name) = &filters.name {
        push(&|n| format!("name = ${n}"), vec![name.clone()]);
    }
    if let Some(prefix) = &filters.name_prefix {
        // LIKE narrows by index; the substr check makes the match exact and case-sensitive
        // (SQLite's LIKE ignores ASCII case).
        let len = prefix.chars().count();
        push(
            &|n| {
                format!(
                    "name LIKE ${n} ESCAPE '\\' AND substr(name, 1, {len}) = ${}",
                    n + 1
                )
            },
            vec![like_prefix(prefix), prefix.clone()],
        );
    }
    for (column, value) in [
        ("blob_group", &filters.blob_group),
        ("kind", &filters.kind),
        ("sha256", &filters.sha256),
    ] {
        if let Some(value) = value {
            push(&|n| format!("{column} = ${n}"), vec![value.clone()]);
        }
    }
    // `now` is a number, not user input, so it is inlined instead of taking a bind slot.
    clauses.push(format!(
        "(expires_at IS NULL OR expires_at > {})",
        Utc::now().timestamp_millis()
    ));
    (clauses.join(" AND "), binds)
}

/// Epoch milliseconds, the portable column representation of a timestamp (BIGINT on PostgreSQL,
/// INTEGER on SQLite).
fn epoch_millis(ts: Option<prost_types::Timestamp>) -> Option<i64> {
    ts.and_then(|ts| timestamp_to_datetime(Some(ts)))
        .map(|dt| dt.timestamp_millis())
}

fn from_epoch_millis(column: &str, millis: i64) -> BlobResult<DateTime<Utc>> {
    DateTime::from_timestamp_millis(millis)
        .ok_or_else(|| BlobError::InternalError(format!("{column} out of range: {millis}")))
}

/// SQLSTATE of a PostgreSQL unique violation.
const PG_UNIQUE_VIOLATION: &str = "23505";
/// SQLite extended result codes for `SQLITE_CONSTRAINT_UNIQUE` and `SQLITE_CONSTRAINT_PRIMARYKEY`.
const SQLITE_CONSTRAINT_UNIQUE: &str = "2067";
const SQLITE_CONSTRAINT_PRIMARYKEY: &str = "1555";

/// Attempts of one [`BlobRepository::save`] before a persistent unique violation is reported.
///
/// Every failed attempt means a concurrent save of the same name committed first, so a save
/// needs at most as many attempts as there are concurrent saves of its name; the limit only
/// stops a violation that retrying cannot resolve (a duplicate `blob_id`).
const MAX_SAVE_ATTEMPTS: u32 = 64;

/// Whether `e` is a unique-constraint violation on either supported database, identified by
/// the database's own error code.
fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(
        e,
        sqlx::Error::Database(db) if matches!(
            db.code().as_deref(),
            Some(PG_UNIQUE_VIOLATION | SQLITE_CONSTRAINT_UNIQUE | SQLITE_CONSTRAINT_PRIMARYKEY)
        )
    )
}

impl SqlBlobRepository {
    /// One transaction that deletes the scope's blobs named like `metadata` and inserts it.
    ///
    /// Returns the rows this transaction deleted.
    async fn replace_by_name(
        &self,
        ctx: &RequestContext,
        metadata: &BlobMetadata,
    ) -> BlobResult<Vec<BlobMetadata>> {
        // Select, delete and insert share one transaction so a failed insert restores the old
        // rows; the commit is last.
        let mut tx = self.pool.begin().await?;
        let replaced = Self::delete_by_name(&mut tx, ctx, metadata).await?;
        Self::insert_metadata_row(&mut tx, metadata).await?;
        tx.commit().await?;
        Ok(replaced)
    }

    /// Deletes the scope's blobs named like `metadata` inside `tx`; returns the rows this
    /// transaction actually deleted (a concurrent delete may win a row).
    async fn delete_by_name(
        tx: &mut sqlx::Transaction<'_, sqlx::Any>,
        ctx: &RequestContext,
        metadata: &BlobMetadata,
    ) -> BlobResult<Vec<BlobMetadata>> {
        let select = format!(
            "SELECT {COLUMNS} FROM blob_metadata \
             WHERE tenant_id = $1 AND namespace = $2 AND name = $3"
        );
        let existing = sqlx::query(sqlx::AssertSqlSafe(select))
            .bind(ctx.tenant_id())
            .bind(ctx.namespace())
            .bind(&metadata.name)
            .fetch_all(&mut **tx)
            .await?;
        let mut replaced = Vec::with_capacity(existing.len());
        for row in &existing {
            let old = row_to_metadata(row)?;
            let deleted = sqlx::query(
                "DELETE FROM blob_metadata \
                 WHERE blob_id = $1 AND tenant_id = $2 AND namespace = $3",
            )
            .bind(&old.blob_id)
            .bind(ctx.tenant_id())
            .bind(ctx.namespace())
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if deleted > 0 {
                replaced.push(old);
            }
        }
        Ok(replaced)
    }

    /// Inserts `metadata` as a new row inside `tx`; absent timestamps default to now.
    async fn insert_metadata_row(
        tx: &mut sqlx::Transaction<'_, sqlx::Any>,
        metadata: &BlobMetadata,
    ) -> BlobResult<()> {
        let metadata_json = serde_json::to_string(&metadata.metadata)?;
        let tags_json = serde_json::to_string(&metadata.tags)?;
        let now = Utc::now().timestamp_millis();
        let created_at = epoch_millis(metadata.created_at).unwrap_or(now);
        let updated_at = epoch_millis(metadata.updated_at).unwrap_or(now);

        sqlx::query(
            r#"
            INSERT INTO blob_metadata (
                blob_id, tenant_id, namespace, name, sha256, content_type,
                content_length, etag, blob_group, kind, metadata_json, tags_json,
                expires_at, created_at, updated_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
            "#,
        )
        .bind(&metadata.blob_id)
        .bind(&metadata.tenant_id)
        .bind(&metadata.namespace)
        .bind(&metadata.name)
        .bind(&metadata.sha256)
        .bind(&metadata.content_type)
        .bind(metadata.content_length)
        .bind(&metadata.etag)
        .bind(&metadata.blob_group)
        .bind(&metadata.kind)
        .bind(&metadata_json)
        .bind(&tags_json)
        .bind(epoch_millis(metadata.expires_at))
        .bind(created_at)
        .bind(updated_at)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

#[async_trait]
impl BlobRepository for SqlBlobRepository {
    async fn get(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<Option<BlobMetadata>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM blob_metadata \
             WHERE blob_id = $1 AND tenant_id = $2 AND namespace = $3 \
             AND (expires_at IS NULL OR expires_at > $4)"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(blob_id)
            .bind(ctx.tenant_id())
            .bind(ctx.namespace())
            .bind(Utc::now().timestamp_millis())
            .fetch_optional(&*self.pool)
            .await?;
        row.as_ref().map(row_to_metadata).transpose()
    }

    async fn save(
        &self,
        ctx: &RequestContext,
        metadata: &BlobMetadata,
    ) -> BlobResult<Vec<BlobMetadata>> {
        if metadata.tenant_id != ctx.tenant_id() {
            return Err(BlobError::InvalidInput(format!(
                "Metadata tenant_id '{}' does not match context tenant_id '{}'",
                metadata.tenant_id,
                ctx.tenant_id()
            )));
        }
        if metadata.namespace != ctx.namespace() {
            return Err(BlobError::InvalidInput(format!(
                "Metadata namespace '{}' does not match context namespace '{}'",
                metadata.namespace,
                ctx.namespace()
            )));
        }

        // A concurrent save of the same name that commits between our read of the old row and
        // our insert makes the unique index reject the insert; the next attempt then sees that
        // save's row and replaces it, so exactly one blob per name survives.
        let mut attempt = 1;
        loop {
            match self.replace_by_name(ctx, metadata).await {
                Err(BlobError::SqlError(e)) if is_unique_violation(&e) => {
                    if attempt == MAX_SAVE_ATTEMPTS {
                        return Err(BlobError::SqlError(e));
                    }
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    async fn delete(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<()> {
        sqlx::query(
            "DELETE FROM blob_metadata WHERE blob_id = $1 AND tenant_id = $2 AND namespace = $3",
        )
        .bind(blob_id)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .execute(&*self.pool)
        .await?;
        Ok(())
    }

    async fn list(
        &self,
        ctx: &RequestContext,
        filters: &ListFilters,
        page_size: i64,
        offset: i64,
    ) -> BlobResult<(Vec<BlobMetadata>, i64)> {
        validate_page(page_size, offset)?;
        let (where_clause, binds) = list_conditions(ctx, filters);

        let count_sql = format!("SELECT COUNT(*) FROM blob_metadata WHERE {where_clause}");
        let mut count_query = sqlx::query(sqlx::AssertSqlSafe(count_sql));
        for bind in &binds {
            count_query = count_query.bind(bind);
        }
        let total_count: i64 = count_query.fetch_one(&*self.pool).await?.get(0);

        let list_sql = format!(
            "SELECT {COLUMNS} FROM blob_metadata WHERE {where_clause} \
             ORDER BY created_at DESC, blob_id DESC LIMIT ${} OFFSET ${}",
            binds.len() + 1,
            binds.len() + 2
        );
        let mut list_query = sqlx::query(sqlx::AssertSqlSafe(list_sql));
        for bind in &binds {
            list_query = list_query.bind(bind);
        }
        let rows = list_query
            .bind(page_size)
            .bind(offset)
            .fetch_all(&*self.pool)
            .await?;

        let results = rows
            .iter()
            .map(row_to_metadata)
            .collect::<BlobResult<_>>()?;
        Ok((results, total_count))
    }

    async fn list_expired(&self, now: DateTime<Utc>, limit: i64) -> BlobResult<Vec<BlobMetadata>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM blob_metadata \
             WHERE expires_at IS NOT NULL AND expires_at <= $1 \
             ORDER BY expires_at, blob_id LIMIT $2"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(now.timestamp_millis())
            .bind(limit)
            .fetch_all(&*self.pool)
            .await?;
        rows.iter().map(row_to_metadata).collect()
    }
}

fn row_to_metadata(row: &sqlx::any::AnyRow) -> BlobResult<BlobMetadata> {
    use std::collections::HashMap;

    let metadata_json: Option<String> = row.try_get("metadata_json").ok().flatten();
    let tags_json: Option<String> = row.try_get("tags_json").ok().flatten();

    let metadata: HashMap<String, String> = if let Some(ref json) = metadata_json {
        serde_json::from_str(json).unwrap_or_default()
    } else {
        HashMap::new()
    };

    let tags: HashMap<String, String> = if let Some(ref json) = tags_json {
        serde_json::from_str(json).unwrap_or_default()
    } else {
        HashMap::new()
    };

    let expires_at = integer(row, "expires_at")?;
    let created_at = required_integer(row, "created_at")?;
    let updated_at = required_integer(row, "updated_at")?;

    Ok(BlobMetadata {
        blob_id: row.try_get("blob_id")?,
        tenant_id: row.try_get("tenant_id")?,
        namespace: row.try_get("namespace")?,
        name: row.try_get("name")?,
        sha256: row.try_get("sha256")?,
        content_type: row.try_get("content_type").unwrap_or_default(),
        content_length: required_integer(row, "content_length")?,
        etag: row.try_get("etag").unwrap_or_default(),
        blob_group: row.try_get("blob_group").unwrap_or_default(),
        kind: row.try_get("kind").unwrap_or_default(),
        metadata,
        tags,
        expires_at: expires_at
            .map(|ms| from_epoch_millis("expires_at", ms))
            .transpose()?
            .map(datetime_to_timestamp),
        created_at: Some(datetime_to_timestamp(from_epoch_millis(
            "created_at",
            created_at,
        )?)),
        updated_at: Some(datetime_to_timestamp(from_epoch_millis(
            "updated_at",
            updated_at,
        )?)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::error::{DatabaseError, ErrorKind};
    use std::borrow::Cow;
    use std::fmt;

    #[derive(Debug)]
    struct CodedError(Option<&'static str>);

    impl fmt::Display for CodedError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "coded error {:?}", self.0)
        }
    }

    impl std::error::Error for CodedError {}

    impl DatabaseError for CodedError {
        fn message(&self) -> &str {
            "coded error"
        }

        fn code(&self) -> Option<Cow<'_, str>> {
            self.0.map(Cow::Borrowed)
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> ErrorKind {
            ErrorKind::Other
        }
    }

    fn database_error(code: Option<&'static str>) -> sqlx::Error {
        sqlx::Error::Database(Box::new(CodedError(code)))
    }

    #[test]
    fn unique_violations_are_recognized_by_each_databases_code() {
        for code in ["23505", "2067", "1555"] {
            assert!(is_unique_violation(&database_error(Some(code))), "{code}");
        }
    }

    #[test]
    fn other_errors_are_not_unique_violations() {
        // 23503 foreign key, 1299 SQLite NOT NULL, 40001 PostgreSQL serialization failure
        for code in [Some("23503"), Some("1299"), Some("40001"), None] {
            assert!(!is_unique_violation(&database_error(code)), "{code:?}");
        }
        assert!(!is_unique_violation(&sqlx::Error::RowNotFound));
        assert!(!is_unique_violation(&sqlx::Error::PoolTimedOut));
    }

    #[test]
    fn like_prefix_escapes_wildcards_and_the_escape_character() {
        assert_eq!(like_prefix(r"a_b%c\d"), r"a\_b\%c\\d%");
        assert_eq!(like_prefix(""), "%");
    }

    #[test]
    fn epoch_millis_round_trip_keeps_millisecond_precision() {
        let ms = 1_700_000_000_123;
        let ts = datetime_to_timestamp(from_epoch_millis("t", ms).unwrap());
        assert_eq!(epoch_millis(Some(ts)), Some(ms));
        assert_eq!(epoch_millis(None), None);
        let out_of_range = from_epoch_millis("t", i64::MAX).unwrap_err();
        assert!(
            matches!(
                &out_of_range,
                BlobError::InternalError(m) if m.starts_with("t out of range:")
            ),
            "{out_of_range:?}"
        );
    }
}
