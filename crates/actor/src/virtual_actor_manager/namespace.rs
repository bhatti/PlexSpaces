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

//! Removal of all virtual actor state owned by an application namespace.

use std::collections::HashMap;
use std::hash::Hash;

use super::manager::VirtualActorManager;
use super::types::VirtualActorNamespaceCleanup;

impl VirtualActorManager {
    /// Removes the virtual actor registrations that `tenant_id` owns in an application
    /// namespace; other tenants' registrations in a namespace of the same name are untouched.
    ///
    /// Explicit undeploy must remove both type registrations and instance metadata so a later
    /// redeploy starts from a clean slate instead of resurrecting stale virtual actors.
    pub async fn unregister_namespace(
        &self,
        tenant_id: &str,
        namespace: &str,
    ) -> VirtualActorNamespaceCleanup {
        let actor_ids = {
            let mut instances = self.registry.instances.write().await;
            remove_where(&mut instances, |key, _| {
                key.tenant_id == tenant_id && key.actor_id.namespace() == namespace
            })
        };
        {
            let mut pending = super::activation::lock(&self.registry.pending_activations);
            for key in &actor_ids {
                pending.remove(key);
            }
        }

        self.registry.spec_pool.remove_namespace(tenant_id, namespace);
        self.registry
            .facet_config_pool
            .remove_namespace(tenant_id, namespace);
        let type_keys = {
            let mut types = self.registry.types.write().await;
            remove_where(&mut types, |key, _| {
                key.tenant_id == tenant_id && key.namespace == namespace
            })
        };
        let in_scope = |tenant: &str, ns: &str| tenant == tenant_id && ns == namespace;
        remove_where(
            &mut *self.registry.named_definitions.write().await,
            |key, _| in_scope(&key.tenant_id, &key.namespace),
        );
        remove_where(
            &mut *self.registry.name_to_actor_type.write().await,
            |key, _| in_scope(&key.tenant_id, &key.namespace),
        );
        self.registry
            .named_actor_types
            .write()
            .await
            .retain(|key| !in_scope(&key.tenant_id, &key.namespace));
        super::activation::lock(&self.registry.active_instances_by_type)
            .retain(|key, _| !in_scope(&key.tenant_id, &key.namespace));
        self.registry
            .access_stamps
            .retain(|key, _| !in_scope(&key.tenant_id, key.actor_id.namespace()));

        let actor_ids: Vec<_> = actor_ids.into_iter().map(|key| key.actor_id).collect();
        // Instances activated on demand from a type-level definition have no instance
        // metadata but do hold an inventory slot, so the slots are found through the inventory
        // of the scope, not through the instance metadata alone.
        let mut forgettable = actor_ids.clone();
        forgettable.extend(
            self.actor_registry
                .registered_actor_entries()
                .await
                .into_iter()
                .filter(|(tenant, ns, _)| tenant == tenant_id && ns == namespace)
                .map(|(_, _, actor_id)| actor_id),
        );
        forgettable.sort();
        forgettable.dedup();
        self.actor_registry
            .forget_virtual_entries(tenant_id, &forgettable)
            .await;
        VirtualActorNamespaceCleanup {
            actor_ids,
            actor_types: type_keys.into_iter().map(|key| key.actor_type).collect(),
        }
    }
}

/// Removes every entry matching `matches` and returns the removed keys.
pub(super) fn remove_where<K, V>(
    map: &mut HashMap<K, V>,
    matches: impl Fn(&K, &V) -> bool,
) -> Vec<K>
where
    K: Clone + Eq + Hash,
{
    let keys: Vec<K> = map
        .iter()
        .filter(|(key, value)| matches(key, value))
        .map(|(key, _)| key.clone())
        .collect();
    for key in &keys {
        map.remove(key);
    }
    keys
}
