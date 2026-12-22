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

//! Deploy/undeploy event counters under bounded `tenant_id`/`namespace` labels.

use super::ApplicationServiceImpl;
use crate::metrics_service::admit_established_scope;

impl ApplicationServiceImpl {
    /// Counts one deploy/undeploy event in the bounded scope of the request; a scope nobody
    /// admitted is counted under `other`. A lookup never admits a scope.
    pub(super) fn count_application_event(
        &self,
        name: &'static str,
        tenant_id: &str,
        namespace: &str,
    ) {
        let scope = self.metric_scopes.get(tenant_id, namespace);
        metrics::counter!(name,
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone()
        )
        .increment(1);
    }

    /// Counts the success of a deploy/undeploy. The operation succeeded for an authenticated
    /// tenant, so its scope is established: it gets its own series here and in the metrics
    /// service before being counted. Failed attempts never reach this, so a caller cannot take
    /// slots by sending requests that do not deploy anything.
    pub(super) async fn count_established_event(
        &self,
        name: &'static str,
        tenant_id: &str,
        namespace: &str,
    ) {
        admit_established_scope(
            &self.metric_scopes,
            self.metric_admission.as_ref(),
            tenant_id,
            namespace,
        );
        self.count_application_event(name, tenant_id, namespace);
    }

    /// Counts what a run of the apps-directory loader did to one application, labelled
    /// `tenant_id`, `namespace` (bounded like every event here) and `outcome` (a closed set of
    /// seven values). `established` is true for an application that registered, whose scope may
    /// take its own series; an application that failed to register is counted under `other`.
    pub async fn count_wasm_loader_outcome(
        &self,
        tenant_id: &str,
        namespace: &str,
        outcome: &'static str,
        established: bool,
    ) {
        if established {
            admit_established_scope(
                &self.metric_scopes,
                self.metric_admission.as_ref(),
                tenant_id,
                namespace,
            );
        }
        let scope = self.metric_scopes.get(tenant_id, namespace);
        metrics::counter!("plexspaces_node_wasm_apps_loader_apps_total",
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone(),
            "outcome" => outcome
        )
        .increment(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceLocatorImpl;
    use std::sync::Arc;

    #[test]
    fn application_event_series_carry_exactly_tenant_id_and_namespace() {
        use plexspaces_actor::test_metrics::{keys, series_label_keys};
        let service = ApplicationServiceImpl::new(
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
            std::time::Duration::from_secs(25),
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        );

        service.metric_scopes.admit("t1", "app-a");
        service.metric_scopes.admit("t1", "app-b");
        let series = series_label_keys(|| {
            // Application names and ids are caller-chosen: they must not reach the labels.
            service.count_application_event(
                "plexspaces_node_application_deploy_attempts_total",
                "t1",
                "app-a",
            );
            service.count_application_event(
                "plexspaces_node_application_deploy_success_total",
                "t1",
                "app-a",
            );
            service.count_application_event(
                "plexspaces_node_application_undeploy_success_total",
                "t1",
                "app-b",
            );
        });

        assert_eq!(series.len(), 3, "{:?}", series.keys());
        for (name, label_sets) in &series {
            assert_eq!(label_sets, &[keys(&["tenant_id", "namespace"])], "{name}");
        }
        // The attempt of a scope nobody established yet was counted under `other`.
        let attempt_scope = ApplicationServiceImpl::new(
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
            std::time::Duration::from_secs(25),
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        );
        assert_eq!(
            attempt_scope.metric_scopes.get("t1", "app-x").namespace,
            plexspaces_actor::OTHER_SCOPE_LABEL
        );
    }

    #[tokio::test]
    async fn only_a_succeeded_operation_admits_its_scope_and_a_flood_of_attempts_takes_no_slot() {
        let metrics = Arc::new(crate::metrics_service::RecordingMetricsAccess::default());
        let locator = Arc::new(ServiceLocatorImpl::new());
        let service = ApplicationServiceImpl::new(
            locator,
            None,
            std::time::Duration::from_secs(25),
            metrics.clone(),
        );

        for n in 0..500 {
            service.count_application_event(
                "plexspaces_node_application_deploy_attempts_total",
                &format!("forged-{n}"),
                &format!("ns-{n}"),
            );
        }
        assert_eq!(service.metric_scopes.admitted(), 0);
        assert!(metrics.admitted().is_empty());

        service
            .count_established_event(
                "plexspaces_node_application_deploy_success_total",
                "t1",
                "prod",
            )
            .await;
        assert_eq!(service.metric_scopes.get("t1", "prod").namespace, "prod");
        assert_eq!(metrics.admitted(), [("t1".to_string(), "prod".to_string())]);

        // Even succeeded operations of one tenant stay within its per-tenant cap.
        for n in 0..plexspaces_actor::MAX_SCOPES_PER_TENANT + 10 {
            service
                .count_established_event(
                    "plexspaces_node_application_deploy_success_total",
                    "t2",
                    &format!("ns-{n}"),
                )
                .await;
        }
        assert_eq!(
            service.metric_scopes.admitted(),
            1 + plexspaces_actor::MAX_SCOPES_PER_TENANT
        );
    }
}
