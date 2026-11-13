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

//! SQL-based scheduling state store implementations (SQLite and PostgreSQL).

use crate::state_store::SchedulingStateStore;
use async_trait::async_trait;
use base64::{engine::general_purpose, Engine as _};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::scheduling::v1::{SchedulingRequest, SchedulingStatus};
use plexspaces_proto::v1::actor::ActorResourceRequirements;
use prost::Message;
use sqlx::{Pool, Sqlite};
use std::error::Error;
use std::str::FromStr;

/// SQLite-based scheduling state store.
#[derive(Clone)]
pub struct SqliteSchedulingStateStore {
    pool: Pool<Sqlite>,
}

impl SqliteSchedulingStateStore {
    /// Create a new SQLite scheduling state store.
    ///
    /// ## Arguments
    /// - `path`: Database file path (use ":memory:" for in-memory database)
    pub async fn new(path: &str) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let connection_string = format!("sqlite:{}", path);

        tracing::debug!(
            db_path = %path,
            connection_string = %connection_string,
            "Creating SQLite scheduler state store"
        );

        // The schema below is the store's own, so open without the unified migrations.
        let options = sqlx::sqlite::SqliteConnectOptions::from_str(&connection_string)?;
        let pool = plexspaces_db::connect_sqlite_pool(options, 1).await?;

        // For SQLite, use manual CREATE TABLE to avoid migration conflicts when sharing database
        // with other crates (keyvalue, blob, etc.). PostgreSQL uses sqlx::migrate!().
        let mut conn = pool.acquire().await.map_err(|e| {
            format!(
                "Failed to acquire connection for scheduler migration: {}",
                e
            )
        })?;

        tracing::debug!(
            db_path = %path,
            "Creating scheduler tables and indexes"
        );

        // Create table (SQLite uses INTEGER for Unix timestamps, not TIMESTAMP)
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS scheduling_requests (
                request_id TEXT NOT NULL,
                status TEXT NOT NULL,
                requirements_json TEXT NOT NULL,
                namespace TEXT NOT NULL,
                tenant_id TEXT NOT NULL,
                selected_node_id TEXT,
                actor_id TEXT,
                error_message TEXT,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                scheduled_at INTEGER,
                completed_at INTEGER,
                updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                metadata_json TEXT,
                PRIMARY KEY (tenant_id, namespace, request_id)
            )
            "#,
        )
        .execute(&mut *conn)
        .await
        .map_err(|e| format!("Scheduler migration CREATE TABLE failed: {}", e))?;

        tracing::debug!("Created scheduling_requests table");

        // Create indexes
        for (idx_name, idx_sql) in [
            (
                "idx_scheduling_requests_status",
                "CREATE INDEX IF NOT EXISTS idx_scheduling_requests_status ON scheduling_requests(status)",
            ),
            (
                "idx_scheduling_requests_created",
                "CREATE INDEX IF NOT EXISTS idx_scheduling_requests_created ON scheduling_requests(created_at DESC)",
            ),
            (
                "idx_scheduling_requests_node",
                "CREATE INDEX IF NOT EXISTS idx_scheduling_requests_node ON scheduling_requests(selected_node_id) WHERE selected_node_id IS NOT NULL",
            ),
            (
                "idx_scheduling_requests_actor",
                "CREATE INDEX IF NOT EXISTS idx_scheduling_requests_actor ON scheduling_requests(actor_id) WHERE actor_id IS NOT NULL",
            ),
        ] {
            sqlx::query(idx_sql)
                .execute(&mut *conn)
                .await
                .map_err(|e| format!("Scheduler migration failed to create index {}: {}", idx_name, e))?;
            tracing::debug!(index = %idx_name, "Created scheduler index");
        }

        tracing::info!(
            db_path = %path,
            table = "scheduling_requests",
            backend = "SQLite",
            "Scheduler state store initialized"
        );

        Ok(Self { pool })
    }

    /// Create in-memory store for testing
    pub async fn new_in_memory() -> Result<Self, Box<dyn Error + Send + Sync>> {
        Self::new(":memory:").await
    }
}

