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

//! The [`ServiceLocatorImpl`] state and its constructors. The fields are `pub(super)` so the
//! accessor blocks in the sibling modules can reach them.

use std::sync::Arc;
use tokio::sync::RwLock;

use plexspaces_actor::actor_context::{ActorService, ChannelService, ObjectRegistry};
use plexspaces_actor::process_groups::ProcessGroupRegistry;
use plexspaces_service_traits::{JournalStorage, ScopedPurge};
use plexspaces_tuplespace::TupleSpaceFactory;

/// ServiceLocator implementation for centralized service registration and gRPC client caching
#[derive(Clone)]
pub struct ServiceLocatorImpl {
    /// Time source handed to the services that compare timestamps (virtual actor passivation);
    /// the system clock unless a test injects another through [`Self::with_clock`].
    pub(super) clock: Arc<dyn plexspaces_common::Clock>,

    /// The node's actor registry.
    pub(super) actor_registry: Arc<RwLock<Option<Arc<plexspaces_actor::ActorRegistry>>>>,

    /// The node's virtual actor manager.
    pub(super) virtual_actor_manager:
        Arc<RwLock<Option<Arc<plexspaces_actor::VirtualActorManager>>>>,

    /// The node's facet manager (service wrapper).
    pub(super) facet_manager: Arc<
        RwLock<Option<Arc<plexspaces_actor::facet_service_wrapper::FacetManagerServiceWrapper>>>,
    >,

    /// The node's facet registry (service wrapper).
    pub(super) facet_registry: Arc<
        RwLock<Option<Arc<plexspaces_actor::facet_service_wrapper::FacetRegistryServiceWrapper>>>,
    >,

    /// The concrete actor factory, for callers that need `ActorFactoryImpl`-only methods
    /// (`spawn_built_actor_impl`); the same instance as `actor_factory`.
    pub(super) actor_factory_impl:
        Arc<RwLock<Option<Arc<plexspaces_actor::actor_factory_impl::ActorFactoryImpl>>>>,

    /// The process-group service created by service initialization (the facet registry needs
    /// it); the node's gRPC layer wraps the same instance.
    pub(super) process_group_service:
        Arc<RwLock<Option<Arc<crate::process_group_service::ProcessGroupServiceImpl>>>>,

    /// The node's one metrics service; the gRPC layer shares it with the actor registry.
    pub(super) metrics_service:
        Arc<RwLock<Option<Arc<crate::metrics_service::MetricsServiceImpl>>>>,

    /// Registered ActorService (stored separately for type-safe access)
    /// This allows ActorContext::get_actor_service() to work without unsafe code
    pub(super) actor_service: Arc<RwLock<Option<Arc<dyn ActorService>>>>,

    /// Registered TupleSpaceFactory: hands out the tuple space for a tenant and namespace
    pub(super) tuplespace_factory: Arc<RwLock<Option<Arc<TupleSpaceFactory>>>>,

    /// Registered ChannelService (stored separately for type-safe access)
    /// This allows ActorContext::get_channel_service() to work without unsafe code
    pub(super) channel_service: Arc<RwLock<Option<Arc<dyn ChannelService>>>>,

    /// The node's event bus: always present, built with the locator over its default channel
    /// service (one per node), so no caller handles a missing bus.
    pub(super) event_bus: Arc<plexspaces_common::event_bus::EventBus>,

    /// The SQL channel store of durable mailboxes and the outbox (absent when the shared
    /// database offers none).
    pub(super) channel_repository:
        Arc<RwLock<Option<Arc<dyn plexspaces_channel::ChannelRepository>>>>,

    /// The node outbox; present only when `runtime.outbox` is enabled.
    pub(super) outbox_service:
        Arc<RwLock<Option<Arc<dyn plexspaces_common::outbox_service::OutboxService>>>>,

    /// The background task service; present only when `runtime.tasks` configures queues.
    pub(super) task_service:
        Arc<RwLock<Option<Arc<dyn plexspaces_common::task_service::BackgroundTaskService>>>>,

    /// Registered JournalStorage (stored separately for type-safe access)
    /// This allows components to retrieve JournalStorage as a trait object without knowing the concrete type
    pub(super) journal_storage: Arc<RwLock<Option<Arc<dyn JournalStorage + Send + Sync>>>>,

    /// Scoped-purge view of the journal: set with the journal storage, or alone by a component
    /// that only needs to purge.
    pub(super) scoped_purge: Arc<RwLock<Option<Arc<dyn ScopedPurge>>>>,

    /// Registered LockManager (stored separately for type-safe access)
    /// This allows components to retrieve LockManager as a trait object without knowing the concrete type
    pub(super) lock_manager:
        Arc<RwLock<Option<Arc<dyn plexspaces_keyvalue::locks::LockManager + Send + Sync>>>>,

