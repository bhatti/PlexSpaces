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

use rand::Rng;

/// Share of a delay that jitter adds or removes: a delay of `d` becomes a value in
/// `[d * (1 - JITTER_RATIO), d * (1 + JITTER_RATIO)]`.
const JITTER_RATIO: f64 = 0.2;

/// Most doublings of the probe interval that [`SwimRuntimeConfig::probe_delay_ceiling`] applies;
/// the cap normally ends the growth sooner, this keeps the shift in range.
const MAX_BACKOFF_DOUBLINGS: u32 = 16;

/// SWIM protocol configuration
///
/// ## Tuning Guidelines
/// - **Small clusters (<10 nodes)**: Use defaults
/// - **Medium clusters (10-100 nodes)**: Increase suspicion_mult to 5-6
/// - **Large clusters (100+ nodes)**: Increase indirect_ping_nodes to 4-5
/// - **Unstable networks**: Increase probe_timeout and suspicion times
#[derive(Debug, Clone)]
pub struct SwimRuntimeConfig {
    /// Protocol period: how often a probe round runs; it probes every member that is due (jittered)
    pub protocol_period: Duration,
    /// How long after a probe that was answered the member is probed again
    pub probe_interval: Duration,
    /// Longest wait between probes of a member that does not answer
    pub probe_backoff_max: Duration,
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
    /// DB fallback backoff base
    pub db_backoff_base: Duration,
    /// DB fallback backoff cap
    pub db_backoff_cap: Duration,
    /// DB fallback max attempts per operation
    pub db_max_attempts: u32,
}

impl Default for SwimRuntimeConfig {
    fn default() -> Self {
        Self {
            protocol_period: Duration::from_secs(1),
            probe_interval: Duration::from_secs(5),
            probe_backoff_max: Duration::from_secs(60),
            probe_timeout: Duration::from_millis(500),
            indirect_ping_nodes: 3,
            suspicion_mult: 4,
            suspicion_min: Duration::from_secs(3),
            suspicion_max: Duration::from_secs(30),
            dead_node_reap_timeout: Duration::from_secs(300), // 5 minutes
            max_piggyback_updates: 10,
            broadcast_limit: 5,
            db_backoff_base: Duration::from_millis(100),
            db_backoff_cap: Duration::from_secs(30),
            db_max_attempts: 10,
        }
    }
}

impl SwimRuntimeConfig {
    /// `delay` spread by up to [`JITTER_RATIO`] either way, so the nodes of a cluster do not
    /// probe in lockstep.
    pub fn jittered(delay: Duration) -> Duration {
        let factor = rand::thread_rng().gen_range(1.0 - JITTER_RATIO..=1.0 + JITTER_RATIO);
        delay.mul_f64(factor)
    }

    /// The longest wait before the next probe of a member after `failures` probes in a row
    /// went unanswered: the probe interval doubled per failure, never above
    /// `probe_backoff_max`. Never below the interval, so a cap set under it cannot make
    /// an unreachable member probed faster than a healthy one.
    pub fn probe_delay_ceiling(&self, failures: u32) -> Duration {
        let doubled = self
            .probe_interval
            .saturating_mul(1u32 << failures.min(MAX_BACKOFF_DOUBLINGS));
        doubled.min(self.probe_backoff_max).max(self.probe_interval)
    }

    /// The wait before the next probe of a member after `failures` unanswered probes in a row:
    /// a jittered interval when it answered (`0`), else a random point between the interval and
    /// [`Self::probe_delay_ceiling`] (full jitter, so members that failed together do not
    /// retry together).
    pub fn next_probe_delay(&self, failures: u32) -> Duration {
        if failures == 0 {
            return Self::jittered(self.probe_interval);
        }
        let ceiling = self.probe_delay_ceiling(failures);
        rand::thread_rng().gen_range(self.probe_interval..=ceiling)
    }

    /// Calculate suspicion timeout based on cluster size
    ///
    /// Formula: suspicion_mult * log(n + 1) * protocol_period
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
