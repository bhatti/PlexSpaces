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

//! Application implementation from proto ApplicationSpec
//!
//! Production-quality Application implementation that wraps ApplicationSpec proto.
//! Supports both native Rust applications and provides foundation for WASM applications.
//!
//! ## Design
//! - Wraps ApplicationSpec proto message
//! - Implements Application trait with full lifecycle management
//! - Spawns supervisor trees and actors from supervisor spec
//! - Tracks spawned actors for graceful shutdown
//! - Provides health checks and metrics

use crate::lifecycle_report::{LifecycleReport, PhaseOutcome};
use crate::tree_assembly::{TreeAssembly, WorkerSpecs};
use crate::{Application, ApplicationError, ApplicationNode, ApplicationState};
use async_trait::async_trait;
use plexspaces_actor::{ActorId, Supervisor};
use plexspaces_proto::application::v1::ApplicationSpec;
use plexspaces_proto::supervision::v1::{ChildSpec, SupervisorSpec};
use plexspaces_proto::v1::application::HealthStatus;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

/// Production-quality application implementation from ApplicationSpec
///
/// Wraps ApplicationSpec proto to provide a complete Application trait implementation.
/// Supports spawning supervisor trees and actors, graceful shutdown, and health checks.
///
/// ## Lifecycle
/// - Created from ApplicationSpec proto
/// - Registered with ApplicationManager
/// - Started: Spawns supervisor tree and actors
/// - Running: Monitors health and tracks metrics
/// - Stopped: Gracefully shuts down all actors
pub struct SpecApplication {
    /// Application specification from proto
    spec: ApplicationSpec,
    /// The tenant the application was registered under (see [`Self::bind_tenant`]); unset
    /// until `ApplicationManager::register` ran. The spec's own tenant is never rewritten.
    tenant: std::sync::OnceLock<String>,
    /// Whether the application is running
    is_running: Arc<RwLock<bool>>,
    /// Spawned actor IDs (for graceful shutdown)
    spawned_actor_ids: Arc<RwLock<Vec<String>>>,
    /// Node reference (for spawning actors)
    node: Arc<RwLock<Option<Arc<dyn ApplicationNode>>>>,
    /// Task that drains the root supervisor's events; aborted when the tree stops.
    event_drain: Arc<RwLock<Option<tokio::task::JoinHandle<()>>>>,
    /// Root supervisor (for shutdown)
    root_supervisor: crate::root_slot::RootSlot,
    /// Supervisor-tree outcomes awaiting pickup by the application manager
    lifecycle_report: std::sync::Mutex<LifecycleReport>,
}

impl SpecApplication {
    /// Create new application from ApplicationSpec
    pub fn new(spec: ApplicationSpec) -> Self {
        Self {
            spec,
            tenant: std::sync::OnceLock::new(),
            is_running: Arc::new(RwLock::new(false)),
            spawned_actor_ids: Arc::new(RwLock::new(Vec::new())),
            node: Arc::new(RwLock::new(None)),
            event_drain: Arc::new(RwLock::new(None)),
            root_supervisor: crate::root_slot::RootSlot::default(),
            lifecycle_report: std::sync::Mutex::new(LifecycleReport::default()),
        }
    }

    /// Binds the application to the tenant that registers it.
    ///
    /// Decision: the registering tenant comes from the caller's verified
    /// `RequestContext`. A spec that names no tenant takes it (the application's actors are
    /// spawned in that tenant); a spec that names the SAME tenant is accepted; a spec that names
    /// another tenant is REFUSED with `ConfigError`, never silently overridden (it would deploy
    /// code a tenant wrote into a tenant it named) and never silently honoured (it would let a
    /// caller deploy into a tenant it is not). The same rule as
    /// `VirtualActorManager::register_virtual_actor`.
    ///
    /// # Errors
    /// `ConfigError` for a different tenant in the spec, or when the application was bound to
    /// another tenant before.
    pub fn bind_tenant(&self, tenant_id: &str) -> Result<(), ApplicationError> {
        let named = self.spec.tenant_id.as_str();
        if !named.is_empty() && named != tenant_id {
            return Err(ApplicationError::ConfigError(format!(
                "application '{}' names tenant '{named}' but is registered by tenant '{tenant_id}'",
                self.spec.name
            )));
        }
        let bound = self.tenant.get_or_init(|| tenant_id.to_string());
        if bound != tenant_id {
            return Err(ApplicationError::ConfigError(format!(
                "application '{}' is already bound to tenant '{bound}', not '{tenant_id}'",
                self.spec.name
            )));
        }
        Ok(())
    }

    /// The tenant the application's actors belong to: the registering tenant once bound, else
    /// the one the spec names (empty for an unregistered application with no tenant in its spec).
    pub fn tenant_id(&self) -> &str {
        self.tenant
            .get()
            .map_or(self.spec.tenant_id.as_str(), String::as_str)
    }

    /// Takes the supervisor-tree outcomes recorded since the last call.
    pub fn take_lifecycle_report(&self) -> LifecycleReport {
        std::mem::take(
            &mut *self
                .lifecycle_report
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    fn record_tree_shutdown(&self, outcome: PhaseOutcome) {
        self.lifecycle_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tree_shutdown = Some(outcome);
    }

    fn record_tree_init(&self, outcome: PhaseOutcome) {
        self.lifecycle_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tree_init = Some(outcome);
    }

    /// Get application specification
    pub fn spec(&self) -> &ApplicationSpec {
        &self.spec
    }

    /// Get environment variables from application spec
    ///
    /// Returns the environment variables defined in the ApplicationSpec.
    /// Applications can use these during start() to configure themselves.
    pub fn env(&self) -> &std::collections::HashMap<String, String> {
        &self.spec.env
    }

    /// Starts the application's supervision tree: a root `Supervisor` whose children are the
    /// spec's actors, a `role: "supervisor"` child being a child `Supervisor` of its own.
    ///
    /// ## Design Notes
    /// - The spec's strategy, restart policies, shutdown timeouts and ordered stop apply because
    ///   the tree is a real supervision tree; factory-spawned children would have none of them.
    /// - Every child's class must be in the locator's behavior registry under the application's
    ///   tenant and name, or the start fails naming it; a restart rebuilds the child from it.
    /// - Native applications that spawn their actors directly use a spec without children.
    async fn initialize_supervisor_tree(
        &self,
        node: Arc<dyn ApplicationNode>,
        service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
        supervisor_spec: &SupervisorSpec,
    ) -> Result<Vec<String>, ApplicationError> {
        info!(
            application = %self.spec.name,
            strategy = ?supervisor_spec.strategy,
            children_count = supervisor_spec.children.len(),
            "Initializing supervisor tree"
        );

        // A spec without children needs no supervisor.
        if supervisor_spec.children.is_empty() {
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    application = %self.spec.name,
                    "No actors were spawned — supervisor tree is empty"
                );
            }
            return Ok(Vec::new());
        }
        let build = TreeBuild::new(self, node.id(), service_locator.clone());
        let assembly = TreeAssembly {
            application: &self.spec.name,
            namespace: &build.namespace,
            node_id: &build.node_id,
            service_locator,
            scope: build.scope.clone(),
            workers: &build,
        };
        let root_label = ActorId::new(
            &ulid::Ulid::new().to_string(),
            ROOT_SUPERVISOR_CLASS,
            &self.spec.name,
            node.id(),
        )
        .map_err(|e| ApplicationError::ConfigError(format!("root supervisor id: {e}")))?;
        let (root, event_rx) = assembly.new_supervisor(root_label, supervisor_spec).await?;
        // Installed before any child starts: the drain must run from the first event, and a
        // start that fails part-way leaves the tree where `stop` (the manager's rollback) finds it.
        self.install_root_supervisor(root.clone(), event_rx).await;

        let mut children = Vec::new();
        crate::child_spec_util::collect_child_specs(supervisor_spec, &mut children);
        // A definition makes its instances virtual: the inventory slot outlives a stop. Only
        // children that declare the facet get one, so a plain child frees its slot at stop.
        children.retain(|child| crate::child_spec_util::virtual_actor_facet(child).is_some());
        let tenant = self.tenant_id();
        crate::child_spec_util::register_virtual_definitions(
            &assembly.service_locator,
            &children,
            &self.spec.name,
            tenant,
        )
        .await?;

        let mut actor_ids = Vec::new();
        let outcome = assembly
            .add_children(&root, supervisor_spec, &mut actor_ids)
            .await;
        self.spawned_actor_ids
            .write()
            .await
            .extend(actor_ids.iter().cloned());
        outcome?;

        info!(
            application = %self.spec.name,
            actor_count = actor_ids.len(),
            "Supervisor tree initialized"
        );
        Ok(actor_ids)
    }

