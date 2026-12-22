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

//! Actor teardown: the single sequence every way of ending an actor goes through.
//!
//! An explicit stop (`ActorInstance::stop`, the registry's `ActorStateHandle::stop_actor`), an
//! EXIT signal from a linked actor, a failing `handle_exit` and a poisoned WASM instance all end
//! in [`ActorRuntimeHandle::terminate`], so facets are always notified and detached, the
//! side-effect recorder is cleared, the gauges stay balanced and the actor ends in `Terminated`
//! exactly once, written only after the last hook returned.

use std::time::Duration;

use super::lifecycle::on_deactivate;
use super::metrics::{error_kind, report_facet_errors, ActorLabels};
use super::state::{begin_transition, can_stop, ActorRuntimeHandle, LoopStop};
use super::{ActorInstance, ActorState};
use crate::{ActorError, ExitReason};

/// How long the message loop gets to finish the message it is handling once the drain deadline
/// has passed. The wait ends as soon as the loop exits, so the full grace is only paid by a
/// handler that is still running; it is then cancelled, and aborted only if the loop does not
/// react. The same grace applies to in-memory and durable mailboxes.
const HANDLER_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Upper bound for flushing a durable mailbox before the actor stops.
const MAILBOX_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a graceful stop (passivation, LRU eviction, explicit stop) lets the actor keep
/// processing the messages already queued for it before it terminates anyway, like
/// `http.Server.Shutdown` or a Kubernetes termination grace period. New mail is refused from
/// the start of the stop (see `Mailbox::close_intake`), so the backlog can only shrink.
/// Messages still queued at the deadline are dropped, logged and counted in
/// `plexspaces_actor_drain_dropped_total`. Equal to [`HANDLER_SHUTDOWN_GRACE`] so a stop never
/// waits longer for a backlog than for a single stuck handler.
pub(crate) const MESSAGE_DRAIN_TIMEOUT: Duration = HANDLER_SHUTDOWN_GRACE;

/// Longest a graceful actor stop can legitimately take: the message drain, the grace of the
/// handler running at its deadline, and the durable mailbox flush. A supervisor must not give
/// up on a child before this.
pub(crate) const MAX_GRACEFUL_STOP: Duration = Duration::from_secs(
    MESSAGE_DRAIN_TIMEOUT.as_secs()
        + HANDLER_SHUTDOWN_GRACE.as_secs()
        + MAILBOX_DRAIN_TIMEOUT.as_secs(),
);

/// Why the runtime terminates an actor; the closed value set of the `reason` label of
/// `plexspaces_actor_terminate_total`. [`ExitReason`] is what the behavior and the linked actors
/// see; this is the runtime's own classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TerminateReason {
    /// Explicit stop by the node, a supervisor or the owner of the instance.
    Shutdown,
    /// A linked actor exited and this actor does not survive it: it does not trap exits, or its
    /// `handle_exit` asked to propagate.
    LinkedExit,
    /// `handle_exit` returned an error.
    ExitHandlerFailed,
    /// The runtime instance behind the behavior can no longer run.
    PoisonedInstance,
    /// Every handle that could stop the actor was dropped without a stop.
    OwnerDropped,
}

impl TerminateReason {
    /// Metric label value.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::LinkedExit => "linked_exit",
            Self::ExitHandlerFailed => "exit_handler_failed",
            Self::PoisonedInstance => "poisoned",
            Self::OwnerDropped => "owner_dropped",
        }
    }
}

/// Result of a [`ActorRuntimeHandle::terminate`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShutdownOutcome {
    /// The actor was not active or inactive (stopped, failed, not yet started, or stopping and
    /// the caller is its own message loop), so nothing ran.
    Skipped,
    /// The full teardown ran.
    Completed,
    /// Another stop was already tearing the actor down; this call waited for it to finish.
    Joined,
}

impl ActorInstance {
    /// Stops the actor: signals the message loop, flushes a durable mailbox, runs the
    /// termination hooks of facets and behavior, detaches the facets, and ends in `Terminated`.
    ///
    /// Stopping an actor that is not active, or already stopped, is a no-op, and a stop that
    /// arrives while another teardown is running waits for that one, so `terminate()` runs at
    /// most once. A stop that arrives while the actor is still starting returns at once.
    ///
    /// The teardown runs in its own task: dropping this future (a caller timeout) stops the
    /// wait, not the teardown.
    pub async fn stop(&mut self) -> Result<(), ActorError> {
        if self.runtime_handle().shutdown().await == ShutdownOutcome::Completed {
            self.loop_handle = None;
        }
        Ok(())
    }
}

