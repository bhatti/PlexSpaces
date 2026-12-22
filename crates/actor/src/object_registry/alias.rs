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

//! Alias-based placement: cached alias lookup and unique-alias registration.
//!
//! An alias is the identity-based placement key of an object (for example
//! `{actor_type}:{name}:{namespace}:{tenant_id}`), used for duplicate-spawn guards.

use super::error::ObjectRegistryError;
use super::metrics::{observe_with, Operation, Outcome};
use super::registry::ObjectRegistryImpl;
use crate::RegisterResult;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tokio::time::Instant;
use tracing::instrument;

/// Cache key: tenant, namespace and alias, so a cached registration is never served across
/// tenants. A tuple keeps the key injective whatever characters the names contain.
pub(super) type AliasKey = (String, String, String);

struct CacheEntry {
    value: Option<ObjectRegistration>,
    inserted: Instant,
    /// Generation of the insertion; queue entries of an older generation are stale.
    generation: u64,
}

/// Bounded cache with a per-entry TTL; evicts the oldest insertion when full.
///
/// Entries may hold `None` so repeated misses are answered without a repository round-trip.
///
/// Reads take `&self` (a shared lock suffices): an expired entry is simply not returned and is
/// replaced or evicted by the next write. Removal and refresh are O(1): they update the map
/// entry and leave a stale marker in the eviction queue, which eviction skips. Writes compact
/// the queue once stale markers pile up past twice the capacity, so the queue stays bounded
/// and every operation is amortized O(1).
pub(super) struct AliasLruCache {
    capacity: usize,
    ttl: Duration,
    next_generation: u64,
    /// Count of removals so far; a fill that started before a removal is stale (see `epoch`).
    removals: u64,
    map: HashMap<AliasKey, CacheEntry>,
    /// Insertion order, oldest first; entries whose generation no longer matches the map are
    /// stale.
    queue: VecDeque<(AliasKey, u64)>,
}

