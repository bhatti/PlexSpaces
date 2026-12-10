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

//! Reacting to a child failure: recording it and applying the supervision strategy.

use plexspaces_proto::supervision::v1::{SupervisorEvent, SupervisorEventType, SupervisorStats};
use tracing::{instrument, warn};

use super::super::{SupervisionStrategy, Supervisor, SupervisorError};
use crate::{ActorId, ExitReason};

impl Supervisor {
    /// Handle child failure
    ///
    /// Failures of one supervisor are handled one at a time (see `restart_turn`). A child
    /// that is left without a running instance because its restart failed is removed.
    ///
    /// ## Arguments
    /// * `id` - Actor ID that failed
    /// * `reason` - Failure reason as a string (parsed when `exit_reason` is absent)
    /// * `exit_reason` - Exit reason (None if unknown, will be parsed from reason string)
    #[instrument(skip(self), fields(supervisor_id = %self.id, child_id = %id, reason = %reason))]
    pub async fn handle_failure(
        &self,
        id: &ActorId,
        reason: String,
        exit_reason: Option<ExitReason>,
    ) -> Result<(), SupervisorError> {
        let _turn = self.restart_turn.lock().await;
        self.apply_failure(id, None, reason, exit_reason, false).await
    }

    /// Records the failure of `id` and applies the strategy, then removes the children that
    /// are not coming back (see `reap_dead_children`); `ended_instance` is the instance of
    /// `id` whose end is being handled, if known. The caller holds the restart turn.
    ///
    /// With `retry_failed_start` a failed replacement leaves its child listed without an
    /// instance (not reaped), so the caller can retry it within the restart budget.
    pub(super) async fn apply_failure(
        &self,
        id: &ActorId,
        ended_instance: Option<tokio::task::Id>,
        reason: String,
        exit_reason: Option<ExitReason>,
        retry_failed_start: bool,
    ) -> Result<(), SupervisorError> {
        let exit_reason = exit_reason.or_else(|| reason.parse::<ExitReason>().ok());
        warn!(
            supervisor_id = %self.id,
            child_id = %id,
            reason = %reason,
            exit_reason = ?exit_reason,
            "Handling child failure"
        );
        self.record_failure(id, &reason, exit_reason.as_ref()).await;

        // The restart methods take their own locks, so none may be held here: read the
        // strategy and release the lock first.
        let strategy = self.strategy.read().await.clone();
        let outcome = match strategy {
            SupervisionStrategy::Adaptive {
                initial_strategy,
                learning_rate,
            } => {
                self.apply_adaptive_strategy(id, &initial_strategy, learning_rate)
                    .await
            }
            fixed => self.restart_with(&fixed, id, exit_reason).await,
        };
        let awaiting_retry =
            retry_failed_start && outcome.as_ref().is_err_and(SupervisorError::is_retryable_start);
        if !awaiting_retry {
            self.reap_dead_children(id, ended_instance).await;
        }
        outcome
    }

