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

//! Error types for blob storage service

use plexspaces_proto::storage::v1::BlobErrorCode;
use thiserror::Error;

/// Result type for blob operations
pub type BlobResult<T> = Result<T, BlobError>;

/// Error types for blob storage operations
#[derive(Error, Debug)]
pub enum BlobError {
    /// Invalid or missing blob configuration; reported to callers as internal.
    #[error("Configuration error: {0}")]
    ConfigError(String),

    /// The bucket or object does not exist in the caller's scope.
    #[error("Blob not found: {0}")]
    NotFound(String),

    /// The request is malformed (bad name, range, or argument); the caller can fix it.
    #[error("Invalid input: {0}")]
    InvalidInput(String),

    /// The upload exceeds the configured size limit.
    #[error("Payload too large: {0}")]
    PayloadTooLarge(String),

    /// The request carries no valid credentials.
    #[error("Unauthenticated: {0}")]
    Unauthenticated(String),

    /// The caller is authenticated but not allowed in this tenant or namespace.
    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    /// The byte store (object store or file system) failed; details stay in the log.
    #[error("Storage error: {0}")]
    StorageError(String),

    /// The metadata repository failed; details stay in the log.
    #[error("Repository error: {0}")]
    RepositoryError(String),

    /// A local I/O failure (for example while spooling an upload).
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    /// The `object_store` backend returned an error.
    #[error("Object store error: {0}")]
    ObjectStoreError(#[from] object_store::Error),

    /// The SQL metadata backend failed.
    #[cfg(feature = "sql-backend")]
    #[error("SQL error: {0}")]
    SqlError(#[from] sqlx::Error),

    /// Encoding or decoding stored metadata as JSON failed.
    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),

    /// An invariant broke inside the blob service; a bug, not a caller error.
    #[error("Internal error: {0}")]
    InternalError(String),
}

impl BlobError {
    /// The proto error code of this error: one code per client-visible cause.
    ///
    /// Every backend failure is `BlobErrorInternal`, so a caller cannot tell which backend failed.
    /// The match has no wildcard arm: a new variant must be given a code here.
    pub fn code(&self) -> BlobErrorCode {
        match self {
            BlobError::NotFound(_) => BlobErrorCode::BlobErrorNotFound,
            BlobError::InvalidInput(_) => BlobErrorCode::BlobErrorInvalidInput,
            BlobError::PayloadTooLarge(_) => BlobErrorCode::BlobErrorPayloadTooLarge,
            BlobError::Unauthenticated(_) => BlobErrorCode::BlobErrorUnauthenticated,
            BlobError::PermissionDenied(_) => BlobErrorCode::BlobErrorPermissionDenied,
            BlobError::ConfigError(_)
            | BlobError::StorageError(_)
            | BlobError::RepositoryError(_)
            | BlobError::IoError(_)
            | BlobError::ObjectStoreError(_)
            | BlobError::SerializationError(_)
            | BlobError::InternalError(_) => BlobErrorCode::BlobErrorInternal,
            #[cfg(feature = "sql-backend")]
            BlobError::SqlError(_) => BlobErrorCode::BlobErrorInternal,
        }
    }

    /// The message a caller may see: client-caused errors keep theirs; internal ones are logged
    /// at error level and reported as a generic text, so backend details never leave the node.
    pub fn caller_message(&self) -> String {
        match self.code() {
            BlobErrorCode::BlobErrorInternal | BlobErrorCode::BlobErrorUnspecified => {
                tracing::error!(error = %self, "Blob request failed");
                "Internal error".to_string()
            }
            _ => self.to_string(),
        }
    }

    /// The gRPC status every blob RPC reports for this error (see [`BlobError::transport`]).
    #[cfg(feature = "server")]
    pub fn to_status(&self) -> tonic::Status {
        let (code, _, message) = self.transport();
        tonic::Status::new(code, message)
    }

