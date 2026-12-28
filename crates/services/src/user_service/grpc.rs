// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The gRPC `UserService` surface: OIDC login, user and tenant listing, and API token
//! management. Every handler first resolves the caller's verified context and confines the
//! operation to the caller's tenant (see [`resolve_tenant_filter`]).

use plexspaces_common::request_context_ext::RequestContextExt;
use plexspaces_common::validate_namespace_entries;
use plexspaces_grpc_middleware::{cap_requested_namespaces, JwtClaims};
use plexspaces_proto::security::v1::{
    user_service_server::UserService, ApiToken, CreateApiTokenRequest, CreateApiTokenResponse,
    DeleteApiTokenRequest, DeleteApiTokenResponse, GetOrCreateByEmailRequest,
    GetOrCreateByEmailResponse, ListApiTokensRequest, ListApiTokensResponse, ListTenantsRequest,
    ListTenantsResponse, ListUsersRequest, ListUsersResponse, SetUserGrantsRequest,
    SetUserGrantsResponse, UpdateUserRequest, UpdateUserResponse, User,
};
use tonic::{Request, Response, Status};

use super::api_token_repository::ApiTokenRepositoryError;
use super::repository::UserRepositoryError;
use super::service::{build_page_response, page_bounds, UserServiceImpl};
use super::tenant_scope::resolve_tenant_filter;
use super::token_request::{
    grant_token_roles, roles_make_admin, validate_roles, validate_token_request,
};

fn token_error_status(error: ApiTokenRepositoryError) -> Status {
    match error {
        ApiTokenRepositoryError::NotFound(msg) => Status::not_found(msg),
        ApiTokenRepositoryError::PermissionDenied(msg) => Status::permission_denied(msg),
        ApiTokenRepositoryError::Database(msg) => internal_status(msg),
    }
}

pub(super) fn user_error_status(error: UserRepositoryError) -> Status {
    match error {
        UserRepositoryError::InvalidNamespaces(_) => Status::invalid_argument(error.to_string()),
        other => internal_status(other),
    }
}

/// `INTERNAL` with a fixed text; the error (which can carry SQL, paths or constraint names)
/// goes to the log only.
fn internal_status(error: impl std::fmt::Display) -> Status {
    crate::internal_failure::internal_failure("user service request", &error)
}

const MAX_DISPLAY_NAME_BYTES: usize = 256;
const MAX_AVATAR_URL_BYTES: usize = 2048;
/// The proto caps `request_id` at 40; the response echoes it.
const MAX_REQUEST_ID_BYTES: usize = 40;
/// User ids are ULIDs (26 bytes); the bound only keeps a hostile id out of the lookup.
const MAX_USER_ID_BYTES: usize = 128;

/// Namespaces for a new token minted over gRPC, or the status refusing the request.
///
/// Invalid entries are `INVALID_ARGUMENT`; entries the caller does not hold are
/// `PERMISSION_DENIED`. The minter's claims are rebuilt from the request context, which carries
/// the namespace grant the auth layer stamped from the verified token (`allowed_namespaces`), so
/// a token is capped at what its minter holds; an admin may grant any valid entry of its tenant.
fn token_namespaces(
    ctx: &plexspaces_common::RequestContext,
    req: &CreateApiTokenRequest,
) -> Result<Vec<String>, Status> {
    validate_namespace_entries(&req.namespaces)
        .map_err(|e| Status::invalid_argument(e.to_string()))?;
    let minter = JwtClaims {
        tenant_id: ctx.tenant_id().to_string(),
        is_admin: ctx.is_admin(),
        namespaces: ctx.allowed_namespaces.clone(),
        ..Default::default()
    };
    cap_requested_namespaces(&minter, ctx.tenant_id(), None, &req.namespaces)
        .map_err(|e| Status::permission_denied(e.to_string()))
}


