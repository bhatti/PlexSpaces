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

//! SQL lock manager for SQLite and PostgreSQL.
//!
//! ## Purpose
//! Durable, row-based locks in the shared `locks` table, keyed by
//! `(tenant_id, namespace, lock_key)` so tenants never contend with or see each other's locks.
//!
//! ## Schema
//! Created by the unified migrations in `db/migrations/{sqlite,postgres}`:
//! ```sql
//! CREATE TABLE locks (
//!   tenant_id TEXT NOT NULL,
//!   namespace TEXT NOT NULL,
//!   lock_key TEXT NOT NULL,
//!   holder_id TEXT NOT NULL,
//!   version TEXT NOT NULL,
//!   expires_at BIGINT NOT NULL,          -- UNIX seconds (INTEGER on SQLite)
//!   lease_duration_secs BIGINT NOT NULL,
//!   last_heartbeat BIGINT NOT NULL,      -- UNIX seconds
//!   locked BOOLEAN NOT NULL,             -- INTEGER on SQLite
//!   metadata TEXT,                       -- JSON map
//!   PRIMARY KEY (tenant_id, namespace, lock_key)
//! );
//! ```
//!
//! ## Atomicity
//! Every state change is one statement, so concurrent managers on a shared PostgreSQL cannot
//! both win:
//! - **Acquire** is `INSERT … ON CONFLICT DO UPDATE … WHERE (expired or released)`.
//! - **Renew** and **Release** are conditional `UPDATE`/`DELETE`s on holder (and version).
//!
//! When a conditional statement changes nothing, a follow-up `SELECT` only classifies why, to
//! return the right error.

use crate::locks::codec::{decode_metadata, encode_metadata, timestamp};
use crate::locks::error::require_tenant;
use crate::locks::{
    AcquireLockOptions, Lock, LockError, LockManager, LockResult, ReleaseLockOptions,
    RenewLockOptions,
};
use async_trait::async_trait;
use chrono::Utc;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_db::{on_pool, SqlPool};
use sqlx::Row;
use tracing::instrument;
use ulid::Ulid;

const LOCK_COLUMNS: &str =
    "lock_key, holder_id, version, expires_at, lease_duration_secs, last_heartbeat, locked, metadata";

/// A `locks` row.
struct LockRow {
    lock_key: String,
    holder_id: String,
    version: String,
    expires_at: i64,
    lease_duration_secs: i64,
    last_heartbeat: i64,
    locked: bool,
    metadata: Option<String>,
}

impl LockRow {
    fn read<R>(row: &R) -> Result<Self, sqlx::Error>
    where
        R: Row,
        for<'a> &'a str: sqlx::ColumnIndex<R>,
        for<'a> String: sqlx::Decode<'a, R::Database> + sqlx::Type<R::Database>,
        for<'a> Option<String>: sqlx::Decode<'a, R::Database> + sqlx::Type<R::Database>,
        for<'a> i64: sqlx::Decode<'a, R::Database> + sqlx::Type<R::Database>,
        for<'a> bool: sqlx::Decode<'a, R::Database> + sqlx::Type<R::Database>,
    {
        Ok(Self {
            lock_key: row.try_get("lock_key")?,
            holder_id: row.try_get("holder_id")?,
            version: row.try_get("version")?,
            expires_at: row.try_get("expires_at")?,
            lease_duration_secs: row.try_get("lease_duration_secs")?,
            last_heartbeat: row.try_get("last_heartbeat")?,
            locked: row.try_get("locked")?,
            metadata: row.try_get("metadata")?,
        })
    }

    fn is_live(&self, now: i64) -> bool {
        self.locked && self.expires_at > now
    }

    fn into_lock(self) -> LockResult<Lock> {
        Ok(Lock {
            lock_key: self.lock_key,
            holder_id: self.holder_id,
            version: self.version,
            expires_at: Some(timestamp(self.expires_at)),
            lease_duration_secs: self.lease_duration_secs as u32,
            last_heartbeat: Some(timestamp(self.last_heartbeat)),
            metadata: decode_metadata(self.metadata.as_deref())?,
            locked: self.locked,
        })
    }
}

fn backend_err(context: &'static str) -> impl Fn(sqlx::Error) -> LockError {
    move |e| LockError::BackendError(format!("{context}: {e}"))
}

