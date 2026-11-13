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

//! Adding and removing child supervisors (hierarchical supervision trees).

use std::sync::Arc;

use plexspaces_proto::supervision::v1::{EventPropagation, SupervisorEventType};
use tokio::sync::{mpsc, RwLock};
use tracing::debug;

use super::super::{
    RestartPolicy, SupervisedSupervisor, Supervisor, SupervisorError, SupervisorEvent,
};
use super::child_trait::SupervisedChild;
use crate::ActorId;

impl Supervisor {
    /// Add a child supervisor (for hierarchical supervision trees)
    ///
    /// ## Purpose
    /// Adds a child supervisor to this parent supervisor, creating a hierarchical
    /// supervision tree (Erlang/OTP-style). Events from the child supervisor are
    /// forwarded to the parent according to the event propagation policy.
    ///
    /// ## Arguments
    /// * `child_supervisor` - The child supervisor instance (with its own event receiver)
    /// * `child_event_rx` - Event receiver from child supervisor
    /// * `event_propagation` - How child events propagate to parent (proto-defined policy)
    /// * `restart` - Restart policy for this child supervisor
    /// * `shutdown_timeout_ms` - Shutdown timeout for graceful stop
    ///
    /// ## Event Forwarding (Proto-First Design)
    /// This method spawns a task to forward events from child to parent:
    /// ```text
    /// ChildSupervisor -> ForwardingTask -> ParentSupervisor
    /// ```
    /// The forwarding task is NOT stored in SupervisedSupervisor struct (proto-first principle).
    /// When channel abstraction arrives, we replace mpsc with Channel, no refactoring needed.
    ///
    /// ## Example
    /// ```rust,ignore
    /// use plexspaces_supervisor::*;
    /// use plexspaces_proto::supervision::v1::EventPropagation;
    /// use std::sync::Arc;
    ///
    /// # async fn example(registry: Arc<crate::ActorRegistry>, facets: Arc<plexspaces_facet::FacetRegistry>) -> Result<(), SupervisorError> {
    /// let (parent, _) = Supervisor::new(
    ///     "parent".to_string(),
    ///     SupervisionStrategy::OneForOne { max_restarts: 3, within_seconds: 60 },
    ///     registry.clone(),
    ///     facets.clone(),
    /// );
    ///
    /// let (child, child_rx) = Supervisor::new(
    ///     "child".to_string(),
    ///     SupervisionStrategy::OneForAll { max_restarts: 3, within_seconds: 60 },
    ///     registry,
    ///     facets,
    /// );
    ///
    /// parent.add_supervisor_child(
    ///     child,
    ///     child_rx,
    ///     EventPropagation::EventPropagationForwardAll,
    ///     RestartPolicy::Permanent,
    ///     Some(5000)  // 5 second shutdown timeout
    /// ).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn add_supervisor_child(
        &self,
        child_supervisor: Supervisor,
        child_event_rx: mpsc::Receiver<SupervisorEvent>,
        event_propagation: EventPropagation,
        restart: RestartPolicy,
        shutdown_timeout_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        let child_id = child_supervisor.id.clone();
        // A nested supervisor belongs to its parent's tenant.
        let mut child = child_supervisor;
        child.scope = self.scope.clone();
        let handle = child.start().await.map_err(|e| {
            SupervisorError::ActorCreationFailed(format!(
                "Failed to start child supervisor: {}",
                e.message
            ))
        })?;
        self.forward_child_events(child_event_rx, event_propagation);

        // The handle belongs to the supervisor's lifetime task, which only ends when aborted by
        // `shutdown()`; child supervisor failures surface as events, not task exits, so there is
        // no exit to watch for restarting it.
        self.child_supervisors.write().await.insert(
            child_id.clone(),
            SupervisedSupervisor {
                supervisor: Arc::new(RwLock::new(child)),
                handle: Some(handle),
                restart_count: 0,
                last_restart: None,
                restart_timestamps: Vec::new(),
                restart,
                shutdown_timeout_ms,
            },
        );

        let child_actor_id = ActorId::from(child_id.clone());
        self.register_child_relationship(&self.scope, &child_actor_id)
            .await;
        self.emit(SupervisorEventType::SupervisorEventChildStarted, child_id);
        Ok(())
    }

    /// Remove a child supervisor from this supervisor
    ///
    /// ## Purpose
    /// Stops and removes a child supervisor, cleaning up parent-child relationships
    /// and unregistering from ActorRegistry.
    ///
    /// ## Arguments
    /// * `supervisor_id` - ID of the child supervisor to remove
    ///
    /// ## Returns
    /// Success or error if supervisor not found
    pub async fn remove_supervisor_child(
        &self,
        supervisor_id: &str,
    ) -> Result<(), SupervisorError> {
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                supervisor_id = %self.id,
                child_supervisor_id = %supervisor_id,
                "Removing child supervisor from supervisor"
            );
        }
        let child_actor_id = ActorId::from(supervisor_id.to_string());
        self.unregister_child_relationship(&self.scope, &child_actor_id)
            .await;

        let Some(mut supervised) = self
            .child_supervisors
            .write()
            .await
            .shift_remove(supervisor_id)
        else {
            return Err(SupervisorError::ChildNotFound(
                supervisor_id.to_string().into(),
            ));
        };
        if let Some(handle) = supervised.handle.take() {
            handle.abort();
        }
        // Also shut the supervisor down so its own children are cleaned up.
        if let Ok(mut child_supervisor) = supervised.supervisor.try_write() {
            let _ = child_supervisor.shutdown().await;
        }
        self.emit(
            SupervisorEventType::SupervisorEventChildStopped,
            supervisor_id.to_string(),
        );
        Ok(())
    }

    /// Forwards a child supervisor's events to this supervisor according to the propagation
    /// policy. The task is lightweight and exits when the child's event channel closes.
    fn forward_child_events(
        &self,
        mut child_event_rx: mpsc::Receiver<SupervisorEvent>,
        event_propagation: EventPropagation,
    ) {
        let parent_tx = self.event_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = child_event_rx.recv().await {
                if should_forward(&event_propagation, event.event_type) {
                    let _ = parent_tx.send(event).await;
                }
            }
        });
    }
}

/// Whether an event of `event_type` propagates to the parent under `propagation`.
///
/// `ForwardAll` forwards everything, `FilterCritical` only child failures and exhausted
/// restart budgets, `None` nothing.
pub(super) fn should_forward(propagation: &EventPropagation, event_type: i32) -> bool {
    match propagation {
        EventPropagation::EventPropagationForwardAll => true,
        EventPropagation::EventPropagationFilterCritical => {
            event_type == SupervisorEventType::SupervisorEventChildFailed as i32
                || event_type == SupervisorEventType::SupervisorEventMaxRestartsExceeded as i32
        }
        EventPropagation::EventPropagationNone => false,
    }
}
