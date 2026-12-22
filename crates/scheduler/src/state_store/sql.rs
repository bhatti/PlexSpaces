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

use crate::state_store::{backend_error as backend, SchedulingStateStore, SchedulingStoreError};
use async_trait::async_trait;
use base64::{engine::general_purpose, Engine as _};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::Clock;
use plexspaces_proto::scheduling::v1::{SchedulingRequest, SchedulingStatus};
use plexspaces_proto::v1::actor::ActorResourceRequirements;
use prost::Message;
use sqlx::{Pool, Sqlite};
use std::error::Error;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// SQLite-based scheduling state store.
#[derive(Clone)]
pub struct SqliteSchedulingStateStore {
    pool: Pool<Sqlite>,
    /// Times claim expiry (never the database's own clock, so tests can move it).
    clock: Arc<dyn Clock>,
}

fn status_to_str(status: i32) -> &'static str {
    match SchedulingStatus::try_from(status) {
        Ok(SchedulingStatus::SchedulingStatusPending) => "PENDING",
        Ok(SchedulingStatus::SchedulingStatusScheduled) => "SCHEDULED",
        Ok(SchedulingStatus::SchedulingStatusFailed) => "FAILED",
        Ok(SchedulingStatus::SchedulingStatusClaimed) => "CLAIMED",
        _ => "UNSPECIFIED",
    }
}

/// The claim expiry of a request as epoch milliseconds, `None` when it holds no claim.
fn claim_expiry_ms(request: &SchedulingRequest) -> Option<i64> {
    request
        .claim_expires_at
        .as_ref()
        .map(|ts| ts.seconds * 1000 + i64::from(ts.nanos) / 1_000_000)
}

fn claimed_by(request: &SchedulingRequest) -> Option<&str> {
    Some(request.claimed_by.as_str()).filter(|claimant| !claimant.is_empty())
}

impl SqliteSchedulingStateStore {
    /// Create a new SQLite scheduling state store.
    ///
    /// `path` is the database file (`":memory:"` for tests); `clock` is the time source of
    /// claim expiry.
    pub async fn new(
        path: &str,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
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
                requirements_proto_b64 TEXT NOT NULL,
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
                claimed_by TEXT,
                claim_expires_at_ms INTEGER,
                attempts INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (tenant_id, namespace, request_id)
            )
            "#,
        )
        .execute(&mut *conn)
        .await
        .map_err(|e| format!("Scheduler migration CREATE TABLE failed: {}", e))?;

        verify_columns(&mut conn).await?;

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
                "idx_scheduling_requests_status_created",
                "CREATE INDEX IF NOT EXISTS idx_scheduling_requests_status_created ON scheduling_requests(status, created_at)",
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

        Ok(Self { pool, clock })
    }

    /// Create in-memory store for testing
    pub async fn new_in_memory(
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        Self::new(":memory:", clock).await
    }
}

