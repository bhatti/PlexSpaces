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

//! The [`Node`] struct, its constructors and its plain accessors.
//!
//! Every other `node` module adds one concern as an `impl Node` block; the fields are
//! `pub(super)` so those siblings (and the tests) can reach the node state without the struct
//! having to expose it to the rest of the crate.

use super::error::NodeError;
use super::metrics::default_node_metrics;
use super::types::NodeId;
use plexspaces_actor::{
    ActorId, ActorRegistry, ApplicationManager as _, ProcessResourceSampler, RequestContext,
    RequestContextExt as _,
};
use plexspaces_application::ApplicationManager;
use plexspaces_proto::node::v1::NodeMetrics;
use plexspaces_services::host_metrics::HostMetricsSampler;
use plexspaces_services::ServiceLocatorImpl;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Node in the distributed system
#[derive(Clone)]
pub struct Node {
    /// Node identifier
    pub(super) id: NodeId,
    /// Node configuration
    pub(super) config: plexspaces_proto::node::v1::NodeConfig,
    /// Node metrics (combined resource and operational metrics)
    pub(super) metrics: Arc<RwLock<NodeMetrics>>,
    /// Reused process sampler so node metrics reflect the current process footprint.
    pub(super) process_sampler: Arc<std::sync::Mutex<ProcessResourceSampler>>,
    /// Host-wide CPU, memory, disk and network sampler, created once here and handed to both the
    /// system and the dashboard service so the host is read once per cache TTL.
    pub(super) host_metrics: Arc<HostMetricsSampler>,
    /// Start time for uptime calculation
    pub(super) start_time: Arc<RwLock<Option<tokio::time::Instant>>>,
    /// Background scheduler (Phase 4: Resource-aware scheduling)
    /// Processes scheduling requests asynchronously with lease-based coordination
    pub(super) background_scheduler:
        Arc<RwLock<Option<Arc<plexspaces_scheduler::background::BackgroundScheduler>>>>,
    /// Task router (Phase 5: Task routing)
    /// Routes tasks to shard groups using channels
    pub(super) task_router: Arc<RwLock<Option<Arc<plexspaces_scheduler::TaskRouter>>>>,
    /// Channels of the scheduler's own scope (one per shard group), owned by the node so that
    /// `shutdown` closes them. Kept apart from the locator's tenant-scoped channel service:
    /// actors cannot reach these node-internal queues through it.
    pub(super) scheduler_channels: Arc<plexspaces_channel::ChannelServiceImpl>,
    /// WASM runtime for dynamic actor deployment (created in `initialize_services`)
    pub(super) wasm_runtime: Arc<RwLock<Option<Arc<plexspaces_wasm_runtime::WasmRuntime>>>>,
    /// Blob storage service (S3-compatible object storage)
    /// Created in start() if blob config is provided
    pub(super) blob_service: Arc<RwLock<Option<Arc<plexspaces_blob::BlobService>>>>,
    /// Embedded object store process (kept alive for node's lifetime when using embedded backend)
    pub(super) _embedded_object_store:
        Arc<RwLock<Option<plexspaces_blob::embedded_object_store::EmbeddedObjectStore>>>,
    /// Shutdown trigger for programmatic shutdown (allows shutdown() to stop gRPC server)
    pub(super) shutdown_tx: Arc<RwLock<Option<tokio::sync::oneshot::Sender<()>>>>,
    /// ServiceLocator for centralized service registration and gRPC client caching
    pub(super) service_locator: Arc<ServiceLocatorImpl>,
    /// Health reporter for health checks and graceful shutdown
    /// Set in Node::start(), None before start
    pub(super) health_reporter: Arc<RwLock<Option<Arc<plexspaces_actor::PlexSpacesHealthReporter>>>>,
    /// ReleaseSpec configuration (optional, loaded from release config files)
    /// If provided, NodeConfig will be extracted from release_spec.node in start()
    pub(super) release_spec: Arc<RwLock<Option<plexspaces_proto::node::v1::ReleaseSpec>>>,
    /// ApplicationManager for managing application lifecycle
    /// NOT registered in ServiceLocator - managed directly by Node
    pub(super) application_manager: Arc<ApplicationManager>,
    /// The running idle-passivation loop, so `shutdown` can stop it before applications stop.
    pub(super) idle_passivation: Arc<std::sync::Mutex<Option<super::background::StoppableTask>>>,
    /// The running stale-registration scan, so `shutdown` can stop it with the node.
    pub(super) stale_scan: Arc<std::sync::Mutex<Option<super::background::StoppableTask>>>,
    /// The running expired-blob reaper, so `shutdown` stops it before blob storage closes.
    pub(super) blob_reaper: Arc<std::sync::Mutex<Option<super::background::StoppableTask>>>,
    /// The running health evaluator (keeps the readiness results fresh and feeds `Watch`), so
    /// `shutdown` stops it after the final NOT_SERVING is published.
    pub(super) health_evaluator: Arc<std::sync::Mutex<Option<super::background::StoppableTask>>>,
    /// The node's workflow runner (owns, heartbeats, recovers and releases the executions this
    /// node runs); set when the workflow storage opens at start. `close` runs in the prepare
    /// step of the shutdown and `stop_and_release` first in the applications stage. See
    /// `workflow_runner.rs`.
    pub(super) workflow_runner: Arc<std::sync::Mutex<Option<plexspaces_workflow::WorkflowRunner>>>,
    /// State of the one shutdown sequence a node runs. The first `shutdown` call starts the
    /// sequence in a task the node owns; every call (a signal, a programmatic call) waits on this
    /// channel for the stored result instead of running or starting anything, so cancelling a
    /// caller never cancels or repeats a stage. The error is the text of the failure, which is
    /// all a repeat caller needs.
    pub(super) shutdown_state: Arc<tokio::sync::watch::Sender<super::shutdown::ShutdownState>>,
    /// Where the node's startup stands (starting, serving, ended); `wait_ready` waits on it. See
    /// `readiness.rs` for why it is a channel of its own and not part of `shutdown_state`.
    pub(super) startup_state: Arc<tokio::sync::watch::Sender<super::readiness::StartupState>>,
}

