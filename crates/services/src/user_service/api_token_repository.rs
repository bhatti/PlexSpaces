// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! API token repository — metadata storage for long-lived JWT API tokens.
//!
//! ## Design
//! API tokens are standard JWTs signed with the same key pair as session tokens.
//! The `api_tokens` table stores metadata (name, scopes, expiry, revocation) so
//! tokens can be listed, revoked, and audited. The JWT `jti` claim equals `token_id`.
//!
//! Revocation check: the JWT middleware validates signature + expiry as usual;
//! for API tokens (identified by `jti` presence), a revocation check against
//! this table ensures revoked tokens are rejected.

use async_trait::async_trait;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::security::v1::ApiToken;
use sqlx::sqlite::SqlitePool;
use sqlx::Row;
#[cfg(test)]
use ulid::Ulid;

#[async_trait]
pub trait ApiTokenRepository: Send + Sync + 'static {
    /// Record a newly created API token's metadata and return the stored record.
    /// The actual JWT is generated externally; this stores the tracking record.
    ///
    /// Reads `token_id`, `user_id`, `tenant_id`, `name`, `scopes`, `namespaces`, `expires_at`
    /// and `is_admin` of `token`; the other fields are set by the store. Design decision: the
    /// proto `ApiToken` is the parameter object, so the record has one definition and a new
    /// field does not grow a positional parameter list. Rejected alternative: a Rust-only
    /// request struct duplicating the proto message.
    async fn create(&self, token: &ApiToken) -> Result<ApiToken, ApiTokenRepositoryError>;

    /// Check if a token_id (JWT jti) is revoked. Returns true if revoked.
    async fn is_revoked(&self, token_id: &str) -> Result<bool, ApiTokenRepositoryError>;

    /// Soft-delete (revoke) a token of the caller's tenant.
    ///
    /// The owner or an admin of the token's tenant may revoke it; a token of another tenant is
    /// `NotFound` unless the caller holds the system scope, and a non-owner non-admin gets
    /// `PermissionDenied`.
    async fn revoke(
        &self,
        ctx: &RequestContext,
        token_id: &str,
    ) -> Result<(), ApiTokenRepositoryError>;

    /// Paginated list of a user's tokens (non-revoked only).
    async fn list_for_user(
        &self,
        user_id: &str,
        offset: i32,
        limit: i32,
    ) -> Result<(Vec<ApiToken>, i32), ApiTokenRepositoryError>;
}

#[derive(Debug, thiserror::Error)]
pub enum ApiTokenRepositoryError {
    #[error("Database error: {0}")]
    Database(String),
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Permission denied: {0}")]
    PermissionDenied(String),
}

pub struct SqlApiTokenRepository {
    pool: SqlitePool,
}

impl SqlApiTokenRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    fn token_from_row(row: &sqlx::sqlite::SqliteRow) -> ApiToken {
        let scopes_json: String = row.get("scopes_json");
        let scopes: Vec<String> = serde_json::from_str(&scopes_json).unwrap_or_default();
        let namespaces_json: String = row.get("namespaces_json");
        let namespaces: Vec<String> = serde_json::from_str(&namespaces_json).unwrap_or_else(|_| {
            // Fail closed: unreadable namespaces mean the token reaches none.
            tracing::warn!(token_id = %row.get::<String, _>("token_id"), "auth.api_token.namespaces_corrupt");
            Vec::new()
        });
        let expires_at: Option<i64> = row.get("expires_at");
        let created_at: Option<i64> = row.get("created_at");
        let last_used_at: Option<i64> = row.get("last_used_at");
        let revoked_at: Option<i64> = row.get("revoked_at");
        let is_admin: i64 = row.try_get("is_admin").unwrap_or(0);

        ApiToken {
            token_id: row.get("token_id"),
            user_id: row.get("user_id"),
            tenant_id: row.get("tenant_id"),
            name: row.get("name"),
            prefix: String::new(),
            scopes,
            expires_at: expires_at
                .filter(|&t| t > 0)
                .map(|t| prost_types::Timestamp {
                    seconds: t,
                    nanos: 0,
                }),
            created_at: created_at
                .filter(|&t| t > 0)
                .map(|t| prost_types::Timestamp {
                    seconds: t,
                    nanos: 0,
                }),
            last_used_at: last_used_at
                .filter(|&t| t > 0)
                .map(|t| prost_types::Timestamp {
                    seconds: t,
                    nanos: 0,
                }),
            revoked: revoked_at.filter(|&t| t > 0).is_some(),
            is_admin: is_admin != 0,
            namespaces,
        }
    }
}