#[async_trait]
impl SchedulingStateStore for SqliteSchedulingStateStore {
    async fn store_request(
        &self,
        ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> Result<(), SchedulingStoreError> {
        // Validate tenant/namespace match
        if request.tenant_id != ctx.tenant_id() || request.namespace != ctx.namespace() {
            return Err(SchedulingStoreError::scope_mismatch(&request, ctx));
        }
        // Serialize requirements (using prost Message encoding, then base64)
        let requirements_proto_b64 = if let Some(ref req) = request.requirements {
            let mut buf = Vec::new();
            req.encode(&mut buf).map_err(backend)?;
            general_purpose::STANDARD.encode(&buf)
        } else {
            return Err(SchedulingStoreError::InvalidRequest(
                "requirements field is required".to_string(),
            ));
        };

        let status_str = status_to_str(request.status);

        // Convert timestamp to Unix seconds
        let created_at_secs = request
            .created_at
            .map(|ts| ts.seconds)
            .unwrap_or_else(|| self.clock.now_ms() / 1000);

        sqlx::query(
            r#"
            INSERT INTO scheduling_requests
            (request_id, status, requirements_proto_b64, namespace, tenant_id,
             selected_node_id, actor_id, error_message, metadata_json,
             created_at, updated_at, claimed_by, claim_expires_at_ms)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&request.request_id)
        .bind(status_str)
        .bind(&requirements_proto_b64)
        .bind(&request.namespace)
        .bind(&request.tenant_id)
        .bind(&request.selected_node_id)
        .bind(&request.actor_id)
        .bind(&request.error_message)
        .bind(None::<String>) // metadata_json - not in proto, but kept in schema for extensibility
        .bind(created_at_secs)
        .bind(created_at_secs) // updated_at same as created_at initially
        .bind(claimed_by(&request))
        .bind(claim_expiry_ms(&request))
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                SchedulingStoreError::already_exists(&request.request_id)
            }
            other => backend(other),
        })?;

        Ok(())
    }

    async fn get_request(
        &self,
        ctx: &RequestContext,
        request_id: &str,
    ) -> Result<Option<SchedulingRequest>, SchedulingStoreError> {
        let row = sqlx::query(
            r#"
            SELECT request_id, status, requirements_proto_b64, namespace, tenant_id,
                   selected_node_id, actor_id, error_message, metadata_json,
                   created_at, scheduled_at, completed_at, claimed_by, claim_expires_at_ms, attempts
            FROM scheduling_requests
            WHERE request_id = ? AND tenant_id = ? AND namespace = ?
            "#,
        )
        .bind(request_id)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .fetch_optional(&self.pool)
        .await
        .map_err(backend)?;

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
    ) -> Result<(), SchedulingStoreError> {
        // Validate tenant/namespace match
        if request.tenant_id != ctx.tenant_id() || request.namespace != ctx.namespace() {
            return Err(SchedulingStoreError::scope_mismatch(&request, ctx));
        }
        // Serialize requirements (using prost Message encoding, then base64)
        let requirements_proto_b64 = if let Some(ref req) = request.requirements {
            let mut buf = Vec::new();
            req.encode(&mut buf).map_err(backend)?;
            general_purpose::STANDARD.encode(&buf)
        } else {
            return Err(SchedulingStoreError::InvalidRequest(
                "requirements field is required".to_string(),
            ));
        };

        let status_str = status_to_str(request.status);

        // Convert timestamps to Unix seconds (SQLite stores as INTEGER or TEXT)
        // For now, we'll store as Unix timestamp (seconds since epoch)
        let scheduled_at_secs = request.scheduled_at.map(|ts| ts.seconds);
        let completed_at_secs = request.completed_at.map(|ts| ts.seconds);

        let result = sqlx::query(
            r#"
            UPDATE scheduling_requests
            SET status = ?,
                requirements_proto_b64 = ?,
                namespace = ?,
                tenant_id = ?,
                selected_node_id = ?,
                actor_id = ?,
                error_message = ?,
                scheduled_at = COALESCE(?, CASE WHEN ? = 'SCHEDULED' AND scheduled_at IS NULL THEN CAST(strftime('%s', 'now') AS INTEGER) ELSE scheduled_at END),
                completed_at = COALESCE(?, CASE WHEN ? IN ('SCHEDULED', 'FAILED') AND completed_at IS NULL THEN CAST(strftime('%s', 'now') AS INTEGER) ELSE completed_at END),
                updated_at = CAST(strftime('%s', 'now') AS INTEGER),
                claimed_by = ?,
                claim_expires_at_ms = ?
            WHERE request_id = ? AND tenant_id = ? AND namespace = ?
            "#,
        )
        .bind(status_str)
        .bind(&requirements_proto_b64)
        .bind(&request.namespace)
        .bind(&request.tenant_id)
        .bind(&request.selected_node_id)
        .bind(&request.actor_id)
        .bind(&request.error_message)
        .bind(scheduled_at_secs)
        .bind(status_str)
        .bind(completed_at_secs)
        .bind(status_str)
        .bind(claimed_by(&request))
        .bind(claim_expiry_ms(&request))
        .bind(&request.request_id)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        if result.rows_affected() == 0 {
            return Err(not_found(&request.request_id));
        }

        Ok(())
    }

    async fn query_pending_requests(
        &self,
        ctx: &RequestContext,
        limit: u32,
    ) -> Result<Vec<SchedulingRequest>, SchedulingStoreError> {
        // Only the system scope reads across tenants; every other context sees its own scope.
        let all_tenants = ctx.is_system_admin();
        let rows = sqlx::query(
            r#"
            SELECT request_id, status, requirements_proto_b64, namespace, tenant_id,
                   selected_node_id, actor_id, error_message, metadata_json,
                   created_at, scheduled_at, completed_at, claimed_by, claim_expires_at_ms, attempts
            FROM scheduling_requests
            WHERE (status = 'PENDING' OR (status = 'CLAIMED' AND claim_expires_at_ms < ?))
              AND (? OR (tenant_id = ? AND namespace = ?))
            ORDER BY created_at ASC, request_id ASC
            LIMIT ?
            "#,
        )
        .bind(self.clock.now_ms())
        .bind(all_tenants)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;

        let mut requests = Vec::new();
        for row in rows {
            requests.push(row_to_scheduling_request(row)?);
        }

        Ok(requests)
    }

    async fn claim_request(
        &self,
        ctx: &RequestContext,
        request_id: &str,
        claimant: &str,
        lease: Duration,
    ) -> Result<bool, SchedulingStoreError> {
        let now_ms = self.clock.now_ms();
        let lease_ms = i64::try_from(lease.as_millis()).unwrap_or(i64::MAX);
        let expires_ms = now_ms.saturating_add(lease_ms);
        let result = sqlx::query(
            r#"
            UPDATE scheduling_requests
            SET status = 'CLAIMED', claimed_by = ?, claim_expires_at_ms = ?, updated_at = ?,
                attempts = attempts + 1
            WHERE request_id = ? AND tenant_id = ? AND namespace = ?
              AND (status = 'PENDING' OR (status = 'CLAIMED' AND claim_expires_at_ms < ?))
            "#,
        )
        .bind(claimant)
        .bind(expires_ms)
        .bind(now_ms / 1000)
        .bind(request_id)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(now_ms)
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        if result.rows_affected() == 1 {
            return Ok(true);
        }
        // Not claimed: either it is not claimable any more, or it is not in this scope.
        match self.get_request(ctx, request_id).await? {
            Some(_) => Ok(false),
            None => Err(not_found(request_id)),
        }
    }

    async fn finish_request(
        &self,
        ctx: &RequestContext,
        request: &SchedulingRequest,
        claimant: &str,
    ) -> Result<bool, SchedulingStoreError> {
        if request.tenant_id != ctx.tenant_id() || request.namespace != ctx.namespace() {
            return Err(SchedulingStoreError::scope_mismatch(request, ctx));
        }
        super::check_outcome_status(request.status)?;
        let status_str = status_to_str(request.status);
        let now_secs = self.clock.now_ms() / 1000;
        // The claim condition and the outcome are one statement: a lapsed claim that another
        // scheduler took over matches no row.
        let result = sqlx::query(
            r#"
            UPDATE scheduling_requests
            SET status = ?,
                selected_node_id = ?,
                actor_id = ?,
                error_message = ?,
                scheduled_at = COALESCE(?, scheduled_at),
                completed_at = COALESCE(?, ?),
                updated_at = ?,
                claimed_by = NULL,
                claim_expires_at_ms = NULL
            WHERE request_id = ? AND tenant_id = ? AND namespace = ?
              AND status = 'CLAIMED' AND claimed_by = ?
            "#,
        )
        .bind(status_str)
        .bind(&request.selected_node_id)
        .bind(&request.actor_id)
        .bind(&request.error_message)
        .bind(request.scheduled_at.map(|ts| ts.seconds))
        .bind(request.completed_at.map(|ts| ts.seconds))
        .bind(now_secs)
        .bind(now_secs)
        .bind(&request.request_id)
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(claimant)
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        if result.rows_affected() == 1 {
            return Ok(true);
        }
        // Nothing written: the claim was lost, or the request is not in this scope.
        match self.get_request(ctx, &request.request_id).await? {
            Some(_) => Ok(false),
            None => Err(not_found(&request.request_id)),
        }
    }
}

