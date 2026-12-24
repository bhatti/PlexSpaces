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

//! The node's outbox: durable, flow-controlled delivery of messages to other nodes.
//!
//! # Purpose
//! A sender that cannot deliver now (the destination node is down, or its mailbox is full) hands
//! the message to the outbox instead of retrying in process: the message is stored durably, and a
//! node-owned relay delivers it with backoff, sooner when the destination is seen reachable again.
//!
//! # Architecture Context
//! The trait lives here so `plexspaces-actor` (`tell_reliable`) and the WASM host can depend on
//! it while the implementation lives in `plexspaces-channel`. One outbox channel per destination
//! node and scope (`outbox/<node_id>`); the database is the queue and the source of truth, and
//! in-process wake-ups (the event bus) only cut latency.
//!
//! # Delivery contract
//! **At least once.** A claim can lapse while a delivery is in flight and another relay can then
//! deliver the same message again, so receivers that cannot tolerate a repeat deduplicate on the
//! message's idempotency key.

use std::time::Duration;

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::outbox::v1::{OutboxServiceErrorCode, OutboxStatus};

use crate::RequestContext;

/// Why an outbox call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutboxServiceError {
    /// `runtime.outbox` is not enabled on this node.
    #[error("the outbox is not enabled on this node")]
    Disabled,
    /// The destination node id is empty or not addressable.
    #[error("invalid destination node id: {0}")]
    UnknownDestination(String),
    /// The message exceeds the channel limit.
    #[error("message too large for the outbox")]
    PayloadTooLarge,
    /// The request scope (tenant) is missing or invalid.
    #[error("invalid scope: {0}")]
    ScopeInvalid(String),
    /// The storage backend failed (detail is logged where it happened).
    #[error("outbox backend error: {0}")]
    Backend(String),
}

impl OutboxServiceError {
    /// The proto code of this error.
    pub fn code(&self) -> OutboxServiceErrorCode {
        match self {
            Self::Disabled => OutboxServiceErrorCode::OutboxServiceErrorCodeDisabled,
            Self::UnknownDestination(_) => {
                OutboxServiceErrorCode::OutboxServiceErrorCodeUnknownDestination
            }
            Self::PayloadTooLarge => OutboxServiceErrorCode::OutboxServiceErrorCodePayloadTooLarge,
            Self::ScopeInvalid(_) => OutboxServiceErrorCode::OutboxServiceErrorCodeScopeInvalid,
            Self::Backend(_) => OutboxServiceErrorCode::OutboxServiceErrorCodeBackend,
        }
    }
}

/// The node outbox: durable store-and-forward to another node.
#[async_trait]
pub trait OutboxService: Send + Sync {
    /// Durably enqueue `message` for `destination_node_id` in the caller's scope and wake the
    /// relay. Returns the stored message id.
    ///
    /// Never fails because of a relay limit: this is `tell_reliable`'s last resort, so it must
    /// accept the message even when no relay is running for the destination (the periodic sweep
    /// then delivers it).
    async fn enqueue(
        &self,
        ctx: &RequestContext,
        destination_node_id: &str,
        message: Message,
    ) -> Result<String, OutboxServiceError>;

    /// Make every unclaimed, deferred message for `destination_node_id` deliverable now, in every
    /// scope this node is relaying for it. Returns how many messages were moved. Used when a node
    /// is observed reachable again.
    async fn expedite(&self, destination_node_id: &str) -> Result<u64, OutboxServiceError>;

    /// [`expedite`](Self::expedite) for every destination: the route to all of them just came
    /// back, as when a worker's one session to its leader is re-established.
    async fn expedite_all(&self) -> Result<u64, OutboxServiceError>;

    /// Messages stored for `destination_node_id` in the caller's tenant and namespace that are
    /// not delivered yet (including ones a relay has claimed); 0 for a destination with nothing stored.
    async fn backlog(
        &self,
        ctx: &RequestContext,
        destination_node_id: &str,
    ) -> Result<u64, OutboxServiceError>;

    /// The relay's state in the caller's scope.
    async fn status(&self, ctx: &RequestContext) -> Result<OutboxStatus, OutboxServiceError>;

    /// Stop every destination relay, letting in-flight batches settle within `timeout`. A later
    /// `enqueue` is refused.
    async fn shutdown(&self, timeout: Duration);
}
