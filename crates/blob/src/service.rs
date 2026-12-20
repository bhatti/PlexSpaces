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

//! Blob storage service implementation
//!
//! Binary data lives in an object store under `{prefix}/{tenant}/{namespace}/{blob_id}`;
//! metadata lives in a [`BlobRepository`]. Every operation is scoped to the exact
//! `(tenant, namespace)` of the caller's [`RequestContext`].

use chrono::{DateTime, Duration, Utc};
use object_store::{GetResult, ObjectStore, ObjectStoreExt};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use ulid::Ulid;

use crate::{
    helpers::{datetime_to_timestamp, expiry_from, get_storage_path, require_tenant},
    BlobConfigExt, BlobError, BlobRepository, BlobResult,
};
use plexspaces_common::blob::{
    BlobServiceError, BlobServiceTrait, ListFilters, UploadBlobParams,
};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::storage::v1::{BlobConfig, BlobMetadata};

/// Longest blob name, in bytes (the limit of `BlobMetadata.name`).
const MAX_NAME_BYTES: usize = 512;

/// Blob storage service
pub struct BlobService {
    config: BlobConfig,
    object_store: Arc<dyn ObjectStore>,
    repository: Arc<dyn BlobRepository>,
}

/// Object-store prefix of `config`, defaulting to `$HOME/plexspaces/blob`.
fn resolve_prefix(config: &BlobConfig) -> String {
    if !config.prefix.is_empty() {
        return config.prefix.clone();
    }
    std::env::var("HOME")
        .map(|h| format!("{h}/plexspaces/blob"))
        .unwrap_or_else(|_| "/tmp/plexspaces/blob".to_string())
}

impl BlobService {
    /// Create new blob service with custom object store (for testing)
    pub fn with_object_store(
        mut config: BlobConfig,
        object_store: Arc<dyn ObjectStore>,
        repository: Arc<dyn BlobRepository>,
    ) -> Self {
        config.prefix = resolve_prefix(&config);
        Self {
            config,
            object_store,
            repository,
        }
    }

    /// Create new blob service, building the object store from `config`.
    ///
    /// For the `s3` and `embedded` backends (with the `s3-backend` feature) the bucket is
    /// created when it does not exist.
    pub async fn new(
        mut config: BlobConfig,
        repository: Arc<dyn BlobRepository>,
    ) -> BlobResult<Self> {
        config.validate()?;
        let prefix = resolve_prefix(&config);

        // Credentials may come from the environment when the config leaves them empty.
        let mut resolved = config.clone();
        resolved.access_key_id = config.get_access_key_id().unwrap_or_default();
        resolved.secret_access_key = config.get_secret_access_key().unwrap_or_default();
        let object_store = plexspaces_keyvalue::blob::build_object_store(&resolved)
            .map_err(|e| BlobError::ConfigError(e.to_string()))?;
        if config.backend == "local" {
            std::fs::create_dir_all(&prefix).map_err(|e| {
                BlobError::ConfigError(format!("Failed to create blob directory '{prefix}': {e}"))
            })?;
        }

        #[cfg(feature = "s3-backend")]
        if matches!(config.backend.as_str(), "s3" | "embedded") {
            crate::bucket::ensure_bucket_exists(&config).await?;
        }

        tracing::info!(
            backend = %config.backend,
            bucket = %config.bucket,
            endpoint = %if config.endpoint.is_empty() { "(default)" } else { config.endpoint.as_str() },
            prefix = %prefix,
            use_ssl = config.use_ssl,
            "Blob storage initialized"
        );

        config.prefix = prefix;
        Ok(Self {
            config,
            object_store,
            repository,
        })
    }

