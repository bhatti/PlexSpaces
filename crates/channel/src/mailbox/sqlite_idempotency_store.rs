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

//! SQLite-backed idempotency store.
//!
//! # Purpose
//! Durable backend that survives node restarts, so a client retry after a crash is still
//! recognised.
//!
//! # Schema
//! Single table `idempotency_entries` with a PRIMARY KEY on
//! `(tenant_id, namespace, idempotency_key)` and an index on `expires_at`.
//!
//! # Atomic claim in one statement
//! `claim` is a single `INSERT ... ON CONFLICT DO UPDATE ... WHERE <row expired>`:
//! - the key is absent or its row has expired: the row is inserted or reset to in-flight and
//!   `rows_affected == 1`, so the caller owns the key - one round trip for a fresh key;
//! - the key is live: the `WHERE` rejects the update, `rows_affected == 0`, and one `SELECT`
//!   reports whether it is in flight or completed (the rarer, duplicate path).
//!
//! The statement is atomic, so concurrent claimants have exactly one winner without
//! application-level locking.
//!
//! # Bounded growth
//! Every entry expires `ttl` after its last write. Expired rows are replaced on claim, and
//! every [`CLEANUP_INTERVAL`] claims one batch of at most [`CLEANUP_BATCH`] expired rows is
//! deleted, so the table stays near `claim rate x ttl` without an external maintenance task.
//! [`IdempotencyStore::cleanup_expired`] remains available for operators.
//!
//! # Feature gate
//! Only compiled when the `mailbox-sqlite` feature is enabled.

use async_trait::async_trait;
use bytes::Bytes;
use plexspaces_service_traits::{
    IdempotencyClaim, IdempotencyError, IdempotencyResult, IdempotencyStatus, IdempotencyStore,
};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Pool, Sqlite};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Claims between two opportunistic cleanups.
const CLEANUP_INTERVAL: u64 = 1024;
/// Most expired rows one opportunistic cleanup deletes.
const CLEANUP_BATCH: i64 = 4096;
/// Attempts to claim a key whose row keeps vanishing between the insert and the read.
const CLAIM_ATTEMPTS: usize = 3;

/// SQLite-backed idempotency store.
pub struct SqliteIdempotencyStore {
    pool: Pool<Sqlite>,
    ttl: Duration,
    claims: AtomicU64,
    cleanup_interval: u64,
}

fn storage(e: impl std::fmt::Display) -> IdempotencyError {
    IdempotencyError::Storage(e.to_string())
}

impl SqliteIdempotencyStore {
    /// Open (or create) the SQLite database at `path` and run schema migration.
    ///
    /// Use `":memory:"` for tests.
    pub async fn new(path: &str, ttl: Duration) -> IdempotencyResult<Self> {
        let connection_string = if path == ":memory:" {
            "sqlite::memory:".to_string()
        } else if path.starts_with("sqlite:") {
            if path.contains("mode=") {
                path.to_string()
            } else if path.contains('?') {
                format!("{}&mode=rwc", path)
            } else {
                format!("{}?mode=rwc", path)
            }
        } else {
            format!("sqlite://{}?mode=rwc", path)
        };

        // Without the unified channel/journal migrations: this database holds only the
        // idempotency table.
        let options = SqliteConnectOptions::from_str(&connection_string).map_err(storage)?;
        let pool = plexspaces_db::connect_sqlite_pool(options, 1)
            .await
            .map_err(storage)?;

        Self::run_schema(&pool).await?;

        Ok(Self {
            pool,
            ttl,
            claims: AtomicU64::new(0),
            cleanup_interval: CLEANUP_INTERVAL,
        })
    }

