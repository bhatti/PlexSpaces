// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Errors returned by mailbox operations.
//!
//! The wire-level classification of mailbox failures is the proto enum
//! `plexspaces.mailbox.v1.MailboxError` (see `proto/plexspaces/v1/mailbox/mailbox.proto`); the
//! gRPC layer maps it to status codes. The Rust error below carries the structured detail the
//! proto enum cannot (queue depth, capacity, retry hint), and [`MailboxError::code`] projects it
//! onto the proto classification. There is deliberately no reverse conversion: a bare proto code
//! carries no depth or capacity, so reconstructing a `MailboxError` from it would fabricate data.

use plexspaces_proto::mailbox::v1::MailboxError as MailboxErrorProto;

/// Mailbox operation errors.
#[derive(Debug, thiserror::Error)]
pub enum MailboxError {
    /// Mailbox has reached capacity and cannot accept more messages.
    ///
    /// This is **transient**: the caller should retry after `retry_after_ms` milliseconds.
    /// Maps to gRPC `RESOURCE_EXHAUSTED` (code 8).
    #[error(
        "Mailbox is full (capacity={capacity}, depth={depth}); retry after {retry_after_ms}ms"
    )]
    Full {
        /// Current queue depth at time of error.
        depth: usize,
        /// Configured maximum capacity.
        capacity: usize,
        /// Suggested back-off in milliseconds before retrying.
        retry_after_ms: u64,
    },

    /// Underlying storage backend error.
    #[error("Storage error: {0}")]
    StorageError(String),

    /// Invalid mailbox configuration provided.
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    /// Durable delivery was requested from a backend that cannot provide it (in-memory,
    /// best-effort, or without acknowledgement and redelivery).
    ///
    /// A **configuration error**: the mailbox is not created, never silently downgraded to
    /// memory. See the outcome table in `persistence.rs`.
    #[error("Persistence unavailable: {0}")]
    PersistenceUnavailable(String),

    /// The mailbox no longer accepts data messages because its actor is draining for a graceful
    /// stop (see [`Mailbox::close_intake`](crate::mailbox::Mailbox::close_intake)).
    ///
    /// The refused message is handed back so the sender can deliver it again to the actor's next
    /// incarnation instead of losing it. Control messages are never refused.
    #[error("Mailbox is closed to new messages")]
    Closed(Box<plexspaces_proto::common::v1::Message>),
}

impl MailboxError {
    /// The proto error classification for this error.
    pub fn code(&self) -> MailboxErrorProto {
        match self {
            MailboxError::Full { .. } => MailboxErrorProto::MailboxErrorFull,
            MailboxError::StorageError(_) => MailboxErrorProto::MailboxErrorStorage,
            MailboxError::InvalidConfig(_) => MailboxErrorProto::MailboxErrorInvalidConfig,
            MailboxError::PersistenceUnavailable(_) => {
                MailboxErrorProto::MailboxErrorPersistenceUnavailable
            }
            MailboxError::Closed(_) => MailboxErrorProto::MailboxErrorClosed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_maps_every_variant_to_its_proto_classification() {
        let full = MailboxError::Full {
            depth: 3,
            capacity: 3,
            retry_after_ms: 100,
        };
        assert_eq!(full.code(), MailboxErrorProto::MailboxErrorFull);
        assert_eq!(
            MailboxError::StorageError("x".into()).code(),
            MailboxErrorProto::MailboxErrorStorage
        );
        assert_eq!(
            MailboxError::InvalidConfig("x".into()).code(),
            MailboxErrorProto::MailboxErrorInvalidConfig
        );
        assert_eq!(
            MailboxError::PersistenceUnavailable("x".into()).code(),
            MailboxErrorProto::MailboxErrorPersistenceUnavailable
        );
        assert_eq!(
            MailboxError::Closed(Box::default()).code(),
            MailboxErrorProto::MailboxErrorClosed
        );
    }

    #[test]
    fn full_error_message_names_depth_capacity_and_retry_hint() {
        let text = MailboxError::Full {
            depth: 7,
            capacity: 5,
            retry_after_ms: 250,
        }
        .to_string();
        assert!(text.contains("capacity=5") && text.contains("depth=7") && text.contains("250ms"));
    }
}
