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
//! # Purpose
//! Lets a message handler perform a non-deterministic or externally visible step (HTTP call,
//! random number, clock read) exactly once across crashes. A durable implementation journals
//! the step's result when it first runs and hands the journaled result back when the handler
//! is replayed after a restart, without running the step again.
//!
//! # Architecture Context
//! The trait lives here so `plexspaces-actor` (which exposes it on `ActorContext`) and
//! `plexspaces-journaling` (which implements it in `DurabilityFacet`) share it without
//! depending on each other.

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
    /// Runs `op` once for this step and returns its result, or returns the journaled result
    /// when replaying.
    async fn run<'a>(
        &'a self,
        name: &'a str,
        effect_type: SideEffectType,
        op: SideEffectOp<'a>,
    ) -> Result<Vec<u8>, SideEffectError>;
}
