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

//! SWIM Protocol Implementation
//!
//! SWIM (Scalable Weakly-consistent Infection-style Process Group Membership) for node
//! discovery:
//! - Direct ping first, then indirect ping through other members (ping-req).
//! - A suspicion timeout before a node is declared dead, to cut false positives.
//! - Incarnation numbers, so a node can refute a stale suspicion after a partition or rejoin.
//! - Membership updates piggyback on probes.
//!
//! ## References
//! - SWIM: Scalable Weakly-consistent Infection-style Process Group Membership Protocol
//!   (Das, Gupta, Motivala - 2002)
//! - Lifeguard: Local Health Awareness for More Accurate Failure Detection
//!   (Hashimoto - 2017, used in HashiCorp Serf/Consul)
//!
//! ## Layout
//! - `member`: [`NodeState`] and [`SwimMember`] (incarnation-based state resolution).
//! - `protocol`: [`SwimProtocol`], the member table and its state transitions.
//! - `dissemination`: piggybacked updates, run state and health.
//! - `update`, `config`, `stats`, `backoff`, `metric_keys`: the supporting types.

mod backoff;
mod config;
mod dissemination;
mod member;
mod metric_keys;
mod protocol;
mod stats;
mod update;

#[cfg(test)]
mod tests;

pub(super) use metric_keys::METRIC_PEER_IDENTITY_REJECTED;

pub use backoff::ExponentialBackoff;
pub use config::SwimRuntimeConfig;
pub use dissemination::SwimHealthStatus;
pub use member::{NodeState, SwimMember};
pub use protocol::SwimProtocol;
pub use stats::{SwimStats, SwimStatsSnapshot};
pub use update::QueuedMembershipUpdate;
