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

//! Passivation: LRU eviction and active-instance tracking.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use plexspaces_common::{
    ActivationStrategy, Clock, RequestContext, RequestContextExt, DEFAULT_IDLE_TIMEOUT_SECONDS,
};

use tokio::task::JoinSet;

use super::registry::AccessStamp;

use super::activation::lock;
use super::activation_guard::{ActivationAttempt, ActivationGuard};
use super::manager::VirtualActorManager;
use super::types::{ActiveInstance, InstanceKey, InstanceKeyParts, InstanceKeyRef, TypeKey};
use crate::ActorId;

/// Most idle instances one passivation pass stops at the same time. A stop can take up to the
/// longest graceful stop, so the pass must not run them one after the other, and a node with
/// many idle actors must not start thousands of stops at once.
const PASSIVATION_CONCURRENCY: usize = 16;

impl VirtualActorManager {
    /// Evicts least recently used actors when the pool of `actor_id`'s type (within the
    /// tenant of `ctx`) is at `max_pool_per_actor_type`.
    ///
    /// `actor_factory` stops the evicted actors; with `None` they are only dropped from
    /// tracking (bookkeeping-only callers). Returns the evicted ids for logging.
    pub async fn evict_lru_if_needed(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_factory: Option<&dyn crate::ActorFactory>,
    ) -> Vec<ActorId> {
        let type_key = self.tracked_type_key(ctx, actor_id).await;
        let max_pool = self.get_max_pool_per_actor_type().await as usize;
        // The tracked count bounds the evictable count, so below the limit nothing is cloned or
        // scanned: activation cost stays flat however many instances of the type are active.
        if self.tracked_count(&type_key) < max_pool {
            return Vec::new();
        }
        let mut candidates = self.evictable_instances(&type_key).await;
        if candidates.len() < max_pool {
            return Vec::new();
        }

        let evicted = select_lru_victims(&mut candidates, max_pool);
        // A victim whose activation is in flight is skipped; the guard is also what keeps a
        // concurrent caller from activating a victim while it is being stopped.
        let guarded = self.guard_victims(&type_key, &evicted);
        self.untrack(&type_key, guarded.iter().map(|(id, _)| id));

        let victims: Vec<ActorId> = guarded.iter().map(|(id, _)| id.clone()).collect();
        self.suspend_victims(&type_key, guarded, actor_factory)
            .await;
        victims
    }

    /// The clock's reading in the unit of access stamps. A reading before the epoch maps to 0
    /// instead of wrapping.
    pub(super) fn stamp_now(&self) -> u64 {
        stamp_of(self.clock.as_ref())
    }

    /// A handle that refreshes the access stamp of an instance, for the actor's own message
    /// loop to touch on every message it handles.
    ///
    /// The stamp is created at the current time if the instance has none yet (the loop starts
    /// before activation is recorded), so the instance never looks idle since the epoch.
    /// [`Self::mark_activated`] reuses the same stamp.
    pub fn access_handle(&self, ctx: &RequestContext, actor_id: &ActorId) -> AccessHandle {
        let stamp = Arc::clone(
            &*self
                .registry
                .access_stamps
                .entry(InstanceKey::new(ctx, actor_id))
                .or_insert_with(|| Arc::new(AtomicU64::new(self.stamp_now()))),
        );
        AccessHandle {
            stamp,
            clock: Arc::clone(&self.clock),
        }
    }

    /// Returns the tenant scope and id of every tracked instance that has been idle for at
    /// least its idle timeout, for the node's periodic passivation pass.
    ///
    /// Only instances with an access stamp (set when they were activated, whether lazily,
    /// eagerly or by prewarm, and refreshed on every delivery) can be idle.
    pub async fn idle_actors_to_deactivate(&self) -> Vec<(RequestContext, ActorId)> {
        // The stamp alone rules out most instances: one younger than the shortest idle timeout
        // of any registration cannot be idle, so only the others pay for a key clone and the
        // facet read of the exact check. The snapshot comes first because that read must not
        // run under a map guard.
        let now = self.stamp_now();
        let shortest = self
            .registry
            .shortest_idle_timeout_ms
            .load(Ordering::Relaxed);
        let candidates: Vec<InstanceKey> = self
            .registry
            .access_stamps
            .iter()
            .filter(|entry| now.saturating_sub(entry.value().load(Ordering::Relaxed)) >= shortest)
            .map(|entry| entry.key().clone())
            .collect();
        let mut idle = Vec::new();
        for key in candidates {
            let ctx = scope_context(&key.tenant_id, key.actor_id.namespace());
            if self.is_idle(&ctx, &key.actor_id).await {
                idle.push((ctx, key.actor_id));
            }
        }
        idle
    }

