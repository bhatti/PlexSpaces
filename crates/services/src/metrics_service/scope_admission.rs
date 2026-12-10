// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Admission of a request scope into the bounded metric labels of a service and of the
//! metrics service.

use plexspaces_actor::{BoundedScopes, MetricScopeAdmission, ScopeLabels};

/// Gives `namespace` in `tenant_id` its own label values in `scopes` (the calling service's
/// series) and in the metrics service behind `admission`.
///
/// Only call this once the scope is established: the tenant is verified and the operation
/// succeeded. The slots are never evicted, so admitting request input as it arrives would let
/// a caller use them all up.
pub(crate) fn admit_established_scope(
    scopes: &BoundedScopes<ScopeLabels>,
    admission: &dyn MetricScopeAdmission,
    tenant_id: &str,
    namespace: &str,
) {
    scopes.admit(tenant_id, namespace);
    admission.admit_scope(tenant_id, namespace);
}
