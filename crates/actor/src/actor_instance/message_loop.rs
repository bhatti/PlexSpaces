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

//! The actor's message loop: the spawned task that dequeues, dispatches and settles messages.
//!
//! Per-message processing lives in `process_message`, link/exit-signal handling in
//! `exit_signal`; this module owns the loop itself, control messages (`__PING__`), settlement
//! with the mailbox, and the self-termination path of a poisoned instance.
//!
//! # Who writes the lifecycle state
//! The loop never writes the state. An explicit stop signals the loop and then runs the
//! teardown, which writes `Terminated` once all hooks returned. A loop that ends itself (EXIT
//! signal, failing `handle_exit`, poisoned instance) runs that same teardown before it returns.
//! A loop task that panics runs no teardown and leaves the state `Active` until `stop` is
//! called, which then tears the actor down as usual.
//!
//! # Locking
//! The loop is the only task that takes the behavior write lock on the message path, so the
//! lock is uncontended in steady state; it is held across `handle_message` (the handler needs
//! `&mut self`) and released before facets run their after-method hooks, because facets such as
//! durability call back into the behavior.

use std::sync::Arc;

use plexspaces_channel::mailbox::{is_expired, try_parse_exit, Mailbox, MailboxReceiver};
use plexspaces_facet::FacetContainer;
use plexspaces_proto::common::v1::Message;
use tokio::sync::{mpsc, oneshot, watch, Notify, RwLock};
use tracing::instrument::WithSubscriber;

use super::metrics::{ActorHotMetrics, ActorLabels};
use super::shutdown::TerminateReason;
use super::state::{ActorDiagnostics, ActorRuntimeHandle, ShutdownSignal, Teardown};
use super::ActorState;
use crate::pending_asks::PendingAsks;
use crate::virtual_actor_manager::AccessHandle;
use crate::{Actor as ActorTrait, ActorContext, ActorId, ExitReason};

/// Control message type a monitor sends to check liveness; answered by the loop, never by the
/// behavior.
const PING_MESSAGE_TYPE: &str = "__PING__";

/// Nack reason for the message whose handler was cancelled because the actor is stopping.
const CANCELLED_REASON: &str = "handler cancelled because the actor is stopping";

/// Consecutive messages after which the loop yields to the scheduler.
const YIELD_EVERY: u32 = 32;

/// The stopper's cancel signal, waited on by every handler run of the loop.
type Cancelled<'a, 'b> = std::pin::Pin<&'a mut tokio::sync::futures::Notified<'b>>;

/// What the loop does after handling one dequeued message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoopControl {
    /// Wait for the next message.
    Continue,
    /// Leave the loop and terminate the actor.
    Exit,
}

/// Cooperative yielding budget, mirroring Erlang's reduction counting: after
/// [`YIELD_EVERY`] consecutive messages the actor yields to Tokio so a message burst cannot
/// starve other tasks on the same worker thread.
#[derive(Debug, Default)]
pub(super) struct YieldBudget {
    handled: u32,
}

impl YieldBudget {
    /// Counts one handled message; `true` when the loop should yield now.
    pub(super) fn spend(&mut self) -> bool {
        self.handled += 1;
        if self.handled >= YIELD_EVERY {
            self.handled = 0;
            return true;
        }
        false
    }
}

/// Flips the loop's completion signal when dropped, i.e. when the task ends by return, panic or
/// abort, so waiters never depend on the task reaching a particular line.
pub(super) struct LoopExitGuard(watch::Sender<bool>);

impl LoopExitGuard {
    /// Guard that reports completion through `done`.
    pub(super) fn new(done: watch::Sender<bool>) -> Self {
        Self(done)
    }
}