    /// Upload a blob
    ///
    /// A blob is identified by its name within the caller's scope: uploading a name that already
    /// exists replaces that blob, with the new content and the new attributes (kind, group,
    /// content type, tags, metadata, expiry), even when the bytes are identical. The replacement
    /// always gets a new `blob_id`. The new object is stored before the metadata row is swapped,
    /// so a failed upload never loses the previous version; the repository replaces the row
    /// atomically, so concurrent uploads of one name leave exactly one live blob (see
    /// [`BlobRepository::save`]). The replaced object is removed afterwards; if that fails it is
    /// logged and left behind as an unreferenced object.
    ///
    /// Empty content is a valid blob.
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `params` - Upload parameters (name, data, content type, metadata, etc.)
    ///
    /// ## Errors
    /// `InvalidInput` for an empty or over-long name, or a negative or unrepresentable
    /// `expires_after`.
    pub async fn upload_blob(
        &self,
        ctx: &RequestContext,
        params: UploadBlobParams,
    ) -> BlobResult<BlobMetadata> {
        require_tenant(ctx)?;
        if params.name.is_empty() {
            return Err(BlobError::InvalidInput("name cannot be empty".to_string()));
        }
        if params.name.len() > MAX_NAME_BYTES {
            return Err(BlobError::InvalidInput(format!(
                "name cannot exceed {MAX_NAME_BYTES} bytes"
            )));
        }
        let now = Utc::now();
        let expires_at = params
            .expires_after
            .map(|after| expiry_from(now, after))
            .transpose()?;
        let sha256 = hex::encode(Sha256::digest(&params.data));

        let metadata = Self::new_metadata(ctx, &params, sha256, now, expires_at);
        let path = get_storage_path(&metadata, &self.config.prefix);
        self.object_store
            .put(&path, params.data.into())
            .await
            .map_err(|e| BlobError::StorageError(format!("Failed to upload blob: {e}")))?;

        let replaced = match self.repository.save(ctx, &metadata).await {
            Ok(replaced) => replaced,
            Err(e) => {
                if let Err(cleanup) = self.delete_object(&metadata).await {
                    tracing::warn!(blob_id = %metadata.blob_id, error = %cleanup, "Failed to remove object after metadata save failed");
                }
                return Err(e);
            }
        };

        for old in replaced {
            if let Err(e) = self.delete_object(&old).await {
                tracing::warn!(blob_id = %old.blob_id, error = %e, "Failed to remove replaced blob object");
            }
        }
        Ok(metadata)
    }

    fn new_metadata(
        ctx: &RequestContext,
        params: &UploadBlobParams,
        sha256: String,
        now: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> BlobMetadata {
        BlobMetadata {
            blob_id: Ulid::new().to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            name: params.name.clone(),
            sha256,
            content_type: params.content_type.clone().unwrap_or_default(),
            content_length: params.data.len() as i64,
            etag: String::new(),
            blob_group: params.blob_group.clone().unwrap_or_default(),
            kind: params.kind.clone().unwrap_or_default(),
            metadata: params.metadata.clone(),
            tags: params.tags.clone(),
            expires_at: expires_at.map(datetime_to_timestamp),
            created_at: Some(datetime_to_timestamp(now)),
            updated_at: Some(datetime_to_timestamp(now)),
        }
    }

    /// Delete the object backing `metadata`; an already missing object counts as deleted.
    async fn delete_object(&self, metadata: &BlobMetadata) -> BlobResult<()> {
        let path = get_storage_path(metadata, &self.config.prefix);
        match self.object_store.delete(&path).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(BlobError::StorageError(format!(
                "Failed to delete blob: {e}"
            ))),
        }
    }

    /// Delete the object, then its metadata row.
    ///
    /// If the row delete fails the row is left without data (downloads fail), but the caller can
    /// retry: [`Self::delete_object`] treats an already missing object as deleted, so the retry
    /// completes. The reverse order would leave an unreferenced object that nothing could ever
    /// find again.
    async fn remove_blob(&self, ctx: &RequestContext, metadata: &BlobMetadata) -> BlobResult<()> {
        self.delete_object(metadata).await?;
        self.repository.delete(ctx, &metadata.blob_id).await
    }

    /// Delay before the node's next [`reap_expired`](Self::reap_expired) call: the configured
    /// interval spread by the configured jitter; `unit` is uniform in `[0, 1)`.
    pub fn expiry_sweep_delay(&self, unit: f64) -> std::time::Duration {
        self.config.expiry_sweep_delay(unit)
    }

