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

//! A blob service that records the scope of every call, for tests of who may reach what.

use async_trait::async_trait;
use chrono::Duration;
use plexspaces_common::blob::{BlobServiceError, BlobServiceTrait, ListFilters, UploadBlobParams};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::storage::v1::{BlobErrorCode, BlobMetadata};
use std::sync::Mutex;

/// What one call arrived with: tenant, namespace and the admin flag.
pub type Scope = (String, String, bool);

/// A blob service with no blobs: lists are empty, presigned URLs are `None`, every other call
/// is `NotFound`. Each call appends its [`Scope`] to `scopes`.
#[derive(Debug, Default)]
pub struct ScopeRecordingBlobService {
    /// The scope of every call, in order.
    pub scopes: Mutex<Vec<Scope>>,
}

impl ScopeRecordingBlobService {
    fn record(&self, ctx: &RequestContext) {
        let scope = (
            ctx.tenant_id().to_string(),
            ctx.namespace().to_string(),
            ctx.is_admin(),
        );
        self.scopes.lock().unwrap().push(scope);
    }

    fn not_found() -> BlobServiceError {
        BlobServiceError::new(BlobErrorCode::BlobErrorNotFound, "no such blob")
    }
}

#[async_trait]
impl BlobServiceTrait for ScopeRecordingBlobService {
    async fn upload_blob(
        &self,
        ctx: &RequestContext,
        _: UploadBlobParams,
    ) -> Result<BlobMetadata, BlobServiceError> {
        self.record(ctx);
        Err(Self::not_found())
    }

    async fn download_blob(
        &self,
        ctx: &RequestContext,
        _: &str,
    ) -> Result<Vec<u8>, BlobServiceError> {
        self.record(ctx);
        Err(Self::not_found())
    }

    async fn get_metadata(
        &self,
        ctx: &RequestContext,
        _: &str,
    ) -> Result<BlobMetadata, BlobServiceError> {
        self.record(ctx);
        Err(Self::not_found())
    }

    async fn get_metadata_by_name(
        &self,
        ctx: &RequestContext,
        _: &str,
    ) -> Result<Option<BlobMetadata>, BlobServiceError> {
        self.record(ctx);
        Ok(None)
    }

    async fn download_blob_by_name(
        &self,
        ctx: &RequestContext,
        _: &str,
    ) -> Result<Vec<u8>, BlobServiceError> {
        self.record(ctx);
        Err(Self::not_found())
    }

    async fn delete_blob(&self, ctx: &RequestContext, _: &str) -> Result<(), BlobServiceError> {
        self.record(ctx);
        Err(Self::not_found())
    }

    async fn delete_blob_by_name(
        &self,
        ctx: &RequestContext,
        _: &str,
    ) -> Result<(), BlobServiceError> {
        self.record(ctx);
        Err(Self::not_found())
    }

    async fn list_blobs(
        &self,
        ctx: &RequestContext,
        _: &ListFilters,
        _: i64,
        _: i64,
    ) -> Result<(Vec<BlobMetadata>, i64), BlobServiceError> {
        self.record(ctx);
        Ok((vec![], 0))
    }

    async fn generate_presigned_url(
        &self,
        ctx: &RequestContext,
        _: &str,
        _: &str,
        _: Duration,
    ) -> Result<Option<String>, BlobServiceError> {
        self.record(ctx);
        Ok(None)
    }
}
