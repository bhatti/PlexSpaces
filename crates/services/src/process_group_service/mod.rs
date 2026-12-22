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

//! Distributed process groups with Erlang pg/pg2 semantics: named groups, an actor may join a group
//! several times (`join_count`), actors subscribe to topics within a group, and queries are fast and
//! local or cluster-wide.
//!
//! State lives in the `ObjectRegistry` as `OBJECT_TYPE_PROCESS_GROUP`, with a per-node cache of local
//! memberships. Keys: group `{tenant}:{namespace}:pg:{group_name}`, membership
//! `{tenant}:{namespace}:pg:{group_name}:member:{actor_id}@{node_id}`. gRPC requests take the tenant
//! from the verified request context, like `ActorService`.
//!
//! ## Layout
//! - `state`: [`ProcessGroupServiceImpl`], the local membership cache and registry key formats.
//! - `service`: the in-process `ProcessGroupService` implementation.
//! - `grpc`: [`ProcessGroupServiceGrpc`], the remote surface.

#![warn(missing_docs)]
#![warn(clippy::all)]

mod grpc;
mod service;
mod state;

#[cfg(test)]
mod tests;

pub use grpc::ProcessGroupServiceGrpc;
/// Re-export the server type for convenience
pub use plexspaces_proto::processgroups::v1::process_group_service_server::ProcessGroupServiceServer as ProcessGroupServiceGrpcServer;
pub use state::ProcessGroupServiceImpl;
