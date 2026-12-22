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

/// Lifecycle shared by workers and supervisors, so a supervisor can manage both the same way
/// (as in Erlang/OTP, where both are started and stopped through one child spec).
#[async_trait]
pub trait SupervisedChild: Send + Sync {
    /// Starts the child and returns a handle that finishes when it terminates.
    /// An actor starts its message loop; a supervisor starts its own children.
    async fn start(&mut self) -> Result<tokio::task::JoinHandle<()>, ProtoError>;

    /// Stops the child. `timeout` is the OTP shutdown spec: `None` waits without limit,
    /// `Some(Duration::ZERO)` aborts at once, any other value waits that long for a clean stop.
    async fn stop(&mut self, timeout: Option<Duration>) -> Result<(), ProtoError>;

    /// Whether the child is still running.
    fn is_alive(&self) -> bool;

    /// The child's id.
    fn id(&self) -> &str;
}
