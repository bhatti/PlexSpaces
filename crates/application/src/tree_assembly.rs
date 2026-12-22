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

//! Assembles an application's supervision tree from its `SupervisorSpec`.
//!
//! Both application kinds (spec-built actors and WASM modules) build the same tree: supervisors,
//! nested supervisors, workers in declaration order, typed refusals end to end. They differ only
//! in how one worker is built, which [`WorkerSpecs`] supplies.

use std::sync::Arc;

use plexspaces_actor::{ActorId, Supervisor, SupervisorError, SupervisorEvent};
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::supervision::v1::{ChildSpec, SupervisorSpec};
use tracing::{debug, error};

use crate::child_spec_util::require_child_identity;
use crate::ApplicationError;

/// How one application kind turns a declared worker into the supervisor's child spec (its start
/// function, which a supervisor calls again on every restart).
pub(crate) trait WorkerSpecs: Send + Sync {
    /// The supervisor child spec of the declared worker `child`.
    fn worker_spec(
        &self,
        child: &ChildSpec,
    ) -> Result<plexspaces_actor::ChildSpec, ApplicationError>;
}

/// The supervisors and workers of one application tree, in the application's scope.
pub(crate) struct TreeAssembly<'a> {
    /// Application name, for logs.
    pub application: &'a str,
    /// Namespace every supervisor and child lives in.
    pub namespace: &'a str,
    pub node_id: &'a str,
    pub service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
    /// The application's tenant and namespace; supervisors act in it.
    pub scope: plexspaces_actor::RequestContext,
    pub workers: &'a dyn WorkerSpecs,
}

impl TreeAssembly<'_> {
    /// A supervisor for `spec` with the actor id `id`, in the tree's scope, and its event stream.
    pub(crate) async fn new_supervisor(
        &self,
        id: ActorId,
        spec: &SupervisorSpec,
    ) -> Result<(Supervisor, tokio::sync::mpsc::Receiver<SupervisorEvent>), ApplicationError> {
        let strategy = plexspaces_actor::SupervisionStrategy::try_from(spec)
            .map_err(|e| ApplicationError::ConfigError(e.to_string()))?;
        let registry = self.service_locator.actor_registry().await.ok_or_else(|| {
            ApplicationError::StartupFailed("ActorRegistry not found".to_string())
        })?;
        let facet_registry = self
            .service_locator
            .get_facet_registry()
            .await
            .ok_or_else(|| ApplicationError::StartupFailed("FacetRegistry not found".to_string()))?
            .inner_clone();
        let (supervisor, events) = Supervisor::new(id, strategy, registry, facet_registry);
        Ok((supervisor.with_scope(self.scope.clone()), events))
    }

    /// Adds the children of `spec` to `supervisor` in order, recording each started actor's id
    /// as it starts: a later child that fails leaves `stop` the ids to clean up.
    pub(crate) async fn add_children(
        &self,
        supervisor: &Supervisor,
        spec: &SupervisorSpec,
        actor_ids: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
        for child in &spec.children {
            let identity = require_child_identity(child)?;
            debug!(
                application = %self.application,
                child_name = %identity.name,
                actor_type = %identity.actor_type,
                child_role = %child.role,
                "Processing child spec"
            );
            if child.role == "supervisor" {
                let nested = child.supervisor.as_ref().ok_or_else(|| {
                    ApplicationError::ConfigError(format!(
                        "Child supervisor '{}' missing supervisor specification",
                        identity.name
                    ))
                })?;
                // Boxed: an async fn cannot recurse without it (E0733).
                Box::pin(self.add_nested(supervisor, child, identity, nested, actor_ids)).await?;
            } else {
                actor_ids.push(self.add_worker(supervisor, child, identity).await?);
            }
        }
        Ok(())
    }

    /// Starts one worker under `supervisor`; returns its actor id.
    async fn add_worker(
        &self,
        supervisor: &Supervisor,
        child: &ChildSpec,
        identity: &ActorIdentity,
    ) -> Result<String, ApplicationError> {
        let spec = self.workers.worker_spec(child)?;
        let started = supervisor.add_child(spec).await.map_err(|e| {
            error!(
                application = %self.application,
                child_name = %identity.name,
                error = %e,
                "Failed to spawn actor"
            );
            match e {
                SupervisorError::ActorLimitReached(text) => {
                    ApplicationError::ActorLimitReached(text)
                }
                // A spec fault (the class is not registered): a deploy answers INVALID_ARGUMENT.
                SupervisorError::ActorClassNotRegistered(class) => {
                    ApplicationError::ConfigError(format!(
                        "child '{}': behavior class '{class}' is not registered",
                        identity.name
                    ))
                }
                other => {
                    ApplicationError::ActorSpawnFailed(identity.name.clone(), other.to_string())
                }
            }
        })?;
        Ok(started.id().to_string())
    }

    /// Starts a nested supervisor with its own children, then adds it under `parent`. Its
    /// events are forwarded to the parent; a spec has no field to filter them.
    async fn add_nested(
        &self,
        parent: &Supervisor,
        child: &ChildSpec,
        identity: &ActorIdentity,
        spec: &SupervisorSpec,
        actor_ids: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
        let restart = plexspaces_actor::RestartPolicy::try_from(child)
            .map_err(|e| ApplicationError::ConfigError(e.to_string()))?;
        let shutdown_ms = child
            .shutdown_timeout
            .as_ref()
            .map(plexspaces_common::release_config::shutdown_limit)
            .transpose()
            .map_err(|e| ApplicationError::ConfigError(format!("child '{}': {e}", identity.name)))?
            .map(|limit| u64::try_from(limit.as_millis()).unwrap_or(u64::MAX));
        let label = ActorId::new(
            &identity.name,
            &identity.actor_type,
            self.namespace,
            self.node_id,
        )
        .map_err(|e| ApplicationError::ConfigError(format!("supervisor id: {e}")))?;

        let (nested, events) = self.new_supervisor(label, spec).await?;
        // Attached while still empty and filled afterwards: whatever starts below it is owned by
        // the tree, so a start that fails or is dropped midway is cleaned up by the root's stop
        // instead of leaving workers behind a supervisor nobody holds.
        let attached = nested.clone();
        parent
            .add_supervisor_child(
                nested,
                events,
                plexspaces_proto::supervision::v1::EventPropagation::EventPropagationForwardAll,
                restart,
                shutdown_ms,
            )
            .await
            .map_err(|e| {
                ApplicationError::ActorSpawnFailed(identity.name.clone(), e.to_string())
            })?;
        self.add_children(&attached, spec, actor_ids).await
    }
}
