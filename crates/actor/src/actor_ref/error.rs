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

//! Error type of `ActorRef` operations.

use crate::ActorId;

/// Why a `tell` or `ask` on an `ActorRef` failed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ActorRefError {
    /// The target actor could not be found in the registry.
    #[error("Actor not found: {0}")]
    ActorNotFound(ActorId),

    /// Malformed or non-canonical actor id string before routing.
    #[error("Invalid actor ID: {0}")]
    InvalidActorId(String),

    /// Message delivery failed (e.g., mailbox closed or transport error).
    #[error("Failed to send message: {0}")]
    SendFailed(String),

    /// The mailbox is full. Callers should back off at least `retry_after_ms` (from
    /// `MailboxConfig`). Maps to gRPC RESOURCE_EXHAUSTED (code 8).
    #[error("Mailbox full (depth={depth}, capacity={capacity}, retry_after_ms={retry_after_ms})")]
    MailboxFull {
        /// Current queue depth at the time of rejection.
        depth: usize,
        /// Configured mailbox capacity.
        capacity: usize,
        /// Suggested back-off before retrying, in milliseconds.
        retry_after_ms: u64,
    },

    /// The actor has already terminated and cannot receive messages.
    #[error("Actor terminated")]
    ActorTerminated,

    /// The actor is draining its mailbox for a graceful stop (passivation, eviction, explicit
    /// stop) and no longer accepts new messages.
    ///
    /// The refused message travels back inside the error so a router that can start a fresh
    /// incarnation (the registry, for a virtual actor) delivers it there instead of dropping
    /// it; any other caller sees a failed send.
    #[error("Actor is stopping and not accepting new messages")]
    ActorStopping(Box<plexspaces_proto::common::v1::Message>),

    /// An `ask` got no reply within its timeout.
    #[error("Timeout waiting for response")]
    Timeout,

    /// Remote messaging is not supported for this operation.
    #[error("Remote messaging not implemented: {0}")]
    RemoteNotImplemented(String),

    /// Caller failed actor visibility policy (tenant/namespace).
    #[error("Actor visibility denied: {0}")]
    VisibilityDenied(String),

    /// The sender's namespace grant does not cover the target's namespace (same fixed message
    /// as `ActorRegistryError::NamespaceNotAllowed`).
    #[error("{}", plexspaces_common::NAMESPACE_NOT_ALLOWED_MESSAGE)]
    NamespaceNotAllowed,
}

/// Closed set of values `ActorRefError::reason` returns; the `reason` label of the routing
/// failure series. Producers that report failures from outside the actor runtime fold anything
/// else into `other`.
pub const ROUTING_FAILURE_REASONS: [&str; 10] = [
    "actor_not_found",
    "invalid_actor_id",
    "send_failed",
    "mailbox_full",
    "actor_terminated",
    "actor_stopping",
    "timeout",
    "remote_not_implemented",
    "visibility_denied",
    "namespace_not_allowed",
];

impl ActorRefError {
    /// Closed metric label naming the kind of failure; never carries the error text.
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::ActorNotFound(_) => "actor_not_found",
            Self::InvalidActorId(_) => "invalid_actor_id",
            Self::SendFailed(_) => "send_failed",
            Self::MailboxFull { .. } => "mailbox_full",
            Self::ActorTerminated => "actor_terminated",
            Self::ActorStopping(_) => "actor_stopping",
            Self::Timeout => "timeout",
            Self::RemoteNotImplemented(_) => "remote_not_implemented",
            Self::VisibilityDenied(_) => "visibility_denied",
            Self::NamespaceNotAllowed => "namespace_not_allowed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variant_maps_to_a_distinct_member_of_the_closed_reason_set() {
        let errors = [
            ActorRefError::ActorNotFound(ActorId::new("a", "worker", "ns", "n").unwrap()),
            ActorRefError::InvalidActorId("x".into()),
            ActorRefError::SendFailed("x".into()),
            ActorRefError::MailboxFull {
                depth: 1,
                capacity: 1,
                retry_after_ms: 1,
            },
            ActorRefError::ActorTerminated,
            ActorRefError::ActorStopping(Box::default()),
            ActorRefError::Timeout,
            ActorRefError::RemoteNotImplemented("x".into()),
            ActorRefError::VisibilityDenied("x".into()),
            ActorRefError::NamespaceNotAllowed,
        ];
        let mut reasons: Vec<&str> = errors.iter().map(ActorRefError::reason).collect();
        assert!(
            reasons.iter().all(|r| ROUTING_FAILURE_REASONS.contains(r)),
            "{reasons:?}"
        );
        reasons.sort_unstable();
        reasons.dedup();
        assert_eq!(reasons.len(), ROUTING_FAILURE_REASONS.len());
    }

    #[test]
    fn every_namespace_denial_has_the_one_fixed_text() {
        let text = plexspaces_common::NAMESPACE_NOT_ALLOWED_MESSAGE;
        assert_eq!(ActorRefError::NamespaceNotAllowed.to_string(), text);
        assert_eq!(
            crate::ActorRegistryError::NamespaceNotAllowed.to_string(),
            text
        );
        assert_eq!(
            plexspaces_common::RequestContextError::NamespaceNotAllowed.to_string(),
            text
        );
    }
}
