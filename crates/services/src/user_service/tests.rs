// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Tenant-confinement tests of the user service over the real migrations.

use std::sync::Arc;

use plexspaces_actor::ServiceLocator;
use plexspaces_common::request_context_ext::RequestContextExt;
use plexspaces_common::RequestContext;
use plexspaces_proto::security::v1::{
    user_service_server::UserService, CreateApiTokenRequest, DeleteApiTokenRequest,
    GetOrCreateByEmailRequest, ListApiTokensRequest, ListTenantsRequest, ListUsersRequest, SetUserGrantsRequest,
    SetUserGrantsResponse, UpdateUserRequest, User,
};
use sqlx::sqlite::SqlitePoolOptions;
use tonic::metadata::MetadataValue;
use tonic::Request;

use super::grpc::user_error_status;
use super::repository::UserRepositoryError;
use super::{
    resolve_tenant_filter, SqlApiTokenRepository, SqlTenantRepository, SqlUserRepository,
    ApiTokenRepository, TenantRepository, TenantScopeViolation, UserRepository, UserServiceImpl,
};

/// Two tenants with a user each, over the real migrations; authentication is enabled.
struct Fixture {
    service: UserServiceImpl,
    pool: sqlx::SqlitePool,
    tenant_a: String,
    tenant_b: String,
    user_a: User,
    user_b: User,
}