#[async_trait]
impl SchedulingStateStore for SqliteSchedulingStateStore {
    async fn store_request(
        &self,
        ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        // Validate tenant/namespace match
        if request.tenant_id != ctx.tenant_id() || request.namespace != ctx.namespace() {
            return Err(format!(
                "Request tenant_id/namespace ({}/{}) does not match context ({}/{})",
                request.tenant_id,
                request.namespace,
                ctx.tenant_id(),
                ctx.namespace()
            )
            .into());
        }
        // Serialize requirements (using prost Message encoding, then base64)
        let requirements_json = if let Some(ref req) = request.requirements {
            let mut buf = Vec::new();
            req.encode(&mut buf)?;
            general_purpose::STANDARD.encode(&buf)
        } else {
            return Err("requirements field is required".into());
        };

        // Convert status to string
        let status_str = match SchedulingStatus::try_from(request.status) {
            Ok(SchedulingStatus::SchedulingStatusPending) => "PENDING",
            Ok(SchedulingStatus::SchedulingStatusScheduled) => "SCHEDULED",
            Ok(SchedulingStatus::SchedulingStatusFailed) => "FAILED",
            _ => "UNSPECIFIED",
        };

        // Convert timestamp to Unix seconds
        let created_at_secs = request.created_at.map(|ts| ts.seconds).unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
        });

        sqlx::query(
            r#"
            INSERT INTO scheduling_requests
            (request_id, status, requirements_json, namespace, tenant_id,
             selected_node_id, actor_id, error_message, metadata_json,
             created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&request.request_id)
        .bind(status_str)
        .bind(&requirements_json)
        .bind(&request.namespace)
        .bind(&request.tenant_id)
        .bind(&request.selected_node_id)
        .bind(&request.actor_id)
        .bind(&request.error_message)
        .bind(None::<String>) // metadata_json - not in proto, but kept in schema for extensibility
        .bind(created_at_secs)
        .bind(created_at_secs) // updated_at same as created_at initially
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                Box::new(super::RequestAlreadyExists(request.request_id.clone()))
                    as Box<dyn Error + Send + Sync>
            }
            other => other.into(),
        })?;

        Ok(())
    }

    async fn get_request(
        &self,
        ctx: &RequestContext,
        request_id: &str,
    ) -> Result<Option<SchedulingRequest>, Box<dyn Error + Send + Sync>> {
        let row = sqlx::query(
            r#"
            SELECT request_id, status, requirements_json, namespace, tenant_id,
                   selected_node_id, actor_id, error_message, metadata_json,
                   created_at, scheduled_at, completed_at
            FROM scheduling_requests
            WHERE request_id = ? AND tenant_id = ? AND namespace = ?
            "#,
        )
        .bind(request_id)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            Ok(Some(row_to_scheduling_request(row)?))
        } else {
            Ok(None)
        }
    }

    async fn update_request(
        &self,
        ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        // Validate tenant/namespace match
        if request.tenant_id != ctx.tenant_id() || request.namespace != ctx.namespace() {
            return Err(format!(
                "Request tenant_id/namespace ({}/{}) does not match context ({}/{})",
                request.tenant_id,
                request.namespace,
                ctx.tenant_id(),
                ctx.namespace()
            )
            .into());
        }
        // Serialize requirements (using prost Message encoding, then base64)
        let requirements_json = if let Some(ref req) = request.requirements {
            let mut buf = Vec::new();
            req.encode(&mut buf)?;
            general_purpose::STANDARD.encode(&buf)
        } else {
            return Err("requirements field is required".into());
        };

        // Convert status to string
        let status_str = match SchedulingStatus::try_from(request.status) {
            Ok(SchedulingStatus::SchedulingStatusPending) => "PENDING",
            Ok(SchedulingStatus::SchedulingStatusScheduled) => "SCHEDULED",
            Ok(SchedulingStatus::SchedulingStatusFailed) => "FAILED",
            _ => "UNSPECIFIED",
        };

        // Convert timestamps to Unix seconds (SQLite stores as INTEGER or TEXT)
        // For now, we'll store as Unix timestamp (seconds since epoch)
        let scheduled_at_secs = request.scheduled_at.map(|ts| ts.seconds);
        let completed_at_secs = request.completed_at.map(|ts| ts.seconds);

        sqlx::query(
            r#"
            UPDATE scheduling_requests
            SET status = ?,
                requirements_json = ?,
                namespace = ?,
                tenant_id = ?,
                selected_node_id = ?,
                actor_id = ?,
                error_message = ?,
                scheduled_at = COALESCE(?, CASE WHEN ? = 'SCHEDULED' AND scheduled_at IS NULL THEN CAST(strftime('%s', 'now') AS INTEGER) ELSE scheduled_at END),
                completed_at = COALESCE(?, CASE WHEN ? IN ('SCHEDULED', 'FAILED') AND completed_at IS NULL THEN CAST(strftime('%s', 'now') AS INTEGER) ELSE completed_at END),
                updated_at = CAST(strftime('%s', 'now') AS INTEGER)
            WHERE request_id = ? AND tenant_id = ? AND namespace = ?
            "#,
        )
        .bind(status_str)
        .bind(&requirements_json)
        .bind(&request.namespace)
        .bind(&request.tenant_id)
        .bind(&request.selected_node_id)
        .bind(&request.actor_id)
        .bind(&request.error_message)
        .bind(scheduled_at_secs)
        .bind(status_str)
        .bind(completed_at_secs)
        .bind(status_str)
        .bind(&request.request_id)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn query_pending_requests(
        &self,
        ctx: &RequestContext,
    ) -> Result<Vec<SchedulingRequest>, Box<dyn Error + Send + Sync>> {
        let rows = sqlx::query(
            r#"
            SELECT request_id, status, requirements_json, namespace, tenant_id,
                   selected_node_id, actor_id, error_message, metadata_json,
                   created_at, scheduled_at, completed_at
            FROM scheduling_requests
            WHERE status = 'PENDING' AND tenant_id = ? AND namespace = ?
            ORDER BY created_at ASC
            "#,
        )
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .fetch_all(&self.pool)
        .await?;

        let mut requests = Vec::new();
        for row in rows {
            requests.push(row_to_scheduling_request(row)?);
        }

        Ok(requests)
    }
}

