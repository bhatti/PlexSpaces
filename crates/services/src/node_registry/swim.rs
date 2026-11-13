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
//! ## Overview
//! Implementation of the SWIM (Scalable Weakly-consistent
//! Infection-style Process Group Membership) protocol for robust node discovery.
//!
//! ## Key Features
//! - **Direct Ping**: Primary failure detection via direct probing
//! - **Indirect Ping (Ping-Req)**: Fallback probing through intermediary nodes
//! - **Suspicion Mechanism**: Reduces false positives with suspicion timeout
//! - **Incarnation Numbers**: Handles network partitions and rejoins correctly
//! - **Piggybacking**: Efficient membership update dissemination
//! - **Anti-Entropy**: Periodic full state synchronization
//!
//! ## Performance Characteristics
//! - O(1) membership lookups via HashMap
//! - O(log n) failure detection convergence
//! - Bounded memory usage with configurable limits
//! - Lock-free metrics using atomics
//!
//! ## Observability
//! - Prometheus-compatible metrics via `metrics` crate
//! - Structured logging via `tracing`
//! - Health status reporting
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
//! - `dissemination`: piggybacked updates, anti-entropy, run state and health.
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

pub use backoff::ExponentialBackoff;
pub use config::SwimConfig;
pub use dissemination::SwimHealthStatus;
pub use member::{NodeState, SwimMember};
pub use protocol::SwimProtocol;
pub use stats::{SwimStats, SwimStatsSnapshot};
pub use update::MembershipUpdate;
