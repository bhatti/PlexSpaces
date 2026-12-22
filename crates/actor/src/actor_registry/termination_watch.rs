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

//! The per-actor watcher: the one teardown path of an actor whose task has ended.
//!
//! Every spawn path (factory, builder, supervisor) arms one watcher per started actor. When the
//! actor task ends, whatever the cause (explicit stop, EXIT signal, panic, abort, the actor
//! ending its own loop), the watcher runs the single teardown: unregister the instance it
//! watched, unregister it from the object registry, deliver DOWN to monitors, propagate EXIT to
//! links and publish the terminal lifecycle event. An explicit stop only supplies the exit
//! reason ([`ActorRegistry::request_stop`]) and waits for the watcher to finish
//! ([`ActorRegistry::complete_stop`]); it never repeats the cleanup, so monitors are notified
//! exactly once on every path.
//!
//! The watcher hands the exit to the supervisor that owns the actor (if any) through a oneshot
//! channel, after the teardown: the supervisor can restart the child under the same id without
//! the old watcher touching the replacement.
//!
//! The registry owns the watcher table, so the table is bounded by the number of live actors:
//! an entry is removed when the teardown ends.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use plexspaces_proto::actor_lifecycle_event::EventType;
use plexspaces_proto::v1::actor::{ActorFailed, ActorTerminated};
use plexspaces_proto::ActorLifecycleEvent;
use tokio::sync::{oneshot, watch, RwLock};
use tokio::task::{JoinError, JoinHandle};
use tracing::Instrument;

use super::lifecycle_event;
use super::registry::ScopedActorKey;
use super::ActorRegistry;
use crate::actor_instance::MAX_GRACEFUL_STOP;
use crate::{exit_reason_to_string, ActorId, ExitReason, RequestContext, RequestContextExt};

/// The armed watchers, by actor.
pub(super) type WatcherTable = Mutex<HashMap<ScopedActorKey, Arc<WatchSlot>>>;

/// State shared between a watcher and the code that stops its actor.
pub(super) struct WatchSlot {
    /// Reason of an explicit stop; the first request wins.
    stop_reason: OnceLock<ExitReason>,
    /// Becomes `true` when the teardown has finished and the entry is removed.
    finished: watch::Sender<bool>,
}

impl WatchSlot {
    fn new() -> Self {
        Self {
            stop_reason: OnceLock::new(),
            finished: watch::channel(false).0,
        }
    }
}

/// Proof that a stop was announced to an armed watcher; awaiting it waits for the teardown.
pub(crate) struct StopTicket(Arc<WatchSlot>);

impl StopTicket {
    /// Resolves when the watcher has finished the teardown of the actor.
    async fn teardown_finished(self) {
        let mut finished = self.0.finished.subscribe();
        // The sender lives in the slot this ticket holds, so the channel cannot close first.
        let _ = finished.wait_for(|done| *done).await;
    }
}

/// How a watched actor ended, as handed to its supervisor.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ActorExit {
    /// Reason handed to monitors and links.
    pub(crate) reason: ExitReason,
    /// Whether the end was requested by a stop (supervisor, factory) rather than a crash or
    /// the actor ending itself. A requested exit is not a failure.
    pub(crate) requested: bool,
}

/// A started actor to watch.
pub(crate) struct WatchedActor {
    /// Tenant scope the actor is registered under.
    pub(crate) scope: RequestContext,
    /// The actor.
    pub(crate) actor_id: ActorId,
    /// The actor's loop task; the watcher owns it from here on.
    pub(crate) join_handle: JoinHandle<()>,
    /// Exit reason the actor records itself (an EXIT from a linked actor).
    pub(crate) exit_reason: Arc<RwLock<Option<ExitReason>>>,
}

/// What the watcher derived from the end of an actor task.
pub(super) struct TerminationOutcome {
    /// Event published to lifecycle subscribers.
    pub(super) event: ActorLifecycleEvent,
    /// Reason handed to monitors and links.
    pub(super) exit_reason: ExitReason,
}

