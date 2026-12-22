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

//! SQL key-value store for SQLite and PostgreSQL.
//!
//! ## Purpose
//! Durable tenant-scoped key-value storage in the shared `kv_store` table (created by the
//! unified migrations in `db/migrations`). One implementation serves both databases: each
//! statement is written once with `?` placeholders and run on the active pool.
//!
//! ## Schema
//! ```sql
//! CREATE TABLE kv_store (
//!     tenant_id  TEXT   NOT NULL,
//!     namespace  TEXT   NOT NULL,
//!     key        TEXT   NOT NULL,
//!     value      BLOB   NOT NULL,   -- BYTEA on PostgreSQL
//!     expires_at BIGINT,            -- UNIX seconds, NULL = no expiry
//!     created_at BIGINT NOT NULL,
//!     updated_at BIGINT NOT NULL,
//!     PRIMARY KEY (tenant_id, namespace, key)
//! );
//! ```
//! Every statement filters on `tenant_id` and `namespace`, and reads ignore rows whose
//! `expires_at` has passed. Every 32nd TTL write on a store also deletes the caller's expired
//! rows: amortized so lease/heartbeat renewals stay one statement, and best-effort (a failed
//! sweep is logged and never fails the write).
//!
//! ## Atomicity
//! - `cas` is one conditional statement (`UPDATE … WHERE value = ?`, or an upsert that only
//!   replaces an expired row); a successful swap keeps the key's TTL.
//! - `increment` runs in a transaction that first claims the row (insert or replace-expired),
//!   then reads it under `FOR UPDATE` (PostgreSQL) before writing the sum.
//! - SQLite uses a single connection, so its statements and transactions never interleave.

use crate::error::{
    counter_overflow, decode_counter, expiry_epoch_secs, require_tenant, storage_error,
};
use async_trait::async_trait;
use plexspaces_common::{KeyValueStore, KeyValueStoreResult, RequestContext, RequestContextExt};
use plexspaces_db::{on_pool, SqlPool};
use sqlx::Row;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::instrument;

/// One TTL write in this many also sweeps the caller's expired rows.
const PURGE_EVERY: u64 = 32;

/// A row is visible until its expiry passes.
const LIVE: &str = "(expires_at IS NULL OR expires_at > ?)";

/// Inserts a key, replacing value and expiry when it exists. Bind order: tenant, namespace,
/// key, value, expires_at, created_at, updated_at.
const UPSERT: &str = "INSERT INTO kv_store \
        (tenant_id, namespace, key, value, expires_at, created_at, updated_at) \
     VALUES (?, ?, ?, ?, ?, ?, ?) \
     ON CONFLICT (tenant_id, namespace, key) DO UPDATE SET \
        value = excluded.value, expires_at = excluded.expires_at, updated_at = excluded.updated_at";

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Escapes `\`, `%` and `_` so a prefix can be used in a `LIKE … ESCAPE '\'` pattern.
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

/// SQLite or PostgreSQL key-value store.
#[derive(Clone)]
pub struct SqlKVStore {
    pool: SqlPool,
    /// TTL writes so far (shared by clones); every [`PURGE_EVERY`]th one sweeps expired rows.
    ttl_writes: Arc<AtomicU64>,
}

impl SqlKVStore {
    /// Opens a SQLite database (creating it if needed) and applies the unified migrations.
    ///
    /// `database_url` is any `sqlx` SQLite URL, e.g. `sqlite::memory:` or `sqlite:///tmp/kv.db`.
    ///
    /// # Errors
    /// Fails when the URL is invalid or the database cannot be opened or migrated.
    #[instrument(skip(database_url))]
    pub async fn new_sqlite(database_url: &str) -> KeyValueStoreResult<Self> {
        let pool = SqlPool::open_sqlite_url(database_url)
            .await
            .map_err(|e| storage_error("sqlite keyvalue store")(e.to_string()))?;
        tracing::info!(backend = "SQLite", "KeyValue storage initialized");
        Ok(Self {
            pool,
            ttl_writes: Arc::default(),
        })
    }

    /// Connects to PostgreSQL. The `kv_store` table comes from the unified migrations.
    ///
    /// # Errors
    /// Fails when the server cannot be reached.
    pub async fn new_postgres(
        connection_string: &str,
        pool_size: u32,
    ) -> KeyValueStoreResult<Self> {
        let pool = SqlPool::connect_postgres(connection_string, pool_size)
            .await
            .map_err(|e| storage_error("postgres keyvalue store")(e.to_string()))?;
        tracing::info!(
            backend = "PostgreSQL",
            pool_size,
            "KeyValue storage initialized"
        );
        Ok(Self {
            pool,
            ttl_writes: Arc::default(),
        })
    }

