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

//! Spreading membership changes: the piggyback queue, anti-entropy state exchange, the
//! protocol's run state and probe accounting, and the health report.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tracing::{debug, instrument};

use super::member::{NodeState, SwimMember};
use super::metric_keys::*;
use super::protocol::SwimProtocol;
use super::stats::SwimStatsSnapshot;
use super::update::MembershipUpdate;

impl SwimProtocol {
    /// Queue a membership update for piggybacking
    pub(super) async fn queue_update(&self, update: MembershipUpdate) {
        let mut queue = self.updates_queue.write().await;

        // Check if we already have an update for this node
        if let Some(existing) = queue.iter_mut().find(|u| u.node_id == update.node_id) {
            // Only replace if newer incarnation or more recent
            if update.incarnation >= existing.incarnation {
                *existing = update;
            }
        } else {
            queue.push(update);
        }

        // Limit queue size to prevent unbounded growth
        let max_size = self.config.max_piggyback_updates * 2;
        while queue.len() > max_size {
            queue.remove(0);
        }
    }

    /// Get updates to piggyback on outgoing messages
    pub async fn get_piggyback_updates(&self) -> Vec<MembershipUpdate> {
        let cluster_size = self.cluster_size().await;
        let broadcast_limit = self.config.effective_broadcast_limit(cluster_size);

        let mut queue = self.updates_queue.write().await;

        let updates: Vec<_> = queue
            .iter()
            .filter(|u| !u.should_drop(broadcast_limit))
            .take(self.config.max_piggyback_updates)
            .cloned()
            .collect();

        // Increment broadcast count
        for update in queue.iter_mut() {
            if updates.iter().any(|u| u.node_id == update.node_id) {
                update.broadcast_count += 1;
                self.stats.updates_broadcast.fetch_add(1, Ordering::Relaxed);
            }
        }

        // Remove dropped updates
        queue.retain(|u| !u.should_drop(broadcast_limit));

        metrics::counter!(METRIC_UPDATES_BROADCAST).increment(updates.len() as u64);
        updates
    }

    /// Apply received membership updates
    pub async fn apply_updates(&self, updates: Vec<MembershipUpdate>) {
        for update in updates {
            match update.state {
                NodeState::Alive => {
                    if let Some(addr) = update.address {
                        self.process_alive(&update.node_id, update.incarnation, &addr)
                            .await;
                    }
                }
                NodeState::Suspect => {
                    self.process_suspect(&update.node_id, update.incarnation)
                        .await;
                }
                NodeState::Dead => {
                    self.declare_dead(&update.node_id).await;
                }
                NodeState::Left => {
                    let mut members = self.members.write().await;
                    if let Some(member) = members.get_mut(&update.node_id) {
                        member.update_state(NodeState::Left, update.incarnation);
                        self.stats.leaves.fetch_add(1, Ordering::Relaxed);
                        metrics::counter!(METRIC_LEAVES).increment(1);
                    }
                }
            }
        }
    }

    /// Get full membership state for anti-entropy sync
    pub async fn get_full_state(&self) -> Vec<SwimMember> {
        let members = self.members.read().await;
        members.values().cloned().collect()
    }

    /// Merge full state from anti-entropy sync
    #[instrument(skip(self, remote_state))]
    pub async fn merge_full_state(&self, remote_state: Vec<SwimMember>) {
        let merged_count = remote_state.len();

        for remote_member in remote_state {
            if remote_member.node_id == self.local_node_id {
                continue; // Skip self
            }

            let mut members = self.members.write().await;

            if let Some(local_member) = members.get_mut(&remote_member.node_id) {
                // Higher incarnation wins
                if remote_member.incarnation > local_member.incarnation {
                    *local_member = remote_member;
                } else if remote_member.incarnation == local_member.incarnation {
                    // Same incarnation - prefer more severe state
                    if remote_member.state.priority() > local_member.state.priority() {
                        local_member.state = remote_member.state;
                        local_member.state_changed_at = Instant::now();
                    }
                }
            } else if remote_member.state.is_active() {
                // New member we don't know about
                members.insert(remote_member.node_id.clone(), remote_member);
            }
        }

        self.stats
            .anti_entropy_syncs
            .fetch_add(1, Ordering::Relaxed);
        metrics::counter!(METRIC_ANTI_ENTROPY_SYNCS).increment(1);
        debug!(merged_count, "Merged anti-entropy state");
    }

    /// Check if protocol is running
    #[inline]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Start the protocol
    pub fn start(&self) {
        self.running.store(true, Ordering::SeqCst);
    }

    /// Stop the protocol
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    /// Record a completed protocol round
    pub fn record_round_completed(&self, duration: Duration) {
        self.stats.rounds_completed.fetch_add(1, Ordering::Relaxed);
        metrics::histogram!(METRIC_ROUND_DURATION).record(duration.as_secs_f64());
    }

    /// Record direct ping result
    pub fn record_direct_ping(&self, success: bool, latency: Duration) {
        self.stats.direct_pings.fetch_add(1, Ordering::Relaxed);
        if success {
            self.stats
                .direct_ping_success
                .fetch_add(1, Ordering::Relaxed);
            metrics::counter!(METRIC_DIRECT_PING_SUCCESS).increment(1);
        } else {
            self.stats
                .direct_ping_failed
                .fetch_add(1, Ordering::Relaxed);
            metrics::counter!(METRIC_DIRECT_PING_FAILED).increment(1);
        }
        metrics::histogram!(METRIC_PROBE_LATENCY).record(latency.as_secs_f64());
    }

    /// Record indirect ping result
    pub fn record_indirect_ping(&self, success: bool) {
        self.stats.indirect_pings.fetch_add(1, Ordering::Relaxed);
        if success {
            self.stats
                .indirect_ping_success
                .fetch_add(1, Ordering::Relaxed);
            metrics::counter!(METRIC_INDIRECT_PING_SUCCESS).increment(1);
        } else {
            self.stats
                .indirect_ping_failed
                .fetch_add(1, Ordering::Relaxed);
            metrics::counter!(METRIC_INDIRECT_PING_FAILED).increment(1);
        }
    }

    /// Get health status of the protocol
    pub async fn health_status(&self) -> SwimHealthStatus {
        let members = self.members.read().await;
        let counts = {
            let mut counts = HashMap::new();
            for member in members.values() {
                *counts.entry(member.state).or_insert(0usize) += 1;
            }
            counts
        };
        drop(members);

        let alive = *counts.get(&NodeState::Alive).unwrap_or(&0);
        let suspect = *counts.get(&NodeState::Suspect).unwrap_or(&0);
        let dead = *counts.get(&NodeState::Dead).unwrap_or(&0);
        let total = alive + suspect + dead;

        SwimHealthStatus {
            is_running: self.is_running(),
            local_incarnation: self.local_incarnation(),
            total_members: total,
            alive_members: alive,
            suspect_members: suspect,
            dead_members: dead,
            stats: self.stats.snapshot(),
        }
    }
}

/// Health status of the SWIM protocol
#[derive(Debug, Clone)]
pub struct SwimHealthStatus {
    pub is_running: bool,
    pub local_incarnation: u64,
    pub total_members: usize,
    pub alive_members: usize,
    pub suspect_members: usize,
    pub dead_members: usize,
    pub stats: SwimStatsSnapshot,
}
