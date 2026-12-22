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

//! Supervision trees: a supervisor starts child actors (and child supervisors), watches them,
//! and restarts them when they fail.
//!
//! Terms used in this module:
//! - Restart strategy: `OneForOne` restarts only the failed child, `OneForAll` restarts every
//!   child, `RestForOne` restarts the failed child and the ones started after it.
//! - Restart policy: `Permanent` always restarts, `Transient` restarts only after a failure,
//!   `Temporary` never restarts.
//! - Restart intensity: at most `max_restarts` restarts within `within_seconds`. When a child
//!   goes over that budget it is given up on and the failure escalates to the parent supervisor.
//!
//! Callers: the application and node layers build supervisors from `ChildSpec` protos.
//! Depends on `ActorRegistry` (where children register) and `FacetRegistry` (facets declared
//! on a child spec). Data models live in `proto/plexspaces/v1/supervision/supervision.proto`.
//!
//! Invariants: failures are handled one at a time (the restart turn), and shutdown stops
//! children in the reverse of their start order.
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
