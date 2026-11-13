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

//! Cascading shutdown of a supervision tree.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_proto::supervision::v1::SupervisorEventType;
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use tokio::task::AbortHandle;
use tokio::time::timeout as tokio_timeout;
use tracing::{debug, instrument, trace, warn};

use super::super::{ActorShutdownInfo, Supervisor, SupervisorError, SupervisorShutdownInfo};
use crate::{ActorId, ActorInstance, ExitReason, RequestContext, RequestContextExt};

/// Most children stopped at the same time during a shutdown.
const MAX_CONCURRENT_CHILD_STOPS: usize = 64;

impl Supervisor {
    /// Shutdown all children gracefully (cascading shutdown for supervision trees)
    ///
    /// ## Erlang/OTP Shutdown Order
    /// Follows Erlang/OTP convention for graceful shutdown:
    /// 1. Shutdown child supervisors first (in reverse start order)
    ///    - Each child supervisor shuts down its own children recursively
    ///    - Wait for child supervisor shutdown to complete
    /// 2. Then shutdown child actors, newest first, in concurrent batches
    ///    - Enforce shutdown timeouts per actor
    ///
    /// ## Cascading Behavior
    /// When a parent supervisor shuts down, the shutdown cascades down the entire
    /// supervision tree:
    /// ```text
    /// RootSupervisor.shutdown()
    ///   - MidSupervisor1.shutdown()
    ///     - Actor1.stop()
    ///     - Actor2.stop()
    ///   - MidSupervisor2.shutdown()
    ///     - Actor3.stop()
    ///     - Actor4.stop()
    /// ```
    ///
    /// ## Error Handling
    /// Shutdown continues even if some children fail to stop gracefully.
    /// All errors are logged but don't prevent other children from stopping.
    ///
    /// ## Deadlock Prevention
    /// A child's info is taken out of the maps before any await point and no lock is held
    /// across the recursive `shutdown()` calls, so children can take their own locks.
    #[instrument(skip(self), fields(supervisor_id = %self.id))]
    pub async fn shutdown(&mut self) -> Result<(), SupervisorError> {
        if tracing::enabled!(tracing::Level::TRACE) {
            let child_count = self.children.read().await.len();
            tracing::trace!(supervisor_id = %self.id, child_count, "Starting supervisor shutdown");
        }

        let supervisors = self.take_child_supervisors().await;
        self.shutdown_child_supervisors(supervisors).await;

        self.unregister_actor_children().await;
        let actors = self.take_child_actors().await;
        self.shutdown_child_actors(actors).await;

        self.children.write().await.clear();
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!(supervisor_id = %self.id, "Supervisor shutdown completed");
        }
        Ok(())
    }

    /// The timeout applied to children that have none of their own.
    fn safety_timeout(&self) -> Duration {
        self.default_shutdown_timeout
    }

    /// Removes the child supervisors from the map, newest first (reverse start order).
    async fn take_child_supervisors(&self) -> SupervisorShutdownInfo {
        let mut child_supervisors = self.child_supervisors.write().await;
        let ids: Vec<String> = child_supervisors.keys().rev().cloned().collect();
        let mut info = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(mut supervised) = child_supervisors.shift_remove(&id) {
                let handle = supervised.handle.take();
                info.push((
                    id,
                    supervised.supervisor.clone(),
                    handle,
                    supervised.shutdown_timeout_ms,
                ));
            }
        }
        info
    }

    /// Shuts each child supervisor down (recursively) within its timeout.
    async fn shutdown_child_supervisors(&self, supervisors: SupervisorShutdownInfo) {
        for (id, supervisor_arc, handle, shutdown_timeout) in supervisors {
            self.unregister_child_relationship(&self.scope, &ActorId::from(id.clone()))
                .await;
            if let Some(handle) = handle {
                handle.abort();
            }

            let shutdown_future = async {
                let mut child_supervisor = supervisor_arc.write().await;
                Box::pin(child_supervisor.shutdown()).await
            };
            let budget = shutdown_timeout
                .map(Duration::from_millis)
                .unwrap_or_else(|| self.safety_timeout());
            let _ = tokio_timeout(budget, shutdown_future).await;

            self.emit(SupervisorEventType::SupervisorEventChildStopped, id);
        }
    }

    /// Drops every actor child from the registry's hierarchy.
    async fn unregister_actor_children(&self) {
        let children: Vec<(ActorId, RequestContext)> = self
            .children
            .read()
            .await
            .iter()
            .map(|(id, child)| (id.clone(), child.scope.clone()))
            .collect();
        for (child_id, scope) in children {
            self.unregister_child_relationship(&scope, &child_id).await;
        }
    }

    /// Removes the actor children from the map, newest first (reverse start order).
    async fn take_child_actors(&self) -> ActorShutdownInfo {
        let mut children = self.children.write().await;
        let ids: Vec<ActorId> = children.keys().rev().cloned().collect();
        let mut info = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(mut child) = children.shift_remove(&id) {
                let handle = child.handle.take();
                let shutdown_timeout_ms =
                    child.spec.shutdown_timeout().map(|d| d.as_millis() as u64);
                info.push((
                    id,
                    child.actor.clone(),
                    handle,
                    shutdown_timeout_ms,
                    child.scope.clone(),
                ));
            }
        }
        info
    }

    /// Stops the actor children according to their shutdown specs and reports each stopped.
    ///
    /// Children stop concurrently, in batches of [`MAX_CONCURRENT_CHILD_STOPS`] (newest
    /// first), so a slow child delays the shutdown by its own budget instead of adding to
    /// the others'. Each child is bounded by its own shutdown timeout (or the safety timeout),
    /// so the shutdown takes at most `ceil(children / MAX_CONCURRENT_CHILD_STOPS)` times the
    /// longest child budget.
    async fn shutdown_child_actors(&self, actors: ActorShutdownInfo) {
        let mut actors = actors.into_iter();
        loop {
            let batch: Vec<_> = actors.by_ref().take(MAX_CONCURRENT_CHILD_STOPS).collect();
            if batch.is_empty() {
                return;
            }
            let mut stops = JoinSet::new();
            for (id, actor_arc, handle, shutdown_timeout, scope) in batch {
                let supervisor = self.clone();
                stops.spawn(async move {
                    supervisor
                        .stop_child(&id, &scope, &actor_arc, handle, shutdown_timeout)
                        .await;
                    supervisor
                        .emit(SupervisorEventType::SupervisorEventChildStopped, id.to_string());
                });
            }
            while let Some(stopped) = stops.join_next().await {
                if let Err(e) = stopped {
                    warn!(supervisor_id = %self.id, error = %e, "A child stop task failed");
                }
            }
        }
    }

    /// Stops one actor child according to its shutdown timeout: `Some(0)` kills it, `Some(ms)`
    /// stops it gracefully within the budget, `None` ("infinity") waits up to the safety
    /// timeout. The loop task is aborted only after the stop, so the in-flight handler and the
    /// mailbox drain are not cancelled by the abort.
    ///
    /// The child's termination watcher does the cleanup (unregister, object registry, DOWN to
    /// monitors, EXIT to links) with the reason announced here; this returns once it is done.
    pub(in crate::supervisor) async fn stop_child(
        &self,
        id: &ActorId,
        scope: &RequestContext,
        actor_arc: &Arc<RwLock<ActorInstance>>,
        handle: Option<AbortHandle>,
        shutdown_timeout_ms: Option<u64>,
    ) {
        let reason = if shutdown_timeout_ms == Some(0) {
            ExitReason::Killed
        } else {
            ExitReason::Shutdown
        };
        let ticket = self.actor_registry.request_stop(scope, id, reason.clone());
        match shutdown_timeout_ms {
            Some(0) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(child_id = %id, "BrutalKill: aborting child immediately");
                }
                if let Some(handle) = handle {
                    handle.abort();
                }
            }
            Some(timeout_ms) => {
                self.stop_with_timeout(id, actor_arc, handle, Duration::from_millis(timeout_ms))
                    .await;
            }
            None => self.stop_with_safety_timeout(id, actor_arc, handle).await,
        }
        self.actor_registry
            .complete_stop(scope, id, ticket, reason)
            .await;
    }

    /// Graceful stop within `budget`; the actor's stop runs the facet and behavior shutdown
    /// hooks (`on_terminate_start`, `on_facets_detaching`, `terminate`, `on_detach`). The task
    /// is aborted afterwards, and also when the budget is exceeded.
    async fn stop_with_timeout(
        &self,
        id: &ActorId,
        actor_arc: &Arc<RwLock<ActorInstance>>,
        handle: Option<AbortHandle>,
        budget: Duration,
    ) {
        let stopped = async {
            self.stop_and_report(id, actor_arc).await;
            if let Some(handle) = &handle {
                handle.abort();
            }
        };
        if tokio_timeout(budget, stopped).await.is_err() {
            warn!(
                supervisor_id = %self.id,
                child_id = %id,
                timeout_ms = budget.as_millis() as u64,
                "Child shutdown exceeded timeout, aborting"
            );
            if let Some(handle) = &handle {
                handle.abort();
            }
        }
    }

    /// Stops one child through its own shutdown path and records the outcome. A failing stop is
    /// reported and counted, never propagated: the other children must still be stopped.
    async fn stop_and_report(&self, id: &ActorId, actor_arc: &Arc<RwLock<ActorInstance>>) {
        let mut actor = actor_arc.write().await;
        let started = std::time::Instant::now();
        let (tenant_id, namespace) = (self.scope.tenant_id().to_string(), self.scope.namespace().to_string());
        metrics::counter!("plexspaces_supervisor_child_shutdown_total",
            "tenant_id" => tenant_id.clone(),
            "namespace" => namespace.clone()
        )
        .increment(1);

        let result = actor.stop().await;

        let elapsed = started.elapsed();
        match result {
            Err(error) => {
                metrics::counter!("plexspaces_supervisor_child_shutdown_errors_total",
                    "tenant_id" => tenant_id,
                    "namespace" => namespace
                )
                .increment(1);
                warn!(
                    supervisor_id = %self.id,
                    child_id = %id,
                    error = ?error,
                    "Child shutdown failed (continuing with other children)"
                );
            }
            Ok(_) if tracing::enabled!(tracing::Level::DEBUG) => debug!(
                child_id = %id,
                duration_ms = elapsed.as_millis(),
                "Child shutdown completed"
            ),
            Ok(_) => {}
        }
    }

    /// Stop for a child with no shutdown timeout ("infinity"): waits, but only up to the
    /// supervisor's safety timeout so a stuck child cannot deadlock the shutdown.
    async fn stop_with_safety_timeout(
        &self,
        id: &ActorId,
        actor_arc: &Arc<RwLock<ActorInstance>>,
        handle: Option<AbortHandle>,
    ) {
        let safety_timeout = self.safety_timeout();
        let stop_future = async {
            let mut actor = actor_arc.write().await;
            let _ = actor.stop().await;
        };
        if tokio_timeout(safety_timeout, stop_future).await.is_err() {
            warn!(
                supervisor_id = %self.id,
                child_id = %id,
                timeout_secs = safety_timeout.as_secs(),
                "Child shutdown exceeded safety timeout, aborting"
            );
        }
        if let Some(handle) = &handle {
            handle.abort();
        }
    }
}
