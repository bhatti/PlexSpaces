// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Tenant repository — storage abstraction for first-class tenant records.

use async_trait::async_trait;
use plexspaces_proto::security::v1::Tenant;
use sqlx::sqlite::SqlitePool;
use sqlx::Row;
use std::sync::atomic::{AtomicI32, Ordering};
use ulid::Ulid;

/// Storage of tenants, keyed by slug.
#[async_trait]
pub trait TenantRepository: Send + Sync + 'static {
    /// Create a tenant for the given slug if one does not already exist.
    /// Returns the tenant (existing or newly created) and whether it was created.
    async fn get_or_create_by_slug(
        &self,
        slug: &str,
        display_name: &str,
    ) -> Result<(Tenant, bool), TenantRepositoryError>;

    /// Return a single tenant by primary key, or None if not found.
    async fn get_tenant(&self, tenant_id: &str) -> Result<Option<Tenant>, TenantRepositoryError>;

    /// Paginated list of all tenants.
    async fn list_tenants(
        &self,
        offset: i32,
        limit: i32,
    ) -> Result<(Vec<Tenant>, i32), TenantRepositoryError>;
}

/// Failure of a [`TenantRepository`] call.
#[derive(Debug, thiserror::Error)]
pub enum TenantRepositoryError {
    /// The database failed.
    #[error("Database error: {0}")]
    Database(String),
    /// No such tenant.
    #[error("Not found: {0}")]
    NotFound(String),
    /// The tenant name fails validation (for example it is reserved).
    #[error("Invalid tenant name: {0}")]
    InvalidName(String),
}

/// Rows read per page when the stored tenants are checked at startup.
const RESERVED_NAME_CHECK_PAGE: i32 = 200;

/// Fails when a stored tenant row carries a name the platform reserves
/// (`plexspaces_common::RESERVED_TENANT_NAMES`) or one that is no valid tenant name.
///
/// The node runs this once at startup and REFUSES to start on an error. The message names the
/// offending row (slug and id) so the operator can rename or delete it. `auth_enabled` is the
/// node's authentication mode: with it off a `default` row is usable.
///
/// Decision: refuse to start, with no migration that renames the row; the operator decides what
/// the tenant becomes (docs/security.md, "Reserved tenant names").
///
/// # Errors
/// [`TenantRepositoryError::InvalidName`] naming the first offending row;
/// [`TenantRepositoryError::Database`] when the rows cannot be read.
pub async fn refuse_reserved_tenant_rows(
    pool: SqlitePool,
    auth_enabled: bool,
) -> Result<(), TenantRepositoryError> {
    let repo = SqlTenantRepository::new(pool, auth_enabled);
    let mut offset = 0;
    loop {
        let (tenants, total) = repo.list_tenants(offset, RESERVED_NAME_CHECK_PAGE).await?;
        for tenant in &tenants {
            if let Err(reason) = plexspaces_common::validate_tenant_name(&tenant.slug, auth_enabled)
            {
                return Err(TenantRepositoryError::InvalidName(format!(
                    "stored tenant row (slug '{}', id '{}') is not usable: {reason}; rename or \
                     delete the row before starting the node",
                    tenant.slug, tenant.tenant_id
                )));
            }
        }
        offset += RESERVED_NAME_CHECK_PAGE;
        if tenants.is_empty() || offset >= total {
            return Ok(());
        }
    }
}

/// SQLite-backed [`TenantRepository`].
pub struct SqlTenantRepository {
    pool: SqlitePool,
    /// The node's authentication mode; with it off a `default` tenant can be created.
    auth_enabled: bool,
    // Cached total count; -1 means uninitialized (will be loaded on first list_tenants call).
    cached_total: AtomicI32,
}

impl SqlTenantRepository {
    /// `auth_enabled` is the node's authentication mode, passed to
    /// `validate_tenant_name` on creation like at every other door (docs/security.md).
    pub fn new(pool: SqlitePool, auth_enabled: bool) -> Self {
        Self {
            pool,
            auth_enabled,
            cached_total: AtomicI32::new(-1),
        }
    }

    fn tenant_from_row(row: &sqlx::sqlite::SqliteRow) -> Tenant {
        let created_at: Option<i64> = row.get("created_at");
        let updated_at: Option<i64> = row.get("updated_at");
        Tenant {
            tenant_id: row.get("tenant_id"),
            slug: row.get("slug"),
            display_name: row.get("display_name"),
            created_at: created_at
                .filter(|&t| t > 0)
                .map(|t| prost_types::Timestamp {
                    seconds: t,
                    nanos: 0,
                }),
            updated_at: updated_at
                .filter(|&t| t > 0)
                .map(|t| prost_types::Timestamp {
                    seconds: t,
                    nanos: 0,
                }),
        }
    }
}