    fn sql(&self, template: &str) -> String {
        self.pool.sql(template)
    }

    /// `FOR UPDATE` where the database has row locks, nothing on single-connection SQLite.
    fn lock_rows(&self) -> &'static str {
        match self.pool {
            SqlPool::Postgres(_) => " FOR UPDATE",
            SqlPool::Sqlite(_) => "",
        }
    }

    /// Writes `value` (with optional expiry), replacing any existing row.
    async fn upsert(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: &[u8],
        expires_at: Option<i64>,
    ) -> KeyValueStoreResult<()> {
        let sql = self.sql(UPSERT);
        let now = now();
        on_pool!(&self.pool, pool => {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(key)
                .bind(value)
                .bind(expires_at)
                .bind(now)
                .bind(now)
                .execute(pool)
                .await
                .map(|_| ())
                .map_err(storage_error("put"))
        })
    }

    /// Deletes the caller's expired rows. Reads already ignore them; this keeps keys that are
    /// written once with a TTL and never again from piling up. Scoped to the caller's tenant and
    /// namespace and served by `idx_kv_store_ttl_cleanup`. A scope that stops writing TTL keys keeps
    /// its last expired rows until its next sweep (reads ignore them; this is bounded storage, not
    /// a correctness issue).
    async fn purge_expired(&self, ctx: &RequestContext) -> KeyValueStoreResult<()> {
        let sql = self.sql(
            "DELETE FROM kv_store WHERE tenant_id = ? AND namespace = ? \
             AND expires_at IS NOT NULL AND expires_at <= ?",
        );
        on_pool!(&self.pool, pool => {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(now())
                .execute(pool)
                .await
                .map(|_| ())
                .map_err(storage_error("purge expired"))
        })
    }

    /// The live row's `(value, expires_at)` for `key`, if any.
    async fn find(
        &self,
        ctx: &RequestContext,
        key: &str,
    ) -> KeyValueStoreResult<Option<(Vec<u8>, Option<i64>)>> {
        let sql = self.sql(&format!(
            "SELECT value, expires_at FROM kv_store \
             WHERE tenant_id = ? AND namespace = ? AND key = ? AND {LIVE}"
        ));
        on_pool!(&self.pool, pool => {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(key)
                .bind(now())
                .fetch_optional(pool)
                .await
                .map_err(storage_error("get"))?
                .map(|row| {
                    Ok((
                        row.try_get("value").map_err(storage_error("decode value"))?,
                        row.try_get("expires_at").map_err(storage_error("decode expiry"))?,
                    ))
                })
                .transpose()
        })
    }
}

#[async_trait]
impl KeyValueStore for SqlKVStore {
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn get(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<Option<Vec<u8>>> {
        require_tenant(ctx)?;
        Ok(self.find(ctx, key).await?.map(|(value, _)| value))
    }

    #[instrument(skip(self, ctx, value), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn put(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        self.upsert(ctx, key, &value, None).await
    }

