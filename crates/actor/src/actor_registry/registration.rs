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

//! Actor registration and unregistration across the registry indexes.

use std::sync::Arc;

use super::registry::ScopedActorKey;
use super::{ActorRegistrationParams, ActorRegistry, ActorRegistryError};
use crate::{ActorId, MessageSender, RequestContext, RequestContextExt};

impl ActorRegistry {
    /// The canonical string key of a `BehaviorType` as stored in the registry.
    pub fn behavior_kind_key(behavior_kind: &crate::BehaviorType) -> String {
        match behavior_kind {
            crate::BehaviorType::GenServer => "gen_server".to_string(),
            crate::BehaviorType::GenEvent => "gen_event".to_string(),
            crate::BehaviorType::GenStateMachine => "gen_state_machine".to_string(),
            crate::BehaviorType::Workflow => "workflow".to_string(),
            crate::BehaviorType::Custom(name) => name.clone(),
        }
    }

    /// Gives the scope of a registering actor its own metric series, in the registry's routing
    /// metrics and in the metrics service. Registration is the trusted point: the tenant comes
    /// from the verified context of the caller that spawned the actor.
    fn admit_metric_scope(&self, ctx: &RequestContext, actor_id: &ActorId) {
        self.scoped_metrics
            .admit(ctx.tenant_id(), actor_id.namespace());
        self.metric_scope_admission
            .admit_scope(ctx.tenant_id(), actor_id.namespace());
    }

    /// Registers a started actor under the tenant of `ctx`, for every actor type. Re-registering
    /// an id replaces its sender.
    ///
    /// # Errors
    /// `LimitReached` (RESOURCE_EXHAUSTED, fixed text) when the actor is new and the tenant's
    /// actor cap is reached; nothing is registered then, and the caller stops the actor it started.
    pub async fn register_actor(
        &self,
        ctx: &RequestContext,
        p: ActorRegistrationParams,
    ) -> Result<(), ActorRegistryError> {
        self.register_actor_requiring(ctx, p, None).await
    }

    /// [`Self::register_actor`] for an actor whose `rbac` facet requires `roles` of its callers
    /// (`None`: no requirement, which also lifts one an earlier registration of the id set).
    ///
    /// Decision: the roles are stored together with the sender under the `actors` write lock, so
    /// no delivery sees the actor without its requirement, and the compare-and-remove of a
    /// replaced instance (`remove_actor`) can neither drop the replacement's roles nor leave
    /// the old ones behind.
    pub async fn register_actor_requiring(
        &self,
        ctx: &RequestContext,
        p: ActorRegistrationParams,
        roles: Option<Arc<[String]>>,
    ) -> Result<(), ActorRegistryError> {
        let ActorRegistrationParams {
            actor_id,
            sender,
            actor_type,
            config,
            instance,
            behavior_kind,
        } = p;
        Self::annotate_sender(
            &sender,
            &actor_type,
            behavior_kind.as_ref(),
            instance.as_ref(),
        )
        .await;
        let was_new = self
            .insert_live_sender(ctx, &actor_id, sender, instance.is_none(), roles)
            .await?;
        self.admit_metric_scope(ctx, &actor_id);

        // Resource requirements are tracked per actor for scheduling.
        if let Some(config) = config {
            self.actor_configs
                .write()
                .await
                .insert(ScopedActorKey::new(ctx, &actor_id), config);
        }
        self.index_actor_type(ctx, &actor_id, actor_type.clone())
            .await;

        self.record_registration(
            ctx,
            &actor_id,
            &actor_type,
            behavior_kind.as_ref(),
            instance.is_some(),
            was_new,
        );
        Ok(())
    }

    /// Stamps the sender with the metadata other components read back from it
    /// (type, behavior kind, local state handle).
    async fn annotate_sender(
        sender: &Arc<dyn MessageSender>,
        actor_type: &str,
        behavior_kind: Option<&crate::BehaviorType>,
        instance: Option<&Arc<dyn crate::actor_state_checker::ActorStateHandle>>,
    ) {
        sender.set_actor_type(Some(actor_type.to_string())).await;
        if let Some(kind) = behavior_kind {
            sender
                .set_behavior_kind(Some(Self::behavior_kind_key(kind)))
                .await;
        }
        if let Some(handle) = instance {
            sender.set_local_state_handle(Some(handle.clone())).await;
        }
    }

