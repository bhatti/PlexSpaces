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

//! Node-level service helpers.
//!
//! ## Purpose
//! Holds the scope of the node-internal scheduling channels.
//! The channel service itself is `plexspaces_channel::ChannelServiceImpl`, owned by the node.

/// Scope of the node-internal scheduling channels.
///
/// The scheduler serves every tenant of the node and its requests carry their own tenant, so
/// its queues belong to the node itself rather than to one tenant.
pub(crate) fn scheduler_channel_scope() -> plexspaces_channel::ChannelScope {
    plexspaces_channel::ChannelScope::new("system", "scheduler")
}
