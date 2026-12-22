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

//! Lock-free protocol counters and their point-in-time snapshot.

use std::sync::atomic::{AtomicU64, Ordering};

use super::metric_keys::*;

/// Statistics for SWIM protocol operation
#[derive(Debug, Default)]
pub struct SwimStats {
    /// Total direct pings sent
    pub direct_pings: AtomicU64,
    /// Successful direct pings
    pub direct_ping_success: AtomicU64,
    /// Failed direct pings
    pub direct_ping_failed: AtomicU64,
    /// Total indirect pings sent
    pub indirect_pings: AtomicU64,
    /// Successful indirect pings
    pub indirect_ping_success: AtomicU64,
    /// Failed indirect pings
    pub indirect_ping_failed: AtomicU64,
    /// Suspicions raised
    pub suspicions: AtomicU64,
    /// Nodes declared dead
    pub deaths: AtomicU64,
    /// Nodes that joined
    pub joins: AtomicU64,
    /// Nodes that left
    pub leaves: AtomicU64,
    /// Nodes reaped
    pub reaps: AtomicU64,
    /// Incarnation refutations
    pub refutations: AtomicU64,
    /// Updates broadcast
    pub updates_broadcast: AtomicU64,
    /// Updates received
    pub updates_received: AtomicU64,
    /// Protocol rounds completed
    pub rounds_completed: AtomicU64,
}

impl SwimStats {
    /// Create new stats instance
    pub fn new() -> Self {
        Self::default()
    }

    /// Report all stats to metrics
    pub fn report_metrics(&self) {
        metrics::gauge!(METRIC_DIRECT_PINGS).set(self.direct_pings.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_DIRECT_PING_SUCCESS)
            .set(self.direct_ping_success.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_DIRECT_PING_FAILED)
            .set(self.direct_ping_failed.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_INDIRECT_PINGS)
            .set(self.indirect_pings.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_INDIRECT_PING_SUCCESS)
            .set(self.indirect_ping_success.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_INDIRECT_PING_FAILED)
            .set(self.indirect_ping_failed.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_SUSPICIONS).set(self.suspicions.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_DEATHS).set(self.deaths.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_JOINS).set(self.joins.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_LEAVES).set(self.leaves.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_REAPS).set(self.reaps.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_REFUTATIONS).set(self.refutations.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_UPDATES_BROADCAST)
            .set(self.updates_broadcast.load(Ordering::Relaxed) as f64);
        metrics::gauge!(METRIC_UPDATES_RECEIVED)
            .set(self.updates_received.load(Ordering::Relaxed) as f64);
    }

    /// Get snapshot of current stats
    pub fn snapshot(&self) -> SwimStatsSnapshot {
        SwimStatsSnapshot {
            direct_pings: self.direct_pings.load(Ordering::Relaxed),
            direct_ping_success: self.direct_ping_success.load(Ordering::Relaxed),
            direct_ping_failed: self.direct_ping_failed.load(Ordering::Relaxed),
            indirect_pings: self.indirect_pings.load(Ordering::Relaxed),
            indirect_ping_success: self.indirect_ping_success.load(Ordering::Relaxed),
            indirect_ping_failed: self.indirect_ping_failed.load(Ordering::Relaxed),
            suspicions: self.suspicions.load(Ordering::Relaxed),
            deaths: self.deaths.load(Ordering::Relaxed),
            joins: self.joins.load(Ordering::Relaxed),
            leaves: self.leaves.load(Ordering::Relaxed),
            reaps: self.reaps.load(Ordering::Relaxed),
            refutations: self.refutations.load(Ordering::Relaxed),
            updates_broadcast: self.updates_broadcast.load(Ordering::Relaxed),
            updates_received: self.updates_received.load(Ordering::Relaxed),
            rounds_completed: self.rounds_completed.load(Ordering::Relaxed),
        }
    }
}

/// Snapshot of SWIM stats (non-atomic, for reporting)
#[derive(Debug, Clone, Default)]
pub struct SwimStatsSnapshot {
    /// Direct pings sent.
    pub direct_pings: u64,
    /// Direct pings answered.
    pub direct_ping_success: u64,
    /// Direct pings that failed or timed out.
    pub direct_ping_failed: u64,
    /// Indirect pings (via other members) sent.
    pub indirect_pings: u64,
    /// Indirect pings answered.
    pub indirect_ping_success: u64,
    /// Indirect pings that failed or timed out.
    pub indirect_ping_failed: u64,
    /// Suspicions raised.
    pub suspicions: u64,
    /// Members declared dead.
    pub deaths: u64,
    /// Members that joined.
    pub joins: u64,
    /// Members that left.
    pub leaves: u64,
    /// Dead members removed from membership.
    pub reaps: u64,
    /// Suspicions this node refuted by raising its incarnation.
    pub refutations: u64,
    /// Membership updates broadcast.
    pub updates_broadcast: u64,
    /// Membership updates received.
    pub updates_received: u64,
    /// Protocol rounds completed.
    pub rounds_completed: u64,
}
