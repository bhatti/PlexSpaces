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

//! How a supervisor relates to its children: registry hierarchy and events.

use plexspaces_proto::supervision::v1::{SupervisorEvent, SupervisorEventType};
use tokio::sync::mpsc;
use tracing::{debug, trace};

use super::super::Supervisor;
use crate::{ActorId, RequestContext, RequestContextExt};

impl Supervisor {
    /// The supervisor's own id as an actor id (its label is the id's canonical form).
    fn own_actor_id(&self) -> ActorId {
        ActorId::from(self.id.clone())
    }

    /// Publishes a supervisor event about `actor_id`.
    pub(crate) fn emit(&self, event_type: SupervisorEventType, actor_id: String) {
        self.publish(SupervisorEvent {
            event_type: event_type as i32,
            actor_id,
            ..Default::default()
        });
    }

    /// Publishes `event` without waiting for room: failure handling holds the restart turn and
    /// must never stall behind a slow or absent subscriber. An event that does not fit is
    /// dropped and counted; a closed channel (nobody listening) is not an error.
    pub(crate) fn publish(&self, event: SupervisorEvent) {
        publish_event(&self.event_tx, &self.scope, event);
    }

    /// Records `child` under this supervisor in the actor registry's hierarchy, within `scope`
    /// (the scope the child is registered under).
    pub(super) async fn register_child_relationship(&self, scope: &RequestContext, child: &ActorId) {
        self.actor_registry
            .register_parent_child(scope, &self.own_actor_id(), child)
            .await;
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!(supervisor_id = %self.id, child_id = %child, "Registered parent-child relationship in ActorRegistry");
        }
    }

    /// Removes `child` from this supervisor's hierarchy in the actor registry, within `scope`.
    pub(in crate::supervisor) async fn unregister_child_relationship(
        &self,
        scope: &RequestContext,
        child: &ActorId,
    ) {
        self.actor_registry
            .unregister_parent_child(scope, &self.own_actor_id(), child)
            .await;
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(supervisor_id = %self.id, child_id = %child, "Unregistered parent-child relationship in ActorRegistry");
        }
    }
}

/// Sends `event` on `event_tx` without waiting; see [`Supervisor::publish`].
pub(super) fn publish_event(
    event_tx: &mpsc::Sender<SupervisorEvent>,
    scope: &RequestContext,
    event: SupervisorEvent,
) {
    let event_type = event.event_type;
    if let Err(mpsc::error::TrySendError::Full(_)) = event_tx.try_send(event) {
        // The proto enum is a closed set; a value outside it counts as unspecified.
        let kind = plexspaces_proto::supervision::v1::SupervisorEventType::try_from(event_type)
            .unwrap_or(plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventUnspecified)
            .as_str_name();
        metrics::counter!("plexspaces_supervisor_events_dropped_total",
            "tenant_id" => scope.tenant_id().to_string(),
            "namespace" => scope.namespace().to_string(),
            "event_type" => kind
        )
        .increment(1);
    }
}
