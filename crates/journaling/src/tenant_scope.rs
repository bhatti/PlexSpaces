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

//! Tenant and namespace scope handed to a facet when it is attached.
//!
//! The facet container injects `_tenant_id` and `_namespace` into the attach config. Facets
//! that call tenant-scoped services or emit metrics read them once in `on_attach` through this
//! type, so request contexts and metric handles are built off the hot path and carry exactly
//! the two bounded labels `tenant_id` and `namespace`.

use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_facet::FacetError;
use serde_json::Value;

/// Tenant and namespace an attached facet operates in.
#[derive(Debug, Clone, Default)]
pub(crate) struct TenantScope {
    tenant_id: String,
    namespace: String,
}

impl TenantScope {
    /// Reads `_tenant_id` and `_namespace` from the attach config; missing keys are empty. For
    /// facets that only label metrics with the scope: a builder may attach them before the
    /// actor has a tenant. Facets that call tenant-scoped services use [`Self::required`].
    pub(crate) fn from_attach_config(config: &Value) -> Self {
        let read = |key: &str| {
            config
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Self {
            tenant_id: read("_tenant_id"),
            namespace: read("_namespace"),
        }
    }

    /// The scope of a facet that calls tenant-scoped services, by the rule the capability facets
    /// use ([`plexspaces_facet::capabilities::attach_scope`]): a non-empty `_tenant_id` and a
    /// present `_namespace`.
    ///
    /// # Errors
    /// [`FacetError::InvalidConfig`] naming the facet and the missing key: a facet with no tenant
    /// can never act in one, so the attach is refused up front instead of failing at its first
    /// storage call.
    pub(crate) fn required(facet: &str, config: &Value) -> Result<Self, FacetError> {
        let (tenant_id, namespace) = plexspaces_facet::capabilities::attach_scope(facet, config)?;
        Ok(Self {
            tenant_id,
            namespace,
        })
    }

    /// Tenant id (empty when the facet is not attached).
    pub(crate) fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// Namespace (empty when the facet is not attached).
    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Request context for tenant-scoped service calls.
    pub(crate) fn request_context(&self) -> RequestContext {
        RequestContext::new_without_auth(self.tenant_id.clone(), self.namespace.clone())
    }

    /// Counter handle labelled with this scope; resolve once, increment on the hot path.
    pub(crate) fn counter(&self, name: &'static str) -> metrics::Counter {
        metrics::counter!(
            name,
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone()
        )
    }

    /// Like [`Self::counter`] with one extra label. Only `&'static str` names and values are
    /// accepted, so the extra label's cardinality is bounded by the call sites in the source.
    pub(crate) fn counter_with_label(
        &self,
        name: &'static str,
        label: &'static str,
        value: &'static str,
    ) -> metrics::Counter {
        metrics::counter!(
            name,
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone(),
            label => value
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_injected_scope() {
        let scope = TenantScope::from_attach_config(
            &serde_json::json!({"_tenant_id": "t1", "_namespace": "ns1"}),
        );
        let ctx = scope.request_context();
        assert_eq!(ctx.tenant_id(), "t1");
        assert_eq!(ctx.namespace(), "ns1");
    }

    #[test]
    fn labelled_counter_uses_scope_plus_closed_label() {
        let scope = TenantScope::from_attach_config(
            &serde_json::json!({"_tenant_id": "t1", "_namespace": "ns1"}),
        );
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            scope
                .counter_with_label("test_labelled_total", "outcome", "ok")
                .increment(2);
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(snapshot.len(), 1);
        let (key, _, _, value) = &snapshot[0];
        let labels: Vec<(&str, &str)> = key.key().labels().map(|l| (l.key(), l.value())).collect();
        assert!(labels.contains(&("tenant_id", "t1")));
        assert!(labels.contains(&("namespace", "ns1")));
        assert!(labels.contains(&("outcome", "ok")));
        assert_eq!(*value, metrics_util::debugging::DebugValue::Counter(2));
    }

    #[test]
    fn a_required_scope_refuses_a_missing_or_empty_tenant_or_a_missing_namespace() {
        for config in [
            serde_json::json!({}),
            serde_json::json!({"_tenant_id": "", "_namespace": "n"}),
            serde_json::json!({"_tenant_id": "t1"}),
        ] {
            let refused = TenantScope::required("reminder", &config).unwrap_err();
            assert!(
                matches!(&refused, FacetError::InvalidConfig(m) if m.starts_with("reminder needs")),
                "{refused}"
            );
        }
        let scope = TenantScope::required(
            "reminder",
            &serde_json::json!({"_tenant_id": "t1", "_namespace": ""}),
        )
        .unwrap();
        assert_eq!((scope.tenant_id(), scope.namespace()), ("t1", ""));
    }

    #[test]
    fn missing_keys_are_empty_for_a_metrics_only_scope() {
        let scope = TenantScope::from_attach_config(&serde_json::json!({}));
        assert_eq!((scope.tenant_id(), scope.namespace()), ("", ""));
    }
}
