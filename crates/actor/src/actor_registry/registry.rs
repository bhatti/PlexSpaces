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

//! Registry state, construction and dependency wiring.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use plexspaces_facet::FacetManager;
use tokio::sync::RwLock;

use crate::actor_context::ActorService;
use crate::pending_asks::PendingAsks;
use crate::Service;
use crate::{ActorFactory, ActorId, MessageSender, RequestContext, RequestContextExt, VirtualActorManager};
use plexspaces_common::ServiceNameExt;

/// Type index: (tenant_id, namespace, actor_type) mapped to the actor IDs of that type.
///
/// An indexed set, so adding, removing and picking an actor of a type are O(1) however many
/// actors share the type; the order of the ids carries no meaning.
pub(super) type ActorTypeIndex =
    Arc<RwLock<HashMap<(String, String, String), indexmap::IndexSet<ActorId>>>>;

/// ## Actor Data Storage
/// ActorRegistry is the single source of truth for all actor-related data:
/// - Local actor senders and instances
/// - Facets (for facet access)
/// - Virtual actor metadata
/// - Monitoring links
/// - Actor links
/// - Actor configurations
/// - Lifecycle event subscribers
pub struct ActorRegistry {
    /// Local actor senders keyed by tenant/namespace scope plus actor id.
    /// Virtual actors may be absent while passivated and are re-instantiated
    /// from VirtualActorManager metadata on demand.
    pub(super) actors: Arc<RwLock<HashMap<ScopedActorKey, Arc<dyn MessageSender>>>>,
    /// Current node ID
    pub(super) local_node_id: String,

    /// FacetManager for facet storage and management
    pub(super) facet_manager: Arc<FacetManager>,
    /// ActorFactory used to instantiate virtual actors and temporary senders.
    pub(super) actor_factory: Arc<RwLock<Option<Arc<dyn ActorFactory>>>>,
    /// VirtualActorManager is the source of truth for virtual actor metadata. A synchronous
    /// lock, because every local delivery reads it and no one holds it across an await.
    pub(super) virtual_actor_manager: Arc<std::sync::RwLock<Option<Arc<VirtualActorManager>>>>,
    /// Termination watchers of the started actors (see `termination_watch`).
    pub(super) watchers: super::termination_watch::WatcherTable,
    /// Routing metric handles per tenant and namespace.
    pub(super) scoped_metrics: super::metrics::ScopedMetrics,
    /// Where a registering actor's scope is admitted for the metrics service's own series.
    pub(super) metric_scope_admission: Arc<dyn crate::MetricScopeAdmission>,
    /// Object registry the teardown of an actor unregisters it from.
    pub(super) object_registry: Arc<dyn crate::actor_context::ObjectRegistry>,
    /// PendingAsks tracks in-flight local ask() correlations via oneshot channels.
    pub(super) pending_asks: Arc<PendingAsks>,
    /// Monitor and link state (see actor_monitor module).
    pub(super) actor_monitor: Arc<crate::actor_monitor::ActorMonitor>,
    /// Lifecycle event subscribers (observability backends like Prometheus, StatsD): bounded
    /// queues, each scoped to a tenant.
    pub(super) lifecycle_subscribers: super::lifecycle_events::LifecycleSubscribers,
    /// Actor configurations for resource-aware scheduling, keyed by actor scope.
    pub(super) actor_configs:
        Arc<RwLock<HashMap<ScopedActorKey, plexspaces_proto::v1::actor::ActorConfig>>>,
    /// Scope-aware registered actor inventory.
    ///
    /// This includes actors that are known to the system even when no live sender
    /// currently exists, such as passivated virtual actors retained for discovery.
    pub(super) registered_actor_entries: Arc<RwLock<HashSet<ScopedActorKey>>>,
    /// Per-tenant cap on the inventory above (see `quota`).
    pub(super) actor_quota: super::quota::TenantActorQuota,
    /// ActorService for routing messages to remote actors.
    /// Initialized with `LocalOnlyActorService`; replaced by `set_actor_service()` during
    /// node startup once a real service is available.  Always non-None so routing code
    /// never checks for an Optional.
    pub(super) actor_service: Arc<RwLock<Arc<dyn ActorService>>>,
    /// Dialable HTTP base (`http://listen_addr`) for remote `NotifyActorDown` when the
    /// supervisor is on another node. Set via [`Self::set_local_listen_addr`] during node startup.
    pub(super) local_listen_addr: Arc<RwLock<String>>,
    /// Efficient actor-type lookup: (tenant_id, namespace, actor_type) -> actor ids.
    /// Used for FaaS-style actor request routing to quickly find actors by type; maintained in
    /// sync with the actors map.
    pub(super) actor_type_index: ActorTypeIndex,
    /// Supervision hierarchy: parent -> children. A supervisor and its children always share
    /// one scope, so only the parent is scoped.
    pub(super) parent_to_children: Arc<RwLock<HashMap<ScopedActorKey, Vec<ActorId>>>>,