    #[instrument(skip(self, ctx, value), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn put_with_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let expires_at = expiry_epoch_secs(ttl);
        self.upsert(ctx, key, &value, Some(expires_at)).await?;
        if self.ttl_writes.fetch_add(1, Ordering::Relaxed) % PURGE_EVERY == PURGE_EVERY - 1 {
            if let Err(e) = self.purge_expired(ctx).await {
                tracing::warn!(error = %e, "purging expired key-value rows failed");
            }
        }
        Ok(())
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn delete(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let sql =
            self.sql("DELETE FROM kv_store WHERE tenant_id = ? AND namespace = ? AND key = ?");
        on_pool!(&self.pool, pool => {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(key)
                .execute(pool)
                .await
                .map(|_| ())
                .map_err(storage_error("delete"))
        })
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn exists(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<bool> {
        require_tenant(ctx)?;
        Ok(self.find(ctx, key).await?.is_some())
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn list_keys(
        &self,
        ctx: &RequestContext,
        prefix: &str,
    ) -> KeyValueStoreResult<Vec<String>> {
        require_tenant(ctx)?;
        // LIKE narrows by index; the substr check makes the match exact and case-sensitive
        // (SQLite's LIKE ignores ASCII case).
        let sql = self.sql(&format!(
            "SELECT key FROM kv_store WHERE tenant_id = ? AND namespace = ? \
             AND key LIKE ? ESCAPE '\\' AND substr(key, 1, ?) = ? AND {LIVE} ORDER BY key"
        ));
        let prefix_len = i32::try_from(prefix.chars().count()).unwrap_or(i32::MAX);
        on_pool!(&self.pool, pool => {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(like_prefix(prefix))
                .bind(prefix_len)
                .bind(prefix)
                .bind(now())
                .fetch_all(pool)
                .await
                .map_err(storage_error("list"))?
                .iter()
                .map(|row| row.try_get("key").map_err(storage_error("decode key")))
                .collect()
        })
    }

    #[instrument(skip(self, ctx, new_value), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn cas(
        &self,
        ctx: &RequestContext,
        key: &str,
        expected: Option<Vec<u8>>,
        new_value: Vec<u8>,
    ) -> KeyValueStoreResult<bool> {
        require_tenant(ctx)?;
        let now = now();
        let (sql, expected) = match &expected {
            // Insert, or take over a row whose expiry has passed.
            None => (
                self.sql(&format!(
                    "{UPSERT} WHERE kv_store.expires_at IS NOT NULL AND kv_store.expires_at <= ?"
                )),
                None,
            ),
            Some(value) => (
                self.sql(&format!(
                    "UPDATE kv_store SET value = ?, updated_at = ? \
                     WHERE tenant_id = ? AND namespace = ? AND key = ? AND value = ? AND {LIVE}"
                )),
                Some(value),
            ),
        };
        on_pool!(&self.pool, pool => {
            let query = sqlx::query(sqlx::AssertSqlSafe(sql));
            let query = match expected {
                None => query
                    .bind(ctx.tenant_id())
                    .bind(ctx.namespace())
                    .bind(key)
                    .bind(&new_value)
                    .bind(None::<i64>)
                    .bind(now)
                    .bind(now)
                    .bind(now),
                Some(expected) => query
                    .bind(&new_value)
                    .bind(now)
                    .bind(ctx.tenant_id())
                    .bind(ctx.namespace())
                    .bind(key)
                    .bind(expected)
                    .bind(now),
            };
            query
                .execute(pool)
                .await
                .map(|done| done.rows_affected() == 1)
                .map_err(storage_error("cas"))
        })
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn increment(
        &self,
        ctx: &RequestContext,
        key: &str,
        delta: i64,
    ) -> KeyValueStoreResult<i64> {
        require_tenant(ctx)?;
        let now = now();
        // Claim the row: create a zero counter, or reset one whose expiry has passed.
        let claim = self.sql(&format!(
            "{UPSERT} WHERE kv_store.expires_at IS NOT NULL AND kv_store.expires_at <= ?"
        ));
        let read = self.sql(&format!(
            "SELECT value FROM kv_store WHERE tenant_id = ? AND namespace = ? AND key = ?{}",
            self.lock_rows()
        ));
        let write = self.sql(
            "UPDATE kv_store SET value = ?, updated_at = ? \
             WHERE tenant_id = ? AND namespace = ? AND key = ?",
        );
        let zero = 0i64.to_be_bytes().to_vec();
        on_pool!(&self.pool, pool => {
            let mut tx = pool.begin().await.map_err(storage_error("increment"))?;
            sqlx::query(sqlx::AssertSqlSafe(claim))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(key)
                .bind(&zero)
                .bind(None::<i64>)
                .bind(now)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(storage_error("increment"))?;
            let row = sqlx::query(sqlx::AssertSqlSafe(read))
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(key)
                .fetch_one(&mut *tx)
                .await
                .map_err(storage_error("increment"))?;
            let stored: Vec<u8> = row.try_get("value").map_err(storage_error("decode value"))?;
            let sum = decode_counter(&stored)?
                .checked_add(delta)
                .ok_or_else(counter_overflow)?;
            sqlx::query(sqlx::AssertSqlSafe(write))
                .bind(sum.to_be_bytes().to_vec())
                .bind(now)
                .bind(ctx.tenant_id())
                .bind(ctx.namespace())
                .bind(key)
                .execute(&mut *tx)
                .await
                .map_err(storage_error("increment"))?;
            tx.commit().await.map_err(storage_error("increment"))?;
            Ok(sum)
        })
    }

    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn get_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
    ) -> KeyValueStoreResult<Option<Duration>> {
        require_tenant(ctx)?;
        Ok(self
            .find(ctx, key)
            .await?
            .and_then(|(_, expires_at)| expires_at)
            .map(|at| Duration::from_secs(u64::try_from(at - now()).unwrap_or(0))))
    }

    async fn multi_get(
        &self,
        ctx: &RequestContext,
        keys: &[&str],
    ) -> KeyValueStoreResult<Vec<Option<Vec<u8>>>> {
        require_tenant(ctx)?;
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            values.push(self.get(ctx, key).await?);
        }
        Ok(values)
    }

    #[instrument(skip(self, ctx, pairs), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn multi_put(
        &self,
        ctx: &RequestContext,
        pairs: &[(&str, Vec<u8>)],
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        // Shared across the loop without copying the statement text.
        let sql: Arc<str> = self.sql(UPSERT).into();
        let now = now();
        on_pool!(&self.pool, pool => {
            let mut tx = pool.begin().await.map_err(storage_error("multi_put"))?;
            for (key, value) in pairs {
                sqlx::query(sqlx::AssertSqlSafe(Arc::clone(&sql)))
                    .bind(ctx.tenant_id())
                    .bind(ctx.namespace())
                    .bind(*key)
                    .bind(value)
                    .bind(None::<i64>)
                    .bind(now)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error("multi_put"))?;
            }
            tx.commit().await.map_err(storage_error("multi_put"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn like_prefix_escapes_wildcards() {
        assert_eq!(like_prefix("a%_\\b"), "a\\%\\_\\\\b%");
        assert_eq!(like_prefix(""), "%");
    }

    #[tokio::test]
    async fn every_32nd_ttl_write_sweeps_expired_rows_of_its_own_scope_only() {
        let store = SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap();
        let mine = RequestContext::new_without_auth("t".into(), "ns".into());
        let other = RequestContext::new_without_auth("t".into(), "other".into());
        // Plain upserts leave the expired rows in place; only a sweeping TTL write clears them.
        store.upsert(&other, "old", b"v", Some(0)).await.unwrap();
        store.upsert(&mine, "old", b"v", Some(0)).await.unwrap();

        let rows = |namespace: &'static str| {
            let store = store.clone();
            async move {
                let SqlPool::Sqlite(pool) = &store.pool else {
                    unreachable!()
                };
                sqlx::query("SELECT COUNT(*) FROM kv_store WHERE namespace = ?")
                    .bind(namespace)
                    .fetch_one(pool)
                    .await
                    .unwrap()
                    .get::<i64, _>(0)
            }
        };
        for i in 0..PURGE_EVERY - 1 {
            store
                .put_with_ttl(
                    &mine,
                    &format!("k{i}"),
                    b"v".to_vec(),
                    Duration::from_secs(60),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            rows("ns").await,
            32,
            "no sweep before the 32nd TTL write: expired row still stored"
        );
        store
            .put_with_ttl(&mine, "last", b"v".to_vec(), Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(
            rows("ns").await,
            32,
            "the sweep removed the expired row, leaving the 32 live ones"
        );
        assert_eq!(rows("other").await, 1, "another namespace is untouched");
    }

    #[tokio::test]
    async fn a_failed_sweep_does_not_fail_the_ttl_write() {
        let store = SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap();
        let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
        let SqlPool::Sqlite(pool) = &store.pool else {
            unreachable!()
        };
        // Make only the sweep fail: a trigger rejects deletes.
        sqlx::query("CREATE TRIGGER no_delete BEFORE DELETE ON kv_store BEGIN SELECT RAISE(ABORT, 'no'); END")
            .execute(pool)
            .await
            .unwrap();
        store.upsert(&ctx, "old", b"v", Some(0)).await.unwrap();
        assert!(matches!(
            store.purge_expired(&ctx).await,
            Err(plexspaces_common::KeyValueStoreError::StorageError(m)) if m.starts_with("purge expired: ")
        ));
        for i in 0..PURGE_EVERY {
            store
                .put_with_ttl(
                    &ctx,
                    &format!("k{i}"),
                    b"v".to_vec(),
                    Duration::from_secs(60),
                )
                .await
                .unwrap();
        }
        assert_eq!(store.get(&ctx, "k31").await.unwrap(), Some(b"v".to_vec()));
    }

    #[tokio::test]
    async fn sqlite_conforms() {
        let store = SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap();
        crate::conformance::all(Arc::new(store)).await;
    }

    /// Needs a server, e.g. `PLEXSPACES_TEST_POSTGRES_URL=postgres://postgres:pw@localhost:5432/postgres`.
    #[tokio::test]
    #[ignore = "requires PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn postgres_conforms() {
        let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
            .expect("PLEXSPACES_TEST_POSTGRES_URL must be set");
        plexspaces_db::run_migrations(&url).await.unwrap();
        let store = SqlKVStore::new_postgres(&url, 5).await.unwrap();
        crate::conformance::all(Arc::new(store)).await;
    }
}
