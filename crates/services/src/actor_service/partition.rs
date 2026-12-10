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

//! Partition strategies for ShardGroup routing and the ShardGroup operations built on them
//!
//! ## Purpose
//! Implements partitioning strategies for routing messages to shards in a ShardGroup.
//! Inspired by NSDI'22 Data-Parallel Actors paper.
//!
//! ## Strategies
//! - **Hash**: Simple hash-based partitioning (uniform distribution)
//! - **ConsistentHash**: Consistent hashing with virtual nodes (minimal rebalancing)
//! - **Range**: Range-based partitioning (ordered keys)
//!
//! ## Files
//! - `strategies`: the pure key-to-shard functions
//! - `key`: the tenant/namespace-scoped registry key and group lookup
//! - `create`: shard placement and spawning
//! - `bulk_update`: keyed updates routed to their shards
//! - `parallel`: the per-shard fan-out the group operations share
//! - `scatter`: map and scatter-gather
//! - `collective`: broadcast, reduce, all-reduce and barrier

mod bulk_update;
pub(super) mod collective;
pub(super) mod create;
mod key;
mod parallel;
mod scatter;
mod strategies;

pub use key::ShardGroupKey;
pub(super) use key::is_stopping;
pub use strategies::calculate_shard_id;
