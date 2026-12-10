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

//! Facet Manager - Centralized facet management
//!
//! ## Purpose
//! Provides centralized management of actor facets, including storage, access,
//! and lifecycle operations. This module separates facet concerns from ActorRegistry
//! and makes facet management available to ActorFactory without Node dependency.
//!
//! ## Design
//! - Stores facets for all actors (normal and virtual)
//! - Provides facet access via get_facet()
//! - Independent of Node - can be used by ActorFactory

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::FacetContainer;

/// Storage key: an actor id scoped to its tenant and namespace, so two tenants running an
/// actor with the same id never share (or tear down) each other's facets.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FacetKey {
    tenant_id: String,
    namespace: String,
    actor_id: String,
}

impl FacetKey {
    fn new(tenant_id: &str, namespace: &str, actor_id: &str) -> Self {
        Self {
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            actor_id: actor_id.to_string(),
        }
    }
}

type FacetStorage = Arc<RwLock<HashMap<FacetKey, Arc<RwLock<FacetContainer>>>>>;

/// Facet Manager - manages actor facets
///
/// ## Purpose
/// Centralizes facet storage and access, separating facet concerns from ActorRegistry.
/// This allows ActorFactory to manage facets without depending on Node.
/// Every operation is scoped by tenant and namespace.
pub struct FacetManager {
    /// Facet storage: (tenant, namespace, actor_id) -> FacetContainer
    facet_storage: FacetStorage,
}

impl FacetManager {
    /// Create a new FacetManager
    pub fn new() -> Self {
        Self {
            facet_storage: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Stores the facets of an actor within its tenant/namespace scope.
    pub async fn store_facets(
        &self,
        tenant_id: &str,
        namespace: &str,
        actor_id: impl AsRef<str>,
        facets: Arc<RwLock<FacetContainer>>,
    ) {
        let key = FacetKey::new(tenant_id, namespace, actor_id.as_ref());
        self.facet_storage.write().await.insert(key, facets);
    }

    /// Returns the facets of an actor within its tenant/namespace scope, if any.
    pub async fn get_facets(
        &self,
        tenant_id: &str,
        namespace: &str,
        actor_id: impl AsRef<str>,
    ) -> Option<Arc<RwLock<FacetContainer>>> {
        let key = FacetKey::new(tenant_id, namespace, actor_id.as_ref());
        self.facet_storage.read().await.get(&key).cloned()
    }

    /// Removes the facets of an actor within its tenant/namespace scope only.
    pub async fn remove_facets(&self, tenant_id: &str, namespace: &str, actor_id: impl AsRef<str>) {
        let key = FacetKey::new(tenant_id, namespace, actor_id.as_ref());
        self.facet_storage.write().await.remove(&key);
    }

    /// Calls `on_down()` on every facet of the monitoring actor when a monitored actor
    /// terminates, so facets can update metrics or trigger retry logic.
    ///
    /// Returns the errors the facets reported (all facets are called even if one fails), or
    /// `Err` if the monitoring actor has no facets in this scope.
    pub async fn call_on_down(
        &self,
        tenant_id: &str,
        namespace: &str,
        monitoring_actor_id: impl AsRef<str>,
        monitored_actor_id: impl AsRef<str>,
        reason: &crate::ExitReason,
    ) -> Result<Vec<crate::FacetError>, String> {
        let facets = self
            .get_facets(tenant_id, namespace, monitoring_actor_id.as_ref())
            .await
            .ok_or_else(|| {
                format!(
                    "Facets not found for actor: {}",
                    monitoring_actor_id.as_ref()
                )
            })?;

        let mut facets_guard = facets.write().await;
        let errors = facets_guard
            .call_on_down(
                monitoring_actor_id.as_ref(),
                monitored_actor_id.as_ref(),
                reason,
            )
            .await;

        Ok(errors)
    }
}

impl Default for FacetManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExitReason;

    fn container() -> Arc<RwLock<FacetContainer>> {
        Arc::new(RwLock::new(FacetContainer::new()))
    }

    #[tokio::test]
    async fn store_get_and_remove_facets() {
        let manager = FacetManager::new();
        manager.store_facets("t", "ns", "a", container()).await;

        assert!(manager.get_facets("t", "ns", "a").await.is_some());
        manager.remove_facets("t", "ns", "a").await;
        assert!(manager.get_facets("t", "ns", "a").await.is_none());
    }

    #[tokio::test]
    async fn removal_is_scoped_to_tenant_and_namespace() {
        let manager = FacetManager::new();
        manager.store_facets("t1", "ns", "a", container()).await;
        manager.store_facets("t2", "ns", "a", container()).await;
        manager.store_facets("t1", "other", "a", container()).await;

        manager.remove_facets("t1", "ns", "a").await;

        assert!(manager.get_facets("t1", "ns", "a").await.is_none());
        assert!(manager.get_facets("t2", "ns", "a").await.is_some());
        assert!(manager.get_facets("t1", "other", "a").await.is_some());
    }

    #[tokio::test]
    async fn call_on_down_reports_missing_actor() {
        let manager = FacetManager::new();

        let err = manager
            .call_on_down("t", "ns", "missing", "other", &ExitReason::Normal)
            .await
            .unwrap_err();

        assert!(err.contains("missing"));
    }

    #[tokio::test]
    async fn call_on_down_does_not_cross_tenants() {
        let manager = FacetManager::new();
        manager.store_facets("t1", "ns", "a", container()).await;

        let err = manager
            .call_on_down("t2", "ns", "a", "b", &ExitReason::Killed)
            .await
            .unwrap_err();
        assert_eq!(err, "Facets not found for actor: a");
    }

    #[tokio::test]
    async fn call_on_down_runs_for_stored_container() {
        let manager = FacetManager::new();
        manager.store_facets("t", "ns", "a", container()).await;

        let errors = manager
            .call_on_down("t", "ns", "a", "b", &ExitReason::Killed)
            .await
            .unwrap();

        assert!(errors.is_empty());
    }
}