    /// Publishes the root supervisor (`stop` finds it there) and drains its events.
    async fn install_root_supervisor(
        &self,
        supervisor: Supervisor,
        mut event_rx: tokio::sync::mpsc::Receiver<plexspaces_actor::SupervisorEvent>,
    ) {
        // A tree a failed start left behind must not outlive its replacement.
        let previous = self.root_supervisor.install(supervisor);
        if let Some(previous) = previous {
            if let Err(e) = previous.shutdown().await {
                warn!(application = %self.spec.name, error = %e, "Previous tree did not stop");
            }
        }
        if let Some(old_drain) = self.event_drain.write().await.take() {
            old_drain.abort();
        }
        // Nobody subscribes to a spec tree's events; the drain keeps the channel from filling.
        // Health does not read them: the supervisor latches a lost child where it happens.
        let drain = tokio::spawn(async move { while event_rx.recv().await.is_some() {} });
        *self.event_drain.write().await = Some(drain);
    }
}

/// How stopping one leftover actor ended.
enum ActorStop {
    Stopped,
    Failed(String),
    /// The deadline passed first.
    Late,
}

/// Behavior class of a spec tree's root supervisor; its instance name is a ULID, so it never
/// collides with a declared child's name.
const ROOT_SUPERVISOR_CLASS: &str = "application_supervisor";

/// What building one application's supervision tree needs; cloned into every child's start
/// function, which a supervisor calls again on each restart.
#[derive(Clone)]
struct TreeBuild {
    namespace: String,
    node_id: String,
    factory: Arc<plexspaces_actor::actor_factory_impl::ActorFactoryImpl>,
    /// The application's tenant and namespace; every child is built and supervised in it.
    scope: plexspaces_actor::RequestContext,
}

impl TreeBuild {
    fn new(
        app: &SpecApplication,
        node_id: &str,
        service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
    ) -> Self {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        // tenant-source: the application's own tenant and name (an application id is a
        // namespace); the application starts its own actors, no caller is involved.
        let scope =
            RequestContext::new_without_auth(app.tenant_id().to_string(), app.spec.name.clone());
        Self {
            namespace: app.spec.name.clone(),
            node_id: node_id.to_string(),
            factory: Arc::new(plexspaces_actor::actor_factory_impl::ActorFactoryImpl::new(
                service_locator,
                None,
            )),
            scope,
        }
    }
}

impl WorkerSpecs for TreeBuild {
    /// The supervisor's child spec of a worker: the proto spec (restart policy, backoff,
    /// shutdown timeout, facets) plus the start function a restart calls again.
    fn worker_spec(
        &self,
        child: &ChildSpec,
    ) -> Result<plexspaces_actor::ChildSpec, ApplicationError> {
        use plexspaces_actor::RequestContextExt;
        let identity = crate::child_spec_util::require_child_identity(child)?;
        // The namespace is always the application name.
        let spawn_spec = crate::child_spec_util::child_build_spec(
            child,
            &self.namespace,
            self.scope.tenant_id(),
        );
        let (namespace, node_id) = (&self.namespace, &self.node_id);
        let expected_id =
            ActorId::from_actor_identity(identity, namespace, node_id).map_err(|e| {
                ApplicationError::ConfigError(format!("child '{}': {e}", identity.name))
            })?;
        // Shared, not copied, on every (re)start: the spec carries the child's args bytes.
        let (build, spawn_spec) = (Arc::new(self.clone()), Arc::new(spawn_spec));
        let start_fn: plexspaces_actor::StartFn = Arc::new(move || {
            let (build, spawn_spec, expected_id) = (
                Arc::clone(&build),
                Arc::clone(&spawn_spec),
                expected_id.clone(),
            );
            Box::pin(async move {
                let actor = build.build_worker(&spawn_spec, &expected_id).await?;
                Ok(plexspaces_actor::StartedChild::Worker {
                    actor: Box::new(actor),
                })
            })
        });
        plexspaces_actor::ChildSpec::from_proto(child.clone(), start_fn, namespace, node_id)
            .map_err(|e| ApplicationError::ConfigError(format!("child '{}': {e}", identity.name)))
    }
}

impl TreeBuild {
    /// Builds one unstarted worker without its facets (the supervisor attaches them, so a
    /// restart cannot attach them twice); the supervisor starts it.
    async fn build_worker(
        &self,
        spawn_spec: &plexspaces_actor::ActorSpawnSpec,
        expected_id: &ActorId,
    ) -> Result<plexspaces_actor::ActorInstance, plexspaces_actor::ActorError> {
        let actor = self
            .factory
            .build_actor_from_spec(&self.scope, spawn_spec)
            .await
            .map_err(|e| {
                use plexspaces_actor::{ActorError, ActorFactoryError};
                // Kept typed so the supervisor reports the cap or the missing class, not a
                // generic spawn failure.
                match e {
                    ActorFactoryError::LimitReached(text) => ActorError::LimitReached(text),
                    ActorFactoryError::ClassNotRegistered(class) => {
                        ActorError::ClassNotRegistered(class)
                    }
                    other => ActorError::BehaviorError(other.to_string()),
                }
            })?;
        // The supervisor keys the child by the spec's id; a different built id would leave its
        // registry entry and its supervision entry naming different actors.
        if actor.id() != expected_id {
            return Err(plexspaces_actor::ActorError::InvalidState(format!(
                "built actor {} is not the supervised child {expected_id}",
                actor.id()
            )));
        }
        Ok(actor)
    }
}

impl SpecApplication {
    /// Shuts the supervisor tree down top-down (`Supervisor::shutdown_by` stops each child, which
    /// runs its facet hooks), then aborts the root supervisor task. A failure is recorded in the
    /// lifecycle report and logged. Returns whether the tree stopped every child: only then is
    /// there nothing left for the one-by-one backstop, whose per-actor stop of an already-gone
    /// virtual actor can outlast a deadline the tree used up.
    async fn shutdown_supervisor_tree(&self, deadline: tokio::time::Instant) -> bool {
        let mut stopped = false;
        if let Some(root_supervisor) = self.root_supervisor.get() {
            let supervisor_shutdown_start = std::time::Instant::now();

            let shutdown_result = root_supervisor.shutdown_by(deadline).await;

            if let Err(e) = shutdown_result {
                error!(
                    application = %self.spec.name,
                    error = %e,
                    "Failed to shutdown supervisor hierarchy"
                );
                self.record_tree_shutdown(PhaseOutcome {
                    duration: supervisor_shutdown_start.elapsed(),
                    error_type: Some(e.code().as_str_name()),
                });
            } else {
                let supervisor_shutdown_duration = supervisor_shutdown_start.elapsed();
                self.record_tree_shutdown(PhaseOutcome {
                    duration: supervisor_shutdown_duration,
                    error_type: None,
                });

                stopped = true;
                info!(
                    application = %self.spec.name,
                    duration_ms = supervisor_shutdown_duration.as_millis(),
                    "Supervisor hierarchy shutdown complete"
                );
            }
        }

        // Abort supervisor handle if still running
        if let Some(handle) = self.event_drain.write().await.take() {
            handle.abort();
        }
        stopped
    }

    /// Stops every spawned actor, newest first, each bounded by `deadline`. Returns the failures
    /// (one text per actor that errored or was not stopped in time).
    async fn stop_spawned_actors(&self, deadline: tokio::time::Instant) -> Vec<String> {
        // Get node reference
        let node = {
            let node_ref = self.node.read().await;
            node_ref.clone()
        };

        // Graceful shutdown: stop all spawned actors
        let actor_ids = {
            let spawned = self.spawned_actor_ids.read().await;
            spawned.clone()
        };

        if actor_ids.is_empty() {
            return Vec::new();
        }
        // A missing node or locator is a failure to record: `stop` still resets the application.
        let Some(node) = node else {
            return vec!["Node reference not available".to_string()];
        };
        let Some(service_locator) = node.service_locator() else {
            return vec!["ServiceLocator not available from node".to_string()];
        };

        let errors = self
            .stop_actors_newest_first(&service_locator, &actor_ids, deadline)
            .await;

        if !errors.is_empty() {
            warn!(
                application = %self.spec.name,
                error_count = errors.len(),
                "Some actors failed to stop: {}",
                errors.join(", ")
            );
        }
        errors
    }