    /// Passivates every idle instance by stopping it through `actor_factory`, each in its own
    /// tenant scope, and returns the ones stopped (in completion order).
    ///
    /// At most `PASSIVATION_CONCURRENCY` instances stop at the same time, so one stuck stop
    /// delays neither the others nor, because dropping the returned future abandons the
    /// stops still running, the node's shutdown. An instance whose activation is in flight is
    /// skipped, and idleness is checked again once the activation guard is held, so a delivery
    /// that refreshed the stamp since the scan keeps its actor. A failed stop is logged and
    /// retried by the next pass.
    pub async fn run_passivation_pass(
        self: &Arc<Self>,
        actor_factory: &Arc<dyn crate::ActorFactory>,
    ) -> Vec<ActorId> {
        let mut idle = self.idle_actors_to_deactivate().await.into_iter();
        let mut stopping = JoinSet::new();
        let mut passivated = Vec::new();
        loop {
            while stopping.len() < PASSIVATION_CONCURRENCY {
                let Some((ctx, actor_id)) = idle.next() else {
                    break;
                };
                let (manager, factory) = (Arc::clone(self), Arc::clone(actor_factory));
                stopping.spawn(async move {
                    manager
                        .passivate_if_idle(&ctx, actor_id, factory.as_ref())
                        .await
                });
            }
            match stopping.join_next().await {
                Some(Ok(Some(actor_id))) => passivated.push(actor_id),
                Some(Ok(None)) => {}
                Some(Err(error)) => tracing::warn!(error = %error, "A passivation task failed"),
                None => return passivated,
            }
        }
    }

    /// Stops `actor_id` if it is still idle and not being activated; `None` when it was left
    /// alone or its stop failed.
    ///
    /// The activation guard only covers the check: it is released before the stop because the
    /// stop takes the guard itself (see `ActorFactoryImpl::stop_actor`), which keeps a new
    /// incarnation from being activated while the old one is torn down. A delivery between the
    /// two is harmless: the stop drains the mail already queued and later mail re-activates the
    /// actor.
    async fn passivate_if_idle(
        &self,
        ctx: &RequestContext,
        actor_id: ActorId,
        actor_factory: &dyn crate::ActorFactory,
    ) -> Option<ActorId> {
        let ActivationAttempt::Winner(guard) = self.try_acquire_activation(ctx, &actor_id) else {
            return None;
        };
        if !self.is_idle(ctx, &actor_id).await {
            return None;
        }
        // The incarnation being stopped: a new one activated meanwhile has its own stamp and
        // must stay tracked.
        let stopped_stamp = self.access_stamp(ctx, &actor_id);
        drop(guard);
        match actor_factory.stop_actor(ctx, &actor_id).await {
            Ok(()) => {
                self.untrack_incarnation(ctx, &actor_id, stopped_stamp.as_ref())
                    .await;
                Some(actor_id)
            }
            Err(plexspaces_service_traits::ActorFactoryError::NotFound(_)) => {
                // The instance is already gone (its owner stopped it, for example a shard
                // group that was deleted): nothing is left to stop, but the manager still
                // tracks it. Dropping the entry ends the retry every pass would otherwise make
                // forever, and the actor was not passivated by this pass.
                self.untrack_incarnation(ctx, &actor_id, stopped_stamp.as_ref())
                    .await;
                tracing::debug!(
                    actor_id = %actor_id,
                    tenant_id = %ctx.tenant_id(),
                    "Idle virtual actor was already stopped; no longer tracked"
                );
                None
            }
            Err(error) => {
                tracing::warn!(
                    actor_id = %actor_id,
                    tenant_id = %ctx.tenant_id(),
                    error = %error,
                    "Failed to deactivate idle virtual actor"
                );
                None
            }
        }
    }

    /// Whether the tracked instance was last accessed at least its idle timeout ago. An
    /// untracked instance is not idle, and a clock that moved backwards counts as no idle time.
    async fn is_idle(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        let key = InstanceKeyRef::new(ctx, actor_id);
        let Some(last_access) = self
            .registry
            .access_stamps
            .get(&key as &dyn InstanceKeyParts)
            .map(|stamp| stamp.load(Ordering::Relaxed))
        else {
            return false;
        };
        let idle_for = self.stamp_now().saturating_sub(last_access);
        idle_for >= self.idle_timeout_ms(ctx, actor_id).await
    }