    /// Registered ActorFactory (stored as trait object for type-safe access)
    /// ActorFactory trait is in core crate, so we can store it directly without type erasure.
    pub(super) actor_factory: Arc<RwLock<Option<Arc<dyn plexspaces_actor::ActorFactory>>>>,

    /// Registered ObjectRegistry (stored separately for type-safe access)
    /// This allows components to retrieve ObjectRegistry as a trait object without knowing the concrete type
    pub(super) object_registry: Arc<RwLock<Option<Arc<dyn ObjectRegistry>>>>,

    /// Registered ApplicationManager (stored separately for type-safe access)
    /// This allows components to retrieve ApplicationManager as a trait object
    pub(super) application_manager:
        Arc<RwLock<Option<Arc<dyn plexspaces_actor::ApplicationManager>>>>,

    /// The node's one BehaviorRegistry, created with the locator so concurrent application
    /// starts register their classes into the same registry and none can replace it.
    pub(super) behavior_registry: Arc<plexspaces_actor::behavior_factory::BehaviorRegistry>,

    /// Registered GrpcConnectionManager (stored separately for type-safe access)
    /// This allows components to retrieve GrpcConnectionManager for connection pooling
    pub(super) grpc_connection_manager:
        Arc<RwLock<Option<Arc<plexspaces_actor::GrpcConnectionManager>>>>,

    /// Registered WASM runtime (stored separately as trait object)
    /// This allows components to retrieve WASM runtime without depending on plexspaces-wasm-runtime crate
    /// Uses WasmRuntimeTrait from plexspaces-actor for type-safe access.
    pub(super) wasm_runtime: Arc<RwLock<Option<Arc<dyn plexspaces_actor::WasmRuntimeTrait>>>>,

    /// Registered ElasticPoolService for checkout/checkin and pool metrics (SDK uses via ServiceLocator)
    pub(super) elastic_pool_service:
        Arc<RwLock<Option<Arc<dyn plexspaces_service_traits::elastic_pool::ElasticPoolService>>>>,

    /// Registered BlobService (stored separately for type-safe access)
    /// This allows components to retrieve BlobService for blob storage operations
    pub(super) blob_service: Arc<RwLock<Option<Arc<dyn plexspaces_actor::BlobServiceTrait>>>>,
    /// Secrets provider behind the allow-list; absent without `runtime.secrets`.
    pub(super) secrets_provider:
        Arc<RwLock<Option<Arc<dyn plexspaces_common::secrets::SecretsProvider>>>>,

    /// Registered ServiceLinkService for live service link catalog access by dashboard
    pub(super) service_link_service:
        Arc<RwLock<Option<Arc<dyn plexspaces_service_traits::ServiceLinkAccess>>>>,

    /// Registered NodeRegistry (stored separately for type-safe access)
    /// This allows components to retrieve NodeRegistry for node discovery with caching
    pub(super) node_registry: Arc<RwLock<Option<Arc<dyn plexspaces_actor::NodeRegistryTrait>>>>,

    /// Registered KeyValueStore (stored separately for type-safe access)
    /// This allows WASM actors and other components to access shared KV storage
    pub(super) keyvalue_store: Arc<RwLock<Option<Arc<dyn plexspaces_common::KeyValueStore>>>>,

    /// Registered ProcessGroupRegistry (as `Arc<dyn Any>` to avoid dependency on process-groups crate)
    /// Created during node startup from the shared KeyValueStore
    pub(super) process_group_registry: Arc<RwLock<Option<Arc<ProcessGroupRegistry>>>>,

    /// WebSocket session registry (populated by Node::start after WS listener is up)
    pub(super) ws_registry: Arc<RwLock<Option<Arc<dyn plexspaces_actor::WsRegistryTrait>>>>,

    /// Registered TaskRouter (stored separately for type-safe access)
    /// This allows components to register shard groups for task routing
    pub(super) task_router: Arc<RwLock<Option<Arc<plexspaces_scheduler::TaskRouter>>>>,

    /// Node configuration (for accessing node_id, cluster_name, auth settings)
    /// Read-only after initialization, uses Mutex for one-time initialization
    pub(super) node_config: Arc<tokio::sync::Mutex<Option<plexspaces_proto::node::v1::NodeConfig>>>,

    /// Whether authentication is disabled, frozen once at node startup by
    /// [`ServiceLocatorImpl::freeze_auth_disabled`]. After that every consumer (gRPC layer,
    /// HTTP gateway, handlers building request contexts) sees this one value; the environment
    /// and the mutable security config are no longer consulted.
    pub(super) auth_disabled_snapshot: Arc<std::sync::OnceLock<bool>>,

    /// Runtime configuration (for accessing wasm_apps_directory, save_wasm_apps, etc.)
    /// Read-only after initialization, uses Mutex for one-time initialization
    pub(super) runtime_config:
        Arc<tokio::sync::Mutex<Option<plexspaces_proto::node::v1::RuntimeConfig>>>,