    /// The gRPC code, HTTP status and caller-visible message of this error.
    ///
    /// Decision: the blob crate owns the only table from [`BlobErrorCode`] to the two statuses,
    /// read by both the gRPC and the REST surface. Rejected alternative: the shared gateway
    /// table (it maps `RESOURCE_EXHAUSTED` to 429, but an oversized payload is a 413). See
    /// docs/detailed-design.md "Error codes".
    ///
    /// Client-caused errors keep their message. Internal errors are logged at error level and
    /// reported as a generic "Internal error", so backend details never reach the caller.
    #[cfg(feature = "server")]
    pub(crate) fn transport(&self) -> (tonic::Code, axum::http::StatusCode, String) {
        use axum::http::StatusCode;
        let code = self.code();
        let message = self.caller_message();
        let (grpc, http) = match code {
            BlobErrorCode::BlobErrorNotFound => (tonic::Code::NotFound, StatusCode::NOT_FOUND),
            BlobErrorCode::BlobErrorInvalidInput => {
                (tonic::Code::InvalidArgument, StatusCode::BAD_REQUEST)
            }
            BlobErrorCode::BlobErrorPayloadTooLarge => (
                tonic::Code::ResourceExhausted,
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            BlobErrorCode::BlobErrorUnauthenticated => {
                (tonic::Code::Unauthenticated, StatusCode::UNAUTHORIZED)
            }
            BlobErrorCode::BlobErrorPermissionDenied => {
                (tonic::Code::PermissionDenied, StatusCode::FORBIDDEN)
            }
            BlobErrorCode::BlobErrorInternal | BlobErrorCode::BlobErrorUnspecified => {
                return (
                    tonic::Code::Internal,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    message,
                );
            }
        };
        (grpc, http, message)
    }
}

impl From<BlobError> for plexspaces_common::blob::BlobServiceError {
    fn from(error: BlobError) -> Self {
        Self::new(error.code(), error.caller_message())
    }
}

impl From<&str> for BlobError {
    fn from(s: &str) -> Self {
        BlobError::InternalError(s.to_string())
    }
}

impl From<String> for BlobError {
    fn from(s: String) -> Self {
        BlobError::InternalError(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_contract_error_keeps_client_text_and_hides_backend_detail() {
        use plexspaces_common::blob::BlobServiceError;
        let client: BlobServiceError = BlobError::NotFound("a.txt".into()).into();
        assert_eq!(client.code, BlobErrorCode::BlobErrorNotFound);
        assert_eq!(client.message, "Blob not found: a.txt");
        assert!(client.is_not_found());

        let backend: BlobServiceError =
            BlobError::StorageError("bucket b at 10.0.0.1".into()).into();
        assert_eq!(backend.code, BlobErrorCode::BlobErrorInternal);
        assert_eq!(backend.message, "Internal error");
    }

    fn every_variant() -> Vec<(BlobError, BlobErrorCode)> {
        use BlobErrorCode::*;
        let mut all = vec![
            (BlobError::ConfigError("x".into()), BlobErrorInternal),
            (BlobError::NotFound("x".into()), BlobErrorNotFound),
            (BlobError::InvalidInput("x".into()), BlobErrorInvalidInput),
            (
                BlobError::PayloadTooLarge("x".into()),
                BlobErrorPayloadTooLarge,
            ),
            (
                BlobError::Unauthenticated("x".into()),
                BlobErrorUnauthenticated,
            ),
            (
                BlobError::PermissionDenied("x".into()),
                BlobErrorPermissionDenied,
            ),
            (BlobError::StorageError("x".into()), BlobErrorInternal),
            (BlobError::RepositoryError("x".into()), BlobErrorInternal),
            (
                BlobError::IoError(std::io::Error::other("x")),
                BlobErrorInternal,
            ),
            (
                BlobError::ObjectStoreError(object_store::Error::NotImplemented {
                    operation: "x".into(),
                    implementer: "x".into(),
                }),
                BlobErrorInternal,
            ),
            (
                BlobError::SerializationError(serde_json::from_str::<u8>("x").unwrap_err()),
                BlobErrorInternal,
            ),
            (BlobError::InternalError("x".into()), BlobErrorInternal),
        ];
        #[cfg(feature = "sql-backend")]
        all.push((
            BlobError::SqlError(sqlx::Error::RowNotFound),
            BlobErrorInternal,
        ));
        all
    }

    #[test]
    fn every_variant_has_its_code() {
        for (error, code) in every_variant() {
            assert_eq!(error.code(), code, "{error:?}");
        }
    }

    #[cfg(feature = "server")]
    #[test]
    fn every_code_has_one_grpc_and_one_http_status() {
        use axum::http::StatusCode;
        let table = [
            (
                BlobError::NotFound("x".into()),
                tonic::Code::NotFound,
                StatusCode::NOT_FOUND,
            ),
            (
                BlobError::InvalidInput("x".into()),
                tonic::Code::InvalidArgument,
                StatusCode::BAD_REQUEST,
            ),
            (
                BlobError::PayloadTooLarge("x".into()),
                tonic::Code::ResourceExhausted,
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                BlobError::Unauthenticated("x".into()),
                tonic::Code::Unauthenticated,
                StatusCode::UNAUTHORIZED,
            ),
            (
                BlobError::PermissionDenied("x".into()),
                tonic::Code::PermissionDenied,
                StatusCode::FORBIDDEN,
            ),
            (
                BlobError::StorageError("x".into()),
                tonic::Code::Internal,
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];
        for (error, grpc, http) in table {
            let (got_grpc, got_http, _) = error.transport();
            assert_eq!((got_grpc, got_http), (grpc, http), "{error:?}");
            assert_eq!(error.to_status().code(), grpc, "{error:?}");
        }
    }

    #[cfg(feature = "server")]
    #[test]
    fn internal_detail_never_reaches_the_caller() {
        for (error, code) in every_variant() {
            if code != BlobErrorCode::BlobErrorInternal {
                continue;
            }
            let status = error.to_status();
            assert_eq!(status.code(), tonic::Code::Internal, "{error:?}");
            assert_eq!(status.message(), "Internal error", "{error:?}");
            assert_eq!(error.transport().2, "Internal error", "{error:?}");
        }
    }

    #[cfg(feature = "server")]
    #[test]
    fn client_errors_keep_their_message() {
        let status = BlobError::NotFound("blob-1".into()).to_status();
        assert_eq!(status.message(), "Blob not found: blob-1");
    }
}
