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

//! Blob storage capability facet: tenant-scoped object storage for native actors.
//!
//! ## Purpose
//! Gives a native actor the blob access a WASM guest gets through the `host-blob` calls:
//! whole objects by name, in the actor's own tenant and namespace, through the node's blob
//! service.
//!
//! ## Design decisions
//! - The facet is a thin layer over the node's [`BlobServiceTrait`]: one storage path and one
//!   tenant check. Config only narrows it: `key_prefix` (prepended to every name, stripped from
//!   returned metadata) and `max_object_bytes`. Rejected: a store handle per facet (it would
//!   bypass the node's tenant scoping and limits).
//! - Objects move whole and are capped (`max_object_bytes`, default 16 MiB), so one actor
//!   cannot hold unbounded memory; a download checks the stored size before it reads. Streaming
//!   comes with the streaming facet, which defines the stream contract once.
//! - Attaching without a tenant fails, like every capability facet.
//!
//! ## Example
//! ```rust,ignore
//! let blobs = container.facet::<BlobStorageFacet>()?;
//! blobs.put("report.json", bytes, Some("application/json".into())).await?;
//! let bytes = blobs.get("report.json").await?;
//! ```

use crate::capabilities::attach_scope;
use crate::{Facet, FacetError};
use async_trait::async_trait;
use plexspaces_common::blob::{BlobServiceError, BlobServiceTrait, ListFilters, UploadBlobParams};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::storage::v1::{BlobErrorCode, BlobMetadata};
use serde::Deserialize;
use std::sync::Arc;

/// Default priority for the blob storage facet.
pub const BLOB_STORAGE_FACET_DEFAULT_PRIORITY: i32 = 20;

/// Largest object the facet moves unless configured otherwise.
pub const DEFAULT_MAX_OBJECT_BYTES: u64 = 16 * 1024 * 1024;

/// Most names one `list` returns.
pub const MAX_LIST_LIMIT: usize = 1000;

/// Facet configuration; every key has a default, so `{}` is valid. An unknown key is refused: a
/// typo must not silently drop the prefix or the size cap.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BlobStorageFacetConfig {
    /// Prepended to every name the actor uses (empty: none), so it must end in `/`: without the
    /// separator `app1` would also cover `app10/..`. A naming partition inside the actor's
    /// tenant and namespace, not an access boundary: other actors of that scope can read it.
    pub key_prefix: String,
    /// Largest object `put` accepts and `get` returns.
    pub max_object_bytes: u64,
}

impl Default for BlobStorageFacetConfig {
    fn default() -> Self {
        Self {
            key_prefix: String::new(),
            max_object_bytes: DEFAULT_MAX_OBJECT_BYTES,
        }
    }
}

/// Why a [`BlobStorageFacet`] call failed.
#[derive(Debug, thiserror::Error)]
pub enum BlobStorageFacetError {
    /// The facet was never attached to an actor, so it has no tenant to act for.
    #[error("blob_storage facet is not attached")]
    NotAttached,

    /// The object is larger than `max_object_bytes`.
    #[error("object of {size} bytes exceeds the limit of {limit} bytes")]
    TooLarge {
        /// The object's size in bytes.
        size: u64,
        /// The configured limit.
        limit: u64,
    },

    /// The object name is empty.
    #[error("object name must not be empty")]
    EmptyName,

    /// The blob service refused or failed the call.
    #[error(transparent)]
    Service(#[from] BlobServiceError),
}

impl BlobStorageFacetError {
    /// Whether the object does not exist.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Service(error) if error.is_not_found())
    }
}

/// Facet that stores and reads whole objects through the node's blob service, in the scope the
/// actor runs under; see the module documentation.
pub struct BlobStorageFacet {
    service: Arc<dyn BlobServiceTrait>,
    config: serde_json::Value,
    settings: BlobStorageFacetConfig,
    priority: i32,
    /// The actor's scope, set on attach.
    ctx: Option<RequestContext>,
}