    /// Stops `actor_ids` in reverse order through the actor factory, each bounded by `deadline`.
    /// Owns the per-actor stop loop of `stop_spawned_actors`; returns the failure texts.
    async fn stop_actors_newest_first(
        &self,
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        actor_ids: &[String],
        deadline: tokio::time::Instant,
    ) -> Vec<String> {
        use plexspaces_actor::{RequestContext, RequestContextExt};

        let Some(actor_factory) = service_locator.get_actor_factory().await else {
            return vec!["ActorFactory not available from ServiceLocator".to_string()];
        };

        // tenant-source: the application's own tenant and name (an application id is a
        // namespace); the application stops its own actors, no caller is involved.
        let ctx =
            RequestContext::new_without_auth(self.tenant_id().to_string(), self.spec.name.clone());

        let mut errors = Vec::new();
        let mut late = Vec::new();
        for actor_id in actor_ids.iter().rev() {
            let actor_id = match plexspaces_actor::ActorId::from_canonical(actor_id) {
                Ok(parsed) => parsed,
                Err(e) => {
                    errors.push(format!("{actor_id}: invalid canonical actor ID: {e}"));
                    continue;
                }
            };
            match self
                .stop_one_actor(actor_factory.as_ref(), &ctx, &actor_id, deadline)
                .await
            {
                ActorStop::Stopped => {}
                ActorStop::Failed(text) => errors.push(text),
                ActorStop::Late => late.push(actor_id),
            }
        }
        // One entry and one log line however many actors ran out of time: a tree of thousands
        // would otherwise flood both.
        if let Some(first) = late.first() {
            error!(
                application = %self.spec.name,
                count = late.len(),
                first = %first,
                "Actors were not stopped by the deadline"
            );
            let count = late.len();
            errors.push(format!(
                "{count} actors not stopped by the deadline, first {first}"
            ));
        }
        errors
    }

    /// Stops one actor bounded by `deadline`.
    async fn stop_one_actor(
        &self,
        actor_factory: &dyn plexspaces_actor::ActorFactory,
        ctx: &plexspaces_actor::RequestContext,
        actor_id: &plexspaces_actor::ActorId,
        deadline: tokio::time::Instant,
    ) -> ActorStop {
        // Bounded by the deadline: a stop that joins a teardown that never ends
        // (the actor the tree just force-stopped) must not hold the application.
        match tokio::time::timeout_at(deadline, actor_factory.stop_actor(ctx, actor_id)).await {
            Ok(Ok(())) => ActorStop::Stopped,
            // The supervision tree stops its children first; this loop is the backstop for the
            // ones it left, so an actor that is already gone is a success.
            Ok(Err(e)) if crate::child_spec_util::is_actor_not_found(&e) => ActorStop::Stopped,
            Ok(Err(e)) => {
                error!(
                    application = %self.spec.name,
                    actor_id = %actor_id,
                    error = %e,
                    "Failed to stop actor"
                );
                ActorStop::Failed(format!("{}: {}", actor_id, e))
            }
            Err(_) => ActorStop::Late,
        }
    }

    /// Validates and spawns the supervisor tree if the spec has one; returns the actor count.
    /// Owns the tree-initialization phase (and its metrics) of `start`.
    async fn validate_and_start_supervisor_tree(
        &self,
        node: &Arc<dyn ApplicationNode>,
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
    ) -> Result<u32, ApplicationError> {
        let Some(ref supervisor_spec) = self.spec.supervisor else {
            debug!(
                application = %self.spec.name,
                "No supervisor spec provided, application has no actors"
            );
            return Ok(0);
        };
        let startup_start = std::time::Instant::now();

        // Shape first and without recursion: the per-child validation below recurses.
        let limits = crate::child_spec_util::TreeLimits::from_config(
            service_locator
                .get_node_config()
                .await
                .and_then(|c| c.supervision_limits)
                .as_ref(),
        );
        crate::child_spec_util::validate_tree_shape(&self.spec.name, supervisor_spec, &limits)?;
        Self::validate_supervisor_spec_static(&self.spec.name, supervisor_spec)?;
        crate::child_spec_util::validate_declared_facets(service_locator, supervisor_spec).await?;

        let started = self
            .initialize_supervisor_tree(node.clone(), service_locator.clone(), supervisor_spec)
            .await;
        // The error stays as it is: its variant (limit, config, spawn) decides the deploy
        // answer, and its text already names the child.
        let actor_ids = started.inspect_err(|e| {
            error!(
                application = %self.spec.name,
                error = %e,
                "Failed to initialize supervisor tree"
            );
            self.record_tree_init(PhaseOutcome {
                duration: startup_start.elapsed(),
                error_type: Some(e.code().as_str_name()),
            });
        })?;

        let actor_count = actor_ids.len() as u32;

        let startup_duration = startup_start.elapsed();
        self.record_tree_init(PhaseOutcome {
            duration: startup_duration,
            error_type: None,
        });

        info!(
            application = %self.spec.name,
            actor_count = actor_count,
            duration_ms = startup_duration.as_millis(),
            "Supervisor tree initialized successfully with validation"
        );

        Ok(actor_count)
    }

    /// Forgets the actors and the node after a stop, and marks the application not running.
    async fn reset_after_stop(&self) {
        // Clear spawned actor IDs
        {
            let mut spawned = self.spawned_actor_ids.write().await;
            spawned.clear();
        }

        // The stopped tree is gone: a later start builds a new one.
        self.root_supervisor.clear();

        // Clear node reference
        {
            let mut node_ref = self.node.write().await;
            *node_ref = None;
        }

        // Mark as stopped
        {
            let mut is_running = self.is_running.write().await;
            *is_running = false;
        }
    }
}

#[async_trait]
impl Application for SpecApplication {
    fn name(&self) -> &str {
        &self.spec.name
    }

    fn take_lifecycle_report(&self) -> Option<LifecycleReport> {
        Some(SpecApplication::take_lifecycle_report(self))
    }

    fn supervisor_spec(&self) -> Option<&plexspaces_proto::supervision::v1::SupervisorSpec> {
        self.spec.supervisor.as_ref()
    }

    fn settings(&self) -> crate::ApplicationSettings<'_> {
        crate::ApplicationSettings::from_spec(&self.spec)
    }

    fn version(&self) -> &str {
        &self.spec.version
    }

    async fn start(&mut self, node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        {
            let is_running = self.is_running.read().await;
            if *is_running {
                return Err(ApplicationError::InvalidState {
                    application: self.spec.name.clone(),
                    state: ApplicationState::ApplicationStateRunning,
                    expected: ApplicationState::ApplicationStateCreated,
                });
            }
        }

        info!(
            application = %self.spec.name,
            version = %self.spec.version,
            env_var_count = self.spec.env.len(),
            "Starting application"
        );

        // Log environment variables (at debug level to avoid cluttering logs)
        if !self.spec.env.is_empty() {
            debug!(
                application = %self.spec.name,
                env_vars = ?self.spec.env.keys().collect::<Vec<_>>(),
                "Application environment variables available"
            );
        }

        // Store node reference for shutdown
        {
            let mut node_ref = self.node.write().await;
            *node_ref = Some(node.clone());
        }

        // Get ServiceLocator from node
        let service_locator = node.service_locator().ok_or_else(|| {
            ApplicationError::StartupFailed("ServiceLocator not available from node".to_string())
        })?;

        // Initialize supervisor tree if specified — validates spec then spawns actors
        let actor_count = self
            .validate_and_start_supervisor_tree(&node, &service_locator)
            .await?;

        // Actor counts are automatically tracked by ActorRegistry when actors are spawned

        // Mark as running
        {
            let mut is_running = self.is_running.write().await;
            *is_running = true;
        }

        info!(
            application = %self.spec.name,
            actor_count = actor_count,
            "Application started successfully"
        );

        Ok(())
    }

    async fn stop(&mut self, limit: std::time::Duration) -> Result<(), ApplicationError> {
        let deadline = tokio::time::Instant::now()
            + plexspaces_common::release_config::bounded_shutdown_limit(limit);
        {
            let is_running = self.is_running.read().await;
            // A start that failed part-way left its tree and actors: stop cleans them up, as the
            // manager's rollback after a failed start requires.
            let left_behind = !self.spawned_actor_ids.read().await.is_empty()
                || self.root_supervisor.is_installed();
            if !*is_running && !left_behind {
                return Err(ApplicationError::InvalidState {
                    application: self.spec.name.clone(),
                    state: ApplicationState::ApplicationStateStopped,
                    expected: ApplicationState::ApplicationStateRunning,
                });
            }
        }

        info!(
            application = %self.spec.name,
            "Stopping application"
        );

        let tree_stopped = self.shutdown_supervisor_tree(deadline).await;
        let errors = if tree_stopped {
            Vec::new()
        } else {
            self.stop_spawned_actors(deadline).await
        };
        self.reset_after_stop().await;

        if !errors.is_empty() {
            // The manager records a stop that left actors behind as failed, not stopped.
            return Err(ApplicationError::ShutdownFailed(format!(
                "Application '{}' left actors running: {}",
                self.spec.name,
                errors.join(", ")
            )));
        }

        info!(
            application = %self.spec.name,
            "Application stopped successfully"
        );

        Ok(())
    }

    async fn tree_failure(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.root_supervisor.failure()
    }

    async fn health_check(&self) -> HealthStatus {
        let is_running = self.is_running.read().await;
        if *is_running && !self.root_supervisor.has_failed() {
            HealthStatus::HealthStatusHealthy
        } else {
            HealthStatus::HealthStatusUnhealthy
        }
    }

    async fn bind_registration(
        &self,
        tenant_id: &str,
        _name: &str,
    ) -> Result<(), ApplicationError> {
        // Stamps the verified tenant into a spec that names none and refuses a spec that names
        // another tenant (see `SpecApplication::bind_tenant`).
        self.bind_tenant(tenant_id)
    }

    fn declared_spec(&self) -> Option<&ApplicationSpec> {
        Some(self.spec())
    }
}