    /// Idle timeout of an instance in milliseconds: the one in its facet config, else the
    /// default.
    async fn idle_timeout_ms(&self, ctx: &RequestContext, actor_id: &ActorId) -> u64 {
        let facet = self
            .registry
            .instances
            .read()
            .await
            .get(&InstanceKey::new(ctx, actor_id))
            .and_then(|metadata| metadata.facet.clone());
        let timeout = match facet {
            Some(facet) => facet.read().await.get_lifecycle_state().await.idle_timeout,
            None => Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECONDS),
        };
        u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
    }

    /// The access stamp of a tracked instance: it identifies the incarnation, and tests age it.
    pub(crate) fn access_stamp(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<std::sync::Arc<std::sync::atomic::AtomicU64>> {
        self.registry
            .access_stamps
            .get(&InstanceKey::new(ctx, actor_id))
            .map(|stamp| std::sync::Arc::clone(&*stamp))
    }

    /// Untracks the incarnation whose access stamp is `stopped`, unless the actor has been
    /// activated again since (a different stamp, or none because the stop's own teardown already
    /// untracked it): the new incarnation is not the one that was stopped. The stamp is removed
    /// only if it is still `stopped`, in one step.
    async fn untrack_incarnation(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        stopped: Option<&Arc<AtomicU64>>,
    ) {
        let Some(stopped) = stopped else {
            return;
        };
        let removed = self
            .registry
            .access_stamps
            .remove_if(&InstanceKey::new(ctx, actor_id), |_, current| {
                Arc::ptr_eq(current, stopped)
            });
        if removed.is_some() {
            self.drop_from_type_buckets(ctx, actor_id, Some(stopped));
        }
    }

    /// Removes an actor from active-instance tracking when it is deactivated.
    ///
    /// The access stamp goes first and unconditionally: the idle scan reads the stamps, so one
    /// left behind would make every pass try to stop an actor that is gone, forever. An actor
    /// without a stamp was never tracked, so nothing else is scanned for it. The instance is
    /// then dropped from whichever type bucket of its namespace holds it instead of from the one
    /// its metadata names now, because that metadata may have changed or vanished since the
    /// actor was tracked.
    pub async fn remove_from_active_tracking(&self, ctx: &RequestContext, actor_id: &ActorId) {
        let Some((_, stamp)) = self
            .registry
            .access_stamps
            .remove(&InstanceKey::new(ctx, actor_id))
        else {
            return;
        };
        self.drop_from_type_buckets(ctx, actor_id, Some(&stamp));
    }

    /// Drops `actor_id` from the type buckets of its namespace, when the bucket holds the given
    /// incarnation (`stamp`).
    fn drop_from_type_buckets(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        stamp: Option<&Arc<AtomicU64>>,
    ) {
        lock(&self.registry.active_instances_by_type).retain(|key, instances| {
            if key.tenant_id == ctx.tenant_id() && key.namespace == actor_id.namespace() {
                let same = match (instances.get(actor_id), stamp) {
                    (Some(held), Some(stamp)) => Arc::ptr_eq(held, stamp),
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if same {
                    instances.remove(actor_id);
                }
            }
            !instances.is_empty()
        });
    }

    /// Snapshot of the instances tracked for `type_key` with their current access times.
    fn tracked_instances(&self, type_key: &TypeKey) -> Vec<ActiveInstance> {
        lock(&self.registry.active_instances_by_type)
            .get(type_key)
            .into_iter()
            .flatten()
            .map(|(actor_id, stamp)| ActiveInstance {
                actor_id: actor_id.clone(),
                last_access: UNIX_EPOCH + Duration::from_millis(stamp.load(Ordering::Relaxed)),
            })
            .collect()
    }

    /// Drops `actor_ids` of `type_key` from tracking, with their access stamps.
    fn untrack<'a>(&self, type_key: &TypeKey, actor_ids: impl Iterator<Item = &'a ActorId>) {
        let ctx = scope_context(&type_key.tenant_id, &type_key.namespace);
        let mut by_type = lock(&self.registry.active_instances_by_type);
        let Some(instances) = by_type.get_mut(type_key) else {
            return;
        };
        for actor_id in actor_ids {
            instances.remove(actor_id);
            self.registry
                .access_stamps
                .remove(&InstanceKey::new(&ctx, actor_id));
        }
        if instances.is_empty() {
            by_type.remove(type_key);
        }
    }

    /// Number of instances tracked for `type_key`.
    fn tracked_count(&self, type_key: &TypeKey) -> usize {
        lock(&self.registry.active_instances_by_type)
            .get(type_key)
            .map_or(0, HashMap::len)
    }

    /// The tracked instances of a type that eviction may stop, with their access times.
    ///
    /// Eager and prewarm actors run until explicitly stopped, so they are not evictable; lazy
    /// (or unspecified) strategies are, and so are instances without metadata. Every stop path
    /// untracks its actor (`stop_actor`, the termination watcher), so tracking is trusted
    /// instead of re-reading each instance's liveness. One metadata read lock covers the whole
    /// scan.
    async fn evictable_instances(&self, type_key: &TypeKey) -> Vec<ActiveInstance> {
        let ctx = scope_context(&type_key.tenant_id, &type_key.namespace);
        let tracked = self.tracked_instances(type_key);
        let metadata = self.registry.instances.read().await;
        tracked
            .into_iter()
            .filter(|instance| {
                metadata
                    .get(&InstanceKey::new(&ctx, &instance.actor_id))
                    .is_none_or(|m| {
                        matches!(
                            m.activation_strategy(),
                            ActivationStrategy::ActivationStrategyLazy
                                | ActivationStrategy::ActivationStrategyUnspecified
                        )
                    })
            })
            .collect()
    }

    /// Takes the activation guard of every victim and returns the ones it won. A victim whose
    /// activation is already in flight is skipped, not raced, and stays tracked.
    ///
    /// The guard only covers the selection. Mail already queued for a victim is not dropped by
    /// the stop: the actor drains it first (up to the message drain timeout), refuses new mail
    /// while it does, and that mail is handed to the next incarnation (see
    /// [`Self::defer_to_successor`]).
    fn guard_victims(
        &self,
        type_key: &TypeKey,
        victims: &[ActorId],
    ) -> Vec<(ActorId, ActivationGuard)> {
        let ctx = scope_context(&type_key.tenant_id, &type_key.namespace);
        victims
            .iter()
            .filter_map(
                |actor_id| match self.try_acquire_activation(&ctx, actor_id) {
                    ActivationAttempt::Winner(guard) => Some((actor_id.clone(), guard)),
                    ActivationAttempt::InFlight(_) => None,
                },
            )
            .collect()
    }

    /// Stops the guarded victims.
    ///
    /// Virtual actors are always addressable, so metadata is never removed on eviction; the
    /// next activation re-spawns from the preserved spec. Without a factory the victims are
    /// only dropped from tracking. Each guard is released before its victim is stopped, because
    /// the stop takes the guard itself (see `ActorFactoryImpl::stop_actor`).
    async fn suspend_victims(
        &self,
        type_key: &TypeKey,
        guarded: Vec<(ActorId, ActivationGuard)>,
        actor_factory: Option<&dyn crate::ActorFactory>,
    ) {
        let Some(actor_factory) = actor_factory else {
            return;
        };
        // The victims belong to the evicted type's tenant, so the stop is scoped to it.
        let ctx = scope_context(&type_key.tenant_id, &type_key.namespace);
        for (actor_id, guard) in guarded {
            drop(guard);
            match actor_factory.stop_actor(&ctx, &actor_id).await {
                Ok(()) if tracing::enabled!(tracing::Level::DEBUG) => tracing::debug!(
                    actor_id = %actor_id,
                    "LRU-evicted virtual actor suspended (metadata preserved for reactivation)"
                ),
                Ok(()) => {}
                // The victim is already untracked, so a failed stop leaves it running until
                // its next activation or restart re-tracks it.
                Err(error) => tracing::warn!(
                    actor_id = %actor_id,
                    error = %error,
                    "Stopping an LRU-evicted virtual actor failed"
                ),
            }
        }
    }
}

