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

//! The error of a process group operation, with its proto error code and client text.
//!
//! The registry, gRPC service, WASM hosts and channel backend share these failures, so the type
//! sits in the lowest crate they all reach. The trait keeps its boxed error
//! (`Box<dyn Error + Send + Sync>`); callers downcast to [`ProcessGroupError`] to read the code
//! instead of matching message text. A typed trait error was rejected for now: it touches ~15
//! files (see docs/detailed-design.md, "Error codes").

use crate::ActorId;
use plexspaces_common::KeyValueStoreError;
use plexspaces_proto::processgroups::v1::ProcessGroupErrorCode;
use thiserror::Error;

/// Error types for process group operations
#[derive(Debug, Error)]
pub enum ProcessGroupError {
    /// Group not found
    #[error("Group not found: {0}")]
    GroupNotFound(String),

    /// Group already exists
    #[error("Group already exists: {0}")]
    GroupAlreadyExists(String),

    /// Actor not found in group
    #[error("Actor not found in group: {actor_id} (group: {group_name})")]
    ActorNotInGroup {
        /// Group name
        group_name: String,
        /// Actor ID
        actor_id: ActorId,
    },

    /// Storage error
    #[error("Storage error: {0}")]
    StorageError(String),

    /// Serialization error
    #[error("Serialization error: {0}")]
    SerializationError(String),

    /// Permission denied (cross-tenant access, or a namespace the caller's grant does not cover)
    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    /// The group name is empty, too long, contains a control or invisible character or whitespace
    /// other than a plain space, or has a `:member` segment
    #[error("Invalid group name: {0}")]
    InvalidGroupName(String),

    /// The service is shutting down and accepts no new requests
    #[error("Service is shutting down")]
    ShuttingDown,
}

impl ProcessGroupError {
    /// The proto error code of this error. The match has no wildcard arm: a new variant must
    /// be given a code here (see docs/detailed-design.md "Error codes").
    pub fn code(&self) -> ProcessGroupErrorCode {
        match self {
            ProcessGroupError::GroupNotFound(_) => {
                ProcessGroupErrorCode::ProcessGroupErrorGroupNotFound
            }
            ProcessGroupError::GroupAlreadyExists(_) => {
                ProcessGroupErrorCode::ProcessGroupErrorGroupAlreadyExists
            }
            ProcessGroupError::ActorNotInGroup { .. } => {
                ProcessGroupErrorCode::ProcessGroupErrorActorNotInGroup
            }
            ProcessGroupError::StorageError(_) => ProcessGroupErrorCode::ProcessGroupErrorStorage,
            ProcessGroupError::SerializationError(_) => {
                ProcessGroupErrorCode::ProcessGroupErrorSerialization
            }
            ProcessGroupError::PermissionDenied(_) => {
                ProcessGroupErrorCode::ProcessGroupErrorPermissionDenied
            }
            ProcessGroupError::InvalidGroupName(_) => {
                ProcessGroupErrorCode::ProcessGroupErrorInvalidGroupName
            }
            ProcessGroupError::ShuttingDown => ProcessGroupErrorCode::ProcessGroupErrorShuttingDown,
        }
    }

    /// The text a client sees for this error: fixed, never the group name, an actor id or a
    /// storage detail (those go to the log). Only the reason of a rejected name is included.
    ///
    /// Decision: one exhaustive match here, used by the gRPC service and the WASM host, so a
    /// new variant must be given its text and no door builds its own (docs/detailed-design.md,
    /// "Error codes").
    pub fn client_message(&self) -> String {
        match self {
            ProcessGroupError::GroupNotFound(_) => "group not found".to_string(),
            ProcessGroupError::GroupAlreadyExists(_) => "group already exists".to_string(),
            ProcessGroupError::ActorNotInGroup { .. } => {
                "actor is not a member of the group".to_string()
            }
            ProcessGroupError::StorageError(_) => "process group storage failed".to_string(),
            ProcessGroupError::SerializationError(_) => {
                "process group serialization failed".to_string()
            }
            ProcessGroupError::PermissionDenied(_) => "permission denied".to_string(),
            ProcessGroupError::InvalidGroupName(reason) => {
                format!("invalid group name: {reason}")
            }
            ProcessGroupError::ShuttingDown => "service is shutting down".to_string(),
        }
    }
}

impl From<KeyValueStoreError> for ProcessGroupError {
    fn from(err: KeyValueStoreError) -> Self {
        ProcessGroupError::StorageError(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor_id() -> ActorId {
        ActorId::new("a", "gen_server", "ns", "node").expect("a valid actor id")
    }

    #[test]
    fn every_variant_has_its_code() {
        use ProcessGroupErrorCode::*;
        let cases = [
            (
                ProcessGroupError::GroupNotFound("g".into()),
                ProcessGroupErrorGroupNotFound,
            ),
            (
                ProcessGroupError::GroupAlreadyExists("g".into()),
                ProcessGroupErrorGroupAlreadyExists,
            ),
            (
                ProcessGroupError::ActorNotInGroup {
                    group_name: "g".into(),
                    actor_id: actor_id(),
                },
                ProcessGroupErrorActorNotInGroup,
            ),
            (
                ProcessGroupError::StorageError("x".into()),
                ProcessGroupErrorStorage,
            ),
            (
                ProcessGroupError::SerializationError("x".into()),
                ProcessGroupErrorSerialization,
            ),
            (
                ProcessGroupError::PermissionDenied("x".into()),
                ProcessGroupErrorPermissionDenied,
            ),
            (
                ProcessGroupError::InvalidGroupName("x".into()),
                ProcessGroupErrorInvalidGroupName,
            ),
            (
                ProcessGroupError::ShuttingDown,
                ProcessGroupErrorShuttingDown,
            ),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code, "{error:?}");
        }
    }

    #[test]
    fn the_client_message_is_fixed_text_that_echoes_no_detail() {
        let secret = "tenant-secret-group /var/db/pg.sqlite";
        let fixed = [
            (
                ProcessGroupError::GroupNotFound(secret.into()),
                "group not found",
            ),
            (
                ProcessGroupError::GroupAlreadyExists(secret.into()),
                "group already exists",
            ),
            (
                ProcessGroupError::ActorNotInGroup {
                    group_name: secret.into(),
                    actor_id: actor_id(),
                },
                "actor is not a member of the group",
            ),
            (
                ProcessGroupError::StorageError(secret.into()),
                "process group storage failed",
            ),
            (
                ProcessGroupError::SerializationError(secret.into()),
                "process group serialization failed",
            ),
            (
                ProcessGroupError::PermissionDenied(secret.into()),
                "permission denied",
            ),
            (ProcessGroupError::ShuttingDown, "service is shutting down"),
        ];
        for (error, message) in fixed {
            assert_eq!(error.client_message(), message, "{error:?}");
        }
        // The reason of a rejected name is the caller's own input, in the rule's words.
        assert_eq!(
            ProcessGroupError::InvalidGroupName("is empty".into()).client_message(),
            "invalid group name: is empty"
        );
    }

    #[test]
    fn a_store_error_is_a_storage_error() {
        let error = ProcessGroupError::from(KeyValueStoreError::StorageError("disk gone".into()));

        assert_eq!(
            error.code(),
            ProcessGroupErrorCode::ProcessGroupErrorStorage
        );
        assert!(
            matches!(error, ProcessGroupError::StorageError(_)),
            "{error:?}"
        );
    }
}