    /// Supervision hierarchy: child -> parent (quick parent lookup for cascading shutdown).
    pub(super) child_to_parent: Arc<RwLock<HashMap<ScopedActorKey, ActorId>>>,

    /// Actor pairs with a link or unlink in flight on this node (see `links_monitors`).
    pub(super) pairs_in_flight: super::links_monitors::PairsInFlight,
}

/// Registry key: an actor id scoped to its tenant.
///
/// The namespace is taken from the actor id, which is the namespace the actor was spawned
/// into, so a caller whose request namespace differs still resolves the same entry. Every
/// per-actor map and teardown uses this key, so tenants that run actors with the same id
/// never see or remove each other's state.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ScopedActorKey {
    pub(crate) tenant_id: String,
    pub(crate) namespace: String,
    pub(crate) actor_id: ActorId,
}

impl ScopedActorKey {
    /// Key of `actor_id` in the tenant of `ctx`.
    pub(crate) fn new(ctx: &RequestContext, actor_id: &ActorId) -> Self {
        Self::for_tenant(ctx.tenant_id(), actor_id)
    }

    /// Key of `actor_id` in `tenant_id`.
    pub(crate) fn for_tenant(tenant_id: &str, actor_id: &ActorId) -> Self {
        Self {
            tenant_id: tenant_id.to_string(),
            namespace: actor_id.namespace().to_string(),
            actor_id: actor_id.clone(),
        }
    }
}

/// Parameters for [`ActorRegistry::register_actor`].
pub struct ActorRegistrationParams {
    /// The actor's unique identifier.
    pub actor_id: ActorId,
    /// Message sender for the running actor.
    pub sender: Arc<dyn MessageSender>,
    /// Actor type string used for dashboard visibility and type-index lookups.
    pub actor_type: String,
    /// Optional resource configuration attached to this actor.
    pub config: Option<plexspaces_proto::v1::actor::ActorConfig>,
    /// Optional local runtime state handle (present only for locally running actors).
    pub instance: Option<Arc<dyn crate::actor_state_checker::ActorStateHandle>>,
    /// Optional OTP-style behavior kind for logging (GenServer, GenEvent, etc.).
    pub behavior_kind: Option<crate::BehaviorType>,
}

impl ActorRegistry {
    /// ## Arguments
    /// * `local_node_id` - ID of the local node
    /// * `object_registry` - registry the teardown of an actor unregisters it from; required at
    ///   construction so that termination cleanup cannot be forgotten
    /// * `metric_scope_admission` - receives the scope of every registering actor, so the
    ///   metrics service gives it its own series ([`crate::NoMetricScopes`] without one)
    ///
    /// ## Returns
    /// New ActorRegistry instance
    ///
    /// ## Example
    /// ```rust,no_run
    /// # use plexspaces_actor::{ActorRegistry, NoMetricScopes};
    /// # use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let clock = std::sync::Arc::new(plexspaces_common::clock::SystemClock);
    /// let repo = std::sync::Arc::new(SqliteObjectRegistryRepository::new(":memory:", clock).await?);
    /// let registry = ActorRegistry::new(
    ///     "node1".to_string(),
    ///     std::sync::Arc::new(ObjectRegistryImpl::new(repo)),
    ///     std::sync::Arc::new(NoMetricScopes),
    /// );
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(
        local_node_id: String,
        object_registry: Arc<dyn crate::actor_context::ObjectRegistry>,
        metric_scope_admission: Arc<dyn crate::MetricScopeAdmission>,
    ) -> Self {
        ActorRegistry {
            actors: Arc::new(RwLock::new(HashMap::new())),
            local_node_id,
            facet_manager: Arc::new(plexspaces_facet::FacetManager::new()),
            actor_monitor: Arc::new(crate::actor_monitor::ActorMonitor::new()),
            lifecycle_subscribers: Default::default(),
            actor_configs: Arc::new(RwLock::new(HashMap::new())),
            registered_actor_entries: Arc::new(RwLock::new(HashSet::new())),
            actor_quota: Default::default(),
            watchers: Default::default(),
            scoped_metrics: Default::default(),
            metric_scope_admission,
            pending_asks: Arc::new(PendingAsks::from_env()),
            actor_type_index: Arc::new(RwLock::new(HashMap::new())),
            parent_to_children: Arc::new(RwLock::new(HashMap::new())),
            child_to_parent: Arc::new(RwLock::new(HashMap::new())),
            pairs_in_flight: Default::default(),
            actor_factory: Arc::new(RwLock::new(None)),
            virtual_actor_manager: Arc::new(std::sync::RwLock::new(None)),
            object_registry,
            actor_service: Arc::new(RwLock::new(Arc::new(
                crate::actor_monitor::LocalOnlyActorService,
            ) as Arc<dyn ActorService>)),
            local_listen_addr: Arc::new(RwLock::new(String::new())),
        }
    }

