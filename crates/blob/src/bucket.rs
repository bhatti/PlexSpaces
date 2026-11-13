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

//! S3 bucket auto-creation for the `s3` and `embedded` backends.

use crate::s3_client::{build_client, region_of, DEFAULT_REGION};
use crate::{BlobConfig, BlobError, BlobResult};
use aws_sdk_s3::types::{BucketLocationConstraint, CreateBucketConfiguration};
use aws_sdk_s3::Client;

/// Ensures the configured bucket exists, creating it if necessary.
///
/// Called during `BlobService` initialization for the `s3` and `embedded` backends.
pub(crate) async fn ensure_bucket_exists(config: &BlobConfig) -> BlobResult<()> {
    let client = build_client(config)?;
    let Err(head_error) = client.head_bucket().bucket(&config.bucket).send().await else {
        tracing::debug!(bucket = %config.bucket, "Bucket already exists");
        return Ok(());
    };

    let is_not_found = head_error
        .raw_response()
        .is_some_and(|r| r.status().as_u16() == 404);
    if !is_not_found {
        return Err(BlobError::StorageError(format!(
            "Failed to check bucket '{}': {head_error}",
            config.bucket
        )));
    }

    tracing::info!(bucket = %config.bucket, "Bucket does not exist, creating it");
    match create_bucket(&client, config).await {
        Ok(()) => {
            tracing::info!(bucket = %config.bucket, "Bucket created successfully");
            Ok(())
        }
        // Another process created it between the head and the create.
        Err(message)
            if message.contains("BucketAlreadyOwnedByYou")
                || message.contains("BucketAlreadyExists") =>
        {
            tracing::debug!(bucket = %config.bucket, "Bucket already exists (created concurrently)");
            Ok(())
        }
        Err(message) => Err(BlobError::StorageError(format!(
            "Failed to create bucket '{}': {message}",
            config.bucket
        ))),
    }
}

async fn create_bucket(client: &Client, config: &BlobConfig) -> Result<(), String> {
    let region = region_of(config);
    let mut request = client.create_bucket().bucket(&config.bucket);
    // us-east-1 takes no location constraint; every other region requires one.
    if region != DEFAULT_REGION {
        request = request.create_bucket_configuration(
            CreateBucketConfiguration::builder()
                .location_constraint(BucketLocationConstraint::from(region))
                .build(),
        );
    }
    request.send().await.map(|_| ()).map_err(|e| e.to_string())
}
