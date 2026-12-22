// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! User repository — storage abstraction for OAuth user records.

use async_trait::async_trait;
use plexspaces_common::{normalize_namespace_entries, validate_namespace_entries};
use plexspaces_proto::security::v1::{
    GetOrCreateByEmailRequest, SetUserGrantsRequest, UpdateUserRequest, User,
};
use sqlx::sqlite::SqlitePool;
use sqlx::Row;

/// Storage of users, keyed by email.
#[async_trait]
pub trait UserRepository: Send + Sync + 'static {
    /// Returns the user with this email, creating it if missing; the flag says whether it was created.
    async fn get_or_create_by_email(
        &self,
        req: &GetOrCreateByEmailRequest,
    ) -> Result<(User, bool), UserRepositoryError>;

    /// Applies the profile fields (`display_name`, `admin`, `avatar_url`) that `req` sets.
    async fn update_user(&self, req: &UpdateUserRequest) -> Result<User, UserRepositoryError>;

    /// Replaces the roles, groups and allowed namespaces of a user; an empty list clears.
    ///
    /// The namespaces are validated (`InvalidNamespaces`) and stored normalized. This is the
    /// only write path of the three lists besides account creation. Authorization is the
    /// caller's job.
    async fn set_user_grants(
        &self,
        req: &SetUserGrantsRequest,
    ) -> Result<User, UserRepositoryError>;

    /// Look up a user by their primary key (user_id).
    async fn find_by_id(&self, user_id: &str) -> Result<Option<User>, UserRepositoryError>;

    /// Paginated user listing. Pass `tenant_filter = None` to return all tenants (admin only).
    async fn list_users(
        &self,
        tenant_filter: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> Result<(Vec<User>, i32), UserRepositoryError>;
}

#[derive(Debug, thiserror::Error)]
pub enum UserRepositoryError {
    #[error("Database error: {0}")]
    Database(String),
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Invalid allowed namespaces: {0}")]
    InvalidNamespaces(#[from] plexspaces_common::NamespaceListError),
}

/// SQLite-backed [`UserRepository`].
pub struct SqlUserRepository {
    pool: SqlitePool,
}

impl SqlUserRepository {
    /// A repository over `pool`.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    fn unix_to_timestamp(ts: Option<i64>) -> Option<prost_types::Timestamp> {
        ts.filter(|&t| t > 0).map(|t| prost_types::Timestamp {
            seconds: t,
            nanos: 0,
        })
    }

    fn user_from_row(row: &sqlx::sqlite::SqliteRow) -> User {
        let roles_json: String = row.get("roles_json");
        let groups_json: String = row.get("groups_json");
        let roles: Vec<String> = serde_json::from_str(&roles_json).unwrap_or_default();
        let groups: Vec<String> = serde_json::from_str(&groups_json).unwrap_or_default();
        // Stored as a JSON array like `roles_json` (a delimited string would break on a name
        // that contains the delimiter; a join table is never queried by namespace and could not
        // be replaced atomically with the user row).
        let allowed_namespaces_json: String = row.get("allowed_namespaces_json");
        let allowed_namespaces: Vec<String> = serde_json::from_str(&allowed_namespaces_json)
            .unwrap_or_else(|_| {
                // Fail closed: unreadable namespaces mean the user reaches none.
                tracing::warn!(user_id = %row.get::<String, _>("user_id"), "auth.user.allowed_namespaces_corrupt");
                Vec::new()
            });
        let last_login: Option<i64> = row.get("last_login");
        let created_at: Option<i64> = row.get("created_at");
        let updated_at: Option<i64> = row.get("updated_at");

        User {
            user_id: row.get("user_id"),
            email: row.get("email"),
            tenant_id: row.get("tenant_id"),
            display_name: row.get("display_name"),
            admin: row.get::<i32, _>("admin") != 0,
            last_login: Self::unix_to_timestamp(last_login),
            created_at: Self::unix_to_timestamp(created_at),
            updated_at: Self::unix_to_timestamp(updated_at),
            roles,
            groups,
            avatar_url: row.get("avatar_url"),
            provider: row.get("provider"),
            provider_sub: row.get("provider_sub"),
            allowed_namespaces,
        }
    }

    /// Stamps the login time and refreshes the profile fields of an existing user.
    async fn record_login(
        &self,
        req: &GetOrCreateByEmailRequest,
    ) -> Result<(), UserRepositoryError> {
        sqlx::query(
            "UPDATE users SET last_login = strftime('%s', 'now'), display_name = ?, avatar_url = ?, updated_at = strftime('%s', 'now') WHERE tenant_id = ? AND email = ?",
        )
        .bind(&req.display_name)
        .bind(&req.avatar_url)
        .bind(&req.tenant_id)
        .bind(&req.email)
        .execute(&self.pool)
        .await
        .map_err(|e| UserRepositoryError::Database(e.to_string()))?;
        Ok(())
    }