impl SpecApplication {
    /// Validate SupervisorSpec and ChildSpecs (Production-grade validation)
    ///
    /// Validates ApplicationSpec/ChildSpec before creating supervisor hierarchy.
    /// Ensures all required fields are present and valid.
    fn validate_supervisor_spec_static(
        app_name: &str,
        supervisor_spec: &SupervisorSpec,
    ) -> Result<(), ApplicationError> {
        // Validate supervision strategy
        use plexspaces_proto::supervision::v1::SupervisionStrategy as ProtoSupervisionStrategy;
        let strategy = supervisor_spec.strategy();
        if strategy == ProtoSupervisionStrategy::SupervisionStrategyUnspecified {
            return Err(ApplicationError::ConfigError(
                "Supervisor spec has unspecified supervision strategy".to_string(),
            ));
        }

        // Validate max_restarts
        if supervisor_spec.max_restarts == 0 {
            return Err(ApplicationError::ConfigError(
                "Supervisor spec max_restarts must be > 0".to_string(),
            ));
        }

        // Validate each child spec
        for (idx, child) in supervisor_spec.children.iter().enumerate() {
            let identity = crate::child_spec_util::require_child_identity(child).map_err(|e| {
                ApplicationError::ConfigError(format!(
                    "{e} (child index {idx}, application '{app_name}')"
                ))
            })?;

            // A supervised child starts with the tree and lives as long as its supervisor
            // says; lazy virtual-actor activation and passivation cannot apply to it.
            let lazy = |v: &String| v.eq_ignore_ascii_case("lazy");
            if crate::child_spec_util::virtual_actor_facet(child)
                .is_some_and(|f| f.config.get("activation_strategy").is_some_and(lazy))
            {
                return Err(ApplicationError::ConfigError(format!(
                    "Child '{}' in application '{}' declares a lazy virtual_actor; a supervised \
                     child starts with its tree, use activation_strategy eager or prewarm",
                    identity.name, app_name
                )));
            }

            // Validate restart policy
            use plexspaces_proto::supervision::v1::RestartPolicy as ProtoRestartPolicy;
            let restart = child.restart();
            if restart == ProtoRestartPolicy::RestartPolicyUnspecified {
                return Err(ApplicationError::ConfigError(format!(
                    "Child '{}' at index {} has unspecified restart policy in application '{}'",
                    identity.name, idx, app_name
                )));
            }

            // Validate nested supervisor spec if child is a supervisor
            if child.role == "supervisor" {
                if child.supervisor.is_none() {
                    return Err(ApplicationError::ConfigError(format!(
                        "Child supervisor '{}' at index {} missing supervisor specification in application '{}'",
                        identity.name, idx, app_name
                    )));
                }
                // Recursively validate nested supervisor
                if let Some(ref nested_spec) = child.supervisor {
                    // Recursive validation
                    Self::validate_supervisor_spec_static(app_name, nested_spec)?;
                }
            }
        }

        // OBSERVABILITY: Log validation success
        debug!(
            application = %app_name,
            children_count = supervisor_spec.children.len(),
            "Supervisor spec validation passed"
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use plexspaces_proto::application::v1::{ApplicationSpec, ApplicationType};
    use plexspaces_proto::supervision::v1::{
        ChildSpec, RestartPolicy, SupervisionStrategy, SupervisorSpec,
    };
    use prost_types::Duration as ProtoDuration;

    /// Mock ApplicationNode for testing
    struct MockNode {
        id: String,
        addr: String,
        service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
        /// The same locator by its concrete type, to swap the actor factory after a start.
        concrete_locator: Arc<plexspaces_services::ServiceLocatorImpl>,
    }

    impl MockNode {
        async fn new(id: impl Into<String>) -> Self {
            Self::with_release(id, None).await
        }

        /// A node whose registry caps every tenant at `max_actors`.
        async fn with_actor_cap(id: impl Into<String>, max_actors: u32) -> Self {
            let release = plexspaces_proto::node::v1::ReleaseSpec {
                node: Some(plexspaces_proto::node::v1::NodeConfig {
                    actor_quota: Some(plexspaces_proto::node::v1::ActorQuota {
                        default_max_actors: max_actors,
                        tenant_overrides: Default::default(),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            Self::with_release(id, Some(release)).await
        }

        /// A node whose supervision trees may nest `max_depth` deep and hold `max_children`.
        async fn with_tree_limits(
            id: impl Into<String>,
            max_depth: u32,
            max_children: u32,
        ) -> Self {
            let release = plexspaces_proto::node::v1::ReleaseSpec {
                node: Some(plexspaces_proto::node::v1::NodeConfig {
                    supervision_limits: Some(plexspaces_proto::node::v1::SupervisionLimits {
                        max_tree_depth: max_depth,
                        max_tree_children: max_children,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            Self::with_release(id, Some(release)).await
        }

        async fn with_release(
            id: impl Into<String>,
            release: Option<plexspaces_proto::node::v1::ReleaseSpec>,
        ) -> Self {
            use plexspaces_node::create_default_service_locator;
            let id_str = id.into();
            let service_locator =
                create_default_service_locator(Some(id_str.clone()), release).await.expect("default service locator");

            // Register ActorFactory for tests (required by
            // SpecApplication::initialize_supervisor_tree)
            use plexspaces_actor::actor_factory_impl::ActorFactoryImpl;
            let sl_trait: Arc<dyn plexspaces_actor::ServiceLocator> = service_locator.clone();
            let actor_factory_impl = ActorFactoryImpl::new_arc(sl_trait, None).await;
            let factory: Arc<dyn plexspaces_actor::ActorFactory> = actor_factory_impl.clone();
            service_locator.register_actor_factory(factory).await;

            Self {
                id: id_str.clone(),
                addr: "0.0.0.0:8000".to_string(),
                service_locator: service_locator.clone(),
                concrete_locator: service_locator,
            }
        }
    }

    #[async_trait]
    impl ApplicationNode for MockNode {
        fn id(&self) -> &str {
            &self.id
        }

        fn listen_addr(&self) -> &str {
            &self.addr
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.service_locator.clone())
        }
    }

    /// Create a test ApplicationSpec with supervisor tree
    fn create_test_spec_with_supervisor() -> ApplicationSpec {
        ApplicationSpec {
            name: "test-app".to_string(),
            version: "0.1.0".to_string(),
            tenant_id: "test-tenant".to_string(),
            description: "Test application".to_string(),
            r#type: ApplicationType::ApplicationTypeActive as i32,
            dependencies: vec![],
            env: std::collections::HashMap::new(),
            supervisor: Some(SupervisorSpec {
                strategy: SupervisionStrategy::SupervisionStrategyOneForOne as i32,
                max_restarts: 3,
                max_restart_window: Some(ProtoDuration {
                    seconds: 5,
                    nanos: 0,
                }),
                children: vec![
                    ChildSpec {
                        actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                            name: "worker1".to_string(),
                            actor_type: "worker1".to_string(),
                        }),
                        role: "worker".to_string(),
                        restart: RestartPolicy::RestartPolicyPermanent as i32,
                        shutdown_timeout: Some(ProtoDuration {
                            seconds: 10,
                            nanos: 0,
                        }),
                        ..Default::default()
                    },
                    ChildSpec {
                        actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                            name: "worker2".to_string(),
                            actor_type: "worker2".to_string(),
                        }),
                        role: "worker".to_string(),
                        restart: RestartPolicy::RestartPolicyTransient as i32,
                        shutdown_timeout: Some(ProtoDuration {
                            seconds: 5,
                            nanos: 0,
                        }),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            enabled: true,
            auto_start: true,
            shutdown_timeout: Some(ProtoDuration {
                seconds: 60,
                nanos: 0,
            }),
            metadata: None,
            seed_nodes: vec![],
            required_service_links: vec![],
            allowed_namespaces: vec![],
            static_mount: String::new(),
            start_timeout: None,
            restart_policy: None,
        }
    }

    /// Create a test ApplicationSpec without supervisor
    fn create_test_spec_no_supervisor() -> ApplicationSpec {
        ApplicationSpec {
            name: "test-app".to_string(),
            version: "0.1.0".to_string(),
            tenant_id: "test-tenant".to_string(),
            description: "Test application".to_string(),
            r#type: ApplicationType::ApplicationTypeLibrary as i32,
            dependencies: vec![],
            env: std::collections::HashMap::new(),
            supervisor: None,
            enabled: true,
            auto_start: true,
            shutdown_timeout: Some(ProtoDuration {
                seconds: 60,
                nanos: 0,
            }),
            metadata: None,
            seed_nodes: vec![],
            required_service_links: vec![],
            allowed_namespaces: vec![],
            static_mount: String::new(),
            start_timeout: None,
            restart_policy: None,
        }
    }

    /// Test: Create SpecApplication
    #[test]
    fn test_create_spec_application() {
        let spec = create_test_spec_no_supervisor();
        let app = SpecApplication::new(spec);

        assert_eq!(app.name(), "test-app");
        assert_eq!(app.version(), "0.1.0");
    }

    #[test]
    fn the_dependencies_of_the_spec_are_the_dependencies_of_the_application() {
        let spec = ApplicationSpec {
            dependencies: vec!["db".to_string(), "cache".to_string()],
            ..create_test_spec_no_supervisor()
        };

        assert_eq!(
            SpecApplication::new(spec).settings().dependencies,
            ["db", "cache"]
        );
        let no_supervisor = SpecApplication::new(create_test_spec_no_supervisor());
        assert!(no_supervisor.settings().dependencies.is_empty());
    }

    #[test]
    fn the_start_timeout_of_the_spec_is_the_start_timeout_of_the_application() {
        let spec = ApplicationSpec {
            start_timeout: Some(ProtoDuration {
                seconds: 90,
                nanos: 0,
            }),
            ..create_test_spec_no_supervisor()
        };

        assert_eq!(
            SpecApplication::new(spec)
                .settings()
                .start_timeout
                .map(|d| d.seconds),
            Some(90)
        );
        let no_supervisor = SpecApplication::new(create_test_spec_no_supervisor());
        assert!(no_supervisor.settings().start_timeout.is_none());
    }

    /// Test: Start application without supervisor spec
    #[tokio::test]
    async fn test_start_application_no_supervisor() {
        let spec = create_test_spec_no_supervisor();
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);

        app.start(node).await.unwrap();

        // Verify application is running
        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusHealthy);
    }

    /// Test: Start application with supervisor spec (validates but doesn't spawn)
    #[tokio::test]
    async fn test_start_application_with_supervisor() {
        let spec = create_test_spec_with_supervisor();
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;

        app.start(node.clone()).await.unwrap();

        assert_eq!(app.health_check().await, HealthStatus::HealthStatusHealthy);
        assert_eq!(app.spawned_actor_ids.read().await.len(), 2);
    }

    /// Registers `classes` in the scope the application `namespace` spawns its children in.
    async fn register_mock_classes(node: &MockNode, namespace: &str, classes: &[&str]) {
        use plexspaces_actor::RequestContextExt;
        let registry = node.service_locator.get_behavior_registry().await.unwrap();
        let scope = plexspaces_actor::RequestContext::new_without_auth(
            "test-tenant".to_string(),
            namespace.to_string(),
        );
        for class in classes {
            registry
                .register_simple(&scope, namespace, class.to_string(), || async {
                    Ok(Box::new(plexspaces_actor::behavior::MockBehavior::new())
                        as Box<dyn plexspaces_actor::Actor>)
                })
                .await
                .unwrap();
        }
    }

    /// A start dropped while a nested supervisor is still starting its children (the manager's
    /// start timeout or a shutdown) must not leave the children it already started running.
    #[tokio::test]
    async fn a_start_dropped_inside_a_nested_supervisor_leaves_no_running_child() {
        use plexspaces_actor::RequestContextExt;
        fn child(name: &str, role: &str) -> ChildSpec {
            ChildSpec {
                actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: name.to_string(),
                    actor_type: name.to_string(),
                }),
                role: role.to_string(),
                restart: RestartPolicy::RestartPolicyPermanent as i32,
                ..Default::default()
            }
        }
        let mut inner = child("inner", "supervisor");
        inner.supervisor = Some(SupervisorSpec {
            strategy: SupervisionStrategy::SupervisionStrategyOneForOne as i32,
            max_restarts: 3,
            max_restart_window: Some(ProtoDuration {
                seconds: 5,
                nanos: 0,
            }),
            children: vec![child("fast", "worker"), child("stuck", "worker")],
            ..Default::default()
        });
        let mut spec = create_test_spec_with_supervisor();
        spec.supervisor.as_mut().unwrap().children = vec![inner];
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["fast"]).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let scope = plexspaces_actor::RequestContext::new_without_auth(
            "test-tenant".to_string(),
            "test-app".to_string(),
        );
        node.service_locator
            .get_behavior_registry()
            .await
            .unwrap()
            .register_simple(&scope, "test-app", "stuck".to_string(), move || {
                let entered = entered_tx.lock().unwrap().take();
                async move {
                    if let Some(entered) = entered {
                        entered.send(()).ok();
                    }
                    std::future::pending::<()>().await;
                    unreachable!("the start is dropped while this constructor waits")
                }
            })
            .await
            .unwrap();
        let registry = node.service_locator.actor_registry().await.unwrap();
        let mut app = SpecApplication::new(spec);
        // The manager drops a start at its timeout and then stops the application.
        tokio::select! {
            _ = app.start(node.clone()) => panic!("the second child never finishes starting"),
            entered = entered_rx => entered.expect("the second child began to start"),
        }

        app.stop(std::time::Duration::from_secs(5)).await.unwrap();

        let fast = ActorId::new("fast", "fast", "test-app", "test-node").unwrap();
        assert!(
            registry.lookup_actor(&scope, &fast).await.is_none(),
            "a child started by a dropped start is still running"
        );
    }

    /// A child whose class nobody registered fails the start and names the class.
    #[tokio::test]
    async fn a_child_with_an_unregistered_class_fails_the_start_naming_the_class() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1"]).await;

        let error = app.start(node).await.unwrap_err();

        assert!(
            matches!(&error, ApplicationError::ConfigError(text)
                if text.contains("worker2") && text.contains("is not registered")),
            "{error:?}"
        );
    }

    /// The manager rolls back a failed start with `stop`: it must find and stop the child that
    /// had been spawned before the failing one, and then report nothing left to stop.
    #[tokio::test]
    async fn stop_after_a_failed_start_stops_the_children_spawned_before_the_failure() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1"]).await;
        app.start(node).await.unwrap_err();
        assert_eq!(app.spawned_actor_ids.read().await.len(), 1);

        app.stop(std::time::Duration::from_secs(5)).await.unwrap();

        assert!(app.spawned_actor_ids.read().await.is_empty());
        let again = app
            .stop(std::time::Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            matches!(again, ApplicationError::InvalidState { .. }),
            "{again}"
        );
    }

    /// A child refused by the tenant's actor cap fails the start with the typed refusal, so a
    /// deploy answers RESOURCE_EXHAUSTED like it does for a WASM application.
    #[tokio::test]
    async fn a_child_over_the_actor_cap_fails_the_start_with_the_typed_refusal() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::with_actor_cap("test-node", 1).await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;

        let result = app.start(node).await;

        assert!(
            matches!(
                result,
                Err(ApplicationError::ActorLimitReached(
                    "the actor limit of the tenant is reached"
                ))
            ),
            "{result:?}"
        );
    }

    /// Test: Start already running application fails
    #[tokio::test]
    async fn test_start_already_running_application_fails() {
        let spec = create_test_spec_no_supervisor();
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);

        app.start(node.clone()).await.unwrap();

        // Try to start again
        let result = app.start(node).await;
        assert!(matches!(
            result,
            Err(ApplicationError::InvalidState {
                state: ApplicationState::ApplicationStateRunning,
                ..
            })
        ));
    }

    /// Test: Stop application gracefully
    #[tokio::test]
    async fn test_stop_application() {
        let spec = create_test_spec_no_supervisor();
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);

        app.start(node.clone()).await.unwrap();
        app.stop(std::time::Duration::from_secs(5)).await.unwrap();

        // Verify application is stopped
        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusUnhealthy);
    }