/// SQL lock manager over SQLite or PostgreSQL.
#[derive(Clone)]
pub struct SqlLockManager {
    pool: SqlPool,
}

impl SqlLockManager {
    /// Opens a SQLite database (creating it if needed) and applies the unified migrations.
    ///
    /// `database_url` is any `sqlx` SQLite URL, e.g. `sqlite::memory:` or `sqlite://locks.db`.
    #[instrument(skip(database_url))]
    pub async fn new_sqlite(database_url: &str) -> LockResult<Self> {
        let pool = SqlPool::open_sqlite_url(database_url)
            .await
            .map_err(|e| LockError::BackendError(e.to_string()))?;
        tracing::info!(backend = "SQLite", "Locks storage initialized");
        Ok(Self { pool })
    }

    /// Connects to PostgreSQL. The `locks` table comes from the unified migrations.
    pub async fn new_postgres(connection_string: &str, pool_size: u32) -> LockResult<Self> {
        let pool = SqlPool::connect_postgres(connection_string, pool_size)
            .await
            .map_err(|e| LockError::BackendError(e.to_string()))?;
        tracing::info!(backend = "PostgreSQL", "Locks storage initialized");
        Ok(Self { pool })
    }

    /// Statement text for the active database; templates are written with `?` placeholders.
    fn sql(&self, template: &str) -> String {
        self.pool.sql(template)
    }

    fn now() -> i64 {
        Utc::now().timestamp()
    }

    /// The row for `lock_key` in the caller's tenant and namespace.
    async fn find(&self, ctx: &RequestContext, lock_key: &str) -> LockResult<Option<LockRow>> {
        let sql = self.sql(&format!(
            "SELECT {LOCK_COLUMNS} FROM locks WHERE tenant_id = ? AND namespace = ? AND lock_key = ?"
        ));
        on_pool!(&self.pool, pool => {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(lock_key)
                .fetch_optional(pool)
                .await
                .map_err(backend_err("select lock"))?
                .map(|row| LockRow::read(&row))
                .transpose()
                .map_err(backend_err("decode lock"))
        })
    }

    /// One atomic attempt to take the lock; `None` when a live lock blocks it.
    async fn try_acquire(
        &self,
        ctx: &RequestContext,
        options: &AcquireLockOptions,
        now: i64,
    ) -> LockResult<Option<LockRow>> {
        let lease_secs = options.lease_duration_secs as i64;
        let sql = self.sql(&format!(
            "INSERT INTO locks (tenant_id, namespace, lock_key, holder_id, version, expires_at, \
                                lease_duration_secs, last_heartbeat, locked, metadata) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, TRUE, ?) \
             ON CONFLICT (tenant_id, namespace, lock_key) DO UPDATE SET \
                holder_id = excluded.holder_id, version = excluded.version, \
                expires_at = excluded.expires_at, \
                lease_duration_secs = excluded.lease_duration_secs, \
                last_heartbeat = excluded.last_heartbeat, locked = TRUE, \
                metadata = excluded.metadata \
             WHERE locks.expires_at <= excluded.last_heartbeat OR locks.locked = FALSE \
             RETURNING {LOCK_COLUMNS}"
        ));
        let metadata = encode_metadata(&options.metadata)?;
        on_pool!(&self.pool, pool => {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(&options.lock_key)
                .bind(&options.holder_id)
                .bind(Ulid::new().to_string())
                .bind(now + lease_secs)
                .bind(lease_secs)
                .bind(now)
                .bind(&metadata)
                .fetch_optional(pool)
                .await
                .map_err(backend_err("acquire lock"))?
                .map(|row| LockRow::read(&row))
                .transpose()
                .map_err(backend_err("decode lock"))
        })
    }
}

