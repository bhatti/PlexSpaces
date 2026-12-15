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

//! Cluster members: the membership state and a member with the incarnation number that keeps
//! its state consistent across the cluster.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tracing::{debug, instrument, trace};

use super::metric_keys::METRIC_REFUTATIONS;

/// Node membership state in SWIM protocol
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeState {
    /// Node is healthy and responding
    Alive,
    /// Node failed direct ping, being verified via indirect ping
    Suspect,
    /// Node confirmed dead after suspicion timeout
    Dead,
    /// Node gracefully left the cluster
    Left,
}

impl NodeState {
    /// Check if node is considered active (can receive messages)
    #[inline]
    pub fn is_active(&self) -> bool {
        matches!(self, NodeState::Alive | NodeState::Suspect)
    }

    /// Convert to string for metrics/logging
    #[inline]
    pub fn as_str(&self) -> &'static str {
        match self {
            NodeState::Alive => "alive",
            NodeState::Suspect => "suspect",
            NodeState::Dead => "dead",
            NodeState::Left => "left",
        }
    }

    /// Convert to numeric value for ordering (used in state resolution)
    #[inline]
    pub(super) fn priority(&self) -> u8 {
        match self {
            NodeState::Alive => 0,
            NodeState::Suspect => 1,
            NodeState::Dead => 2,
            NodeState::Left => 3,
        }
    }
}

impl std::fmt::Display for NodeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// SWIM cluster member with incarnation number for consistency
///
/// ## Incarnation Numbers
/// Incarnation numbers provide consistency in distributed membership:
/// - Each node starts with incarnation 0
/// - When a node refutes suspicion about itself, it increments its incarnation
/// - Higher incarnation always wins for the same node
/// - This prevents stale information from overriding fresh information
#[derive(Debug, Clone)]
pub struct SwimMember {
    /// Unique node identifier
    pub node_id: String,
    /// gRPC address for communication
    pub address: String,
    /// Current membership state
    pub state: NodeState,
    /// Incarnation number - monotonically increasing, used to resolve conflicts
    pub incarnation: u64,
    /// When state last changed
    pub state_changed_at: Instant,
    /// Consecutive failed probes (for Lifeguard protocol)
    pub failed_probes: u32,
    /// Last successful probe time
    pub last_probe_success: Option<Instant>,
    /// When this member is next probed; a member that answers is due after the probe interval,
    /// one that does not after a growing, jittered wait (see `SwimRuntimeConfig`).
    pub next_probe_at: Instant,
    /// Metadata (capabilities, cluster, etc.)
    pub metadata: HashMap<String, String>,
}

impl SwimMember {
    /// Create a new alive member
    pub fn new(node_id: String, address: String) -> Self {
        Self {
            node_id,
            address,
            state: NodeState::Alive,
            incarnation: 0,
            state_changed_at: Instant::now(),
            failed_probes: 0,
            last_probe_success: Some(Instant::now()),
            next_probe_at: Instant::now(),
            metadata: HashMap::new(),
        }
    }

    /// Create member with metadata
    pub fn with_metadata(mut self, metadata: HashMap<String, String>) -> Self {
        self.metadata = metadata;
        self
    }

    /// Check if member should be removed (dead for too long)
    #[inline]
    pub fn should_reap(&self, reap_timeout: Duration) -> bool {
        matches!(self.state, NodeState::Dead | NodeState::Left)
            && self.state_changed_at.elapsed() > reap_timeout
    }

    /// Update state with proper incarnation handling
    ///
    /// ## SWIM Rules
    /// 1. Higher incarnation always wins
    /// 2. Same incarnation: more severe state wins (Alive < Suspect < Dead < Left)
    /// 3. Lower incarnation is ignored
    ///
    /// Returns true if state was updated
    #[instrument(skip(self), fields(node_id = %self.node_id))]
    pub fn update_state(&mut self, new_state: NodeState, new_incarnation: u64) -> bool {
        // Rule 1: Higher incarnation always wins
        if new_incarnation > self.incarnation {
            let old_state = self.state;
            self.incarnation = new_incarnation;
            if self.state != new_state {
                self.state = new_state;
                self.state_changed_at = Instant::now();
                trace!(
                    old_state = %old_state,
                    new_state = %new_state,
                    incarnation = new_incarnation,
                    "State updated (higher incarnation)"
                );
            }
            return true;
        }

        // Rule 2: Same incarnation - more severe state wins
        if new_incarnation == self.incarnation && new_state.priority() > self.state.priority() {
            let old_state = self.state;
            self.state = new_state;
            self.state_changed_at = Instant::now();
            trace!(
                old_state = %old_state,
                new_state = %new_state,
                incarnation = new_incarnation,
                "State updated (same incarnation, higher priority)"
            );
            return true;
        }

        // Rule 3: Lower incarnation or lower priority - ignore
        false
    }

    /// Refute suspicion by incrementing incarnation (node proving it's alive)
    #[instrument(skip(self), fields(node_id = %self.node_id))]
    pub fn refute(&mut self) {
        self.incarnation += 1;
        self.state = NodeState::Alive;
        self.state_changed_at = Instant::now();
        self.failed_probes = 0;
        debug!(incarnation = self.incarnation, "Refuted suspicion");
        metrics::counter!(METRIC_REFUTATIONS).increment(1);
    }

    /// Record successful probe
    #[inline]
    pub fn record_probe_success(&mut self) {
        self.failed_probes = 0;
        self.last_probe_success = Some(Instant::now());
        if self.state == NodeState::Suspect {
            self.state = NodeState::Alive;
            self.state_changed_at = Instant::now();
        }
    }

    /// Record failed probe
    #[inline]
    pub fn record_probe_failure(&mut self) {
        self.failed_probes = self.failed_probes.saturating_add(1);
    }

    /// Get time since last successful probe
    pub fn time_since_last_success(&self) -> Option<Duration> {
        self.last_probe_success.map(|t| t.elapsed())
    }
}