impl Drop for LoopExitGuard {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// State owned by the message loop task.
pub(super) struct MessageLoop {
    pub(super) actor_id: Arc<ActorId>,
    pub(super) behavior: Arc<RwLock<Box<dyn ActorTrait>>>,
    pub(super) context: Arc<ActorContext>,
    pub(super) state: Arc<RwLock<ActorState>>,
    pub(super) diagnostics: Arc<ActorDiagnostics>,
    pub(super) facets: Arc<RwLock<FacetContainer>>,
    pub(super) exit_reason: Arc<RwLock<Option<ExitReason>>>,
    pub(super) mailbox: Arc<Mailbox>,
    pub(super) receiver: MailboxReceiver,
    pub(super) shutdown_rx: mpsc::Receiver<ShutdownSignal>,
    pub(super) metrics: ActorHotMetrics,
    /// Refreshes the access stamp of a virtual actor; `None` for every other actor.
    pub(super) access: Option<AccessHandle>,
    /// Completion of the actor's teardown, which the loop can start itself on an EXIT signal.
    pub(super) teardown: Arc<Teardown>,
    /// The node's table of in-flight asks (`None` without a registry), to fail the ask of a
    /// message this loop is stopped before it answers.
    pub(super) pending_asks: Option<Arc<PendingAsks>>,
}

impl MessageLoop {
    /// Runs the loop until shutdown, an unhandled exit signal, or a poisoned instance.
    ///
    /// Signals `active_tx` before the first dequeue. `cancel` is raised by the stopper when the
    /// in-flight handler outlives the shutdown grace period. `_exit` reports completion when the
    /// task ends.
    pub(super) async fn run(
        self,
        active_tx: oneshot::Sender<()>,
        _exit: LoopExitGuard,
        cancel: Arc<Notify>,
    ) {
        // The dispatcher is bound to the future, not installed as a thread-local guard: the
        // loop awaits constantly and may resume on another worker thread.
        let dispatch = self.tracing_dispatch().await;
        self.drive(active_tx, cancel)
            .with_subscriber(dispatch)
            .await;
    }

    /// The loop itself, see [`Self::run`].
    async fn drive(mut self, active_tx: oneshot::Sender<()>, cancel: Arc<Notify>) {
        // The receiver is gone only if `start` already gave up waiting.
        let _ = active_tx.send(());

        // One waiter for the loop's whole life: a `notified()` per message registers and
        // unregisters on the `Notify`'s lock for every message.
        let cancelled = cancel.notified();
        tokio::pin!(cancelled);
        let mut budget = YieldBudget::default();
        loop {
            // A backlog is taken without building the waiting futures; the order is the
            // select's in `wait_for_work`: a shutdown signal, then control, then data.
            let control = match self.shutdown_rx.try_recv() {
                Ok(signal) => self.drain(signal, &mut cancelled).await,
                Err(mpsc::error::TryRecvError::Empty) => match self.receiver.try_dequeue() {
                    Some(mut message) => self.handle_dequeued(&mut message, &mut cancelled).await,
                    None => self.wait_for_work(&mut cancelled).await,
                },
                // `wait_for_work` reports the dropped owner.
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.wait_for_work(&mut cancelled).await
                }
            };
            if control == LoopControl::Exit {
                // Counted here, while the receiver still holds the queue: dropping it discards
                // what is left. Covers every way a stop ends the loop (drain deadline, handler
                // cancelled after the grace period).
                if self.mailbox.is_intake_closed() {
                    self.drop_undelivered().await;
                }
                break;
            }
            if budget.spend() {
                tokio::task::yield_now().await;
            }
        }
    }

    /// Waits for a shutdown signal, a control message or a data message, in that priority, and
    /// handles it.
    async fn wait_for_work(&mut self, cancelled: &mut Cancelled<'_, '_>) -> LoopControl {
        tokio::select! {
            // A shutdown signal wins over queued messages, but not over their processing:
            // it starts the drain, which works the backlog off first.
            biased;
            signal = self.shutdown_rx.recv() => match signal {
                Some(signal) => self.drain(signal, cancelled).await,
                // Owner gone: run the stop teardown. Links hear `Error`, not a clean
                // shutdown, so a supervisor applies its restart rules.
                None => {
                    // Intake closes first, as in a stop: later sends are handed back and
                    // what is still queued is failed by `drop_undelivered`.
                    self.mailbox.close_intake();
                    let reason = ExitReason::Error("owner dropped".to_string());
                    self.terminate_self(TerminateReason::OwnerDropped, reason).await;
                    LoopControl::Exit
                }
            },
            Some(mut message) = self.receiver.dequeue() => {
                self.handle_dequeued(&mut message, cancelled).await
            }
        }
    }

