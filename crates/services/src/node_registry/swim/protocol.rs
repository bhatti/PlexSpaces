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

//! The SWIM protocol state machine: the member table, state transitions and the selection of
//! probe targets. Dissemination of changes lives in `dissemination`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{watch, RwLock};
use tracing::{debug, info, instrument, trace};

use super::config::SwimRuntimeConfig;
use super::member::{NodeState, SwimMember};
use super::metric_keys::*;
use super::stats::SwimStats;
use super::update::QueuedMembershipUpdate;

/// SWIM Protocol state machine
///
/// ## Thread Safety
/// All operations are thread-safe. Members are protected by RwLock for
/// concurrent reads. Statistics use atomic counters for lock-free updates.
///
/// ## Performance
/// - Membership lookup: O(1) average
/// - Member iteration: O(n)
/// - Update processing: O(1) per update
pub struct SwimProtocol {
    /// Local node ID
    pub(super) local_node_id: String,
    /// Local node address
    pub(super) local_address: String,
    /// Local incarnation number (atomic for lock-free updates)
    pub(super) local_incarnation: AtomicU64,
    /// Known members (RwLock for concurrent access)
    pub(super) members: Arc<RwLock<HashMap<String, SwimMember>>>,
    /// Pending membership updates to broadcast
    pub(super) updates_queue: Arc<RwLock<Vec<QueuedMembershipUpdate>>>,
    /// Configuration
    pub(super) config: SwimRuntimeConfig,
    /// Probe sequence number (for round-robin probing)
    pub(super) probe_sequence: AtomicU64,
    /// Protocol running flag
    pub(super) running: AtomicBool,
    /// Statistics (lock-free atomics)
    pub(super) stats: Arc<SwimStats>,
    /// Bumped when a peer is reconciled into view, declared dead or removed. Design decision: a
    /// `watch` counter (not an event stream) because a waiter only needs "something changed,
    /// look again", and it never queues or lags. Rejected: polling on a timer, which makes
    /// tests and callers either slow or flaky.
    pub(super) changes: watch::Sender<u64>,
}

impl SwimProtocol {
    /// Create new SWIM protocol instance
    pub fn new(local_node_id: String, local_address: String, config: SwimRuntimeConfig) -> Self {
        info!(
            node_id = %local_node_id,
            address = %local_address,
            protocol_period_ms = config.protocol_period.as_millis(),
            indirect_nodes = config.indirect_ping_nodes,
            "Creating SWIM protocol instance"
        );

        Self {
            local_node_id,
            local_address,
            local_incarnation: AtomicU64::new(0),
            members: Arc::new(RwLock::new(HashMap::new())),
            updates_queue: Arc::new(RwLock::new(Vec::new())),
            config,
            probe_sequence: AtomicU64::new(0),
            running: AtomicBool::new(false),
            stats: Arc::new(SwimStats::new()),
            changes: watch::channel(0).0,
        }
    }

    /// A receiver that wakes after a peer is reconciled by a probe, declared dead or removed;
    /// re-read the state after waking. Gossip-only changes (a new member from `process_alive`,
    /// a suspicion) do not wake it.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Wakes the subscribers; call after the change is visible to readers.
    pub(crate) fn notify_changed(&self) {
        self.changes.send_modify(|version| *version += 1);
    }

    /// Get local node ID
    #[inline]
    pub fn local_node_id(&self) -> &str {
        &self.local_node_id
    }

    /// Get local address
    #[inline]
    pub fn local_address(&self) -> &str {
        &self.local_address
    }

    /// Get local incarnation
    #[inline]
    pub fn local_incarnation(&self) -> u64 {
        self.local_incarnation.load(Ordering::SeqCst)
    }

