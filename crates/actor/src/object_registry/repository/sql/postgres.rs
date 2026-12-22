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

//! PostgreSQL object-registry repository (production deployments).
//!
//! The `object_registrations` table is created by the unified database migrations at
//! node start-up; this repository only connects.

use super::common::{
    alias_column, decode_registration, merge_heartbeat_seconds, merge_indexed_columns,
    narrows_to_namespace, narrows_to_tenant, storage_err,
};
use crate::object_registry::repository::scope::own_tenant_only;
use crate::object_registry::repository::{
    fill_keyset_page, grpc_address_key, keyset_cursor, max_heartbeat_failures, DiscoverFilter,
    HeartbeatFailure, KeysetBatch, ObjectRegistryRepository, RepositoryError, RepositoryResult,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use plexspaces_common::{Clock, RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::{HeartbeatFailureOutcome, ObjectKey, StaleObservation};
use prost::Message;
use sqlx::postgres::{PgArguments, PgRow};
use sqlx::query::Query;
use sqlx::{Pool, Postgres, Row};
use std::sync::Arc;
use tracing::instrument;

const UPSERT: &str = r#"
    INSERT INTO object_registrations (
        tenant_id, namespace, object_id, object_type, object_name, version,
        node_id, grpc_address, object_category, health_status,
        last_heartbeat, created_at, updated_at,
        alias, max_heartbeat_failures, heartbeat_failure_count,
        registration_blob, grpc_address_key
    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, 0, $16, $17)
    ON CONFLICT(tenant_id, namespace, object_type, object_id) DO UPDATE SET
        object_name = EXCLUDED.object_name,
        version = EXCLUDED.version,
        node_id = EXCLUDED.node_id,
        grpc_address = EXCLUDED.grpc_address,
        grpc_address_key = EXCLUDED.grpc_address_key,
        object_category = EXCLUDED.object_category,
        health_status = EXCLUDED.health_status,
        last_heartbeat = EXCLUDED.last_heartbeat,
        updated_at = EXCLUDED.updated_at,
        alias = EXCLUDED.alias,
        max_heartbeat_failures = EXCLUDED.max_heartbeat_failures,
        heartbeat_failure_count = 0,
        failure_slot = NULL,
        registration_blob = EXCLUDED.registration_blob
"#;

/// PostgreSQL object registry repository (table `object_registrations`), for production.
#[derive(Clone)]
pub struct PostgresObjectRegistryRepository {
    pool: Pool<Postgres>,
    /// Source of every timestamp the repository writes or compares (`updated_at`, staleness).
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for PostgresObjectRegistryRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresObjectRegistryRepository")
            .field("pool", &self.pool)
            .finish_non_exhaustive()
    }
}

impl PostgresObjectRegistryRepository {
    /// Connects to PostgreSQL using `connection_string`; timestamps come from `clock`.
    pub async fn new(connection_string: &str, clock: Arc<dyn Clock>) -> RepositoryResult<Self> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(10)
            .connect(connection_string)
            .await
            .map_err(|e| RepositoryError::Connection(e.to_string()))?;
        Ok(Self { pool, clock })
    }

    /// The injected clock's current time as the `timestamptz` the table stores.
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(self.clock.now_ms()).unwrap_or(DateTime::<Utc>::MAX_UTC)
    }

    /// Decodes a row carrying the blob plus the indexed health columns (and the heartbeat time
    /// when selected), which are written without rewriting the blob and so are newer than it.
    ///
    /// `default_health` applies when the column cannot be read; `None` keeps the blob's value.
    fn decode_indexed_row(
        row: &PgRow,
        default_health: Option<i32>,
    ) -> RepositoryResult<ObjectRegistration> {
        let blob: Vec<u8> = row.try_get("registration_blob").map_err(storage_err)?;
        let mut registration = decode_registration(&blob)?;
        let health_status = row
            .try_get("health_status")
            .unwrap_or_else(|_| default_health.unwrap_or(registration.health_status));
        let failure_count = row
            .try_get::<i32, _>("heartbeat_failure_count")
            .unwrap_or(0);
        let max_failures = row.try_get::<i32, _>("max_heartbeat_failures").unwrap_or(3);
        merge_indexed_columns(
            &mut registration,
            health_status,
            i64::from(failure_count),
            i64::from(max_failures),
        );
        if let Ok(Some(heartbeat)) = row.try_get::<Option<DateTime<Utc>>, _>("last_heartbeat") {
            merge_heartbeat_seconds(&mut registration, heartbeat.timestamp());
        }
        Ok(registration)
    }
}

