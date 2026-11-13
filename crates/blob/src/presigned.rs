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

//! Presigned URL generation for the `s3` and `embedded` backends.

use crate::s3_client::build_client;
use crate::{BlobConfig, BlobError, BlobResult};
use aws_sdk_s3::presigning::PresigningConfig;
use chrono::Duration;

/// Longest validity S3 allows for a presigned URL.
const MAX_EXPIRY_SECS: i64 = 7 * 24 * 3600;

/// Presigned `GET` or `PUT` URL for object `key`, valid for `expires_after`.
///
/// `key` is the object-store key of the blob (see `helpers::get_storage_path`).
pub(crate) async fn generate_presigned_url(
    config: &BlobConfig,
    key: &str,
    operation: &str,
    expires_after: Duration,
) -> BlobResult<String> {
    let operation = operation.to_uppercase();
    if operation != "GET" && operation != "PUT" {
        return Err(BlobError::InvalidInput(format!(
            "Invalid operation: {operation}. Must be 'GET' or 'PUT'"
        )));
    }
    if config.backend == "embedded" && config.endpoint.is_empty() {
        return Err(BlobError::ConfigError(
            "Endpoint is required for embedded backend presigned URLs".to_string(),
        ));
    }
    let secs = expires_after.num_seconds();
    if !(1..=MAX_EXPIRY_SECS).contains(&secs) {
        return Err(BlobError::InvalidInput(
            "Expiration must be between 1 second and 7 days".to_string(),
        ));
    }

    let client = build_client(config)?;
    let presigning = PresigningConfig::expires_in(std::time::Duration::from_secs(secs as u64))
        .map_err(|e| {
            BlobError::InternalError(format!("Failed to create presigning config: {e}"))
        })?;
    let failed = |e: &dyn std::fmt::Display| {
        BlobError::InternalError(format!("Failed to generate presigned URL: {e}"))
    };

    let request = if operation == "GET" {
        client
            .get_object()
            .bucket(&config.bucket)
            .key(key)
            .presigned(presigning)
            .await
            .map_err(|e| failed(&e))?
    } else {
        client
            .put_object()
            .bucket(&config.bucket)
            .key(key)
            .presigned(presigning)
            .await
            .map_err(|e| failed(&e))?
    };
    Ok(request.uri().to_string())
}