impl ActorRuntimeHandle {
    /// Explicit stop; see [`ActorInstance::stop`].
    pub(super) async fn shutdown(&self) -> ShutdownOutcome {
        self.terminate(TerminateReason::Shutdown, &ExitReason::Shutdown)
            .await
    }

    /// Runs the teardown once for `cause`, with `exit_reason` as the reason the behavior and the
    /// facets are told, and waits for it.
    ///
    /// The sequence runs in a task of its own: the drain, grace and flush take up to
    /// [`MAX_GRACEFUL_STOP`], callers wrap the stop in shorter timeouts, and a sequence dropped
    /// halfway would skip the termination hooks and leave the actor `Stopping` for good. A
    /// caller that stops waiting only stops waiting. A second stop of an actor that is being
    /// torn down joins the running teardown instead of starting another.
    ///
    /// The caller is either outside the message loop (the handle then owns a [`LoopHandle`] it
    /// stops first) or the message loop itself (no loop handle: the loop is already on its way
    /// out and must not wait for a teardown that waits for the loop, so it never joins). Every
    /// hook failure is logged and counted but does not abort the sequence: a failing
    /// `terminate()` must not leave facets attached.
    ///
    /// [`LoopHandle`]: super::state::LoopHandle
    pub(super) async fn terminate(
        &self,
        cause: TerminateReason,
        exit_reason: &ExitReason,
    ) -> ShutdownOutcome {
        let labels = ActorLabels::new(&self.context);
        match begin_transition(
            &self.state,
            &labels,
            can_stop,
            ActorState::ActorStateStopping,
        )
        .await
        {
            Ok(()) => {}
            Err(ActorState::ActorStateStopping) if self.loop_handle.is_some() => {
                self.teardown.wait().await;
                return ShutdownOutcome::Joined;
            }
            Err(_) => return ShutdownOutcome::Skipped,
        }
        let completion = self.teardown.completion();
        let handle = self.clone();
        let exit_reason = exit_reason.clone();
        tokio::spawn(async move {
            let _completion = completion;
            handle.run_teardown(&labels, cause, &exit_reason).await;
        });
        self.teardown.wait().await;
        ShutdownOutcome::Completed
    }

