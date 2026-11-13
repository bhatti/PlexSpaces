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

//! Actor-by-type and tenant counts shown by the summary, the node dashboard and the system
//! metrics. They share one counting routine so the three views cannot drift apart.

use std::collections::{HashMap, HashSet};

use plexspaces_actor::{ActorId, ActorRegistry, RequestContextExt};

use super::service::DashboardServiceImpl;

/// Which actors a request may count: every tenant in the system scope, otherwise only the
/// request's own tenant, and of it only the namespaces the caller's grant lets it see.
pub(super) struct TenantVisibility<'a> {
    pub(super) system_scope: bool,
    pub(super) tenant_id: Option<&'a str>,
    /// The caller whose grant decides which namespaces of its tenant are counted (an
    /// unrestricted caller counts them all).
    pub(super) caller: &'a plexspaces_actor::RequestContext,
}

impl TenantVisibility<'_> {
    /// Whether an actor of `entry_tenant` in `entry_namespace` is counted, typed or not: the
    /// system scope counts every actor; otherwise the actor must belong to the request's
    /// (non-empty) tenant and to a namespace the caller may see, so a request without a tenant
    /// counts none.
    pub(super) fn counts(&self, entry_tenant: &str, entry_namespace: &str) -> bool {
        self.system_scope
            || (self
                .tenant_id
                .filter(|value| !value.is_empty())
                .is_some_and(|filter_tenant| filter_tenant == entry_tenant)
                && self.caller.can_see_namespace(entry_namespace))
    }
}

/// Live actors per actor type; actors registered without a type are counted as `unknown`.
/// `visible` decides, per `(tenant, namespace)`, which actors are counted.
pub(super) async fn count_actors_by_type(
    actor_registry: &ActorRegistry,
    visible: impl Fn(&str, &str) -> bool,
) -> HashMap<String, u32> {
    let mut actors_by_type: HashMap<String, u32> = HashMap::new();
    // Use actor_type_index to get counts by type
    let index = actor_registry.actor_type_entries().await;
    for (entry_tenant, entry_namespace, actor_type, actor_ids) in index.iter() {
        if !visible(entry_tenant, entry_namespace) {
            continue;
        }
        *actors_by_type.entry(actor_type.clone()).or_insert(0) += actor_ids.len() as u32;
    }

    // Also count actors without type (registered but not in index)
    let registered_actor_entries = actor_registry.registered_actor_entries().await;
    let mut typed_actors: HashSet<(String, String, ActorId)> = HashSet::new();
    for (tenant_id, namespace, _actor_type, actor_ids) in index.iter() {
        for actor_id in actor_ids {
            typed_actors.insert((tenant_id.clone(), namespace.clone(), actor_id.clone()));
        }
    }
    let untyped_count = registered_actor_entries
        .iter()
        .filter(|entry| !typed_actors.contains(*entry))
        .filter(|(entry_tenant, entry_namespace, _)| visible(entry_tenant, entry_namespace))
        .count();
    if untyped_count > 0 {
        *actors_by_type.entry("unknown".to_string()).or_insert(0) += untyped_count as u32;
    }
    actors_by_type
}

impl DashboardServiceImpl {
    /// Actor counts by type under a request's tenant visibility (summary and node dashboard).
    pub(super) async fn actors_by_type_in_scope(
        &self,
        visibility: &TenantVisibility<'_>,
    ) -> HashMap<String, u32> {
        match self.service_locator.actor_registry().await {
            Some(registry) => {
                count_actors_by_type(&registry, |tenant, namespace| {
                    visibility.counts(tenant, namespace)
                })
                .await
            }
            None => HashMap::new(),
        }
    }

    /// Tenants visible to a request: a tenant sees only itself (it never learns how many
    /// others exist); the system scope counts the tenant table, the authoritative source, or
    /// falls back to `fallback_tenant_ids` and the registered actors' tenants, reporting at
    /// least `fallback_floor` there (a node that exists has a tenant even before any registers).
    pub(super) async fn tenant_count(
        &self,
        system_scope: bool,
        tenant_id: Option<&str>,
        fallback_tenant_ids: HashSet<String>,
        fallback_floor: u32,
    ) -> u32 {
        if !system_scope {
            return u32::from(tenant_id.is_some_and(|value| !value.is_empty()));
        }
        if let Some(ref tenant_repo) = *self.tenant_repo.read().await {
            return match tenant_repo.list_tenants(0, 1).await {
                Ok((_, total)) => total as u32,
                Err(_) => 0,
            };
        }
        let mut tenant_ids = fallback_tenant_ids;
        if let Some(actor_registry) = self.service_locator.actor_registry().await {
            tenant_ids.extend(actor_registry.registered_tenant_ids().await);
        }
        (tenant_ids.len() as u32).max(fallback_floor)
    }
}