    /// Increment and get local incarnation (used when refuting suspicion)
    pub fn increment_incarnation(&self) -> u64 {
        let new_inc = self.local_incarnation.fetch_add(1, Ordering::SeqCst) + 1;
        self.stats.refutations.fetch_add(1, Ordering::Relaxed);
        metrics::counter!(METRIC_REFUTATIONS).increment(1);
        new_inc
    }

    /// Get configuration
    #[inline]
    pub fn config(&self) -> &SwimRuntimeConfig {
        &self.config
    }

    /// Get statistics
    #[inline]
    pub fn stats(&self) -> &Arc<SwimStats> {
        &self.stats
    }

    /// Add or update a member
    #[instrument(skip(self, member), fields(member_id = %member.node_id))]
    pub async fn upsert_member(&self, member: SwimMember) {
        let should_queue_update;
        let update_data;

        {
            let mut members = self.members.write().await;

            if let Some(existing) = members.get_mut(&member.node_id) {
                // Only update if new info has higher incarnation
                if member.incarnation > existing.incarnation {
                    debug!(
                        old_incarnation = existing.incarnation,
                        new_incarnation = member.incarnation,
                        "Updating member with higher incarnation"
                    );
                    *existing = member.clone();
                    should_queue_update = true;
                    update_data = Some((
                        member.node_id.clone(),
                        member.state,
                        member.incarnation,
                        member.address.clone(),
                    ));
                } else {
                    should_queue_update = false;
                    update_data = None;
                }
            } else {
                // New member
                if tracing::enabled!(tracing::Level::TRACE) {
                    trace!(
                        node_id = %member.node_id,
                        address = %member.address,
                        "New member joined"
                    );
                }
                self.stats.joins.fetch_add(1, Ordering::Relaxed);
                metrics::counter!(METRIC_JOINS).increment(1);

                should_queue_update = true;
                update_data = Some((
                    member.node_id.clone(),
                    member.state,
                    member.incarnation,
                    member.address.clone(),
                ));
                members.insert(member.node_id.clone(), member);
            }

            // Update member count metric
            let member_count = members.len();
            metrics::gauge!(METRIC_MEMBERS_TOTAL).set(member_count as f64);
        }

        // Queue update outside the lock
        if should_queue_update {
            if let Some((node_id, state, incarnation, address)) = update_data {
                self.queue_update(
                    QueuedMembershipUpdate::new(node_id, state, incarnation).with_address(address),
                )
                .await;
            }
        }
    }

    /// Get member by ID
    pub async fn get_member(&self, node_id: &str) -> Option<SwimMember> {
        let members = self.members.read().await;
        members.get(node_id).cloned()
    }

    /// Get all alive members
    pub async fn alive_members(&self) -> Vec<SwimMember> {
        let members = self.members.read().await;
        members
            .values()
            .filter(|m| m.state == NodeState::Alive)
            .cloned()
            .collect()
    }

    /// Get all active members (alive or suspect)
    pub async fn active_members(&self) -> Vec<SwimMember> {
        let members = self.members.read().await;
        members
            .values()
            .filter(|m| m.state.is_active())
            .cloned()
            .collect()
    }

    /// Get cluster size (active members + self)
    pub async fn cluster_size(&self) -> usize {
        let members = self.members.read().await;
        members.values().filter(|m| m.state.is_active()).count() + 1
    }

    /// Get member counts by state
    pub async fn member_counts(&self) -> HashMap<NodeState, usize> {
        let members = self.members.read().await;
        let mut counts = HashMap::new();
        counts.insert(NodeState::Alive, 0);
        counts.insert(NodeState::Suspect, 0);
        counts.insert(NodeState::Dead, 0);
        counts.insert(NodeState::Left, 0);

        for member in members.values() {
            *counts.entry(member.state).or_insert(0) += 1;
        }
        counts
    }

