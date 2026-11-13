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

//! SWIM protocol configuration.

use std::time::Duration;

/// SWIM protocol configuration
///
/// ## Tuning Guidelines
/// - **Small clusters (<10 nodes)**: Use defaults
/// - **Medium clusters (10-100 nodes)**: Increase suspicion_mult to 5-6
/// - **Large clusters (100+ nodes)**: Increase indirect_ping_nodes to 4-5
/// - **Unstable networks**: Increase probe_timeout and suspicion times
#[derive(Debug, Clone)]
pub struct SwimConfig {
    /// Protocol period (how often to probe a random node)
    pub protocol_period: Duration,
    /// Direct probe timeout
    pub probe_timeout: Duration,
    /// Number of nodes to use for indirect ping
    pub indirect_ping_nodes: usize,
    /// Suspicion timeout multiplier (multiplied by log(n) * period)
    pub suspicion_mult: u32,
    /// Minimum suspicion timeout
    pub suspicion_min: Duration,
    /// Maximum suspicion timeout
    pub suspicion_max: Duration,
    /// How long to keep dead nodes before reaping
    pub dead_node_reap_timeout: Duration,
    /// Maximum number of membership updates to piggyback
    pub max_piggyback_updates: usize,
    /// How many times to broadcast an update before dropping
    pub broadcast_limit: u32,
    /// Anti-entropy sync interval
    pub anti_entropy_interval: Duration,
    /// DB fallback backoff base
    pub db_backoff_base: Duration,
    /// DB fallback backoff cap
    pub db_backoff_cap: Duration,
    /// DB fallback max attempts per operation
    pub db_max_attempts: u32,
}

impl Default for SwimConfig {
    fn default() -> Self {
        Self {
            protocol_period: Duration::from_secs(1),
            probe_timeout: Duration::from_millis(500),
            indirect_ping_nodes: 3,
            suspicion_mult: 4,
            suspicion_min: Duration::from_secs(3),
            suspicion_max: Duration::from_secs(30),
            dead_node_reap_timeout: Duration::from_secs(300), // 5 minutes
            max_piggyback_updates: 10,
            broadcast_limit: 5,
            anti_entropy_interval: Duration::from_secs(30),
            db_backoff_base: Duration::from_millis(100),
            db_backoff_cap: Duration::from_secs(30),
            db_max_attempts: 10,
        }
    }
}

impl SwimConfig {
    /// Calculate suspicion timeout based on cluster size
    ///
    /// Formula: suspicion_mult * log(n + 1) * probe_interval
    /// Bounded by [suspicion_min, suspicion_max]
    #[inline]
    pub fn suspicion_timeout(&self, cluster_size: usize) -> Duration {
        let log_n = ((cluster_size + 1) as f64).ln().max(1.0);
        let timeout_ms =
            self.suspicion_mult as f64 * log_n * self.protocol_period.as_millis() as f64;

        Duration::from_millis(timeout_ms as u64)
            .max(self.suspicion_min)
            .min(self.suspicion_max)
    }

    /// Calculate broadcast limit based on cluster size
    ///
    /// Formula: broadcast_limit * log(n + 1)
    #[inline]
    pub fn effective_broadcast_limit(&self, cluster_size: usize) -> u32 {
        let log_n = ((cluster_size + 1) as f64).ln().max(1.0);
        (self.broadcast_limit as f64 * log_n).ceil() as u32
    }
}