// Helper to convert SQL row to SchedulingRequest
fn row_to_scheduling_request(
    row: sqlx::sqlite::SqliteRow,
) -> Result<SchedulingRequest, Box<dyn Error + Send + Sync>> {
    use sqlx::Row;

    let request_id: String = row.get("request_id");
    let status_str: String = row.get("status");
    let requirements_json: String = row.get("requirements_json");
    let namespace: Option<String> = row.get("namespace");
    let tenant_id: Option<String> = row.get("tenant_id");
    let selected_node_id: Option<String> = row.get("selected_node_id");
    let actor_id: Option<String> = row.get("actor_id");
    let error_message: Option<String> = row.get("error_message");
    let _metadata_json: Option<String> = row.get("metadata_json");

    // Parse status
    let status = match status_str.as_str() {
        "PENDING" => SchedulingStatus::SchedulingStatusPending as i32,
        "SCHEDULED" => SchedulingStatus::SchedulingStatusScheduled as i32,
        "FAILED" => SchedulingStatus::SchedulingStatusFailed as i32,
        _ => SchedulingStatus::SchedulingStatusUnspecified as i32,
    };

    // Parse requirements (proto message - decode from base64)
    let requirements_bytes = general_purpose::STANDARD.decode(&requirements_json)?;
    let requirements = ActorResourceRequirements::decode(requirements_bytes.as_slice())?;

    // Parse timestamps from row
    let created_at: Option<i64> = row.try_get("created_at").ok();
    let scheduled_at: Option<i64> = row.try_get("scheduled_at").ok();
    let completed_at: Option<i64> = row.try_get("completed_at").ok();

    // Convert Unix timestamps to protobuf Timestamp
    let created_at_ts = created_at.map(|secs| plexspaces_proto::prost_types::Timestamp {
        seconds: secs,
        nanos: 0,
    });
    let scheduled_at_ts = scheduled_at.map(|secs| plexspaces_proto::prost_types::Timestamp {
        seconds: secs,
        nanos: 0,
    });
    let completed_at_ts = completed_at.map(|secs| plexspaces_proto::prost_types::Timestamp {
        seconds: secs,
        nanos: 0,
    });

    // namespace and tenant_id are required - return error if missing from DB
    let namespace = namespace.ok_or_else(|| {
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "namespace is required in SchedulingRequest but was NULL in database",
        )) as Box<dyn Error + Send + Sync>
    })?;
    let tenant_id = tenant_id.ok_or_else(|| {
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "tenant_id is required in SchedulingRequest but was NULL in database",
        )) as Box<dyn Error + Send + Sync>
    })?;

    Ok(SchedulingRequest {
        request_id,
        requirements: Some(requirements),
        namespace,
        tenant_id,
        status,
        selected_node_id: selected_node_id.unwrap_or_default(),
        actor_id: actor_id.unwrap_or_default(),
        error_message: error_message.unwrap_or_default(),
        created_at: created_at_ts,
        scheduled_at: scheduled_at_ts,
        completed_at: completed_at_ts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_store_uses_the_shared_sqlite_pool_settings() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteSchedulingStateStore::new(dir.path().join("scheduler.db").to_str().unwrap())
            .await
            .unwrap();
        let busy: i64 = sqlx::query_scalar("PRAGMA busy_timeout").fetch_one(&store.pool).await.unwrap();
        let checkpoint: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint").fetch_one(&store.pool).await.unwrap();
        assert_eq!(busy, plexspaces_db::SQLITE_BUSY_TIMEOUT.as_millis() as i64);
        assert_eq!(checkpoint, 1000);
    }
}
