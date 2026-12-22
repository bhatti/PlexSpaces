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

//! The gRPC gateway for actor messaging; actors never use gRPC directly.
//!
//! A message to `counter//counter::default@node2` is parsed for its node. A local id goes to the
//! registry and the actor's mailbox; a remote id is forwarded to that node's `ActorService` over
//! gRPC (clients cached by the `ServiceLocator`), which then routes it locally. `CreateActor` and
//! spawns always create the actor on the node that receives the call.
//!
//! ## Reply routing for ask
//!
//! Replies go through `PendingAsks`, a ULID-keyed map of oneshot channels; no actor or mailbox is
//! created per ask.
//!
//! - Local: `ask()` registers a channel under a correlation id and sends the request. The actor
//!   replies to a temporary-sender id; `dispatch_local_message` sees `is_temporary_sender()` and
//!   resolves the channel.
//! - Remote: `ask()` sees the target is on another node and calls gRPC `AskReply` inline, so the
//!   caller keeps no `PendingAsks` entry.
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
