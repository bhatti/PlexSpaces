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

//! Blob storage contract shared by the blob service and its users.
//!
//! ## Purpose
//! The trait and its parameter types live here, below the facet and actor crates, so the
//! blob facet, the WASM host calls, the dashboard and the gRPC server all use one typed
//! surface (the service's own API) and nobody downcasts to the concrete service.
//!
//! ## Design decisions
//! - Failures are a [`BlobErrorCode`] (the proto enum, one code per client-visible cause) plus
//!   a caller-safe message; backend detail is logged by the service, never carried here.
//!   Rejected: `Box<dyn Error>` (callers could not tell not-found from unavailable).
//! - `open_blob` (the streaming reader) stays on the concrete service: it returns an
//!   object-store type that does not belong in the shared contract.

use crate::RequestContext;
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Duration;
use plexspaces_proto::storage::v1::{BlobErrorCode, BlobMetadata};
use std::collections::HashMap;

/// A blob operation failure: the proto code and a message that is safe to show the caller.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct BlobServiceError {
    /// What kind of failure this is; callers branch on it.
    pub code: BlobErrorCode,
    /// Caller-visible text (a generic one for internal failures).
    pub message: String,
}

impl BlobServiceError {
    /// An error of `code` with a caller-safe `message`.
    pub fn new(code: BlobErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Whether the blob (or name) does not exist in the caller's scope.
    pub fn is_not_found(&self) -> bool {
        self.code == BlobErrorCode::BlobErrorNotFound
    }
}

/// Parameters for uploading a blob.
#[derive(Debug, Default)]
pub struct UploadBlobParams {
    /// Blob name; uploading the same name again replaces the previous blob.
    pub name: String,
    /// Blob content.
    pub data: Bytes,
    /// Optional content type.
    pub content_type: Option<String>,
    /// Optional blob group.
    pub blob_group: Option<String>,
    /// Optional blob kind.
    pub kind: Option<String>,
    /// Optional metadata map.
    pub metadata: HashMap<String, String>,
    /// Optional tags map.
    pub tags: HashMap<String, String>,
    /// Optional expiration duration (signed like the service's own API; a negative one is
    /// refused as invalid input).
    pub expires_after: Option<Duration>,
}

/// Filters for listing blobs; all set filters must match.
#[derive(Debug, Clone, Default)]
pub struct ListFilters {
    /// Case-sensitive exact blob name.
    pub name: Option<String>,
    /// Case-sensitive name prefix.
    pub name_prefix: Option<String>,
    /// Exact blob group.
    pub blob_group: Option<String>,
    /// Exact blob kind.
    pub kind: Option<String>,
    /// Exact content hash (lowercase hex SHA-256).
    pub sha256: Option<String>,
}

/// Tenant-scoped blob storage, as the node's blob service offers it.
///
/// Every method takes the caller's [`RequestContext`]; a context without a tenant is refused
/// with `BlobErrorUnauthenticated`.
#[async_trait]
pub trait BlobServiceTrait: Send + Sync {
    /// Stores a blob and returns its metadata.
    async fn upload_blob(
        &self,
        ctx: &RequestContext,
        params: UploadBlobParams,
    ) -> Result<BlobMetadata, BlobServiceError>;

    /// The content of the blob `blob_id`.
    async fn download_blob(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> Result<Vec<u8>, BlobServiceError>;

    /// The metadata of the blob `blob_id`.
    async fn get_metadata(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> Result<BlobMetadata, BlobServiceError>;

    /// The metadata of the blob named `name`, or `None` when there is none.
    async fn get_metadata_by_name(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<Option<BlobMetadata>, BlobServiceError>;

    /// The content of the blob named `name`.
    async fn download_blob_by_name(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<Vec<u8>, BlobServiceError>;

    /// Deletes the blob `blob_id`.
    async fn delete_blob(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> Result<(), BlobServiceError>;

    /// Deletes the blob named `name`.
    async fn delete_blob_by_name(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<(), BlobServiceError>;

    /// One page of the blobs matching `filters`, newest first, and the total match count.
    async fn list_blobs(
        &self,
        ctx: &RequestContext,
        filters: &ListFilters,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<BlobMetadata>, i64), BlobServiceError>;

    /// A presigned URL for direct access to `blob_id`, or `None` when the backend has none.
    async fn generate_presigned_url(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
        operation: &str,
        expires_after: Duration,
    ) -> Result<Option<String>, BlobServiceError>;
}
