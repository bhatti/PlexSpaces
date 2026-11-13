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

//! ProcessGroupService - Erlang pg/pg2-Inspired Distributed Pub/Sub
//!
//! ## Design Principle
//!
//! This module provides two implementations:
//! 1. **ProcessGroupServiceImpl** - Core trait implementation for ActorContext access
//! 2. **ProcessGroupServiceGrpc** - gRPC service implementation for remote access
//!
//! ### Industry Standard (Erlang pg/pg2)
//!
//! Process groups follow Erlang pg/pg2 semantics:
//! - **Named Groups**: Actors join named groups for coordination
//! - **Multiple Joins**: Actor can join same group multiple times (join_count tracked)
//! - **Local vs Global**: Fast local queries, distributed global queries
//! - **Topic Filtering**: Actors subscribe to topics within groups
//!
//! ### State Management
//!
//! Uses ObjectRegistry with OBJECT_TYPE_PROCESS_GROUP:
//! - Each node maintains local membership view
//! - ObjectRegistry provides distributed coordination
//! - Local operations are fast (no network)
//! - Global operations use ObjectRegistry discovery
//!
//! ### Key Format in ObjectRegistry
//!
//! - Group metadata: `{tenant}:{namespace}:pg:{group_name}`
//! - Membership: `{tenant}:{namespace}:pg:{group_name}:member:{actor_id}@{node_id}`
//!
//! ### Authentication & Multi-Tenancy
//!
//! For gRPC requests, tenant_id is extracted from auth token (x-tenant-id header)
//! using `request_context_from_grpc_request` - consistent with ActorService pattern.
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
pub use plexspaces_proto::processgroups::v1::process_group_service_server::{
    ProcessGroupServiceServer as ProcessGroupServiceGrpcServer,
};
pub use state::ProcessGroupServiceImpl;
