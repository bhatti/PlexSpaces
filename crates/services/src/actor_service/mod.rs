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

//! ActorService - gRPC Gateway for Distributed Actor Messaging
//!
//! ## Design Principle (Erlang-Inspired)
//!
//! ActorService is the **ONLY** gRPC entry point for actor messaging. It acts as a gateway
//! that routes messages to local or remote actors based on canonical actor IDs.
//!
//! ### Key Responsibilities
//!
//! 1. **Parse canonical actor IDs** to determine routing (local vs remote)
//! 2. **Local routing**: Lookup actor in registry, deliver to local mailbox
//! 3. **Remote routing**: Forward to remote node's ActorService via gRPC (using ServiceLocator for client caching)
//! 4. **Keep actors lightweight**: Actors never directly use gRPC
//! 5. **Local-only actor creation**: CreateActor and spawn_actor ALWAYS create actors locally on the node where called
//!
//! ### Message Flow
//!
//! ```text
//! Client -> ActorService.SendMessage("counter//counter::default@node2", msg)
//!   |
//!   +--> Parse: name="counter", actor_type="counter", namespace="default", node_id="node2"
//!   |
//!   +--> If node2 == local_node_id:
//!   |      -> Registry.lookup("counter//counter::default@node2") -> ActorRef
//!   |      -> ActorRef.tell(msg) -> Direct mailbox delivery
//!   |
//!   +--> If node2 != local_node_id:
//!          -> Registry.get_node_address("node2") -> "remote_host:8001"
//!          -> gRPC client.SendMessage("remote_host:8001", msg)
//!          -> Remote node's ActorService receives
//!          -> Remote node routes locally
//! ```
//!
//! ## Features
//!
//! - **SendMessage**: Fire-and-forget (Erlang cast) or request-reply (Erlang call)
//! - **StreamMessages**: Bidirectional streaming for high-throughput
//! - **Location transparency**: Same API for local and remote actors
//! - **Full observability**: Metrics for all operations
//!
//! ## Reply Routing in Ask Pattern
//!
//! Replies are routed via `PendingAsks` — a ULID-keyed DashMap of oneshot channels.
//! No temporary actor object or mailbox is created per ask.
//!
//! ### Local ask() flow
//! ```text
//! 1. ask() registers a oneshot channel in PendingAsks keyed by ULID correlation_id.
//! 2. Request dispatched to target actor's mailbox.
//! 3. Actor calls ctx.send_reply(); reply addressed to temporary-sender ActorId.
//! 4. dispatch_local_message intercepts: ActorId::is_temporary_sender() == true.
//! 5. PendingAsks::resolve(correlation_id, reply) fires the oneshot channel.
//! 6. ask() rx.await returns the reply.
//! ```
//!
//! ### Remote ask() flow
//! ```text
//! 1. ask() detects remote node (ActorId::is_on_node() == false).
//! 2. Delegates directly to gRPC AskReply — no PendingAsks entry created.
//! 3. gRPC transport handles request-reply inline.
//! ```
//!
//! ## Example Usage
//!
//! ```rust,ignore
//! use plexspaces_actor_service::ActorServiceImpl;
//! use plexspaces_actor::object_registry::ObjectRegistryImpl;
//! use plexspaces_keyvalue::sql::SqlKVStore;
//!
//! // Create ActorService with object registry
//! let kv = Arc::new(SqlKVStore::new_sqlite("sqlite::memory:").await?);
//! let object_registry = Arc::new(ObjectRegistryImpl::new(kv));
//! let service_locator = Arc::new(ServiceLocator::new());
//! // Register ActorRegistry (with PendingAsks) in service_locator first
//! let actor_service = ActorServiceImpl::new(service_locator, "node1".to_string());
//!
//! // Start gRPC server
//! let addr = "0.0.0.0:8000".parse()?;
//! tonic::transport::Server::builder()
//!     .add_service(ActorServiceServer::new(actor_service))
//!     .serve(addr)
//!     .await?;
//! ```
//!
//! ## Layout
//!
//! - `service`: [`ActorServiceImpl`] and the request helpers its handlers share.
//! - `grpc`: the `ActorService` routing table; `wrapper`: the newtype tonic owns a clone of.
//! - `messaging`, `lifecycle`, `links`, `actor_states`, `shard_group_rpc`: the RPC handlers.
//! - `routing`, `activation`, `supervision`, `partition`: local/remote routing, activation,
//!   the in-process `ActorService` trait and shard-group placement.

#![warn(missing_docs)]
#![warn(clippy::all)]
// Why: handlers return tonic::Status, which is large and is the error type tonic's service trait requires.
#![allow(clippy::result_large_err)]

mod activation;
mod actor_states;
mod grpc;
mod lifecycle;
mod links;
mod messaging;
pub mod partition;
mod routing;
mod service;
mod shard_group_rpc;
mod supervision;
mod wrapper;

#[cfg(test)]
mod tests;

pub use service::ActorServiceImpl;
pub use wrapper::ActorServiceWrapper;

/// The scope value a spawn uses: the spec's when it names one, else the caller's.
///
/// Only the namespace may legitimately differ from the caller's. A tenant the spec names is
/// still passed on (not overwritten with the caller's) so the factory can refuse a different
/// one rather than the service silently ignoring it.
fn effective_or(spec_value: &str, ctx_value: &str) -> String {
    if spec_value.is_empty() {
        ctx_value.to_string()
    } else {
        spec_value.to_string()
    }
}

#[cfg(test)]
mod effective_or_tests {
    use super::effective_or;

    #[test]
    fn spec_value_wins_unless_empty() {
        assert_eq!(effective_or("spec", "ctx"), "spec");
        assert_eq!(effective_or("", "ctx"), "ctx");
        assert_eq!(effective_or("", ""), "");
    }
}