    async fn run_schema(pool: &Pool<Sqlite>) -> IdempotencyResult<()> {
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS idempotency_entries (
                tenant_id       TEXT NOT NULL,
                namespace       TEXT NOT NULL,
                idempotency_key TEXT NOT NULL,
                state           TEXT NOT NULL DEFAULT 'in_flight',
                response        BLOB,
                created_at      INTEGER NOT NULL,
                expires_at      INTEGER NOT NULL,
                PRIMARY KEY (tenant_id, namespace, idempotency_key)
            )"#,
        )
        .execute(pool)
        .await
        .map_err(storage)?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_idempotency_expires ON idempotency_entries(expires_at)",
        )
        .execute(pool)
        .await
        .map_err(storage)?;

        Ok(())
    }

    fn now_unix_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64
    }

    fn expiry_from(&self, now: i64) -> i64 {
        now + self.ttl.as_millis() as i64
    }

    /// Insert the key or reset an expired row to in-flight; true when this call now owns it.
    async fn try_claim(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<bool> {
        let now = Self::now_unix_ms();
        let result = sqlx::query(
            r#"INSERT INTO idempotency_entries
                   (tenant_id, namespace, idempotency_key, state, response, created_at, expires_at)
               VALUES (?, ?, ?, 'in_flight', NULL, ?, ?)
               ON CONFLICT (tenant_id, namespace, idempotency_key) DO UPDATE SET
                   state = 'in_flight', response = NULL,
                   created_at = excluded.created_at, expires_at = excluded.expires_at
               WHERE idempotency_entries.expires_at < excluded.created_at"#,
        )
        .bind(tenant_id)
        .bind(namespace)
        .bind(key)
        .bind(now)
        .bind(self.expiry_from(now))
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(result.rows_affected() == 1)
    }

    /// State of the live (unexpired) row for `key`, or `None` if there is none: absent, expired,
    /// or released since a failed claim. Read-only.
    async fn read_live(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<Option<IdempotencyStatus>> {
        let row: Option<(String, Option<Vec<u8>>)> = sqlx::query_as(
            r#"SELECT state, response FROM idempotency_entries
               WHERE tenant_id = ? AND namespace = ? AND idempotency_key = ? AND expires_at >= ?"#,
        )
        .bind(tenant_id)
        .bind(namespace)
        .bind(key)
        .bind(Self::now_unix_ms())
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        Ok(row.map(|(state, response)| match state.as_str() {
            "complete" => IdempotencyStatus::Completed(response.map(Bytes::from)),
            _ => IdempotencyStatus::InFlight,
        }))
    }

    /// Delete one bounded batch of expired rows every `cleanup_interval` claims.
    async fn cleanup_if_due(&self) {
        let claims = self.claims.fetch_add(1, Ordering::Relaxed) + 1;
        if !claims.is_multiple_of(self.cleanup_interval) {
            return;
        }
        let result = sqlx::query(
            r#"DELETE FROM idempotency_entries WHERE rowid IN
               (SELECT rowid FROM idempotency_entries WHERE expires_at < ? LIMIT ?)"#,
        )
        .bind(Self::now_unix_ms())
        .bind(CLEANUP_BATCH)
        .execute(&self.pool)
        .await;
        if let Err(e) = result {
            tracing::warn!(error = %e, "idempotency cleanup failed; expired rows remain until the next run");
        }
    }
}

#[async_trait]
impl IdempotencyStore for SqliteIdempotencyStore {
    async fn claim(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<IdempotencyClaim> {
        for _ in 0..CLAIM_ATTEMPTS {
            if self.try_claim(tenant_id, namespace, key).await? {
                self.cleanup_if_due().await;
                return Ok(IdempotencyClaim::NewClaim);
            }
            // The row can be released between the failed insert and this read; claim again.
            if let Some(existing) = self.read_live(tenant_id, namespace, key).await? {
                self.cleanup_if_due().await;
                return Ok(match existing {
                    IdempotencyStatus::InFlight => IdempotencyClaim::InFlight,
                    IdempotencyStatus::Completed(response) => IdempotencyClaim::Completed(response),
                });
            }
        }
        Err(IdempotencyError::Storage(
            "idempotency claim kept racing with concurrent releases".to_string(),
        ))
    }

    async fn peek(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<Option<IdempotencyStatus>> {
        self.read_live(tenant_id, namespace, key).await
    }

    async fn complete_record(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
        response: Option<Bytes>,
    ) -> IdempotencyResult<()> {
        sqlx::query(
            r#"UPDATE idempotency_entries
               SET state = 'complete', response = ?, expires_at = ?
               WHERE tenant_id = ? AND namespace = ? AND idempotency_key = ?"#,
        )
        .bind(response.map(|b| b.to_vec()))
        .bind(self.expiry_from(Self::now_unix_ms()))
        .bind(tenant_id)
        .bind(namespace)
        .bind(key)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn abort_record(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<()> {
        sqlx::query(
            r#"DELETE FROM idempotency_entries
               WHERE tenant_id = ? AND namespace = ? AND idempotency_key = ? AND state = 'in_flight'"#,
        )
        .bind(tenant_id)
        .bind(namespace)
        .bind(key)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn cleanup_expired(&self) -> IdempotencyResult<usize> {
        let result = sqlx::query("DELETE FROM idempotency_entries WHERE expires_at < ?")
            .bind(Self::now_unix_ms())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(result.rows_affected() as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn store() -> SqliteIdempotencyStore {
        SqliteIdempotencyStore::new(":memory:", Duration::from_secs(60))
            .await
            .unwrap()
    }

    /// Push every entry's expiry into the past, so TTL behaviour is tested without waiting.
    async fn expire_all(s: &SqliteIdempotencyStore) {
        sqlx::query("UPDATE idempotency_entries SET expires_at = 0")
            .execute(&s.pool)
            .await
            .unwrap();
    }

    async fn row_count(s: &SqliteIdempotencyStore) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_entries")
            .fetch_one(&s.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn satisfies_the_idempotency_store_conformance_suite() {
        crate::mailbox::idempotency_conformance::all(std::sync::Arc::new(store().await)).await;
    }

    #[tokio::test]
    async fn cleanup_expired_deletes_only_expired_rows() {
        let s = store().await;
        s.claim("t", "ns", "old").await.unwrap();
        expire_all(&s).await;
        s.claim("t", "ns", "live").await.unwrap();
        assert_eq!(s.cleanup_expired().await.unwrap(), 1);
        assert_eq!(row_count(&s).await, 1);
    }

    #[tokio::test]
    async fn an_expired_completed_key_is_claimed_afresh_with_its_old_response_cleared() {
        let s = store().await;
        s.claim("t", "ns", "k").await.unwrap();
        s.complete_record("t", "ns", "k", Some(Bytes::from_static(b"old")))
            .await
            .unwrap();
        expire_all(&s).await;
        assert!(matches!(
            s.claim("t", "ns", "k").await.unwrap(),
            IdempotencyClaim::NewClaim
        ));
        assert!(matches!(
            s.claim("t", "ns", "k").await.unwrap(),
            IdempotencyClaim::InFlight
        ));
    }

    #[tokio::test]
    async fn completing_restarts_the_ttl() {
        let s = store().await;
        s.claim("t", "ns", "k").await.unwrap();
        expire_all(&s).await;
        s.complete_record("t", "ns", "k", None).await.unwrap();
        assert!(matches!(
            s.claim("t", "ns", "k").await.unwrap(),
            IdempotencyClaim::Completed(None)
        ));
    }

    #[tokio::test]
    async fn expired_rows_are_deleted_automatically_as_claims_accumulate() {
        let mut s = store().await;
        s.cleanup_interval = 4;
        for i in 0..3 {
            s.claim("t", "ns", &format!("stale{i}")).await.unwrap();
        }
        expire_all(&s).await;
        assert_eq!(row_count(&s).await, 3);
        s.claim("t", "ns", "fresh").await.unwrap();
        assert_eq!(
            row_count(&s).await,
            1,
            "the 4th claim sweeps the expired rows"
        );
    }

    #[tokio::test]
    async fn peek_does_not_see_an_expired_row_and_never_replaces_it() {
        let s = store().await;
        s.claim("t", "ns", "k").await.unwrap();
        expire_all(&s).await;
        assert!(s.peek("t", "ns", "k").await.unwrap().is_none());
        assert_eq!(
            row_count(&s).await,
            1,
            "peek leaves the expired row for claim or cleanup"
        );
        assert!(matches!(
            s.claim("t", "ns", "k").await.unwrap(),
            IdempotencyClaim::NewClaim
        ));
    }

    #[tokio::test]
    async fn the_pool_keeps_a_bounded_automatic_wal_checkpoint() {
        let s = store().await;
        let pages: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(pages, 1000, "0 would let the WAL grow until restart");
    }
}