/// Columns the store reads and writes; a table without one predates this schema.
const REQUIRED_COLUMNS: [&str; 3] = ["claimed_by", "claim_expires_at_ms", "attempts"];

/// Fails with the missing column names when `scheduling_requests` was created by an older
/// schema (for example a shared database whose migration 007 ran first).
async fn verify_columns(
    conn: &mut sqlx::SqliteConnection,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use sqlx::Row;
    let rows = sqlx::query("PRAGMA table_info(scheduling_requests)")
        .fetch_all(&mut *conn)
        .await?;
    let present: Vec<String> = rows
        .iter()
        .map(|row| row.get::<String, _>("name"))
        .collect();
    let missing: Vec<&str> = REQUIRED_COLUMNS
        .into_iter()
        .filter(|c| !present.iter().any(|p| p == c))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "table scheduling_requests lacks column(s) {}: it was created by an older schema; \
         recreate it from db/migrations/sqlite/007_scheduling_requests.up.sql",
        missing.join(", ")
    )
    .into())
}

fn not_found(request_id: &str) -> SchedulingStoreError {
    SchedulingStoreError::NotFound(format!("Request {} not found", request_id))
}

// Helper to convert SQL row to SchedulingRequest
fn row_to_scheduling_request(
    row: sqlx::sqlite::SqliteRow,
) -> Result<SchedulingRequest, SchedulingStoreError> {
    use sqlx::Row;

    let request_id: String = row.get("request_id");
    let status_str: String = row.get("status");
    let requirements_proto_b64: String = row.get("requirements_proto_b64");
    let namespace: Option<String> = row.get("namespace");
    let tenant_id: Option<String> = row.get("tenant_id");
    let selected_node_id: Option<String> = row.get("selected_node_id");
    let actor_id: Option<String> = row.get("actor_id");
    let error_message: Option<String> = row.get("error_message");
    let _metadata_json: Option<String> = row.get("metadata_json");
    let claimed_by: Option<String> = row.get("claimed_by");
    let claim_expires_at_ms: Option<i64> = row.get("claim_expires_at_ms");
    let attempts: i64 = row.get("attempts");

    // Parse status
    let status = match status_str.as_str() {
        "PENDING" => SchedulingStatus::SchedulingStatusPending as i32,
        "SCHEDULED" => SchedulingStatus::SchedulingStatusScheduled as i32,
        "FAILED" => SchedulingStatus::SchedulingStatusFailed as i32,
        "CLAIMED" => SchedulingStatus::SchedulingStatusClaimed as i32,
        _ => SchedulingStatus::SchedulingStatusUnspecified as i32,
    };

    // Parse requirements (proto message - decode from base64)
    let requirements_bytes = general_purpose::STANDARD
        .decode(&requirements_proto_b64)
        .map_err(backend)?;
    let requirements =
        ActorResourceRequirements::decode(requirements_bytes.as_slice()).map_err(backend)?;
    let claim_expires_at = claim_expires_at_ms.map(|ms| plexspaces_proto::prost_types::Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
    });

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
        backend("namespace is required in SchedulingRequest but was NULL in database")
    })?;
    let tenant_id = tenant_id.ok_or_else(|| {
        backend("tenant_id is required in SchedulingRequest but was NULL in database")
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
        claimed_by: claimed_by.unwrap_or_default(),
        claim_expires_at,
        attempts: u32::try_from(attempts).unwrap_or(u32::MAX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::{ManualClock, SystemClock};

    const LEASE: Duration = Duration::from_secs(30);

    fn tenant(tenant_id: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant_id.to_string(), "ns".to_string())
    }

    fn pending(tenant_id: &str, request_id: &str) -> SchedulingRequest {
        SchedulingRequest {
            request_id: request_id.to_string(),
            requirements: Some(ActorResourceRequirements { placement: None }),
            tenant_id: tenant_id.to_string(),
            namespace: "ns".to_string(),
            status: SchedulingStatus::SchedulingStatusPending as i32,
            ..Default::default()
        }
    }

    async fn store_with_clock() -> (Arc<dyn SchedulingStateStore>, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        let store = SqliteSchedulingStateStore::new_in_memory(clock.clone())
            .await
            .unwrap();
        (Arc::new(store), clock)
    }

    async fn status_of(store: &Arc<dyn SchedulingStateStore>, id: &str) -> i32 {
        let request = store.get_request(&tenant("t1"), id).await.unwrap().unwrap();
        request.status
    }

    #[tokio::test]
    async fn two_concurrent_claimants_never_both_win() {
        let (store, _) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();

        let (a, b) = tokio::join!(
            store.claim_request(&ctx, "r1", "node-a", LEASE),
            store.claim_request(&ctx, "r1", "node-b", LEASE),
        );

        let wins = [a.unwrap(), b.unwrap()];
        assert_eq!(wins.iter().filter(|won| **won).count(), 1, "{wins:?}");
        let stored = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        assert_eq!(
            stored.status,
            SchedulingStatus::SchedulingStatusClaimed as i32
        );
        let winner = if wins[0] { "node-a" } else { "node-b" };
        assert_eq!(stored.claimed_by, winner);
    }

    #[tokio::test]
    async fn a_claim_records_its_claimant_and_expiry() {
        let (store, clock) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();

        assert!(store
            .claim_request(&ctx, "r1", "node-a", LEASE)
            .await
            .unwrap());

        let stored = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        let expires = stored.claim_expires_at.expect("a claim has an expiry");
        let expected_ms = clock.now_ms() + LEASE.as_millis() as i64;
        assert_eq!(
            expires.seconds * 1000 + i64::from(expires.nanos) / 1_000_000,
            expected_ms
        );
    }

    #[tokio::test]
    async fn a_request_that_is_not_pending_cannot_be_claimed() {
        let (store, _) = store_with_clock().await;
        let ctx = tenant("t1");
        for (id, status) in [
            ("done", SchedulingStatus::SchedulingStatusScheduled),
            ("failed", SchedulingStatus::SchedulingStatusFailed),
        ] {
            store.store_request(&ctx, pending("t1", id)).await.unwrap();
            let mut finished = pending("t1", id);
            finished.status = status as i32;
            store.update_request(&ctx, finished).await.unwrap();

            assert!(
                !store
                    .claim_request(&ctx, id, "node-a", LEASE)
                    .await
                    .unwrap(),
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn a_held_claim_blocks_others_until_it_lapses() {
        let (store, clock) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();
        assert!(store
            .claim_request(&ctx, "r1", "node-a", LEASE)
            .await
            .unwrap());

        clock.advance(LEASE - Duration::from_millis(1));
        assert!(!store
            .claim_request(&ctx, "r1", "node-b", LEASE)
            .await
            .unwrap());

        clock.advance(Duration::from_millis(2));
        assert!(store
            .claim_request(&ctx, "r1", "node-b", LEASE)
            .await
            .unwrap());
        let stored = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        assert_eq!(stored.claimed_by, "node-b");
    }

    #[tokio::test]
    async fn the_work_query_lists_pending_and_lapsed_claims_only() {
        let (store, clock) = store_with_clock().await;
        let ctx = tenant("t1");
        for id in ["fresh", "held"] {
            store.store_request(&ctx, pending("t1", id)).await.unwrap();
        }
        assert!(store
            .claim_request(&ctx, "held", "node-a", LEASE)
            .await
            .unwrap());

        let ids = |requests: Vec<SchedulingRequest>| -> Vec<String> {
            let mut ids: Vec<String> = requests.into_iter().map(|r| r.request_id).collect();
            ids.sort();
            ids
        };
        assert_eq!(
            ids(store.query_pending_requests(&ctx, 100).await.unwrap()),
            ["fresh"]
        );

        clock.advance(LEASE + Duration::from_millis(1));
        assert_eq!(
            ids(store.query_pending_requests(&ctx, 100).await.unwrap()),
            ["fresh", "held"]
        );
    }

    #[tokio::test]
    async fn another_tenant_cannot_claim_or_see_a_request() {
        let (store, _) = store_with_clock().await;
        store
            .store_request(&tenant("t1"), pending("t1", "r1"))
            .await
            .unwrap();
        let other = tenant("t2");

        let claim = store.claim_request(&other, "r1", "node-a", LEASE).await;
        assert!(
            matches!(claim, Err(SchedulingStoreError::NotFound(_))),
            "{claim:?}"
        );
        assert!(store
            .query_pending_requests(&other, 100)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            status_of(&store, "r1").await,
            SchedulingStatus::SchedulingStatusPending as i32,
            "the foreign claim wrote nothing"
        );

        let namespace = RequestContext::new_without_auth("t1".to_string(), "other".to_string());
        let claim = store.claim_request(&namespace, "r1", "node-a", LEASE).await;
        assert!(
            matches!(claim, Err(SchedulingStoreError::NotFound(_))),
            "{claim:?}"
        );
    }

    #[tokio::test]
    async fn only_the_system_scope_discovers_work_across_tenants() {
        let (store, _) = store_with_clock().await;
        store
            .store_request(&tenant("t1"), pending("t1", "r1"))
            .await
            .unwrap();
        store
            .store_request(&tenant("t2"), pending("t2", "r2"))
            .await
            .unwrap();

        // system-scope: the background scheduler discovers the queued work of every tenant.
        let all = store
            .query_pending_requests(&RequestContext::system_admin(), 100)
            .await
            .unwrap();

        assert_eq!(all.len(), 2);
        assert_eq!(
            store
                .query_pending_requests(&tenant("t1"), 100)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn claiming_a_missing_request_is_not_found() {
        let (store, _) = store_with_clock().await;

        let claim = store
            .claim_request(&tenant("t1"), "nope", "node-a", LEASE)
            .await;

        assert!(
            matches!(claim, Err(SchedulingStoreError::NotFound(_))),
            "{claim:?}"
        );
    }

    #[tokio::test]
    async fn store_failures_are_typed() {
        let (store, _) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();

        let duplicate = store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap_err();
        assert!(
            matches!(duplicate, SchedulingStoreError::AlreadyExists(ref m)
                if m == "Request r1 already exists"),
            "{duplicate:?}"
        );

        let foreign = store
            .store_request(&ctx, pending("t2", "r9"))
            .await
            .unwrap_err();
        assert!(
            matches!(foreign, SchedulingStoreError::ScopeMismatch(_)),
            "{foreign:?}"
        );
        let foreign = store
            .update_request(&ctx, pending("t2", "r1"))
            .await
            .unwrap_err();
        assert!(
            matches!(foreign, SchedulingStoreError::ScopeMismatch(_)),
            "{foreign:?}"
        );

        let mut bare = pending("t1", "r2");
        bare.requirements = None;
        let invalid = store.store_request(&ctx, bare).await.unwrap_err();
        assert!(
            matches!(invalid, SchedulingStoreError::InvalidRequest(_)),
            "{invalid:?}"
        );

        store
            .store_request(&tenant("t2"), pending("t2", "r1"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn finishing_a_request_clears_its_claim() {
        let (store, _) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();
        assert!(store
            .claim_request(&ctx, "r1", "node-a", LEASE)
            .await
            .unwrap());

        let mut done = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        done.status = SchedulingStatus::SchedulingStatusScheduled as i32;
        done.claimed_by = String::new();
        done.claim_expires_at = None;
        store.update_request(&ctx, done).await.unwrap();

        let stored = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        assert_eq!(
            stored.status,
            SchedulingStatus::SchedulingStatusScheduled as i32
        );
        assert!(stored.claimed_by.is_empty() && stored.claim_expires_at.is_none());
    }

    fn outcome(request: &SchedulingRequest, node: &str) -> SchedulingRequest {
        SchedulingRequest {
            status: SchedulingStatus::SchedulingStatusScheduled as i32,
            selected_node_id: node.to_string(),
            ..request.clone()
        }
    }

    #[tokio::test]
    async fn the_claimant_finishes_its_request_and_the_claim_is_cleared() {
        let (store, _) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();
        assert!(store
            .claim_request(&ctx, "r1", "node-a", LEASE)
            .await
            .unwrap());
        let claimed = store.get_request(&ctx, "r1").await.unwrap().unwrap();

        let finished = store
            .finish_request(&ctx, &outcome(&claimed, "node-1"), "node-a")
            .await;

        assert!(finished.unwrap());
        let stored = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        assert_eq!(
            stored.status,
            SchedulingStatus::SchedulingStatusScheduled as i32
        );
        assert_eq!(stored.selected_node_id, "node-1");
        assert!(stored.claimed_by.is_empty() && stored.claim_expires_at.is_none());
        assert!(stored.completed_at.is_some());
    }

    #[tokio::test]
    async fn a_claim_taken_over_by_another_claimant_cannot_be_finished_by_the_old_one() {
        let (store, clock) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();
        assert!(store
            .claim_request(&ctx, "r1", "node-a", LEASE)
            .await
            .unwrap());
        let stale = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        clock.advance(LEASE + Duration::from_millis(1));
        assert!(store
            .claim_request(&ctx, "r1", "node-b", LEASE)
            .await
            .unwrap());

        // The old claimant's late outcome is dropped; the new claimant's outcome stands.
        assert!(!store
            .finish_request(&ctx, &outcome(&stale, "late"), "node-a")
            .await
            .unwrap());
        let held = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        assert_eq!(held.claimed_by, "node-b");
        assert!(held.selected_node_id.is_empty());

        assert!(store
            .finish_request(&ctx, &outcome(&held, "node-1"), "node-b")
            .await
            .unwrap());
        assert!(!store
            .finish_request(&ctx, &outcome(&stale, "late"), "node-a")
            .await
            .unwrap());
        let stored = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        assert_eq!(stored.selected_node_id, "node-1");
    }

    #[tokio::test]
    async fn a_request_that_is_not_claimed_is_not_finished() {
        let (store, _) = store_with_clock().await;
        let ctx = tenant("t1");
        let queued = pending("t1", "r1");
        store.store_request(&ctx, queued.clone()).await.unwrap();

        assert!(!store
            .finish_request(&ctx, &outcome(&queued, "node-1"), "node-a")
            .await
            .unwrap());
        assert_eq!(
            status_of(&store, "r1").await,
            SchedulingStatus::SchedulingStatusPending as i32
        );

        assert!(store
            .claim_request(&ctx, "r1", "node-a", LEASE)
            .await
            .unwrap());
        assert!(store
            .finish_request(&ctx, &outcome(&queued, "node-1"), "node-a")
            .await
            .unwrap());
        // A finished request cannot be finished again.
        assert!(!store
            .finish_request(&ctx, &outcome(&queued, "node-2"), "node-a")
            .await
            .unwrap());
        let stored = store.get_request(&ctx, "r1").await.unwrap().unwrap();
        assert_eq!(stored.selected_node_id, "node-1");
    }

    #[tokio::test]
    async fn finishing_is_scoped_to_the_tenant_and_namespace() {
        let (store, _) = store_with_clock().await;
        let owner = tenant("t1");
        store
            .store_request(&owner, pending("t1", "r1"))
            .await
            .unwrap();
        assert!(store
            .claim_request(&owner, "r1", "node-a", LEASE)
            .await
            .unwrap());
        let claimed = store.get_request(&owner, "r1").await.unwrap().unwrap();

        let foreign = store
            .finish_request(&tenant("t2"), &outcome(&claimed, "n"), "node-a")
            .await;
        assert!(
            matches!(foreign, Err(SchedulingStoreError::ScopeMismatch(_))),
            "{foreign:?}"
        );

        // The request's own scope fields name another tenant's context: nothing is found there.
        let mut other = outcome(&claimed, "n");
        other.tenant_id = "t2".to_string();
        let missing = store.finish_request(&tenant("t2"), &other, "node-a").await;
        assert!(
            matches!(missing, Err(SchedulingStoreError::NotFound(_))),
            "{missing:?}"
        );

        let stored = store.get_request(&owner, "r1").await.unwrap().unwrap();
        assert_eq!(
            stored.status,
            SchedulingStatus::SchedulingStatusClaimed as i32
        );
        assert_eq!(stored.claimed_by, "node-a");
    }

    #[tokio::test]
    async fn updating_a_missing_request_is_not_found() {
        let (store, _) = store_with_clock().await;

        let update = store
            .update_request(&tenant("t1"), pending("t1", "nope"))
            .await;

        assert!(
            matches!(update, Err(SchedulingStoreError::NotFound(_))),
            "{update:?}"
        );
    }

    #[tokio::test]
    async fn every_claim_counts_as_an_attempt() {
        let (store, clock) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();
        for expected in 1..=3u32 {
            assert!(store
                .claim_request(&ctx, "r1", "node-a", LEASE)
                .await
                .unwrap());
            let stored = store.get_request(&ctx, "r1").await.unwrap().unwrap();
            assert_eq!(stored.attempts, expected);
            // The claim lapses, as when its scheduler died.
            clock.advance(LEASE + Duration::from_secs(1));
        }
    }

    #[tokio::test]
    async fn the_work_query_returns_at_most_the_limit_oldest_first() {
        let (store, _) = store_with_clock().await;
        let ctx = tenant("t1");
        for id in ["c", "a", "b"] {
            store.store_request(&ctx, pending("t1", id)).await.unwrap();
        }
        let found = store.query_pending_requests(&ctx, 2).await.unwrap();
        // Same created second: the request id breaks the tie, so the order is stable.
        let ids: Vec<_> = found.iter().map(|r| r.request_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[tokio::test]
    async fn an_outcome_that_would_requeue_the_request_is_refused() {
        let (store, _) = store_with_clock().await;
        let ctx = tenant("t1");
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();
        assert!(store
            .claim_request(&ctx, "r1", "node-a", LEASE)
            .await
            .unwrap());
        for status in [
            SchedulingStatus::SchedulingStatusPending,
            SchedulingStatus::SchedulingStatusClaimed,
            SchedulingStatus::SchedulingStatusUnspecified,
        ] {
            let mut outcome = pending("t1", "r1");
            outcome.status = status.clone() as i32;
            let result = store.finish_request(&ctx, &outcome, "node-a").await;
            assert!(
                matches!(result, Err(SchedulingStoreError::InvalidRequest(_))),
                "{status:?}"
            );
        }
    }

    /// The unified migration 007 is the schema of a shared database; the store must work on it.
    #[tokio::test]
    async fn the_store_runs_on_a_database_the_shared_migration_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.db");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        let migration =
            include_str!("../../../../db/migrations/sqlite/007_scheduling_requests.up.sql");
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        pool.close().await;

        let (clock, ctx) = (Arc::new(ManualClock::new()), tenant("t1"));
        let store = SqliteSchedulingStateStore::new(path.to_str().unwrap(), clock)
            .await
            .unwrap();
        store
            .store_request(&ctx, pending("t1", "r1"))
            .await
            .unwrap();
        assert!(store
            .claim_request(&ctx, "r1", "node-a", LEASE)
            .await
            .unwrap());
        assert_eq!(
            store
                .get_request(&ctx, "r1")
                .await
                .unwrap()
                .unwrap()
                .attempts,
            1
        );
    }

    #[tokio::test]
    async fn a_table_from_an_older_schema_is_refused_naming_the_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        sqlx::query("CREATE TABLE scheduling_requests (request_id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let error = SqliteSchedulingStateStore::new(path.to_str().unwrap(), Arc::new(SystemClock))
            .await
            .err()
            .expect("an old table is refused");
        let text = error.to_string();
        for column in REQUIRED_COLUMNS {
            assert!(text.contains(column), "{text}");
        }
    }

    #[tokio::test]
    async fn file_store_uses_the_shared_sqlite_pool_settings() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteSchedulingStateStore::new(
            dir.path().join("scheduler.db").to_str().unwrap(),
            Arc::new(SystemClock),
        )
        .await
        .unwrap();
        let busy: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let checkpoint: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(busy, plexspaces_db::SQLITE_BUSY_TIMEOUT.as_millis() as i64);
        assert_eq!(checkpoint, 1000);
    }
}
