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

//! `ReplayHandler`: how `DurabilityFacet` replays journaled messages through an actor's handlers
//! to rebuild state (checkpoint + delta replay, Restate pattern).
//!
//! Delivery semantics:
//! - Messages that completed are replayed in journal order to rebuild actor state.
//! - Messages whose original run failed are not replayed.
//! - The message that was in flight at the crash is delivered again (at-least-once) and
//!   finishes live.
//! - `ctx.run` steps return their journaled results instead of running again
//!   (effectively-once); a step that was in flight at the crash may run again.
//!
//! The trait takes no `&ActorContext`: implementations store whatever context they need at
//! construction, so this crate does not depend on `plexspaces-actor` types.

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;

/// Replays journaled messages through the actor's message handler during recovery.
///
/// Must be `Send + Sync` (held in `Arc<RwLock<>>` across async calls).
#[async_trait]
pub trait ReplayHandler: Send + Sync {
    /// Replay a message through the actor's handler.
    ///
    /// An error fails actor activation unless the message was the one in flight at the crash,
    /// which is journaled as failed instead. `ctx.run` steps return the results journaled by
    /// the original run; a handler that requests different steps than were journaled fails
    /// replay. Handlers must be deterministic apart from `ctx.run` steps so replay rebuilds
    /// the same state.
    async fn replay_message(
        &self,
        message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Called before replay begins.
    /// Implementations should suppress side effects (timers, outbound messages)
    /// to prevent reentrance into the execution context during replay.
    async fn on_replay_start(&self) {}

    /// Called after replay completes (success or failure).
    /// Implementations should re-enable side effects.
    async fn on_replay_end(&self) {}
}
