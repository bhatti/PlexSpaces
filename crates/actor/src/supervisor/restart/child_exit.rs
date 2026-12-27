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

/// Shortest wait before a failed replacement is started again.
const MIN_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Shortest wait between two restarts of one child inside the restart window.
const MIN_RESTART_SPACING: Duration = Duration::from_millis(100);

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
            // Boxed: the restart future is ~15 KB and would otherwise sit inside this task's
            // state for the whole life of every idle child; boxed, it is allocated only on an exit.
            Box::pin(supervisor.handle_child_exit(&child_id, instance, exit.reason)).await;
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
        if !self.wait_out_backoff(id).await {
            return;
        }
        let mut outcome = {
            let _turn = self.restart_turn.lock().await;
            if !self.is_current_instance(id, instance).await {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(child_id = %id, "Ignoring the exit of a replaced child instance");
                }
                return;
            }
            let held = tokio::time::Instant::now();
            let text = exit_reason_to_string(&reason);
            let outcome = self
                .apply_failure(id, Some(instance), text, Some(reason), true)
                .await;
            self.record_turn_hold(held.elapsed());
            outcome
        };
        // A replacement that failed to start is another failure charged to the budget (OTP): it
        // is retried after a delay, outside the turn, until it starts or the budget is spent.
        // The tenant cap is as transient as a failed start: another actor may stop meanwhile.
        let retryable = |outcome: &Result<(), SupervisorError>| {
            outcome
                .as_ref()
                .is_err_and(SupervisorError::is_retryable_start)
        };
        let retried = retryable(&outcome);
        // At most the budget of retries per failure, whatever the window: a backoff longer than
        // the window would otherwise let every attempt see an empty window and retry forever.
        let (max_restarts, within_seconds) = self.strategy.read().await.restart_budget();
        let mut retries = 0u32;
        while retryable(&outcome) {
            if retries >= max_restarts {
                self.report_budget_exceeded(id, max_restarts, within_seconds);
                outcome = Err(SupervisorError::MaxRestartsExceeded);
                break;
            }
            retries += 1;
            if !self
                .sleep_unless_shut_down(self.retry_delay(id).await)
                .await
            {
                return;
            }
            let _turn = self.restart_turn.lock().await;
            outcome = self.retry_unstarted_children().await;
        }
        if retried {
            // In the turn: another failure's replacement has no handle until it is committed,
            // and an unlocked reap would remove that child as "dead".
            let _turn = self.restart_turn.lock().await;
            self.reap_dead_children(id, None).await;
        }
        match outcome {
            Ok(()) => {}
            Err(SupervisorError::MaxRestartsExceeded) => {
                let parent = self.parent_supervisor();
                notify_parent_of_exhaustion(parent.as_ref(), &self.id, &id.to_string()).await;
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
    /// Returns `false` when the supervisor shut down meanwhile: nothing is restarted then.
    async fn wait_out_backoff(&self, id: &ActorId) -> bool {
        let delay = self.backoff_delay(id).await;
        delay.is_zero() || self.sleep_unless_shut_down(delay).await
    }

    /// Sleeps `delay` unless the supervisor shuts down first; returns whether it fully elapsed.
    pub(in crate::supervisor) async fn sleep_unless_shut_down(&self, delay: Duration) -> bool {
        crate::supervisor::sleep_unless_shut_down(&self.shutting_down, delay).await
    }

    /// The wait before retrying a replacement that failed to start: the child's backoff, but
    /// never less than `MIN_RETRY_DELAY`, so a start that keeps failing cannot spin.
    async fn retry_delay(&self, id: &ActorId) -> Duration {
        self.backoff_delay(id).await.max(MIN_RETRY_DELAY)
    }

    /// The delay before restarting `id`, from its policy and recent restarts.
    pub(in crate::supervisor) async fn backoff_delay(&self, id: &ActorId) -> Duration {
        let window = self.strategy.read().await.restart_window();
        let children = self.children.read().await;
        let Some(child) = children.get(id) else {
            return Duration::ZERO;
        };
        let now = tokio::time::Instant::now();
        let recent_restarts = child
            .restart_timestamps
            .iter()
            .filter(|&&restarted| now.duration_since(restarted) < window)
            .count();
        let policy_delay = match RestartPolicy::try_from(&child.spec.proto) {
            Ok(RestartPolicy::ExponentialBackoff {
                initial_delay_ms,
                max_delay_ms,
                factor,
            }) => Duration::from_millis(calculate_backoff_delay(
                recent_restarts as u32,
                initial_delay_ms,
                max_delay_ms,
                factor,
            )),
            _ => Duration::ZERO,
        };
        // The floor applies to every policy once a restart is in the window: a child that
        // crashes right after start must not spin the supervisor at full speed.
        if recent_restarts == 0 {
            policy_delay
        } else {
            policy_delay.max(MIN_RESTART_SPACING)
        }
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
            // No instance left: its restart failed, so it is gone for good, not just finished.
            if child.handle.is_none() {
                self.mark_failed();
            }
            self.unregister_child_relationship(&child.scope, &id).await;
            self.emit(
                SupervisorEventType::SupervisorEventChildStopped,
                id.to_string(),
            );
        }
    }
}
