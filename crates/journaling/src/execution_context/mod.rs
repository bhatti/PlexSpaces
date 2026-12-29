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

//! Journal writer and side-effect recorder for one durable actor.
//!
//! Why: a handler's external calls must not run twice when the actor restarts. This type owns
//! the actor's journal sequence and writes entries, and it implements
//! [`SideEffectRecorder`] so `ctx.run(name, ..)` journals each step as it completes and serves
//! the journaled result back when the message is replayed.
//!
//! ## Step identity
//! A message's steps are identified by their position: the first `run` is step 0, the next is
//! step 1. Journal order carries the position (a message's `SideEffectExecuted` entries follow
//! its `MessageReceived` entry), so names may repeat without colliding. The facet loads only the
//! steps of the message being replayed and drops them when that message ends, so memory is
//! bounded by one message's steps rather than the journal.
//!
//! ## Delivery semantics
//! A step that completed before a crash is never run again (effectively-once). A step that was
//! in flight at the crash may run again (at-least-once), because the process can die between
//! running the effect and journaling its outcome.

use crate::{
    Entry, JournalEntry, JournalError, JournalResult, JournalStorage, MessageProcessed,
    MessageReceived, SideEffectExecuted,
};
use async_trait::async_trait;
use metrics::Counter;
use plexspaces_common::RequestContext;
use plexspaces_proto::prost_types;
use plexspaces_proto::v1::journaling::SideEffectType;
use plexspaces_service_traits::{
    SideEffectClaim, SideEffectError, SideEffectRecorder, SideEffectStep,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

#[cfg(all(test, feature = "sqlite-backend"))]
mod tests;

/// A step journaled by an earlier run of the message being replayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplayedStep {
    /// Name the handler gave the step.
    pub name: String,
    /// The journaled result, or the journaled failure message.
    pub outcome: Result<Vec<u8>, String>,
}

/// Steps of the message currently being processed.
struct MessageSteps {
    /// Journal sequence of the message's `MessageReceived` entry.
    sequence: u64,
    /// Position of the next step.
    next_step: u32,
    /// Journaled steps not yet consumed (empty for a live message).
    replayed: VecDeque<ReplayedStep>,
    /// True when the message is being replayed from the journal.
    replaying: bool,
    /// True when the original run never finished the message, so steps past the journaled
    /// ones run for the first time instead of being a replay divergence.
    unfinished: bool,
    /// Live steps claimed and not yet recorded, oldest first: a record must name the oldest.
    open: VecDeque<(u32, String)>,
    /// `MessageReceived` entry held back until the message proves worth journaling (see
    /// [`ExecutionContextImpl::begin_deferred_message`]); `None` once written or never held.
    pending: Option<MessageReceived>,
    /// True once the handler called `mark_changed`.
    changed: bool,
}

/// Mutable state, guarded by a short synchronous lock that is never held across an `.await`.
struct State {
    actor_id: Arc<str>,
    /// Tenant and namespace the actor's entries are journaled under.
    request_ctx: Option<Arc<RequestContext>>,
    entries_appended: Option<Counter>,
    message: Option<MessageSteps>,
}

/// Journal writer, sequence allocator and [`SideEffectRecorder`] of one durable actor.
pub(crate) struct ExecutionContextImpl {
    storage: Arc<dyn JournalStorage>,
    /// When false, effects run every time and are not journaled.
    cache_side_effects: bool,
    /// Highest journal sequence allocated so far.
    sequence: AtomicU64,
    state: Mutex<State>,
    /// Serializes the write of a held-back `MessageReceived` entry (see `flush_pending`).
    flushing: tokio::sync::Mutex<()>,
}