    /// Removes every expired blob (object, then row) and returns how many were removed.
    ///
    /// Reads already treat an expired blob as absent, so this only reclaims space; it is safe to
    /// run concurrently from several nodes and to repeat after a crash, because the object is
    /// removed before the row and a missing object counts as removed. Each blob is removed in
    /// its own `(tenant, namespace)` scope, so the sweep never widens a scope. A blob that
    /// cannot be removed is logged and retried by the next sweep; a batch that removes nothing
    /// ends the sweep so a persistent failure cannot spin it. Rows are listed oldest first, so
    /// when at least a whole batch of them fails permanently (say, an object-store permission
    /// error) newer expired rows wait until those are fixed; each failure is logged. The count
    /// is approximate on DynamoDB, whose expiry index is eventually consistent: a row removed a
    /// moment ago can be listed and removed (harmlessly) once more.
    pub async fn reap_expired(&self) -> BlobResult<usize> {
        let batch = self.config.expiry_sweep_batch();
        let mut removed = 0;
        loop {
            let expired = self.repository.list_expired(Utc::now(), batch).await?;
            if expired.is_empty() {
                return Ok(removed);
            }
            let mut removed_in_batch = 0;
            for metadata in &expired {
                let scope = RequestContext::new_without_auth(
                    metadata.tenant_id.clone(),
                    metadata.namespace.clone(),
                );
                match self.remove_blob(&scope, metadata).await {
                    Ok(()) => removed_in_batch += 1,
                    Err(e) => tracing::warn!(
                        blob_id = %metadata.blob_id,
                        error = %e,
                        "Failed to remove an expired blob; the next sweep retries it"
                    ),
                }
            }
            metrics::counter!("plexspaces_blob_expired_removed_total")
                .increment(removed_in_batch as u64);
            removed += removed_in_batch;
            if removed_in_batch == 0 || (expired.len() as i64) < batch {
                return Ok(removed);
            }
        }
    }