impl BlobStorageFacet {
    /// Creates the facet over the node's blob service.
    ///
    /// # Errors
    /// [`FacetError::InvalidConfig`] for an unknown key, a key of the wrong type or a
    /// `key_prefix` that does not end in `/`.
    pub fn new(
        service: Arc<dyn BlobServiceTrait>,
        config: serde_json::Value,
        priority: i32,
    ) -> Result<Self, FacetError> {
        let settings =
            crate::capabilities::parse_settings::<BlobStorageFacetConfig>("blob_storage", &config)?;
        if !settings.key_prefix.is_empty() && !settings.key_prefix.ends_with('/') {
            return Err(FacetError::InvalidConfig(
                "blob_storage config: key_prefix must end in '/'".into(),
            ));
        }
        Ok(Self {
            service,
            config,
            settings,
            priority,
            ctx: None,
        })
    }

    fn scope(&self) -> Result<&RequestContext, BlobStorageFacetError> {
        self.ctx.as_ref().ok_or(BlobStorageFacetError::NotAttached)
    }

    fn stored_name(&self, name: &str) -> Result<String, BlobStorageFacetError> {
        if name.is_empty() {
            return Err(BlobStorageFacetError::EmptyName);
        }
        Ok(format!("{}{name}", self.settings.key_prefix))
    }

    /// The metadata as the actor sees it: the facet's prefix is not part of the name.
    fn visible(&self, mut metadata: BlobMetadata) -> BlobMetadata {
        if let Some(rest) = metadata.name.strip_prefix(&self.settings.key_prefix) {
            metadata.name = rest.to_string();
        }
        metadata
    }

    fn check_size(&self, size: u64) -> Result<(), BlobStorageFacetError> {
        let limit = self.settings.max_object_bytes;
        if size > limit {
            return Err(BlobStorageFacetError::TooLarge { size, limit });
        }
        Ok(())
    }

    /// Stores `data` under `name`, replacing an object of that name.
    ///
    /// # Errors
    /// `NotAttached` before attach, `TooLarge` above `max_object_bytes` (nothing is stored),
    /// `Service` for the blob service's own failures.
    pub async fn put(
        &self,
        name: &str,
        data: Vec<u8>,
        content_type: Option<String>,
    ) -> Result<BlobMetadata, BlobStorageFacetError> {
        let ctx = self.scope()?;
        self.check_size(data.len() as u64)?;
        let params = UploadBlobParams {
            name: self.stored_name(name)?,
            data: data.into(),
            content_type,
            ..Default::default()
        };
        Ok(self.visible(self.service.upload_blob(ctx, params).await?))
    }

    /// The content of the object `name`.
    ///
    /// # Errors
    /// `NotAttached`, `TooLarge` when the stored object exceeds `max_object_bytes` (nothing is
    /// read), `Service` (`is_not_found()` for a missing object).
    pub async fn get(&self, name: &str) -> Result<Vec<u8>, BlobStorageFacetError> {
        let ctx = self.scope()?;
        let stored = self.stored_name(name)?;
        let metadata = self
            .service
            .get_metadata_by_name(ctx, &stored)
            .await?
            .ok_or_else(|| {
                BlobServiceError::new(BlobErrorCode::BlobErrorNotFound, "no such blob")
            })?;
        // A negative length is corrupt metadata: refuse rather than read an unbounded object.
        let size = u64::try_from(metadata.content_length).map_err(|_| {
            BlobServiceError::new(
                BlobErrorCode::BlobErrorInternal,
                "stored object size is invalid",
            )
        })?;
        self.check_size(size)?;
        Ok(self.service.download_blob(ctx, &metadata.blob_id).await?)
    }

    /// The metadata of the object `name`, or `None` when there is none.
    pub async fn metadata(
        &self,
        name: &str,
    ) -> Result<Option<BlobMetadata>, BlobStorageFacetError> {
        let ctx = self.scope()?;
        let stored = self.stored_name(name)?;
        let found = self.service.get_metadata_by_name(ctx, &stored).await?;
        Ok(found.map(|metadata| self.visible(metadata)))
    }

    /// Deletes the object `name`.
    ///
    /// # Errors
    /// `NotAttached`, `Service` (`is_not_found()` when it did not exist).
    pub async fn delete(&self, name: &str) -> Result<(), BlobStorageFacetError> {
        let ctx = self.scope()?;
        let stored = self.stored_name(name)?;
        Ok(self.service.delete_blob_by_name(ctx, &stored).await?)
    }

