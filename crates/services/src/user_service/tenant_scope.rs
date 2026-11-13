// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Tenant confinement of user, tenant and token operations, kept apart from the RPC handlers so
//! the one rule that decides cross-tenant access can be reviewed (and reused) on its own.

use plexspaces_common::request_context_ext::RequestContextExt;
use tonic::Status;

/// A request named a tenant other than the caller's, without holding the system scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantScopeViolation;

impl std::fmt::Display for TenantScopeViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tenant_id does not match the caller's tenant")
    }
}

impl std::error::Error for TenantScopeViolation {}

impl From<TenantScopeViolation> for Status {
    fn from(e: TenantScopeViolation) -> Self {
        Status::permission_denied(e.to_string())
    }
}

/// Tenant a user, tenant or token operation is restricted to, given the tenant the request names
/// (`requested`, empty for none).
///
/// An admin is an admin of its own tenant only: the admin flag never widens the scope. Only the
/// system scope ([`RequestContextExt::is_system_admin`], which only node-internal code or a node
/// without authentication can hold) may name any tenant (`Some`) or, naming none, span all of
/// them (`None`). Every other caller is confined to its own tenant, and naming another is a
/// [`TenantScopeViolation`].
pub fn resolve_tenant_filter(
    ctx: &plexspaces_common::RequestContext,
    requested: &str,
) -> Result<Option<String>, TenantScopeViolation> {
    if ctx.is_system_admin() {
        return Ok((!requested.is_empty()).then(|| requested.to_string()));
    }
    if requested.is_empty() || requested == ctx.tenant_id() {
        return Ok(Some(ctx.tenant_id().to_string()));
    }
    Err(TenantScopeViolation)
}
