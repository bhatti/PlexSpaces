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
use crate::{
    ActorFactory, ActorId, MessageSender, RequestContext, RequestContextExt, VirtualActorManager,
};
use plexspaces_common::ServiceNameExt;

/// Type index: (tenant_id, namespace, actor_type) mapped to the actor IDs of that type.
///
/// An indexed set, so adding, removing and picking an actor of a type are O(1) however many
/// actors share the type; the order of the ids carries no meaning.
pub(super) type ActorTypeIndex =
    Arc<RwLock<HashMap<(String, String, String), indexmap::IndexSet<ActorId>>>>;

/// The node's table of running actors and the entry point for sending messages to them.
///
/// It owns the actor senders, facets, links/monitors, supervision hierarchy, configs,
/// lifecycle subscribers and pending `ask` replies. Messages to local actors go straight to
/// the mailbox; messages to actors on other nodes go through the [`ActorService`].
///
/// Each map has its own lock. Never hold one map's lock while awaiting another subsystem.
///
/// # Examples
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
pub struct ActorRegistry {
    /// Live actor senders. Passivated virtual actors are absent and re-created on demand
    /// from `VirtualActorManager` metadata.
    pub(super) actors: Arc<RwLock<HashMap<ScopedActorKey, Arc<dyn MessageSender>>>>,
    /// This node's id.
    pub(super) local_node_id: String,

    /// Stores each actor's facets.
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
    /// In-flight local `ask()` calls, matched to replies by correlation id.
    pub(super) pending_asks: Arc<PendingAsks>,
    /// Monitor and link state (see actor_monitor module).
    pub(super) actor_monitor: Arc<crate::actor_monitor::ActorMonitor>,
    /// Lifecycle event subscribers (observability backends like Prometheus, StatsD): bounded
    /// queues, each scoped to a tenant.
    pub(super) lifecycle_subscribers: super::lifecycle_events::LifecycleSubscribers,
    /// Actor configurations for resource-aware scheduling, keyed by actor scope.
    pub(super) actor_configs:
        Arc<RwLock<HashMap<ScopedActorKey, plexspaces_proto::v1::actor::ActorConfig>>>,
    /// Roles of which a user must hold one to message the actor (`rbac` facet). Kept while the
    /// actor stays in the inventory, so a passivated virtual actor is protected before it is
    /// activated.
    pub(super) actor_roles: std::sync::RwLock<HashMap<ScopedActorKey, Arc<[String]>>>,
    /// Whether any actor ever declared roles: lets every delivery on a node without `rbac`
    /// actors skip the map and its lock.
    pub(super) any_actor_roles: std::sync::atomic::AtomicBool,
    /// Every known actor, including ones with no live sender (passivated virtual actors).
    pub(super) registered_actor_entries: Arc<RwLock<HashSet<ScopedActorKey>>>,
    /// Per-tenant cap on the inventory above (see `quota`).
    pub(super) actor_quota: super::quota::TenantActorQuota,
    /// Routes messages to remote actors. Starts as `LocalOnlyActorService` and is replaced by
    /// `set_actor_service()` at node startup; never optional, so routing code needs no check.
    pub(super) actor_service: Arc<RwLock<Arc<dyn ActorService>>>,
    /// Circuit breaker and spill flag per remote node (see `remote_delivery`).
    pub(super) remote_delivery: super::remote_delivery::RemoteDelivery,
    /// Dialable HTTP base (`http://listen_addr`) for remote `NotifyActorDown` when the
    /// supervisor is on another node. Set via [`Self::set_local_listen_addr`] during node startup.
    pub(super) local_listen_addr: Arc<RwLock<String>>,
    /// Actor ids by (tenant, namespace, type), for routing a request to any actor of a type.
    /// Kept in sync with `actors`.
    pub(super) actor_type_index: ActorTypeIndex,
    /// Supervision hierarchy: parent -> children. A supervisor and its children always share
    /// one scope, so only the parent is scoped.
    pub(super) parent_to_children: Arc<RwLock<HashMap<ScopedActorKey, Vec<ActorId>>>>,

    /// Supervision hierarchy: child -> parent (for cascading shutdown).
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
#[derive(Clone, Debug)]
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

/// What a map keyed by [`ScopedActorKey`] hashes and compares, so a lookup can present its
/// tenant and actor id by reference instead of building an owned key: the per-message lookup
/// then allocates nothing. The owned key and [`BorrowedKey`] implement it, and `Hash`/`Eq` on
/// the trait object (and on the owned key, which delegates to it) use the same three parts, so
/// `HashMap::get(&borrowed as &dyn ScopedKeyView)` finds what the owned key inserted.
pub(crate) trait ScopedKeyView {
    fn tenant_id(&self) -> &str;
    fn namespace(&self) -> &str;
    fn actor_id(&self) -> &ActorId;
}

impl ScopedKeyView for ScopedActorKey {
    fn tenant_id(&self) -> &str {
        &self.tenant_id
    }
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn actor_id(&self) -> &ActorId {
        &self.actor_id
    }
}

/// A lookup key made of references: the tenant and the actor id (the namespace is the id's).
pub(crate) struct BorrowedKey<'a> {
    pub(crate) tenant_id: &'a str,
    pub(crate) actor_id: &'a ActorId,
}