    /// The metadata of up to `limit` objects whose name starts with `prefix`, newest first
    /// (`limit` is capped at [`MAX_LIST_LIMIT`]; one page, paging comes with the streaming facet).
    pub async fn list(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<BlobMetadata>, BlobStorageFacetError> {
        let ctx = self.scope()?;
        let filters = ListFilters {
            name_prefix: Some(format!("{}{prefix}", self.settings.key_prefix)),
            ..Default::default()
        };
        let limit = limit.clamp(1, MAX_LIST_LIMIT) as i64;
        let (rows, _total) = self.service.list_blobs(ctx, &filters, limit, 0).await?;
        Ok(rows
            .into_iter()
            .map(|metadata| self.visible(metadata))
            .collect())
    }
}

#[async_trait]
impl Facet for BlobStorageFacet {
    fn facet_type(&self) -> &str {
        "blob_storage"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        config: serde_json::Value,
    ) -> Result<(), FacetError> {
        let (tenant_id, namespace) = attach_scope("BlobStorageFacet", &config)?;
        self.ctx = Some(RequestContext::new_without_auth(tenant_id, namespace));
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.ctx = None;
        Ok(())
    }

    fn get_config(&self) -> serde_json::Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// In-memory blobs keyed by (tenant, namespace, name); records nothing else.
    #[derive(Default)]
    struct MemoryBlobs {
        blobs: Mutex<HashMap<(String, String, String), Vec<u8>>>,
        downloads: Mutex<usize>,
        /// Makes the metadata report a negative length.
        corrupt: std::sync::atomic::AtomicBool,
    }

    impl MemoryBlobs {
        fn key(ctx: &RequestContext, name: &str) -> (String, String, String) {
            (
                ctx.tenant_id().to_string(),
                ctx.namespace().to_string(),
                name.to_string(),
            )
        }

        fn meta(name: &str, data: &[u8]) -> BlobMetadata {
            BlobMetadata {
                blob_id: format!("id-{name}"),
                name: name.to_string(),
                content_length: data.len() as i64,
                ..Default::default()
            }
        }

        fn not_found() -> BlobServiceError {
            BlobServiceError::new(BlobErrorCode::BlobErrorNotFound, "no such blob")
        }
    }

