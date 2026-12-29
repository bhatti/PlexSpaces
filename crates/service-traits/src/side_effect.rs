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

//! Side-effect recorder: the actor-facing capability behind `ActorContext::run`.
//!
//! Lets a handler run a non-deterministic or external step (HTTP call, random number, clock
//! read) exactly once across crashes: a durable implementation journals the first result and
//! returns it on replay without re-running the step.
//!
//! The trait lives here so `plexspaces-actor` (exposes it on `ActorContext`) and
//! `plexspaces-journaling` (implements it in `DurabilityFacet`) need not depend on each other.

use crate::JournalError;
use async_trait::async_trait;
use plexspaces_proto::v1::journaling::SideEffectType;
use std::future::Future;
use std::pin::Pin;

/// Boxed error an effect operation may fail with.
pub type SideEffectOpError = Box<dyn std::error::Error + Send + Sync>;

/// The effect operation handed to a [`SideEffectRecorder`]. It is lazy: a recorder that serves
/// a journaled result drops it without polling, so replay never re-executes the effect.
pub type SideEffectOp<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, SideEffectOpError>> + Send + 'a>>;

/// Failure of a recorded side effect.
#[derive(Debug, thiserror::Error)]
pub enum SideEffectError {
    /// The effect was requested while no message was being processed, so it has no
    /// deterministic position in the journal.
    #[error("side effect '{0}' requested outside message processing")]
    OutsideMessage(String),

    /// Replay reached an effect step that the original run never journaled, so the handler
    /// is not deterministic.
    #[error("replay of message {sequence} reached side effect '{name}' at step {step}, which was never journaled")]
    NotJournaled {
        /// Journal sequence of the message being replayed.
        sequence: u64,
        /// Name the handler gave the effect.
        name: String,
        /// Zero-based step index within the message.
        step: u32,
    },

    /// Replay requested a different effect than the one journaled at this step, so the
    /// handler is not deterministic.
    #[error("replay of message {sequence} diverged at step {step}: journaled '{journaled}', handler requested '{requested}'")]
    Diverged {
        /// Journal sequence of the message being replayed.
        sequence: u64,
        /// Zero-based step index within the message.
        step: u32,
        /// Effect name found in the journal.
        journaled: String,
        /// Effect name the handler requested.
        requested: String,
    },

    /// A step was recorded with a token claimed in another message, so it has no position in
    /// the message being processed.
    #[error("side effect '{name}' was claimed in message {sequence} (step {step}), which is no longer the open message")]
    StaleStep {
        /// Journal sequence of the message the token was claimed in.
        sequence: u64,
        /// Zero-based step index of the token.
        step: u32,
        /// Name the handler gave the effect.
        name: String,
    },

    /// A step was recorded out of claim order, twice, or under another name than it was claimed
    /// with, which would shift the position of every later step of the message.
    #[error("side effect '{name}' (step {step}) was recorded out of order or twice")]
    OutOfOrder {
        /// Zero-based step index of the token.
        step: u32,
        /// Name the handler gave the effect.
        name: String,
    },

    /// The effect operation itself failed (in the original run or as journaled).
    #[error("side effect '{name}' failed: {message}")]
    Failed {
        /// Name the handler gave the effect.
        name: String,
        /// Failure message.
        message: String,
    },

    /// Journaling the effect failed.
    #[error(transparent)]
    Journal(#[from] JournalError),
}

/// Runs and records side effects for the message currently being processed.
///
/// # Semantics
/// Steps are identified by their position within the message (first `run` is step 0, the next
/// is step 1, ...), so a handler may reuse effect names. In normal mode the operation runs and
/// its outcome is journaled before `run` returns. When the message is replayed after a crash,
/// each step returns its journaled outcome and the operation is not run.
#[async_trait]
pub trait SideEffectRecorder: Send + Sync {
    /// Decides whether step `name` is served from the journal or must run now.
    ///
    /// Two steps (`claim`, `record`) instead of a closure because a WASM guest cannot hand the
    /// host an operation; it runs the effect itself between the two calls.
    async fn claim(&self, name: &str) -> Result<SideEffectClaim, SideEffectError>;

    /// Journals the outcome of a live step claimed with [`claim`](Self::claim).
    ///
    /// # Errors
    /// [`SideEffectError::StaleStep`] when `step` belongs to another message,
    /// [`SideEffectError::OutOfOrder`] when it is not the oldest unrecorded step of this message,
    /// [`SideEffectError::OutsideMessage`] when its message has ended.
    async fn record(
        &self,
        step: SideEffectStep,
        name: &str,
        effect_type: SideEffectType,
        outcome: Result<Vec<u8>, String>,
    ) -> Result<(), SideEffectError>;

    /// Tells the journal that the current message changed the actor's state, so a facet that
    /// journals only on change (`journal: "on_change"`) keeps the message. Running a step has the
    /// same effect. Without such a facet it does nothing.
    fn mark_changed(&self) {}

    /// Runs `op` once for this step and returns its result, or returns the journaled result
    /// when replaying. Built on `claim` and `record`, so the step logic exists once.
    async fn run<'a>(
        &'a self,
        name: &'a str,
        effect_type: SideEffectType,
        op: SideEffectOp<'a>,
    ) -> Result<Vec<u8>, SideEffectError> {
        let failed = |message: String| SideEffectError::Failed {
            name: name.to_string(),
            message,
        };
        match self.claim(name).await? {
            SideEffectClaim::Replayed(outcome) => outcome.map_err(failed),
            SideEffectClaim::Live(step) => {
                let outcome = op.await.map_err(|e| e.to_string());
                self.record(step, name, effect_type, outcome.clone())
                    .await?;
                outcome.map_err(failed)
            }
        }
    }
}

/// What a step must do, as decided by [`SideEffectRecorder::claim`].
#[derive(Debug)]
pub enum SideEffectClaim {
    /// The step was journaled by an earlier run: its result, or its journaled failure message.
    Replayed(Result<Vec<u8>, String>),
    /// Run the effect, then pass the token to [`SideEffectRecorder::record`].
    Live(SideEffectStep),
}

/// Token of a claimed live step: the message and the position within it.
///
/// Opaque so a caller cannot journal into a step it did not claim; `record` checks it against
/// the message being processed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideEffectStep {
    sequence: u64,
    index: u32,
}

impl SideEffectStep {
    /// A token for step `index` of the message journaled at `sequence`.
    pub fn new(sequence: u64, index: u32) -> Self {
        Self { sequence, index }
    }

    /// Journal sequence of the message the step belongs to.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Zero-based position within the message.
    pub fn index(&self) -> u32 {
        self.index
    }
}