    /// Sets (or lifts, with `None`) the roles of which a user must hold one to message the actor.
    /// Called under the `actors` write lock, which orders it against `remove_actor`.
    async fn set_roles(&self, key: &ScopedActorKey, roles: Option<Arc<[String]>>) {
        match roles {
            Some(roles) => {
                self.any_actor_roles
                    .store(true, std::sync::atomic::Ordering::Release);
                self.actor_roles
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key.clone(), roles);
            }
            None => self.forget_roles(key).await,
        }
    }

    /// Drops the role requirement of an actor that left the inventory.
    async fn forget_roles(&self, key: &ScopedActorKey) {
        if self.any_actor_roles.load(std::sync::atomic::Ordering::Acquire) {
            self.actor_roles
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(key);
        }
    }

    /// Inserts the live sender under the caller's scope and returns whether the actor was new.
    ///
    /// A re-registration without a fresh state handle keeps the previous sender's handle so
    /// state inspection survives sender replacement. New actors also enter the registered
    /// inventory.
    async fn insert_live_sender(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        sender: Arc<dyn MessageSender>,
        inherit_state_handle: bool,
        roles: Option<Arc<[String]>>,
    ) -> Result<bool, ActorRegistryError> {
        let scoped_key = ScopedActorKey::new(ctx, actor_id);
        let mut actors = self.actors.write().await;
        if inherit_state_handle {
            if let Some(existing_handle) = actors
                .get(&scoped_key)
                .and_then(|existing| existing.local_state_handle())
            {
                sender.set_local_state_handle(Some(existing_handle)).await;
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %actor_id,
                        tenant_id = %ctx.tenant_id(),
                        namespace = %ctx.namespace(),
                        "Preserved existing local state handle during actor re-registration"
                    );
                }
            }
        }
        // Decision: a new entry is admitted against the tenant's cap here, under both locks and
        // before the sender is stored, so every registration path is covered and a refusal leaves
        // no sender behind. Lock order: actors, then inventory.
        self.admit_inventory_entry(&scoped_key).await?;
        self.set_roles(&scoped_key, roles).await;
        let was_new = actors.insert(scoped_key, sender).is_none();
        Ok(was_new)
    }

    /// Adds `key` to the registered inventory. A new entry counts against the cap of its tenant,
    /// under the inventory lock so the count and the set cannot disagree; an entry already there
    /// (a passivated virtual actor being activated, a re-registration) takes no new slot.
    async fn admit_inventory_entry(&self, key: &ScopedActorKey) -> Result<(), ActorRegistryError> {
        let mut inventory = self.registered_actor_entries.write().await;
        if !inventory.contains(key) {
            self.actor_quota.admit(&key.tenant_id)?;
            inventory.insert(key.clone());
        }
        Ok(())
    }

    /// Adds `actor_id` to the `(tenant, namespace, actor_type)` index (idempotent).
    async fn index_actor_type(&self, ctx: &RequestContext, actor_id: &ActorId, actor_type: String) {
        let key = (
            ctx.tenant_id().to_string(),
            actor_id.namespace().to_string(),
            actor_type,
        );
        let mut index = self.actor_type_index.write().await;
        index.entry(key).or_default().insert(actor_id.clone());
    }

    /// Emits the registration debug log and, for new actors, the spawn/active metrics.
    fn record_registration(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_type: &str,
        behavior_kind: Option<&crate::BehaviorType>,
        has_instance: bool,
        was_new: bool,
    ) {
        if tracing::enabled!(tracing::Level::DEBUG) {
            let behavior_str = behavior_kind.map(|b| match b {
                crate::BehaviorType::GenServer => "GenServer",
                crate::BehaviorType::GenEvent => "EventHandler",
                crate::BehaviorType::GenStateMachine => "GenStateMachine",
                crate::BehaviorType::Workflow => "Workflow",
                crate::BehaviorType::Custom(s) => s.as_str(),
            });
            tracing::debug!(
                actor_id = %actor_id,
                actor_type = %actor_type,
                behavior = ?behavior_str,
                tenant_id = %ctx.tenant_id(),
                namespace = %ctx.namespace(),
                was_new = was_new,
                has_instance = has_instance,
                "Actor registered"
            );
        }
        if was_new {
            // Same namespace source as `ScopedActorKey`, so unregister decrements the series it incremented.
            let (tenant_id, namespace) = (
                ctx.tenant_id().to_string(),
                actor_id.namespace().to_string(),
            );
            metrics::counter!("plexspaces_actor_spawn_total",
                "tenant_id" => tenant_id.clone(),
                "namespace" => namespace.clone()
            )
            .increment(1);
            // The gauge moves only when a live sender is registered or removed, so spawns that
            // fail to start and passivated virtual actors are never counted and every teardown
            // path decrements exactly once.
            metrics::gauge!("plexspaces_actor_active",
                "tenant_id" => tenant_id,
                "namespace" => namespace
            )
            .increment(1.0);
        }
    }

    /// Registers local discoverability state for a virtual actor that is known to the
    /// system but does not currently have a running sender.
    ///
    /// `VirtualActorManager` remains the source of truth for virtual actor metadata,
    /// including rebuild configuration, facets, labels, tenant/namespace, and activation
    /// strategy. The registry stores only the indexing state needed for local type discovery
    /// and tenant/namespace scoping while the actor is passivated.
    ///
    /// # Errors
    /// `LimitReached` (RESOURCE_EXHAUSTED, fixed text) when the entry is new and the tenant's
    /// actor cap is reached.
    pub async fn register_virtual_actor_index(
        &self,
        ctx: &RequestContext,
        actor_id: ActorId,
        actor_type: String,
    ) -> Result<(), ActorRegistryError> {
        self.admit_inventory_entry(&ScopedActorKey::new(ctx, &actor_id))
            .await?;
        self.admit_metric_scope(ctx, &actor_id);
        self.index_actor_type(ctx, &actor_id, actor_type).await;
        Ok(())
    }

    /// Drops the inventory entries (and type index entries) of the given actors of an undeployed
    /// application namespace, freeing their slots of the actor cap. These are virtual actors
    /// with instance metadata and those activated on demand from a type-level definition. An
    /// actor that still has a live sender is skipped.
    pub(crate) async fn forget_virtual_entries(&self, tenant_id: &str, actor_ids: &[ActorId]) {
        let mut forgotten = Vec::new();
        {
            let actors = self.actors.write().await;
            let mut inventory = self.registered_actor_entries.write().await;
            for actor_id in actor_ids {
                let key = ScopedActorKey::for_tenant(tenant_id, actor_id);
                if !actors.contains_key(&key) && inventory.remove(&key) {
                    self.actor_quota.note_removed(tenant_id);
                    self.forget_roles(&key).await;
                    forgotten.push(key);
                }
            }
        }
        // The type index entry leaves under the index lock, and only while the inventory still
        // lacks the actor: a registration of the same id that came in after the removal above
        // has put its inventory entry first and its index entry after, and keeps both.
        let mut index = self.actor_type_index.write().await;
        let inventory = self.registered_actor_entries.read().await;
        for key in forgotten.iter().filter(|key| !inventory.contains(*key)) {
            remove_from_type_index(&mut index, key, None);
        }
    }

    /// Removes every trace of an actor in the tenant of `ctx`: sender, registered inventory,
    /// type index, resource config, supervision links and facets.
    ///
    /// Only the caller's scope is touched, so another tenant that runs an actor with the same
    /// id keeps its sender, index entries, hierarchy, configs and facets. The active-actor
    /// gauge is decremented only when a live sender was actually removed, which keeps
    /// concurrent unregisters of one actor from double counting.
    ///
    /// This removes whatever instance is registered under the id; the termination watcher uses
    /// `Self::remove_actor` so it can never remove a replacement.
    pub async fn unregister_with_cleanup(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        self.remove_actor(ctx, actor_id, None).await;
        Ok(())
    }

    /// Removes the actor like [`Self::unregister_with_cleanup`], but only if the registered
    /// sender is `expected` (compare-and-remove on instance identity). Returns `false`, touching
    /// nothing, when another instance now holds the id (a restart registered its replacement).
    /// With `expected == None` the registered instance is removed unconditionally.
    pub(super) async fn remove_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        expected: Option<&Arc<dyn MessageSender>>,
    ) -> bool {
        let key = ScopedActorKey::new(ctx, actor_id);
        // Decision: a virtual actor keeps its inventory entry (and so its slot of the actor cap)
        // when its instance stops, because its metadata stays and it remains addressable; the
        // entry leaves with the metadata (`forget_virtual_entries`). Rejected: dropping it at
        // passivation (a tenant could grow the manager's metadata past the cap).
        let keeps_entry = match self.virtual_manager() {
            Some(manager) => manager.is_virtual(ctx, actor_id).await,
            None => false,
        };

        let removed_sender = {
            let mut actors = self.actors.write().await;
            let removed = match (actors.get(&key), expected) {
                (Some(current), Some(expected)) if !same_sender(current, expected) => return false,
                _ => actors.remove(&key),
            };
            // The inventory entry leaves under the same actors lock, so a registration that
            // follows sees both gone or both present and the count cannot drift.
            if !keeps_entry {
                let mut inventory = self.registered_actor_entries.write().await;
                if inventory.remove(&key) {
                    self.actor_quota.note_removed(&key.tenant_id);
                }
                self.forget_roles(&key).await;
            }
            removed
        };
        if let Some(sender) = &removed_sender {
            metrics::gauge!("plexspaces_actor_active",
                "tenant_id" => key.tenant_id.clone(),
                "namespace" => key.namespace.clone()
            )
            .decrement(1.0);
            if !keeps_entry {
                self.deindex_actor_type(&key, sender.actor_type()).await;
            }
        } else if !keeps_entry {
            self.deindex_actor_type(&key, None).await;
        }
        self.actor_configs.write().await.remove(&key);
        self.remove_from_hierarchy(&key).await;
        // The facet manager takes its own lock; none of the registry locks above is held.
        self.facet_manager
            .remove_facets(&key.tenant_id, &key.namespace, actor_id.to_string())
            .await;

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                actor_id = %actor_id,
                existed = removed_sender.is_some(),
                "Actor unregistered with cleanup"
            );
        }
        true
    }

    /// Removes the actor from its type-index list, under the type it was registered with
    /// (falling back to the type in its id).
    async fn deindex_actor_type(&self, key: &ScopedActorKey, registered_type: Option<String>) {
        let mut index = self.actor_type_index.write().await;
        remove_from_type_index(&mut index, key, registered_type);
    }

    /// Detaches the actor from its parent's children list. Its own children stay listed until
    /// each of them unregisters.
    async fn remove_from_hierarchy(&self, key: &ScopedActorKey) {
        let parent = self.child_to_parent.write().await.remove(key);
        let mut parent_to_children = self.parent_to_children.write().await;
        if let Some(parent) = parent {
            let parent_key = ScopedActorKey::for_tenant(&key.tenant_id, &parent);
            if let Some(children) = parent_to_children.get_mut(&parent_key) {
                children.retain(|child| child != &key.actor_id);
                if children.is_empty() {
                    parent_to_children.remove(&parent_key);
                }
            }
        }
    }
}

/// Whether two senders are the same registered instance (data pointers compare; vtables may be
/// duplicated across codegen units).
pub(super) fn same_sender(a: &Arc<dyn MessageSender>, b: &Arc<dyn MessageSender>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// Removes `key` from its list of the type index, under the type it was registered with (and the
/// type in its id).
fn remove_from_type_index(
    index: &mut std::collections::HashMap<(String, String, String), indexmap::IndexSet<ActorId>>,
    key: &ScopedActorKey,
    registered_type: Option<String>,
) {
    let id_type = key.actor_id.actor_type().to_string();
    for actor_type in registered_type.into_iter().chain(std::iter::once(id_type)) {
        let index_key = (key.tenant_id.clone(), key.namespace.clone(), actor_type);
        if let Some(actor_ids) = index.get_mut(&index_key) {
            actor_ids.swap_remove(&key.actor_id);
            if actor_ids.is_empty() {
                index.remove(&index_key);
            }
        }
    }
}