    #[tokio::test]
    async fn stop_ends_a_child_that_never_finishes_by_the_limit_not_by_its_own_long_timeout() {
        use plexspaces_actor::RequestContextExt;
        let mut spec = create_test_spec_with_supervisor();
        for child in &mut spec.supervisor.as_mut().unwrap().children {
            child.shutdown_timeout = Some(ProtoDuration {
                seconds: 600,
                nanos: 0,
            });
        }
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);
        let registry = node.service_locator.get_behavior_registry().await.unwrap();
        let scope = plexspaces_actor::RequestContext::new_without_auth(
            "test-tenant".to_string(),
            "test-app".to_string(),
        );
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        for class in ["worker1", "worker2"] {
            let entered = entered_tx.clone();
            registry
                .register_simple(&scope, "test-app", class.to_string(), move || {
                    let entered = entered.clone();
                    async move {
                        Ok(
                            Box::new(plexspaces_actor::HangsOnTerminate::reporting(entered))
                                as Box<dyn plexspaces_actor::Actor>,
                        )
                    }
                })
                .await
                .unwrap();
        }
        let node_registry = node.service_locator.clone();
        app.start(node).await.unwrap();

        // The guard is far above the limit and far below the children's own timeout; it only
        // turns a stop that ignores the limit into a failure instead of a hang.
        let stopped = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            app.stop(std::time::Duration::from_millis(200)),
        )
        .await;

        // The tree force-stops what outlives the limit, so the stop ends at it with nothing left.
        assert!(matches!(&stopped, Ok(Ok(()))), "{stopped:?}");
        let registry = node_registry.actor_registry().await.unwrap();
        assert!(
            registry.live_actor_entries().await.is_empty(),
            "a hung child was left running"
        );
        // Both children really hung in their cleanup, so the limit is what ended the stop.
        for _ in 0..2 {
            let entered =
                tokio::time::timeout(std::time::Duration::from_secs(30), entered_rx.recv()).await;
            assert!(matches!(entered, Ok(Some(()))), "{entered:?}");
        }
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );
    }

    /// Test: Stop non-running application fails
    #[tokio::test]
    async fn test_stop_non_running_application_fails() {
        let spec = create_test_spec_no_supervisor();
        let mut app = SpecApplication::new(spec);

        let result = app.stop(std::time::Duration::from_secs(5)).await;
        assert!(matches!(
            result,
            Err(ApplicationError::InvalidState {
                ref application,
                state: ApplicationState::ApplicationStateStopped,
                expected: ApplicationState::ApplicationStateRunning,
            }) if application == "test-app"
        ));
    }

    /// Test: Health check for running application
    #[tokio::test]
    async fn test_health_check_running() {
        let spec = create_test_spec_no_supervisor();
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);

        app.start(node).await.unwrap();

        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusHealthy);
    }

    /// Test: Health check for stopped application
    #[tokio::test]
    async fn test_health_check_stopped() {
        let spec = create_test_spec_no_supervisor();
        let app = SpecApplication::new(spec);

        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusUnhealthy);
    }

    /// Test: Supervisor tree validation fails when actor_identity name is empty
    #[tokio::test]
    async fn test_supervisor_tree_empty_child_id_fails() {
        let mut spec = create_test_spec_with_supervisor();
        if let Some(ref mut supervisor) = spec.supervisor {
            if let Some(ref mut id) = supervisor.children[0].actor_identity {
                id.name.clear();
            }
        }

        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);

        let result = app.start(node).await;
        let Err(ApplicationError::ConfigError(msg)) = result else {
            panic!("expected ConfigError, got {result:?}");
        };
        assert_eq!(
            msg,
            "Application configuration error: ChildSpec.actor_identity invalid: Invalid actor name '': must match ^[a-zA-Z0-9][a-zA-Z0-9_-]*$ (max 128 chars) (child index 0, application 'test-app')"
        );
    }

    #[tokio::test]
    async fn a_tree_over_the_node_limits_is_refused_before_any_child_starts() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        // The spec declares two children; the node allows one.
        let node = Arc::new(MockNode::with_tree_limits("limited-node", 0, 1).await);

        let result = app.start(node).await;

        let Err(ApplicationError::ConfigError(msg)) = result else {
            panic!("expected ConfigError, got {result:?}");
        };
        assert!(msg.contains("more than 1 children"), "{msg}");
        assert!(
            app.spawned_actor_ids.read().await.is_empty(),
            "nothing started"
        );
    }

    #[tokio::test]
    async fn a_spec_tree_nested_past_the_node_depth_limit_is_refused_before_any_child_starts() {
        let mut spec = create_test_spec_with_supervisor();
        let root = spec.supervisor.as_mut().unwrap();
        let mut children = std::mem::take(&mut root.children);
        for name in ["inner", "outer"] {
            children = vec![ChildSpec {
                actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: name.to_string(),
                    actor_type: "Supervisor".to_string(),
                }),
                role: "supervisor".to_string(),
                restart: RestartPolicy::RestartPolicyPermanent as i32,
                supervisor: Some(SupervisorSpec {
                    strategy: SupervisionStrategy::SupervisionStrategyOneForOne as i32,
                    max_restarts: 3,
                    max_restart_window: Some(ProtoDuration {
                        seconds: 5,
                        nanos: 0,
                    }),
                    children,
                    ..Default::default()
                }),
                ..Default::default()
            }];
        }
        root.children = children;
        let mut app = SpecApplication::new(spec);
        // Depth 1 allows one nested supervisor; the tree nests two.
        let node = Arc::new(MockNode::with_tree_limits("shallow-node", 1, 100).await);

        let result = app.start(node).await;

        let Err(ApplicationError::ConfigError(msg)) = result else {
            panic!("expected ConfigError, got {result:?}");
        };
        assert!(msg.contains("nests supervisors deeper than 1"), "{msg}");
        assert!(
            app.spawned_actor_ids.read().await.is_empty(),
            "nothing started"
        );
    }

    #[tokio::test]
    async fn a_facet_type_the_node_does_not_provide_fails_the_deploy_before_any_child_starts() {
        let mut spec = create_test_spec_with_supervisor();
        spec.supervisor.as_mut().unwrap().children[1].facets =
            vec![plexspaces_proto::common::v1::Facet {
                r#type: "no_such_facet".to_string(),
                ..Default::default()
            }];
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;

        let result = app.start(node).await;

        let Err(ApplicationError::ConfigError(msg)) = result else {
            panic!("expected ConfigError, got {result:?}");
        };
        assert!(
            msg.contains("'worker2' declares facet 'no_such_facet'"),
            "{msg}"
        );
        assert!(
            app.spawned_actor_ids.read().await.is_empty(),
            "worker1 was never started"
        );
    }

    /// A started two-worker application whose node now stops actors through `factory`.
    async fn started_with_factory(
        factory: Arc<crate::test_stop_factory::RecordingStopFactory>,
    ) -> SpecApplication {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        app.start(node.clone()).await.unwrap();
        node.concrete_locator.register_actor_factory(factory).await;
        // A tree that left its children behind: only then does stop fall back to the factory.
        app.root_supervisor.clear();
        app
    }

    #[tokio::test]
    async fn stop_stops_the_children_newest_first() {
        let factory = Arc::new(crate::test_stop_factory::RecordingStopFactory::default());
        let mut app = started_with_factory(factory.clone()).await;
        let mut spawned = app.spawned_actor_ids.read().await.clone();

        app.stop(std::time::Duration::from_secs(5)).await.unwrap();

        spawned.reverse();
        assert_eq!(factory.stopped(), spawned);
    }

    #[tokio::test]
    async fn stop_names_every_child_that_refused_and_still_ends_the_application() {
        let factory = Arc::new(crate::test_stop_factory::RecordingStopFactory::refusing(
            "boom",
        ));
        let mut app = started_with_factory(factory.clone()).await;

        let failed = app
            .stop(std::time::Duration::from_secs(5))
            .await
            .unwrap_err();

        let ApplicationError::ShutdownFailed(text) = failed else {
            panic!("expected ShutdownFailed, got {failed:?}");
        };
        assert!(text.contains("left actors running"), "{text}");
        assert_eq!(text.matches(": boom").count(), 2, "{text}");
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );
        assert!(app.spawned_actor_ids.read().await.is_empty());
    }

    #[tokio::test]
    async fn actors_left_after_the_deadline_are_one_entry_with_their_count() {
        let factory = Arc::new(crate::test_stop_factory::RecordingStopFactory::hanging());
        let mut app = started_with_factory(factory.clone()).await;
        // Paused only after setup: the node's SQLite registry needs real time to start.
        tokio::time::pause();

        let failed = app
            .stop(std::time::Duration::from_secs(5))
            .await
            .unwrap_err();

        let ApplicationError::ShutdownFailed(text) = failed else {
            panic!("expected ShutdownFailed, got {failed:?}");
        };
        assert_eq!(
            text.matches("not stopped by the deadline").count(),
            1,
            "{text}"
        );
        assert!(
            text.contains("2 actors not stopped by the deadline"),
            "{text}"
        );
        assert_eq!(factory.stopped().len(), 2);
    }

    #[tokio::test]
    async fn installing_a_root_stops_the_tree_a_failed_start_left_behind() {
        use plexspaces_actor::{ActorError, ActorId, ChildSpec, SupervisionStrategy, Supervisor};
        let app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = MockNode::new("test-node").await;
        let registry = node.concrete_locator.actor_registry().await.unwrap();
        let make = |name: &str| {
            Supervisor::new(
                ActorId::new(name, "supervisor", "test-app", "test-node").unwrap(),
                SupervisionStrategy::OneForOne {
                    max_restarts: 1,
                    within_seconds: 60,
                },
                registry.clone(),
                Arc::new(plexspaces_facet::FacetRegistry::new()),
            )
        };
        let (first, first_events) = make("first");
        let first_view = first.clone();
        app.install_root_supervisor(first, first_events).await;
        let (second, second_events) = make("second");

        app.install_root_supervisor(second, second_events).await;

        // A stopped supervisor refuses before it calls the start function.
        let spec = ChildSpec::worker(
            ActorId::new("late", "worker", "test-app", "test-node").unwrap(),
            Arc::new(|| Box::pin(async { Err(ActorError::InvalidState("not reached".into())) })),
        );
        let refused = first_view.add_child(spec).await.unwrap_err();
        assert!(refused.to_string().contains("shutting down"), "{refused}");
    }

    #[tokio::test]
    async fn an_invalid_actor_id_is_recorded_and_the_other_children_are_still_stopped() {
        let factory = Arc::new(crate::test_stop_factory::RecordingStopFactory::default());
        let mut app = started_with_factory(factory.clone()).await;
        let good = app.spawned_actor_ids.read().await[0].clone();
        *app.spawned_actor_ids.write().await = vec![good.clone(), "not-canonical".to_string()];

        let failed = app
            .stop(std::time::Duration::from_secs(5))
            .await
            .unwrap_err();

        let ApplicationError::ShutdownFailed(text) = failed else {
            panic!("expected ShutdownFailed, got {failed:?}");
        };
        assert!(
            text.contains("not-canonical: invalid canonical actor ID"),
            "{text}"
        );
        assert_eq!(factory.stopped(), [good]);
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );
        assert!(app.spawned_actor_ids.read().await.is_empty());
    }

    #[tokio::test]
    async fn a_missing_node_is_recorded_and_the_application_is_still_reset() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        *app.spawned_actor_ids.write().await = vec!["left-behind".to_string()];

        let failed = app
            .stop(std::time::Duration::from_secs(5))
            .await
            .unwrap_err();

        assert!(
            matches!(&failed, ApplicationError::ShutdownFailed(text)
                if text.contains("Node reference not available")),
            "{failed:?}"
        );
        assert!(app.spawned_actor_ids.read().await.is_empty());
    }

    /// The spec with its children moved under a nested supervisor child named "sub".
    fn nested_spec() -> ApplicationSpec {
        let mut spec = create_test_spec_with_supervisor();
        let nested = spec.supervisor.take().unwrap();
        spec.supervisor = Some(SupervisorSpec {
            children: vec![ChildSpec {
                actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: "sub".to_string(),
                    actor_type: "sub".to_string(),
                }),
                role: "supervisor".to_string(),
                restart: RestartPolicy::RestartPolicyPermanent as i32,
                supervisor: Some(nested),
                ..Default::default()
            }],
            ..create_test_spec_with_supervisor().supervisor.unwrap()
        });
        spec
    }

    #[tokio::test]
    async fn a_nested_supervisor_is_a_child_supervisor_that_owns_its_children() {
        let mut app = SpecApplication::new(nested_spec());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;

        app.start(node).await.unwrap();

        let names: Vec<_> = app
            .spawned_actor_ids
            .read()
            .await
            .iter()
            .map(|id| {
                plexspaces_actor::ActorId::from_canonical(id)
                    .unwrap()
                    .name()
                    .to_string()
            })
            .collect();
        assert_eq!(names, ["worker1", "worker2"]);
        let root = app
            .root_supervisor
            .get()
            .expect("a started tree has a root");
        let count = root.count_children().await;
        assert_eq!(
            (count.actors, count.supervisors),
            (0, 1),
            "the workers hang under \"sub\""
        );
    }

    #[tokio::test]
    async fn a_started_spec_tree_runs_under_a_root_supervisor() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;

        app.start(node).await.unwrap();

        let root = app
            .root_supervisor
            .get()
            .expect("a started tree has a root");
        assert_eq!(root.count_children().await.actors, 2);
        assert!(app
            .take_lifecycle_report()
            .tree_init
            .is_some_and(|o| o.error_type.is_none()));
    }

    #[tokio::test]
    async fn a_failed_child_is_restarted_from_the_class_by_the_root_supervisor() {
        use plexspaces_actor::RequestContextExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        let built = Arc::new(AtomicUsize::new(0));
        let scope = plexspaces_actor::RequestContext::new_without_auth(
            "test-tenant".to_string(),
            "test-app".to_string(),
        );
        let registry = node.service_locator.get_behavior_registry().await.unwrap();
        for class in ["worker1", "worker2"] {
            let built = built.clone();
            registry
                .register_simple(&scope, "test-app", class.to_string(), move || {
                    built.fetch_add(1, Ordering::SeqCst);
                    async {
                        Ok(Box::new(plexspaces_actor::behavior::MockBehavior::new())
                            as Box<dyn plexspaces_actor::Actor>)
                    }
                })
                .await
                .unwrap();
        }
        app.start(node).await.unwrap();
        assert_eq!(built.load(Ordering::SeqCst), 2);
        let failing =
            plexspaces_actor::ActorId::from_canonical(&app.spawned_actor_ids.read().await[0])
                .unwrap();
        let root = app.root_supervisor.get().unwrap();

        root.handle_failure(&failing, "boom".to_string(), None)
            .await
            .unwrap();

        assert_eq!(
            built.load(Ordering::SeqCst),
            3,
            "only the failed child is rebuilt"
        );
        assert_eq!(root.stats().await.successful_restarts, 1);
    }

    #[tokio::test]
    async fn a_stopped_application_starts_again_with_a_new_tree() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        app.start(node.clone()).await.unwrap();
        app.stop(std::time::Duration::from_secs(5)).await.unwrap();
        assert!(
            app.root_supervisor.get().is_none(),
            "a stopped tree is dropped"
        );

        app.start(node).await.unwrap();

        let root = app.root_supervisor.get().expect("a new tree");
        assert_eq!(root.count_children().await.actors, 2);
    }

    #[tokio::test]
    async fn stop_records_the_tree_shutdown_in_the_lifecycle_report() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        app.start(node).await.unwrap();
        assert!(app.take_lifecycle_report().tree_shutdown.is_none());

        app.stop(std::time::Duration::from_secs(5)).await.unwrap();

        let report = app.take_lifecycle_report();
        let shutdown = report.tree_shutdown.as_ref();
        assert!(
            shutdown.is_some_and(|o| o.error_type.is_none()),
            "{report:?}"
        );
    }

    /// The test spec whose first child declares an eager virtual-actor facet.
    fn spec_with_eager_virtual_child() -> ApplicationSpec {
        let mut spec = create_test_spec_with_supervisor();
        spec.supervisor.as_mut().unwrap().children[0].facets =
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("activation_strategy", "eager")],
            )];
        spec
    }

    #[tokio::test]
    async fn a_built_worker_carries_no_facets_because_the_supervisor_attaches_them() {
        let app = SpecApplication::new(spec_with_eager_virtual_child());
        let node = MockNode::new("test-node").await;
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        let build = TreeBuild::new(&app, node.id(), node.service_locator.clone());
        let child = app.spec.supervisor.as_ref().unwrap().children[0].clone();
        let spec = build.worker_spec(&child).unwrap();

        let Ok(plexspaces_actor::StartedChild::Worker { actor }) = (spec.start_fn)().await else {
            panic!("a worker is built");
        };

        assert!(actor.list_facets().await.is_empty());
    }

    #[tokio::test]
    async fn declared_facets_are_attached_once_to_the_first_instance_and_to_a_restart() {
        let mut app = SpecApplication::new(spec_with_eager_virtual_child());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        app.start(node).await.unwrap();
        let id = plexspaces_actor::ActorId::from_canonical(&app.spawned_actor_ids.read().await[0])
            .unwrap();
        let root = app.root_supervisor.get().unwrap();
        let facets_of = |root: Supervisor, id: plexspaces_actor::ActorId| async move {
            root.child_facet_types(&id).await.expect("a live worker")
        };

        assert_eq!(facets_of(root.clone(), id.clone()).await, ["virtual_actor"]);
        root.handle_failure(&id, "boom".to_string(), None)
            .await
            .unwrap();

        assert_eq!(facets_of(root, id).await, ["virtual_actor"]);
    }

    #[tokio::test]
    async fn a_lazy_virtual_actor_child_is_refused_at_start() {
        let mut spec = create_test_spec_with_supervisor();
        spec.supervisor.as_mut().unwrap().children[0].facets =
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("activation_strategy", "lazy")],
            )];
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);

        let error = app.start(node).await.unwrap_err();

        assert!(
            matches!(&error, ApplicationError::ConfigError(m) if m.contains("lazy virtual_actor")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn only_children_declaring_the_facet_are_registered_with_the_virtual_actor_manager() {
        use plexspaces_actor::RequestContextExt;
        let mut app = SpecApplication::new(spec_with_eager_virtual_child());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;

        app.start(node.clone()).await.unwrap();

        let manager = node.service_locator.virtual_actor_manager().await.unwrap();
        let scope = plexspaces_actor::RequestContext::new_without_auth(
            "test-tenant".to_string(),
            "test-app".to_string(),
        );
        assert!(
            manager
                .is_virtual_actor_type(&scope, "test-app", "worker1")
                .await
        );
        assert!(
            !manager
                .is_virtual_actor_type(&scope, "test-app", "worker2")
                .await
        );
    }

    #[tokio::test]
    async fn a_definition_the_manager_refuses_fails_the_registration_naming_the_child() {
        let node = MockNode::new("test-node").await;
        let children = vec![ChildSpec {
            actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                name: "worker1".to_string(),
                actor_type: "worker1".to_string(),
            }),
            ..Default::default()
        }];

        // The manager refuses a definition without a tenant.
        let refused = crate::child_spec_util::register_virtual_definitions(
            &node.service_locator,
            &children.iter().collect::<Vec<_>>(),
            "test-app",
            "",
        )
        .await
        .unwrap_err();

        assert!(refused.to_string().contains("child 'worker1'"), "{refused}");
    }

    #[tokio::test]
    async fn an_application_whose_child_is_gone_for_good_is_unhealthy() {
        let mut spec = create_test_spec_with_supervisor();
        spec.supervisor.as_mut().unwrap().max_restarts = 1;
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        app.start(node).await.unwrap();
        assert_eq!(app.health_check().await, HealthStatus::HealthStatusHealthy);
        let id = plexspaces_actor::ActorId::from_canonical(&app.spawned_actor_ids.read().await[0])
            .unwrap();
        let root = app.root_supervisor.get().unwrap();

        root.handle_failure(&id, "first".to_string(), None)
            .await
            .unwrap();
        let spent = root.handle_failure(&id, "second".to_string(), None).await;
        assert!(
            matches!(
                spent,
                Err(plexspaces_actor::SupervisorError::MaxRestartsExceeded)
            ),
            "the budget of one restart is spent: {spent:?}"
        );
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );
    }

    #[tokio::test]
    async fn a_built_actor_that_is_not_the_supervised_child_is_refused() {
        let app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = MockNode::new("test-node").await;
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        let build = TreeBuild::new(&app, node.id(), node.service_locator.clone());
        let child = app.spec.supervisor.as_ref().unwrap().children[0].clone();
        let spawn_spec =
            crate::child_spec_util::child_build_spec(&child, "test-app", "test-tenant");
        let other =
            plexspaces_actor::ActorId::new("other", "worker1", "test-app", node.id()).unwrap();

        let refused = build.build_worker(&spawn_spec, &other).await;

        assert!(matches!(
            refused,
            Err(plexspaces_actor::ActorError::InvalidState(_))
        ));
    }

    #[tokio::test]
    async fn a_failed_start_leaves_a_tree_that_stop_cleans_up() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        // The first child's class is missing: nothing is spawned, yet the tree was installed.
        app.start(node).await.unwrap_err();
        assert!(app.root_supervisor.is_installed());

        app.stop(std::time::Duration::from_secs(5)).await.unwrap();

        assert!(app.root_supervisor.get().is_none());
    }

    #[tokio::test]
    async fn a_stopped_tree_leaves_no_actor_in_the_registry_inventory() {
        let mut app = SpecApplication::new(create_test_spec_with_supervisor());
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        let locator = node.service_locator.clone();
        app.start(node).await.unwrap();
        let registry = locator.actor_registry().await.unwrap();
        assert!(!registry.registered_actor_ids().await.is_empty());

        app.stop(std::time::Duration::from_secs(5)).await.unwrap();

        // A plain child is not a virtual actor: its inventory slot (the tenant actor cap)
        // is freed at stop, not kept until an undeploy.
        assert!(registry.registered_actor_ids().await.is_empty());
    }

    #[tokio::test]
    async fn a_nested_child_that_fails_to_start_stops_the_ones_started_before_it() {
        let mut app = SpecApplication::new(nested_spec());
        let node = Arc::new(MockNode::new("test-node").await);
        // worker2 has no class: the nested supervisor fails after worker1 started.
        register_mock_classes(&node, "test-app", &["worker1"]).await;
        let locator = node.service_locator.clone();

        app.start(node).await.unwrap_err();
        // As for the root's own children, the manager's cleanup stop removes the tree.
        app.stop(std::time::Duration::from_secs(5)).await.unwrap();

        let registry = locator.actor_registry().await.unwrap();
        assert!(
            registry.live_actor_entries().await.is_empty(),
            "worker1 was left running"
        );
    }

    #[tokio::test]
    async fn the_strategy_of_the_spec_is_applied_to_the_tree() {
        let mut spec = create_test_spec_with_supervisor();
        spec.supervisor.as_mut().unwrap().strategy =
            SupervisionStrategy::SupervisionStrategyOneForAll as i32;
        let mut app = SpecApplication::new(spec);
        let node = Arc::new(MockNode::new("test-node").await);
        register_mock_classes(&node, "test-app", &["worker1", "worker2"]).await;
        app.start(node).await.unwrap();
        let failing =
            plexspaces_actor::ActorId::from_canonical(&app.spawned_actor_ids.read().await[0])
                .unwrap();
        let root = app.root_supervisor.get().unwrap();

        root.handle_failure(&failing, "boom".to_string(), None)
            .await
            .unwrap();

        // One-for-all restarts the sibling too (one-for-one restarts only the failed child).
        let children = root.which_children().await;
        let restarts: u32 = children.iter().map(|c| c.restart_count).sum();
        assert_eq!(restarts, 2);
    }
}
