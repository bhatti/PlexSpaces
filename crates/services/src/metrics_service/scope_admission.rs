// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Admission of a request scope into the bounded metric labels of a service and of the
//! metrics service.

use plexspaces_actor::{BoundedScopes, ScopeLabels, ServiceLocator};

/// Gives `namespace` in `tenant_id` its own label values in `scopes` (the calling service's
/// series) and, when the locator has a metrics service, in the metrics service too.
///
/// Only call this once the scope is established: the tenant is verified and the operation
/// succeeded. The slots are never evicted, so admitting request input as it arrives would let
/// a caller use them all up.
pub(crate) async fn admit_established_scope(
    scopes: &BoundedScopes<ScopeLabels>,
    service_locator: &dyn ServiceLocator,
    tenant_id: &str,
    namespace: &str,
) {
    scopes.admit(tenant_id, namespace);
    if let Some(metrics) = service_locator.get_metrics_service_access().await {
        metrics.admit_scope(tenant_id, namespace);
    }
}