impl ScopedKeyView for BorrowedKey<'_> {
    fn tenant_id(&self) -> &str {
        self.tenant_id
    }
    fn namespace(&self) -> &str {
        self.actor_id.namespace()
    }
    fn actor_id(&self) -> &ActorId {
        self.actor_id
    }
}

impl std::hash::Hash for dyn ScopedKeyView + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.tenant_id().hash(state);
        self.namespace().hash(state);
        self.actor_id().hash(state);
    }
}

impl PartialEq for dyn ScopedKeyView + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.tenant_id() == other.tenant_id()
            && self.namespace() == other.namespace()
            && self.actor_id() == other.actor_id()
    }
}

impl Eq for dyn ScopedKeyView + '_ {}

impl std::hash::Hash for ScopedActorKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        <dyn ScopedKeyView as std::hash::Hash>::hash(self, state)
    }
}

impl PartialEq for ScopedActorKey {
    fn eq(&self, other: &Self) -> bool {
        <dyn ScopedKeyView as PartialEq>::eq(self, other)
    }
}

impl Eq for ScopedActorKey {}

impl<'a> std::borrow::Borrow<dyn ScopedKeyView + 'a> for ScopedActorKey {
    fn borrow(&self) -> &(dyn ScopedKeyView + 'a) {
        self
    }
}

/// Parameters for [`ActorRegistry::register_actor`].
pub struct ActorRegistrationParams {
    /// The actor's unique identifier.
    pub actor_id: ActorId,
    /// Mailbox sender of the running actor.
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
    /// Creates an empty registry for node `local_node_id`.
    ///
    /// `object_registry` is required up front so actor teardown cannot forget to unregister.
    /// `metric_scope_admission` receives each registering actor's scope; pass
    /// [`crate::NoMetricScopes`] if there is none.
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
            actor_roles: Default::default(),
            any_actor_roles: std::sync::atomic::AtomicBool::new(false),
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
            remote_delivery: Default::default(),
        }
    }

    /// Sets the reliable-send policy for remote targets; call before the first send.
    #[must_use]
    pub fn with_delivery_policy(mut self, policy: plexspaces_proto::outbox::v1::DeliveryPolicy) -> Self {
        self.remote_delivery = super::remote_delivery::RemoteDelivery::new(policy);
        self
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
        let new_entries = actor_ids
            .iter()
            .filter(|id| !inventory.contains(&ScopedActorKey::new(ctx, id)))
            .count();
        self.actor_quota.check(ctx.tenant_id(), new_entries)
    }

    /// Like [`Self::ensure_actor_capacity_for`] for `new_actors` actors whose ids do not exist yet
    /// (the shards of a group).
    ///
    /// # Errors
    /// `LimitReached` (RESOURCE_EXHAUSTED, fixed text).
    pub fn ensure_actor_capacity(
        &self,
        ctx: &RequestContext,
        new_actors: usize,
    ) -> Result<(), super::ActorRegistryError> {
        self.actor_quota.check(ctx.tenant_id(), new_actors)
    }

    /// Sets the local node's public HTTP/gRPC listen base used in cross-node monitor RPCs.
    pub async fn set_local_listen_addr(&self, addr: String) {
        *self.local_listen_addr.write().await = addr;
    }

    /// Sets the ActorFactory used to instantiate virtual actors and temporary senders.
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

    /// The facet store.
    pub fn facet_manager(&self) -> &Arc<FacetManager> {
        &self.facet_manager
    }

    /// This node's id.
    pub fn local_node_id(&self) -> &str {
        &self.local_node_id
    }

    /// The owner of monitor and link state.
    pub fn actor_monitor(&self) -> &Arc<crate::actor_monitor::ActorMonitor> {
        &self.actor_monitor
    }
}

impl Service for ActorRegistry {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameActorRegistry
            .as_str()
            .to_string()
    }
}

#[async_trait::async_trait]
impl plexspaces_service_traits::ActorStateChecker for ActorRegistry {
    async fn is_actor_state_active(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        ActorRegistry::is_actor_state_active(self, ctx, actor_id).await
    }
}