    async fn insert_user(
        &self,
        req: &GetOrCreateByEmailRequest,
    ) -> Result<User, UserRepositoryError> {
        let user_id = ulid::Ulid::new().to_string();
        let roles_json = serde_json::to_string(&req.roles).unwrap_or_else(|_| "[]".into());
        let groups_json = serde_json::to_string(&req.groups).unwrap_or_else(|_| "[]".into());
        let allowed_namespaces = normalize_namespace_entries(&req.allowed_namespaces);
        let namespaces_json =
            serde_json::to_string(&allowed_namespaces).unwrap_or_else(|_| "[]".into());

        // The first user of a tenant is its admin. The check is part of the INSERT, so two first
        // logins at once cannot both (or neither) become admin.
        let admin: bool = sqlx::query_scalar(
            r#"INSERT INTO users (user_id, email, tenant_id, display_name, admin, roles_json, groups_json, avatar_url, provider, provider_sub, allowed_namespaces_json, last_login)
               VALUES (?, ?, ?, ?, NOT EXISTS (SELECT 1 FROM users WHERE tenant_id = ?), ?, ?, ?, ?, ?, ?, strftime('%s', 'now'))
               RETURNING admin"#,
        )
        .bind(&user_id)
        .bind(&req.email)
        .bind(&req.tenant_id)
        .bind(&req.display_name)
        .bind(&req.tenant_id)
        .bind(&roles_json)
        .bind(&groups_json)
        .bind(&req.avatar_url)
        .bind(&req.provider)
        .bind(&req.provider_sub)
        .bind(&namespaces_json)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

        Ok(User {
            user_id,
            email: req.email.clone(),
            tenant_id: req.tenant_id.clone(),
            display_name: req.display_name.clone(),
            admin,
            last_login: None,
            created_at: None,
            updated_at: None,
            roles: req.roles.clone(),
            groups: req.groups.clone(),
            avatar_url: req.avatar_url.clone(),
            provider: req.provider.clone(),
            provider_sub: req.provider_sub.clone(),
            allowed_namespaces,
        })
    }
}

#[async_trait]
impl UserRepository for SqlUserRepository {
    async fn get_or_create_by_email(
        &self,
        req: &GetOrCreateByEmailRequest,
    ) -> Result<(User, bool), UserRepositoryError> {
        // Applies to creation only: an existing user keeps its stored namespaces, which only
        // `set_user_grants` changes.
        validate_namespace_entries(&req.allowed_namespaces)?;
        // Email is unique per tenant, so another tenant's user is never matched or updated.
        let existing = sqlx::query("SELECT * FROM users WHERE tenant_id = ? AND email = ?")
            .bind(&req.tenant_id)
            .bind(&req.email)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

        if let Some(row) = existing {
            let user = Self::user_from_row(&row);
            self.record_login(req).await?;
            Ok((user, false))
        } else {
            Ok((self.insert_user(req).await?, true))
        }
    }

    async fn list_users(
        &self,
        tenant_filter: Option<&str>,
        offset: i32,
        limit: i32,
    ) -> Result<(Vec<User>, i32), UserRepositoryError> {
        let (total, rows) = if let Some(tid) = tenant_filter {
            let total: i32 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE tenant_id = ?")
                .bind(tid)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

            let rows = sqlx::query(
                "SELECT * FROM users WHERE tenant_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?",
            )
            .bind(tid)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

            (total, rows)
        } else {
            let total: i32 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

            let rows = sqlx::query("SELECT * FROM users ORDER BY created_at DESC LIMIT ? OFFSET ?")
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

            (total, rows)
        };

        let users = rows.iter().map(Self::user_from_row).collect();
        Ok((users, total))
    }

    async fn find_by_id(&self, user_id: &str) -> Result<Option<User>, UserRepositoryError> {
        let row = sqlx::query("SELECT * FROM users WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| UserRepositoryError::Database(e.to_string()))?;
        Ok(row.as_ref().map(Self::user_from_row))
    }

    async fn set_user_grants(
        &self,
        req: &SetUserGrantsRequest,
    ) -> Result<User, UserRepositoryError> {
        validate_namespace_entries(&req.allowed_namespaces)?;
        let roles_json = serde_json::to_string(&req.roles).unwrap_or_else(|_| "[]".into());
        let groups_json = serde_json::to_string(&req.groups).unwrap_or_else(|_| "[]".into());
        let namespaces_json =
            serde_json::to_string(&normalize_namespace_entries(&req.allowed_namespaces))
                .unwrap_or_else(|_| "[]".into());

        let updated = sqlx::query(
            r#"UPDATE users SET roles_json = ?, groups_json = ?, allowed_namespaces_json = ?, updated_at = strftime('%s', 'now')
               WHERE user_id = ?"#,
        )
        .bind(&roles_json)
        .bind(&groups_json)
        .bind(&namespaces_json)
        .bind(&req.user_id)
        .execute(&self.pool)
        .await
        .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

        if updated.rows_affected() == 0 {
            return Err(UserRepositoryError::NotFound(format!(
                "User {} not found",
                req.user_id
            )));
        }
        self.find_by_id(&req.user_id)
            .await?
            .ok_or_else(|| UserRepositoryError::NotFound(format!("User {} not found", req.user_id)))
    }

    async fn update_user(&self, req: &UpdateUserRequest) -> Result<User, UserRepositoryError> {
        let existing = sqlx::query("SELECT * FROM users WHERE user_id = ?")
            .bind(&req.user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

        let row = existing.ok_or_else(|| {
            UserRepositoryError::NotFound(format!("User {} not found", req.user_id))
        })?;

        let mut user = Self::user_from_row(&row);

        if !req.display_name.is_empty() {
            user.display_name = req.display_name.clone();
        }
        if let Some(admin) = req.admin {
            user.admin = admin;
        }
        if !req.avatar_url.is_empty() {
            user.avatar_url = req.avatar_url.clone();
        }

        sqlx::query(
            r#"UPDATE users SET display_name = ?, admin = ?, avatar_url = ?, updated_at = strftime('%s', 'now')
               WHERE user_id = ?"#,
        )
        .bind(&user.display_name)
        .bind(user.admin as i32)
        .bind(&user.avatar_url)
        .bind(&req.user_id)
        .execute(&self.pool)
        .await
        .map_err(|e| UserRepositoryError::Database(e.to_string()))?;

        Ok(user)
    }
}
