// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Creates the admin user a node is configured with (`security.bootstrap_admin`).
//!
//! Without an identity provider nothing else creates a user, and an API token needs one (its
//! `user_id` is a foreign key). The user goes through the same repository calls the OIDC login
//! uses, so there is one way to create an account.

use super::{TenantRepository, TenantRepositoryError, UserRepository, UserRepositoryError};
use plexspaces_common::security_validator::{validate_bootstrap_admin, SecurityValidationError};
use plexspaces_proto::node::v1::BootstrapAdmin;
use plexspaces_proto::security::v1::{GetOrCreateByEmailRequest, UpdateUserRequest, User};

/// Value of `User.provider` for an account created from the release configuration.
pub const BOOTSTRAP_PROVIDER: &str = "bootstrap";

/// Why the bootstrap admin could not be ensured.
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    /// The configured email or tenant is not valid.
    #[error(transparent)]
    Invalid(#[from] SecurityValidationError),
    /// The tenant record could not be ensured.
    #[error("SecurityConfig.bootstrap_admin tenant: {0}")]
    Tenant(#[from] TenantRepositoryError),
    /// The user record could not be read or written.
    #[error("SecurityConfig.bootstrap_admin user: {0}")]
    User(#[from] UserRepositoryError),
}

/// Makes sure `spec.email` exists in `spec.tenant_id` as an admin; returns the account.
///
/// Safe to repeat and to run on several nodes at once: the unique `(tenant, email)` index lets
/// one insert win and the others read its row. An existing account is only ever promoted
/// (nothing else is rewritten), never demoted, so removing the setting later leaves it as it is.
///
/// # Errors
/// [`BootstrapError`]; the node refuses to start on it.
pub async fn ensure_bootstrap_admin(
    users: &dyn UserRepository,
    tenants: &dyn TenantRepository,
    spec: &BootstrapAdmin,
) -> Result<User, BootstrapError> {
    validate_bootstrap_admin(spec)?;
    tenants
        .get_or_create_by_slug(&spec.tenant_id, &spec.tenant_id)
        .await?;
    // An existing account is left as it is: `get_or_create_by_email` would rewrite its display
    // name and avatar from this (empty) request on every start.
    let user = match find_user(users, spec).await? {
        Some(user) => user,
        None => create_user(users, spec).await?,
    };
    if user.admin {
        return Ok(user);
    }
    Ok(users
        .update_user(&UpdateUserRequest {
            user_id: user.user_id,
            admin: Some(true),
            ..Default::default()
        })
        .await?)
}

async fn find_user(
    users: &dyn UserRepository,
    spec: &BootstrapAdmin,
) -> Result<Option<User>, UserRepositoryError> {
    let (found, _) = users
        .list_users(Some(&spec.tenant_id), Some(&spec.email), 0, 1)
        .await?;
    Ok(found.into_iter().next())
}

async fn create_user(
    users: &dyn UserRepository,
    spec: &BootstrapAdmin,
) -> Result<User, UserRepositoryError> {
    let request = GetOrCreateByEmailRequest {
        email: spec.email.clone(),
        tenant_id: spec.tenant_id.clone(),
        provider: BOOTSTRAP_PROVIDER.to_string(),
        ..Default::default()
    };
    match users.get_or_create_by_email(&request).await {
        Ok((user, _)) => Ok(user),
        // Another node inserted the account first (unique tenant+email): read its row. Any
        // other failure, such as a database outage, stays an error.
        Err(error) => find_user(users, spec).await?.ok_or(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_service::{SqlTenantRepository, SqlUserRepository};
    use sqlx::sqlite::SqlitePoolOptions;
    use std::sync::Arc;

    async fn migrate(pool: &sqlx::SqlitePool) {
        for migration in [
            include_str!("../../../../db/migrations/sqlite/016_users.up.sql"),
            include_str!("../../../../db/migrations/sqlite/017_tenants.up.sql"),
        ] {
            sqlx::raw_sql(migration).execute(pool).await.unwrap();
        }
    }

    async fn repos() -> (Arc<SqlUserRepository>, Arc<SqlTenantRepository>) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        migrate(&pool).await;
        (
            Arc::new(SqlUserRepository::new(pool.clone())),
            Arc::new(SqlTenantRepository::new(pool, true)),
        )
    }

    fn spec(email: &str, tenant: &str) -> BootstrapAdmin {
        BootstrapAdmin {
            email: email.into(),
            tenant_id: tenant.into(),
        }
    }

    #[tokio::test]
    async fn creates_an_admin_once_and_repeats_as_a_no_op() {
        let (users, tenants) = repos().await;
        let first = ensure_bootstrap_admin(&*users, &*tenants, &spec("ops@example.com", "acme"))
            .await
            .unwrap();
        let again = ensure_bootstrap_admin(&*users, &*tenants, &spec("ops@example.com", "acme"))
            .await
            .unwrap();
        assert!(first.admin);
        assert_eq!(first.provider, BOOTSTRAP_PROVIDER);
        assert_eq!(first.user_id, again.user_id);
        let (all, total) = users.list_users(None, None, 0, 10).await.unwrap();
        assert_eq!((all.len(), total), (1, 1));
        let (tenant_rows, _) = tenants.list_tenants(0, 10).await.unwrap();
        assert_eq!(tenant_rows.len(), 1);
    }

    #[tokio::test]
    async fn promotes_an_existing_non_admin_user_and_keeps_its_other_fields() {
        let (users, tenants) = repos().await;
        users
            .get_or_create_by_email(&GetOrCreateByEmailRequest {
                email: "first@example.com".into(),
                tenant_id: "acme".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (member, _) = users
            .get_or_create_by_email(&GetOrCreateByEmailRequest {
                email: "ops@example.com".into(),
                tenant_id: "acme".into(),
                roles: vec!["viewer".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!member.admin);
        let promoted = ensure_bootstrap_admin(&*users, &*tenants, &spec("ops@example.com", "acme"))
            .await
            .unwrap();
        assert!(promoted.admin);
        assert_eq!(promoted.user_id, member.user_id);
        assert_eq!(promoted.roles, vec!["viewer".to_string()]);
    }

    #[tokio::test]
    async fn an_existing_account_keeps_its_profile_across_restarts() {
        let (users, tenants) = repos().await;
        users
            .get_or_create_by_email(&GetOrCreateByEmailRequest {
                email: "ops@example.com".into(),
                tenant_id: "acme".into(),
                display_name: "Ops Person".into(),
                avatar_url: "https://img/ops.png".into(),
                provider: "oidc".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let admin = ensure_bootstrap_admin(&*users, &*tenants, &spec("ops@example.com", "acme"))
            .await
            .unwrap();
        let again = ensure_bootstrap_admin(&*users, &*tenants, &spec("ops@example.com", "acme"))
            .await
            .unwrap();
        for user in [admin, again] {
            assert_eq!(user.display_name, "Ops Person");
            assert_eq!(user.avatar_url, "https://img/ops.png");
            assert_eq!(user.provider, "oidc");
        }
    }

    /// Several connections on a file database, so the creators really overlap (the in-memory
    /// pool of the other tests serializes them).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn nodes_starting_together_on_one_database_leave_one_tenant_and_one_account() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("users.db").display());
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect(&url)
            .await
            .unwrap();
        migrate(&pool).await;
        let start = Arc::new(tokio::sync::Barrier::new(8));
        let calls = (0..8).map(|_| {
            let (pool, start) = (pool.clone(), start.clone());
            tokio::spawn(async move {
                let users = SqlUserRepository::new(pool.clone());
                let tenants = SqlTenantRepository::new(pool, true);
                start.wait().await;
                ensure_bootstrap_admin(&users, &tenants, &spec("ops@example.com", "acme")).await
            })
        })
        .collect::<Vec<_>>(); // all spawned before any is awaited, or the barrier never opens
        let mut ids = std::collections::HashSet::new();
        for call in calls {
            ids.insert(call.await.unwrap().unwrap().user_id);
        }
        assert_eq!(ids.len(), 1);
        let users = SqlUserRepository::new(pool.clone());
        assert_eq!(users.list_users(None, None, 0, 10).await.unwrap().1, 1);
        let tenants = SqlTenantRepository::new(pool, true);
        assert_eq!(tenants.list_tenants(0, 10).await.unwrap().1, 1);
    }

    #[tokio::test]
    async fn refuses_an_invalid_email_or_tenant_without_writing() {
        let (users, tenants) = repos().await;
        for bad in [
            spec("not-an-email", "acme"),
            spec("a b@example.com", "acme"),
            spec("ops@example.com", ""),
            spec("ops@example.com", "bad tenant!"),
        ] {
            let err = ensure_bootstrap_admin(&*users, &*tenants, &bad)
                .await
                .unwrap_err();
            assert!(matches!(err, BootstrapError::Invalid(_)), "{bad:?}: {err}");
        }
        assert_eq!(users.list_users(None, None, 0, 10).await.unwrap().1, 0);
    }

    #[tokio::test]
    async fn the_email_filter_is_exact_and_tenant_scoped() {
        let (users, tenants) = repos().await;
        ensure_bootstrap_admin(&*users, &*tenants, &spec("ops@example.com", "acme"))
            .await
            .unwrap();
        ensure_bootstrap_admin(&*users, &*tenants, &spec("ops@example.com", "other"))
            .await
            .unwrap();
        let hit = users
            .list_users(Some("acme"), Some("ops@example.com"), 0, 10)
            .await
            .unwrap();
        assert_eq!(hit.1, 1);
        assert_eq!(hit.0[0].tenant_id, "acme");
        let miss = users
            .list_users(Some("acme"), Some("OPS@example.com"), 0, 10)
            .await
            .unwrap();
        assert_eq!(miss.1, 0);
        let both = users.list_users(None, Some("ops@example.com"), 0, 10).await.unwrap();
        assert_eq!(both.1, 2);
    }
}