    #[async_trait]
    impl BlobServiceTrait for MemoryBlobs {
        async fn upload_blob(
            &self,
            ctx: &RequestContext,
            params: UploadBlobParams,
        ) -> Result<BlobMetadata, BlobServiceError> {
            let meta = Self::meta(&params.name, &params.data);
            self.blobs
                .lock()
                .unwrap()
                .insert(Self::key(ctx, &params.name), params.data.to_vec());
            Ok(meta)
        }
        async fn download_blob(
            &self,
            ctx: &RequestContext,
            blob_id: &str,
        ) -> Result<Vec<u8>, BlobServiceError> {
            *self.downloads.lock().unwrap() += 1;
            let name = blob_id.trim_start_matches("id-");
            let blobs = self.blobs.lock().unwrap();
            blobs
                .get(&Self::key(ctx, name))
                .cloned()
                .ok_or_else(Self::not_found)
        }
        async fn get_metadata(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> Result<BlobMetadata, BlobServiceError> {
            Err(Self::not_found())
        }
        async fn get_metadata_by_name(
            &self,
            ctx: &RequestContext,
            name: &str,
        ) -> Result<Option<BlobMetadata>, BlobServiceError> {
            let blobs = self.blobs.lock().unwrap();
            let corrupt = self.corrupt.load(std::sync::atomic::Ordering::SeqCst);
            Ok(blobs.get(&Self::key(ctx, name)).map(|data| {
                let mut meta = Self::meta(name, data);
                if corrupt {
                    meta.content_length = -1;
                }
                meta
            }))
        }
        async fn download_blob_by_name(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> Result<Vec<u8>, BlobServiceError> {
            Err(Self::not_found())
        }
        async fn delete_blob(&self, _: &RequestContext, _: &str) -> Result<(), BlobServiceError> {
            Err(Self::not_found())
        }
        async fn delete_blob_by_name(
            &self,
            ctx: &RequestContext,
            name: &str,
        ) -> Result<(), BlobServiceError> {
            let removed = self.blobs.lock().unwrap().remove(&Self::key(ctx, name));
            removed.map(|_| ()).ok_or_else(Self::not_found)
        }
        async fn list_blobs(
            &self,
            ctx: &RequestContext,
            filters: &ListFilters,
            limit: i64,
            _: i64,
        ) -> Result<(Vec<BlobMetadata>, i64), BlobServiceError> {
            let prefix = filters.name_prefix.clone().unwrap_or_default();
            let blobs = self.blobs.lock().unwrap();
            let mut rows: Vec<BlobMetadata> = blobs
                .iter()
                .filter(|((tenant, ns, name), _)| {
                    tenant == ctx.tenant_id() && ns == ctx.namespace() && name.starts_with(&prefix)
                })
                .map(|((_, _, name), data)| Self::meta(name, data))
                .collect();
            rows.sort_by(|a, b| a.name.cmp(&b.name));
            let total = rows.len() as i64;
            rows.truncate(limit as usize);
            Ok((rows, total))
        }
        async fn generate_presigned_url(
            &self,
            _: &RequestContext,
            _: &str,
            _: &str,
            _: chrono::Duration,
        ) -> Result<Option<String>, BlobServiceError> {
            Ok(None)
        }
    }

    async fn attached(
        store: &Arc<MemoryBlobs>,
        tenant: &str,
        config: serde_json::Value,
    ) -> BlobStorageFacet {
        let mut facet = BlobStorageFacet::new(store.clone(), config, 20).unwrap();
        facet
            .on_attach("a@n", json!({"_tenant_id": tenant, "_namespace": "ns"}))
            .await
            .unwrap();
        facet
    }

    #[tokio::test]
    async fn objects_round_trip_and_are_deleted() {
        let store = Arc::new(MemoryBlobs::default());
        let facet = attached(&store, "acme", json!({})).await;
        facet.put("a.txt", b"hello".to_vec(), None).await.unwrap();
        assert_eq!(facet.get("a.txt").await.unwrap(), b"hello");
        assert_eq!(
            facet
                .metadata("a.txt")
                .await
                .unwrap()
                .unwrap()
                .content_length,
            5
        );
        facet.delete("a.txt").await.unwrap();
        assert!(facet.get("a.txt").await.unwrap_err().is_not_found());
        assert!(facet.delete("a.txt").await.unwrap_err().is_not_found());
        assert!(facet.metadata("a.txt").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn tenants_never_see_each_others_objects() {
        let store = Arc::new(MemoryBlobs::default());
        let acme = attached(&store, "acme", json!({})).await;
        let globex = attached(&store, "globex", json!({})).await;
        acme.put("secret", b"acme".to_vec(), None).await.unwrap();
        assert!(globex.get("secret").await.unwrap_err().is_not_found());
        assert!(globex.list("", 10).await.unwrap().is_empty());
        assert_eq!(acme.list("", 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_prefix_is_applied_and_hidden() {
        let store = Arc::new(MemoryBlobs::default());
        let facet = attached(&store, "acme", json!({"key_prefix": "app1/"})).await;
        let stored = facet.put("a.txt", b"x".to_vec(), None).await.unwrap();
        assert_eq!(stored.name, "a.txt");
        let keys: Vec<String> = store
            .blobs
            .lock()
            .unwrap()
            .keys()
            .map(|(_, _, name)| name.clone())
            .collect();
        assert_eq!(keys, ["app1/a.txt"]);
        let listed = facet.list("", 10).await.unwrap();
        assert_eq!(
            listed.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["a.txt"]
        );
    }

    #[tokio::test]
    async fn the_size_cap_refuses_before_storing_or_reading() {
        let store = Arc::new(MemoryBlobs::default());
        let capped = attached(&store, "acme", json!({"max_object_bytes": 4})).await;
        let error = capped.put("big", vec![0; 5], None).await.unwrap_err();
        let too_large = matches!(error, BlobStorageFacetError::TooLarge { size: 5, limit: 4 });
        assert!(too_large, "{error:?}");
        assert!(store.blobs.lock().unwrap().is_empty(), "nothing was stored");

        // An object stored by someone else under a bigger cap is not read into memory.
        let open = attached(&store, "acme", json!({})).await;
        open.put("big", vec![0; 5], None).await.unwrap();
        let error = capped.get("big").await.unwrap_err();
        assert!(
            matches!(error, BlobStorageFacetError::TooLarge { .. }),
            "{error:?}"
        );
        assert_eq!(
            *store.downloads.lock().unwrap(),
            0,
            "the size is checked before the read"
        );
    }

    #[tokio::test]
    async fn a_call_before_attach_or_after_detach_is_refused_and_attach_needs_a_tenant() {
        let store = Arc::new(MemoryBlobs::default());
        let mut facet = BlobStorageFacet::new(store.clone(), json!({}), 20).unwrap();
        let error = facet.get("x").await.unwrap_err();
        assert!(
            matches!(error, BlobStorageFacetError::NotAttached),
            "{error:?}"
        );
        let error = facet.on_attach("a@n", json!({})).await.unwrap_err();
        assert!(matches!(error, FacetError::InvalidConfig(_)), "{error:?}");

        facet
            .on_attach("a@n", json!({"_tenant_id": "acme", "_namespace": "ns"}))
            .await
            .unwrap();
        facet.on_detach("a@n").await.unwrap();
        let error = facet.get("x").await.unwrap_err();
        assert!(
            matches!(error, BlobStorageFacetError::NotAttached),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_prefix_without_a_separator_unknown_keys_and_empty_names_are_refused() {
        let store = Arc::new(MemoryBlobs::default());
        for config in [json!({"key_prefix": "app1"}), json!({"key_prefx": "app1/"})] {
            let error = BlobStorageFacet::new(store.clone(), config, 20)
                .err()
                .unwrap();
            assert!(matches!(error, FacetError::InvalidConfig(_)), "{error:?}");
        }
        // The keys the container adds are not the actor's and are accepted.
        let config = json!({"priority": 5, "_tenant_id": "acme", "_namespace": "ns"});
        BlobStorageFacet::new(store.clone(), config, 20).unwrap();
        let facet = attached(&store, "acme", json!({})).await;
        let error = facet.put("", vec![], None).await.unwrap_err();
        assert!(
            matches!(error, BlobStorageFacetError::EmptyName),
            "{error:?}"
        );
        assert!(matches!(
            facet.get("").await,
            Err(BlobStorageFacetError::EmptyName)
        ));
    }

    #[tokio::test]
    async fn a_negative_stored_size_is_an_error_and_nothing_is_read() {
        let store = Arc::new(MemoryBlobs::default());
        let facet = attached(&store, "acme", json!({})).await;
        facet.put("a", b"x".to_vec(), None).await.unwrap();
        store
            .corrupt
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let error = facet.get("a").await.unwrap_err();
        assert!(
            matches!(error, BlobStorageFacetError::Service(_)),
            "{error:?}"
        );
        assert_eq!(*store.downloads.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn a_prefix_does_not_reach_a_sibling_prefix() {
        let store = Arc::new(MemoryBlobs::default());
        let one = attached(&store, "acme", json!({"key_prefix": "app1/"})).await;
        let ten = attached(&store, "acme", json!({"key_prefix": "app10/"})).await;
        ten.put("x", b"ten".to_vec(), None).await.unwrap();
        assert!(one.list("", 10).await.unwrap().is_empty());
        assert!(one.get("0/x").await.unwrap_err().is_not_found());
    }

    #[test]
    fn a_config_of_the_wrong_type_is_refused() {
        let store = Arc::new(MemoryBlobs::default());
        let error = BlobStorageFacet::new(store, json!({"max_object_bytes": "big"}), 20)
            .err()
            .unwrap();
        assert!(matches!(error, FacetError::InvalidConfig(m) if m.contains("blob_storage")));
    }
}