    /// The node's outbound clients (peer channels, transport clients, service-link HTTP client);
    /// built once the object registry, node registry and connection manager exist.
    pub(super) clients_manager: Arc<RwLock<Option<Arc<plexspaces_actor::ClientsManager>>>>,

    /// Shutdown flag: when true, node is shutting down gracefully
    /// Components should stop accepting new requests but complete in-progress ones
    pub(super) shutdown_flag: Arc<RwLock<bool>>,

    /// Runtime tracing gate (set once after TracingControlService is created).
    pub(super) tracing_gate:
        Arc<RwLock<Option<Arc<crate::tracing_control_service::TracingControlServiceImpl>>>>,

    /// The node's single reminder dispatcher; stopped by `shutdown_reminder_service`.
    pub(super) reminder_service: Arc<RwLock<Option<Arc<plexspaces_journaling::ReminderService>>>>,

    /// The task that drains the metrics recorder's histogram buffers; ended by
    /// `shutdown_metrics_upkeep`.
    pub(super) metrics_upkeep: Arc<RwLock<Option<tokio::task::JoinHandle<()>>>>,
}

impl ServiceLocatorImpl {
    /// Create a new ServiceLocator (empty, no services registered)
    ///
    /// ## Note
    /// For tests and examples, use `create_default()` instead which registers all essential services.
    /// This method should only be used internally by Node or when you need a completely empty ServiceLocator.
    pub fn new() -> Self {
        Self::with_clock(Arc::new(plexspaces_common::SystemClock))
    }

    /// Creates an empty locator whose services read time from `clock`, so tests can drive idle
    /// passivation with a `ManualClock` instead of waiting.
    pub fn with_clock(clock: Arc<dyn plexspaces_common::Clock>) -> Self {
        // The default channel service and the event bus over it exist from the start. The channel
        // provider config decides whether topics stay in-process or cross the cluster.
        let channel_service: Arc<dyn ChannelService> =
            Arc::new(plexspaces_channel::ChannelServiceImpl::new());
        let event_bus = Arc::new(plexspaces_common::event_bus::EventBus::new(
            channel_service.clone(),
        ));
        Self {
            clock,
            actor_registry: Arc::new(RwLock::new(None)),
            virtual_actor_manager: Arc::new(RwLock::new(None)),
            facet_manager: Arc::new(RwLock::new(None)),
            facet_registry: Arc::new(RwLock::new(None)),
            actor_factory_impl: Arc::new(RwLock::new(None)),
            process_group_service: Arc::new(RwLock::new(None)),
            metrics_service: Arc::new(RwLock::new(None)),
            actor_service: Arc::new(RwLock::new(None)),
            tuplespace_factory: Arc::new(RwLock::new(None)),
            channel_service: Arc::new(RwLock::new(Some(channel_service))),
            event_bus,
            channel_repository: Arc::new(RwLock::new(None)),
            outbox_service: Arc::new(RwLock::new(None)),
            task_service: Arc::new(RwLock::new(None)),
            journal_storage: Arc::new(RwLock::new(None)),
            scoped_purge: Arc::new(RwLock::new(None)),
            lock_manager: Arc::new(RwLock::new(None)),
            actor_factory: Arc::new(RwLock::new(None)),
            object_registry: Arc::new(RwLock::new(None)),
            application_manager: Arc::new(RwLock::new(None)),
            behavior_registry: Arc::new(plexspaces_actor::behavior_factory::BehaviorRegistry::new()),
            grpc_connection_manager: Arc::new(RwLock::new(None)),
            wasm_runtime: Arc::new(RwLock::new(None)),
            elastic_pool_service: Arc::new(RwLock::new(None)),
            blob_service: Arc::new(RwLock::new(None)),
            secrets_provider: Arc::new(RwLock::new(None)),
            service_link_service: Arc::new(RwLock::new(None)),
            node_registry: Arc::new(RwLock::new(None)),
            keyvalue_store: Arc::new(RwLock::new(None)),
            process_group_registry: Arc::new(RwLock::new(None)),
            ws_registry: Arc::new(RwLock::new(None)),
            task_router: Arc::new(RwLock::new(None)),
            node_config: Arc::new(tokio::sync::Mutex::new(None)),
            auth_disabled_snapshot: Arc::new(std::sync::OnceLock::new()),
            runtime_config: Arc::new(tokio::sync::Mutex::new(None)),
            clients_manager: Arc::new(RwLock::new(None)),
            shutdown_flag: Arc::new(RwLock::new(false)),
            tracing_gate: Arc::new(RwLock::new(None)),
            reminder_service: Arc::new(RwLock::new(None)),
            metrics_upkeep: Arc::new(RwLock::new(None)),
        }
    }

    /// The time source services created by this locator read.
    pub fn clock(&self) -> Arc<dyn plexspaces_common::Clock> {
        Arc::clone(&self.clock)
    }
}

impl Default for ServiceLocatorImpl {
    fn default() -> Self {
        Self::new()
    }
}
