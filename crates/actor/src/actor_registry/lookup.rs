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

//! Read-only queries over the registry: live lookup, inventory and type discovery.

use std::collections::HashSet;
use std::sync::Arc;

use super::registry::{BorrowedKey, ScopedActorKey, ScopedKeyView};
use super::ActorRegistry;
use crate::{ActorId, MessageSender, RequestContext, RequestContextExt};

impl ActorRegistry {
    /// Looks up the live sender of `actor_id` in the tenant of `ctx`.
    ///
    /// Lookup is O(1) and never crosses tenants: an actor that another tenant registered
    /// under the same id is not visible. The namespace is the one in the actor id.
    pub async fn lookup_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<Arc<dyn MessageSender>> {
        let key = BorrowedKey { tenant_id: ctx.tenant_id(), actor_id };
        self.actors.read().await.get(&key as &dyn ScopedKeyView).cloned()
    }

    /// Data messages queued in the mailbox of `actor_id` in the tenant of `ctx`. `None` when the
    /// actor has no live local mailbox here (unknown, remote, or passivated).
    pub async fn queue_depth(&self, ctx: &RequestContext, actor_id: &ActorId) -> Option<usize> {
        self.lookup_actor(ctx, actor_id).await?.queue_depth()
    }

    /// Returns the local runtime/state handle of a live actor, if it exposes one.
    pub async fn get_actor_instance(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<Arc<dyn crate::actor_state_checker::ActorStateHandle>> {
        self.lookup_actor(ctx, actor_id)
            .await
            .and_then(|sender| sender.local_state_handle())
    }

    /// Returns the actor's state as a proto enum, or `None` when it has no live runtime.
    pub async fn get_actor_state(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<plexspaces_proto::v1::actor::ActorState> {
        let instance = self.get_actor_instance(ctx, actor_id).await?;
        Some(instance.actor_state().await)
    }

    /// Returns whether the actor's runtime state is `Active`.
    ///
    /// A live sender is not enough: a lazy virtual actor has an instance in state `Creating`
    /// until it is activated. [`VirtualActorManager::is_active`](crate::VirtualActorManager::is_active)
    /// relies on this.
    pub async fn is_actor_state_active(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        use plexspaces_proto::v1::actor::ActorState as ProtoActorState;
        self.get_actor_state(ctx, actor_id).await == Some(ProtoActorState::ActorStateActive)
    }

    /// Returns the runtime behavior kind registered for a live actor in the tenant of `ctx`.
    pub async fn get_behavior_kind(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<String> {
        self.lookup_actor(ctx, actor_id)
            .await
            .and_then(|sender| sender.behavior_kind())
    }

    /// Returns the tenants that have `actor_id` registered (live or passivated), sorted.
    ///
    /// The only unscoped lookup: it exists for system-admin operations that address an actor
    /// without naming its tenant, and it scans the inventory, so it must stay off request
    /// paths. The caller decides what several tenants mean; it must not guess one.
    pub async fn tenants_of(&self, actor_id: &ActorId) -> Vec<String> {
        let mut tenants: Vec<String> = self
            .registered_actor_entries
            .read()
            .await
            .iter()
            .filter(|key| key.actor_id == *actor_id)
            .map(|key| key.tenant_id.clone())
            .collect();
        tenants.sort();
        tenants.dedup();
        tenants
    }

    /// Returns the registered actor inventory as `(tenant, namespace, actor_id)`.
    ///
    /// Unlike [`Self::live_actor_entries`] this includes actors that stay registered for
    /// discovery without a live sender, such as passivated virtual actors.
    pub async fn registered_actor_entries(&self) -> Vec<(String, String, ActorId)> {
        let entries = self.registered_actor_entries.read().await;
        entries
            .iter()
            .map(|key| {
                (
                    key.tenant_id.clone(),
                    key.namespace.clone(),
                    key.actor_id.clone(),
                )
            })
            .collect()
    }

    /// Returns the set of tenant ids with at least one registered actor.
    pub async fn registered_tenant_ids(&self) -> HashSet<String> {
        let entries = self.registered_actor_entries.read().await;
        entries.iter().map(|key| key.tenant_id.clone()).collect()
    }

    /// Returns the de-duplicated set of registered actor ids across all tenants (integration
    /// tests wait on the registry through it).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn registered_actor_ids(&self) -> HashSet<ActorId> {
        let entries = self.registered_actor_entries.read().await;
        entries.iter().map(|key| key.actor_id.clone()).collect()
    }

    /// Returns the live actor entries as `(tenant, namespace, actor_id)`; the same actor id in
    /// two tenants is two entries.
    pub async fn live_actor_entries(&self) -> Vec<(String, String, ActorId)> {
        let actors = self.actors.read().await;
        actors
            .keys()
            .map(|key| {
                (
                    key.tenant_id.clone(),
                    key.namespace.clone(),
                    key.actor_id.clone(),
                )
            })
            .collect()
    }

    /// Returns the number of live registrations (scope-aware).
    pub async fn live_actor_count(&self) -> usize {
        self.actors.read().await.len()
    }

    /// Returns whether the actor has a live sender in the tenant of `ctx`.
    pub async fn is_actor_activated(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        let key = ScopedActorKey::new(ctx, actor_id);
        self.actors.read().await.contains_key(&key)
    }

    /// Returns whether the actor has any registration (live or passivated) in the tenant of
    /// `ctx`.
    pub async fn is_actor_registered(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        let key = ScopedActorKey::new(ctx, actor_id);
        // The inventory guard is released before `actors` is awaited: registration takes them in
        // the opposite order.
        let in_inventory = self.registered_actor_entries.read().await.contains(&key);
        in_inventory || self.actors.read().await.contains_key(&key)
    }

    /// Discovers actors of `actor_type` in the tenant and namespace of `ctx` (O(1) via the
    /// type index), for FaaS-style routing.
    pub async fn discover_actors_by_type(
        &self,
        ctx: &RequestContext,
        actor_type: &str,
    ) -> Vec<ActorId> {
        let index = self.actor_type_index.read().await;
        index
            .get(&Self::type_index_key(ctx, actor_type))
            .map(|ids| ids.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Picks one live actor of `actor_type` in the scope of `ctx` at random (load balancing)
    /// without copying the list of candidates.
    pub(super) async fn pick_actor_of_type(
        &self,
        ctx: &RequestContext,
        actor_type: &str,
    ) -> Option<ActorId> {
        use rand::Rng;
        let index = self.actor_type_index.read().await;
        let ids = index.get(&Self::type_index_key(ctx, actor_type))?;
        if ids.is_empty() {
            return None;
        }
        ids.get_index(rand::thread_rng().gen_range(0..ids.len()))
            .cloned()
    }

    /// The live actor of `actor_type` named `name` in the scope of `ctx`, if any.
    pub(super) async fn find_actor_of_type_by_name(
        &self,
        ctx: &RequestContext,
        actor_type: &str,
        name: &str,
    ) -> Option<ActorId> {
        let index = self.actor_type_index.read().await;
        index
            .get(&Self::type_index_key(ctx, actor_type))?
            .iter()
            .find(|id| id.name() == name)
            .cloned()
    }

    fn type_index_key(ctx: &RequestContext, actor_type: &str) -> (String, String, String) {
        (
            ctx.tenant_id().to_string(),
            ctx.namespace().to_string(),
            actor_type.to_string(),
        )
    }

    /// Snapshot of the type index as `(tenant, namespace, actor_type, actor_ids)`.
    pub async fn actor_type_entries(&self) -> Vec<(String, String, String, Vec<ActorId>)> {
        let index = self.actor_type_index.read().await;
        index
            .iter()
            .map(|((tenant, namespace, actor_type), ids)| {
                (
                    tenant.clone(),
                    namespace.clone(),
                    actor_type.clone(),
                    ids.iter().cloned().collect(),
                )
            })
            .collect()
    }

    /// Returns the resource configuration recorded for an actor in the tenant of `ctx`.
    pub async fn actor_config(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<plexspaces_proto::v1::actor::ActorConfig> {
        let key = ScopedActorKey::new(ctx, actor_id);
        self.actor_configs.read().await.get(&key).cloned()
    }

    /// Snapshot of every recorded actor configuration as `(tenant, actor_id, config)`, for
    /// node-wide resource accounting.
    pub async fn actor_config_entries(
        &self,
    ) -> Vec<(String, ActorId, plexspaces_proto::v1::actor::ActorConfig)> {
        let configs = self.actor_configs.read().await;
        configs
            .iter()
            .map(|(key, config)| (key.tenant_id.clone(), key.actor_id.clone(), config.clone()))
            .collect()
    }
}
