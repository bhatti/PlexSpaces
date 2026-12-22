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
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public
// General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Why [`ServiceLocator::initialize_services`](crate::ServiceLocator::initialize_services) failed.
//!
//! Initialization returns these instead of ending the process, so an application that embeds a
//! node decides what a failed storage backend means for it. The server binary turns the error
//! into an exit.

use plexspaces_proto::node::v1::ServiceInitErrorCode;

/// A required service could not be created. The text names the step and carries the cause.
#[derive(Debug, thiserror::Error)]
pub enum ServiceInitError {
    /// The release or runtime configuration is invalid or incomplete.
    #[error("invalid configuration: {0}")]
    ConfigInvalid(String),

    /// The shared database could not be opened.
    #[error("database unavailable: {0}")]
    DatabaseUnavailable(String),

    /// Applying the database migrations failed.
    #[error("migrations failed: {0}")]
    MigrationFailed(String),

    /// A storage backend could not be created.
    #[error("storage backend failed to start: {0}")]
    StoreInitFailed(String),

    /// Another recorder already owns the process-wide `metrics` facade.
    #[error("metrics recorder unavailable: {0}")]
    MetricsRecorderUnavailable(String),
}

impl ServiceInitError {
    /// The wire code of this error.
    pub fn code(&self) -> ServiceInitErrorCode {
        match self {
            Self::ConfigInvalid(_) => ServiceInitErrorCode::ServiceInitErrorConfigInvalid,
            Self::DatabaseUnavailable(_) => ServiceInitErrorCode::ServiceInitErrorDatabaseUnavailable,
            Self::MigrationFailed(_) => ServiceInitErrorCode::ServiceInitErrorMigrationFailed,
            Self::StoreInitFailed(_) => ServiceInitErrorCode::ServiceInitErrorStoreInitFailed,
            Self::MetricsRecorderUnavailable(_) => {
                ServiceInitErrorCode::ServiceInitErrorMetricsRecorderUnavailable
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_variant_maps_to_its_own_wire_code_and_names_the_cause() {
        let cases = [
            (
                ServiceInitError::ConfigInvalid("c".into()),
                ServiceInitErrorCode::ServiceInitErrorConfigInvalid,
            ),
            (
                ServiceInitError::DatabaseUnavailable("c".into()),
                ServiceInitErrorCode::ServiceInitErrorDatabaseUnavailable,
            ),
            (
                ServiceInitError::MigrationFailed("c".into()),
                ServiceInitErrorCode::ServiceInitErrorMigrationFailed,
            ),
            (
                ServiceInitError::StoreInitFailed("c".into()),
                ServiceInitErrorCode::ServiceInitErrorStoreInitFailed,
            ),
            (
                ServiceInitError::MetricsRecorderUnavailable("c".into()),
                ServiceInitErrorCode::ServiceInitErrorMetricsRecorderUnavailable,
            ),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code);
            assert!(error.to_string().ends_with(": c"), "{error}");
        }
    }
}
