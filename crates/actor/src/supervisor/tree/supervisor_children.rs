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
use super::super::builder::StopTaskFailure;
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
        self.ensure_open()?;
        if self.child_supervisors.read().await.contains_key(&child_id) {
            return Err(SupervisorError::ConfigError(format!(
                "child supervisor {child_id} is already supervised here"
            )));
        }
        // A nested supervisor belongs to its parent's tenant.
        let mut child = child_supervisor;
        child.set_scope(self.scope());
        // The child reports an exhausted budget to this supervisor, which restarts it or
        // escalates; the link is weak so a dropped tree is freed, not leaked by a cycle.
        let _ = child.parent.set(Arc::downgrade(&self.inner));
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
        // Checked again under the write lock: a shutdown that finished while the child started
        // has already drained the map, and a child inserted now would be owned by nobody. The
        // duplicate check repeats for the same reason (a concurrent add of the same id).
        let mut supervisors = self.child_supervisors.write().await;
        let refusal = match self.ensure_open() {
            Err(error) => Some(error),
            Ok(()) if supervisors.contains_key(&child_id) => Some(SupervisorError::ConfigError(
                format!("child supervisor {child_id} is already supervised here"),
            )),
            Ok(()) => None,
        };
        if let Some(error) = refusal {
            drop(supervisors);
            let _ = child.shutdown().await;
            return Err(error);
        }
        supervisors.insert(
            child_id.clone(),
            SupervisedSupervisor {
                start_seq: self.next_start_seq(),
                supervisor: Arc::new(RwLock::new(child)),
                handle: Some(handle),
                restart_count: 0,
                last_restart: None,
                restart_timestamps: Vec::new(),
                restart,
                shutdown_timeout_ms,
            },
        );
        drop(supervisors);

        self.register_child_relationship(&self.scope(), &child_id).await;
        self.emit(SupervisorEventType::SupervisorEventChildStarted, child_id.to_string());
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
        supervisor_id: &ActorId,
    ) -> Result<(), SupervisorError> {
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                supervisor_id = %self.id,
                child_supervisor_id = %supervisor_id,
                "Removing child supervisor from supervisor"
            );
        }
        self.unregister_child_relationship(&self.scope(), supervisor_id).await;

        let Some(mut supervised) = self
            .child_supervisors
            .write()
            .await
            .shift_remove(supervisor_id)
        else {
            return Err(SupervisorError::ChildNotFound(supervisor_id.clone().into()));
        };
        if let Some(handle) = supervised.handle.take() {
            handle.abort();
        }
        // Shut the subtree down too, bounded like any child stop: a busy one is an error, never
        // a silent skip that leaves its workers running unowned.
        let deadline = self.child_deadline(
            self.default_deadline(),
            supervised.shutdown_timeout_ms.map(std::time::Duration::from_millis),
        );
        let stopped = match tokio::time::timeout_at(deadline, supervised.supervisor.read()).await {
            Ok(child_supervisor) => child_supervisor.stop_tree(deadline).await,
            Err(_) => Err(SupervisorError::ShutdownTaskFailed(StopTaskFailure::SupervisorBusy)),
        };
        self.emit(
            SupervisorEventType::SupervisorEventChildStopped,
            supervisor_id.to_string(),
        );
        stopped
    }

    /// Forwards a child supervisor's events to this supervisor according to the propagation
    /// policy. The task is lightweight and exits when the child's event channel closes.
    fn forward_child_events(
        &self,
        mut child_event_rx: mpsc::Receiver<SupervisorEvent>,
        event_propagation: EventPropagation,
    ) {
        let parent_tx = self.event_tx.clone();
        let scope = self.scope();
        tokio::spawn(async move {
            forward_events(&mut child_event_rx, &parent_tx, &scope, &event_propagation).await;
        });
    }
}

/// Moves the child's events to the parent until the child's channel closes. A full parent
/// channel drops the event (counted), like every other publish: waiting would park this task
/// for as long as nobody reads the parent's events.
async fn forward_events(
    child_event_rx: &mut mpsc::Receiver<SupervisorEvent>,
    parent_tx: &mpsc::Sender<SupervisorEvent>,
    scope: &crate::RequestContext,
    propagation: &EventPropagation,
) {
    while let Some(event) = child_event_rx.recv().await {
        if should_forward(propagation, event.event_type) {
            super::relations::publish_event(parent_tx, scope, event);
        }
    }
}

#[cfg(test)]
mod forward_tests {
    use super::*;
    use crate::{RequestContext, RequestContextExt};

    #[tokio::test]
    async fn a_parent_channel_that_nobody_reads_never_parks_the_forwarder() {
        let (child_tx, mut child_rx) = mpsc::channel(8);
        let (parent_tx, mut parent_rx) = mpsc::channel(1);
        let scope = RequestContext::new_without_auth("t".into(), "ns".into());
        for _ in 0..5 {
            child_tx.send(SupervisorEvent::default()).await.unwrap();
        }
        drop(child_tx);

        // Completes only if no send waits for room in the full parent channel (the long guard
        // turns a hang into a failure and never fires on a loaded machine).
        let forwarding = forward_events(
            &mut child_rx,
            &parent_tx,
            &scope,
            &EventPropagation::EventPropagationForwardAll,
        );
        tokio::time::timeout(std::time::Duration::from_secs(60), forwarding)
            .await
            .expect("the forwarder finished");

        assert!(parent_rx.try_recv().is_ok(), "the first event fits");
        assert!(
            matches!(parent_rx.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)),
            "the rest were dropped, not queued"
        );
    }
}

/// Whether an event of `event_type` propagates to the parent under `propagation`.
///
/// `ForwardAll` forwards everything, `FilterCritical` only child failures, exhausted restart
/// budgets and failed replacements (the child is left without an instance), `None` nothing.
pub(super) fn should_forward(propagation: &EventPropagation, event_type: i32) -> bool {
    match propagation {
        EventPropagation::EventPropagationForwardAll => true,
        EventPropagation::EventPropagationFilterCritical => {
            event_type == SupervisorEventType::SupervisorEventChildFailed as i32
                || event_type == SupervisorEventType::SupervisorEventMaxRestartsExceeded as i32
                || event_type == SupervisorEventType::SupervisorEventChildRestartFailed as i32
        }
        EventPropagation::EventPropagationNone => false,
    }
}
