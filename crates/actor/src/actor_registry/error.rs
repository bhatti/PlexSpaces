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

//! Error type for registry operations and conversions from lower-level send errors.

use crate::actor_ref::ActorRefError;

/// Error types for ActorRegistry operations
#[derive(Debug, thiserror::Error)]
pub enum ActorRegistryError {
    /// Actor was not found in the registry
    #[error("Actor not found: {0}")]
    ActorNotFound(String),

    /// Failed to lookup actor location
    #[error("Lookup failed: {0}")]
    LookupFailed(String),

    /// Failed to register actor
    #[error("Registration failed: {0}")]
    RegistrationFailed(String),

    /// Failed to unregister actor
    #[error("Unregistration failed: {0}")]
    UnregistrationFailed(String),

    /// Message send failed
    #[error("Send failed: {0}")]
    SendFailed(String),

    /// Timed out waiting for reply
    #[error("Timed out waiting for reply")]
    Timeout,

    /// Required registry dependency is not configured
    #[error("Registry dependency unavailable: {0}")]
    DependencyUnavailable(String),

    /// Messaging visibility denied (reserved; local routing uses `ActorRef` errors today).
    #[error("Actor visibility denied: {0}")]
    VisibilityDenied(String),

    /// Link/monitor/unlink/demonitor rejected (namespace/tenant scope or locality).
    #[error("link/monitor denied: {0}")]
    LinkMonitorDenied(String),

    /// The tenant has too many asks in flight. Transient — caller should retry later.
    /// Maps to gRPC RESOURCE_EXHAUSTED (code 8).
    #[error("Too many asks in flight for the tenant")]
    TooManyAsksInFlight,

    /// Target actor's mailbox is full. Transient — caller should retry after `retry_after_ms`.
    /// Maps to gRPC RESOURCE_EXHAUSTED (code 8).
    #[error("Mailbox full (depth={depth}, capacity={capacity}, retry_after_ms={retry_after_ms})")]
    MailboxFull {
        /// Messages currently queued in the target mailbox.
        depth: usize,
        /// Maximum number of messages the mailbox holds.
        capacity: usize,
        /// Suggested wait before retrying, in milliseconds.
        retry_after_ms: u64,
    },
}

impl From<ActorRefError> for ActorRegistryError {
    fn from(e: ActorRefError) -> Self {
        match e {
            ActorRefError::MailboxFull {
                depth,
                capacity,
                retry_after_ms,
            } => ActorRegistryError::MailboxFull {
                depth,
                capacity,
                retry_after_ms,
            },
            ActorRefError::ActorNotFound(id) => ActorRegistryError::ActorNotFound(id.to_string()),
            ActorRefError::Timeout => ActorRegistryError::Timeout,
            ActorRefError::VisibilityDenied(m) => ActorRegistryError::VisibilityDenied(m),
            other => ActorRegistryError::SendFailed(other.to_string()),
        }
    }
}

/// Convert a boxed `MessageSender::tell` error into `ActorRegistryError`.
///
/// Tries to downcast to `ActorRefError` first so `MailboxFull` structure is
/// preserved. Falls back to `SendFailed` for any other boxed error type.
pub(super) fn box_err_to_registry(
    e: Box<dyn std::error::Error + Send + Sync>,
) -> ActorRegistryError {
    match e.downcast::<ActorRefError>() {
        Ok(ref_err) => ActorRegistryError::from(*ref_err),
        Err(other) => ActorRegistryError::SendFailed(other.to_string()),
    }
}
