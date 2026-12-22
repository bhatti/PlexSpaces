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

//! The error type returned by every fallible [`super::Node`] operation.

use super::types::NodeId;
use plexspaces_actor::ActorId;

/// Node errors
#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    /// Actor already registered on this node
    #[error("Actor already registered: {0:?}")]
    ActorAlreadyRegistered(ActorId),

    /// Actor not found on this node
    #[error("Actor not found: {0}")]
    ActorNotFound(String),

    /// Remote node not found in registry
    #[error("Node not found: {0:?}")]
    NodeNotFound(NodeId),

    /// Remote node not connected
    #[error("Node not connected: {0:?}")]
    NodeNotConnected(NodeId),

    /// Already connected to remote node
    #[error("Already connected to node: {0:?}")]
    AlreadyConnected(NodeId),

    /// Message delivery failed
    #[error("Delivery failed: {0}")]
    DeliveryFailed(String),

    /// Actor registration failed
    #[error("Actor registration failed: {0:?} - {1}")]
    ActorRegistrationFailed(ActorId, String),

    /// TupleSpace operation failed
    #[error("TupleSpace error: {0}")]
    TupleSpaceError(String),

    /// Network operation failed
    #[error("Network error: {0}")]
    NetworkError(String),

    /// Actor failed to start
    #[error("Actor {0} failed to start: {1}")]
    ActorStartFailed(ActorId, String),

    /// Actor spawn failed
    #[error("Actor spawn failed: {0}")]
    ActorSpawnFailed(String),

    /// ActorRef creation failed
    #[error("ActorRef creation failed for {0}: {1}")]
    ActorRefCreationFailed(ActorId, String),

    /// gRPC server error
    #[error("gRPC error: {0}")]
    GrpcError(String),

    /// The node will not become ready: its startup failed, ended, or a shutdown began first
    #[error("Node not ready: {0}")]
    NotReady(String),

    /// Configuration error
    #[error("Config error: {0}")]
    ConfigError(String),

    /// A required service could not be created while the node initialized
    #[error("Service initialization failed: {0}")]
    ServiceInit(#[from] plexspaces_actor::ServiceInitError),

    /// Invalid argument
    #[error("Invalid argument: {0}")]
    InvalidArgument(String),

    /// ObjectRegistry operation failed
    #[error("ObjectRegistry error: {0}")]
    ObjectRegistryError(String),

    /// The registry serves the maximum number of lifecycle subscriptions
    #[error("Lifecycle subscription refused: {0}")]
    TooManyLifecycleSubscribers(String),

    /// Actor mailbox is full (backpressure)
    #[error("Mailbox full: depth={depth}, capacity={capacity}, retry_after_ms={retry_after_ms}")]
    MailboxFull {
        /// Current mailbox depth
        depth: usize,
        /// Mailbox capacity
        capacity: usize,
        /// Suggested retry delay in milliseconds
        retry_after_ms: u64,
    },
}
