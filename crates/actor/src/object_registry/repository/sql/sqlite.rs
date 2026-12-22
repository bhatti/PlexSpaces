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

//! SQLite object-registry repository (embedded deployments and tests).

use super::common::{
    alias_column, decode_registration, merge_heartbeat_seconds, merge_indexed_columns,
    narrows_to_namespace, narrows_to_tenant, storage_err,
};
use super::schema::ensure_schema;
use crate::object_registry::repository::scope::own_tenant_only;
use crate::object_registry::repository::{
    fill_keyset_page, grpc_address_key, keyset_cursor, max_heartbeat_failures, DiscoverFilter,
    HeartbeatFailure, KeysetBatch, ObjectRegistryRepository, RepositoryError, RepositoryResult,
};
use async_trait::async_trait;
use plexspaces_common::{Clock, RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::{HeartbeatFailureOutcome, ObjectKey, StaleObservation};
use prost::Message;
use sqlx::query::Query;
use sqlx::sqlite::{SqliteArguments, SqliteRow};
use sqlx::{Pool, Row, Sqlite};
use std::str::FromStr;
use std::sync::Arc;
use tracing::instrument;

/// The `health_status` column of `row` as a status.
fn status_of(row: &SqliteRow) -> RepositoryResult<HealthStatus> {
    Ok(HealthStatus::try_from(
        row.try_get::<i64, _>("health_status")
            .map_err(storage_err)? as i32,
    )
    .unwrap_or(HealthStatus::HealthStatusUnknown))
}

const UPSERT: &str = r#"
    INSERT INTO object_registrations (
        tenant_id, namespace, object_id, object_type, object_name, version,
        node_id, grpc_address, object_category, health_status,
        last_heartbeat, created_at, updated_at,
        alias, max_heartbeat_failures, heartbeat_failure_count,
        registration_blob, grpc_address_key
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?)
    ON CONFLICT(tenant_id, namespace, object_type, object_id) DO UPDATE SET
        object_name = excluded.object_name,
        version = excluded.version,
        node_id = excluded.node_id,
        grpc_address = excluded.grpc_address,
        grpc_address_key = excluded.grpc_address_key,
        object_category = excluded.object_category,
        health_status = excluded.health_status,
        last_heartbeat = excluded.last_heartbeat,
        updated_at = excluded.updated_at,
        alias = excluded.alias,
        max_heartbeat_failures = excluded.max_heartbeat_failures,
        heartbeat_failure_count = 0,
        failure_slot = NULL,
        registration_blob = excluded.registration_blob
"#;

/// SQLite object registry repository (table `object_registrations`), for embedded deployments.
#[derive(Clone)]
pub struct SqliteObjectRegistryRepository {
    pub(super) pool: Pool<Sqlite>,
    /// Source of every timestamp the repository writes or compares (`updated_at`, staleness).
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for SqliteObjectRegistryRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteObjectRegistryRepository")
            .field("pool", &self.pool)
            .finish_non_exhaustive()
    }
}

impl SqliteObjectRegistryRepository {
    /// Opens the database at `path` (`":memory:"` for in-memory) and creates the schema;
    /// timestamps come from `clock`.
    pub async fn new(path: &str, clock: Arc<dyn Clock>) -> RepositoryResult<Self> {
        let url = if path == ":memory:" {
            "sqlite::memory:".to_string()
        } else if path.starts_with('/') {
            format!("sqlite://{}?mode=rwc", path)
        } else {
            format!("sqlite:{}?mode=rwc", path)
        };

        // The schema is the store's own, so open without the unified migrations.
        let options = sqlx::sqlite::SqliteConnectOptions::from_str(&url)
            .map_err(|e| RepositoryError::Connection(e.to_string()))?;
        let pool = plexspaces_db::connect_sqlite_pool(options, 1)
            .await
            .map_err(|e| RepositoryError::Connection(e.to_string()))?;

        ensure_schema(&pool).await?;
        Ok(Self { pool, clock })
    }

    /// The injected clock's current time in Unix seconds.
    fn now_unix(&self) -> i64 {
        self.clock.now_ms() / 1000
    }