/// Most roles, and most groups, one user may hold.
const MAX_LABELS: usize = 64;
/// Longest role or group name in bytes.
const MAX_LABEL_BYTES: usize = 128;
/// Tokens read per page when looking for the ones a user's namespaces no longer cover.
const TOKEN_PAGE_SIZE: i32 = 200;

/// Checks a role or group list: bounded, no empty entry, and no `,` or control character, which
/// would corrupt the comma-joined `x-user-roles` / `x-user-groups` headers.
fn validate_labels(kind: &str, labels: &[String]) -> Result<(), Status> {
    if labels.len() > MAX_LABELS {
        return Err(Status::invalid_argument(format!(
            "more than {MAX_LABELS} {kind}"
        )));
    }
    for label in labels {
        if label.is_empty()
            || label.len() > MAX_LABEL_BYTES
            || label.chars().any(|c| c == ',' || c.is_control())
        {
            return Err(Status::invalid_argument(format!(
                "invalid entry in {kind}: {label:?}"
            )));
        }
    }
    Ok(())
}

impl UserServiceImpl {
    /// Revokes every active API token of `user` whose namespaces the user's stored grant no
    /// longer covers, and returns how many. A user who is an admin, or holds `"*"`, covers all.
    ///
    /// Design decision: revoke through the token repository (and so its revocation cache) at
    /// grant-change time, and do it on every call instead of only when the set shrank: a
    /// retry after a failed revocation then finishes the job. Rejected alternative: checking
    /// the user's current grant on every request, which costs a lookup per call.
    async fn revoke_uncovered_tokens(
        &self,
        ctx: &plexspaces_common::RequestContext,
        user: &User,
    ) -> Result<i32, Status> {
        let holder = JwtClaims {
            tenant_id: user.tenant_id.clone(),
            is_admin: user.admin,
            namespaces: user.allowed_namespaces.clone(),
            ..Default::default()
        };
        let mut uncovered = Vec::new();
        let mut offset = 0;
        loop {
            let (page, total) = self
                .token_repo
                .list_for_user(&user.user_id, offset, TOKEN_PAGE_SIZE)
                .await
                .map_err(token_error_status)?;
            uncovered.extend(
                page.iter()
                    .filter(|t| {
                        cap_requested_namespaces(&holder, &t.tenant_id, None, &t.namespaces)
                            .is_err()
                    })
                    .map(|t| t.token_id.clone()),
            );
            offset += page.len() as i32;
            if page.is_empty() || offset >= total {
                break;
            }
        }
        for token_id in &uncovered {
            self.token_repo
                .revoke(ctx, token_id)
                .await
                .map_err(token_error_status)?;
        }
        Ok(uncovered.len() as i32)
    }
}

/// The calling user of a token operation, or `UNAUTHENTICATED` when the token carries none.
fn caller_user_id(ctx: &plexspaces_common::RequestContext) -> Result<String, Status> {
    Ok(ctx
        .user_id()
        .ok_or_else(|| Status::unauthenticated("user_id missing from token"))?
        .to_string())
}

#[tonic::async_trait]
impl UserService for UserServiceImpl {
    // ── OIDC login flow ──────────────────────────────────────────────────────

    async fn get_or_create_by_email(
        &self,
        request: Request<GetOrCreateByEmailRequest>,
    ) -> Result<Response<GetOrCreateByEmailResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;

        let req = request.into_inner();

        if req.email.is_empty() {
            return Err(Status::invalid_argument("email is required"));
        }
        if req.tenant_id.is_empty() {
            return Err(Status::invalid_argument("tenant_id is required"));
        }
        // A caller provisions users only inside its own tenant.
        resolve_tenant_filter(&ctx, &req.tenant_id)?;

        let (user, created) = self
            .user_repo
            .get_or_create_by_email(&req)
            .await
            .map_err(user_error_status)?;

        if created {
            metrics::counter!("plexspaces_auth_logins_total", "status" => "created").increment(1);
            tracing::info!(email = %req.email, tenant_id = %req.tenant_id, "auth.user.created");
        } else {
            metrics::counter!("plexspaces_auth_logins_total", "status" => "existing").increment(1);
            tracing::info!(email = %req.email, "auth.login.success");
        }

