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
use tokio::task::AbortHandle;
use tokio::time::{timeout_at, Instant};
use tracing::{debug, instrument, trace, warn, Instrument};

use super::super::builder::StopTaskFailure;
use super::super::{
    ActorShutdownEntry, ActorShutdownInfo, Supervisor, SupervisorError, SupervisorShutdownEntry,
    SupervisorShutdownInfo,
};
use crate::child_spec::BoxFuture;
use crate::{ActorId, ActorInstance, ExitReason, RequestContext, RequestContextExt};


impl Supervisor {
    /// Shutdown all children gracefully (cascading shutdown for supervision trees)
    ///
    /// ## Erlang/OTP Shutdown Order
    /// Follows Erlang/OTP convention for graceful shutdown:
    /// Children stop newest first across both kinds (the reverse of their start order):
    /// - A child supervisor shuts down its own children recursively and is waited for
    /// - Workers stop one at a time, so a child outlives the ones started after it
    /// - Shutdown timeouts are enforced per child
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
    /// across the recursive `shutdown_by()` calls, so children can take their own locks.
    ///
    /// Stops within the supervisor's default shutdown timeout; see [`Self::shutdown_by`].
    pub async fn shutdown(&self) -> Result<(), SupervisorError> {
        self.shutdown_by(self.default_deadline()).await
    }

    /// Like [`Self::shutdown`], and the whole tree (child supervisors included) stops by
    /// `deadline`: each child gets its own timeout (or the default) but never more than what is
    /// left until `deadline`, and a child still running at its deadline is force-stopped
    /// (task aborted, registry teardown, monitors and links notified). Shutdown therefore
    /// ends shortly after `deadline` whatever the children do.
    ///
    /// The stop runs in a task of its own, so a caller that is cancelled or times out still
    /// leaves every child stopped or force-stopped, never half-stopped: the children are taken
    /// out of the maps first and only that task finishes their teardown.
    ///
    /// # Errors
    /// [`SupervisorError::ShutdownTaskFailed`] when a stop task panicked, here or in a child
    /// supervisor. Every other child is still stopped first; the error is the first failure.
    #[instrument(skip(self), fields(supervisor_id = %self.id))]
    pub async fn shutdown_by(&self, deadline: Instant) -> Result<(), SupervisorError> {
        let supervisor = self.clone();
        let stopping = tokio::spawn(async move { supervisor.stop_tree(deadline).await }.in_current_span());
        stopping.await.unwrap_or_else(|e| Err(self.stop_task_failed(&e)))
    }

    /// The error for a stop task that did not finish. It names the failure, not the panic payload,
    /// which may hold a tenant's text; the payload stays in the task's own panic log.
    fn stop_task_failed(&self, failure: &tokio::task::JoinError) -> SupervisorError {
        warn!(supervisor_id = %self.id, "A supervisor stop task did not finish");
        SupervisorError::ShutdownTaskFailed(if failure.is_panic() {
            StopTaskFailure::Panicked
        } else {
            StopTaskFailure::Cancelled
        })
    }

    /// The deadline of a shutdown that has no caller limit: the default timeout from now.
    pub(super) fn default_deadline(&self) -> Instant {
        Instant::now() + self.default_shutdown_timeout()
    }

