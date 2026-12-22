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

    /// The asked actor stopped before it replied; a retry reaches its next incarnation. Maps to
    /// UNAVAILABLE.
    #[error("The actor stopped before it replied")]
    ActorStopped,

    /// Required registry dependency is not configured
    #[error("Registry dependency unavailable: {0}")]
    DependencyUnavailable(String),

    /// A remote hop failed for a restricted caller: one fixed text, the transport detail is
    /// only logged.
    #[error("Send failed: {}", super::messaging::REMOTE_HOP_FAILED)]
    RemoteNodeUnavailable,

    /// The caller asked for an operation the registry refuses and can correct; the text is a
    /// fixed constant, never internal detail. Maps to INVALID_ARGUMENT.
    #[error("{0}")]
    InvalidOperation(&'static str),

    /// A per-actor bound is reached; the text is a fixed constant. Maps to RESOURCE_EXHAUSTED.
    #[error("{0}")]
    LimitReached(&'static str),

    /// A concurrent call holds the same actor pair; the caller retries. Maps to ABORTED.
    #[error("a link or unlink of this actor pair is already in progress")]
    OperationInProgress,

    /// Messaging visibility denied by the actor's visibility policy.
    #[error("Actor visibility denied: {0}")]
    VisibilityDenied(String),

    /// Link/monitor/unlink/demonitor rejected (namespace/tenant scope or locality).
    #[error("link/monitor denied: {0}")]
    LinkMonitorDenied(String),

    /// The sender's namespace grant does not cover the target's namespace. One fixed message for
    /// an existing and a missing target (no existence oracle); services map it to
    /// PERMISSION_DENIED. A Rust variant like its siblings, not a proto error code.
    #[error("{}", plexspaces_common::NAMESPACE_NOT_ALLOWED_MESSAGE)]
    NamespaceNotAllowed,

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

impl ActorRegistryError {
    /// Whether a retry later can succeed: congestion, an unreachable node or a stopped or
    /// restarting actor. Denials, unknown targets and invalid requests stay failed however long
    /// they wait, so store-and-forward callers return them instead of queueing.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::MailboxFull { .. }
                | Self::TooManyAsksInFlight
                | Self::RemoteNodeUnavailable
                | Self::ActorStopped
                | Self::Timeout
                | Self::DependencyUnavailable(_)
                | Self::LookupFailed(_)
                | Self::SendFailed(_)
        )
    }

    /// The reference-level error for a failed registry send or ask.
    ///
    /// A not-found id that does not parse falls back to a placeholder id and finally to
    /// `target`, so the error always names an actor (never a panic on a malformed id).
    pub fn into_ref_error(self, target: &crate::ActorId) -> ActorRefError {
        match self {
            Self::Timeout => ActorRefError::Timeout,
            Self::ActorStopped => ActorRefError::ActorTerminated,
            Self::ActorNotFound(id) => ActorRefError::ActorNotFound(
                crate::ActorId::from_canonical(&id).unwrap_or_else(|_| {
                    crate::ActorId::new(&id, "unknown", "default", "unknown")
                        .unwrap_or_else(|_| target.clone())
                }),
            ),
            Self::MailboxFull {
                depth,
                capacity,
                retry_after_ms,
            } => ActorRefError::MailboxFull {
                depth,
                capacity,
                retry_after_ms,
            },
            Self::VisibilityDenied(message) => ActorRefError::VisibilityDenied(message),
            Self::NamespaceNotAllowed => ActorRefError::NamespaceNotAllowed,
            failed @ (Self::LookupFailed(_)
            | Self::RegistrationFailed(_)
            | Self::UnregistrationFailed(_)
            | Self::SendFailed(_)
            | Self::DependencyUnavailable(_)
            | Self::RemoteNodeUnavailable
            | Self::InvalidOperation(_)
            | Self::LimitReached(_)
            | Self::OperationInProgress
            | Self::LinkMonitorDenied(_)
            | Self::TooManyAsksInFlight) => ActorRefError::SendFailed(failed.to_string()),
        }
    }
}

/// The one gRPC mapping of a registry failure: denials are `PERMISSION_DENIED`, a full mailbox
/// or tenant ask limit is `RESOURCE_EXHAUSTED` (the mailbox error also carries `retry-after-ms`),
/// everything else a failure the caller cannot fix.
impl From<ActorRegistryError> for tonic::Status {
    fn from(error: ActorRegistryError) -> Self {
        match error {
            ActorRegistryError::ActorNotFound(id) => {
                tonic::Status::not_found(format!("Actor not found: {id}"))
            }
            ActorRegistryError::Timeout => {
                tonic::Status::deadline_exceeded("No reply received within timeout")
            }
            ActorRegistryError::ActorStopped => tonic::Status::unavailable(error.to_string()),
            ActorRegistryError::MailboxFull { retry_after_ms, .. } => {
                let mut status = tonic::Status::resource_exhausted(format!(
                    "Mailbox full; retry after {retry_after_ms}ms"
                ));
                status.metadata_mut().insert(
                    "retry-after-ms",
                    tonic::metadata::MetadataValue::from(retry_after_ms),
                );
                status
            }
            ActorRegistryError::TooManyAsksInFlight => {
                tonic::Status::resource_exhausted(error.to_string())
            }
            ActorRegistryError::VisibilityDenied(message)
            | ActorRegistryError::LinkMonitorDenied(message) => {
                tonic::Status::permission_denied(message)
            }
            ActorRegistryError::NamespaceNotAllowed => {
                tonic::Status::permission_denied(error.to_string())
            }
            ActorRegistryError::RemoteNodeUnavailable => tonic::Status::internal(error.to_string()),
            ActorRegistryError::InvalidOperation(text) => tonic::Status::invalid_argument(text),
            ActorRegistryError::LimitReached(text) => tonic::Status::resource_exhausted(text),
            ActorRegistryError::OperationInProgress => tonic::Status::aborted(error.to_string()),
            ActorRegistryError::LookupFailed(detail) => {
                withhold_detail("Lookup failed", "lookup_failed", &detail)
            }
            ActorRegistryError::RegistrationFailed(detail) => {
                withhold_detail("Registration failed", "registration_failed", &detail)
            }
            ActorRegistryError::UnregistrationFailed(detail) => {
                withhold_detail("Unregistration failed", "unregistration_failed", &detail)
            }
            ActorRegistryError::SendFailed(detail) => {
                withhold_detail("Send failed", "send_failed", &detail)
            }
            ActorRegistryError::DependencyUnavailable(detail) => withhold_detail(
                "A required service is unavailable",
                "dependency_unavailable",
                &detail,
            ),
        }
    }
}

