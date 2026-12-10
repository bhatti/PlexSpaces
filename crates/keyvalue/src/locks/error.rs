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

//! Error types for distributed lock operations.

use plexspaces_common::{RequestContext, RequestContextExt};
use thiserror::Error;

/// Result type for lock operations.
pub type LockResult<T> = Result<T, LockError>;

/// Errors that can occur during lock operations.
#[derive(Error, Debug)]
pub enum LockError {
    /// Lock not found
    #[error("Lock not found: {0}")]
    LockNotFound(String),

    /// Lock already held by another holder
    #[error("Lock already held by: {0}")]
    LockAlreadyHeld(String),

    /// Lock expired
    #[error("Lock expired: {0}")]
    LockExpired(String),

    /// Version mismatch (optimistic locking failure)
    #[error("Version mismatch: expected {expected}, got {actual}")]
    VersionMismatch {
        /// Version currently stored
        expected: String,
        /// Version the caller supplied
        actual: String,
    },

    /// Invalid holder ID
    #[error("Invalid holder ID: {0}")]
    InvalidHolderId(String),

    /// Backend error (database, network, etc.)
    #[error("Backend error: {0}")]
    BackendError(String),

    /// Configuration error
    #[error("Configuration error: {0}")]
    ConfigError(String),

    /// The context carries no tenant, so the lock has no owner scope.
    #[error("Tenant required: lock access requires a non-empty tenant_id")]
    TenantRequired,
}

/// Every lock belongs to a tenant, so an operation without one is refused before it reaches the
/// backend, where an empty tenant would share one lock space with every caller that forgot to
/// set it. The system scope (an admin context with no tenant, used by node processes such as the
/// background scheduler) is the one deliberate exception and keeps its own lock space.
///
/// # Errors
/// [`LockError::TenantRequired`] when the context carries no tenant and is not the system scope.
pub(crate) fn require_tenant(ctx: &RequestContext) -> LockResult<()> {
    if ctx.tenant_id().is_empty() && !ctx.is_system_admin() {
        return Err(LockError::TenantRequired);
    }
    Ok(())
}
