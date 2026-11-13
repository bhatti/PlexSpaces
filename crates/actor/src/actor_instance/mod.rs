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

//! # Actor runtime container
//!
//! ## Purpose
//! [`ActorInstance`] is the runtime container of one actor: identity, lifecycle state, the
//! behavior (`dyn Actor`), the mailbox, dynamically attached facets, and the message loop task.
//! It is what the node, factory and supervisors start, stop and register. The behavior trait
//! itself ([`Actor`](crate::Actor)) and the OTP-style behaviors live in `actor_types` and
//! `behavior`.
//!
//! ## Architecture Context
//! The container composes sibling crates: `plexspaces_channel::mailbox` (message queue, ack and
//! nack), `plexspaces_facet` (interceptors and lifecycle hooks), `plexspaces_journaling` (the
//! durability facet wired in by `facets`), and `plexspaces_proto` (`ActorState`, `Message`).
//! The node spawns actors through the actor factory, which builds the mailbox, attaches
//! facets and calls [`ActorInstance::start`]; supervisors and the registry stop actors through
//! [`ActorInstance::stop`] or the registered `ActorStateHandle`.
//!
//! ## Lifecycle
//! ```text
//! Creating -> Activating -> Active -> Stopping -> Deactivating -> Terminated
//!                  |
//!                  +--> Failed   (Actor::init returned an error; the cause is in error_message)
//! ```
//! `start` runs init, the facet `on_init_complete` hooks and the behavior's `on_facets_ready`
//! before the actor becomes `Active`. Every way of ending an actor goes through one teardown:
//! an explicit `stop`, an EXIT signal from a linked actor, a failing `handle_exit` and a
//! poisoned runtime instance (`BehaviorError::InstancePoisoned`). It stops the loop, flushes a
//! durable mailbox, runs the facet `on_terminate_start` hooks, the behavior's
//! `on_facets_detaching` and `terminate`, detaches all facets and only then writes
//! `Terminated`, so an observer never sees a terminal state while hooks still run. A stop that
//! finds the actor starting or already stopping does nothing.
//!
//! ## Module map
//! - `instance`: the struct, constructor, builders, accessors, registry registration.
//! - `startup`: [`ActorInstance::start`] and its steps.
//! - `shutdown`: the single teardown sequence behind [`ActorInstance::stop`], the registry
//!   handle and the loop's own exit paths.
//! - `lifecycle`: activation and deactivation transitions, `become`/`unbecome`.
//! - `facets`: attach and detach facets, durability wiring.
//! - `message_loop`: the spawned task, control messages, mailbox settlement.
//! - `process_message`: the per-message pipeline (facet hooks, handler, outcome metrics).
//! - `exit_signal`: EXIT handling for linked actors; ends the actor through the teardown.
//! - `metrics`: label sets and the per-message metric handle cache.
//! - `state`: diagnostics, loop handle, registry runtime handle.
//! - `replay`: journal replay and checkpoint adapters for the durability facet.
//!
//! ## Examples
//! Actors are defined with the SDK annotations and spawned through the node's service locator,
//! which builds the mailbox, attaches the declared facets and registers the actor:
//!
//! ```rust,ignore
//! use plexspaces_sdk::{gen_server_actor, handler, json, plexspaces_handlers, spawn, RequestContext, RequestContextExt};
//!
//! #[gen_server_actor(facets = ["durability"])]
//! struct Counter { count: i32 }
//!
//! #[plexspaces_handlers]
//! impl Counter {
//!     #[handler("increment")]
//!     async fn increment(&mut self, _ctx: &ActorContext, _msg: &Message)
//!         -> Result<serde_json::Value, BehaviorError> {
//!         self.count += 1;
//!         Ok(json!({ "count": self.count }))
//!     }
//! }
//!
//! let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());
//! let counter = spawn(&ctx, service_locator, "counter-1", "namespace", Counter { count: 0 }).await?;
//! ```
//!
//! ## Performance
//! The message path takes no lock for activity tracking (atomic timestamp), resolves metric
//! handles once per message type, clones the message once for the handler, and skips facet
//! hooks entirely when no facet is attached. `ActorInstance` is guarded by a size test.
//!
//! ## Testing
//! Unit and lifecycle tests are in the `tests` directory of this module:
//! `cargo test -p plexspaces-actor --lib actor_instance`.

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

pub(crate) use shutdown::MAX_GRACEFUL_STOP;
pub use instance::ActorInstance;

/// Lifecycle state; the proto enum is the single definition. The failure message of an
/// `ActorStateFailed` actor is available through [`ActorInstance::error_message`].
pub use plexspaces_proto::v1::actor::ActorState;
