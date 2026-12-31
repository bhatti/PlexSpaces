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

//! Activation bookkeeping: facets, queued messages and active tracking.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

use plexspaces_common::{ActivationStrategy, RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Message;
use tokio::sync::RwLock;

use super::manager::VirtualActorManager;
use super::registry::{PendingActivations, PendingMessage, TrackedInstance};
use super::types::{InstanceKey, TypeKey, VirtualActorError};
use crate::virtual_actor_lifecycle_facet::VirtualActorLifecycleFacet;
use crate::ActorId;

/// Most messages that may wait for one instance to activate.
pub const MAX_PENDING_MESSAGES_PER_INSTANCE: usize = 1_000;

/// A message waiting in an instance's activation queue; dropping it withdraws the message.
#[must_use = "dropping the handle withdraws the queued message"]
pub struct QueuedMessage {
    pending: PendingActivations,
    key: InstanceKey,
    /// Identifies this message's entry in the queue, whatever its (possibly empty or repeated) id.
    slot: u64,
}

impl Drop for QueuedMessage {
    fn drop(&mut self) {
        let mut pending = lock(&self.pending);
        if let Some(queue) = pending.get_mut(&self.key) {
            if let Some(position) = queue.iter().position(|entry| entry.slot == self.slot) {
                queue.remove(position);
            }
            if queue.is_empty() {
                pending.remove(&self.key);
            }
        }
    }
}

/// Locks `mutex`; the guarded maps hold no invariant a panic could break, so poisoning is
/// ignored.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl VirtualActorManager {
    /// Returns the lifecycle facet registered for `actor_id` in the tenant of `ctx`.
    ///
    /// Fails when the actor is not registered, or registered only at type level (no facet).
    pub async fn get_facet(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<Arc<RwLock<Box<dyn VirtualActorLifecycleFacet>>>, VirtualActorError> {
        let instances = self.registry.instances.read().await;
        let metadata = instances
            .get(&InstanceKey::new(ctx, actor_id))
            .ok_or_else(|| VirtualActorError::ActorNotFound(actor_id.to_string()))?;

        metadata.facet.clone().ok_or_else(|| {
            VirtualActorError::ActivationFailed(format!(
                "Virtual actor {} has no facet (type-level registration)",
                actor_id
            ))
        })
    }

    /// Queues a message for delivery once the actor is activated, retaining the caller context.
    ///
    /// The queue of an instance is bounded by [`MAX_PENDING_MESSAGES_PER_INSTANCE`]; a full
    /// queue is an error for the caller instead of unbounded growth. The returned handle
    /// withdraws the message when dropped, so a caller whose activation fails, or whose future
    /// is cancelled, leaves nothing behind; once the activation has delivered the message the
    /// withdrawal finds nothing to remove.
    pub fn queue_message(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<QueuedMessage, VirtualActorError> {
        let (key, slot) = self.push_pending(ctx, actor_id, message)?;
        Ok(QueuedMessage {
            pending: Arc::clone(&self.registry.pending_activations),
            key,
            slot,
        })
    }

    /// Appends `message` to the activation queue of the instance and returns the key and slot
    /// it was stored under; the queue bound of [`Self::queue_message`] applies.
    pub(super) fn push_pending(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<(InstanceKey, u64), VirtualActorError> {
        let key = InstanceKey::new(ctx, actor_id);
        let slot = self
            .registry
            .next_pending_slot
            .fetch_add(1, Ordering::Relaxed);
        let mut pending = lock(&self.registry.pending_activations);
        let queue = pending.entry(key.clone()).or_default();
        if queue.len() >= MAX_PENDING_MESSAGES_PER_INSTANCE {
            return Err(VirtualActorError::ActivationFailed(format!(
                "{} messages are already queued for actor {}; its activation is not completing",
                queue.len(),
                actor_id
            )));
        }
        queue.push(PendingMessage {
            slot,
            message,
            ctx: ctx.clone(),
        });
        drop(pending);
        Ok((key, slot))
    }

    /// Takes and clears the queued (message, caller context) pairs of an actor.
    pub fn take_pending_messages(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Vec<(Message, RequestContext)> {
        lock(&self.registry.pending_activations)
            .remove(&InstanceKey::new(ctx, actor_id))
            .unwrap_or_default()
            .into_iter()
            .map(|entry| (entry.message, entry.ctx))
            .collect()
    }

    /// Whether any message waits in the activation queue of the actor.
    pub(crate) fn has_pending_messages(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        lock(&self.registry.pending_activations).contains_key(&InstanceKey::new(ctx, actor_id))
    }

    /// Returns whether the actor is registered as virtual and currently runs (its message
    /// loop is in state `Active`).
    ///
    /// Virtual actors can be registered but not active; liveness is read from the
    /// `ActorRegistry`.
    pub async fn is_active(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        self.is_virtual(ctx, actor_id).await
            && self
                .actor_registry
                .is_actor_state_active(ctx, actor_id)
                .await
    }

    /// Marks a virtual actor as activated and records it for LRU tracking.
    pub async fn mark_activated(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), VirtualActorError> {
        if !self.is_virtual(ctx, actor_id).await {
            return Err(VirtualActorError::ActorNotFound(format!(
                "Actor {} is not virtual",
                actor_id
            )));
        }

        let (type_key, evictable) = self.tracking_of(ctx, actor_id).await;
        let stamp = Arc::clone(
            &*self
                .registry
                .access_stamps
                .entry(InstanceKey::new(ctx, actor_id))
                .or_default(),
        );
        stamp.store(self.stamp_now(), Ordering::Relaxed);
        lock(&self.registry.active_instances_by_type)
            .entry(type_key)
            .or_default()
            .insert(actor_id.clone(), TrackedInstance { stamp, evictable });
        Ok(())
    }

    /// LRU tracking key of an actor (the type recorded in its metadata, else the type in its id)
    /// and whether eviction may stop it: lazy or unspecified strategies and instances without
    /// metadata may be stopped; eager and prewarm actors run until explicitly stopped.
    pub(super) async fn tracking_of(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> (TypeKey, bool) {
        let instances = self.registry.instances.read().await;
        let (actor_type, evictable) = match instances.get(&InstanceKey::new(ctx, actor_id)) {
            Some(record) => (
                record.actor_type().to_string(),
                matches!(
                    record.activation_strategy(),
                    ActivationStrategy::ActivationStrategyLazy
                        | ActivationStrategy::ActivationStrategyUnspecified
                ),
            ),
            None => (actor_id.actor_type().to_string(), true),
        };
        (
            TypeKey::new(ctx.tenant_id(), actor_id.namespace(), &actor_type),
            evictable,
        )
    }
}
