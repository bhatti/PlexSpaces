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

//! Restarting a failed child supervisor within the restart-intensity window.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use indexmap::IndexMap;
use plexspaces_proto::supervision::v1::{SupervisorEvent, SupervisorEventType};
use tokio::sync::RwLock;
use tracing::warn;

use super::super::{SupervisedSupervisor, Supervisor, SupervisorError};
use super::child_restart::REPLACEMENT_NOT_STARTED;
use super::policy::{calculate_backoff_delay, RestartPolicy};
use crate::ActorId;

/// Action decided during restart intensity check.
#[derive(Debug, PartialEq)]
pub(crate) enum RestartAction {
    /// Intensity exceeded: emit event, escalate to parent.
    Exceeded,
    /// Temporary policy: do not restart.
    Skip,
    /// Restart after optional backoff delay.
    Restart { delay_ms: u64, restart_count: u32 },
}

/// What the policy prescribes for a child that has now been restarted `restart_count` times.
pub(crate) fn restart_action_for(policy: &RestartPolicy, restart_count: u32) -> RestartAction {
    match policy {
        RestartPolicy::Temporary => RestartAction::Skip,
        RestartPolicy::ExponentialBackoff {
            initial_delay_ms,
            max_delay_ms,
            factor,
        } => RestartAction::Restart {
            delay_ms: calculate_backoff_delay(
                restart_count,
                *initial_delay_ms,
                *max_delay_ms,
                *factor,
            ),
            restart_count,
        },
        RestartPolicy::Permanent | RestartPolicy::Transient => RestartAction::Restart {
            delay_ms: 0,
            restart_count,
        },
    }
}

/// Decides what to do about a failed child supervisor and records the attempt, all under the
/// write lock (released before any async work). `None` when the child no longer exists.
async fn next_restart_action(
    child_supervisors: &RwLock<IndexMap<ActorId, SupervisedSupervisor>>,
    supervisor_id: &ActorId,
    max_restarts: u32,
    window: Duration,
) -> Option<RestartAction> {
    let now = tokio::time::Instant::now();
    let mut supervisors = child_supervisors.write().await;
    let supervised = supervisors.get_mut(supervisor_id)?;
    supervised
        .restart_timestamps
        .retain(|&t| now.duration_since(t) < window);

    if supervised.restart_timestamps.len() >= max_restarts as usize {
        return Some(RestartAction::Exceeded);
    }
    supervised.restart_timestamps.push(now);
    supervised.restart_count += 1;
    supervised.last_restart = Some(now);
    let action = restart_action_for(&supervised.restart, supervised.restart_count);
    // The backoff follows the restarts inside the window, like a worker's (`backoff_delay`), so a
    // child supervisor failing once a day does not stay at the maximum delay; the reported
    // restart_count stays the lifetime total.
    Some(match (&supervised.restart, action) {
        (
            RestartPolicy::ExponentialBackoff {
                initial_delay_ms,
                max_delay_ms,
                factor,
            },
            _,
        ) => {
            let recent = supervised.restart_timestamps.len().saturating_sub(1) as u32;
            RestartAction::Restart {
                delay_ms: calculate_backoff_delay(
                    recent,
                    *initial_delay_ms,
                    *max_delay_ms,
                    *factor,
                ),
                restart_count: supervised.restart_count,
            }
        }
        (_, action) => action,
    })
}

/// Reports to the parent supervisor, if any, that `subject` (a child of `self_id`) exhausted its
/// restart budget: the parent handles `self_id` as a failed child supervisor, restarting it
/// within the parent's own budget or escalating further up the tree.
///
/// Boxed because the escalation recurses through the supervision tree.
pub(super) fn notify_parent_of_exhaustion<'a>(
    parent: Option<&'a Supervisor>,
    self_id: &'a ActorId,
    subject: &'a str,
) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        if let Some(parent) = parent {
            let _ = parent
                .handle_supervisor_failure(
                    self_id,
                    format!("Child {} exceeded max restarts", subject),
                )
                .await;
        }
    })
}