#[async_trait]
impl ApiTokenRepository for SqlApiTokenRepository {
    async fn create(&self, token: &ApiToken) -> Result<ApiToken, ApiTokenRepositoryError> {
        let token_id = token.token_id.as_str();
        let scopes_json = serde_json::to_string(&token.scopes).unwrap_or_else(|_| "[]".into());
        let namespaces_json =
            serde_json::to_string(&token.namespaces).unwrap_or_else(|_| "[]".into());
        let expires_at = token.expires_at.as_ref().map(|ts| ts.seconds);

        let prefix = &token_id[..8.min(token_id.len())];

        sqlx::query(
            r#"INSERT INTO api_tokens
               (token_id, user_id, tenant_id, name, prefix, token_hash, scopes_json, namespaces_json, expires_at, is_admin)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(token_id)
        .bind(&token.user_id)
        .bind(&token.tenant_id)
        .bind(&token.name)
        .bind(prefix)
        .bind(token_id)
        .bind(&scopes_json)
        .bind(&namespaces_json)
        .bind(expires_at)
        .bind(token.is_admin as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| ApiTokenRepositoryError::Database(e.to_string()))?;

        let row = sqlx::query("SELECT * FROM api_tokens WHERE token_id = ?")
            .bind(token_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| ApiTokenRepositoryError::Database(e.to_string()))?;

        Ok(Self::token_from_row(&row))
    }

    async fn is_revoked(&self, token_id: &str) -> Result<bool, ApiTokenRepositoryError> {
        let row = sqlx::query("SELECT revoked_at FROM api_tokens WHERE token_id = ?")
            .bind(token_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ApiTokenRepositoryError::Database(e.to_string()))?;

        match row {
            None => Ok(false),
            Some(r) => {
                let revoked_at: Option<i64> = r.get("revoked_at");
                Ok(revoked_at.filter(|&t| t > 0).is_some())
            }
        }
    }

    async fn revoke(
        &self,
        ctx: &RequestContext,
        token_id: &str,
    ) -> Result<(), ApiTokenRepositoryError> {
        let row = sqlx::query(
            "SELECT user_id, tenant_id, revoked_at FROM api_tokens WHERE token_id = ?",
        )
        .bind(token_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ApiTokenRepositoryError::Database(e.to_string()))?;

        // A token of another tenant is reported as absent so its id cannot be probed.
        let row = row
            .filter(|row| {
                ctx.is_system_admin() || row.get::<String, _>("tenant_id") == ctx.tenant_id()
            })
            .ok_or_else(|| {
                ApiTokenRepositoryError::NotFound(format!("Token {} not found", token_id))
            })?;

        let owner: String = row.get("user_id");
        let already_revoked: Option<i64> = row.get("revoked_at");

        if already_revoked.filter(|&t| t > 0).is_some() {
            return Ok(());
        }

        if !ctx.is_admin() && ctx.user_id() != Some(owner.as_str()) {
            return Err(ApiTokenRepositoryError::PermissionDenied(
                "Only the token owner or an admin may revoke this token".into(),
            ));
        }

        let now = chrono::Utc::now().timestamp();
        sqlx::query("UPDATE api_tokens SET revoked_at = ? WHERE token_id = ?")
            .bind(now)
            .bind(token_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ApiTokenRepositoryError::Database(e.to_string()))?;

        Ok(())
    }

    async fn list_for_user(
        &self,
        user_id: &str,
        offset: i32,
        limit: i32,
    ) -> Result<(Vec<ApiToken>, i32), ApiTokenRepositoryError> {
        let total: i32 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM api_tokens WHERE user_id = ? AND revoked_at IS NULL",
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ApiTokenRepositoryError::Database(e.to_string()))?;

        let rows = sqlx::query(
            "SELECT * FROM api_tokens
             WHERE user_id = ? AND revoked_at IS NULL
             ORDER BY created_at DESC
             LIMIT ? OFFSET ?",
        )
        .bind(user_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ApiTokenRepositoryError::Database(e.to_string()))?;

        let tokens = rows.iter().map(Self::token_from_row).collect();
        Ok((tokens, total))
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
            "CREATE TABLE users (
                user_id TEXT PRIMARY KEY,
                email TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('u1', 'test@example.com')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE api_tokens (
                token_id TEXT PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                tenant_id TEXT NOT NULL,
                name TEXT NOT NULL,
                prefix TEXT NOT NULL DEFAULT '',
                token_hash TEXT NOT NULL DEFAULT '',
                scopes_json TEXT NOT NULL DEFAULT '[]',
                namespaces_json TEXT NOT NULL DEFAULT '[]',
                expires_at INTEGER,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                last_used_at INTEGER,
                revoked_at INTEGER,
                is_admin INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    /// A token record of user `u1` in tenant `t1` to hand to `create`.
    fn new_token(token_id: &str, name: &str, namespaces: &[&str]) -> ApiToken {
        ApiToken {
            token_id: token_id.to_string(),
            user_id: "u1".to_string(),
            tenant_id: "t1".to_string(),
            name: name.to_string(),
            namespaces: namespaces.iter().map(|n| n.to_string()).collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_create_and_check_revocation() {
        let pool = setup().await;
        let repo = SqlApiTokenRepository::new(pool);
        let token_id = Ulid::new().to_string();

        let token = repo
            .create(&ApiToken {
                scopes: vec!["read".into()],
                ..new_token(&token_id, "ci-token", &["a", "b"])
            })
            .await
            .unwrap();

        assert_eq!(token.user_id, "u1");
        assert_eq!(token.name, "ci-token");
        assert_eq!(token.namespaces, vec!["a".to_string(), "b".to_string()]);
        assert!(!token.revoked);

        assert!(!repo.is_revoked(&token_id).await.unwrap());
        let (listed, _) = repo.list_for_user("u1", 0, 10).await.unwrap();
        assert_eq!(listed[0].namespaces, token.namespaces);
    }

    #[tokio::test]
    async fn corrupt_stored_namespaces_read_as_none() {
        let pool = setup().await;
        let repo = SqlApiTokenRepository::new(pool.clone());
        repo.create(&new_token("tok-corrupt", "t", &["a"])).await.unwrap();
        sqlx::query("UPDATE api_tokens SET namespaces_json = 'not json' WHERE token_id = 'tok-corrupt'")
            .execute(&pool)
            .await
            .unwrap();

        let (listed, _) = repo.list_for_user("u1", 0, 10).await.unwrap();

        assert!(listed[0].namespaces.is_empty());
    }

    fn caller(tenant: &str, user: &str, admin: bool) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), String::new())
            .with_user_id(user.to_string())
            .with_admin(admin)
    }

    async fn repo_with_token(token_id: &str) -> SqlApiTokenRepository {
        let repo = SqlApiTokenRepository::new(setup().await);
        repo.create(&new_token(token_id, "tok", &[])).await.unwrap();
        repo
    }

    #[tokio::test]
    async fn test_revoke_by_owner() {
        let token_id = Ulid::new().to_string();
        let repo = repo_with_token(&token_id).await;

        repo.revoke(&caller("t1", "u1", false), &token_id)
            .await
            .unwrap();
        assert!(repo.is_revoked(&token_id).await.unwrap());
    }

    #[tokio::test]
    async fn test_revoke_permission_denied() {
        let token_id = Ulid::new().to_string();
        let repo = repo_with_token(&token_id).await;

        let err = repo
            .revoke(&caller("t1", "other_user", false), &token_id)
            .await
            .unwrap_err();
        assert!(matches!(err, ApiTokenRepositoryError::PermissionDenied(_)));
        assert!(!repo.is_revoked(&token_id).await.unwrap());
    }

    #[tokio::test]
    async fn test_revoke_tenant_admin_can_revoke_within_tenant() {
        let token_id = Ulid::new().to_string();
        let repo = repo_with_token(&token_id).await;

        repo.revoke(&caller("t1", "admin_user", true), &token_id)
            .await
            .unwrap();
        assert!(repo.is_revoked(&token_id).await.unwrap());
    }

    #[tokio::test]
    async fn test_revoke_tenant_admin_cannot_touch_another_tenant() {
        let token_id = Ulid::new().to_string();
        let repo = repo_with_token(&token_id).await;

        let err = repo
            .revoke(&caller("t2", "admin_user", true), &token_id)
            .await
            .unwrap_err();
        assert!(matches!(err, ApiTokenRepositoryError::NotFound(_)));
        assert!(!repo.is_revoked(&token_id).await.unwrap());
    }

    #[tokio::test]
    async fn test_revoke_system_scope_spans_tenants() {
        let token_id = Ulid::new().to_string();
        let repo = repo_with_token(&token_id).await;

        repo.revoke(&RequestContext::system_admin(), &token_id)
            .await
            .unwrap();
        assert!(repo.is_revoked(&token_id).await.unwrap());
    }

    #[tokio::test]
    async fn test_list_for_user_excludes_revoked() {
        let pool = setup().await;
        let repo = SqlApiTokenRepository::new(pool);

        let id1 = Ulid::new().to_string();
        let id2 = Ulid::new().to_string();
        repo.create(&new_token(&id1, "tok1", &[])).await.unwrap();
        repo.create(&new_token(&id2, "tok2", &[])).await.unwrap();
        repo.revoke(&caller("t1", "u1", false), &id1).await.unwrap();

        let (tokens, total) = repo.list_for_user("u1", 0, 50).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].name, "tok2");
    }
}
