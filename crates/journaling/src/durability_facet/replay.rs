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

//! Journal replay on activation.
//!
//! Why separate: replay is the recovery path (runs once per activation) and has its own
//! invariants. Each `MessageReceived` entry is pushed through the actor's [`ReplayHandler`]
//! together with the `ctx.run` steps its original run journaled, so those steps return their
//! journaled results instead of running again. Messages whose original run failed are not
//! re-run. A message that was in flight at the crash is replayed, finishes live and is closed
//! in the journal.

use super::journal::Processed;
use super::{Attached, DurabilityFacet};
use crate::execution_context::ReplayedStep;
use crate::{
    Entry, JournalEntry, JournalError, JournalResult, MessageReceived, ProcessingResult,
    ReplayHandler,
};
use plexspaces_common::RequestContextExt;
use plexspaces_proto::common::v1::Message;
use std::sync::Arc;

/// What replaying the journal delta did.
pub(super) struct Replayed {
    /// Number of journal entries in the replayed delta.
    pub entries: usize,
    /// Number of messages pushed through the replay handler.
    pub messages: usize,
    /// Number of messages not re-run because their original run failed.
    pub skipped_failed: usize,
}

/// How a journaled message's original run ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Finish {
    Succeeded,
    Failed,
    /// No `MessageProcessed` entry: the process died while handling the message.
    Unfinished,
}

/// One journaled message and the entries recorded for it before the next message.
struct Journaled<'a> {
    received: &'a JournalEntry,
    message: &'a MessageReceived,
    /// Entries following `received` up to the next `MessageReceived`.
    following: &'a [JournalEntry],
}

impl Journaled<'_> {
    fn finish(&self) -> Finish {
        self.following
            .iter()
            .find_map(|entry| match &entry.entry {
                Some(Entry::MessageProcessed(processed)) => Some(
                    if processed.result == ProcessingResult::ProcessingResultError as i32 {
                        Finish::Failed
                    } else {
                        Finish::Succeeded
                    },
                ),
                _ => None,
            })
            .unwrap_or(Finish::Unfinished)
    }

    /// The `ctx.run` steps of this message in the order they ran.
    fn steps(&self) -> Vec<ReplayedStep> {
        self.following
            .iter()
            .filter_map(|entry| match &entry.entry {
                Some(Entry::SideEffectExecuted(effect)) => Some(ReplayedStep {
                    name: effect.effect_id.clone(),
                    outcome: if effect.error.is_empty() {
                        Ok(effect.response.clone())
                    } else {
                        Err(effect.error.clone())
                    },
                }),
                _ => None,
            })
            .collect()
    }

    /// Rebuilds the message the entry recorded.
    fn replay_message(&self, actor_id: &str) -> Message {
        let received = self.message;
        Message {
            id: received.message_id.clone(),
            payload: received.payload.clone(),
            headers: received.metadata.clone(),
            correlation_id: self.received.correlation_id.clone(),
            sender_id: received.sender_id.clone(),
            receiver_id: actor_id.to_string(),
            message_type: received.message_type.clone(),
            ..Default::default()
        }
    }
}

/// Splits `delta` into its journaled messages.
fn journaled_messages(delta: &[JournalEntry]) -> Vec<Journaled<'_>> {
    let starts: Vec<usize> = delta
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches!(entry.entry, Some(Entry::MessageReceived(_))))
        .map(|(index, _)| index)
        .collect();
    starts
        .iter()
        .enumerate()
        .filter_map(|(position, &start)| {
            let end = starts.get(position + 1).copied().unwrap_or(delta.len());
            match &delta[start].entry {
                Some(Entry::MessageReceived(message)) => Some(Journaled {
                    received: &delta[start],
                    message,
                    following: &delta[start + 1..end],
                }),
                _ => None,
            }
        })
        .collect()
}

impl DurabilityFacet {
    /// Replays the journal entries after the checkpoint through the replay handler.
    ///
    /// Without a handler nothing is replayed and a warning is logged when the delta holds
    /// messages: only the checkpoint state is restored.
    ///
    /// ## Errors
    /// [`JournalError::Replay`] when the handler fails a message that originally succeeded;
    /// storage errors while closing an unfinished message.
    pub(super) async fn replay_delta(
        &self,
        attached: &Attached,
        delta: &[JournalEntry],
    ) -> JournalResult<Replayed> {
        let journaled = journaled_messages(delta);
        let Some(handler) = self.replay_handler.get() else {
            if !journaled.is_empty() {
                tracing::warn!(
                    actor_id = %attached.actor_id,
                    tenant_id = %attached.ctx.tenant_id(),
                    namespace = %attached.ctx.namespace(),
                    messages = journaled.len(),
                    "No replay handler set: journaled messages are not replayed through the actor"
                );
            }
            return Ok(Replayed {
                entries: delta.len(),
                messages: 0,
                skipped_failed: 0,
            });
        };

        handler.on_replay_start().await;
        let replayed = self.replay_messages(&handler, attached, &journaled).await;
        handler.on_replay_end().await;
        let (messages, skipped_failed) = replayed?;
        Ok(Replayed {
            entries: delta.len(),
            messages,
            skipped_failed,
        })
    }

    /// Replays `journaled` in order, returning (messages replayed, messages skipped).
    async fn replay_messages(
        &self,
        handler: &Arc<dyn ReplayHandler>,
        attached: &Attached,
        journaled: &[Journaled<'_>],
    ) -> JournalResult<(usize, usize)> {
        let (mut replayed, mut skipped) = (0, 0);
        for (index, message) in journaled.iter().enumerate() {
            let finish = message.finish();
            if finish == Finish::Failed {
                skipped += 1;
                continue;
            }
            // Only the last message can have been cut off by the crash. An unfinished message
            // followed by others was handled normally and replays like a finished one.
            let in_flight = finish == Finish::Unfinished && index + 1 == journaled.len();

            self.context.begin_replayed_message(
                message.received.sequence,
                message.steps(),
                in_flight,
            );
            let outcome = handler
                .replay_message(message.replay_message(&attached.actor_id))
                .await;
            self.context.end_message();
            replayed += 1;

            match (outcome, in_flight) {
                (Ok(()), true) => self.close_in_flight(attached, Processed::Success).await?,
                (Err(e), true) => {
                    self.close_in_flight(attached, Processed::Failure(&e.to_string()))
                        .await?
                }
                (Err(e), false) => {
                    return Err(JournalError::Replay(format!(
                        "Replay of message {} failed: {e}",
                        message.received.sequence
                    )))
                }
                (Ok(()), false) => {}
            }
        }
        Ok((replayed, skipped))
    }

    /// Journals the outcome of the message that was in flight at the crash and just finished
    /// live, so the next recovery does not replay it again.
    async fn close_in_flight(
        &self,
        attached: &Attached,
        processed: Processed<'_>,
    ) -> JournalResult<()> {
        self.journal_message_processed(attached, processed)
            .await
            .map_err(|e| JournalError::Replay(e.to_string()))
    }
}