    /// Counts the failure by kind and reports it, with the full reason text, to subscribers.
    ///
    /// The statistics key is the proto exit-reason name, a closed set, so a crash message
    /// (arbitrary text, possibly unique per failure) cannot grow the map without bound.
    pub(super) async fn record_failure(
        &self,
        id: &ActorId,
        reason: &str,
        exit_reason: Option<&ExitReason>,
    ) {
        {
            let kind = exit_reason.map_or("EXIT_REASON_UNSPECIFIED", |r| r.to_proto().as_str_name());
            let mut stats = self.stats.write().await;
            let failure_count = stats
                .failure_patterns
                .entry(kind.to_string())
                .or_insert(0);
            *failure_count += 1;
            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(
                    child_id = %id,
                    failure_count = *failure_count,
                    "Recorded failure pattern"
                );
            }
        }
        self.publish(SupervisorEvent {
            event_type: SupervisorEventType::SupervisorEventChildFailed as i32,
            actor_id: id.to_string(),
            reason: reason.to_string(),
            ..Default::default()
        });
    }

    /// Applies a fixed (non-adaptive) strategy to the failure of `id`.
    async fn restart_with(
        &self,
        strategy: &SupervisionStrategy,
        id: &ActorId,
        exit_reason: Option<ExitReason>,
    ) -> Result<(), SupervisorError> {
        match strategy {
            SupervisionStrategy::OneForOne {
                max_restarts,
                within_seconds,
            } => {
                self.restart_one(id, *max_restarts, *within_seconds, exit_reason)
                    .await
            }
            SupervisionStrategy::OneForAll {
                max_restarts,
                within_seconds,
            } => {
                self.restart_all(id, *max_restarts, *within_seconds, exit_reason)
                    .await
            }
            SupervisionStrategy::RestForOne {
                max_restarts,
                within_seconds,
            } => {
                self.restart_rest_for_one(id, *max_restarts, *within_seconds, exit_reason)
                    .await
            }
            // A nested adaptive strategy has no restart of its own.
            SupervisionStrategy::Adaptive { .. } => Ok(()),
        }
    }

    /// Restart all actors (one-for-all); see `restart_group` for the semantics.
    async fn restart_all(
        &self,
        failed_id: &ActorId,
        max_restarts: u32,
        within_seconds: u64,
        exit_reason: Option<ExitReason>,
    ) -> Result<(), SupervisorError> {
        let group: Vec<ActorId> = self.children.read().await.keys().cloned().collect();
        self.restart_group(failed_id, group, max_restarts, within_seconds, exit_reason)
            .await
    }

    /// Restart failed actor and all started after it (rest-for-one); see `restart_group` for
    /// the semantics.
    async fn restart_rest_for_one(
        &self,
        failed_id: &ActorId,
        max_restarts: u32,
        within_seconds: u64,
        exit_reason: Option<ExitReason>,
    ) -> Result<(), SupervisorError> {
        // The children are kept in start order, so everything from the failed actor on is
        // "the rest".
        let group: Vec<ActorId> = {
            let children = self.children.read().await;
            let Some(failed_index) = children.get_index_of(failed_id) else {
                return Err(SupervisorError::ChildNotFound(failed_id.to_string().into()));
            };
            children.keys().skip(failed_index).cloned().collect()
        };
        self.restart_group(failed_id, group, max_restarts, within_seconds, exit_reason)
            .await
    }

    /// Apply adaptive supervision strategy
    ///
    /// ## Adaptation Logic
    /// - If failed_restarts > successful_restarts * 2: Switch to OneForAll (more conservative)
    /// - Otherwise: Use initial strategy
    /// - Emit StrategyAdapted event when strategy changes
    async fn apply_adaptive_strategy(
        &self,
        id: &ActorId,
        initial_strategy: &SupervisionStrategy,
        learning_rate: f64,
    ) -> Result<(), SupervisorError> {
        let adapted = adapted_strategy(&*self.stats.read().await, initial_strategy);
        if let Some(adapted) = &adapted {
            *self.strategy.write().await = SupervisionStrategy::Adaptive {
                initial_strategy: Box::new(adapted.clone()),
                learning_rate,
            };
            self.stats.write().await.strategy_adaptations += 1;
            self.publish(SupervisorEvent {
                event_type: SupervisorEventType::SupervisorEventStrategyAdapted as i32,
                ..Default::default()
            });
        }
        let effective = adapted.as_ref().unwrap_or(initial_strategy);
        // Adaptive restarts do not carry the exit reason.
        self.restart_with(effective, id, None).await
    }
}

/// The more conservative strategy to switch to, if the failure history calls for it.
///
/// When failed restarts outnumber successful ones more than two to one, a one-for-one
/// strategy is replaced by one-for-all with the same restart budget. Other strategies are
/// kept (`None`).
pub(super) fn adapted_strategy(
    stats: &SupervisorStats,
    initial_strategy: &SupervisionStrategy,
) -> Option<SupervisionStrategy> {
    if stats.failed_restarts <= stats.successful_restarts * 2 {
        return None;
    }
    match initial_strategy {
        SupervisionStrategy::OneForOne {
            max_restarts,
            within_seconds,
        } => Some(SupervisionStrategy::OneForAll {
            max_restarts: *max_restarts,
            within_seconds: *within_seconds,
        }),
        _ => None,
    }
}
