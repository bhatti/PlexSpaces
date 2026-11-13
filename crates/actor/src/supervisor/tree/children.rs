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

//! Adding and removing worker children.

use std::sync::Arc;

use plexspaces_proto::actor::v1::ActorVisibility;
use plexspaces_proto::supervision::v1::SupervisorEventType;
use tracing::{error, instrument, trace};

use super::super::{SupervisedActor, Supervisor, SupervisorError};
use crate::actor_registry::{ActorExit, WatchedActor};
use crate::child_spec::StartedChild;
use crate::{ActorId, ActorInstance, ActorRef, RequestContext, RequestContextExt};

impl Supervisor {
    /// Add a child actor using ChildSpec (proto-first design)
    ///
    /// ## Arguments
    /// * `spec` - ChildSpec defining the child (uses async factory, supports facets)
    ///
    /// ## Example
    /// ```rust,ignore
    /// let child_actor_id = ActorId::new("worker1", "worker", "ns", "node1").unwrap();
    /// let spec = ChildSpec::worker_sync(child_actor_id, Arc::new(|| Ok(actor)));
    /// supervisor.add_child(spec).await?;
    /// ```
    #[instrument(
        skip(self, spec),
        fields(
            supervisor_id = %self.id,
            child_id = %spec.actor_id,
            facet_count = tracing::field::Empty,
            facets = tracing::field::Empty
        )
    )]
    pub async fn add_child(&self, spec: crate::ChildSpec) -> Result<ActorRef, SupervisorError> {
        let child_id = spec.actor_id.clone();
        self.record_child_facets(&spec);

        let mut actor = self.instantiate_worker(&spec).await?;
        // The child's context came from its start function; the supervisor only needs a
        // reference to it for the caller.
        let actor_ref = ActorRef::local(
            child_id.clone(),
            actor.context().tenant_id.clone(),
            actor.context().namespace.clone(),
            actor.mailbox().clone(),
            Arc::clone(&self.actor_registry),
            ActorVisibility::ActorVisibilityPublic,
        );
        // tenant-source: the supervised child's own tenant and namespace.
        let scope = RequestContext::new_without_auth(
            actor.context().tenant_id.clone(),
            actor.context().namespace.clone(),
        );
        let (abort_handle, exit) = self.start_and_watch(&mut actor, &scope, &child_id).await?;
        let instance = abort_handle.id();

        self.children.write().await.insert(
            child_id.clone(),
            SupervisedActor {
                actor: Arc::new(tokio::sync::RwLock::new(actor)),
                handle: Some(abort_handle),
                restart_count: 0,
                last_restart: None,
                restart_timestamps: Vec::new(),
                spec,
                scope: scope.clone(),
            },
        );

        self.register_child_relationship(&scope, &child_id).await;
        // After the child is in the map, so an immediate crash finds it to restart.
        self.supervise_exit(child_id.clone(), instance, exit);
        metrics::counter!("plexspaces_supervisor_child_started_total",
            "tenant_id" => scope.tenant_id().to_string(),
            "namespace" => scope.namespace().to_string()
        )
        .increment(1);
        self.emit(
            SupervisorEventType::SupervisorEventChildStarted,
            child_id.to_string(),
        );
        Ok(actor_ref)
    }

    /// Starts the child, registers it and arms its termination watcher. Returns the handle that
    /// aborts its loop task and the receiver of the watcher's exit report.
    async fn start_and_watch(
        &self,
        actor: &mut ActorInstance,
        scope: &RequestContext,
        child_id: &ActorId,
    ) -> Result<(tokio::task::AbortHandle, tokio::sync::oneshot::Receiver<ActorExit>), SupervisorError>
    {
        let handle = actor
            .start()
            .await
            .map_err(|e| SupervisorError::ActorCreationFailed(e.to_string()))?;
        actor
            .register_started(&self.actor_registry, ActorVisibility::ActorVisibilityPublic)
            .await;
        let abort_handle = handle.abort_handle();
        let exit = self
            .actor_registry
            .watch_actor_termination(WatchedActor {
                scope: scope.clone(),
                actor_id: child_id.clone(),
                join_handle: handle,
                exit_reason: actor.exit_reason(),
            })
            .await;
        Ok((abort_handle, exit))
    }

    /// Removes a child: stops it gracefully, then aborts its loop task, and removes it from
    /// the supervisor and, through the termination teardown (monitors get DOWN), from the actor
    /// registry.
    ///
    /// The graceful stop runs first because aborting the loop task first would cancel the
    /// in-flight handler and the mailbox drain.
    #[instrument(skip(self), fields(supervisor_id = %self.id, child_id = %id))]
    pub async fn remove_child(&self, id: &ActorId) -> Result<(), SupervisorError> {
        let Some(mut child) = self.children.write().await.shift_remove(id) else {
            return Err(SupervisorError::ChildNotFound(id.clone()));
        };
        self.unregister_child_relationship(&child.scope, id).await;

        let shutdown_timeout_ms = child.spec.shutdown_timeout().map(|d| d.as_millis() as u64);
        self.stop_child(id, &child.scope, &child.actor, child.handle.take(), shutdown_timeout_ms)
            .await;
        self.emit(
            SupervisorEventType::SupervisorEventChildStopped,
            id.to_string(),
        );
        Ok(())
    }

    /// Records the child's facets on the current span and in the trace log.
    fn record_child_facets(&self, spec: &crate::ChildSpec) {
        let facet_list: String = spec
            .proto
            .facets
            .iter()
            .map(|f| f.r#type.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        tracing::Span::current().record("facet_count", spec.proto.facets.len());
        if !facet_list.is_empty() {
            tracing::Span::current().record("facets", facet_list.as_str());
        }
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                restart_policy = ?spec.restart_policy(),
                role = %spec.role(),
                facet_count = spec.proto.facets.len(),
                facets = %facet_list,
                "Adding child to supervisor"
            );
        }
    }

    /// Creates the child's actor through its spec's start function. Only workers can be
    /// added with `add_child`.
    async fn instantiate_worker(
        &self,
        spec: &crate::ChildSpec,
    ) -> Result<ActorInstance, SupervisorError> {
        let started = (spec.start_fn)().await.map_err(|e| {
            error!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                error = %e,
                "Failed to create actor via factory"
            );
            SupervisorError::ActorCreationFailed(e.to_string())
        })?;
        match started {
            StartedChild::Worker { actor, .. } => Ok(*actor),
            StartedChild::Supervisor { .. } => Err(SupervisorError::ActorCreationFailed(
                "add_child expects Worker child, use add_supervisor for Supervisor children"
                    .to_string(),
            )),
        }
    }
}
