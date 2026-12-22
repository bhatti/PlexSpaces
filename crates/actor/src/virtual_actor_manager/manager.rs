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

//! The virtual actor manager: owner of virtual actor metadata, activation and LRU state.

use std::sync::Arc;

use dashmap::DashMap;
use plexspaces_common::{from_config_str, ActivationStrategy, Clock, ServiceNameExt};
use tokio::sync::RwLock;

use super::activation_guard::{ActivationAttempt, ActivationGuard, ActivationSignal};
use super::registry::VirtualActorRegistry;
use super::types::{InstanceKey, VirtualActorDefinitionKey};
use crate::ActorId;
use crate::{ActorRegistry, RequestContext};

/// Metadata owner for virtual actors: registrations, queued messages, activation guard and LRU
/// state.
///
/// Every operation takes the caller's `RequestContext` and only sees that tenant's
/// registrations. Spawning and stopping actors is done by the actor factory, which the manager
/// calls (eviction, passivation) or which calls the manager (activation).
///
/// # Examples
/// ```no_run
/// use std::sync::Arc;
/// use plexspaces_actor::{ActorRegistry, VirtualActorManager};
/// use plexspaces_common::SystemClock;
///
/// # fn demo(actor_registry: Arc<ActorRegistry>) {
/// let manager = VirtualActorManager::new(actor_registry, Arc::new(SystemClock));
/// # }
/// ```
pub struct VirtualActorManager {
    pub(super) registry: VirtualActorRegistry,
    pub(super) actor_registry: Arc<ActorRegistry>,
    /// Time source of access stamps and of the idle check; injected so tests move it instead
    /// of waiting.
    pub(super) clock: Arc<dyn Clock>,
    /// Most active instances per actor type before LRU eviction starts.
    pub(super) max_pool_per_actor_type: Arc<RwLock<u32>>,
    /// Single-flight activation: the first caller for an instance holds the guard, later
    /// callers wait on its signal instead of activating again (thundering herd).
    pub(super) activation_in_flight: Arc<DashMap<InstanceKey, Arc<ActivationSignal>>>,
}

impl VirtualActorManager {
    pub(super) fn definition_key(
        tenant_id: &str,
        namespace: &str,
        name: &str,
    ) -> VirtualActorDefinitionKey {
        VirtualActorDefinitionKey {
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            name: name.to_string(),
        }
    }

    /// Derive the activation strategy from a canonical keyed facet config JSON value.
    pub fn activation_strategy_from_facet_config(
        facet_config: &serde_json::Value,
    ) -> ActivationStrategy {
        facet_config
            .get("virtual_actor")
            .and_then(|config| config.get("activation_strategy"))
            .and_then(serde_json::Value::as_str)
            .map(from_config_str)
            .unwrap_or(ActivationStrategy::ActivationStrategyLazy)
    }

    /// Creates a manager that reads actor liveness from `actor_registry` and the time from
    /// `clock`.
    pub fn new(actor_registry: Arc<ActorRegistry>, clock: Arc<dyn Clock>) -> Self {
        use plexspaces_common::virtual_actor_config::DEFAULT_MAX_POOL_PER_ACTOR_TYPE;
        Self {
            registry: VirtualActorRegistry::new(),
            actor_registry,
            clock,
            max_pool_per_actor_type: Arc::new(RwLock::new(DEFAULT_MAX_POOL_PER_ACTOR_TYPE)),
            activation_in_flight: Arc::new(DashMap::new()),
        }
    }

    /// Sets the maximum number of active instances per actor type before LRU eviction.
    pub async fn set_max_pool_per_actor_type(&self, max_pool: u32) {
        let mut pool_size = self.max_pool_per_actor_type.write().await;
        *pool_size = max_pool;
    }

    /// Returns the maximum number of active instances per actor type.
    pub async fn get_max_pool_per_actor_type(&self) -> u32 {
        let pool_size = self.max_pool_per_actor_type.read().await;
        *pool_size
    }

    /// Tries to become the single activator of `actor_id` in the tenant of `ctx`.
    ///
    /// The winner receives a guard that releases the activation on drop, on every exit path
    /// including errors and cancellation. Every other caller receives a wait handle for the
    /// winner's activation.
    pub fn try_acquire_activation(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> ActivationAttempt {
        use dashmap::mapref::entry::Entry;
        let key = InstanceKey::new(ctx, actor_id);
        match self.activation_in_flight.entry(key.clone()) {
            Entry::Vacant(entry) => {
                let signal = Arc::new(ActivationSignal::new());
                entry.insert(Arc::clone(&signal));
                ActivationAttempt::Winner(ActivationGuard::new(
                    Arc::clone(&self.activation_in_flight),
                    key,
                    signal,
                ))
            }
            Entry::Occupied(entry) => {
                ActivationAttempt::InFlight(super::activation_guard::ActivationWait::new(
                    Arc::clone(entry.get()),
                    actor_id.to_string(),
                ))
            }
        }
    }
}

impl crate::Service for VirtualActorManager {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameVirtualActorManager
            .as_str()
            .to_string()
    }
}