    /// Decodes a row carrying the blob plus the indexed health columns (and the heartbeat time
    /// when selected), which are written without rewriting the blob and so are newer than it.
    ///
    /// `default_health` applies when the column cannot be read; `None` keeps the blob's value.
    fn decode_indexed_row(
        row: &SqliteRow,
        default_health: Option<i32>,
    ) -> RepositoryResult<ObjectRegistration> {
        let blob: Vec<u8> = row.try_get("registration_blob").map_err(storage_err)?;
        let mut registration = decode_registration(&blob)?;
        let health_status = row
            .try_get("health_status")
            .unwrap_or_else(|_| default_health.unwrap_or(registration.health_status));
        let failure_count = row.try_get("heartbeat_failure_count").unwrap_or(0);
        let max_failures = row.try_get("max_heartbeat_failures").unwrap_or(3);
        merge_indexed_columns(
            &mut registration,
            health_status,
            failure_count,
            max_failures,
        );
        if let Ok(Some(secs)) = row.try_get::<Option<i64>, _>("last_heartbeat") {
            merge_heartbeat_seconds(&mut registration, secs);
        }
        Ok(registration)
    }
}

impl SqliteObjectRegistryRepository {
    /// Keyset page of a discover: up to `limit` registrations after `after` in primary-key
    /// order, served by the primary-key index.
    async fn discover_keyset(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
        after: Option<ObjectKey>,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        const COLUMNS: &str = "tenant_id, namespace, object_type, object_id, registration_blob, \
            last_heartbeat, health_status, heartbeat_failure_count, max_heartbeat_failures";
        const ORDER: &str =
            "ORDER BY tenant_id ASC, namespace ASC, object_type ASC, object_id ASC LIMIT ?";
        let (where_clause, bindings) = filter_clause(ctx, filter);
        let first_sql =
            format!("SELECT {COLUMNS} FROM object_registrations WHERE {where_clause} {ORDER}");
        let next_sql = format!(
            "SELECT {COLUMNS} FROM object_registrations WHERE {where_clause} \
             AND (tenant_id, namespace, object_type, object_id) > (?, ?, ?, ?) {ORDER}"
        );
        let (pool, bindings) = (&self.pool, &bindings);
        let (first_sql, next_sql) = (&first_sql, &next_sql);
        fill_keyset_page(filter, limit, after, |after, size| async move {
            let rows = match &after {
                None => bind_all(
                    sqlx::query(sqlx::AssertSqlSafe(first_sql.as_str())),
                    bindings,
                ),
                Some(key) => bind_all(
                    sqlx::query(sqlx::AssertSqlSafe(next_sql.as_str())),
                    bindings,
                )
                .bind(&key.tenant_id)
                .bind(&key.namespace)
                .bind(key.object_type)
                .bind(&key.object_id),
            }
            .bind(size as i64)
            .fetch_all(pool)
            .await
            .map_err(storage_err)?;

            let mut registrations = Vec::with_capacity(rows.len());
            for row in &rows {
                registrations.push(Self::decode_indexed_row(row, None)?);
            }
            let last_key = match rows.last() {
                None => None,
                Some(row) => Some(ObjectKey {
                    tenant_id: row.try_get("tenant_id").map_err(storage_err)?,
                    namespace: row.try_get("namespace").map_err(storage_err)?,
                    object_type: row.try_get("object_type").map_err(storage_err)?,
                    object_id: row.try_get("object_id").map_err(storage_err)?,
                }),
            };
            Ok(KeysetBatch {
                registrations,
                last_key,
                fetched: rows.len(),
            })
        })
        .await
    }
}

