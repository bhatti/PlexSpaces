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

//! Repository trait and implementations for blob metadata storage

use crate::{BlobError, BlobResult};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
pub use plexspaces_common::blob::ListFilters;
use plexspaces_common::RequestContext;
use plexspaces_proto::storage::v1::BlobMetadata;

/// Repository trait for blob metadata storage
///
/// Every operation but [`list_expired`](BlobRepository::list_expired) is scoped to exactly the
/// `(tenant_id, namespace)` of the [`RequestContext`]. An empty namespace is an ordinary scope
/// of its own, never a tenant-wide wildcard, and no context (admin or internal included) can
/// read or change another scope's rows.
///
/// A blob whose `expires_at` has passed does not exist for `get` and `list`; its row stays until
/// the reaper removes it, so a read never depends on how recently the reaper ran.
#[async_trait]
pub trait BlobRepository: Send + Sync {
    /// Get blob metadata by ID within the context's tenant and namespace.
    async fn get(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<Option<BlobMetadata>>;

    /// Save blob metadata, replacing every other blob with the same name in the scope.
    ///
    /// A blob name is unique within `(tenant_id, namespace)`. The metadata's `tenant_id` and
    /// `namespace` must match the context. Returns the metadata of the blobs this call
    /// replaced, whose stored objects the caller must remove; a blob replaced by a concurrent
    /// save is reported by that save, never twice. A backend that cannot enforce the unique name
    /// atomically (DynamoDB) keeps the newest blob of the name, so it reports the saved blob
    /// itself when a newer one already exists.
    async fn save(
        &self,
        ctx: &RequestContext,
        metadata: &BlobMetadata,
    ) -> BlobResult<Vec<BlobMetadata>>;

    /// Delete blob metadata by ID within the context's tenant and namespace.
    async fn delete(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<()>;

    /// List blobs matching `filters`, newest first (`created_at` descending, then `blob_id`
    /// descending), within the context's tenant and namespace.
    ///
    /// `page_size` must be positive and `offset` non-negative. Returns the requested window
    /// and the total number of matching blobs.
    async fn list(
        &self,
        ctx: &RequestContext,
        filters: &ListFilters,
        page_size: i64,
        offset: i64,
    ) -> BlobResult<(Vec<BlobMetadata>, i64)>;

    /// Up to `limit` blobs of any scope whose `expires_at` is at or before `now`, oldest expiry
    /// first.
    ///
    /// The one operation that reads across scopes: only the reaper may call it, to find rows
    /// whose objects must be removed. It never changes a row; the reaper removes each blob
    /// through [`delete`](BlobRepository::delete) in the blob's own scope, so a crash between
    /// the object and the row only repeats the removal on the next pass.
    async fn list_expired(&self, now: DateTime<Utc>, limit: i64) -> BlobResult<Vec<BlobMetadata>>;
}

/// Rejects a page window that cannot be served: `page_size` must be positive, `offset` non-negative.
pub fn validate_page(page_size: i64, offset: i64) -> BlobResult<()> {
    if page_size < 1 {
        return Err(BlobError::InvalidInput(format!(
            "page_size must be positive, got {page_size}"
        )));
    }
    if offset < 0 {
        return Err(BlobError::InvalidInput(format!(
            "offset must be non-negative, got {offset}"
        )));
    }
    Ok(())
}

#[cfg(feature = "sql-backend")]
#[path = "repository/sql.rs"]
pub mod sql;

#[cfg(feature = "ddb-backend")]
#[path = "repository/ddb_schema.rs"]
mod ddb_schema;

#[cfg(feature = "ddb-backend")]
#[path = "repository/ddb.rs"]
pub mod ddb;

#[cfg(feature = "ddb-backend")]
pub use ddb::DynamoDBBlobRepository;
