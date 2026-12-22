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

//! Error type of the object registry service layer.

use super::repository::RepositoryError;

/// Error returned by [`ObjectRegistryImpl`](super::ObjectRegistryImpl) operations.
///
/// Repository failures map one-to-one onto these variants; `Connection` failures surface as
/// `StorageError`.
#[derive(Debug, thiserror::Error)]
pub enum ObjectRegistryError {
    /// No object with that id (and type) in the caller's scope.
    #[error("Object not found: {0}")]
    ObjectNotFound(String),

    /// Another object already holds the unique alias.
    #[error("Object already registered: {0}")]
    ObjectAlreadyRegistered(String),

    /// The storage backend failed or is unreachable.
    #[error("Storage error: {0}")]
    StorageError(String),

    /// A stored registration could not be encoded or decoded.
    #[error("Serialization error: {0}")]
    SerializationError(String),

    /// The request was rejected before storage (missing field, wrong tenant, bad cursor).
    #[error("Invalid input: {0}")]
    InvalidInput(String),
}

impl From<RepositoryError> for ObjectRegistryError {
    fn from(err: RepositoryError) -> Self {
        match err {
            RepositoryError::NotFound(id) => Self::ObjectNotFound(id),
            RepositoryError::AlreadyExists(id) => Self::ObjectAlreadyRegistered(id),
            RepositoryError::Storage(msg) | RepositoryError::Connection(msg) => {
                Self::StorageError(msg)
            }
            RepositoryError::Serialization(msg) => Self::SerializationError(msg),
            RepositoryError::InvalidInput(msg) => Self::InvalidInput(msg),
        }
    }
}
