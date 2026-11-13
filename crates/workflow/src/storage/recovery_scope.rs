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

//! Proof that a caller may scan executions across tenants.

use crate::types::WorkflowError;
use plexspaces_actor::{RequestContext, RequestContextExt};

/// Proof that the caller runs in the node's system scope and may scan the executions of every
/// tenant, which recovery after a node death has to do.
///
/// # Purpose
/// The one storage call that is not tenant-scoped, `list_stale_executions`, takes this value
/// instead of inspecting a `RequestContext` itself, so a cross-tenant scan is visible at the
/// call site and cannot happen by passing an ordinary request context.
///
/// # Architecture Context
/// A documented call-site proof, derived from [`RequestContext::system_admin`]: the value has
/// no public fields and one named constructor. It is not positive proof inserted by the
/// authentication layer, as `AuthenticatedNodeCall` is.
///
/// # Limitation
/// `RequestContext::system_admin()` is a public constructor, so any code in the process can
/// build a system context and then this proof. Rust cannot restrict that within one workspace
/// without making the node's recovery code the only crate that can name the constructor.
/// The type makes the privilege explicit and auditable; it does not stop hostile in-process
/// code.
///
/// The workflow and recovery code never builds the system context from request data. The
/// dashboard's scope helper can produce one (a node without authentication and a request
/// without a tenant), and such a context would yield this proof like any other system
/// context. It is only used for the dashboard's own reads, which the storage refuses without
/// a tenant, and is not passed to [`RecoveryScope::from_system_context`] today; a caller that
/// turns request-derived contexts into a `RecoveryScope` breaks this contract.
///
/// A stronger design would require an `AuthenticatedNodeCall` of kind `NodeCallKind::Internal`
/// as the proof, so that only a call the node authenticated as its own can scan across
/// tenants.
#[derive(Debug, Clone, Copy)]
pub struct RecoveryScope(());

impl RecoveryScope {
    /// The proof for a system-scope context.
    ///
    /// # Errors
    /// `WorkflowError::PermissionDenied` unless `ctx` is the system scope.
    pub fn from_system_context(ctx: &RequestContext) -> Result<Self, WorkflowError> {
        if ctx.is_system_admin() {
            Ok(Self(()))
        } else {
            Err(WorkflowError::PermissionDenied)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_context_yields_the_proof() {
        assert!(RecoveryScope::from_system_context(&RequestContext::system_admin()).is_ok());
    }

    #[test]
    fn a_system_context_with_a_namespace_yields_the_proof_too() {
        // The context the dashboard builds for an unauthenticated request without a tenant:
        // the proof depends on the system scope only, which is why such a context must never
        // be turned into a RecoveryScope
        let dashboard_style = RequestContext::system_admin().with_namespace("ns".to_string());
        assert!(RecoveryScope::from_system_context(&dashboard_style).is_ok());
    }

    #[test]
    fn tenant_contexts_do_not_yield_the_proof() {
        let tenant = RequestContext::new_without_auth("t".into(), "ns".into());
        assert!(matches!(
            RecoveryScope::from_system_context(&tenant),
            Err(WorkflowError::PermissionDenied)
        ));
        // An admin of a tenant is not the system scope
        let tenant_admin = tenant.with_admin(true);
        assert!(matches!(
            RecoveryScope::from_system_context(&tenant_admin),
            Err(WorkflowError::PermissionDenied)
        ));
    }
}