/// The clock's reading in the unit of access stamps (a reading before the epoch maps to 0).
fn stamp_of(clock: &dyn Clock) -> u64 {
    u64::try_from(clock.now_ms()).unwrap_or(0)
}

/// Refreshes the access stamp of one virtual actor instance.
///
/// Every delivery path (mailbox, registry, remote) ends in the actor's message loop, so the loop
/// is the one place that sees all activity. It touches this handle per message at the cost of
/// one clock read and one atomic store: no lookup, lock or allocation.
#[derive(Clone)]
pub struct AccessHandle {
    stamp: AccessStamp,
    clock: Arc<dyn Clock>,
}

impl AccessHandle {
    /// Records activity now.
    pub fn touch(&self) {
        self.stamp
            .store(stamp_of(self.clock.as_ref()), Ordering::Relaxed);
    }
}

/// Request scope of an actor type's tenant and namespace.
fn scope_context(tenant_id: &str, namespace: &str) -> RequestContext {
    // tenant-source: the actor type's own tenant and namespace.
    RequestContext::new_without_auth(tenant_id.to_string(), namespace.to_string())
}

/// Picks the least recently used instances to evict so that one slot stays free for the actor
/// about to be activated. Sorts `candidates` oldest-first as a side effect.
pub(super) fn select_lru_victims(
    candidates: &mut [ActiveInstance],
    max_pool: usize,
) -> Vec<ActorId> {
    candidates.sort_by_key(|i| i.last_access);
    let to_evict = candidates.len().saturating_sub(max_pool.saturating_sub(1));
    candidates[..to_evict]
        .iter()
        .map(|i| i.actor_id.clone())
        .collect()
}