        Ok(Response::new(GetOrCreateByEmailResponse {
            request_id: req.request_id.clone(),
            user: Some(user),
            created,
        }))
    }

    // ── User management ──────────────────────────────────────────────────────

    // Decision: the request carries no privilege fields (admin, roles, groups, allowed
    // namespaces) on purpose; only `set_user_grants` changes them, so an ordinary profile update
    // can never widen a user's reach. Rejected alternative: privilege fields on this request
    // guarded by a per-field check (one forgotten check is a privilege escalation).
    async fn update_user(
        &self,
        request: Request<UpdateUserRequest>,
    ) -> Result<Response<UpdateUserResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;

        // Only admins may update other users; non-admins may only update themselves.
        let req = request.into_inner();

        if req.user_id.is_empty() {
            return Err(Status::invalid_argument("user_id is required"));
        }
        if req.user_id.len() > MAX_USER_ID_BYTES {
            return Err(Status::invalid_argument(format!(
                "user_id is longer than {MAX_USER_ID_BYTES} bytes"
            )));
        }
        if req.request_id.len() > MAX_REQUEST_ID_BYTES {
            return Err(Status::invalid_argument(format!(
                "request_id is longer than {MAX_REQUEST_ID_BYTES} bytes"
            )));
        }
        if req.display_name.len() > MAX_DISPLAY_NAME_BYTES {
            return Err(Status::invalid_argument(format!(
                "display_name is longer than {MAX_DISPLAY_NAME_BYTES} bytes"
            )));
        }
        if req.avatar_url.len() > MAX_AVATAR_URL_BYTES {
            return Err(Status::invalid_argument(format!(
                "avatar_url is longer than {MAX_AVATAR_URL_BYTES} bytes"
            )));
        }

        // The target must live in the caller's tenant (the system scope may update any user); a
        // user of another tenant is reported as absent so ids of other tenants are not probed.
        let target = self
            .user_repo
            .find_by_id(&req.user_id)
            .await
            .map_err(internal_status)?
            .filter(|user| ctx.is_system_admin() || user.tenant_id == ctx.tenant_id())
            .ok_or_else(|| Status::not_found("user not found"))?;

        // Stays in the handler, not the proto: who may update depends on the target row (owner or
        // admin), which an annotation on the rpc cannot express.
        let caller_is_owner = ctx.user_id().map_or(false, |uid| uid == target.user_id);
        if !ctx.is_admin() && !caller_is_owner {
            return Err(Status::permission_denied(
                "Only an admin or the account owner may update this user",
            ));
        }

        // Non-admins cannot promote themselves to admin.
        if !ctx.is_admin() {
            if let Some(true) = req.admin {
                return Err(Status::permission_denied(
                    "Only an admin may change admin status",
                ));
            }
        }

        let user = self
            .user_repo
            .update_user(&req)
            .await
            .map_err(user_error_status)?;

        Ok(Response::new(UpdateUserResponse {
            request_id: req.request_id.clone(),
            user: Some(user),
        }))
    }

    /// Replaces a user's roles, groups and allowed namespaces.
    ///
    /// Design decision: a dedicated admin RPC instead of fields of `update_user`, which a
    /// member may call on its own account; otherwise an account owner could grant itself
    /// namespaces and groups. Caps: the caller must be an admin of the user's tenant (the
    /// system scope may name any), and every namespace must be covered by the caller, so a
    /// grant never exceeds the granting side. Roles and groups carry no privilege of their
    /// own in the code (the OIDC `admin_groups` and `group_namespaces` mappings key on stored
    /// groups, but only an admin of the tenant, who already holds all of it, can set them);
    /// they are validated for shape only.
    async fn set_user_grants(
        &self,
        request: Request<SetUserGrantsRequest>,
    ) -> Result<Response<SetUserGrantsResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();

        if req.user_id.is_empty() {
            return Err(Status::invalid_argument("user_id is required"));
        }
        // Tenant-admin only: declared on the rpc in user.proto and enforced by the auth layer.
        // A user of another tenant is reported as absent so ids of other tenants are not probed.
        let target = self
            .user_repo
            .find_by_id(&req.user_id)
            .await
            .map_err(internal_status)?
            .filter(|user| ctx.is_system_admin() || user.tenant_id == ctx.tenant_id())
            .ok_or_else(|| Status::not_found("user not found"))?;

        validate_labels("roles", &req.roles)?;
        validate_labels("groups", &req.groups)?;
        validate_namespace_entries(&req.allowed_namespaces)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let granter = JwtClaims {
            tenant_id: ctx.tenant_id().to_string(),
            is_admin: ctx.is_admin(),
            ..Default::default()
        };
        cap_requested_namespaces(&granter, &target.tenant_id, None, &req.allowed_namespaces)
            .map_err(|e| Status::permission_denied(e.to_string()))?;

        let user = self
            .user_repo
            .set_user_grants(&req)
            .await
            .map_err(user_error_status)?;
        let revoked_api_tokens = self.revoke_uncovered_tokens(&ctx, &user).await?;

        // Decision: the `plexspaces_user_` prefix belongs to the series tenants record through
        // `RecordMetric`, which the namespace-restricted metric views show to every caller of
        // the tenant; a framework series must never carry it, so this one is `plexspaces_auth_`.
        // Rejected alternative: keeping the user-management name (it would be shown as a
        // tenant series).
        metrics::counter!("plexspaces_auth_grants_changed_total").increment(1);
        tracing::info!(
            user_id = %user.user_id,
            tenant_id = %user.tenant_id,
            revoked_api_tokens,
            "auth.user.grants_changed"
        );
        Ok(Response::new(SetUserGrantsResponse {
            request_id: req.request_id.clone(),
            user: Some(user),
            revoked_api_tokens,
        }))
    }

    async fn list_users(
        &self,
        request: Request<ListUsersRequest>,
    ) -> Result<Response<ListUsersResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;

        let req = request.into_inner();
        let (offset, limit) = page_bounds(req.page)?;

        // Only the system scope may query another tenant or span all of them.
        let tenant_filter = resolve_tenant_filter(&ctx, &req.tenant_id_filter)?;

        let (users, total) = self
            .user_repo
            .list_users(
                tenant_filter.as_deref(),
                Some(req.email_filter.as_str()).filter(|email| !email.is_empty()),
                offset,
                limit,
            )
            .await
            .map_err(internal_status)?;

        Ok(Response::new(ListUsersResponse {
            request_id: req.request_id.clone(),
            users,
            page: Some(build_page_response(total, offset, limit)),
        }))
    }

    // ── Tenant management ────────────────────────────────────────────────────

    async fn list_tenants(
        &self,
        request: Request<ListTenantsRequest>,
    ) -> Result<Response<ListTenantsResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;

        let req = request.into_inner();
        let (offset, limit) = page_bounds(req.page)?;

        if ctx.is_system_admin() {
            let (tenants, total) = self
                .tenant_repo
                .list_tenants(offset, limit)
                .await
                .map_err(internal_status)?;

            Ok(Response::new(ListTenantsResponse {
                request_id: req.request_id.clone(),
                tenants,
                page: Some(build_page_response(total, offset, limit)),
            }))
        } else {
            // Everyone else, tenant admins included, sees only their own tenant.
            let tenant = self
                .tenant_repo
                .get_tenant(ctx.tenant_id())
                .await
                .map_err(internal_status)?;

            let tenants: Vec<_> = tenant.into_iter().collect();
            let total = tenants.len() as i32;
            Ok(Response::new(ListTenantsResponse {
                request_id: req.request_id.clone(),
                tenants,
                page: Some(build_page_response(total, 0, limit)),
            }))
        }
    }

    async fn create_api_token(
        &self,
        request: Request<CreateApiTokenRequest>,
    ) -> Result<Response<CreateApiTokenResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;
        let user_id = caller_user_id(&ctx)?;
        let req = request.into_inner();

        // The ttl is whole seconds; the nanos of the proto duration are not part of a token's
        // lifetime, and a negative or out-of-range value is refused, never wrapped.
        let checked =
            validate_token_request(&req.name, &req.scopes, req.ttl.as_ref().map(|d| d.seconds))
                .map_err(|e| Status::invalid_argument(e.to_string()))?;
        validate_roles(&req.roles).map_err(|e| Status::invalid_argument(e.to_string()))?;
        let namespaces = token_namespaces(&ctx, &req)?;
        let roles = grant_token_roles(
            &req.roles,
            &ctx.roles,
            ctx.is_admin(),
        )
        .map_err(|e| Status::permission_denied(e.to_string()))?;
        let expires_at = chrono::Utc::now().timestamp().checked_add(checked.ttl_secs);

        let token_id = ulid::Ulid::new().to_string();

        let record = ApiToken {
            token_id: token_id.clone(),
            user_id: user_id.clone(),
            tenant_id: ctx.tenant_id().to_string(),
            name: req.name.clone(),
            scopes: checked.scopes,
            namespaces,
            expires_at: expires_at.map(|seconds| prost_types::Timestamp { seconds, nanos: 0 }),
            is_admin: roles_make_admin(&roles),
            roles,
            ..Default::default()
        };
        let token = self
            .token_repo
            .create(&record)
            .await
            .map_err(internal_status)?;

        metrics::counter!("plexspaces_api_tokens_created_total").increment(1);
        tracing::info!(user_id = %user_id, token_id = %token.token_id, name = %req.name, "auth.api_token.created");

        // Only the node holds the signing key: the signed JWT comes from the HTTP route, and
        // the row returned here carries the `token_id` that becomes its `jti`.
        Ok(Response::new(CreateApiTokenResponse {
            request_id: req.request_id.clone(),
            token: Some(token),
        }))
    }

    async fn delete_api_token(
        &self,
        request: Request<DeleteApiTokenRequest>,
    ) -> Result<Response<DeleteApiTokenResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;
        let user_id = caller_user_id(&ctx)?;

        let req = request.into_inner();

        if req.token_id.is_empty() {
            return Err(Status::invalid_argument("token_id is required"));
        }

        self.token_repo
            .revoke(&ctx, &req.token_id)
            .await
            .map_err(token_error_status)?;

        metrics::counter!("plexspaces_api_tokens_revoked_total").increment(1);
        tracing::info!(user_id = %user_id, token_id = %req.token_id, "auth.api_token.revoked");

        Ok(Response::new(DeleteApiTokenResponse {
            request_id: req.request_id.clone(),
        }))
    }

    async fn list_api_tokens(
        &self,
        request: Request<ListApiTokensRequest>,
    ) -> Result<Response<ListApiTokensResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;
        let user_id = caller_user_id(&ctx)?;

        let req = request.into_inner();
        let (offset, limit) = page_bounds(req.page)?;

        let owner = super::token_request::token_list_owner(
            self.user_repo.as_ref(),
            &ctx,
            &user_id,
            &req.user_id,
        )
        .await
        .map_err(|e| match e {
            super::token_request::TokenOwnerError::AdminOnly => Status::permission_denied(e.to_string()),
            super::token_request::TokenOwnerError::NotFound => Status::not_found(e.to_string()),
            super::token_request::TokenOwnerError::Storage(_) => internal_status(e),
        })?;

        let (tokens, total) = self
            .token_repo
            .list_for_user(&owner, offset, limit)
            .await
            .map_err(internal_status)?;

        Ok(Response::new(ListApiTokensResponse {
            request_id: req.request_id.clone(),
            tokens,
            page: Some(build_page_response(total, offset, limit)),
        }))
    }
}