/// WHERE conditions and string bindings for a discover/count query.
pub(super) fn filter_clause(
    ctx: &RequestContext,
    filter: &DiscoverFilter,
) -> (String, Vec<String>) {
    let mut conditions = Vec::new();
    let mut bindings: Vec<String> = Vec::new();
    // Condition and bindings are pushed together, so their order cannot drift apart.
    let health = filter.health_codes();
    if !health.is_empty() {
        let placeholders = vec!["?"; health.len()].join(", ");
        conditions.push(format!("health_status IN ({placeholders})"));
        bindings.extend(health.iter().map(|code| code.to_string()));
    }
    if let Some(namespaces) = &filter.namespaces {
        if namespaces.is_empty() {
            // `IN ()` is invalid SQL. Callers answer this case before building a query; the
            // clause keeps a path that forgot to fail closed rather than drop the restriction.
            conditions.push("1 = 0".to_string());
        } else {
            // One placeholder per name; served by the (tenant_id, namespace, ...) primary key.
            let placeholders = vec!["?"; namespaces.len()].join(", ");
            conditions.push(format!("namespace IN ({placeholders})"));
            bindings.extend(namespaces.iter().cloned());
        }
    }
    let mut add = |condition: &str, value: String| {
        conditions.push(condition.to_string());
        bindings.push(value);
    };

    // Only the system scope reads across tenants; a tenant admin stays in its tenant.
    if !ctx.is_system_admin() {
        add("tenant_id = ?", ctx.tenant_id().to_string());
    }
    if !ctx.namespace().is_empty() {
        add("namespace = ?", ctx.namespace().to_string());
    }
    if let Some(object_type) = filter.object_type.as_ref() {
        add("object_type = ?", (object_type.clone() as i32).to_string());
    }
    if let Some(category) = &filter.object_category {
        add("object_category = ?", category.clone());
    }
    if let Some(node_id) = &filter.node_id {
        add("node_id = ?", node_id.clone());
    }
    if let Some(key) = &filter.grpc_address_key {
        add("grpc_address_key = ?", key.clone());
    }
    if let Some(before) = filter.last_heartbeat_before {
        add(
            "(last_heartbeat IS NULL OR last_heartbeat < ?)",
            before.to_string(),
        );
    }
    if let Some(after) = filter.last_heartbeat_after {
        add("last_heartbeat > ?", after.to_string());
    }

    let where_clause = if conditions.is_empty() {
        "1 = 1".to_string()
    } else {
        conditions.join(" AND ")
    };
    (where_clause, bindings)
}

/// WHERE conditions and string bindings for the distinct-tenant queries.
pub(super) fn tenant_listing_clause(
    ctx: &RequestContext,
    object_type: ObjectType,
) -> (String, Vec<String>) {
    let mut conditions = vec!["object_type = ?".to_string()];
    let mut bindings = vec![(object_type as i32).to_string()];
    // Admin sees all tenants, so their own tenant_id is not a filter.
    if narrows_to_tenant(ctx) {
        conditions.push("tenant_id = ?".to_string());
        bindings.push(ctx.tenant_id().to_string());
    }
    if narrows_to_namespace(ctx) {
        conditions.push("namespace = ?".to_string());
        bindings.push(ctx.namespace().to_string());
    }
    (conditions.join(" AND "), bindings)
}

fn bind_all<'q>(
    mut query: Query<'q, Sqlite, SqliteArguments>,
    bindings: &'q [String],
) -> Query<'q, Sqlite, SqliteArguments> {
    for binding in bindings {
        query = query.bind(binding);
    }
    query
}

/// Maps a failed upsert: a unique-index violation means another object holds the alias (or
/// node id) of `object_id`.
fn put_err(err: sqlx::Error, object_id: &str) -> RepositoryError {
    match &err {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            RepositoryError::AlreadyExists(object_id.to_string())
        }
        _ => storage_err(err),
    }
}

