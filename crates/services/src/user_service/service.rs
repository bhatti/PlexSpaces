// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! [`UserServiceImpl`] and the request helpers shared by its RPC handlers.

use std::sync::Arc;

use plexspaces_actor::ServiceLocator;
use plexspaces_common::{DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};
use plexspaces_proto::common::v1::{PageRequest, PageResponse};
use tonic::{metadata::MetadataMap, Status};

use super::api_token_repository::ApiTokenRepository;
use super::repository::UserRepository;
use super::tenant_repository::TenantRepository;
use crate::request_context_from_grpc_request;

/// User service gRPC implementation.
pub struct UserServiceImpl {
    pub(super) user_repo: Arc<dyn UserRepository>,
    pub(super) tenant_repo: Arc<dyn TenantRepository>,
    pub(super) token_repo: Arc<dyn ApiTokenRepository>,
    service_locator: Arc<dyn ServiceLocator>,
}

impl UserServiceImpl {
    pub fn new(
        user_repo: Arc<dyn UserRepository>,
        tenant_repo: Arc<dyn TenantRepository>,
        token_repo: Arc<dyn ApiTokenRepository>,
        service_locator: Arc<dyn ServiceLocator>,
    ) -> Self {
        Self {
            user_repo,
            tenant_repo,
            token_repo,
            service_locator,
        }
    }

    /// Expose the tenant repository so the OIDC handler can call get_or_create_by_slug.
    pub fn tenant_repo(&self) -> Arc<dyn TenantRepository> {
        self.tenant_repo.clone()
    }

    /// Expose the API token repository so the HTTP gateway can validate psx_ tokens.
    pub fn token_repo(&self) -> Arc<dyn ApiTokenRepository> {
        self.token_repo.clone()
    }

    /// The verified context of a request, or `UNAUTHENTICATED`.
    pub(super) async fn caller_context(
        &self,
        metadata: &MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<plexspaces_common::RequestContext, Status> {
        request_context_from_grpc_request(
            metadata,
            extensions,
            &std::collections::HashMap::new(),
            &self.service_locator,
        )
        .await
        .map_err(|e| {
            plexspaces_actor::request_context_status(&e, plexspaces_actor::FallbackStatus::Unauthenticated, "")
        })
    }
}

/// `(offset, limit)` of a page request: a negative offset is 0 and the limit defaults to
/// [`DEFAULT_PAGE_SIZE`] and is capped at [`MAX_PAGE_SIZE`].
pub(super) fn page_bounds(page: Option<PageRequest>) -> (i32, i32) {
    let page = page.unwrap_or_default();
    let offset = page.offset.max(0);
    let limit = if page.limit <= 0 {
        DEFAULT_PAGE_SIZE as i32
    } else {
        page.limit.min(MAX_PAGE_SIZE as i32)
    };
    (offset, limit)
}

pub(super) fn build_page_response(total: i32, offset: i32, limit: i32) -> PageResponse {
    PageResponse {
        request_id: ulid::Ulid::new().to_string(),
        total_size: total,
        total_size_known: true,
        offset,
        limit,
        has_next: offset + limit < total,
    }
}
