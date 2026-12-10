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

//! Supervision module for fault tolerance
//!
//! Implements Erlang/OTP-inspired supervision trees with
//! elevated abstractions for adaptive recovery.
//!
//! ## Proto-First Design
//! All data models and errors are defined in `proto/plexspaces/v1/supervision.proto`:
//! - `SupervisionStrategy`, `ChildType` (enums)
//! - `ChildSpec`, `SupervisorSpec`, `SupervisorState` (messages)
//! - `SupervisionErrorCode`, `SupervisionError` (error types)
//!
//! ## Module map
//! - `strategy`: [`SupervisionStrategy`].
//! - `state`: the [`Supervisor`] struct and the wrappers around its children.
//! - `tree`: construction, children, lifecycle and shutdown.
//! - `restart`: restart policy, failure handling and restarts.
//! - `builder`: [`SupervisorError`] and [`SupervisorBuilder`].

pub mod builder;
pub mod restart;
mod shutdown_wait;
mod state;
mod strategy;
pub mod tree;

#[cfg(test)]
mod tests;

pub use builder::{StopTaskFailure, SupervisorBuilder, SupervisorError};
pub use restart::RestartPolicy;
pub use shutdown_wait::sleep_unless_shut_down;
pub use state::Supervisor;
use state::{
    ActorShutdownEntry, ActorShutdownInfo, SupervisedActor, SupervisedSupervisor,
    SupervisorShutdownEntry, SupervisorShutdownInfo,
};
pub use strategy::SupervisionStrategy;
pub use tree::SupervisedChild;

/// Supervisor events; the canonical definitions live in proto.
pub use plexspaces_proto::supervision::v1::{
    ChildCount, ChildInfo, SupervisorEvent, SupervisorEventType,
};
