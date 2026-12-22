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

//! Handling of EXIT signals from linked actors inside the message loop.
//!
//! An actor that traps exits lets its facets and behavior decide (`handle_exit` answers
//! `Propagate` to terminate or `Handle` to continue); an actor that does not trap exits
//! terminates immediately, like an Erlang process linked to a crashing peer.

use std::sync::LazyLock;
use std::time::Instant;

use super::message_loop::{LoopControl, MessageLoop};
use super::shutdown::TerminateReason;
use crate::{ActorError, ActorId, ExitAction, ExitReason};

/// Identity handed to `handle_exit` for an EXIT whose sender id is not in canonical form. Built
/// once from constants that a test proves valid.
static FALLBACK_LINKED_ACTOR_ID: LazyLock<ActorId> = LazyLock::new(|| {
    ActorId::new("unknown", "system", "default", "unknown")
        .expect("constant fallback actor id is valid")
});

/// Metric `action` label and loop control for the outcome of `handle_exit`.
///
/// A behavior error terminates the actor, like `Propagate`, but is counted separately.
pub(super) fn classify_exit_action(
    result: &Result<ExitAction, ActorError>,
) -> (&'static str, LoopControl) {
    match result {
        Ok(ExitAction::ExitActionHandle) => ("handle", LoopControl::Continue),
        // Unspecified defaults to propagating, like the proto contract.
        Ok(ExitAction::ExitActionPropagate | ExitAction::ExitActionUnspecified) => {
            ("propagate", LoopControl::Exit)
        }
        Err(_) => ("error", LoopControl::Exit),
    }
}

/// Exit reason of an actor that dies because a linked actor died and it does not trap exits.
pub(super) fn linked_exit_reason(from: ActorId, reason: ExitReason) -> ExitReason {
    ExitReason::Linked {
        actor_id: from.to_string(),
        reason: Box::new(reason),
    }
}

impl MessageLoop {
    /// Handles an EXIT signal from `from`; `reason_wire` is the wire form written by
    /// `exit_reason_to_string`. EXIT messages are never acked: they are control traffic.
    pub(super) async fn handle_exit_signal(
        &mut self,
        from: &str,
        reason_wire: &str,
    ) -> LoopControl {
        let Ok(reason) = reason_wire.parse::<ExitReason>();
        if self.context.trap_exit {
            self.handle_trapped_exit(from, reason).await
        } else {
            self.terminate_on_linked_exit(from, reason).await
        }
    }

    /// Trapping actor: facets see the signal first (priority order), then the behavior decides.
    /// An actor that does not survive the signal ends through the shared teardown.
    async fn handle_trapped_exit(&mut self, from: &str, reason: ExitReason) -> LoopControl {
        self.notify_facets_of_exit(from, &reason).await;

        let from_id = self.resolve_linked_actor(from);
        let result = self
            .behavior
            .write()
            .await
            .handle_exit(&self.context, &from_id, &reason)
            .await;
        let (action, control) = classify_exit_action(&result);
        self.record_exit_handled(action);

        match result {
            Ok(ExitAction::ExitActionPropagate | ExitAction::ExitActionUnspecified) => {
                tracing::info!(actor_id = %self.actor_id, from, reason = ?reason, "EXIT from linked actor; propagating");
                self.terminate_self(TerminateReason::LinkedExit, reason)
                    .await;
            }
            Ok(ExitAction::ExitActionHandle) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(actor_id = %self.actor_id, from, reason = ?reason, "EXIT from linked actor handled; actor continues");
                }
            }
            Err(error) => {
                self.metrics
                    .labels()
                    .counter_with(
                        "plexspaces_actor_exit_handle_errors_total",
                        "reason",
                        super::metrics::error_kind(&error),
                    )
                    .increment(1);
                tracing::error!(actor_id = %self.actor_id, from, error = %error, "Error handling EXIT; terminating actor");
                let failure = ExitReason::Error(format!("handle_exit failed: {error}"));
                self.terminate_self(TerminateReason::ExitHandlerFailed, failure)
                    .await;
            }
        }
        control
    }

    /// Non-trapping actor: terminates with the signal wrapped as a linked exit.
    async fn terminate_on_linked_exit(&mut self, from: &str, reason: ExitReason) -> LoopControl {
        self.metrics
            .labels()
            .counter("plexspaces_actor_exit_propagated_total")
            .increment(1);
        tracing::info!(actor_id = %self.actor_id, from, reason = ?reason, "EXIT from linked actor; not trapping, terminating");

        let linked = linked_exit_reason(self.resolve_linked_actor(from), reason);
        self.terminate_self(TerminateReason::LinkedExit, linked)
            .await;
        LoopControl::Exit
    }

    /// Calls `on_exit` on every facet and records how long it took and how many failed.
    async fn notify_facets_of_exit(&self, from: &str, reason: &ExitReason) {
        let started = Instant::now();
        let errors = self
            .facets
            .write()
            .await
            .call_on_exit(&self.actor_id, from, reason)
            .await;
        let elapsed = started.elapsed();

        let labels = self.metrics.labels();
        if errors.is_empty() {
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(actor_id = %self.actor_id, from, duration_ms = elapsed.as_millis(), "All facets handled EXIT signal");
            }
        } else {
            labels
                .counter("plexspaces_actor_facet_exit_errors_total")
                .increment(errors.len() as u64);
            tracing::warn!(
                actor_id = %self.actor_id,
                from,
                error_count = errors.len(),
                "Some facets failed to handle EXIT signal; continuing with handle_exit"
            );
        }
        labels
            .counter("plexspaces_actor_facet_exit_total")
            .increment(1);
    }

    /// Counts one `handle_exit` outcome.
    fn record_exit_handled(&self, action: &'static str) {
        self.metrics
            .labels()
            .counter_with("plexspaces_actor_exit_handled_total", "action", action)
            .increment(1);
    }

    /// Parses the id of the linked actor; an id that is not canonical maps to a fixed fallback.
    fn resolve_linked_actor(&self, from: &str) -> ActorId {
        ActorId::from_canonical(from).unwrap_or_else(|error| {
            tracing::warn!(
                actor_id = %self.actor_id,
                from,
                error = %error,
                "Received EXIT from non-canonical linked actor id; using fallback actor identity"
            );
            FALLBACK_LINKED_ACTOR_ID.clone()
        })
    }
}