/// An INTERNAL status with a fixed text: the detail names internal state (urls, node ids, store
/// errors) that callers must not see, so it is only logged.
fn withhold_detail(fixed: &'static str, kind: &'static str, detail: &str) -> tonic::Status {
    tracing::debug!(
        kind,
        detail,
        "registry error detail withheld from the caller"
    );
    tonic::Status::internal(fixed)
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
            ActorRefError::NamespaceNotAllowed => ActorRegistryError::NamespaceNotAllowed,
            failed @ (ActorRefError::InvalidActorId(_)
            | ActorRefError::SendFailed(_)
            | ActorRefError::ActorTerminated
            | ActorRefError::ActorStopping(_)
            | ActorRefError::RemoteNotImplemented(_)) => {
                ActorRegistryError::SendFailed(failed.to_string())
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    fn code(error: ActorRegistryError) -> Code {
        tonic::Status::from(error).code()
    }

    #[test]
    fn every_registry_error_maps_to_its_grpc_code() {
        assert_eq!(
            code(ActorRegistryError::ActorNotFound("a".into())),
            Code::NotFound
        );
        assert_eq!(code(ActorRegistryError::Timeout), Code::DeadlineExceeded);
        assert_eq!(
            code(ActorRegistryError::TooManyAsksInFlight),
            Code::ResourceExhausted
        );
        assert_eq!(
            code(ActorRegistryError::VisibilityDenied("x".into())),
            Code::PermissionDenied
        );
        assert_eq!(
            code(ActorRegistryError::LinkMonitorDenied("x".into())),
            Code::PermissionDenied
        );
        assert_eq!(
            code(ActorRegistryError::NamespaceNotAllowed),
            Code::PermissionDenied
        );
        assert_eq!(
            code(ActorRegistryError::InvalidOperation("x")),
            Code::InvalidArgument
        );
        assert_eq!(
            code(ActorRegistryError::LimitReached("x")),
            Code::ResourceExhausted
        );
        assert_eq!(code(ActorRegistryError::OperationInProgress), Code::Aborted);
        assert_eq!(code(ActorRegistryError::ActorStopped), Code::Unavailable);
        assert_eq!(
            code(ActorRegistryError::RemoteNodeUnavailable),
            Code::Internal
        );
        for failure in [
            ActorRegistryError::LookupFailed("x".into()),
            ActorRegistryError::RegistrationFailed("x".into()),
            ActorRegistryError::UnregistrationFailed("x".into()),
            ActorRegistryError::SendFailed("x".into()),
            ActorRegistryError::DependencyUnavailable("x".into()),
        ] {
            assert_eq!(code(failure), Code::Internal);
        }
    }

    #[test]
    fn an_internal_failure_never_carries_its_detail_to_the_caller() {
        let secret = "http://10.0.0.7:9000 node-secret";
        for failure in [
            ActorRegistryError::LookupFailed(secret.into()),
            ActorRegistryError::RegistrationFailed(secret.into()),
            ActorRegistryError::UnregistrationFailed(secret.into()),
            ActorRegistryError::SendFailed(secret.into()),
            ActorRegistryError::DependencyUnavailable(secret.into()),
        ] {
            let status = tonic::Status::from(failure);
            assert!(
                !status.message().contains("10.0.0.7"),
                "{}",
                status.message()
            );
            assert!(!status.message().is_empty());
        }
    }

    #[test]
    fn a_concurrent_duplicate_is_retryable_and_a_limit_names_its_text() {
        let aborted = tonic::Status::from(ActorRegistryError::OperationInProgress);
        assert_eq!(aborted.code(), Code::Aborted);
        let full = tonic::Status::from(ActorRegistryError::LimitReached("too many links"));
        assert_eq!(full.message(), "too many links");
    }

    #[test]
    fn a_full_mailbox_is_resource_exhausted_with_the_retry_hint() {
        let status = tonic::Status::from(ActorRegistryError::MailboxFull {
            depth: 10,
            capacity: 10,
            retry_after_ms: 250,
        });
        assert_eq!(status.code(), Code::ResourceExhausted);
        assert_eq!(status.metadata().get("retry-after-ms").unwrap(), "250");
    }

    #[test]
    fn a_namespace_denial_carries_the_one_fixed_text() {
        let status = tonic::Status::from(ActorRegistryError::NamespaceNotAllowed);
        assert_eq!(
            status.message(),
            plexspaces_common::NAMESPACE_NOT_ALLOWED_MESSAGE
        );
    }
}