/// Classifies how an actor task ended.
///
/// `stored` is the exit reason the actor recorded itself (an EXIT from a linked actor); when
/// present it is what monitors and links receive, whatever the task result was.
pub(super) fn classify_termination(
    tenant_id: &str,
    actor_id: &ActorId,
    result: Result<(), JoinError>,
    stored: Option<ExitReason>,
) -> TerminationOutcome {
    let (derived, event_type) = match result {
        Ok(()) => (
            ExitReason::Normal,
            EventType::Terminated(ActorTerminated {
                reason: "normal".to_string(),
            }),
        ),
        Err(e) if e.is_panic() => {
            let panic_msg = panic_message(e);
            (
                ExitReason::Error(panic_msg.clone()),
                EventType::Failed(ActorFailed {
                    stack_trace: format!("Error: {}", panic_msg),
                    error: panic_msg,
                }),
            )
        }
        Err(e) if e.is_cancelled() => (
            ExitReason::Killed,
            EventType::Terminated(ActorTerminated {
                reason: "killed".to_string(),
            }),
        ),
        Err(_) => (
            ExitReason::Error("unknown error".to_string()),
            EventType::Failed(ActorFailed {
                error: "unknown error".to_string(),
                stack_trace: String::new(),
            }),
        ),
    };
    let event_type = match (&stored, event_type) {
        (Some(stored), EventType::Terminated(_)) => EventType::Terminated(ActorTerminated {
            reason: exit_reason_to_string(stored),
        }),
        (_, event_type) => event_type,
    };
    TerminationOutcome {
        event: lifecycle_event(tenant_id, actor_id, event_type),
        exit_reason: stored.unwrap_or(derived),
    }
}

/// The message of a panicking actor task.
fn panic_message(error: JoinError) -> String {
    match error.try_into_panic() {
        Ok(payload) => {
            if let Some(s) = payload.downcast_ref::<&str>() {
                format!("panic: {}", s)
            } else if let Some(s) = payload.downcast_ref::<String>() {
                format!("panic: {}", s)
            } else {
                "panic: unknown".to_string()
            }
        }
        Err(_) => "panic: could not extract message".to_string(),
    }
}

impl ActorRegistry {
    /// Arms the watcher of a started actor whose loop runs as `watched.join_handle`.
    ///
    /// The actor must already be registered: the watcher remembers the registered sender and
    /// only ever removes that very instance. An actor replaced under the same id in the
    /// meantime (a supervisor restart that registered its replacement) is left alone.
    ///
    /// The returned receiver resolves with the exit once the teardown is done, and is dropped
    /// unanswered only if the runtime shuts down first. Callers that do not supervise the
    /// actor ignore it.
    pub(crate) async fn watch_actor_termination(
        self: &Arc<Self>,
        watched: WatchedActor,
    ) -> oneshot::Receiver<ActorExit> {
        let WatchedActor {
            scope,
            actor_id,
            join_handle,
            exit_reason,
        } = watched;
        let key = ScopedActorKey::new(&scope, &actor_id);
        let slot = Arc::new(WatchSlot::new());
        self.watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key.clone(), Arc::clone(&slot));
        let instance = self.registered_sender(&key).await;