impl Supervisor {
    /// Handles the failure of the child supervisor `supervisor_id`: records it and restarts
    /// that child supervisor within this supervisor's restart budget, and when that budget is
    /// spent too, reports the exhaustion to this supervisor's own parent.
    ///
    /// Only the failed child supervisor restarts, whatever the strategy: the sibling-wide
    /// strategies (one-for-all, rest-for-one) apply to worker children.
    ///
    /// The restart turn covers recording the failure and charging the budget only. The backoff
    /// wait, the restart and the escalation to the parent run after it is released, so a child
    /// supervisor in backoff does not hold up the failure handling of the other children.
    pub(in crate::supervisor) async fn handle_supervisor_failure(
        &self,
        supervisor_id: &ActorId,
        reason: String,
    ) -> Result<(), SupervisorError> {
        let (max_restarts, within_seconds) = self.strategy.read().await.restart_budget();
        let action = {
            let _turn = self.restart_turn.lock().await;
            let exit_reason = crate::ExitReason::Error(reason.clone());
            self.record_failure(supervisor_id, &reason, Some(&exit_reason))
                .await;
            next_restart_action(
                &self.child_supervisors,
                supervisor_id,
                max_restarts,
                Duration::from_secs(within_seconds),
            )
            .await
        };
        self.carry_out_supervisor_restart(supervisor_id, action)
            .await
    }

    /// Restart a failed child supervisor within the given restart budget.
    ///
    /// Called by a parent supervisor when it detects that a child supervisor has failed.
    /// Tracks restart timestamps within the rolling window, emits `MaxRestartsExceeded` and
    /// escalates to the parent when the budget is spent, otherwise restarts the child
    /// supervisor's task and emits `ChildRestarted`. A Temporary child supervisor or one
    /// already removed is left alone.
    pub async fn restart_supervisor(
        &self,
        supervisor_id: &ActorId,
        max_restarts: u32,
        within_seconds: u64,
    ) -> Result<(), SupervisorError> {
        let action = next_restart_action(
            &self.child_supervisors,
            supervisor_id,
            max_restarts,
            Duration::from_secs(within_seconds),
        )
        .await;
        self.carry_out_supervisor_restart(supervisor_id, action)
            .await
    }

    /// Executes the decision of `next_restart_action`, without holding any lock while waiting.
    async fn carry_out_supervisor_restart(
        &self,
        supervisor_id: &ActorId,
        action: Option<RestartAction>,
    ) -> Result<(), SupervisorError> {
        match action {
            // Already removed via remove_supervisor_child.
            None | Some(RestartAction::Skip) => Ok(()),
            Some(RestartAction::Exceeded) => {
                self.mark_failed();
                self.emit(
                    SupervisorEventType::SupervisorEventMaxRestartsExceeded,
                    supervisor_id.to_string(),
                );
                let parent = self.parent_supervisor();
                notify_parent_of_exhaustion(parent.as_ref(), &self.id, supervisor_id).await;
                Err(SupervisorError::MaxRestartsExceeded)
            }
            Some(RestartAction::Restart {
                delay_ms,
                restart_count,
            }) => {
                if delay_ms > 0
                    && !self
                        .sleep_unless_shut_down(Duration::from_millis(delay_ms))
                        .await
                {
                    return Ok(());
                }
                self.start_child_supervisor_again(supervisor_id, restart_count)
                    .await
            }
        }
    }

    /// Rebuilds the child supervisor's subtree from its specs and reports it restarted only when
    /// that worked. A child that vanished is skipped; one that cannot be rebuilt is reported
    /// (`CHILD_RESTART_FAILED`), latched failed here and returned so the failure escalates.
    async fn start_child_supervisor_again(
        &self,
        supervisor_id: &ActorId,
        restart_count: u32,
    ) -> Result<(), SupervisorError> {
        let Some(supervisor_arc) = self
            .child_supervisors
            .read()
            .await
            .get(supervisor_id)
            .map(|s| s.supervisor.clone())
        else {
            return Ok(());
        };
        let rebuilt = supervisor_arc.read().await.rebuild_subtree().await;
        match rebuilt {
            Ok(()) => {
                self.publish(SupervisorEvent {
                    event_type: SupervisorEventType::SupervisorEventChildRestarted as i32,
                    actor_id: supervisor_id.to_string(),
                    restart_count,
                    ..Default::default()
                });
                Ok(())
            }
            Err(e) => {
                warn!(
                    child_supervisor_id = %supervisor_id,
                    error = %e,
                    "Failed to restart child supervisor"
                );
                self.report_restart_failed(supervisor_id, REPLACEMENT_NOT_STARTED);
                // The subtree is lost for good: this supervisor answers for it now.
                self.mark_failed();
                Err(SupervisorError::RestartFailed(e.to_string()))
            }
        }
    }
}