    /// Works off the messages already queued, then leaves the loop.
    ///
    /// The stopper closed the mailbox to new data messages before signalling, so the backlog can
    /// only shrink and an empty mailbox is final. The drain ends at the empty mailbox, at the
    /// deadline (what is left is dropped, see [`Self::drop_undelivered`]), or when handling a message ends
    /// the actor (an EXIT signal or a poisoned instance). The deadline is checked before every
    /// dequeue, because a dequeue prefers a ready message over an elapsed timer.
    async fn drain(
        &mut self,
        signal: ShutdownSignal,
        cancelled: &mut Cancelled<'_, '_>,
    ) -> LoopControl {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id = %self.actor_id, queued = self.mailbox.size(), "Shutdown signal received; draining the mailbox");
        }
        let mut budget = YieldBudget::default();
        loop {
            if self.mailbox.size() == 0 && self.mailbox.ctrl_size() == 0 {
                return LoopControl::Exit;
            }
            if tokio::time::Instant::now() >= signal.drain_deadline {
                return LoopControl::Exit;
            }
            let next =
                tokio::time::timeout_at(signal.drain_deadline, self.receiver.dequeue()).await;
            let mut message = match next {
                Ok(Some(message)) => message,
                // The mailbox closed, or the deadline passed while it was empty.
                Ok(None) | Err(_) => return LoopControl::Exit,
            };
            if self.handle_dequeued(&mut message, cancelled).await == LoopControl::Exit {
                return LoopControl::Exit;
            }
            if budget.spend() {
                tokio::task::yield_now().await;
            }
        }
    }

    /// Fails the asks of, counts and logs the data messages the drain deadline cut off. A durable
    /// mailbox keeps them in its backend for the actor's next incarnation, so only an in-memory
    /// one loses any, and only those asks fail: the asker is told `ActorStopped` now instead of
    /// waiting out its own timeout for a reply that cannot come.
    async fn drop_undelivered(&mut self) {
        if !self.mailbox.is_in_memory() {
            return;
        }
        let dropped = self.mailbox.size();
        if dropped == 0 {
            return;
        }
        // A zero wait takes what is already queued; control messages go first and are dropped
        // with the loop anyway.
        while self.mailbox.size() > 0 {
            let Some(message) = self
                .receiver
                .dequeue_with_timeout(Some(std::time::Duration::ZERO))
                .await
            else {
                break;
            };
            if let Some(asks) = self
                .pending_asks
                .as_ref()
                .filter(|_| !message.correlation_id.is_empty())
            {
                asks.cancel_for_tenant(&message.correlation_id, &self.context.tenant_id);
            }
        }
        self.count_dropped(dropped);
        tracing::warn!(
            actor_id = %self.actor_id,
            tenant_id = %self.context.tenant_id,
            namespace = %self.context.namespace,
            dropped,
            "Drain deadline passed; dropping the messages still queued"
        );
    }

    /// Counts `dropped` data messages lost to a stop in `plexspaces_actor_drain_dropped_total`.
    fn count_dropped(&self, dropped: usize) {
        ActorLabels::new(&self.context)
            .counter("plexspaces_actor_drain_dropped_total")
            .increment(u64::try_from(dropped).unwrap_or(u64::MAX));
    }

    /// Detaches the task from the span of whoever spawned the actor.
    ///
    /// When spawned inside a gRPC handler the actor inherits the handler's span, which closes
    /// when the RPC returns while the actor lives on; logging from the task would then clone a
    /// closed span and panic. The `TracingGate` (if registered) picks the dispatcher:
    /// - disabled (default): `Dispatch::none()`, zero overhead and no closed-span panics;
    /// - enabled: the global subscriber with a clean root span context.
    ///
    /// The dispatcher is chosen once, at spawn; enabling tracing later affects only actors
    /// spawned afterwards.
    async fn tracing_dispatch(&self) -> tracing::dispatcher::Dispatch {
        let enabled = match self.context.service_locator.get_tracing_gate().await {
            Some(gate) => gate.is_enabled(self.actor_id.actor_type(), self.actor_id.as_str()),
            None => false,
        };
        if enabled {
            tracing::dispatcher::get_default(|d| d.clone())
        } else {
            tracing::dispatcher::Dispatch::none()
        }
    }

    /// Routes one dequeued message: exit signals and pings are control traffic; everything else
    /// is processed and settled.
    async fn handle_dequeued(
        &mut self,
        message: &mut Message,
        cancelled: &mut Cancelled<'_, '_>,
    ) -> LoopControl {
        // Touched before and after the handler: a handler that runs longer than the idle
        // timeout must not make the actor look idle once it returns.
        self.touch_access();
        let control = self.route_dequeued(message, cancelled).await;
        self.touch_access();
        control
    }

    /// Records activity for the idle check and LRU eviction of a virtual actor.
    fn touch_access(&self) {
        if let Some(access) = &self.access {
            access.touch();
        }
    }

    /// See [`Self::handle_dequeued`].
    async fn route_dequeued(
        &mut self,
        message: &mut Message,
        cancelled: &mut Cancelled<'_, '_>,
    ) -> LoopControl {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %self.actor_id, message_id = %message.id, message_type = %message.message_type, "Dequeued message");
        }
        // An exit signal that cannot be parsed falls through and is processed as a message.
        if let Some((from, reason)) = try_parse_exit(&message) {
            return self.handle_exit_signal(&from, &reason).await;
        }
        if message.message_type == PING_MESSAGE_TYPE {
            // Boxed like the other rare reply paths: inline it would size every idle actor's task.
            Box::pin(self.reply_to_ping(&message)).await;
            return LoopControl::Continue;
        }
        if is_expired(&message) {
            // A message that outlived its ttl (for example one stored for an unreachable node)
            // is acked without running the handler: its work is stale.
            ActorLabels::new(&self.context)
                .counter("plexspaces_actor_messages_expired_total")
                .increment(1);
            self.settle(&message, None).await;
            return LoopControl::Continue;
        }
        self.process_and_settle(message, cancelled).await
    }

    /// Answers a `__PING__` with `__PONG__` on the caller's correlation id; the behavior never
    /// sees it. A ping without a sender has nobody to answer.
    async fn reply_to_ping(&self, ping: &Message) {
        self.metrics.count_ping();
        if ping.sender_id.is_empty() {
            return;
        }
        let pong = crate::create_pong_message(ping);
        let sent = self
            .context
            .send_ctrl_reply(
                Some(&ping.correlation_id),
                &ping.sender_id,
                ActorId::clone(&self.actor_id),
                pong,
            )
            .await;
        match sent {
            Ok(()) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(actor_id = %self.actor_id, sender_id = %ping.sender_id, "Sent pong reply");
                }
            }
            Err(error) => tracing::warn!(
                actor_id = %self.actor_id,
                sender_id = %ping.sender_id,
                correlation_id = %ping.correlation_id,
                error = %error,
                "Failed to send pong reply"
            ),
        }
    }

    /// Processes a message, settles it with the mailbox, and ends the loop if the failure shows
    /// the instance can no longer run or the stopper cancelled the handler.
    async fn process_and_settle(
        &mut self,
        message: &mut Message,
        cancelled: &mut Cancelled<'_, '_>,
    ) -> LoopControl {
        let in_flight = InFlight::begin(
            &self.mailbox,
            self.pending_asks.as_ref(),
            &self.context,
            message,
        );
        let processed = tokio::select! {
            biased;
            _ = &mut *cancelled => None,
            result = self.process_message(message) => Some(result),
        };
        let Some(result) = processed else {
            self.settle_cancelled(message).await;
            // The handler never answered: its asker is told now instead of at its timeout.
            drop(in_flight);
            return LoopControl::Exit;
        };
        let Err(failure) = result else {
            self.settle(message, None).await;
            in_flight.end();
            return LoopControl::Continue;
        };

        // Formatted once: the text feeds the nack reason and the exit reason.
        let text = safe_error_text(&failure.error);
        self.settle(message, Some(&text)).await;
        in_flight.end();
        if failure.poisons_instance {
            tracing::error!(
                actor_id = %self.actor_id,
                tenant_id = %self.context.tenant_id,
                namespace = %self.context.namespace,
                "Runtime instance poisoned; terminating actor for restart"
            );
            self.terminate_self(TerminateReason::PoisonedInstance, ExitReason::Error(text))
                .await;
            return LoopControl::Exit;
        }
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %self.actor_id, "Message failed; supervision decides the follow-up");
        }
        LoopControl::Continue
    }

    /// The stopper cancelled the handler: count the message as failed and hand it back through
    /// a nack, so a durable mailbox redelivers it and no message stays in flight. An in-memory
    /// mailbox cannot redeliver, so the cancelled message is lost like the backlog behind it
    /// and is counted as dropped.
    async fn settle_cancelled(&mut self, message: &Message) {
        let slot = self.metrics.slot(&message.message_type);
        self.metrics.record_err(slot);
        if self.mailbox.is_in_memory() {
            self.count_dropped(1);
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id = %self.actor_id, message_id = %message.id, "Handler cancelled; nacking its message");
        }
        self.settle(message, Some(CANCELLED_REASON)).await;
    }

    /// Settles the message with the mailbox: a durable mailbox deletes it on ack and returns it
    /// to its channel on nack (requeue or dead-letter per retry policy). An unacknowledged
    /// message is redelivered after a crash. Settling failures are logged only: the channel
    /// redelivers after its visibility timeout.
    async fn settle(&self, message: &Message, failure: Option<&str>) {
        let settled = match failure {
            None => self.mailbox.ack_message(message).await,
            Some(reason) => self.mailbox.nack_message(message, Some(reason)).await,
        };
        if let Err(error) = settled {
            tracing::warn!(
                actor_id = %self.actor_id,
                message_id = %message.id,
                processing_succeeded = failure.is_none(),
                error = %error,
                "Failed to settle message with the mailbox"
            );
        }
    }

    /// Ends the actor from inside its own loop, for the exit paths that have no stopper outside:
    /// records `reason` for the node to propagate to the actor's links, then runs the shared
    /// teardown. An explicit stop that is already tearing the actor down wins; the loop then just
    /// returns.
    pub(super) async fn terminate_self(&self, cause: TerminateReason, reason: ExitReason) {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id = %self.actor_id, stored_reason = ?reason, "Storing exit reason before terminating");
        }
        *self.exit_reason.write().await = Some(reason.clone());
        self.runtime_handle().terminate(cause, &reason).await;
    }

    /// The parts of the actor the teardown needs, without a loop handle: this task is the loop.
    fn runtime_handle(&self) -> ActorRuntimeHandle {
        ActorRuntimeHandle {
            id: Arc::clone(&self.actor_id),
            state: Arc::clone(&self.state),
            behavior: Arc::clone(&self.behavior),
            mailbox: Arc::clone(&self.mailbox),
            context: Arc::clone(&self.context),
            loop_handle: None,
            facets: Arc::clone(&self.facets),
            teardown: Arc::clone(&self.teardown),
        }
    }
}

