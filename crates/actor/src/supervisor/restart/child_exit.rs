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

//! Reacting to the exit of a supervised worker.
//!
//! The registry's termination watcher tears a dead actor down and reports how it ended; the
//! supervisor spawns one task per child instance that waits for that report and applies the
//! restart policy (`handle_failure`). A stop the supervisor itself requested is not a failure
//! and is ignored, as is the report of an instance that has already been replaced.

use std::time::Duration;

use plexspaces_proto::supervision::v1::SupervisorEventType;
use tokio::sync::oneshot;
use tracing::{debug, warn};

use super::super::{SupervisedActor, Supervisor, SupervisorError};
use super::policy::{calculate_backoff_delay, RestartPolicy};
use super::supervisor_restart::notify_parent_of_exhaustion;
use crate::actor_registry::ActorExit;
use crate::{exit_reason_to_string, ActorId, ExitReason};

impl Supervisor {
    /// Starts the task that reacts to the end of the child instance whose loop task is
    /// `instance`. `exit` is the report of the instance's termination watcher.
    pub(in crate::supervisor) fn supervise_exit(
        &self,
        child_id: ActorId,
        instance: tokio::task::Id,
        exit: oneshot::Receiver<ActorExit>,
    ) {
        let supervisor = self.clone();
        tokio::spawn(async move {
            // The watcher drops its sender unanswered only when the runtime is shutting down.
            let Ok(exit) = exit.await else {
                return;
            };
            if exit.requested {
                return;
            }
            supervisor
                .handle_child_exit(&child_id, instance, exit.reason)
                .await;
        });
    }

    /// Applies the supervision strategy to a child whose instance `instance` ended on its own
    /// with `reason`, and removes the children that are not coming back.
    ///
    /// The backoff wait of an exponential-backoff child comes first and outside the restart
    /// turn, so a waiting child does not hold up the other children's restarts. The turn then
    /// makes the instance check and the restart one atomic decision: when two children crash
    /// together, the second sees (after the first group restart) that its instance was
    /// replaced and does nothing.
    pub(in crate::supervisor) async fn handle_child_exit(
        &self,
        id: &ActorId,
        instance: tokio::task::Id,
        reason: ExitReason,
    ) {
        self.wait_out_backoff(id).await;
        let outcome = {
            let _turn = self.restart_turn.lock().await;
            if !self.is_current_instance(id, instance).await {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(child_id = %id, "Ignoring the exit of a replaced child instance");
                }
                return;
            }
            let text = exit_reason_to_string(&reason);
            self.apply_failure(id, Some(instance), text, Some(reason)).await
        };
        match outcome {
            Ok(()) => {}
            Err(SupervisorError::MaxRestartsExceeded) => {
                notify_parent_of_exhaustion(self.parent.as_deref(), &self.id, &id.to_string())
                    .await;
            }
            Err(e) => warn!(
                supervisor_id = %self.id,
                child_id = %id,
                error = %e,
                "Failed to restart child"
            ),
        }
    }

    /// Waits the exponential-backoff delay of `id` (nothing for other policies): the delay
    /// grows with the child's restarts inside the restart-intensity window, so a crash loop
    /// slows down instead of burning its budget in a hot loop. Uses the tokio clock.
    async fn wait_out_backoff(&self, id: &ActorId) {
        let delay = self.backoff_delay(id).await;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    /// The delay before restarting `id`, from its policy and recent restarts.
    pub(in crate::supervisor) async fn backoff_delay(&self, id: &ActorId) -> Duration {
        let window = self.strategy.read().await.restart_window();
        let children = self.children.read().await;
        let Some(child) = children.get(id) else {
            return Duration::ZERO;
        };
        let Ok(RestartPolicy::ExponentialBackoff {
            initial_delay_ms,
            max_delay_ms,
            factor,
        }) = RestartPolicy::try_from(&child.spec.proto)
        else {
            return Duration::ZERO;
        };
        let now = tokio::time::Instant::now();
        let recent_restarts = child
            .restart_timestamps
            .iter()
            .filter(|&&restarted| now.duration_since(restarted) < window)
            .count();
        Duration::from_millis(calculate_backoff_delay(
            recent_restarts as u32,
            initial_delay_ms,
            max_delay_ms,
            factor,
        ))
    }

    /// Whether `instance` is still the child's running instance (the child exists and was not
    /// restarted since).
    async fn is_current_instance(&self, id: &ActorId, instance: tokio::task::Id) -> bool {
        self.children
            .read()
            .await
            .get(id)
            .and_then(|child| child.handle.as_ref())
            .is_some_and(|handle| handle.id() == instance)
    }

    /// Removes the children that are not coming back after `handled` (whose ended instance was
    /// `ended_instance`, when known) was dealt with: `handled` itself when it still holds the
    /// instance that ended (temporary, transient after a normal exit, or budget exhausted), and any child
    /// whose restart failed and left it without a running instance (a half-restarted group).
    /// A child that was restarted holds a new instance and stays, even if that one is already
    /// gone: its own exit report decides it, with restart accounting.
    pub(in crate::supervisor) async fn reap_dead_children(
        &self,
        handled: &ActorId,
        ended_instance: Option<tokio::task::Id>,
    ) {
        let removed: Vec<(ActorId, SupervisedActor)> = {
            let mut children = self.children.write().await;
            let dead: Vec<ActorId> = children
                .iter()
                .filter(|(id, child)| match child.handle.as_ref() {
                    None => true,
                    Some(handle) => *id == handled && Some(handle.id()) == ended_instance,
                })
                .map(|(id, _)| id.clone())
                .collect();
            dead.into_iter()
                .filter_map(|id| children.shift_remove(&id).map(|child| (id, child)))
                .collect()
        };
        for (id, child) in removed {
            self.unregister_child_relationship(&child.scope, &id).await;
            self.emit(SupervisorEventType::SupervisorEventChildStopped, id.to_string());
        }
    }
}