#[async_trait]
impl TenantRepository for SqlTenantRepository {
    async fn get_or_create_by_slug(
        &self,
        slug: &str,
        display_name: &str,
    ) -> Result<(Tenant, bool), TenantRepositoryError> {
        plexspaces_common::validate_tenant_name(slug, self.auth_enabled)
            .map_err(|e| TenantRepositoryError::InvalidName(e.to_string()))?;
        let existing = sqlx::query("SELECT * FROM tenants WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| TenantRepositoryError::Database(e.to_string()))?;

        if let Some(row) = existing {
            return Ok((Self::tenant_from_row(&row), false));
        }

        let tenant_id = Ulid::new().to_string();
        sqlx::query("INSERT INTO tenants (tenant_id, slug, display_name) VALUES (?, ?, ?)")
            .bind(&tenant_id)
            .bind(slug)
            .bind(display_name)
            .execute(&self.pool)
            .await
            .map_err(|e| TenantRepositoryError::Database(e.to_string()))?;

        // Invalidate cached count so next list_tenants picks up the new row.
        self.cached_total.store(-1, Ordering::Relaxed);

        let row = sqlx::query("SELECT * FROM tenants WHERE tenant_id = ?")
            .bind(&tenant_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| TenantRepositoryError::Database(e.to_string()))?;

        Ok((Self::tenant_from_row(&row), true))
    }

    async fn get_tenant(&self, tenant_id: &str) -> Result<Option<Tenant>, TenantRepositoryError> {
        // The slug wins over the id (the JWT tenant claim is the slug), so a row whose id equals
        // another row's slug can never shadow it.
        let row = sqlx::query(
            "SELECT * FROM tenants WHERE slug = ? OR tenant_id = ? \
             ORDER BY slug = ? DESC LIMIT 1",
        )
        .bind(tenant_id)
        .bind(tenant_id)
        .bind(tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| TenantRepositoryError::Database(e.to_string()))?;

        Ok(row.map(|r| Self::tenant_from_row(&r)))
    }

    async fn list_tenants(
        &self,
        offset: i32,
        limit: i32,
    ) -> Result<(Vec<Tenant>, i32), TenantRepositoryError> {
        let mut total = self.cached_total.load(Ordering::Relaxed);
        if total < 0 {
            total = sqlx::query_scalar("SELECT COUNT(*) FROM tenants")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| TenantRepositoryError::Database(e.to_string()))?;
            self.cached_total.store(total, Ordering::Relaxed);
        }

        // `tenant_id` breaks ties of the second-resolution timestamp, so pages never overlap.
        let rows = sqlx::query(
            "SELECT * FROM tenants ORDER BY created_at DESC, tenant_id LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| TenantRepositoryError::Database(e.to_string()))?;

        let tenants = rows.iter().map(Self::tenant_from_row).collect();
        Ok((tenants, total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn setup() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE tenants (
                tenant_id TEXT PRIMARY KEY,
                slug TEXT NOT NULL UNIQUE,
                display_name TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn test_get_or_create_creates_new_tenant() {
        let pool = setup().await;
        let repo = SqlTenantRepository::new(pool, true);
        let (tenant, created) = repo
            .get_or_create_by_slug("acme", "Acme Corp")
            .await
            .unwrap();
        assert!(created);
        assert_eq!(tenant.slug, "acme");
        assert_eq!(tenant.display_name, "Acme Corp");
        assert!(!tenant.tenant_id.is_empty());
    }

    #[tokio::test]
    async fn test_get_or_create_returns_existing_tenant() {
        let pool = setup().await;
        let repo = SqlTenantRepository::new(pool, true);
        let (t1, _) = repo
            .get_or_create_by_slug("acme", "Acme Corp")
            .await
            .unwrap();
        let (t2, created) = repo
            .get_or_create_by_slug("acme", "Different")
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(t1.tenant_id, t2.tenant_id);
    }

    #[tokio::test]
    async fn test_list_tenants_paginated() {
        let pool = setup().await;
        let repo = SqlTenantRepository::new(pool, true);
        repo.get_or_create_by_slug("a", "A").await.unwrap();
        repo.get_or_create_by_slug("b", "B").await.unwrap();
        repo.get_or_create_by_slug("c", "C").await.unwrap();
        let (tenants, total) = repo.list_tenants(0, 2).await.unwrap();
        assert_eq!(total, 3);
        assert_eq!(tenants.len(), 2);
    }

    async fn insert_raw(pool: &SqlitePool, slug: &str) {
        sqlx::query("INSERT INTO tenants (tenant_id, slug) VALUES (?, ?)")
            .bind(format!("id-{slug}"))
            .bind(slug)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Asserts that the startup check refused the stored row `slug`, naming it.
    fn assert_row_refused(result: Result<(), TenantRepositoryError>, slug: &str) {
        match result {
            Err(TenantRepositoryError::InvalidName(message)) => {
                assert!(message.contains(&format!("slug '{slug}'")), "{message}");
            }
            other => panic!("{slug}: {other:?}"),
        }
    }

    #[tokio::test]
    async fn startup_accepts_stored_tenants_with_usable_names() {
        let pool = setup().await;
        let repo = SqlTenantRepository::new(pool.clone(), true);
        repo.get_or_create_by_slug("acme", "Acme").await.unwrap();
        repo.get_or_create_by_slug("globex", "Globex")
            .await
            .unwrap();
        refuse_reserved_tenant_rows(pool, true).await.unwrap();
    }

    #[tokio::test]
    async fn startup_refuses_a_default_row_only_when_authentication_is_on() {
        let pool = setup().await;
        insert_raw(&pool, "default").await;
        refuse_reserved_tenant_rows(pool.clone(), false)
            .await
            .unwrap();
        assert_row_refused(refuse_reserved_tenant_rows(pool, true).await, "default");
    }

    #[tokio::test]
    async fn startup_matches_reserved_names_ignoring_case() {
        let pool = setup().await;
        insert_raw(&pool, "SYSTEM").await;
        assert_row_refused(refuse_reserved_tenant_rows(pool, false).await, "SYSTEM");
    }

    #[tokio::test]
    async fn startup_refuses_a_stored_row_with_a_reserved_name_and_names_the_row() {
        for reserved in plexspaces_common::RESERVED_TENANT_NAMES {
            let pool = setup().await;
            insert_raw(&pool, "acme").await;
            insert_raw(&pool, reserved).await;
            let message = match refuse_reserved_tenant_rows(pool, true).await {
                Err(TenantRepositoryError::InvalidName(message)) => message,
                other => panic!("{reserved}: {other:?}"),
            };
            assert!(message.contains(&format!("slug '{reserved}'")), "{message}");
            assert!(
                message.contains(&format!("id 'id-{reserved}'")),
                "{message}"
            );
            assert!(!message.contains("acme"), "{message}");
        }
    }

    #[tokio::test]
    async fn the_startup_check_reads_every_page() {
        let pool = setup().await;
        for n in 0..RESERVED_NAME_CHECK_PAGE + 1 {
            insert_raw(&pool, &format!("tenant-{n}")).await;
        }
        refuse_reserved_tenant_rows(pool.clone(), true)
            .await
            .unwrap();
        // The bad row sorts anywhere (order is by creation time); it is found on the last page too.
        insert_raw(&pool, "system").await;
        assert_row_refused(refuse_reserved_tenant_rows(pool, true).await, "system");
    }

    #[tokio::test]
    async fn get_tenant_prefers_the_slug_over_an_id_equal_to_it() {
        let pool = setup().await;
        sqlx::query("INSERT INTO tenants (tenant_id, slug) VALUES ('aaa', 'other')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO tenants (tenant_id, slug) VALUES ('zzz', 'aaa')")
            .execute(&pool)
            .await
            .unwrap();
        let repo = SqlTenantRepository::new(pool, true);
        assert_eq!(
            repo.get_tenant("aaa").await.unwrap().unwrap().tenant_id,
            "zzz"
        );
        assert_eq!(
            repo.get_tenant("other").await.unwrap().unwrap().tenant_id,
            "aaa"
        );
    }

    #[tokio::test]
    async fn creating_the_default_tenant_follows_the_authentication_mode() {
        let auth_on = SqlTenantRepository::new(setup().await, true);
        assert!(matches!(
            auth_on.get_or_create_by_slug("default", "default").await,
            Err(TenantRepositoryError::InvalidName(_))
        ));
        let auth_off = SqlTenantRepository::new(setup().await, false);
        let (tenant, created) = auth_off
            .get_or_create_by_slug("default", "default")
            .await
            .unwrap();
        assert!(created);
        assert_eq!(tenant.slug, "default");
        // Names that are never usable stay refused with authentication off.
        assert!(matches!(
            auth_off.get_or_create_by_slug("system", "system").await,
            Err(TenantRepositoryError::InvalidName(m)) if m == "tenant name is reserved"
        ));
    }

    #[tokio::test]
    async fn test_get_tenant_not_found() {
        let pool = setup().await;
        let repo = SqlTenantRepository::new(pool, true);
        let result = repo.get_tenant("nonexistent").await.unwrap();
        assert!(result.is_none());
    }
}
