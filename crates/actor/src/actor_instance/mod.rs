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

//! The runtime container of one actor: identity, lifecycle state, behavior (`dyn Actor`),
//! mailbox, facets and the message loop task.
//!
//! The node's actor factory builds the mailbox, attaches facets and calls [`ActorInstance::start`];
//! supervisors and the registry later stop the actor through [`ActorInstance::stop`] or the
//! registered `ActorStateHandle`. It composes `plexspaces_channel::mailbox` (queue, ack/nack),
//! `plexspaces_facet` (interceptors, lifecycle hooks) and `plexspaces_journaling` (durability,
//! wired in by `facets`). Define actors with the SDK annotations and spawn them through the
//! node's service locator; do not build an `ActorInstance` by hand.
//!
//! ## Lifecycle
//! ```text
//! Creating -> Activating -> Active -> Stopping -> Deactivating -> Terminated
//!                  |
//!                  +--> Failed   (Actor::init returned an error; the cause is in error_message)
//! ```
//! `start` runs init, the facet `on_init_complete` hooks and the behavior's `on_facets_ready`
//! before the actor becomes `Active`.
//!
//! ## Invariants
//! - Every way of ending an actor (explicit `stop`, EXIT signal from a linked actor, failing
//!   `handle_exit`, poisoned runtime instance) goes through one teardown in `shutdown`. It stops
//!   the loop, flushes a durable mailbox, runs the termination hooks, detaches the facets and
//!   only then writes `Terminated`, so an observer never sees a terminal state while hooks run.
//! - A stop that finds the actor starting or already stopping does nothing.
//!
//! ## Module map
//! - `instance`: the struct, constructor, builders, accessors, registry registration.
//! - `startup`: [`ActorInstance::start`] and its steps.
//! - `shutdown`: the teardown behind [`ActorInstance::stop`], the registry handle and the loop's own exit paths.
//! - `lifecycle`: activation and deactivation transitions, `become`/`unbecome`.
//! - `facets`: attach and detach facets, durability wiring.
//! - `message_loop`: the spawned task, control messages, mailbox settlement.
//! - `process_message`: the per-message pipeline (facet hooks, handler, outcome metrics).
//! - `exit_signal`: EXIT handling for linked actors.
//! - `metrics`: label sets and the per-message metric handle cache.
//! - `state`: diagnostics, loop handle, registry runtime handle.
//! - `replay`: journal replay and checkpoint adapters for the durability facet.
//!
//! Tests: `cargo test -p plexspaces-actor --lib actor_instance`.

mod exit_signal;
mod facets;
mod instance;
mod lifecycle;
mod message_loop;
mod metrics;
mod process_message;
mod replay;
mod shutdown;
mod startup;
mod state;

#[cfg(test)]
mod tests;

pub use instance::ActorInstance;
pub(crate) use shutdown::MAX_GRACEFUL_STOP;

/// Lifecycle state; the proto enum is the single definition. The failure message of an
/// `ActorStateFailed` actor is available through [`ActorInstance::error_message`].
pub use plexspaces_proto::v1::actor::ActorState;