async fn fixture() -> Fixture {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    for migration in [
        include_str!("../../../../db/migrations/sqlite/016_users.up.sql"),
        include_str!("../../../../db/migrations/sqlite/017_tenants.up.sql"),
        include_str!("../../../../db/migrations/sqlite/018_api_tokens.up.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    }
    let users = Arc::new(SqlUserRepository::new(pool.clone()));
    let tenants = Arc::new(SqlTenantRepository::new(pool.clone(), true));
    let tokens = Arc::new(SqlApiTokenRepository::new(pool.clone()));
    let mut created = Vec::new();
    for slug in ["tenant-a", "tenant-b"] {
        let (tenant, _) = tenants.get_or_create_by_slug(slug, slug).await.unwrap();
        let (user, _) = users
            .get_or_create_by_email(&GetOrCreateByEmailRequest {
                email: "shared@example.com".to_string(),
                tenant_id: tenant.tenant_id.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        created.push((tenant.tenant_id, user));
    }
    // The stub always has authentication enabled, whatever the process environment says.
    let locator: Arc<dyn ServiceLocator> =
        Arc::new(plexspaces_actor::TestServiceLocatorStub::new());
    let (tenant_b, user_b) = created.pop().unwrap();
    let (tenant_a, user_a) = created.pop().unwrap();
    Fixture {
        service: UserServiceImpl::new(users, tenants, tokens, locator),
        pool,
        tenant_a,
        tenant_b,
        user_a,
        user_b,
    }
}

/// A request as the auth layer leaves it: tenant, user and admin flag stamped from claims,
/// and the layer's marker.
fn request<T>(payload: T, tenant: &str, user: &str, admin: bool) -> Request<T> {
    let mut request = Request::new(payload);
    request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
    let md = request.metadata_mut();
    md.insert("x-tenant-id", MetadataValue::try_from(tenant).unwrap());
    md.insert("x-user-id", MetadataValue::try_from(user).unwrap());
    md.insert(
        "x-admin",
        MetadataValue::from_static(if admin { "true" } else { "false" }),
    );
    request
}

#[test]
fn only_the_system_scope_may_span_or_name_tenants() {
    let tenant_admin =
        RequestContext::new_without_auth("a".to_string(), String::new()).with_admin(true);
    assert_eq!(
        resolve_tenant_filter(&tenant_admin, ""),
        Ok(Some("a".to_string()))
    );
    assert_eq!(
        resolve_tenant_filter(&tenant_admin, "a"),
        Ok(Some("a".to_string()))
    );
    assert_eq!(
        resolve_tenant_filter(&tenant_admin, "b"),
        Err(TenantScopeViolation)
    );

    let system = RequestContext::system_admin();
    assert_eq!(resolve_tenant_filter(&system, ""), Ok(None));
    assert_eq!(
        resolve_tenant_filter(&system, "b"),
        Ok(Some("b".to_string()))
    );
}

#[tokio::test]
async fn a_tenant_admin_lists_only_its_own_users() {
    let f = fixture().await;
    let own = f
        .service
        .list_users(request(
            ListUsersRequest::default(),
            &f.tenant_a,
            "admin",
            true,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(own.users.len(), 1);
    assert_eq!(own.users[0].user_id, f.user_a.user_id);

    let other = f
        .service
        .list_users(request(
            ListUsersRequest {
                tenant_id_filter: f.tenant_b.clone(),
                ..Default::default()
            },
            &f.tenant_a,
            "admin",
            true,
        ))
        .await
        .unwrap_err();
    assert_eq!(other.code(), tonic::Code::PermissionDenied);
}

#[tokio::test]
async fn a_tenant_admin_sees_only_its_own_tenant() {
    let f = fixture().await;
    let listed = f
        .service
        .list_tenants(request(
            ListTenantsRequest::default(),
            &f.tenant_a,
            "admin",
            true,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.tenants.len(), 1);
    assert_eq!(listed.tenants[0].tenant_id, f.tenant_a);
}

#[tokio::test]
async fn update_user_rejects_oversized_text_fields() {
    let f = fixture().await;
    for (name, update) in [
        (
            "user_id",
            UpdateUserRequest {
                user_id: "u".repeat(129),
                ..Default::default()
            },
        ),
        (
            "request_id",
            UpdateUserRequest {
                user_id: f.user_a.user_id.clone(),
                request_id: "r".repeat(41),
                ..Default::default()
            },
        ),
        (
            "display_name",
            UpdateUserRequest {
                user_id: f.user_a.user_id.clone(),
                display_name: "d".repeat(257),
                ..Default::default()
            },
        ),
        (
            "avatar_url",
            UpdateUserRequest {
                user_id: f.user_a.user_id.clone(),
                avatar_url: "a".repeat(2049),
                ..Default::default()
            },
        ),
    ] {
        let status = f
            .service
            .update_user(request(update, &f.tenant_a, "admin", true))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{name}");
        assert!(
            status.message().contains(name),
            "{name}: {}",
            status.message()
        );
    }
}

#[tokio::test]
async fn a_tenant_admin_cannot_update_or_provision_users_of_another_tenant() {
    let f = fixture().await;
    let update = f
        .service
        .update_user(request(
            UpdateUserRequest {
                user_id: f.user_b.user_id.clone(),
                display_name: "pwned".to_string(),
                ..Default::default()
            },
            &f.tenant_a,
            "admin",
            true,
        ))
        .await
        .unwrap_err();
    assert_eq!(update.code(), tonic::Code::NotFound);

    let provision = f
        .service
        .get_or_create_by_email(request(
            GetOrCreateByEmailRequest {
                email: "x@example.com".to_string(),
                tenant_id: f.tenant_b.clone(),
                ..Default::default()
            },
            &f.tenant_a,
            "admin",
            true,
        ))
        .await
        .unwrap_err();
    assert_eq!(provision.code(), tonic::Code::PermissionDenied);
}

#[tokio::test]
async fn an_update_with_an_oversized_profile_field_is_refused() {
    let f = fixture().await;
    for update in [
        UpdateUserRequest {
            user_id: f.user_b.user_id.clone(),
            display_name: "n".repeat(257),
            ..Default::default()
        },
        UpdateUserRequest {
            user_id: f.user_b.user_id.clone(),
            avatar_url: "u".repeat(2049),
            ..Default::default()
        },
    ] {
        let error = f
            .service
            .update_user(request(update, &f.tenant_b, "admin", true))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    }
}

#[test]
fn a_store_failure_reaches_the_caller_as_a_fixed_text() {
    let status = user_error_status(UserRepositoryError::Database(
        "UNIQUE constraint failed: users.email".to_string(),
    ));
    assert_eq!(status.code(), tonic::Code::Internal);
    assert_eq!(status.message(), "user service request failed");
}

#[tokio::test]
async fn a_tenant_admin_cannot_revoke_a_token_of_another_tenant() {
    let f = fixture().await;
    let minted = f
        .service
        .create_api_token(request(
            CreateApiTokenRequest {
                name: "ci".to_string(),
                ..Default::default()
            },
            &f.tenant_b,
            &f.user_b.user_id,
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    let token_id = minted.token.unwrap().token_id;

    let denied = f
        .service
        .delete_api_token(request(
            DeleteApiTokenRequest {
                token_id,
                ..Default::default()
            },
            &f.tenant_a,
            "admin",
            true,
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), tonic::Code::NotFound);
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

#[tokio::test]
async fn allowed_namespaces_round_trip_and_only_set_user_grants_changes_them() {
    use super::repository::UserRepositoryError;
    let f = fixture().await;
    let users = &f.service.user_repo;
    let create = |allowed: &[&str]| GetOrCreateByEmailRequest {
        email: "ns@example.com".to_string(),
        tenant_id: f.tenant_a.clone(),
        allowed_namespaces: strings(allowed),
        ..Default::default()
    };

    let (created, was_created) = users
        .get_or_create_by_email(&create(&["b", "a", "b"]))
        .await
        .unwrap();
    assert!(was_created);
    assert_eq!(
        created.allowed_namespaces,
        strings(&["a", "b"]),
        "stored normalized"
    );
    let stored = users.find_by_id(&created.user_id).await.unwrap().unwrap();
    assert_eq!(stored.allowed_namespaces, strings(&["a", "b"]));

    let (again, was_created) = users.get_or_create_by_email(&create(&["z"])).await.unwrap();
    assert!(!was_created);
    assert_eq!(
        again.allowed_namespaces,
        strings(&["a", "b"]),
        "login never rewrites the grant"
    );

    let updated = users
        .update_user(&UpdateUserRequest {
            user_id: created.user_id.clone(),
            display_name: "New Name".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(updated.display_name, "New Name");
    assert_eq!(
        updated.allowed_namespaces,
        strings(&["a", "b"]),
        "a profile update keeps grants"
    );

    let grants = |roles: &[&str], groups: &[&str], allowed: &[&str]| SetUserGrantsRequest {
        user_id: created.user_id.clone(),
        roles: strings(roles),
        groups: strings(groups),
        allowed_namespaces: strings(allowed),
        ..Default::default()
    };
    let replaced = users
        .set_user_grants(&grants(&["r"], &["g"], &["z", "*"]))
        .await
        .unwrap();
    assert_eq!(
        replaced.allowed_namespaces,
        strings(&["*"]),
        "the wildcard subsumes names"
    );
    assert_eq!(
        (replaced.roles, replaced.groups),
        (strings(&["r"]), strings(&["g"]))
    );
    let cleared = users.set_user_grants(&grants(&[], &[], &[])).await.unwrap();
    assert!(
        cleared.allowed_namespaces.is_empty()
            && cleared.roles.is_empty()
            && cleared.groups.is_empty()
    );
    let reread = users.find_by_id(&created.user_id).await.unwrap().unwrap();
    assert!(reread.allowed_namespaces.is_empty(), "an empty list clears");

    assert!(matches!(
        users
            .set_user_grants(&grants(&[], &[], &["a/b"]))
            .await
            .map(|_| ()),
        Err(UserRepositoryError::InvalidNamespaces(_))
    ));
    assert!(matches!(
        users
            .get_or_create_by_email(&create(&[""]))
            .await
            .map(|_| ()),
        Err(UserRepositoryError::InvalidNamespaces(_))
    ));
    let missing = SetUserGrantsRequest {
        user_id: "nobody".to_string(),
        ..Default::default()
    };
    assert!(matches!(
        users.set_user_grants(&missing).await.map(|_| ()),
        Err(UserRepositoryError::NotFound(_))
    ));
}

#[tokio::test]
async fn corrupt_stored_namespaces_read_as_none() {
    let f = fixture().await;
    sqlx::query("UPDATE users SET allowed_namespaces_json = 'not json' WHERE user_id = ?")
        .bind(&f.user_a.user_id)
        .execute(&f.pool)
        .await
        .unwrap();

    let stored = f
        .service
        .user_repo
        .find_by_id(&f.user_a.user_id)
        .await
        .unwrap()
        .unwrap();

    assert!(stored.allowed_namespaces.is_empty());
}

#[tokio::test]
async fn provisioning_with_invalid_namespaces_is_invalid_argument() {
    let f = fixture().await;
    let err = f
        .service
        .get_or_create_by_email(request(
            GetOrCreateByEmailRequest {
                email: "x@example.com".to_string(),
                tenant_id: f.tenant_a.clone(),
                allowed_namespaces: strings(&["a b"]),
                ..Default::default()
            },
            &f.tenant_a,
            "admin",
            true,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
}

/// `SetUserGrants` as the caller `(tenant, user, admin)`.
async fn set_grants(
    f: &Fixture,
    caller: (&str, &str, bool),
    target: &User,
    allowed: &[&str],
) -> Result<SetUserGrantsResponse, tonic::Status> {
    f.service
        .set_user_grants(request(
            SetUserGrantsRequest {
                user_id: target.user_id.clone(),
                roles: strings(&["viewer"]),
                groups: strings(&["dev"]),
                allowed_namespaces: strings(allowed),
                ..Default::default()
            },
            caller.0,
            caller.1,
            caller.2,
        ))
        .await
        .map(|response| response.into_inner())
}

#[tokio::test]
async fn only_an_admin_changes_grants_never_the_account_owner() {
    let f = fixture().await;
    let owner = (f.tenant_a.as_str(), f.user_a.user_id.as_str(), false);

    let denied = set_grants(&f, owner, &f.user_a, &["*"]).await.unwrap_err();

    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    let stored = f
        .service
        .user_repo
        .find_by_id(&f.user_a.user_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.allowed_namespaces.is_empty() && stored.groups.is_empty());
}

#[tokio::test]
async fn a_tenant_admin_sets_and_clears_grants_within_its_tenant() {
    let f = fixture().await;
    let admin = (f.tenant_a.as_str(), "admin", true);

    let set = set_grants(&f, admin, &f.user_a, &["b", "a"]).await.unwrap();
    let user = set.user.unwrap();
    assert_eq!(user.allowed_namespaces, strings(&["a", "b"]));
    assert_eq!(
        (user.roles, user.groups),
        (strings(&["viewer"]), strings(&["dev"]))
    );

    let cleared = f
        .service
        .set_user_grants(request(
            SetUserGrantsRequest {
                user_id: f.user_a.user_id.clone(),
                ..Default::default()
            },
            admin.0,
            admin.1,
            admin.2,
        ))
        .await
        .unwrap()
        .into_inner();
    let user = cleared.user.unwrap();
    assert!(user.allowed_namespaces.is_empty() && user.roles.is_empty() && user.groups.is_empty());
}

#[tokio::test]
async fn grants_of_a_user_of_another_tenant_cannot_be_set() {
    let f = fixture().await;
    let admin_of_a = (f.tenant_a.as_str(), "admin", true);

    let denied = set_grants(&f, admin_of_a, &f.user_b, &["a"])
        .await
        .unwrap_err();

    assert_eq!(denied.code(), tonic::Code::NotFound);
    let stored = f
        .service
        .user_repo
        .find_by_id(&f.user_b.user_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.allowed_namespaces.is_empty());
}

#[tokio::test]
async fn invalid_grant_lists_are_invalid_argument() {
    let f = fixture().await;
    let admin = (f.tenant_a.as_str(), "admin", true);
    let namespaces = set_grants(&f, admin, &f.user_a, &["a b"])
        .await
        .unwrap_err();
    assert_eq!(namespaces.code(), tonic::Code::InvalidArgument);

    for (roles, groups) in [
        (vec!["".to_string()], vec![]),
        (vec![], vec!["a,b".to_string()]),
        (vec![], vec!["x".repeat(129)]),
        (vec!["r".to_string(); 65], vec![]),
    ] {
        let err = f
            .service
            .set_user_grants(request(
                SetUserGrantsRequest {
                    user_id: f.user_a.user_id.clone(),
                    roles,
                    groups,
                    ..Default::default()
                },
                admin.0,
                admin.1,
                admin.2,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }
}

/// Mints a token with `namespaces` for `user_a` (as an admin, who may grant any entry) and
/// returns its id.
async fn mint_token(f: &Fixture, namespaces: &[&str]) -> String {
    f.service
        .create_api_token(request(
            CreateApiTokenRequest {
                name: "ci".to_string(),
                namespaces: strings(namespaces),
                ..Default::default()
            },
            &f.tenant_a,
            &f.user_a.user_id,
            true,
        ))
        .await
        .unwrap()
        .into_inner()
        .token
        .unwrap()
        .token_id
}

#[tokio::test]
async fn narrowing_grants_revokes_only_the_tokens_no_longer_covered() {
    let f = fixture().await;
    // The tenant's first user is an admin, whose tokens are never narrowed; this is about a member.
    f.service
        .user_repo
        .update_user(&UpdateUserRequest {
            user_id: f.user_a.user_id.clone(),
            admin: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    let admin = (f.tenant_a.as_str(), "admin", true);
    let (wide, narrow, none, all) = (
        mint_token(&f, &["a", "b"]).await,
        mint_token(&f, &["a"]).await,
        mint_token(&f, &[]).await,
        mint_token(&f, &["*"]).await,
    );
    let revoked = |id: &str| {
        let tokens = f.service.token_repo.clone();
        let id = id.to_string();
        async move { tokens.is_revoked(&id).await.unwrap() }
    };

    let widened = set_grants(&f, admin, &f.user_a, &["*"]).await.unwrap();
    assert_eq!(widened.revoked_api_tokens, 0);

    let narrowed = set_grants(&f, admin, &f.user_a, &["a"]).await.unwrap();
    assert_eq!(narrowed.revoked_api_tokens, 2);
    assert!(revoked(&wide).await && revoked(&all).await);
    assert!(!revoked(&narrow).await && !revoked(&none).await);

    let cleared = set_grants(&f, admin, &f.user_a, &[]).await.unwrap();
    assert_eq!(
        cleared.revoked_api_tokens, 1,
        "the token naming `a` goes, the empty one stays"
    );
    assert!(revoked(&narrow).await);
    assert!(
        !revoked(&none).await,
        "a token without namespaces holds nothing to lose"
    );

    let again = set_grants(&f, admin, &f.user_a, &[]).await.unwrap();
    assert_eq!(again.revoked_api_tokens, 0, "revocation is idempotent");
}

#[tokio::test]
async fn an_admin_user_keeps_its_tokens_when_its_namespaces_are_cleared() {
    let f = fixture().await;
    let token = mint_token(&f, &["a"]).await;
    f.service
        .user_repo
        .update_user(&UpdateUserRequest {
            user_id: f.user_a.user_id.clone(),
            admin: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    let cleared = set_grants(&f, (f.tenant_a.as_str(), "admin", true), &f.user_a, &[])
        .await
        .unwrap();

    assert_eq!(cleared.revoked_api_tokens, 0);
    assert!(!f.service.token_repo.is_revoked(&token).await.unwrap());
}

#[tokio::test]
async fn a_token_request_outside_the_shared_limits_is_refused_over_grpc() {
    let f = fixture().await;
    let mint = |req: CreateApiTokenRequest| {
        f.service
            .create_api_token(request(req, &f.tenant_a, &f.user_a.user_id, true))
    };
    let ttl = |seconds| Some(prost_types::Duration { seconds, nanos: 0 });
    for bad in [
        CreateApiTokenRequest {
            name: String::new(),
            ..Default::default()
        },
        CreateApiTokenRequest {
            name: "n".repeat(256),
            ..Default::default()
        },
        CreateApiTokenRequest {
            name: "ci".into(),
            ttl: ttl(i64::MAX),
            ..Default::default()
        },
        CreateApiTokenRequest {
            name: "ci".into(),
            ttl: ttl(-5),
            ..Default::default()
        },
        CreateApiTokenRequest {
            name: "ci".into(),
            scopes: strings(&["a b"]),
            ..Default::default()
        },
    ] {
        assert_eq!(
            mint(bad).await.unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }
    let ok = mint(CreateApiTokenRequest {
        name: "ci".into(),
        ttl: ttl(3600),
        ..Default::default()
    })
    .await
    .unwrap()
    .into_inner()
    .token
    .unwrap();
    assert_eq!(ok.scopes, strings(&["read", "write"]));
}

#[tokio::test]
async fn api_token_namespaces_are_stored_for_an_admin_and_refused_over_grant() {
    let f = fixture().await;
    let mint = |namespaces: &[&str], admin: bool| {
        f.service.create_api_token(request(
            CreateApiTokenRequest {
                name: "ci".to_string(),
                namespaces: strings(namespaces),
                ..Default::default()
            },
            &f.tenant_a,
            &f.user_a.user_id,
            admin,
        ))
    };

    let minted = mint(&["b", "a", "a"], true).await.unwrap().into_inner();
    assert_eq!(minted.token.unwrap().namespaces, strings(&["a", "b"]));

    let none = mint(&[], false).await.unwrap().into_inner();
    assert!(
        none.token.unwrap().namespaces.is_empty(),
        "fail closed by default"
    );

    let over = mint(&["a"], false).await.unwrap_err();
    assert_eq!(over.code(), tonic::Code::PermissionDenied);
    let wildcard = mint(&["*"], false).await.unwrap_err();
    assert_eq!(wildcard.code(), tonic::Code::PermissionDenied);

    let invalid = mint(&["a/b"], true).await.unwrap_err();
    assert_eq!(invalid.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn the_first_user_of_each_tenant_is_its_admin_and_later_users_are_not() {
    let f = fixture().await;
    assert!(
        f.user_a.admin && f.user_b.admin,
        "each tenant's first user is its admin"
    );
    let (second, created) = f
        .service
        .user_repo
        .get_or_create_by_email(&GetOrCreateByEmailRequest {
            email: "second@example.com".to_string(),
            tenant_id: f.tenant_a.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(created && !second.admin);
    let stored = f
        .service
        .user_repo
        .find_by_id(&second.user_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.admin);
}

/// Roles a token carries are capped by what the minter holds: a regular user mints regular
/// tokens (or ones with roles it holds) and never an admin token; an admin may mint either.
#[tokio::test]
async fn token_roles_are_capped_by_the_minters_roles_and_admin_status() {
    let f = fixture().await;
    let mint = |roles: &[&str], admin: bool, caller_roles: &str| {
        let mut req = request(
            CreateApiTokenRequest {
                name: "ci".to_string(),
                roles: strings(roles),
                ..Default::default()
            },
            &f.tenant_a,
            &f.user_a.user_id,
            admin,
        );
        req.metadata_mut().insert(
            "x-user-roles",
            MetadataValue::try_from(caller_roles).unwrap(),
        );
        f.service.create_api_token(req)
    };

    let regular = mint(&[], false, "developer")
        .await
        .unwrap()
        .into_inner()
        .token
        .unwrap();
    assert!(regular.roles.is_empty() && !regular.is_admin);
    let held = mint(&["developer"], false, "developer")
        .await
        .unwrap()
        .into_inner()
        .token
        .unwrap();
    assert_eq!(held.roles, strings(&["developer"]));
    assert!(!held.is_admin);

    assert_eq!(
        mint(&["admin"], false, "developer,admin")
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        mint(&["billing"], false, "developer")
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        mint(&["a b"], true, "").await.unwrap_err().code(),
        tonic::Code::InvalidArgument
    );

    let admin = mint(&["admin", "ops"], true, "admin")
        .await
        .unwrap()
        .into_inner()
        .token
        .unwrap();
    assert_eq!(admin.roles, strings(&["admin", "ops"]));
    assert!(admin.is_admin);
    let stored = f
        .service
        .token_repo
        .list_for_user(&f.user_a.user_id, 0, 10)
        .await
        .unwrap()
        .0;
    assert!(stored
        .iter()
        .any(|t| t.is_admin && t.roles == strings(&["admin", "ops"])));
}

/// The minter cap comes from the grant the auth layer stamped on the request.
#[tokio::test]
async fn a_member_may_mint_only_what_its_stamped_grant_holds() {
    let f = fixture().await;
    let mint = |namespaces: &[&str], grant: &'static str| {
        let mut req = request(
            CreateApiTokenRequest {
                name: "ci".to_string(),
                namespaces: strings(namespaces),
                ..Default::default()
            },
            &f.tenant_a,
            &f.user_a.user_id,
            false,
        );
        req.metadata_mut()
            .insert("x-allowed-namespaces", MetadataValue::from_static(grant));
        f.service.create_api_token(req)
    };

    let held = mint(&["a"], "a,b").await.unwrap().into_inner();
    assert_eq!(held.token.unwrap().namespaces, strings(&["a"]));
    assert_eq!(
        mint(&["c"], "a,b").await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        mint(&["*"], "a,b").await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    let wildcard = mint(&["*"], "*").await.unwrap().into_inner();
    assert_eq!(wildcard.token.unwrap().namespaces, strings(&["*"]));
}

#[tokio::test]
async fn the_admin_header_without_a_tenant_is_rejected() {
    let f = fixture().await;
    let mut spoofed = Request::new(ListUsersRequest::default());
    spoofed
        .metadata_mut()
        .insert("x-admin", MetadataValue::from_static("true"));
    let err = f.service.list_users(spoofed).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
}

#[test]
fn a_page_defaults_to_the_common_size_and_is_capped_at_the_common_maximum() {
    use plexspaces_common::{DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};
    use plexspaces_proto::common::v1::PageRequest;
    let bounds = |offset, limit| {
        super::service::page_bounds(Some(PageRequest {
            offset,
            limit,
            ..Default::default()
        }))
        .map_err(|status| status.code())
    };
    assert_eq!(
        super::service::page_bounds(None).map_err(|status| status.code()),
        Ok((0, DEFAULT_PAGE_SIZE as i32))
    );
    assert_eq!(bounds(0, 0), Ok((0, DEFAULT_PAGE_SIZE as i32)));
    assert_eq!(bounds(3, 7), Ok((3, 7)));
    assert_eq!(
        bounds(0, MAX_PAGE_SIZE as i32 + 1),
        Ok((0, MAX_PAGE_SIZE as i32))
    );
}

#[test]
fn a_negative_page_offset_or_limit_is_invalid_argument() {
    use plexspaces_proto::common::v1::PageRequest;
    for (offset, limit) in [(-5, 0), (0, -1)] {
        let page = PageRequest {
            offset,
            limit,
            ..Default::default()
        };
        let status = super::service::page_bounds(Some(page)).unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }
}

/// A token row for `user` in `tenant`; returns its id.
async fn token_for(f: &Fixture, user: &User, tenant: &str) -> String {
    let record = plexspaces_proto::security::v1::ApiToken {
        token_id: ulid::Ulid::new().to_string(),
        user_id: user.user_id.clone(),
        tenant_id: tenant.to_string(),
        name: "t".into(),
        ..Default::default()
    };
    SqlApiTokenRepository::new(f.pool.clone())
        .create(&record)
        .await
        .unwrap()
        .token_id
}

async fn listed(
    f: &Fixture,
    tenant: &str,
    caller: &str,
    admin: bool,
    user_id: &str,
) -> Result<Vec<String>, tonic::Status> {
    f.service
        .list_api_tokens(request(
            ListApiTokensRequest {
                user_id: user_id.to_string(),
                ..Default::default()
            },
            tenant,
            caller,
            admin,
        ))
        .await
        .map(|response| {
            response
                .into_inner()
                .tokens
                .into_iter()
                .map(|t| t.token_id)
                .collect()
        })
}

#[tokio::test]
async fn an_admin_lists_the_tokens_of_a_user_of_its_own_tenant_only() {
    let f = fixture().await;
    let mine = token_for(&f, &f.user_a, &f.tenant_a).await;
    let theirs = token_for(&f, &f.user_b, &f.tenant_b).await;
    let admin = "admin-a";

    assert_eq!(
        listed(&f, &f.tenant_a, admin, true, &f.user_a.user_id).await.unwrap(),
        vec![mine]
    );
    // Another tenant's user is reported as absent, so ids cannot be probed.
    let err = listed(&f, &f.tenant_a, admin, true, &f.user_b.user_id)
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::NotFound);
    assert!(listed(&f, &f.tenant_b, &f.user_b.user_id, false, "")
        .await
        .unwrap()
        .contains(&theirs));
}

#[tokio::test]
async fn a_non_admin_lists_only_its_own_tokens() {
    let f = fixture().await;
    let own = token_for(&f, &f.user_a, &f.tenant_a).await;
    let caller = f.user_a.user_id.clone();
    assert_eq!(listed(&f, &f.tenant_a, &caller, false, "").await.unwrap(), vec![own.clone()]);
    // Naming itself is the same as naming nobody.
    assert_eq!(listed(&f, &f.tenant_a, &caller, false, &caller).await.unwrap(), vec![own]);
    let err = listed(&f, &f.tenant_a, &caller, false, &f.user_b.user_id)
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
}
