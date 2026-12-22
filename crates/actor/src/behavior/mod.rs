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

//! Actor behaviors modelled on Erlang/OTP: ready-made message-handling patterns.
//!
//! - `GenServer`: request/reply (the caller waits for an answer).
//! - `GenEvent`: fan-out of fire-and-forget events to a list of handlers.
//! - `GenStateMachine`: a finite state machine driven by typed events.
//! - `Workflow`: `run` / `signal` / `query` entry points for long-running processes.
//!
//! Each is a trait or struct on top of the base `Actor` trait. The actor's message loop calls
//! `Actor::handle_message`, which these behaviors route by message type. Users normally get them
//! through SDK annotations such as `#[gen_server_actor]` instead of writing them by hand.

mod genevent;
mod genfsm;
mod genserver;
mod message_type;
mod mock;
mod workflow;

pub use genevent::{EventHandler, GenEventBehavior};
pub use genfsm::{GenStateMachineBehavior, StateHandler};
pub use genserver::GenServer;
pub use message_type::{MessageType, MessageTypeExt};
pub use mock::MockBehavior;
pub use workflow::Workflow;

#[cfg(test)]
mod genevent_tests;
#[cfg(test)]
mod genfsm_tests;
#[cfg(test)]
mod genserver_tests;
#[cfg(test)]
mod tests;
