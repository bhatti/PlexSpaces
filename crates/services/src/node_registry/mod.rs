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
//! `NodeRegistry` discovers peer nodes from three sources: SWIM probing (failure detection
//! with no shared database), a local TTL cache, and optional persistence in the
//! `ObjectRegistry` with exponential backoff plus decorrelated jitter on database errors.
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

pub use config::NodeRegistryRuntimeConfig;
pub use registry::NodeRegistry;
pub use swim::{ExponentialBackoff, NodeState, SwimMember, SwimProtocol, SwimRuntimeConfig};

pub(crate) use config::{SWIM_NODE_TYPE_KEY, SWIM_NODE_TYPE_THIN};
pub(crate) use ownership::context_owns_node;
