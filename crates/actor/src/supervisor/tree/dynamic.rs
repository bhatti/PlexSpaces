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

//! Adding, removing and restarting children of a running supervisor.

use crate::child_spec::StartedChild;
use crate::ActorInstance;
use plexspaces_proto::supervision::v1::SupervisorEventType;
use std::sync::Arc;

use tokio::sync::RwLock;
use tracing::{debug, instrument, warn};

use super::super::{SupervisedActor, Supervisor, SupervisorError};
use crate::{ActorId, RequestContext, RequestContextExt};

impl Supervisor {
    /// Start a child dynamically
    ///
    /// ## Purpose
    /// Dynamically adds and starts a new child to a running supervisor.
    /// This enables runtime child management without supervisor restart.
    ///
    /// ## Arguments
    /// * `spec` - ChildSpec defining the child to start
    ///
    /// ## Returns
    /// ActorId of the started child
    ///
    /// ## Example
    /// ```rust,ignore
    /// let child_actor_id = ActorId::new("worker1", "worker", "ns", "node1").unwrap();
    /// let spec = ChildSpec::worker(child_actor_id, start_fn);
    /// let child_id = supervisor.start_child(spec).await?;
    /// ```
    #[instrument(skip(self, spec), fields(supervisor_id = %self.id, child_id = %spec.actor_id))]
    pub async fn start_child(
        &mut self,
        spec: crate::child_spec::ChildSpec,
    ) -> Result<ActorId, SupervisorError> {
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                role = %spec.role(),
                "Starting child dynamically"
            );
        }

        let started = (spec.start_fn)().await.map_err(|e| {
            SupervisorError::ActorCreationFailed(format!("Failed to start child: {}", e))
        })?;
        let mut actor = match started {
            StartedChild::Worker { actor } => actor,
            StartedChild::Supervisor { .. } => {
                return Err(SupervisorError::ActorCreationFailed(
                    "Supervisor children must be added via add_supervisor_child()".to_string(),
                ));
            }
        };

        // Facets go on before `start()` so their lifecycle hooks run during init.
        self.attach_spec_facets(&mut actor, &spec).await;
        let handle = actor
            .start()
            .await
            .map_err(|e| SupervisorError::ActorCreationFailed(e.to_string()))?;

        let child_id = spec.actor_id.clone();
        // tenant-source: the supervised child's own tenant and namespace.
        let scope = RequestContext::new_without_auth(
            actor.context().tenant_id.clone(),
            actor.context().namespace.clone(),
        );
        self.children.write().await.insert(
            child_id.clone(),
            SupervisedActor {
                actor: Arc::new(RwLock::new(*actor)),
                handle: Some(handle.abort_handle()),
                restart_count: 0,
                last_restart: None,
                restart_timestamps: Vec::new(),
                spec,
                scope: scope.clone(),
            },
        );
        self.register_child_relationship(&scope, &child_id).await;
        self.emit(
            SupervisorEventType::SupervisorEventChildStarted,
            child_id.to_string(),
        );
        Ok(child_id)
    }

    /// Stop and remove a child dynamically
    ///
    /// ## Purpose
    /// Stops and removes a child from a running supervisor.
    /// This is an alias for `remove_child()` for consistency with Erlang/OTP naming.
    ///
    /// ## Arguments
    /// * `child_id` - ID of the child to delete
    ///
    /// ## Returns
    /// Ok(()) on success, SupervisorError otherwise
    #[instrument(skip(self), fields(supervisor_id = %self.id, child_id = %child_id))]
    pub async fn delete_child(&mut self, child_id: &str) -> Result<(), SupervisorError> {
        self.remove_child(&ActorId::from(child_id.to_string()))
            .await
    }

    /// Restart a specific child
    ///
    /// ## Purpose
    /// Restarts a child that has failed or needs to be restarted.
    /// Uses the child's original spec to recreate it.
    ///
    /// ## Arguments
    /// * `child_id` - ID of the child to restart
    ///
    /// ## Returns
    /// Ok(()) on success, SupervisorError otherwise
    #[instrument(skip(self), fields(supervisor_id = %self.id, child_id = %child_id))]
    pub async fn restart_child(&mut self, child_id: &str) -> Result<(), SupervisorError> {
        let actor_id = ActorId::from(child_id.to_string());
        // Use existing restart_actor method (it's private, so we'll make it public or use a different approach)
        // For now, we'll implement restart logic inline
        let mut children = self.children.write().await;
        if let Some(child) = children.get_mut(&actor_id) {
            // Stop the current actor
            if let Some(handle) = child.handle.take() {
                handle.abort();
            }
            if let Ok(mut actor) = child.actor.try_write() {
                let _ = actor.stop().await;
            }

            // Recreate actor using the spec's async start_fn
            let spec = child.spec.clone();
            drop(children);

            // Create new actor via async factory
            use crate::child_spec::StartedChild;
            let started_child = (spec.start_fn)()
                .await
                .map_err(|e| SupervisorError::ActorCreationFailed(e.to_string()))?;

            let mut new_actor = match started_child {
                StartedChild::Worker { actor, .. } => *actor,
                StartedChild::Supervisor { .. } => {
                    return Err(SupervisorError::ActorCreationFailed(
                        "restart_child: Expected worker, got supervisor".to_string(),
                    ));
                }
            };

            let handle = new_actor
                .start()
                .await
                .map_err(|e| SupervisorError::ActorCreationFailed(e.to_string()))?;

            // Update child
            let mut children = self.children.write().await;
            if let Some(child) = children.get_mut(&actor_id) {
                child.actor = Arc::new(RwLock::new(new_actor));
                child.handle = Some(handle.abort_handle());
                child.restart_count += 1;
                child.last_restart = Some(tokio::time::Instant::now());
            }

            Ok(())
        } else {
            Err(SupervisorError::ChildNotFound(actor_id))
        }
    }

    /// Creates the facets declared on the child spec and attaches them to `actor`.
    ///
    /// A facet that fails to attach is logged and counted; the child starts without it.
    async fn attach_spec_facets(&self, actor: &mut ActorInstance, spec: &crate::ChildSpec) {
        if spec.proto.facets.is_empty() {
            return;
        }
        let facets =
            crate::create_facets_from_proto(&spec.proto.facets, &self.facet_registry).await;
        let mut attached_count = 0;
        for facet in facets {
            match actor.attach_facet(facet).await {
                Ok(_) => attached_count += 1,
                Err(e) => {
                    warn!(
                        supervisor_id = %self.id,
                        child_id = %spec.actor_id,
                        error = %e,
                        "Failed to attach facet from ChildSpec (continuing with other facets)"
                    );
                    metrics::counter!("plexspaces_supervisor_facet_attach_errors_total",
                        "tenant_id" => self.scope.tenant_id().to_string(),
                        "namespace" => self.scope.namespace().to_string()
                    )
                    .increment(1);
                }
            }
        }
        metrics::counter!("plexspaces_supervisor_facets_attached_total",
            "tenant_id" => self.scope.tenant_id().to_string(),
            "namespace" => self.scope.namespace().to_string()
        )
        .increment(attached_count);
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                facet_count = spec.proto.facets.len(),
                attached_count = attached_count,
                "Attached facets from ChildSpec before starting actor"
            );
        }
    }
}
