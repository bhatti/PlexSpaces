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

//! Shared runtime state of an actor: lifecycle-state predicates, diagnostics, the handle to the
//! running message loop, and the handle the registry keeps to stop an actor.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use plexspaces_channel::mailbox::Mailbox;
use plexspaces_facet::FacetContainer;
use tokio::sync::{mpsc, watch, Notify, RwLock};
use tokio::task::AbortHandle;

use super::metrics::ActorLabels;
use super::{ActorInstance, ActorState};
use crate::resource::ResourceUsage;
use crate::{Actor as ActorTrait, ActorContext, ActorId};

/// Whether an actor in `state` may be started: only a freshly created actor still owns the
/// mailbox receiver the message loop consumes.
pub(super) fn can_start(state: &ActorState) -> bool {
    *state == ActorState::ActorStateCreating
}

/// Whether an actor in `state` may be stopped. Stopping, terminated and failed actors are
/// already past the point where `terminate()` may run, and an actor that never became active has
/// nothing to stop.
pub(super) fn can_stop(state: &ActorState) -> bool {
    matches!(
        state,
        ActorState::ActorStateActive | ActorState::ActorStateInactive
    )
}

/// Closed set of state names for the `from` and `to` labels of the transition metric.
pub(super) fn state_label(state: &ActorState) -> &'static str {
    match state {
        ActorState::ActorStateUnspecified => "Unspecified",
        ActorState::ActorStateCreating => "Creating",
        ActorState::ActorStateActivating => "Activating",
        ActorState::ActorStateActive => "Active",
        ActorState::ActorStateInactive => "Inactive",
        ActorState::ActorStateStopping => "Stopping",
        ActorState::ActorStateDeactivating => "Deactivating",
        ActorState::ActorStateMigrating => "Migrating",
        ActorState::ActorStateFailed => "Failed",
        ActorState::ActorStateTerminated => "Terminated",
    }
}

/// Moves the actor to `to` and counts the transition under its real previous state, so the
/// metric can never name a state the actor was not in.
pub(super) async fn transition(state: &RwLock<ActorState>, labels: &ActorLabels, to: ActorState) {
    let to_label = state_label(&to);
    let from = std::mem::replace(&mut *state.write().await, to);
    labels.record_transition(state_label(&from), to_label);
}

/// Moves the actor to `to` only if `allowed` accepts its current state, deciding and writing in
/// one critical section so two callers cannot both pass the check. On refusal returns the state
/// that blocked the transition.
pub(super) async fn begin_transition(
    state: &RwLock<ActorState>,
    labels: &ActorLabels,
    allowed: fn(&ActorState) -> bool,
    to: ActorState,
) -> Result<(), ActorState> {
    let to_label = state_label(&to);
    let mut guard = state.write().await;
    if !allowed(&guard) {
        return Err(guard.clone());
    }
    let from = std::mem::replace(&mut *guard, to);
    drop(guard);
    labels.record_transition(state_label(&from), to_label);
    Ok(())
}

/// Diagnostics written on failure or on resource sampling, behind the lock of
/// [`ActorDiagnostics`].
///
/// Health-check and metrics-scrape readers vastly outnumber writers, which makes an `RwLock` the
/// right choice. `exit_reason` is not here: `actor_factory_impl::watch_actor_termination` holds a
/// direct `Arc<RwLock<Option<ExitReason>>>` and reads it after the actor task joins.
pub(super) struct ActorMutableState {
    pub(super) resource_usage: ResourceUsage,
    pub(super) error_message: String,
}

impl Default for ActorMutableState {
    fn default() -> Self {
        Self {
            resource_usage: ResourceUsage::default(),
            error_message: String::new(),
        }
    }
}

/// Per-actor diagnostics behind one allocation.
///
/// The last-message timestamp is written once per message by the message loop, so it is an
/// atomic offset from `epoch` instead of a field of the locked state: the hot path takes no lock
/// and never contends with health checks. The `_at` variants take the current time so tests
/// control it.
pub(super) struct ActorDiagnostics {
    epoch: Instant,
    last_message_offset_ms: AtomicU64,
    pub(super) locked: RwLock<ActorMutableState>,
}

impl ActorDiagnostics {
    /// Diagnostics for an actor created now (the creation counts as its first activity).
    pub(super) fn new() -> Self {
        Self::new_at(Instant::now())
    }

    /// Diagnostics for an actor created at `epoch`.
    pub(super) fn new_at(epoch: Instant) -> Self {
        Self {
            epoch,
            last_message_offset_ms: AtomicU64::new(0),
            locked: RwLock::new(ActorMutableState::default()),
        }
    }

    /// The creation time every offset is measured from.
    #[cfg(test)]
    pub(super) fn epoch(&self) -> Instant {
        self.epoch
    }

    /// Records that a message is being processed now.
    pub(super) fn touch(&self) {
        self.touch_at(Instant::now());
    }

    /// Records that a message is being processed at `now`.
    pub(super) fn touch_at(&self, now: Instant) {
        let offset = u64::try_from(now.saturating_duration_since(self.epoch).as_millis())
            .unwrap_or(u64::MAX);
        self.last_message_offset_ms.store(offset, Ordering::Relaxed);
    }

    /// Time between the last message (or creation, if none arrived yet) and `now`, never
    /// negative.
    pub(super) fn since_last_message_at(&self, now: Instant) -> Duration {
        let last = Duration::from_millis(self.last_message_offset_ms.load(Ordering::Relaxed));
        now.saturating_duration_since(self.epoch)
            .saturating_sub(last)
    }
}

