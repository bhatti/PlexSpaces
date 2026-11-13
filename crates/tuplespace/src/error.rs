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

//! Errors returned by tuple space operations.

/// TupleSpace errors
#[derive(Debug, thiserror::Error)]
pub enum TupleSpaceError {
    /// Tuple not found in the tuplespace
    #[error("Tuple not found")]
    NotFound,

    /// Pattern matching error
    #[error("Pattern error: {0}")]
    PatternError(String),

    /// Lease-related error (expiry, renewal, etc.)
    #[error("Lease error: {0}")]
    LeaseError(String),

    /// I/O error during persistence operations
    #[error("IO error: {0}")]
    IoError(String),

    /// Backend storage error (Redis, etc.)
    #[error("Backend error: {0}")]
    BackendError(String),

    /// Serialization/deserialization error
    #[error("Serialization error: {0}")]
    SerializationError(String),

    /// Feature not supported by storage backend
    #[error("Not supported: {0}")]
    NotSupported(String),

    /// Feature not yet implemented
    #[error("Not implemented: {0}")]
    NotImplemented(String),

    /// Invalid configuration
    #[error("Invalid configuration: {0}")]
    InvalidConfiguration(String),

    /// Connection error (Redis, PostgreSQL, etc.)
    #[error("Connection error: {0}")]
    ConnectionError(String),
}

impl TupleSpaceError {
    /// Returns the proto error code for this error variant.
    pub fn code(&self) -> plexspaces_proto::tuplespace::v1::TupleSpaceErrorCode {
        use plexspaces_proto::tuplespace::v1::TupleSpaceErrorCode;
        match self {
            TupleSpaceError::NotFound => TupleSpaceErrorCode::TupleSpaceErrorNotFound,
            TupleSpaceError::PatternError(_) => TupleSpaceErrorCode::TupleSpaceErrorPatternError,
            TupleSpaceError::LeaseError(_) => TupleSpaceErrorCode::TupleSpaceErrorLeaseError,
            TupleSpaceError::IoError(_)
            | TupleSpaceError::BackendError(_)
            | TupleSpaceError::ConnectionError(_) => TupleSpaceErrorCode::TupleSpaceErrorIoError,
            TupleSpaceError::SerializationError(_) => {
                TupleSpaceErrorCode::TupleSpaceErrorUnspecified
            }
            TupleSpaceError::NotSupported(_) | TupleSpaceError::NotImplemented(_) => {
                TupleSpaceErrorCode::TupleSpaceErrorUnspecified
            }
            TupleSpaceError::InvalidConfiguration(_) => {
                TupleSpaceErrorCode::TupleSpaceErrorUnspecified
            }
        }
    }
}