/// A message the loop is processing, counted in the mailbox until it ends.
///
/// The count must end on every path out of the processing: a loop task aborted by the stop
/// backstop drops this guard, so the mailbox flush that follows is not left waiting out its whole
/// drain timeout for a message that will never finish. Dropping the guard without [`Self::end`]
/// also fails the ask waiting on the message (its reply will never come), so the asker gets
/// [`crate::ActorRegistryError::ActorStopped`] at once instead of at its own timeout. `end` is for
/// the paths that answered, or that go on to tear the actor down, which waits for the count to
/// reach zero.
pub(super) struct InFlight {
    mailbox: Option<Arc<Mailbox>>,
    ask: Option<(Arc<PendingAsks>, String, Arc<ActorContext>)>,
}

impl InFlight {
    pub(super) fn begin(
        mailbox: &Arc<Mailbox>,
        pending_asks: Option<&Arc<PendingAsks>>,
        context: &Arc<ActorContext>,
        message: &Message,
    ) -> Self {
        mailbox.begin_processing();
        let ask = pending_asks
            .filter(|_| !message.correlation_id.is_empty())
            .map(|asks| {
                (
                    Arc::clone(asks),
                    message.correlation_id.clone(),
                    Arc::clone(context),
                )
            });
        Self {
            mailbox: Some(Arc::clone(mailbox)),
            ask,
        }
    }

    /// The message was processed to the end: its count ends, its ask is the reply's to resolve.
    pub(super) fn end(mut self) {
        self.ask = None;
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some((asks, correlation_id, context)) = self.ask.take() {
            asks.cancel_for_tenant(&correlation_id, &context.tenant_id);
        }
        if let Some(mailbox) = self.mailbox.take() {
            mailbox.end_processing();
        }
    }
}

/// Text of a processing error, safe to extract inside a possibly closed tracing span.
///
/// Formatting an error while a tracing span is being torn down can itself panic with "tried to
/// clone a span that already closed". The panic is caught and replaced by a fixed text; a
/// formatted text that carries that panic message is replaced too, so it cannot trigger a
/// recursive panic when logged.
pub(super) fn safe_error_text(error: &impl std::fmt::Display) -> String {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| error.to_string())) {
        Ok(text) if text.contains("tried to clone a span") => {
            "WASM actor error (span cloning issue prevented detailed error extraction)".to_string()
        }
        Ok(text) => text,
        Err(_) => "WASM actor error (panic during error formatting - likely span cloning issue)"
            .to_string(),
    }
}