    /// Stops the child supervisors, then the actor children, by `deadline`. Boxed because the
    /// tree is walked recursively.
    ///
    /// Both stages always run; a failure in the first does not leave the actor children running,
    /// and the first failure is the result.
    pub(super) fn stop_tree(&self, deadline: Instant) -> BoxFuture<'_, Result<(), SupervisorError>> {
        Box::pin(async move {
            if tracing::enabled!(tracing::Level::TRACE) {
                let child_count = self.children.read().await.len();
                tracing::trace!(supervisor_id = %self.id, child_count, "Starting supervisor shutdown");
            }

            self.shutting_down.send_replace(true);
            self.unregister_actor_children().await;
            let supervisors = self.take_child_supervisors().await;
            let actors = self.take_child_actors().await;
            let outcome = self.stop_in_reverse_start_order(supervisors, actors, deadline).await;

            self.children.write().await.clear();
            if tracing::enabled!(tracing::Level::TRACE) {
                trace!(supervisor_id = %self.id, "Supervisor shutdown completed");
            }
            outcome
        })
    }

    /// Stops workers and child supervisors one at a time, newest first across both kinds, so a
    /// child never runs while one that depends on it has not stopped. Every child is stopped
    /// whatever fails before it; the first failure is the result.
    pub(super) async fn stop_in_reverse_start_order(
        &self,
        supervisors: SupervisorShutdownInfo,
        actors: ActorShutdownInfo,
        deadline: Instant,
    ) -> Result<(), SupervisorError> {
        enum Stage {
            Supervisor(SupervisorShutdownEntry),
            Worker(ActorShutdownEntry),
        }
        let mut stages: Vec<(u64, Stage)> = supervisors
            .into_iter()
            .map(|entry| (entry.0, Stage::Supervisor(entry)))
            .chain(actors.into_iter().map(|entry| (entry.0, Stage::Worker(entry))))
            .collect();
        stages.sort_by_key(|(seq, _)| std::cmp::Reverse(*seq));

        let mut outcome = Ok(());
        for (_, stage) in stages {
            let stopped = match stage {
                Stage::Supervisor(entry) => self.shutdown_child_supervisors(vec![entry], deadline).await,
                Stage::Worker(entry) => self.shutdown_child_actor(entry, deadline).await,
            };
            outcome = outcome.and(stopped);
        }
        outcome
    }

    /// The instant a child with the shutdown timeout `own` (or the default) must be stopped by:
    /// its own budget from now, never later than the shared `deadline`.
    pub(in crate::supervisor) fn child_deadline(&self, deadline: Instant, own: Option<Duration>) -> Instant {
        let budget = own.unwrap_or_else(|| self.default_shutdown_timeout());
        Instant::now().checked_add(budget).map_or(deadline, |own| own.min(deadline))
    }

    /// Removes the child supervisors from the map, newest first (reverse start order).
    async fn take_child_supervisors(&self) -> SupervisorShutdownInfo {
        let mut child_supervisors = self.child_supervisors.write().await;
        let ids: Vec<ActorId> = child_supervisors.keys().rev().cloned().collect();
        let mut info = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(mut supervised) = child_supervisors.shift_remove(&id) {
                let handle = supervised.handle.take();
                info.push((
                    supervised.start_seq,
                    id,
                    supervised.supervisor.clone(),
                    handle,
                    supervised.shutdown_timeout_ms,
                ));
            }
        }
        info
    }

    /// Shuts each child supervisor down (recursively), one after another, by its deadline. They
    /// share the caller's `deadline`, so a hung subtree cannot add its own full budget to the
    /// ones before it.
    async fn shutdown_child_supervisors(
        &self,
        supervisors: SupervisorShutdownInfo,
        deadline: Instant,
    ) -> Result<(), SupervisorError> {
        let mut outcome = Ok(());
        for (_, id, supervisor_arc, handle, shutdown_timeout) in supervisors {
            self.unregister_child_relationship(&self.scope(), &id)
                .await;
            if let Some(handle) = handle {
                handle.abort();
            }

            let child_deadline =
                self.child_deadline(deadline, shutdown_timeout.map(Duration::from_millis));
            // A read guard: `stop_tree` takes `&self`, so a rebuild holding one cannot block it.
            match timeout_at(child_deadline, supervisor_arc.read()).await {
                Ok(child_supervisor) => {
                    outcome = outcome.and(child_supervisor.stop_tree(child_deadline).await);
                }
                Err(_) => {
                    warn!(
                        supervisor_id = %self.id,
                        child_id = %id,
                        "Child supervisor busy at its shutdown deadline, not stopped"
                    );
                    outcome = outcome
                        .and(Err(SupervisorError::ShutdownTaskFailed(StopTaskFailure::SupervisorBusy)));
                }
            }

            self.emit(SupervisorEventType::SupervisorEventChildStopped, id.to_string());
        }
        outcome
    }

    /// Drops every actor child from the registry's hierarchy.
    pub(super) async fn unregister_actor_children(&self) {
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
    pub(super) async fn take_child_actors(&self) -> ActorShutdownInfo {
        let mut children = self.children.write().await;
        let ids: Vec<ActorId> = children.keys().rev().cloned().collect();
        let mut info = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(mut child) = children.shift_remove(&id) {
                let handle = child.handle.take();
                let shutdown_timeout_ms = child.spec.shutdown_timeout_ms();
                info.push((
                    child.start_seq,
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

    /// Stops one actor child by its shutdown spec and reports it stopped. A child past the
    /// shared `deadline` is force-stopped at once, so the shutdown never outlasts `deadline` by
    /// more than the force-stops. The stop runs in its own task so a panic in it fails this
    /// child only, not the children after it.
    async fn shutdown_child_actor(
        &self,
        entry: ActorShutdownEntry,
        deadline: Instant,
    ) -> Result<(), SupervisorError> {
        let (_, id, actor_arc, handle, shutdown_timeout, scope) = entry;
        let supervisor = self.clone();
        let stopping = tokio::spawn(async move {
            supervisor
                .stop_child(&id, &scope, &actor_arc, handle, shutdown_timeout, deadline)
                .await;
            supervisor.emit(SupervisorEventType::SupervisorEventChildStopped, id.to_string());
        });
        stopping.await.map_err(|e| self.stop_task_failed(&e))
    }

    /// Stops one actor child according to its shutdown timeout: `Some(0)` kills it, `Some(ms)`
    /// stops it gracefully within the budget, `None` ("infinity") waits up to the default
    /// timeout; never past `deadline`, where the child is force-stopped. The loop task is
    /// aborted only after the stop, so the in-flight handler and the mailbox drain are not
    /// cancelled by the abort.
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
        deadline: Instant,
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
            // No timeout of its own: the default, with the same metrics and report.
            own => {
                let until = self.child_deadline(deadline, own.map(Duration::from_millis));
                self.stop_with_timeout(id, actor_arc, handle, until).await;
            }
        }
        self.actor_registry
            .complete_stop(scope, id, ticket, reason)
            .await;
    }

    /// Graceful stop by `until`; the actor's stop runs the facet and behavior shutdown
    /// hooks (`on_terminate_start`, `on_facets_detaching`, `terminate`, `on_detach`). The task
    /// is aborted afterwards, and also when `until` passes first (the force-stop).
    pub(in crate::supervisor) async fn stop_with_timeout(
        &self,
        id: &ActorId,
        actor_arc: &Arc<RwLock<ActorInstance>>,
        handle: Option<AbortHandle>,
        until: Instant,
    ) {
        let budget = until.saturating_duration_since(Instant::now());
        let stopped = async {
            self.stop_and_report(id, actor_arc).await;
            if let Some(handle) = &handle {
                handle.abort();
            }
        };
        if timeout_at(until, stopped).await.is_err() {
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
        let scope = self.scope();
        let (tenant_id, namespace) = (scope.tenant_id().to_string(), scope.namespace().to_string());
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
}