        let registry = Arc::clone(self);
        let (exit_tx, exit_rx) = oneshot::channel();
        let watcher = async move {
            let result = join_handle.await;
            let requested = slot.stop_reason.get().cloned();
            let stored = exit_reason.read().await.clone();
            let outcome = classify_termination(scope.tenant_id(), &actor_id, result, stored);
            let reason = requested.clone().unwrap_or(outcome.exit_reason);

            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    actor_id = %actor_id,
                    exit_reason = ?reason,
                    requested = requested.is_some(),
                    "Actor task ended; tearing down"
                );
            }
            // Boxed: teardown runs once, but inline it would size the watcher future that every
            // live actor holds until it dies.
            Box::pin(registry.teardown_actor(&scope, &actor_id, instance.as_ref(), reason.clone()))
                .await;
            registry.disarm_watcher(&key, &slot);
            // The requester of a stop announces its own lifecycle events.
            if requested.is_none() {
                registry.publish_lifecycle_event(outcome.event);
            }
            let _ = exit_tx.send(ActorExit {
                reason,
                requested: requested.is_some(),
            });
        };
        // Spawned from request handlers whose spans close while the watcher lives on: it runs
        // under its own root span, owned by the future, so its events (including the warnings
        // of a failed cleanup) are never parented to a span that has closed.
        tokio::spawn(watcher.instrument(tracing::debug_span!(parent: None, "actor_teardown")));
        exit_rx
    }

    /// Announces that the caller is stopping `actor_id` (in the tenant of `scope`) for `reason`.
    ///
    /// The armed watcher uses `reason` for the DOWN and EXIT notifications and does not publish
    /// a terminal lifecycle event (the caller announces its own). Returns a ticket to wait on
    /// ([`Self::complete_stop`]), or `None` when no watcher is armed.
    pub(crate) fn request_stop(
        &self,
        scope: &RequestContext,
        actor_id: &ActorId,
        reason: ExitReason,
    ) -> Option<StopTicket> {
        let key = ScopedActorKey::new(scope, actor_id);
        let slot = self
            .watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned()?;
        // The first request wins: a later one cannot change what monitors were told.
        let _ = slot.stop_reason.set(reason);
        Some(StopTicket(slot))
    }

    /// Completes a stop once the actor's task has been stopped or aborted: waits for the
    /// watcher's teardown, or performs the teardown itself when no watcher is armed (or it does
    /// not finish within the longest graceful stop).
    pub(crate) async fn complete_stop(
        &self,
        scope: &RequestContext,
        actor_id: &ActorId,
        ticket: Option<StopTicket>,
        reason: ExitReason,
    ) {
        if let Some(ticket) = ticket {
            if tokio::time::timeout(MAX_GRACEFUL_STOP, ticket.teardown_finished())
                .await
                .is_ok()
            {
                return;
            }
            tracing::warn!(
                actor_id = %actor_id,
                "Actor task did not end after the stop; tearing down without its watcher"
            );
        }
        self.teardown_actor(scope, actor_id, None, reason).await;
    }

    /// Waits until the teardown of `actor_id` (in the tenant of `scope`) has finished, i.e. the
    /// actor is unregistered; returns at once when no watcher is armed. Bounded by the longest
    /// graceful stop, so a stuck teardown cannot hold a sender forever.
    pub(crate) async fn await_teardown(&self, scope: &RequestContext, actor_id: &ActorId) {
        let key = ScopedActorKey::new(scope, actor_id);
        let slot = self
            .watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned();
        if let Some(slot) = slot {
            let _ =
                tokio::time::timeout(MAX_GRACEFUL_STOP, StopTicket(slot).teardown_finished()).await;
        }
    }

    /// The sender currently registered under `key`.
    async fn registered_sender(
        &self,
        key: &ScopedActorKey,
    ) -> Option<Arc<dyn crate::MessageSender>> {
        self.actors.read().await.get(key).cloned()
    }

    /// Removes the watcher entry of `key` if it is still the one that owns `slot`, and wakes
    /// whoever waits for the teardown.
    fn disarm_watcher(&self, key: &ScopedActorKey, slot: &Arc<WatchSlot>) {
        let mut watchers = self
            .watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if watchers
            .get(key)
            .is_some_and(|armed| Arc::ptr_eq(armed, slot))
        {
            watchers.remove(key);
        }
        drop(watchers);
        slot.finished.send_replace(true);
    }

    /// Number of armed watchers (live actors the registry watches).
    #[cfg(test)]
    pub(crate) fn armed_watchers(&self) -> usize {
        self.watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}
