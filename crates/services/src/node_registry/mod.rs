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

//! NodeRegistry - Robust Node Discovery with SWIM Protocol
//!
//! ## Overview
//! NodeRegistry provides reliable node discovery using a combination of:
//! - **SWIM Protocol**: Scalable failure detection without shared database
//! - **TTL Cache**: Efficient local caching with configurable expiration
//! - **DB Fallback**: Optional persistence with exponential backoff + jitter
//!
//! ## Design Principles
//! - **Composition**: Wraps ObjectRegistry, uses SWIM protocol
//! - **Resilient**: Exponential backoff with decorrelated jitter for DB operations
//! - **Scalable**: SWIM provides O(log n) convergence for membership changes
//! - **Robust**: Works reliably with or without shared database
//!
//! ## Layout
//! - `registry`, `config`: the [`NodeRegistry`] type and its configuration.
//! - `trait_impl`: the `NodeRegistryTrait` routing table over `lookup` (reads) and `lifecycle`
//!   (register, unregister, heartbeat, gossip start/stop).
//! - `ownership`: which node ids a context may register, heartbeat or unregister, and the id
//!   of a thin node.
//! - `cache`, `persistence`, `conversions`: the TTL cache, the ObjectRegistry I/O and the
//!   conversions between the node views.
//! - `probing`: the SWIM protocol loop, probes and reconciliation of probed identities.
//! - `swim`: the SWIM protocol itself.

pub mod swim;

mod cache;
mod config;
mod conversions;
mod lifecycle;
mod lookup;
mod ownership;
mod persistence;
mod probing;
mod registry;
mod trait_impl;

#[cfg(test)]
mod tests;

pub use config::NodeRegistryConfig;
pub use lookup::list_registered_nodes;
pub use ownership::{
    is_thin_node_id, thin_node_address, thin_node_id, THIN_NODE_ID_PREFIX,
};
pub use registry::NodeRegistry;
pub use swim::{ExponentialBackoff, NodeState, SwimConfig, SwimMember, SwimProtocol};

pub(crate) use config::{SWIM_NODE_TYPE_KEY, SWIM_NODE_TYPE_THIN};
pub(crate) use ownership::context_owns_node;