impl AliasLruCache {
    pub(super) fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            next_generation: 0,
            removals: 0,
            map: HashMap::with_capacity(capacity),
            queue: VecDeque::with_capacity(capacity),
        }
    }

    /// Returns the cached value (`Some(None)` for a cached miss) while it is within its TTL.
    pub(super) fn get(&self, key: &AliasKey) -> Option<Option<ObjectRegistration>> {
        self.map
            .get(key)
            .filter(|entry| entry.inserted.elapsed() < self.ttl)
            .map(|entry| entry.value.clone())
    }

    /// The removal epoch to take before reading the repository for a fill. A removal bumps it,
    /// so [`Self::insert_if_unchanged`] can tell that the data it read may predate the removal.
    /// One counter for all keys keeps memory bounded; the price is that an unrelated removal
    /// only costs a skipped fill, never a wrong answer.
    pub(super) fn epoch(&self) -> u64 {
        self.removals
    }

    /// Inserts the result of a repository read that began at `epoch`, unless a removal
    /// happened since: the read may have missed the write that caused it.
    pub(super) fn insert_if_unchanged(
        &mut self,
        key: AliasKey,
        value: Option<ObjectRegistration>,
        epoch: u64,
    ) {
        if self.removals == epoch {
            self.insert(key, value);
        }
    }

    pub(super) fn insert(&mut self, key: AliasKey, value: Option<ObjectRegistration>) {
        if !self.map.contains_key(&key) {
            self.make_room();
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        self.queue.push_back((key.clone(), generation));
        self.map.insert(
            key,
            CacheEntry {
                value,
                inserted: Instant::now(),
                generation,
            },
        );
        self.compact_stale_markers();
    }

    pub(super) fn remove(&mut self, key: &AliasKey) {
        self.removals += 1;
        self.map.remove(key);
        self.compact_stale_markers();
    }

    /// Drops the stale markers of the eviction queue once they outnumber what the capacity
    /// justifies. Each compaction is paid for by the `capacity` writes since the last one.
    fn compact_stale_markers(&mut self) {
        if self.queue.len() > self.capacity.max(1) * 2 {
            let map = &self.map;
            self.queue.retain(|(key, generation)| {
                map.get(key).is_some_and(|e| e.generation == *generation)
            });
        }
    }

    /// Evicts the oldest live entries until one more fits.
    fn make_room(&mut self) {
        while self.map.len() >= self.capacity {
            let Some((key, generation)) = self.queue.pop_front() else {
                return;
            };
            if self
                .map
                .get(&key)
                .is_some_and(|e| e.generation == generation)
            {
                self.map.remove(&key);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    pub(super) fn queued(&self) -> usize {
        self.queue.len()
    }
}

fn cache_key(ctx: &RequestContext, alias: &str) -> AliasKey {
    (
        ctx.tenant_id().to_string(),
        ctx.namespace().to_string(),
        alias.to_string(),
    )
}

impl ObjectRegistryImpl {
    /// Drops the cached entry for `alias`; a no-op for an empty alias.
    pub(super) async fn evict_alias(&self, ctx: &RequestContext, alias: &str) {
        if !alias.is_empty() {
            self.alias_cache
                .write()
                .await
                .remove(&cache_key(ctx, alias));
        }
    }

    /// Looks up an object by alias.
    ///
    /// The alias cache (`ALIAS_CACHE_TTL`) only remembers who holds an alias (or that nobody
    /// does); a cached holder is read again by its key, so the registration returned always
    /// carries its current health. Health changes through heartbeats, failures, explicit
    /// updates and node-death cascades therefore need no cache invalidation.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), alias = %alias))]
    pub async fn lookup_by_alias(
        &self,
        ctx: &RequestContext,
        alias: &str,
    ) -> Result<Option<ObjectRegistration>, ObjectRegistryError> {
        observe_with(
            ctx,
            Operation::LookupByAlias,
            |found| found.as_ref().map_or(Outcome::NotFound, |_| Outcome::Ok),
            async {
                let key = cache_key(ctx, alias);
                let cached = self.alias_cache.read().await.get(&key);
                match cached {
                    Some(None) => return Ok(None),
                    Some(Some(holder)) => {
                        if let Some(live) = self.read_alias_holder(ctx, alias, &holder).await? {
                            return Ok(Some(live));
                        }
                        // The holder is gone or has another alias now.
                        self.evict_alias(ctx, alias).await;
                    }
                    None => {}
                }
                let epoch = self.alias_cache.read().await.epoch();
                let found = self.repository.get_by_alias(ctx, alias).await?;
                // An eviction since the read began means the repository changed under it: the
                // answer is still returned, but not cached over the eviction.
                self.alias_cache
                    .write()
                    .await
                    .insert_if_unchanged(key, found.clone(), epoch);
                Ok(found)
            },
        )
        .await
    }

    /// The current registration of the cached `holder` of `alias`, `None` when it was deleted
    /// or no longer carries the alias.
    async fn read_alias_holder(
        &self,
        ctx: &RequestContext,
        alias: &str,
        holder: &ObjectRegistration,
    ) -> Result<Option<ObjectRegistration>, ObjectRegistryError> {
        let object_type =
            ObjectType::try_from(holder.object_type).unwrap_or(ObjectType::ObjectTypeUnspecified);
        Ok(self
            .repository
            .get(ctx, object_type, &holder.object_id)
            .await?
            .filter(|live| live.alias == alias))
    }

    /// Registers an object, optionally refusing when an active instance already holds its
    /// alias (Orleans grain-directory pattern).
    ///
    /// With `enforce_unique`, a HEALTHY, DEGRADED, STARTING or UNKNOWN (not yet classified)
    /// holder yields [`RegisterResult::AlreadyExists`]; a DEAD or STOPPING holder is stale, so
    /// it is removed and replaced. The alias is claimed atomically by the repository: when two
    /// registrations race for it, exactly one is stored and the other reports the winner.
    #[instrument(skip(self, ctx, registration), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %registration.object_id))]
    pub async fn register_with_unique_alias(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
        enforce_unique: bool,
    ) -> Result<RegisterResult, ObjectRegistryError> {
        observe_with(
            ctx,
            Operation::RegisterUniqueAlias,
            |result| match result {
                RegisterResult::Registered => Outcome::Ok,
                RegisterResult::AlreadyExists { .. } => Outcome::Conflict,
            },
            async {
                if !enforce_unique {
                    self.store_registration(ctx, registration).await?;
                    return Ok(RegisterResult::Registered);
                }
                // A stale holder is removed by the claim check; a live one is reported. If the
                // store still loses the race for the alias, the winner is reported the same way.
                for _ in 0..2 {
                    if let Some(conflict) = self.claim_alias(ctx, &registration.alias).await? {
                        return Ok(conflict);
                    }
                    match self.store_registration(ctx, registration.clone()).await {
                        Ok(()) => return Ok(RegisterResult::Registered),
                        Err(ObjectRegistryError::ObjectAlreadyRegistered(_)) => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(ObjectRegistryError::ObjectAlreadyRegistered(
                    registration.alias,
                ))
            },
        )
        .await
    }

    /// Checks who holds `alias`: an active holder is returned as `AlreadyExists`; a stale
    /// holder is deleted so the alias can be reused.
    async fn claim_alias(
        &self,
        ctx: &RequestContext,
        alias: &str,
    ) -> Result<Option<RegisterResult>, ObjectRegistryError> {
        if alias.is_empty() {
            return Ok(None);
        }
        // Read through to the repository: a cached answer could be up to the TTL old, and this
        // check decides whether a second instance may start.
        let Some(existing) = self.repository.get_by_alias(ctx, alias).await? else {
            self.evict_alias(ctx, alias).await;
            return Ok(None);
        };
        let status = HealthStatus::try_from(existing.health_status)
            .unwrap_or(HealthStatus::HealthStatusUnknown);
        match status {
            HealthStatus::HealthStatusHealthy
            | HealthStatus::HealthStatusDegraded
            | HealthStatus::HealthStatusStarting
            | HealthStatus::HealthStatusUnknown => Ok(Some(RegisterResult::AlreadyExists {
                grpc_address: existing.grpc_address,
                object_id: existing.object_id,
            })),
            _ => {
                let object_type = ObjectType::try_from(existing.object_type)
                    .unwrap_or(ObjectType::ObjectTypeUnspecified);
                self.repository
                    .delete(ctx, object_type, &existing.object_id)
                    .await?;
                self.evict_alias(ctx, alias).await;
                Ok(None)
            }
        }
    }
}