impl PostgresObjectRegistryRepository {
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
        const ORDER: &str = "ORDER BY tenant_id ASC, namespace ASC, object_type ASC, object_id ASC";
        let (where_clause, param) = filter_clause(ctx, filter);
        let first_sql = format!(
            "SELECT {COLUMNS} FROM object_registrations WHERE {where_clause} {ORDER} LIMIT ${}",
            param + 1
        );
        let next_sql = format!(
            "SELECT {COLUMNS} FROM object_registrations WHERE {where_clause} \
             AND (tenant_id, namespace, object_type, object_id) > (${}, ${}, ${}, ${}) \
             {ORDER} LIMIT ${}",
            param + 1,
            param + 2,
            param + 3,
            param + 4,
            param + 5
        );
        let (pool, first_sql, next_sql) = (&self.pool, &first_sql, &next_sql);
        fill_keyset_page(filter, limit, after, |after, size| async move {
            let rows = match &after {
                None => bind_filter(ctx, filter, first_sql),
                Some(key) => bind_filter(ctx, filter, next_sql)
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

/// The `health_status` column of `row` as a status.
fn status_of(row: &PgRow) -> RepositoryResult<HealthStatus> {
    Ok(HealthStatus::try_from(
        row.try_get::<i32, _>("health_status")
            .map_err(storage_err)?,
    )
    .unwrap_or(HealthStatus::HealthStatusUnknown))
}

/// Converts Unix seconds to the `timestamptz` the table stores; out-of-range seconds saturate
/// to the earliest or latest representable time (no clock is read here).
fn to_timestamp(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap_or(if secs < 0 {
        DateTime::<Utc>::MIN_UTC
    } else {
        DateTime::<Utc>::MAX_UTC
    })
}

/// WHERE clause for discover/count and the highest placeholder index used.
///
/// Placeholders are numbered in the order [`bind_filter`] binds them: the tenant (every scope
/// but the system scope), the namespace (when the scope names one), then the filter values.
pub(super) fn filter_clause(ctx: &RequestContext, filter: &DiscoverFilter) -> (String, usize) {
    let mut conditions = Vec::new();
    let mut param = 0;
    let mut add = |template: &str| {
        param += 1;
        conditions.push(template.replace('?', &format!("${param}")));
    };

    // Only the system scope reads across tenants; a tenant admin stays in its tenant.
    if !ctx.is_system_admin() {
        add("tenant_id = ?");
    }
    if !ctx.namespace().is_empty() {
        add("namespace = ?");
    }
    // `= ANY` of an empty array matches no row, so even a path that skipped the short-circuit
    // fails closed.
    if filter.namespaces.is_some() {
        add("namespace = ANY(?)");
    }
    if filter.object_type.is_some() {
        add("object_type = ?");
    }
    if filter.object_category.is_some() {
        add("object_category = ?");
    }
    if filter.node_id.is_some() {
        add("node_id = ?");
    }
    if filter.grpc_address_key.is_some() {
        add("grpc_address_key = ?");
    }
    if !filter.health_codes().is_empty() {
        add("health_status = ANY(?)");
    }
    if filter.last_heartbeat_before.is_some() {
        add("(last_heartbeat IS NULL OR last_heartbeat < ?)");
    }
    if filter.last_heartbeat_after.is_some() {
        add("last_heartbeat > ?");
    }
    let clause = if conditions.is_empty() {
        "TRUE".to_string()
    } else {
        conditions.join(" AND ")
    };
    (clause, param)
}

/// Binds the values of `filter_clause` in the order it numbered them.
fn bind_filter<'q>(
    ctx: &'q RequestContext,
    filter: &'q DiscoverFilter,
    sql: &'q str,
) -> Query<'q, Postgres, PgArguments> {
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    if !ctx.is_system_admin() {
        query = query.bind(ctx.tenant_id());
    }
    if !ctx.namespace().is_empty() {
        query = query.bind(ctx.namespace());
    }
    if let Some(namespaces) = &filter.namespaces {
        query = query.bind(namespaces);
    }
    if let Some(object_type) = filter.object_type.as_ref() {
        query = query.bind(object_type.clone() as i32);
    }
    if let Some(category) = &filter.object_category {
        query = query.bind(category);
    }
    if let Some(node_id) = &filter.node_id {
        query = query.bind(node_id);
    }
    if let Some(key) = &filter.grpc_address_key {
        query = query.bind(key);
    }
    let health = filter.health_codes();
    if !health.is_empty() {
        query = query.bind(health);
    }
    if let Some(before) = filter.last_heartbeat_before {
        query = query.bind(to_timestamp(before));
    }
    if let Some(after) = filter.last_heartbeat_after {
        query = query.bind(to_timestamp(after));
    }
    query
}

/// WHERE clause for the distinct-tenant queries (`$1` is the object type) and the highest
/// placeholder index used.
pub(super) fn tenant_listing_clause(ctx: &RequestContext) -> (String, usize) {
    let mut conditions = vec!["object_type = $1".to_string()];
    let mut param = 1;
    // Admin sees all tenants, so their own tenant_id is not a filter.
    if narrows_to_tenant(ctx) {
        param += 1;
        conditions.push(format!("tenant_id = ${param}"));
    }
    if narrows_to_namespace(ctx) {
        param += 1;
        conditions.push(format!("namespace = ${param}"));
    }
    (conditions.join(" AND "), param)
}

/// Binds the object type, then tenant and namespace when `tenant_listing_clause` used them.
fn bind_tenant_listing<'q>(
    ctx: &'q RequestContext,
    object_type: ObjectType,
    sql: &'q str,
) -> Query<'q, Postgres, PgArguments> {
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(object_type as i32);
    if narrows_to_tenant(ctx) {
        query = query.bind(ctx.tenant_id());
    }
    if narrows_to_namespace(ctx) {
        query = query.bind(ctx.namespace());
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
impl ObjectRegistryRepository for PostgresObjectRegistryRepository {
    #[instrument(skip(self, ctx, registration), fields(tenant_id = %ctx.tenant_id(), object_id = %registration.object_id))]
    async fn put(
        &self,
        ctx: &RequestContext,
        registration: &ObjectRegistration,
    ) -> RepositoryResult<()> {
        let now = self.now();
        let blob = registration.encode_to_vec();
        let last_heartbeat = registration
            .last_heartbeat
            .as_ref()
            .map(|t| DateTime::from_timestamp(t.seconds, 0).unwrap_or(now));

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
            .bind(max_heartbeat_failures(registration) as i32)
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
            WHERE tenant_id = $1 AND namespace = $2 AND object_type = $3 AND object_id = $4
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
             WHERE tenant_id = $1 AND namespace = $2 AND object_type = $3 AND object_id = $4",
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
        let (where_clause, param) = filter_clause(ctx, filter);
        let sql = format!(
            "SELECT registration_blob, last_heartbeat, health_status, heartbeat_failure_count, \
             max_heartbeat_failures FROM object_registrations WHERE {where_clause} \
             ORDER BY created_at ASC LIMIT ${} OFFSET ${}",
            param + 1,
            param + 2
        );
        let rows = bind_filter(ctx, filter, &sql)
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
            SET last_heartbeat = $1, heartbeat_failure_count = 0, failure_slot = NULL,
                health_status = 1, updated_at = $2
            WHERE tenant_id = $3 AND namespace = $4 AND object_type = $5 AND object_id = $6
            "#,
        )
        .bind(to_timestamp(timestamp))
        .bind(self.now())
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
            SET health_status = $1, updated_at = $2
            WHERE tenant_id = $3 AND namespace = $4 AND object_type = $5 AND object_id = $6
            "#,
        )
        .bind(status as i32)
        .bind(self.now())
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
        let (where_clause, _) = filter_clause(ctx, filter);
        let sql = format!("SELECT COUNT(*) as cnt FROM object_registrations WHERE {where_clause}");
        let row = bind_filter(ctx, filter, &sql)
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
        let (where_clause, param) = tenant_listing_clause(ctx);
        let sql = format!(
            "SELECT DISTINCT tenant_id FROM object_registrations WHERE {where_clause} \
             ORDER BY tenant_id ASC LIMIT ${} OFFSET ${}",
            param + 1,
            param + 2
        );
        let rows = bind_tenant_listing(ctx, object_type, &sql)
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
        let (where_clause, _) = tenant_listing_clause(ctx);
        let sql = format!(
            "SELECT COUNT(DISTINCT tenant_id) AS cnt FROM object_registrations WHERE {where_clause}"
        );
        let row = bind_tenant_listing(ctx, object_type, &sql)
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
             WHERE tenant_id = $1 AND namespace = $2 AND object_type = $3 AND object_id = $4",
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
        let row = sqlx::query(
            r#"
            SELECT registration_blob, health_status,
                   heartbeat_failure_count, max_heartbeat_failures
            FROM object_registrations
            WHERE tenant_id = $1 AND namespace = $2 AND alias = $3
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
                updated_at = $1
            WHERE tenant_id = $2 AND namespace = $3 AND object_type = $4 AND object_id = $5
              AND health_status IN (1, 2)
            RETURNING heartbeat_failure_count, health_status
            "#,
        )
        .bind(self.now())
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
                 WHERE tenant_id = $1 AND namespace = $2 AND object_type = $3 AND object_id = $4",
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
                .try_get::<i32, _>("heartbeat_failure_count")
                .map_err(storage_err)? as u32,
            status: HealthStatus::try_from(
                row.try_get::<i32, _>("health_status")
                    .map_err(storage_err)?,
            )
            .unwrap_or(HealthStatus::HealthStatusUnknown),
        })
    }

    /// One statement, so the guard and the count are atomic: the `WHERE` is re-evaluated by
    /// PostgreSQL against the committed row after waiting for a concurrent writer of that row.
    /// `IS NOT DISTINCT FROM` compares NULL equal to NULL.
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
                updated_at = $1,
                failure_slot = $2
            WHERE tenant_id = $3 AND namespace = $4 AND object_type = $5 AND object_id = $6
              AND health_status IN (1, 2)
              AND last_heartbeat IS NOT DISTINCT FROM $7
              AND (failure_slot IS NULL OR failure_slot < $2)
            RETURNING health_status
            "#,
        )
        .bind(self.now())
        .bind(observed.slot)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(object_type.clone() as i32)
        .bind(object_id)
        .bind(observed.last_heartbeat_secs.map(to_timestamp))
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_err)?;
        if let Some(row) = row {
            return Ok(HeartbeatFailureOutcome::Recorded(status_of(&row)?));
        }

        // Nothing written: report the current status, or NotFound for a missing object.
        let row = sqlx::query(
            "SELECT health_status FROM object_registrations \
             WHERE tenant_id = $1 AND namespace = $2 AND object_type = $3 AND object_id = $4",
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
        // DEAD=3; live statuses are HEALTHY=1, DEGRADED=2, STARTING=4. $1 is the update time,
        // $2 the node, then the optional tenant and namespace.
        let mut conditions = vec![
            "node_id = $2".to_string(),
            "health_status IN (1, 2, 4)".to_string(),
        ];
        let mut param = 2;
        if !ctx.is_system_admin() {
            param += 1;
            conditions.push(format!("tenant_id = ${param}"));
        }
        if !ctx.namespace().is_empty() {
            param += 1;
            conditions.push(format!("namespace = ${param}"));
        }
        let sql = format!(
            "UPDATE object_registrations SET health_status = 3, updated_at = $1 WHERE {}",
            conditions.join(" AND ")
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(self.now())
            .bind(node_id);
        if !ctx.is_system_admin() {
            query = query.bind(ctx.tenant_id());
        }
        if !ctx.namespace().is_empty() {
            query = query.bind(ctx.namespace());
        }
        let result = query.execute(&self.pool).await.map_err(storage_err)?;
        Ok(result.rows_affected())
    }

    /// Finds HEALTHY or DEGRADED registrations whose heartbeat is older than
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
        // Same clause as discover, so the type filter is part of the WHERE (applied before
        // LIMIT) and the tenant scoping cannot drift from the other read paths.
        let filter = DiscoverFilter {
            object_type,
            health_statuses: vec![
                HealthStatus::HealthStatusHealthy,
                HealthStatus::HealthStatusDegraded,
            ],
            last_heartbeat_before: Some(self.clock.now_ms() / 1000 - threshold_seconds),
            ..Default::default()
        };
        let (clause, params) = filter_clause(ctx, &filter);
        let sql = format!(
            "SELECT registration_blob, health_status, heartbeat_failure_count, \
             max_heartbeat_failures FROM object_registrations WHERE {clause} LIMIT ${}",
            params + 1
        );
        let rows = bind_filter(ctx, &filter, &sql)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(storage_err)?;

        rows.iter()
            .map(|row| Self::decode_indexed_row(row, Some(1)))
            .collect()
    }
}
