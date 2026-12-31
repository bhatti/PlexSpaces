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

//! Metadata store behind the virtual actor manager.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use dashmap::DashMap;
use plexspaces_proto::common::v1::Message;
use tokio::sync::RwLock;

use super::types::{
    InstanceKey, InstanceRecord, SharedPool, SpecPool, TypeKey, VirtualActorDefinitionKey, VirtualActorMetadata,
};
use crate::ActorId;
use plexspaces_common::{RequestContext, DEFAULT_IDLE_TIMEOUT_SECONDS};

/// A message queued for an instance that is activating, with its caller's context and the
/// unique `slot` its [`QueuedMessage`](super::activation::QueuedMessage) handle withdraws it by
/// (message ids may be empty or repeated, so they cannot identify the entry).
pub(super) struct PendingMessage {
    pub(super) slot: u64,
    pub(super) message: Message,
    pub(super) ctx: RequestContext,
}

/// Messages queued for the instances that are activating. Shared with the
/// [`QueuedMessage`](super::activation::QueuedMessage) handles, which withdraw their message
/// when dropped, so it is a synchronous lock that is never held across an await.
pub(super) type PendingActivations = Arc<Mutex<HashMap<InstanceKey, Vec<PendingMessage>>>>;

/// Time of the last access of an active instance, in milliseconds since the Unix epoch.
/// Atomic, so the delivery path refreshes it without taking a write lock.
pub(super) type AccessStamp = Arc<AtomicU64>;

/// An active instance as the LRU tracking holds it.
pub(super) struct TrackedInstance {
    /// Last access, refreshed by deliveries.
    pub(super) stamp: AccessStamp,
    /// Whether eviction may stop it (lazy strategy), read once at activation so the scan at a
    /// full pool needs no metadata lookup per instance.
    pub(super) evictable: bool,
}

/// State of the virtual actor manager. Every map is keyed by tenant, so one tenant's
/// registrations, queued messages and LRU tracking are invisible to every other tenant.
pub(super) struct VirtualActorRegistry {
    /// Per-instance record: shared spec, instance-name flag, lifecycle facet.
    pub(super) instances: RwLock<HashMap<InstanceKey, InstanceRecord>>,
    /// Specs shared between the instances of a type.
    pub(super) spec_pool: SpecPool,
    /// Virtual actor facet configs shared between the instances of a type.
    pub(super) facet_config_pool: SharedPool<serde_json::Value>,
    /// Messages queued while an instance activates, with the caller context of each.
    pub(super) pending_activations: PendingActivations,
    /// Source of the unique slots of queued messages.
    pub(super) next_pending_slot: AtomicU64,
    /// Instances with a running task that hands queued mail to their next incarnation (see
    /// `successor`); at most one task per instance.
    pub(super) successor_drains: Mutex<HashSet<InstanceKey>>,
    /// Type-level definitions registered by actor type.
    pub(super) types: RwLock<HashMap<TypeKey, VirtualActorMetadata>>,
    /// Declaration-scoped definitions registered by child name.
    pub(super) named_definitions: RwLock<HashMap<VirtualActorDefinitionKey, VirtualActorMetadata>>,
    /// Child name -> actor type (behavior class).
    pub(super) name_to_actor_type: RwLock<HashMap<VirtualActorDefinitionKey, String>>,
    /// Actor types that are virtual through a named definition only (O(1) `is_virtual`).
    pub(super) named_actor_types: RwLock<HashSet<TypeKey>>,
    /// Active instances per type with their access stamps, for LRU eviction. Keyed by actor id,
    /// so tracking and untracking an instance are O(1) however many share the type.
    pub(super) active_instances_by_type: Mutex<HashMap<TypeKey, HashMap<ActorId, TrackedInstance>>>,
    /// The same access stamps by instance, so a delivery refreshes its stamp with one lookup.
    pub(super) access_stamps: DashMap<InstanceKey, AccessStamp>,
    /// Lower bound of the idle timeout of every registered instance, in milliseconds: the
    /// default timeout, lowered by each registration with a shorter one. It only ever shrinks,
    /// which keeps it a safe bound (the passivation scan skips instances younger than it).
    pub(super) shortest_idle_timeout_ms: AtomicU64,
}

impl VirtualActorRegistry {
    pub(super) fn new() -> Self {
        Self {
            instances: RwLock::new(HashMap::new()),
            spec_pool: SpecPool::default(),
            facet_config_pool: SharedPool::default(),
            pending_activations: Arc::default(),
            next_pending_slot: AtomicU64::new(0),
            successor_drains: Mutex::new(HashSet::new()),
            types: RwLock::new(HashMap::new()),
            named_definitions: RwLock::new(HashMap::new()),
            name_to_actor_type: RwLock::new(HashMap::new()),
            named_actor_types: RwLock::new(HashSet::new()),
            active_instances_by_type: Mutex::new(HashMap::new()),
            access_stamps: DashMap::new(),
            shortest_idle_timeout_ms: AtomicU64::new(DEFAULT_IDLE_TIMEOUT_SECONDS * 1_000),
        }
    }
}