    /// Download a blob
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `blob_id` - Blob identifier
    pub async fn download_blob(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<Vec<u8>> {
        let (_, object) = self.open_blob(ctx, blob_id).await?;
        let bytes = object
            .bytes()
            .await
            .map_err(|e| BlobError::StorageError(format!("Failed to read blob bytes: {e}")))?;
        Ok(bytes.to_vec())
    }

    /// Open a blob for streaming: its metadata and the object-store reader.
    ///
    /// Use `GetResult::into_stream` to read the content in chunks without buffering it whole.
    pub async fn open_blob(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> BlobResult<(BlobMetadata, GetResult)> {
        let metadata = self.get_metadata(ctx, blob_id).await?;
        let path = get_storage_path(&metadata, &self.config.prefix);
        let object = self
            .object_store
            .get(&path)
            .await
            .map_err(|e| BlobError::StorageError(format!("Failed to download blob: {e}")))?;
        Ok((metadata, object))
    }

    /// Get blob metadata
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `blob_id` - Blob identifier
    pub async fn get_metadata(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> BlobResult<BlobMetadata> {
        require_tenant(ctx)?;
        self.repository
            .get(ctx, blob_id)
            .await?
            .ok_or_else(|| BlobError::NotFound(blob_id.to_string()))
    }

    /// Get blob metadata by name (exact, case-sensitive match)
    ///
    /// This function finds a blob by its user-friendly name (e.g., "assets/images/logo.png").
    /// It's useful for WASM actors that use paths as blob identifiers.
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `name` - Blob name (exact match)
    pub async fn get_metadata_by_name(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> BlobResult<Option<BlobMetadata>> {
        require_tenant(ctx)?;
        let filters = ListFilters {
            name: Some(name.to_string()),
            ..Default::default()
        };
        let (mut newest, _) = self.repository.list(ctx, &filters, 1, 0).await?;
        Ok(newest.pop())
    }

    /// Download a blob by name (exact match)
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `name` - Blob name (exact match)
    pub async fn download_blob_by_name(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> BlobResult<Vec<u8>> {
        let metadata = self
            .get_metadata_by_name(ctx, name)
            .await?
            .ok_or_else(|| BlobError::NotFound(name.to_string()))?;
        self.download_blob(ctx, &metadata.blob_id).await
    }

    /// Delete a blob by name (exact match)
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `name` - Blob name (exact match)
    pub async fn delete_blob_by_name(&self, ctx: &RequestContext, name: &str) -> BlobResult<()> {
        let metadata = self
            .get_metadata_by_name(ctx, name)
            .await?
            .ok_or_else(|| BlobError::NotFound(name.to_string()))?;
        self.remove_blob(ctx, &metadata).await
    }

    /// List blobs, newest first
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `filters` - Filter criteria
    /// * `limit` - Maximum number of results (positive)
    /// * `offset` - Number of results to skip (non-negative)
    ///
    /// ## Returns
    /// The requested window and the total number of matching blobs.
    pub async fn list_blobs(
        &self,
        ctx: &RequestContext,
        filters: &ListFilters,
        limit: i64,
        offset: i64,
    ) -> BlobResult<(Vec<BlobMetadata>, i64)> {
        require_tenant(ctx)?;
        self.repository.list(ctx, filters, limit, offset).await
    }

    /// Delete a blob
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `blob_id` - Blob identifier
    pub async fn delete_blob(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<()> {
        let metadata = self.get_metadata(ctx, blob_id).await?;
        self.remove_blob(ctx, &metadata).await
    }

    /// Generate a presigned URL for direct client access.
    ///
    /// Only the `s3` and `embedded` backends support presigned URLs, and only when built with
    /// the `s3-backend` feature; every other configuration yields `Ok(None)`.
    ///
    /// ## Arguments
    /// * `ctx` - Request context (required for tenant isolation)
    /// * `blob_id` - Blob identifier
    /// * `operation` - Operation type ("GET" or "PUT")
    /// * `expires_after` - Expiration duration
    pub async fn generate_presigned_url(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
        operation: &str,
        expires_after: Duration,
    ) -> BlobResult<Option<String>> {
        let metadata = self.get_metadata(ctx, blob_id).await?;

        #[cfg(feature = "s3-backend")]
        if matches!(self.config.backend.as_str(), "s3" | "embedded") {
            let key = get_storage_path(&metadata, &self.config.prefix);
            return crate::presigned::generate_presigned_url(
                &self.config,
                key.as_ref(),
                operation,
                expires_after,
            )
            .await
            .map(Some);
        }

        #[cfg(not(feature = "s3-backend"))]
        let _ = (metadata, operation, expires_after);
        Ok(None)
    }
}

/// The node-facing contract: the inherent methods, with failures as the proto code and a
/// caller-safe message (backend detail is logged by `BlobError::caller_message`, not carried).
#[async_trait::async_trait]
impl BlobServiceTrait for BlobService {
    async fn upload_blob(
        &self,
        ctx: &RequestContext,
        params: UploadBlobParams,
    ) -> Result<BlobMetadata, BlobServiceError> {
        Ok(BlobService::upload_blob(self, ctx, params).await?)
    }

    async fn download_blob(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> Result<Vec<u8>, BlobServiceError> {
        Ok(BlobService::download_blob(self, ctx, blob_id).await?)
    }

    async fn get_metadata(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> Result<BlobMetadata, BlobServiceError> {
        Ok(BlobService::get_metadata(self, ctx, blob_id).await?)
    }

    async fn get_metadata_by_name(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<Option<BlobMetadata>, BlobServiceError> {
        Ok(BlobService::get_metadata_by_name(self, ctx, name).await?)
    }

    async fn download_blob_by_name(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<Vec<u8>, BlobServiceError> {
        Ok(BlobService::download_blob_by_name(self, ctx, name).await?)
    }

    async fn delete_blob(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> Result<(), BlobServiceError> {
        Ok(BlobService::delete_blob(self, ctx, blob_id).await?)
    }

    async fn delete_blob_by_name(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<(), BlobServiceError> {
        Ok(BlobService::delete_blob_by_name(self, ctx, name).await?)
    }

    async fn list_blobs(
        &self,
        ctx: &RequestContext,
        filters: &ListFilters,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<BlobMetadata>, i64), BlobServiceError> {
        Ok(BlobService::list_blobs(self, ctx, filters, limit, offset).await?)
    }

    async fn generate_presigned_url(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
        operation: &str,
        expires_after: Duration,
    ) -> Result<Option<String>, BlobServiceError> {
        Ok(BlobService::generate_presigned_url(self, ctx, blob_id, operation, expires_after)
            .await?)
    }
}
