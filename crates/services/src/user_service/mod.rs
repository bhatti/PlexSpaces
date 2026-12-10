// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! OAuth User Service implementation.
//!
//! ## Purpose
//! Implements all UserService RPCs: OIDC login flow, user/tenant listing,
//! and long-lived API token management.
//!
//! ## Architecture
//! UserServiceImpl (gRPC handler)
//!   → UserRepository      (users table)
//!   → TenantRepository    (tenants table)
//!   → ApiTokenRepository  (api_tokens table)
//!
//! ## Layout
//! - `service`: [`UserServiceImpl`] and the request helpers its handlers share.
//! - `grpc`: the `UserService` RPC handlers.
//! - `tenant_scope`: the tenant confinement rule ([`resolve_tenant_filter`]).
//! - `repository`, `tenant_repository`, `api_token_repository`: persistence.
//! - `oidc`: the OIDC login flow.

pub mod api_token_repository;
mod grpc;
pub mod oidc;
mod repository;
pub mod revocation_cache;
mod service;
mod tenant_repository;
mod tenant_scope;
pub mod token_request;

#[cfg(test)]
mod tests;

pub use api_token_repository::{
    ApiTokenRepository, ApiTokenRepositoryError, SqlApiTokenRepository,
};
pub use repository::{SqlUserRepository, UserRepository};
pub use revocation_cache::{
    RevocationCachingTokenRepository, DEFAULT_REVOCATION_CACHE_CAPACITY,
    DEFAULT_REVOCATION_CACHE_TTL,
};
pub use service::UserServiceImpl;
pub use tenant_repository::{
    refuse_reserved_tenant_rows, SqlTenantRepository, TenantRepository, TenantRepositoryError,
};
pub use tenant_scope::{resolve_tenant_filter, TenantScopeViolation};