#[async_trait]
impl ObjectRegistryRepository for SqliteObjectRegistryRepository {
    #[instrument(skip(self, ctx, registration), fields(tenant_id = %ctx.tenant_id(), object_id = %registration.object_id))]
    async fn put(
        &self,
        ctx: &RequestContext,
        registration: &ObjectRegistration,
    ) -> RepositoryResult<()> {
        let now = self.now_unix();
        let blob = registration.encode_to_vec();
        let last_heartbeat = registration.last_heartbeat.as_ref().map(|t| t.seconds);

        sqlx::query(UPSERT)
            .bind(ctx.tenant_id())
            .bind(ctx.namespace())
            .bind(&registration.object_id)
            .bind(registration.object_type)
            .bind(&registration.object_name)
            .bind(&registration.version)
            .bind(&registration.node_id)
            .bind(&registration.grpc_address)
            .bind(&registration.object_category)
            .bind(registration.health_status)
            .bind(last_heartbeat)
            .bind(now)
            .bind(now)
            .bind(alias_column(registration))
            .bind(i64::from(max_heartbeat_failures(registration)))
            .bind(&blob)
            .bind(grpc_address_key(registration))
            .execute(&self.pool)
            .await
            .map_err(|e| put_err(e, &registration.object_id))?;
        Ok(())
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn get(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>> {
        // Heartbeat and health columns are updated separately from the blob.
        let row = sqlx::query(
            r#"
            SELECT registration_blob, last_heartbeat, health_status,
                   heartbeat_failure_count, max_heartbeat_failures
            FROM object_registrations
            WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?
            "#,
        )
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type as i32)
        .bind(object_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_err)?;

        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(Self::decode_indexed_row(&row, None)?))
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn delete(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<()> {
        sqlx::query(
            "DELETE FROM object_registrations \
             WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?",
        )
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type as i32)
        .bind(object_id)
        .execute(&self.pool)
        .await
        .map_err(storage_err)?;
        Ok(())
    }

    #[instrument(skip(self, ctx, filter), fields(tenant_id = %ctx.tenant_id()))]
    async fn discover(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        // The cursor is validated first so a bad one is refused whatever the namespace scope.
        let cursor = keyset_cursor(ctx, filter, offset)?;
        if filter.matches_no_namespace() {
            return Ok(Vec::new());
        }
        if let Some(cursor) = cursor {
            return self
                .discover_keyset(ctx, filter, cursor.key().cloned(), limit)
                .await;
        }
        let (where_clause, bindings) = filter_clause(ctx, filter);
        let sql = format!(
            "SELECT registration_blob, last_heartbeat, health_status, heartbeat_failure_count, \
             max_heartbeat_failures FROM object_registrations WHERE {where_clause} \
             ORDER BY created_at ASC LIMIT ? OFFSET ?"
        );
        let rows = bind_all(sqlx::query(sqlx::AssertSqlSafe(sql)), &bindings)
            .bind(limit as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(storage_err)?;

        let mut results = Vec::with_capacity(rows.len());
        for row in &rows {
            let registration = Self::decode_indexed_row(row, None)?;
            if filter.matches_blob_fields(&registration) {
                results.push(registration);
            }
        }
        Ok(results)
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn record_heartbeat(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        timestamp: i64,
    ) -> RepositoryResult<()> {
        // HEALTHY=1: a heartbeat clears the failure count and restores health in the same write.
        let result = sqlx::query(
            r#"
            UPDATE object_registrations
            SET last_heartbeat = ?, heartbeat_failure_count = 0, failure_slot = NULL,
                health_status = 1, updated_at = ?
            WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?
            "#,
        )
        .bind(timestamp)
        .bind(self.now_unix())
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type as i32)
        .bind(object_id)
        .execute(&self.pool)
        .await
        .map_err(storage_err)?;

        if result.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(object_id.to_string()));
        }
        Ok(())
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn update_health_status(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        status: HealthStatus,
    ) -> RepositoryResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE object_registrations
            SET health_status = ?, updated_at = ?
            WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?
            "#,
        )
        .bind(status as i32)
        .bind(self.now_unix())
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type as i32)
        .bind(object_id)
        .execute(&self.pool)
        .await
        .map_err(storage_err)?;

        if result.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(object_id.to_string()));
        }
        Ok(())
    }

    #[instrument(skip(self, ctx, filter), fields(tenant_id = %ctx.tenant_id()))]
    async fn count(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
    ) -> RepositoryResult<usize> {
        if filter.matches_no_namespace() {
            return Ok(0);
        }
        let (where_clause, bindings) = filter_clause(ctx, filter);
        let sql = format!("SELECT COUNT(*) as cnt FROM object_registrations WHERE {where_clause}");
        let row = bind_all(sqlx::query(sqlx::AssertSqlSafe(sql)), &bindings)
            .fetch_one(&self.pool)
            .await
            .map_err(storage_err)?;
        let count: i64 = row.try_get("cnt").map_err(storage_err)?;
        Ok(count as usize)
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_type = ?object_type))]
    async fn list_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<String>> {
        if let Some(own) = own_tenant_only(ctx) {
            return Ok(own);
        }
        let (where_clause, bindings) = tenant_listing_clause(ctx, object_type);
        let sql = format!(
            "SELECT DISTINCT tenant_id FROM object_registrations WHERE {where_clause} \
             ORDER BY tenant_id ASC LIMIT ? OFFSET ?"
        );
        let rows = bind_all(sqlx::query(sqlx::AssertSqlSafe(sql)), &bindings)
            .bind(limit as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(storage_err)?;
        rows.into_iter()
            .map(|row| row.try_get("tenant_id").map_err(storage_err))
            .collect()
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_type = ?object_type))]
    async fn count_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
    ) -> RepositoryResult<usize> {
        if let Some(own) = own_tenant_only(ctx) {
            return Ok(own.len());
        }
        let (where_clause, bindings) = tenant_listing_clause(ctx, object_type);
        let sql = format!(
            "SELECT COUNT(DISTINCT tenant_id) AS cnt FROM object_registrations WHERE {where_clause}"
        );
        let row = bind_all(sqlx::query(sqlx::AssertSqlSafe(sql)), &bindings)
            .fetch_one(&self.pool)
            .await
            .map_err(storage_err)?;
        let count: i64 = row.try_get("cnt").map_err(storage_err)?;
        Ok(count as usize)
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), object_id = %object_id))]
    async fn exists(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<bool> {
        let row = sqlx::query(
            "SELECT 1 FROM object_registrations \
             WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?",
        )
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type as i32)
        .bind(object_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_err)?;
        Ok(row.is_some())
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), alias = %alias))]
    async fn get_by_alias(
        &self,
        ctx: &RequestContext,
        alias: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>> {
        if alias.is_empty() {
            return Ok(None);
        }
        // The WHERE clause enforces tenant isolation, so cross-tenant alias collisions
        // cannot leak a registration.
        let row = sqlx::query(
            r#"
            SELECT registration_blob, health_status,
                   heartbeat_failure_count, max_heartbeat_failures
            FROM object_registrations
            WHERE tenant_id = ? AND namespace = ? AND alias = ?
            "#,
        )
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(alias)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_err)?;

        row.map(|row| Self::decode_indexed_row(&row, Some(0)))
            .transpose()
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    async fn record_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<HeartbeatFailure> {
        // One statement counts the failure and picks the status from the pre-update row, so a
        // concurrent heartbeat is ordered entirely before or after it. DEAD=3, DEGRADED=2.
        // Only HEALTHY (1) and DEGRADED (2) objects take failures: a DEAD or STOPPING one stays
        // so and a STARTING one has not begun heartbeating (see `HeartbeatFailure`).
        let row = sqlx::query(
            r#"
            UPDATE object_registrations
            SET heartbeat_failure_count = heartbeat_failure_count + 1,
                health_status = CASE
                    WHEN heartbeat_failure_count + 1 >= max_heartbeat_failures THEN 3
                    ELSE 2 END,
                updated_at = ?
            WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?
              AND health_status IN (1, 2)
            RETURNING heartbeat_failure_count, health_status
            "#,
        )
        .bind(self.now_unix())
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type.clone() as i32)
        .bind(object_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_err)?;

        let row = match row {
            Some(row) => row,
            // Not updated: the object is missing or not live. Report its state unchanged.
            None => sqlx::query(
                "SELECT heartbeat_failure_count, health_status FROM object_registrations \
                 WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?",
            )
            .bind(ctx.tenant_id())
            .bind(ctx.namespace())
            .bind(object_type as i32)
            .bind(object_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage_err)?
            .ok_or_else(|| RepositoryError::NotFound(object_id.to_string()))?,
        };
        Ok(HeartbeatFailure {
            failures: row
                .try_get::<i64, _>("heartbeat_failure_count")
                .map_err(storage_err)? as u32,
            status: HealthStatus::try_from(
                row.try_get::<i64, _>("health_status")
                    .map_err(storage_err)? as i32,
            )
            .unwrap_or(HealthStatus::HealthStatusUnknown),
        })
    }

    /// One statement, so the guard and the count are atomic: SQLite serialises writers, and
    /// the `WHERE` re-checks the observed heartbeat and the stored slot against the row at
    /// write time. `last_heartbeat IS ?` compares NULL equal to NULL.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    async fn record_stale_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        observed: StaleObservation,
    ) -> RepositoryResult<HeartbeatFailureOutcome> {
        let row = sqlx::query(
            r#"
            UPDATE object_registrations
            SET heartbeat_failure_count = heartbeat_failure_count + 1,
                health_status = CASE
                    WHEN heartbeat_failure_count + 1 >= max_heartbeat_failures THEN 3
                    ELSE 2 END,
                updated_at = ?,
                failure_slot = ?
            WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?
              AND health_status IN (1, 2)
              AND last_heartbeat IS ?
              AND (failure_slot IS NULL OR failure_slot < ?)
            RETURNING health_status
            "#,
        )
        .bind(self.now_unix())
        .bind(observed.slot)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type.clone() as i32)
        .bind(object_id)
        .bind(observed.last_heartbeat_secs)
        .bind(observed.slot)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_err)?;
        if let Some(row) = row {
            return Ok(HeartbeatFailureOutcome::Recorded(status_of(&row)?));
        }

        // Nothing written: report the current status, or NotFound for a missing object.
        let row = sqlx::query(
            "SELECT health_status FROM object_registrations \
             WHERE tenant_id = ? AND namespace = ? AND object_type = ? AND object_id = ?",
        )
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type as i32)
        .bind(object_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_err)?
        .ok_or_else(|| RepositoryError::NotFound(object_id.to_string()))?;
        Ok(HeartbeatFailureOutcome::AlreadyRecorded(status_of(&row)?))
    }

    fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    /// Marks every live object on `node_id` DEAD. The system scope cascades across every
    /// tenant (and every namespace unless its namespace is set); any other scope only marks the
    /// objects of its own tenant and namespace, so a tenant cannot mark another's objects.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), node_id = %node_id))]
    async fn mark_dead_by_node_id(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> RepositoryResult<u64> {
        // DEAD=3; live statuses are HEALTHY=1, DEGRADED=2, STARTING=4.
        let mut conditions = vec!["node_id = ?", "health_status IN (1, 2, 4)"];
        let mut bindings: Vec<String> = vec![node_id.to_string()];
        if !ctx.is_system_admin() {
            conditions.push("tenant_id = ?");
            bindings.push(ctx.tenant_id().to_string());
        }
        if !ctx.namespace().is_empty() {
            conditions.push("namespace = ?");
            bindings.push(ctx.namespace().to_string());
        }
        let sql = format!(
            "UPDATE object_registrations SET health_status = 3, updated_at = ? WHERE {}",
            conditions.join(" AND ")
        );
        let result = bind_all(
            sqlx::query(sqlx::AssertSqlSafe(sql)).bind(self.now_unix()),
            &bindings,
        )
        .execute(&self.pool)
        .await
        .map_err(storage_err)?;
        Ok(result.rows_affected())
    }

    /// Finds HEALTHY (1) or DEGRADED (2) registrations whose heartbeat is older than
    /// `threshold_seconds`. The system scope scans every tenant; this is how the heartbeat
    /// monitor runs.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), threshold_seconds = %threshold_seconds, limit = %limit))]
    async fn find_stale_heartbeats(
        &self,
        ctx: &RequestContext,
        threshold_seconds: i64,
        object_type: Option<ObjectType>,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>> {
        // Same clause as discover, so the scope rule (tenant of the caller unless it is the
        // system scope, a namespace only when the caller names one) cannot differ between the
        // read paths or between backends, and the type filter is part of the WHERE (applied
        // before LIMIT), so stale entries of other types cannot crowd out the ones asked for.
        let filter = DiscoverFilter {
            object_type,
            health_statuses: vec![
                HealthStatus::HealthStatusHealthy,
                HealthStatus::HealthStatusDegraded,
            ],
            last_heartbeat_before: Some(self.now_unix() - threshold_seconds),
            ..Default::default()
        };
        let (where_clause, bindings) = filter_clause(ctx, &filter);
        let sql = format!(
            "SELECT registration_blob, health_status, heartbeat_failure_count, \
             max_heartbeat_failures FROM object_registrations WHERE {where_clause} LIMIT ?"
        );
        let rows = bind_all(sqlx::query(sqlx::AssertSqlSafe(sql)), &bindings)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(storage_err)?;

        rows.iter()
            .map(|row| Self::decode_indexed_row(row, Some(1)))
            .collect()
    }
}
