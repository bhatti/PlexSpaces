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

//! The unified lifecycle interface of supervised actors and supervisors.

use std::time::Duration;

use async_trait::async_trait;
use plexspaces_proto::supervision::v1::SupervisionError as ProtoError;

/// Supervised child trait - unified interface for actors and supervisors
///
/// ## Erlang/OTP Equivalent
/// In Erlang, both workers and supervisors implement behaviors (gen_server, supervisor)
/// that provide common lifecycle functions:
/// - `start_link/1` - Start the process
/// - `init/1` - Initialize state
/// - `terminate/2` - Cleanup on shutdown
///
/// ## PlexSpaces Design
/// This trait provides the same unified interface so supervisors can manage
/// both actors and other supervisors uniformly, enabling hierarchical supervision trees.
///
/// ## Implementation
/// - `Actor` implements this trait (workers)
/// - `Supervisor` implements this trait (supervisors supervising supervisors)
#[async_trait]
pub trait SupervisedChild: Send + Sync {
    /// Start the child
    ///
    /// ## Behavior
    /// - For actors: Spawns the actor's message processing loop
    /// - For supervisors: Starts all children and begins monitoring
    ///
    /// ## Returns
    /// JoinHandle for monitoring child termination
    async fn start(&mut self) -> Result<tokio::task::JoinHandle<()>, ProtoError>;

    /// Stop the child gracefully with timeout
    ///
    /// ## Arguments
    /// * `timeout` - Maximum time to wait for graceful shutdown
    ///   - None = infinity (wait indefinitely, for supervisors)
    ///   - Some(Duration::ZERO) = brutal_kill (immediate abort)
    ///   - Some(duration) = graceful with timeout
    ///
    /// ## Erlang/OTP Equivalent
    /// Maps to shutdown spec in child_spec (brutal_kill | Timeout | infinity)
    async fn stop(&mut self, timeout: Option<Duration>) -> Result<(), ProtoError>;

    /// Check if child is alive
    fn is_alive(&self) -> bool;

    /// Get child identifier
    fn id(&self) -> &str;
}