impl ExecutionContextImpl {
    /// Creates a context that journals to `storage`.
    pub(crate) fn new(storage: Arc<dyn JournalStorage>, cache_side_effects: bool) -> Self {
        Self {
            storage,
            cache_side_effects,
            sequence: AtomicU64::new(0),
            flushing: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                actor_id: Arc::from(""),
                request_ctx: None,
                entries_appended: None,
                message: None,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Binds the context to the actor it journals for.
    pub(crate) fn bind(&self, ctx: RequestContext, actor_id: &str, entries_appended: Counter) {
        let mut state = self.state();
        state.actor_id = Arc::from(actor_id);
        state.request_ctx = Some(Arc::new(ctx));
        state.entries_appended = Some(entries_appended);
        state.message = None;
    }

    /// Releases the actor binding and any in-flight message.
    pub(crate) fn unbind(&self) {
        let mut state = self.state();
        state.actor_id = Arc::from("");
        state.request_ctx = None;
        state.entries_appended = None;
        state.message = None;
    }

    /// Highest journal sequence allocated so far.
    pub(crate) fn current_sequence(&self) -> u64 {
        self.sequence.load(Ordering::SeqCst)
    }

    /// Makes `sequence` the highest allocated sequence so new entries never reuse a number.
    pub(crate) fn restore_sequence(&self, sequence: u64) {
        self.sequence.store(sequence, Ordering::SeqCst);
    }

    /// Allocates a sequence and appends `entry` for the bound actor, returning the sequence.
    pub(crate) async fn append(&self, entry: Entry) -> JournalResult<u64> {
        let (ctx, actor_id, counter) = {
            let state = self.state();
            let ctx = state.request_ctx.clone().ok_or(JournalError::NotAttached)?;
            (
                ctx,
                Arc::clone(&state.actor_id),
                state.entries_appended.clone(),
            )
        };
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let journal_entry = JournalEntry {
            id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            sequence,
            timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
            correlation_id: String::new(),
            entry: Some(entry),
        };
        self.storage.append_entry(&ctx, &journal_entry).await?;
        if let Some(counter) = counter {
            counter.increment(1);
        }
        Ok(sequence)
    }

    /// Starts a live message whose `MessageReceived` entry has `sequence`.
    pub(crate) fn begin_message(&self, sequence: u64) {
        self.state().message = Some(MessageSteps {
            sequence,
            next_step: 0,
            replayed: VecDeque::new(),
            replaying: false,
            unfinished: false,
            open: VecDeque::new(),
            pending: None,
            changed: false,
        });
    }

    /// Starts a live message whose `MessageReceived` entry is written only if the message turns
    /// out to matter: a step is claimed, the handler calls `mark_changed`, or it ends in an
    /// error (see [`Self::finish_message`]). A message that does none of these writes nothing.
    pub(crate) fn begin_deferred_message(&self, received: MessageReceived) {
        self.state().message = Some(MessageSteps {
            sequence: 0,
            next_step: 0,
            replayed: VecDeque::new(),
            replaying: false,
            unfinished: false,
            open: VecDeque::new(),
            pending: Some(received),
            changed: false,
        });
    }

    /// Writes the held-back `MessageReceived` entry, if any, and gives the message its sequence.
    ///
    /// The entry stays held until the write succeeds, so a failed flush leaves the message
    /// intact for the next step or for [`Self::finish_message`]. The async lock makes concurrent
    /// steps of one handler wait for the first flush instead of claiming with sequence 0.
    async fn flush_pending(&self) -> JournalResult<()> {
        let _flushing = self.flushing.lock().await;
        let pending = self.state().message.as_ref().and_then(|m| m.pending.clone());
        let Some(received) = pending else {
            return Ok(());
        };
        let sequence = self.append(Entry::MessageReceived(received)).await?;
        if let Some(message) = self.state().message.as_mut() {
            message.pending = None;
            message.sequence = sequence;
        }
        Ok(())
    }

    /// Closes the current message with its `MessageProcessed` entry and drops its steps, even
    /// when journaling fails.
    ///
    /// A message whose `MessageReceived` entry is still held back is written together with its
    /// `MessageProcessed` entry in one batch when the handler marked it changed or `force` is
    /// set (a failed message), and not at all otherwise. Returns whether anything was written.
    pub(crate) async fn finish_message(
        &self,
        processed: MessageProcessed,
        force: bool,
    ) -> JournalResult<bool> {
        let (pending, changed) = self
            .state()
            .message
            .as_mut()
            .map_or((None, false), |m| (m.pending.take(), m.changed));
        let written = match pending {
            None => self.append(Entry::MessageProcessed(processed)).await.map(|_| true),
            Some(received) if changed || force => self
                .append_all([Entry::MessageReceived(received), Entry::MessageProcessed(processed)])
                .await
                .map(|()| true),
            Some(_) => Ok(false),
        };
        self.end_message();
        written
    }

    /// Allocates consecutive sequences for `entries` and appends them in one storage call.
    async fn append_all<const N: usize>(&self, entries: [Entry; N]) -> JournalResult<()> {
        let (ctx, actor_id, counter) = {
            let state = self.state();
            let ctx = state.request_ctx.clone().ok_or(JournalError::NotAttached)?;
            (ctx, Arc::clone(&state.actor_id), state.entries_appended.clone())
        };
        let first = self.sequence.fetch_add(N as u64, Ordering::SeqCst) + 1;
        let timestamp = Some(prost_types::Timestamp::from(SystemTime::now()));
        let batch: Vec<JournalEntry> = entries
            .into_iter()
            .zip(first..)
            .map(|(entry, sequence)| JournalEntry {
                id: ulid::Ulid::new().to_string(),
                actor_id: actor_id.to_string(),
                sequence,
                timestamp: timestamp.clone(),
                correlation_id: String::new(),
                entry: Some(entry),
            })
            .collect();
        self.storage.append_batch(&ctx, &batch).await?;
        if let Some(counter) = counter {
            counter.increment(N as u64);
        }
        Ok(())
    }

    /// Starts replaying the message at `sequence` with the `steps` its original run journaled.
    /// `unfinished` marks a message whose original run never completed.
    pub(crate) fn begin_replayed_message(
        &self,
        sequence: u64,
        steps: Vec<ReplayedStep>,
        unfinished: bool,
    ) {
        self.state().message = Some(MessageSteps {
            sequence,
            next_step: 0,
            replayed: steps.into(),
            replaying: true,
            unfinished,
            open: VecDeque::new(),
            pending: None,
            changed: false,
        });
    }

    /// True while a message is open: `begin_message` ran and `end_message` has not.
    pub(crate) fn message_open(&self) -> bool {
        self.state().message.is_some()
    }

    /// Ends the current message and drops its journaled steps.
    pub(crate) fn end_message(&self) {
        self.state().message = None;
    }

    /// Decides whether step `name` is served from the journal or runs live.
    fn claim_step(&self, name: &str) -> Result<SideEffectClaim, SideEffectError> {
        let mut state = self.state();
        let message = state
            .message
            .as_mut()
            .ok_or_else(|| SideEffectError::OutsideMessage(name.to_string()))?;
        let step = message.next_step;
        match message.replayed.pop_front() {
            Some(journaled) if journaled.name == name => {
                message.next_step += 1;
                Ok(SideEffectClaim::Replayed(journaled.outcome))
            }
            Some(journaled) => Err(SideEffectError::Diverged {
                sequence: message.sequence,
                step,
                journaled: journaled.name,
                requested: name.to_string(),
            }),
            None if message.replaying && !message.unfinished => {
                Err(SideEffectError::NotJournaled {
                    sequence: message.sequence,
                    name: name.to_string(),
                    step,
                })
            }
            None => {
                message.next_step += 1;
                message.open.push_back((step, name.to_string()));
                Ok(SideEffectClaim::Live(SideEffectStep::new(
                    message.sequence,
                    step,
                )))
            }
        }
    }

    /// Checks that `step` is the oldest live step of the open message that is still unrecorded,
    /// and takes it off the list.
    ///
    /// Why in claim order: replay matches journal entries to steps by position, so a step
    /// recorded early, twice or under another name would shift every later step of the message.
    fn take_open(&self, step: SideEffectStep, name: &str) -> Result<(), SideEffectError> {
        let mut state = self.state();
        let message = state
            .message
            .as_mut()
            .ok_or_else(|| SideEffectError::OutsideMessage(name.to_string()))?;
        if message.sequence != step.sequence() {
            return Err(SideEffectError::StaleStep {
                sequence: step.sequence(),
                step: step.index(),
                name: name.to_string(),
            });
        }
        match message.open.front() {
            Some((index, claimed)) if *index == step.index() && claimed == name => {
                message.open.pop_front();
                Ok(())
            }
            _ => Err(SideEffectError::OutOfOrder {
                step: step.index(),
                name: name.to_string(),
            }),
        }
    }
}

#[async_trait]
impl SideEffectRecorder for ExecutionContextImpl {
    async fn claim(&self, name: &str) -> Result<SideEffectClaim, SideEffectError> {
        if !self.cache_side_effects {
            // Not journaled: no position to claim, the effect just runs.
            return Ok(SideEffectClaim::Live(SideEffectStep::new(0, 0)));
        }
        // A step is journaled after its message's arrival, so the arrival is written first.
        self.flush_pending().await?;
        self.claim_step(name)
    }

    fn mark_changed(&self) {
        if let Some(message) = self.state().message.as_mut() {
            message.changed = true;
        }
    }

    async fn record(
        &self,
        step: SideEffectStep,
        name: &str,
        effect_type: SideEffectType,
        outcome: Result<Vec<u8>, String>,
    ) -> Result<(), SideEffectError> {
        if !self.cache_side_effects {
            return Ok(());
        }
        self.take_open(step, name)?;
        let (response, error) = match outcome {
            Ok(bytes) => (bytes, String::new()),
            Err(message) => (Vec::new(), message),
        };
        self.append(Entry::SideEffectExecuted(SideEffectExecuted {
            effect_id: name.to_string(),
            effect_type: effect_type as i32,
            request: Vec::new(),
            response,
            error,
        }))
        .await?;
        Ok(())
    }
}
