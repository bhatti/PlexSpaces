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

//! Membership updates that ride on protocol messages.

use std::time::{Duration, Instant};

use super::member::NodeState;

/// Membership update for piggybacking on protocol messages
///
/// ## Piggybacking
/// SWIM piggybacks membership updates on protocol messages for efficient
/// dissemination. Each update is broadcast a limited number of times
/// (typically λ * log(n) where n = cluster size).
#[derive(Debug, Clone)]
pub struct QueuedMembershipUpdate {
    /// Node ID this update is about
    pub node_id: String,
    /// New state
    pub state: NodeState,
    /// Incarnation number
    pub incarnation: u64,
    /// Address (if known)
    pub address: Option<String>,
    /// When this update was created
    pub created_at: Instant,
    /// How many times this has been broadcast
    pub broadcast_count: u32,
}

impl QueuedMembershipUpdate {
    /// Create new update
    pub fn new(node_id: String, state: NodeState, incarnation: u64) -> Self {
        Self {
            node_id,
            state,
            incarnation,
            address: None,
            created_at: Instant::now(),
            broadcast_count: 0,
        }
    }

    /// Create update with address
    pub fn with_address(mut self, address: String) -> Self {
        self.address = Some(address);
        self
    }

    /// Check if update should be dropped (broadcast enough times)
    #[inline]
    pub fn should_drop(&self, max_broadcasts: u32) -> bool {
        self.broadcast_count >= max_broadcasts
    }

    /// Get age of this update
    #[inline]
    pub fn age(&self) -> Duration {
        self.created_at.elapsed()
    }
}