#[async_trait]
impl LockManager for SqlLockManager {
    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn try_acquire_lock(
        &self,
        ctx: &RequestContext,
        options: AcquireLockOptions,
    ) -> LockResult<Lock> {
        require_tenant(ctx)?;
        // A second pass covers a holder releasing or expiring between the upsert and the lookup.
        for _ in 0..2 {
            let now = Self::now();
            if let Some(acquired) = self.try_acquire(ctx, &options, now).await? {
                return acquired.into_lock();
            }
            match self.find(ctx, &options.lock_key).await? {
                Some(existing) if existing.is_live(now) => {
                    return if existing.holder_id == options.holder_id {
                        existing.into_lock()
                    } else {
                        Err(LockError::LockAlreadyHeld(existing.holder_id))
                    };
                }
                _ => continue,
            }
        }
        Err(LockError::BackendError(format!(
            "lock '{}' changed concurrently during acquire",
            options.lock_key
        )))
    }

    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, version = %options.version, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn renew_lock(
        &self,
        ctx: &RequestContext,
        options: RenewLockOptions,
    ) -> LockResult<Lock> {
        require_tenant(ctx)?;
        let now = Self::now();
        let lease_secs = options.lease_duration_secs as i64;
        let metadata = encode_metadata(&options.metadata)?;
        // Same-holder renewals are reentrant: a stale version from another task on the same node
        // still extends the live lease, without weakening holder isolation.
        let sql = self.sql(&format!(
            "UPDATE locks SET version = ?, expires_at = ?, lease_duration_secs = ?, \
                    last_heartbeat = ?, metadata = COALESCE(?, metadata) \
             WHERE tenant_id = ? AND namespace = ? AND lock_key = ? AND holder_id = ? \
               AND locked = TRUE AND expires_at > ? \
             RETURNING {LOCK_COLUMNS}"
        ));
        let renewed = on_pool!(&self.pool, pool => {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(Ulid::new().to_string())
                .bind(now + lease_secs)
                .bind(lease_secs)
                .bind(now)
                .bind(&metadata)
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(&options.lock_key)
                .bind(&options.holder_id)
                .bind(now)
                .fetch_optional(pool)
                .await
                .map_err(backend_err("renew lock"))?
                .map(|row| LockRow::read(&row))
                .transpose()
                .map_err(backend_err("decode lock"))?
        });
        if let Some(row) = renewed {
            return row.into_lock();
        }
        match self.find(ctx, &options.lock_key).await? {
            None => Err(LockError::LockNotFound(options.lock_key)),
            Some(row) if row.holder_id != options.holder_id => {
                Err(LockError::InvalidHolderId(row.holder_id))
            }
            Some(_) => Err(LockError::LockExpired(options.lock_key)),
        }
    }

    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, version = %options.version, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn release_lock(
        &self,
        ctx: &RequestContext,
        options: ReleaseLockOptions,
    ) -> LockResult<()> {
        require_tenant(ctx)?;
        let action = if options.delete_lock {
            "DELETE FROM locks"
        } else {
            "UPDATE locks SET locked = FALSE"
        };
        let sql = self.sql(&format!(
            "{action} WHERE tenant_id = ? AND namespace = ? AND lock_key = ? \
             AND holder_id = ? AND version = ?"
        ));
        let changed = on_pool!(&self.pool, pool => sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(ctx.tenant_id())
            .bind(ctx.namespace())
            .bind(&options.lock_key)
            .bind(&options.holder_id)
            .bind(&options.version)
            .execute(pool)
            .await
            .map(|r| r.rows_affected()))
        .map_err(backend_err("release lock"))?;
        if changed == 1 {
            return Ok(());
        }
        match self.find(ctx, &options.lock_key).await? {
            None => Err(LockError::LockNotFound(options.lock_key)),
            Some(row) if row.holder_id != options.holder_id => {
                Err(LockError::InvalidHolderId(row.holder_id))
            }
            Some(row) => Err(LockError::VersionMismatch {
                expected: row.version,
                actual: options.version,
            }),
        }
    }

    #[instrument(skip(self, ctx), fields(lock_key = %lock_key, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn get_lock(&self, ctx: &RequestContext, lock_key: &str) -> LockResult<Option<Lock>> {
        require_tenant(ctx)?;
        self.find(ctx, lock_key)
            .await?
            .map(LockRow::into_lock)
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn sqlite_conforms() {
        let manager = SqlLockManager::new_sqlite("sqlite::memory:").await.unwrap();
        crate::locks::conformance::all(Arc::new(manager)).await;
    }

    /// Needs a server, e.g. `PLEXSPACES_TEST_POSTGRES_URL=postgres://user:pw@localhost/db`.
    #[tokio::test]
    #[ignore = "requires PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn postgres_conforms() {
        let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
            .expect("PLEXSPACES_TEST_POSTGRES_URL must be set");
        plexspaces_db::run_migrations(&url).await.unwrap();
        let manager = SqlLockManager::new_postgres(&url, 5).await.unwrap();
        crate::locks::conformance::all(Arc::new(manager)).await;
    }
}