impl Node {
    /// Create a new node
    ///
    /// ## Note
    /// This creates a Node with a ServiceLocator that will be populated in `start()`.
    /// For tests/examples, use `create_default_service_locator()` directly.
    pub fn new(id: NodeId, config: plexspaces_proto::node::v1::NodeConfig) -> Self {
        Self::new_with_clock(id, config, Arc::new(plexspaces_common::SystemClock))
    }

    /// Create a new node whose services read the time from `clock`.
    ///
    /// ## Purpose
    /// Lets tests move time (virtual actor idle passivation) with a `ManualClock` instead of
    /// waiting; production uses [`Node::new`], which injects the system clock.
    pub fn new_with_clock(
        id: NodeId,
        config: plexspaces_proto::node::v1::NodeConfig,
        clock: Arc<dyn plexspaces_common::Clock>,
    ) -> Self {
        // Create ServiceLocator - services will be registered in start() using create_default_service_locator
        // This ensures production-ready service initialization
        let service_locator = Arc::new(ServiceLocatorImpl::with_clock(clock));
        let node_id_str = id.as_str().to_string();

        Node {
            id,
            service_locator,
            config,
            metrics: Arc::new(RwLock::new(default_node_metrics(&node_id_str, ""))),
            process_sampler: Arc::new(std::sync::Mutex::new(ProcessResourceSampler::new())),
            host_metrics: Arc::new(HostMetricsSampler::new()),
            start_time: Arc::new(RwLock::new(None)), // Set in start()
            shutdown_tx: Arc::new(RwLock::new(None)), // Shutdown trigger (set in start())
            background_scheduler: Arc::new(RwLock::new(None)), // Phase 4: Background scheduler (created in start())
            task_router: Arc::new(RwLock::new(None)), // Phase 5: Task router (created in start())
            scheduler_channels: Arc::new(plexspaces_channel::ChannelServiceImpl::new()),
            wasm_runtime: Arc::new(RwLock::new(None)), // WASM runtime (created in initialize_services())
            blob_service: Arc::new(RwLock::new(None)), // Blob service (created in start())
            _embedded_object_store: Arc::new(RwLock::new(None)), // Embedded object store process (if any)
            health_reporter: Arc::new(RwLock::new(None)), // Health reporter (created in start())
            release_spec: Arc::new(RwLock::new(None)), // ReleaseSpec (optional, loaded from config)
            application_manager: Arc::new(ApplicationManager::new()), // ApplicationManager (NOT in ServiceLocator)
            idle_passivation: Arc::new(std::sync::Mutex::new(None)),
            stale_scan: Arc::new(std::sync::Mutex::new(None)),
            blob_reaper: Arc::new(std::sync::Mutex::new(None)),
            health_evaluator: Arc::new(std::sync::Mutex::new(None)),
            workflow_runner: Arc::new(std::sync::Mutex::new(None)),
            shutdown_state: Arc::new(
                tokio::sync::watch::channel(super::shutdown::ShutdownState::NotStarted).0,
            ),
            startup_state: Arc::new(
                tokio::sync::watch::channel(super::readiness::StartupState::Starting).0,
            ),
        }
    }

    /// Get node ID
    pub fn id(&self) -> &NodeId {
        &self.id
    }

    /// Get node configuration
    pub fn config(&self) -> &plexspaces_proto::node::v1::NodeConfig {
        &self.config
    }

    /// Get ServiceLocator (returns concrete ServiceLocatorImpl type)
    ///
    /// ## Purpose
    /// Returns the concrete ServiceLocatorImpl type. ServiceLocatorImpl implements
    /// the ServiceLocator trait, so it can be used wherever a trait object is needed.
    ///
    /// ## Design
    /// ServiceLocatorImpl is the only production implementation, so returning the concrete
    /// type is safe and production-grade. Cast to trait object when needed:
    /// `service_locator.clone() as Arc<dyn ServiceLocator>`
    pub fn service_locator(&self) -> Arc<plexspaces_services::ServiceLocatorImpl> {
        self.service_locator.clone()
    }