    /// The teardown sequence; runs once, in the task [`terminate`](Self::terminate) spawns.
    async fn run_teardown(
        &self,
        labels: &ActorLabels,
        cause: TerminateReason,
        exit_reason: &ExitReason,
    ) {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %self.id, "Stopping actor");
        }

        self.stop_message_loop().await;
        self.flush_mailbox().await;
        self.notify_facets_terminate_start(labels, exit_reason)
            .await;
        self.notify_behavior_facets_detaching(labels, exit_reason)
            .await;
        self.terminate_behavior(labels, cause, exit_reason).await;
        self.detach_facets(labels).await;
        on_deactivate(&self.state, &self.id, labels).await;

        tracing::info!(
            actor_id = %self.id,
            tenant_id = %self.context.tenant_id,
            namespace = %self.context.namespace,
            reason = cause.label(),
            "Actor terminated"
        );
    }

    /// Closes the mailbox to new messages, signals the loop to drain what is queued within
    /// [`MESSAGE_DRAIN_TIMEOUT`], and gives it the grace period on top to finish the message it is
    /// handling at the deadline; a handler that outlives that is cancelled (the loop settles the
    /// message), and the task is aborted only if the loop does not react. A panicked loop needs
    /// no stopping but leaves the state `Active` until this teardown runs.
    async fn stop_message_loop(&self) {
        let Some(loop_handle) = &self.loop_handle else {
            return;
        };
        self.mailbox.close_intake();
        loop_handle.signal_shutdown(tokio::time::Instant::now() + MESSAGE_DRAIN_TIMEOUT);
        match loop_handle
            .stop(
                MESSAGE_DRAIN_TIMEOUT + HANDLER_SHUTDOWN_GRACE,
                HANDLER_SHUTDOWN_GRACE,
            )
            .await
        {
            LoopStop::Exited => {}
            LoopStop::Cancelled => tracing::warn!(
                actor_id = %self.id,
                tenant_id = %self.context.tenant_id,
                namespace = %self.context.namespace,
                "Handler outlived the shutdown grace period; cancelled and its message nacked"
            ),
            LoopStop::Aborted => tracing::warn!(
                actor_id = %self.id,
                tenant_id = %self.context.tenant_id,
                namespace = %self.context.namespace,
                "Message loop ignored cancellation after the shutdown grace period; aborted with its message unsettled"
            ),
        }
    }

    /// Stops a durable mailbox from accepting messages and waits until staged ones are persisted.
    /// An in-memory mailbox has nothing to flush.
    async fn flush_mailbox(&self) {
        if self.mailbox.is_in_memory() {
            return;
        }
        if let Err(error) = self
            .mailbox
            .graceful_shutdown(Some(MAILBOX_DRAIN_TIMEOUT))
            .await
        {
            tracing::warn!(
                actor_id = %self.id,
                tenant_id = %self.context.tenant_id,
                namespace = %self.context.namespace,
                error = %error,
                "Mailbox graceful shutdown had errors; continuing stop"
            );
        }
    }

    /// Lets facets clean up before the actor terminates (cancel timers, flush the journal).
    async fn notify_facets_terminate_start(&self, labels: &ActorLabels, exit_reason: &ExitReason) {
        let errors = self
            .facets
            .write()
            .await
            .call_on_terminate_start(&self.id, exit_reason)
            .await;
        report_facet_errors(labels, &self.id, "on_terminate_start", &errors);
    }

    /// Lets the behavior clean up while the facets are still attached.
    async fn notify_behavior_facets_detaching(
        &self,
        labels: &ActorLabels,
        exit_reason: &ExitReason,
    ) {
        let started = std::time::Instant::now();
        let result = self
            .behavior
            .write()
            .await
            .on_facets_detaching(&self.context, exit_reason)
            .await;
        let elapsed = started.elapsed();
        match result {
            Ok(()) => {}
            Err(error) => {
                labels
                    .counter_with(
                        "plexspaces_actor_facets_detaching_errors_total",
                        "reason",
                        error_kind(&error),
                    )
                    .increment(1);
                tracing::warn!(
                    actor_id = %self.id,
                    tenant_id = %self.context.tenant_id,
                    namespace = %self.context.namespace,
                    error = %error,
                    duration_ms = elapsed.as_millis(),
                    "Actor on_facets_detaching returned error (non-fatal)"
                );
            }
        }
    }

    /// Calls `Actor::terminate`; no message is delivered after it starts.
    async fn terminate_behavior(
        &self,
        labels: &ActorLabels,
        cause: TerminateReason,
        exit_reason: &ExitReason,
    ) {
        let started = std::time::Instant::now();
        let result = self
            .behavior
            .write()
            .await
            .terminate(&self.context, exit_reason)
            .await;
        let elapsed = started.elapsed();
        labels
            .counter_with("plexspaces_actor_terminate_total", "reason", cause.label())
            .increment(1);
        if let Err(error) = result {
            labels
                .counter_with(
                    "plexspaces_actor_terminate_errors_total",
                    "reason",
                    error_kind(&error),
                )
                .increment(1);
            tracing::warn!(
                actor_id = %self.id,
                tenant_id = %self.context.tenant_id,
                namespace = %self.context.namespace,
                error = %error,
                duration_ms = elapsed.as_millis(),
                "Actor terminate returned error; continuing shutdown"
            );
        }
    }

    /// Detaches every facet (reverse of attach order) and removes the durability recorder from
    /// the context.
    async fn detach_facets(&self, labels: &ActorLabels) {
        let started = std::time::Instant::now();
        let mut facets = self.facets.write().await;
        let detached = facets.get_facet_count();
        let errors = facets.detach_all(&self.id).await;
        drop(facets);
        self.context.clear_side_effect_recorder();

        report_facet_errors(labels, &self.id, "on_detach", &errors);
        let elapsed = started.elapsed();
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                actor_id = %self.id,
                detached_facet_count = detached,
                duration_ms = elapsed.as_millis(),
                "All facets detached"
            );
        }
    }
}