    /// Mark member as suspect
    #[instrument(skip(self), fields(node_id = %node_id))]
    pub async fn suspect_member(&self, node_id: &str) {
        let mut members = self.members.write().await;
        if let Some(member) = members.get_mut(node_id) {
            if member.state == NodeState::Alive {
                member.state = NodeState::Suspect;
                member.state_changed_at = Instant::now();
                debug!("Node moved to suspect state");

                self.stats.suspicions.fetch_add(1, Ordering::Relaxed);
                metrics::counter!(METRIC_SUSPICIONS).increment(1);

                // Queue update for broadcast
                let incarnation = member.incarnation;
                drop(members);
                self.queue_update(QueuedMembershipUpdate::new(
                    node_id.to_string(),
                    NodeState::Suspect,
                    incarnation,
                ))
                .await;
            }
        }
    }

    /// Mark member as dead
    #[instrument(skip(self), fields(node_id = %node_id))]
    pub async fn declare_dead(&self, node_id: &str) {
        let mut members = self.members.write().await;
        if let Some(member) = members.get_mut(node_id) {
            if member.state != NodeState::Dead && member.state != NodeState::Left {
                info!("Node declared dead");
                member.state = NodeState::Dead;
                member.state_changed_at = Instant::now();

                self.stats.deaths.fetch_add(1, Ordering::Relaxed);
                metrics::counter!(METRIC_DEATHS).increment(1);

                // Queue update for broadcast
                let incarnation = member.incarnation;
                drop(members);
                self.queue_update(QueuedMembershipUpdate::new(
                    node_id.to_string(),
                    NodeState::Dead,
                    incarnation,
                ))
                .await;
                self.notify_changed();
            }
        }
    }

    /// Remove a member without publishing a SWIM transition.
    ///
    /// This is reserved for local cleanup of synthetic placeholders, such as seed aliases with
    /// temporary `_unknown_*` IDs, which are not real cluster members and should not emit dead-node
    /// signals or metrics when reconciled to a concrete node identity.
    #[instrument(skip(self), fields(node_id = %node_id))]
    pub async fn remove_member_silently(&self, node_id: &str) {
        let mut members = self.members.write().await;
        members.remove(node_id);
        drop(members);
        self.notify_changed();
    }

    /// Whether gossip about `node_id` must be ignored: a thin id is written only by the node that
    /// holds its socket, so a peer must never create, rewrite or remove one. Checked before any
    /// member lookup.
    pub(super) fn refuse_gossiped_thin(node_id: &str) -> bool {
        let thin = plexspaces_common::is_thin_node_id(node_id);
        if thin {
            // A counter and a debug line: a peer repeating the claim must not flood the log.
            metrics::counter!(METRIC_GOSSIPED_THIN_REFUSED).increment(1);
            debug!(node_id, "refused gossip about a thin node id");
        }
        thin
    }

    /// Process an incoming alive message (node proving it's alive)
    #[instrument(skip(self))]
    pub async fn process_alive(&self, node_id: &str, incarnation: u64, address: &str) {
        if Self::refuse_gossiped_thin(node_id) {
            return;
        }
        let mut members = self.members.write().await;

        if let Some(member) = members.get_mut(node_id) {
            if member.update_state(NodeState::Alive, incarnation) {
                member.address = address.to_string();
                member.record_probe_success();
                debug!("Node confirmed alive");
            }
        } else {
            // New member
            let mut member = SwimMember::new(node_id.to_string(), address.to_string());
            member.incarnation = incarnation;
            members.insert(node_id.to_string(), member);

            info!("New node joined cluster");
            self.stats.joins.fetch_add(1, Ordering::Relaxed);
            metrics::counter!(METRIC_JOINS).increment(1);
        }

        self.stats.updates_received.fetch_add(1, Ordering::Relaxed);
        metrics::counter!(METRIC_UPDATES_RECEIVED).increment(1);
    }