    /// Spawn an actor on this node
    ///
    /// Delegates to `ActorFactory::spawn_actor()` - same parameters.
    /// This is a convenience method that avoids getting ActorFactory from ServiceLocator.
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext for tenant/namespace isolation (REQUIRED, explicit)
    /// * `actor_id` - Canonical actor ID (`name//actor_type::namespace@node_id`)
    /// * `actor_type` - Type of actor (e.g., "GenServer")
    /// * `initial_state` - Initial state bytes
    /// * `config` - Optional actor configuration
    /// * `labels` - Optional labels
    /// * `facets` - Optional facets to attach
    ///
    /// ## Returns
    /// `Arc<dyn MessageSender>` for the spawned actor
    ///
    /// ## Example
    /// ```rust,ignore
    /// let ctx = RequestContext::new_without_auth("tenant".to_string(), "namespace".to_string());
    /// let actor_id = ActorId::from_canonical("counter//gen_server::default@my-node")?;
    /// let actor = node.spawn(&ctx, &actor_id, "GenServer", vec![], None, HashMap::new(), vec![]).await?;
    /// ```
    // Mirrors `ActorFactory::spawn_actor`, which this delegates to unchanged.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_type: &str,
        _initial_state: Vec<u8>,
        config: Option<plexspaces_proto::v1::actor::ActorConfig>,
        labels: std::collections::HashMap<String, String>,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn plexspaces_actor::MessageSender>, NodeError> {
        let actor_factory = self
            .service_locator()
            .get_actor_factory()
            .await
            .ok_or_else(|| {
                NodeError::ConfigError("ActorFactory not found in ServiceLocator".to_string())
            })?;

        use plexspaces_actor::ActorSpawnSpec;
        use plexspaces_proto::common::v1::ActorIdentity;
        let spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: actor_id.name().to_string(),
                actor_type: actor_type.to_string(),
            }),
            role: String::new(),
            namespace: ctx.namespace().to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            visibility: 0,
            behavior_kind: String::new(),
            args: std::collections::HashMap::new(),
            facets: vec![],
            config,
            labels,
            ..Default::default()
        };
        actor_factory
            .spawn_actor(ctx, &spec, facets)
            .await
            .map_err(|e| NodeError::ActorSpawnFailed(e.to_string()))
    }

    /// Register proto NodeConfig in ServiceLocator
    ///
    /// ## Purpose
    /// Registers the proto NodeConfig (from ReleaseSpec.node) in ServiceLocator
    /// so that services can access node configuration.
    ///
    /// ## Arguments
    /// * `node_config` - Proto NodeConfig from ReleaseSpec.node
    ///
    /// ## Note
    /// This should be called after Node creation if ReleaseSpec is available.
    pub async fn register_node_config(&self, node_config: plexspaces_proto::node::v1::NodeConfig) {
        self.service_locator.register_node_config(node_config).await;
    }

    /// Get ActorRegistry (internal use only - use service_locator.actor_registry() instead)
    pub(crate) async fn actor_registry(&self) -> Result<Arc<ActorRegistry>, NodeError> {
        self.service_locator.actor_registry().await.ok_or_else(|| {
            NodeError::ConfigError("ActorRegistry not found in ServiceLocator".to_string())
        })
    }

    // Actor registry, virtual actors, facets: use `service_locator().actor_registry().await`,
    // `.virtual_actor_manager().await`, `.facet_manager().await` per [`plexspaces_actor::ServiceLocator`].

    /// Get health reporter (for tests and advanced usage)
    pub async fn health_reporter(&self) -> Option<Arc<plexspaces_actor::PlexSpacesHealthReporter>> {
        let guard = self.health_reporter.read().await;
        guard.clone()
    }

    /// Get task router (Phase 5: Task routing)
    ///
    /// ## Returns
    /// Some(TaskRouter) if initialized, None otherwise
    pub async fn task_router(&self) -> Option<Arc<plexspaces_scheduler::TaskRouter>> {
        let router = self.task_router.read().await;
        router.clone()
    }

    /// Get background scheduler (Phase 4: Resource-aware scheduling)
    ///
    /// ## Returns
    /// Some(BackgroundScheduler) if initialized, None otherwise
    pub async fn background_scheduler(
        &self,
    ) -> Option<Arc<plexspaces_scheduler::background::BackgroundScheduler>> {
        let scheduler = self.background_scheduler.read().await;
        scheduler.clone()
    }

    /// Get ApplicationManager
    ///
    /// ## Purpose
    /// Returns the ApplicationManager for this node.
    /// ApplicationManager is NOT registered in ServiceLocator - it's managed directly by Node.
    ///
    /// ## Returns
    /// Arc<ApplicationManager> for this node
    pub fn application_manager(&self) -> Arc<ApplicationManager> {
        self.application_manager.clone()
    }

    /// Check if shutdown has been requested
    pub async fn is_shutdown_requested(&self) -> bool {
        self.application_manager.is_shutdown_requested().await
    }
}