    /// Sets the per-tenant actor caps; call before the first spawn. A registry built without it
    /// uses [`DEFAULT_MAX_ACTORS_PER_TENANT`](super::DEFAULT_MAX_ACTORS_PER_TENANT).
    #[must_use]
    pub fn with_actor_quota(mut self, limits: super::ActorQuotaLimits) -> Self {
        self.actor_quota = super::quota::TenantActorQuota::new(limits);
        self
    }

    /// Refuses, holding nothing, when starting actors with `actor_ids` would exceed the cap of
    /// the tenant of `ctx`; an id already in the inventory (a restart, the activation of a
    /// passivated virtual actor) counts as no new entry. A fast failure before any work starts:
    /// the enforcement is the admission in registration, which no path can skip.
    ///
    /// # Errors
    /// `LimitReached` (RESOURCE_EXHAUSTED, fixed text).
    pub async fn ensure_actor_capacity_for(
        &self,
        ctx: &RequestContext,
        actor_ids: &[ActorId],
    ) -> Result<(), super::ActorRegistryError> {
        let inventory = self.registered_actor_entries.read().await;
        let new_entries = actor_ids.iter().filter(|id| !inventory.contains(&ScopedActorKey::new(ctx, id))).count();
        self.actor_quota.check(ctx.tenant_id(), new_entries)
    }

    /// Like [`Self::ensure_actor_capacity_for`] for `new_actors` actors whose ids do not exist yet
    /// (the shards of a group).
    ///
    /// # Errors
    /// `LimitReached` (RESOURCE_EXHAUSTED, fixed text).
    pub fn ensure_actor_capacity(&self, ctx: &RequestContext, new_actors: usize) -> Result<(), super::ActorRegistryError> {
        self.actor_quota.check(ctx.tenant_id(), new_actors)
    }

    /// Sets the local node's public HTTP/gRPC listen base used in cross-node monitor RPCs.
    pub async fn set_local_listen_addr(&self, addr: String) {
        *self.local_listen_addr.write().await = addr;
    }

    /// Set the ActorFactory used to spawn new actors from spec.
    pub async fn set_actor_factory(&self, actor_factory: Arc<dyn ActorFactory>) {
        *self.actor_factory.write().await = Some(actor_factory);
    }

    /// Sets the VirtualActorManager used for metadata-driven activation.
    pub async fn set_virtual_actor_manager(&self, manager: Arc<VirtualActorManager>) {
        *self
            .virtual_actor_manager
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(manager);
    }

    /// The VirtualActorManager, if one was set.
    pub(super) fn virtual_manager(&self) -> Option<Arc<VirtualActorManager>> {
        self.virtual_actor_manager
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replaces the ActorService used to route messages to remote actors.
    /// Call this during node startup once the real service is available.
    pub async fn set_actor_service(&self, actor_service: Arc<dyn ActorService>) {
        *self.actor_service.write().await = actor_service;
    }

    /// HTTP base (`http://host:port`) used when peers must call back for supervision RPCs.
    pub async fn local_listen_base_url(&self) -> String {
        self.local_listen_addr.read().await.clone()
    }

    /// Get FacetManager
    pub fn facet_manager(&self) -> &Arc<FacetManager> {
        &self.facet_manager
    }

    /// Get local node ID
    pub fn local_node_id(&self) -> &str {
        &self.local_node_id
    }

    /// Get the ActorMonitor (monitor/link state owner).
    pub fn actor_monitor(&self) -> &Arc<crate::actor_monitor::ActorMonitor> {
        &self.actor_monitor
    }
}

// Implement Service trait for ActorRegistry
impl Service for ActorRegistry {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameActorRegistry
            .as_str()
            .to_string()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ActorStateChecker impl for ActorRegistry
// ─────────────────────────────────────────────────────────────────────────────

#[async_trait::async_trait]
impl plexspaces_service_traits::ActorStateChecker for ActorRegistry {
    async fn is_actor_state_active(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        ActorRegistry::is_actor_state_active(self, ctx, actor_id).await
    }
}
