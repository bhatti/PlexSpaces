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

//! gRPC `NodeService`: registration and discovery, health and metrics, capacity, application
//! listing and connect/disconnect. Reaches the node through the `ServiceLocator`.
//!
//! `ReleaseSpec` responses go through `plexspaces_actor::mask_release_spec`, so passwords, API
//! keys and tokens never leave the node.
//!
//! ## Layout
//! - `service`: [`NodeServiceImpl`], its constructors and shared helpers.
//! - `grpc`: the `NodeService` routing table.
//! - `registry_rpc`, `local_rpc`, `swim_rpc`, `connectivity`: the RPC handlers by concern
//!   (membership, node-local queries, SWIM, connect/disconnect and seed-node connection).
//! - `local_metrics`: the node's metrics snapshot and capacity.

mod connectivity;
mod grpc;
mod local_metrics;
mod local_rpc;
mod registry_rpc;
mod service;
mod swim_rpc;

#[cfg(test)]
pub(crate) mod tests;

pub use local_metrics::{host_memory_available_bytes, snapshot_local_node_metrics};
pub use service::NodeServiceImpl;
pub use swim_rpc::local_resource_hints;
