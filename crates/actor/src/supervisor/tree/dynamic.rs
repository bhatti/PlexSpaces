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

use tracing::{debug, instrument, warn};

use super::super::{Supervisor, SupervisorError};
use crate::{ActorId, ActorInstance, RequestContextExt};

impl Supervisor {
    /// Starts a child dynamically on a running supervisor: the same path as [`Self::add_child`]
    /// (facets, registration, exit watch), returning the new child's id.
    ///
    /// ## Example
    /// ```rust,ignore
    /// let child_actor_id = ActorId::new("worker1", "worker", "ns", "node1").unwrap();
    /// let spec = ChildSpec::worker(child_actor_id, start_fn);
    /// let child_id = supervisor.start_child(spec).await?;
    /// ```
    #[instrument(skip(self, spec), fields(supervisor_id = %self.id, child_id = %spec.actor_id))]
    pub async fn start_child(&self, spec: crate::ChildSpec) -> Result<ActorId, SupervisorError> {
        self.add_child(spec).await.map(|child| child.id().clone())
    }

    /// Stops and removes a child (Erlang/OTP `delete_child`): an alias of [`Self::remove_child`].
    #[instrument(skip(self), fields(supervisor_id = %self.id, child_id = %child_id))]
    pub async fn delete_child(&self, child_id: &ActorId) -> Result<(), SupervisorError> {
        self.remove_child(child_id).await
    }

    /// Creates the facets declared on the child spec and attaches them to `actor`, all or none.
    ///
    /// The supervisor is the only place that attaches a spec's facets (first start and every
    /// restart), so a start function must build the actor without them. A facet that cannot be
    /// created or attached fails the child with [`SupervisorError::FacetFailed`] and the ones
    /// already attached are detached: a child never runs without a facet it declared.
    pub(in crate::supervisor) async fn attach_spec_facets(
        &self,
        actor: &mut ActorInstance,
        spec: &crate::ChildSpec,
    ) -> Result<(), SupervisorError> {
        if spec.proto.facets.is_empty() {
            return Ok(());
        }
        let facets = crate::create_facets_from_proto(&spec.proto.facets, &self.facet_registry)
            .await
            .map_err(|e| self.facet_failure(spec, &e.facet_type, &e.source))?;
        let mut attached = 0u64;
        for facet in facets {
            let facet_type = facet.facet_type().to_string();
            if let Err(e) = actor.attach_facet(facet).await {
                self.detach_all_facets(actor).await;
                return Err(self.facet_failure(spec, &facet_type, &e));
            }
            attached += 1;
        }
        let scope = self.scope();
        metrics::counter!("plexspaces_supervisor_facets_attached_total",
            "tenant_id" => scope.tenant_id().to_string(),
            "namespace" => scope.namespace().to_string()
        )
        .increment(attached);
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                attached_count = attached,
                "Attached facets from ChildSpec before starting actor"
            );
        }
        Ok(())
    }

    /// Detaches every facet of an actor that is not going to run (best effort: the actor is
    /// being discarded, so a failing detach is only logged).
    pub(in crate::supervisor) async fn detach_all_facets(&self, actor: &ActorInstance) {
        for facet_type in actor.list_facets().await {
            if let Err(e) = actor.detach_facet(&facet_type).await {
                warn!(supervisor_id = %self.id, facet_type = %facet_type, error = %e,
                    "Failed to detach facet of a child that did not start");
            }
        }
    }

    /// Logs and counts a facet failure and builds its error.
    fn facet_failure(
        &self,
        spec: &crate::ChildSpec,
        facet_type: &str,
        cause: &dyn std::fmt::Display,
    ) -> SupervisorError {
        warn!(
            supervisor_id = %self.id,
            child_id = %spec.actor_id,
            facet_type = %facet_type,
            error = %cause,
            "A facet declared on the child could not be created or attached"
        );
        let scope = self.scope();
        metrics::counter!("plexspaces_supervisor_facet_attach_errors_total",
            "tenant_id" => scope.tenant_id().to_string(),
            "namespace" => scope.namespace().to_string()
        )
        .increment(1);
        SupervisorError::FacetFailed(facet_type.to_string())
    }
}