/// How [`LoopHandle::stop`] ended the loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoopStop {
    /// The loop finished its current message and left on the shutdown signal.
    Exited,
    /// The in-flight handler outlived the grace period; the loop cancelled it, settled the
    /// message with the mailbox and left.
    Cancelled,
    /// The loop ignored the cancellation too (for example it was blocked in synchronous code);
    /// its task was aborted and the in-flight message was not settled.
    Aborted,
}

/// Request to leave the message loop gracefully.
#[derive(Clone, Copy, Debug)]
pub(super) struct ShutdownSignal {
    /// Until when the loop keeps processing what is already queued before it leaves. A deadline
    /// instead of a duration so the stopper and the loop count from the same instant, on the
    /// Tokio clock (paused in tests).
    pub(super) drain_deadline: tokio::time::Instant,
}

/// Control surface of a running message loop.
///
/// Cloned into the registry handle at registration time, so it holds only cheap handles.
#[derive(Clone)]
pub(super) struct LoopHandle {
    abort: AbortHandle,
    shutdown_tx: mpsc::Sender<ShutdownSignal>,
    cancel: Arc<Notify>,
    done: watch::Receiver<bool>,
}

impl LoopHandle {
    /// Handle for the loop task `abort`, signalled through `shutdown_tx`, cancelled through
    /// `cancel` and observed through `done` (flipped to `true` when the task ends for any
    /// reason).
    pub(super) fn new(
        abort: AbortHandle,
        shutdown_tx: mpsc::Sender<ShutdownSignal>,
        cancel: Arc<Notify>,
        done: watch::Receiver<bool>,
    ) -> Self {
        Self {
            abort,
            shutdown_tx,
            cancel,
            done,
        }
    }

    /// Asks the loop to process what is queued until `drain_deadline`, then exit.
    ///
    /// The channel holds one signal; a full channel means a shutdown is already pending, so a
    /// failed send needs no handling and the caller never blocks behind a stuck handler.
    pub(super) fn signal_shutdown(&self, drain_deadline: tokio::time::Instant) {
        let _ = self.shutdown_tx.try_send(ShutdownSignal { drain_deadline });
    }

    /// Waits up to `exit_wait` for the loop to exit on its own; if it does not, cancels the
    /// in-flight handler so the loop can settle the message, waits up to `settle_wait` and only
    /// then aborts the task. A dropped sender means the task is gone, which counts as exited.
    pub(super) async fn stop(&self, exit_wait: Duration, settle_wait: Duration) -> LoopStop {
        if self.wait_for_exit(exit_wait).await {
            return LoopStop::Exited;
        }
        self.cancel.notify_one();
        if self.wait_for_exit(settle_wait).await {
            return LoopStop::Cancelled;
        }
        self.abort.abort();
        LoopStop::Aborted
    }

    async fn wait_for_exit(&self, grace: Duration) -> bool {
        let mut done = self.done.clone();
        let exited = tokio::time::timeout(grace, done.wait_for(|finished| *finished))
            .await
            .is_ok();
        exited
    }
}

/// Completion signal of the actor's one teardown, shared by the instance, its message loop and
/// every registry handle.
///
/// The teardown runs in a task of its own (see `ActorRuntimeHandle::terminate`) so a stopper
/// that gives up waiting cannot cut the sequence short. This is what stoppers, and later
/// stoppers that find the teardown already running, wait on.
pub(super) struct Teardown {
    done: watch::Sender<bool>,
}

impl Teardown {
    /// Signal for an actor whose teardown has not run.
    pub(super) fn new() -> Self {
        Self {
            done: watch::channel(false).0,
        }
    }

    /// Waits until the teardown has finished. Cancel-safe: dropping the wait changes nothing.
    pub(super) async fn wait(&self) {
        let mut done = self.done.subscribe();
        // The sender lives in `self`, so the channel cannot close while we wait.
        let _ = done.wait_for(|finished| *finished).await;
    }

    /// Guard that reports the teardown finished when dropped, whether the task returned or
    /// panicked, so no waiter depends on the task reaching a particular line.
    pub(super) fn completion(self: &Arc<Self>) -> TeardownCompletion {
        TeardownCompletion(Arc::clone(self))
    }
}

/// Reports the teardown finished when dropped; see [`Teardown::completion`].
pub(super) struct TeardownCompletion(Arc<Teardown>);

impl Drop for TeardownCompletion {
    fn drop(&mut self) {
        self.0.done.send_replace(true);
    }
}

/// What the registry (and the instance itself) needs to observe and stop a running actor.
///
/// Holds shared references only, so it can outlive the `ActorInstance` it was taken from.
#[derive(Clone)]
pub(super) struct ActorRuntimeHandle {
    pub(super) teardown: Arc<Teardown>,
    pub(super) id: Arc<ActorId>,
    pub(super) state: Arc<RwLock<ActorState>>,
    pub(super) behavior: Arc<RwLock<Box<dyn ActorTrait>>>,
    pub(super) mailbox: Arc<Mailbox>,
    pub(super) context: Arc<ActorContext>,
    pub(super) loop_handle: Option<LoopHandle>,
    pub(super) facets: Arc<RwLock<FacetContainer>>,
}

#[async_trait]
impl crate::ActorStateHandle for ActorRuntimeHandle {
    async fn actor_state(&self) -> ActorState {
        self.state.read().await.clone()
    }

    async fn stop_actor(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.shutdown().await;
        Ok(())
    }
}

#[async_trait]
impl crate::ActorStateHandle for ActorInstance {
    async fn actor_state(&self) -> ActorState {
        self.state().await
    }

    async fn stop_actor(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.runtime_handle().shutdown().await;
        Ok(())
    }
}
