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

//! The TTL cache of node registrations, and the lookups and duplicate-address reconciliation
//! that use it together with the SWIM member table.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use plexspaces_proto::node::v1::NodeRegistration;

use super::registry::NodeRegistry;
use crate::node_address::canonical_node_address_key;

/// Cached node registration with expiry
pub(super) struct CachedNodeRegistration {
    pub(super) registration: NodeRegistration,
    expires_at: Instant,
}

impl CachedNodeRegistration {
    pub(super) fn new(registration: NodeRegistration, ttl: Duration) -> Self {
        let now = Instant::now();
        Self {
            registration,
            expires_at: now + ttl,
        }
    }

    pub(super) fn is_expired(&self) -> bool {
        Instant::now() > self.expires_at
    }
}

impl NodeRegistry {
    /// Evict expired entries from cache
    pub(super) async fn evict_expired(&self) {
        let mut cache = self.cache.write().await;
        cache.retain(|_, entry| !entry.is_expired());
    }

    /// Get node from cache (if not expired)
    pub(super) async fn get_from_cache(&self, node_id: &str) -> Option<NodeRegistration> {
        let cache = self.cache.read().await;
        if let Some(entry) = cache.get(node_id) {
            if !entry.is_expired() {
                self.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Some(entry.registration.clone());
            }
        }
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Update cache with node registration
    pub(super) async fn update_cache(&self, node_id: &str, registration: NodeRegistration) {
        let mut cache = self.cache.write().await;
        cache.insert(
            node_id.to_string(),
            CachedNodeRegistration::new(registration, self.config.cache_ttl),
        );
    }

    /// Remove node from cache
    pub(super) async fn remove_from_cache(&self, node_id: &str) {
        let mut cache = self.cache.write().await;
        cache.remove(node_id);
    }

    pub(super) async fn lookup_cached_or_swim_by_address(
        &self,
        target: &str,
    ) -> Option<NodeRegistration> {
        let target_key = canonical_node_address_key(target);

        let mut best_match = self
            .swim
            .active_members()
            .await
            .into_iter()
            .filter(|member| Self::addresses_match(&member.address, &target_key))
            .map(|member| self.swim_member_to_node_registration(&member))
            .find(|registration| !Self::is_unknown_node_id(&registration.node_id));

        if best_match.is_none() {
            best_match = self
                .swim
                .active_members()
                .await
                .into_iter()
                .find(|member| Self::addresses_match(&member.address, &target_key))
                .map(|member| self.swim_member_to_node_registration(&member));
        }

        if best_match.is_some() {
            return best_match;
        }

        self.evict_expired().await;
        let cache = self.cache.read().await;
        let mut fallback = None;
        for entry in cache.values().filter(|entry| !entry.is_expired()) {
            if !Self::addresses_match(&entry.registration.node_address, &target_key) {
                continue;
            }
            if !Self::is_unknown_node_id(&entry.registration.node_id) {
                return Some(entry.registration.clone());
            }
            if fallback.is_none() {
                fallback = Some(entry.registration.clone());
            }
        }
        fallback
    }

    pub(super) async fn reconcile_local_registration_aliases(
        &self,
        registration: &NodeRegistration,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let target_key = canonical_node_address_key(&registration.node_address);

        let existing_swim = self.swim.active_members().await;
        for member in existing_swim {
            if member.node_id == registration.node_id
                || canonical_node_address_key(&member.address) != target_key
            {
                continue;
            }

            if !Self::replaces_placeholder(&member.node_id, &registration.node_id) {
                return Ok(false);
            }
            self.swim.remove_member_silently(&member.node_id).await;
            self.remove_from_cache(&member.node_id).await;
        }

        self.evict_expired().await;
        let cache_entries: Vec<NodeRegistration> = {
            let cache = self.cache.read().await;
            cache
                .values()
                .filter(|entry| !entry.is_expired())
                .map(|entry| entry.registration.clone())
                .collect()
        };
        for existing in cache_entries {
            if existing.node_id == registration.node_id
                || canonical_node_address_key(&existing.node_address) != target_key
            {
                continue;
            }

            if !Self::replaces_placeholder(&existing.node_id, &registration.node_id) {
                return Ok(false);
            }
            self.remove_from_cache(&existing.node_id).await;
        }

        Ok(true)
    }

    /// Whether a registration under `new_id` supersedes the entry `existing_id` that shares its
    /// address: only a concrete id replaces a placeholder. Two concrete ids on one address keep
    /// the existing node and silently drop the new registration.
    fn replaces_placeholder(existing_id: &str, new_id: &str) -> bool {
        Self::is_unknown_node_id(existing_id) && !Self::is_unknown_node_id(new_id)
    }
}
