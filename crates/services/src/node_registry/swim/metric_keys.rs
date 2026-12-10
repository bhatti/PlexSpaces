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

//! Metric names of the SWIM protocol, centralized so the recorders and the stats report agree.

/// Metric: Total members in cluster
pub(super) const METRIC_MEMBERS_TOTAL: &str = "plexspaces_swim_members_total";
/// Metric: Direct pings sent
pub(super) const METRIC_DIRECT_PINGS: &str = "plexspaces_swim_direct_pings_total";
/// Metric: Direct ping successes
pub(super) const METRIC_DIRECT_PING_SUCCESS: &str = "plexspaces_swim_direct_ping_success_total";
/// Metric: Direct ping failures
pub(super) const METRIC_DIRECT_PING_FAILED: &str = "plexspaces_swim_direct_ping_failed_total";
/// Metric: Indirect pings sent
pub(super) const METRIC_INDIRECT_PINGS: &str = "plexspaces_swim_indirect_pings_total";
/// Metric: Indirect ping successes
pub(super) const METRIC_INDIRECT_PING_SUCCESS: &str = "plexspaces_swim_indirect_ping_success_total";
/// Metric: Indirect ping failures
pub(super) const METRIC_INDIRECT_PING_FAILED: &str = "plexspaces_swim_indirect_ping_failed_total";
/// Metric: Suspicions raised
pub(super) const METRIC_SUSPICIONS: &str = "plexspaces_swim_suspicions_total";
/// Metric: Nodes declared dead
pub(super) const METRIC_DEATHS: &str = "plexspaces_swim_deaths_total";
/// Metric: Nodes that joined
pub(super) const METRIC_JOINS: &str = "plexspaces_swim_joins_total";
/// Metric: Nodes that left
pub(super) const METRIC_LEAVES: &str = "plexspaces_swim_leaves_total";
/// Metric: Nodes reaped (removed after dead timeout)
pub(super) const METRIC_REAPS: &str = "plexspaces_swim_reaps_total";
/// Metric: Incarnation refutations
pub(super) const METRIC_REFUTATIONS: &str = "plexspaces_swim_refutations_total";
/// Metric: Membership updates broadcast
pub(super) const METRIC_UPDATES_BROADCAST: &str = "plexspaces_swim_updates_broadcast_total";
/// Metric: Membership updates received
pub(super) const METRIC_UPDATES_RECEIVED: &str = "plexspaces_swim_updates_received_total";
/// Metric: Protocol round duration
pub(super) const METRIC_ROUND_DURATION: &str = "plexspaces_swim_round_duration_seconds";
/// Metric: Probe latency histogram
pub(super) const METRIC_PROBE_LATENCY: &str = "plexspaces_swim_probe_latency_seconds";
/// Metric: Gossip about a thin node id that was ignored
pub(super) const METRIC_GOSSIPED_THIN_REFUSED: &str =
    "plexspaces_swim_gossiped_thin_refused_total";
/// Metric: Ping responses whose identity claim was refused (recorded by the prober)
pub(in crate::node_registry) const METRIC_PEER_IDENTITY_REJECTED: &str =
    "plexspaces_swim_peer_identity_rejected_total";
