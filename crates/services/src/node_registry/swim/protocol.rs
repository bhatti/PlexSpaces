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

use super::super::config::UNKNOWN_NODE_ID_PREFIX;
use super::config::SwimRuntimeConfig;
use super::member::{NodeState, SwimMember};
use super::metric_keys::*;
use super::stats::SwimStats;
use super::update::QueuedMembershipUpdate;
use crate::node_address::canonical_node_address_key;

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
    /// Protocol running flag
    pub(super) running: AtomicBool,
    /// Statistics (lock-free atomics)
    pub(super) stats: Arc<SwimStats>,
    /// Bumped when a peer is reconciled into view, declared dead or removed. Design decision: a
    /// `watch` counter (not an event stream) because a waiter only needs "something changed,
    /// look again", and it never queues or lags. Rejected: polling on a timer, which makes
    /// tests and callers either slow or flaky.
    pub(super) changes: watch::Sender<u64>,
    /// Tells the event bus when a peer is reconciled by a direct probe or declared dead. Set once
    /// at node start; gossip never publishes (decision D10: gossip-learned liveness is the least
    /// reliable signal, and the retry backoff remains the fallback).
    reachability: std::sync::OnceLock<plexspaces_common::reachability::ReachabilitySink>,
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
            running: AtomicBool::new(false),
            stats: Arc::new(SwimStats::new()),
            changes: watch::channel(0).0,
            reachability: std::sync::OnceLock::new(),
        }
    }

    /// Publish peer (un)reachability through `sink` from now on. Only the first call takes effect.
    pub fn set_reachability(&self, sink: plexspaces_common::reachability::ReachabilitySink) {
        let _ = self.reachability.set(sink);
    }

    /// Reports that this node's own probe was answered by `node_id`. Call only on a transition
    /// (the peer was unknown or not alive), never once per probe.
    pub(crate) fn publish_probe_reachable(&self, node_id: &str) {
        if let Some(sink) = self.reachability.get() {
            sink.reachable(
                node_id,
                plexspaces_proto::events::v1::NodeReachableSource::NodeReachableSourceSwimProbe,
            );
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
                should_queue_update = true;
                update_data = Some(self.insert_new_member(&mut members, member));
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

    /// Inserts a member this table does not have yet and returns what to announce about it.
    fn insert_new_member(
        &self,
        members: &mut HashMap<String, SwimMember>,
        member: SwimMember,
    ) -> (String, NodeState, u64, String) {
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!(
                node_id = %member.node_id,
                address = %member.address,
                "New member joined"
            );
        }
        self.stats.joins.fetch_add(1, Ordering::Relaxed);
        metrics::counter!(METRIC_JOINS).increment(1);
        let announced = (
            member.node_id.clone(),
            member.state,
            member.incarnation,
            member.address.clone(),
        );
        members.insert(member.node_id.clone(), member);
        announced
    }

    /// Adds `target` as a probe target unless an active member already has its canonical
    /// address; `false` when one has. The check and the insert share one write lock, so two
    /// concurrent calls for one address leave one target.
    pub async fn add_probe_target(&self, target: SwimMember) -> bool {
        let announced = {
            let mut members = self.members.write().await;
            let address_key = canonical_node_address_key(&target.address);
            if members.values().any(|member| {
                member.state.is_active() && canonical_node_address_key(&member.address) == address_key
            }) {
                return false;
            }
            let announced = self.insert_new_member(&mut members, target);
            metrics::gauge!(METRIC_MEMBERS_TOTAL).set(members.len() as f64);
            announced
        };
        let (node_id, state, incarnation, address) = announced;
        self.queue_update(QueuedMembershipUpdate::new(node_id, state, incarnation).with_address(address))
            .await;
        true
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
                // Outside the members guard (dropped above): the sink never blocks anyway.
                if let Some(sink) = self.reachability.get() {
                    sink.unreachable(node_id);
                }
            }
        }
    }

    /// Marks a member as having left on purpose (it was unregistered or disconnected, as opposed
    /// to failing): it is no longer probed and reads as not active. A direct answer from it
    /// later ([`Self::confirm_probe_success`], after the node is connected to again) revives it.
    #[instrument(skip(self), fields(node_id = %node_id))]
    pub async fn leave_member(&self, node_id: &str) {
        let incarnation = {
            let mut members = self.members.write().await;
            let Some(member) = members.get_mut(node_id) else {
                return;
            };
            if member.state == NodeState::Left {
                return;
            }
            member.state = NodeState::Left;
            member.state_changed_at = Instant::now();
            member.incarnation
        };
        info!("Node left");
        self.queue_update(QueuedMembershipUpdate::new(
            node_id.to_string(),
            NodeState::Left,
            incarnation,
        ))
        .await;
        self.notify_changed();
        if let Some(sink) = self.reachability.get() {
            sink.unreachable(node_id);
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

    /// The members to probe now: every one whose next probe is due, the longest waiting first.
    ///
    /// All due members are probed in the same period (not one per period as in the SWIM paper),
    /// because each answer also refreshes the peer's registration and a registration is stale
    /// after a few heartbeat intervals: with one probe per period a cluster of more than
    /// `heartbeat window / period` peers could not keep its registrations fresh. The load stays
    /// bounded, since a member becomes due once per probe interval.
    ///
    /// Every member except this node and thin nodes (WS-only, no inbound gRPC; their liveness is
    /// tracked through their WS heartbeat in `NodeRegistry::send_heartbeat`) is a candidate in
    /// every state but `Left`, a dead one included: it is probed at the backoff cap rate, so a
    /// node that restarts is found again (see [`Self::record_probe_failure`]). A member that
    /// left on purpose ([`Self::leave_member`]) is not probed.
    pub async fn due_probe_targets(&self) -> Vec<SwimMember> {
        let now = Instant::now();
        let members = self.members.read().await;
        let mut due: Vec<SwimMember> = members
            .values()
            .filter(|m| {
                m.node_id != self.local_node_id
                    && m.state != NodeState::Left
                    && m.next_probe_at <= now
                    && m.metadata.get(super::super::SWIM_NODE_TYPE_KEY).map(|t| t.as_str())
                        != Some(super::super::SWIM_NODE_TYPE_THIN)
            })
            .cloned()
            .collect();
        due.sort_by_key(|m| m.next_probe_at);
        due
    }

    /// Records that a probe of `member` was answered: it is alive again whatever it was
    /// (a direct answer is first-hand evidence, and peers do not report incarnations, so no
    /// higher incarnation would ever lift a suspect or dead member), its failures are cleared
    /// and its next probe is due after the probe interval. A member not yet known is added.
    ///
    /// `observed_since` is when the state the probe started from began (the probed member's
    /// `state_changed_at`). A member that left on purpose while the probe was in flight (its
    /// state changed after that) stays left and the answer is dropped, so an unregister is not
    /// undone by a probe that was already on the wire; a member that left before the probe
    /// started (the node was connected to again) is revived. Returns whether the answer was
    /// applied; the caller must not record it elsewhere when it was not.
    pub(crate) async fn confirm_probe_success(
        &self,
        mut member: SwimMember,
        observed_since: Instant,
    ) -> bool {
        let now = Instant::now();
        let next_probe_at = now + self.config.next_probe_delay(0);
        let revived = {
            let mut members = self.members.write().await;
            let Some(known) = members.get_mut(&member.node_id) else {
                drop(members);
                member.next_probe_at = next_probe_at;
                self.upsert_member(member).await;
                return true;
            };
            if known.state == NodeState::Left && known.state_changed_at > observed_since {
                return false;
            }
            // Merged, not replaced: a probe knows only the cluster label, and the member keeps
            // what its registration gave it (including the thin-node marker).
            known.metadata.extend(member.metadata);
            known.failed_probes = 0;
            known.last_probe_success = Some(now);
            known.next_probe_at = next_probe_at;
            let was_alive = known.state == NodeState::Alive;
            if !was_alive {
                known.state = NodeState::Alive;
                known.state_changed_at = now;
            }
            (!was_alive).then_some(known.incarnation)
        };
        if let Some(incarnation) = revived {
            info!(node_id = %member.node_id, "Member answered a probe and is alive again");
            self.queue_update(QueuedMembershipUpdate::new(
                member.node_id.clone(),
                NodeState::Alive,
                incarnation,
            ))
            .await;
        }
        true
    }

    /// Applies a registration of a known member: it is probed at the registered `address` (a
    /// node that restarts under another address is not probed at the old one), and one that left
    /// or was dead is alive again and due now (the registration is the caller's decision to talk
    /// to it; a probe finds out whether it answers). Any other state keeps its schedule.
    pub(crate) async fn reactivate_member(&self, node_id: &str, address: &str) {
        let incarnation = {
            let mut members = self.members.write().await;
            let Some(member) = members.get_mut(node_id) else {
                return;
            };
            let moved = !address.is_empty() && member.address != address;
            if moved {
                member.address = address.to_string();
                member.failed_probes = 0;
                member.next_probe_at = Instant::now();
            }
            if !matches!(member.state, NodeState::Left | NodeState::Dead) {
                return;
            }
            member.state = NodeState::Alive;
            member.state_changed_at = Instant::now();
            member.failed_probes = 0;
            member.next_probe_at = Instant::now();
            member.incarnation
        };
        self.queue_update(QueuedMembershipUpdate::new(
            node_id.to_string(),
            NodeState::Alive,
            incarnation,
        ))
        .await;
        self.notify_changed();
    }

    /// Records that a probe of `node_id` went unanswered.
    ///
    /// A member that is still alive or suspect is probed again within a protocol period (a
    /// jittered one): suspicion is only worth anything if the member gets the chance to answer
    /// before the suspicion timeout declares it dead, and that timeout is shorter than the
    /// backoff. Once it is dead the wait before the next probe grows with the failures in a row,
    /// with jitter, up to the backoff cap. An unknown member is ignored (it was removed meanwhile).
    pub(crate) async fn record_probe_failure(&self, node_id: &str) {
        let mut members = self.members.write().await;
        if let Some(member) = members.get_mut(node_id) {
            member.record_probe_failure();
            let delay = match member.state {
                NodeState::Alive | NodeState::Suspect => {
                    SwimRuntimeConfig::jittered(self.config.protocol_period)
                }
                NodeState::Dead | NodeState::Left => {
                    self.config.next_probe_delay(member.failed_probes)
                }
            };
            member.next_probe_at = Instant::now() + delay;
        }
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

        // A placeholder is an address from a seed list, not a node that died: it stays and keeps
        // being probed at the backoff cap rate until its node answers.
        members.retain(|node_id, member| {
            node_id.starts_with(UNKNOWN_NODE_ID_PREFIX)
                || !member.should_reap(self.config.dead_node_reap_timeout)
        });

        let reaped = before - members.len();
        if reaped > 0 {
            info!(reaped, "Reaped dead nodes from membership");
            self.stats.reaps.fetch_add(reaped as u64, Ordering::Relaxed);
            metrics::counter!(METRIC_REAPS).increment(reaped as u64);
        }
    }
}