    /// Process suspicion message from another node
    #[instrument(skip(self))]
    pub async fn process_suspect(&self, node_id: &str, incarnation: u64) {
        // If it's about us, refute it
        if node_id == self.local_node_id {
            let new_incarnation = self.increment_incarnation();
            info!(new_incarnation, "Refuting suspicion about self");

            self.queue_update(
                QueuedMembershipUpdate::new(
                    self.local_node_id.clone(),
                    NodeState::Alive,
                    new_incarnation,
                )
                .with_address(self.local_address.clone()),
            )
            .await;

            return;
        }
        if Self::refuse_gossiped_thin(node_id) {
            return;
        }

        let mut members = self.members.write().await;
        if let Some(member) = members.get_mut(node_id) {
            member.update_state(NodeState::Suspect, incarnation);
        }

        self.stats.updates_received.fetch_add(1, Ordering::Relaxed);
        metrics::counter!(METRIC_UPDATES_RECEIVED).increment(1);
    }

    /// Select next node to probe (round-robin with randomization)
    pub async fn select_probe_target(&self) -> Option<SwimMember> {
        let members = self.members.read().await;
        let active: Vec<_> = members
            .values()
            .filter(|m| {
                m.state.is_active()
                    && m.node_id != self.local_node_id
                    // Thin nodes (WS-only) have no inbound gRPC; skip direct SWIM probes.
                    // Their liveness is tracked via WS heartbeats → NodeRegistry::send_heartbeat.
                    && m.metadata.get(super::super::SWIM_NODE_TYPE_KEY).map(|t| t.as_str())
                        != Some(super::super::SWIM_NODE_TYPE_THIN)
            })
            .collect();

        if active.is_empty() {
            return None;
        }

        // Round-robin with some randomization for fairness
        let seq = self.probe_sequence.fetch_add(1, Ordering::Relaxed);
        let idx = (seq as usize) % active.len();

        Some(active[idx].clone())
    }

    /// Select k random nodes for indirect ping (excluding target and self)
    pub async fn select_indirect_targets(&self, exclude_node_id: &str) -> Vec<SwimMember> {
        use rand::seq::SliceRandom;

        let members = self.members.read().await;
        let mut candidates: Vec<_> = members
            .values()
            .filter(|m| {
                m.state == NodeState::Alive
                    && m.node_id != self.local_node_id
                    && m.node_id != exclude_node_id
                    // Thin nodes have no inbound gRPC so they cannot relay SWIM indirect pings.
                    && m.metadata.get(super::super::SWIM_NODE_TYPE_KEY).map(|t| t.as_str()) != Some(super::super::SWIM_NODE_TYPE_THIN)
            })
            .cloned()
            .collect();

        let mut rng = rand::thread_rng();
        candidates.shuffle(&mut rng);

        candidates
            .into_iter()
            .take(self.config.indirect_ping_nodes)
            .collect()
    }

    /// Check and timeout suspects that have exceeded suspicion timeout
    pub async fn check_suspect_timeouts(&self) {
        let cluster_size = self.cluster_size().await;
        let suspicion_timeout = self.config.suspicion_timeout(cluster_size);

        let members = self.members.write().await;
        let mut to_declare_dead = Vec::new();

        for member in members.values() {
            if member.state == NodeState::Suspect
                && member.state_changed_at.elapsed() > suspicion_timeout
            {
                to_declare_dead.push(member.node_id.clone());
            }
        }

        drop(members);

        for node_id in to_declare_dead {
            self.declare_dead(&node_id).await;
        }
    }

    /// Reap dead nodes that have been dead for too long
    pub async fn reap_dead_nodes(&self) {
        let mut members = self.members.write().await;
        let before = members.len();

        members.retain(|_, member| !member.should_reap(self.config.dead_node_reap_timeout));

        let reaped = before - members.len();
        if reaped > 0 {
            info!(reaped, "Reaped dead nodes from membership");
            self.stats.reaps.fetch_add(reaped as u64, Ordering::Relaxed);
            metrics::counter!(METRIC_REAPS).increment(reaped as u64);
        }
    }
}
