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

//! Key-value store on object storage (S3, GCS, Azure, local files, in-memory) via `object_store`.
//!
//! ## Why
//! Object storage is the cheapest durable backend and needs no database, so this store maps the
//! [`KeyValueStore`] contract (see `conformance.rs`) straight onto objects.
//!
//! ## Layout
//! One object per key at `{prefix}/keyvalue/t{tenant}/n{namespace}/k{key}`. Each of tenant,
//! namespace and key goes through [`key_segment`] (so `/`, `..`, `%`, glob characters cannot
//! change the path structure), is further made case-insensitive-safe (an uppercase letter becomes
//! `~` plus its lowercase, since local files on macOS/Windows would otherwise merge `Ab` and
//! `ab`), and gets a one-letter marker so an empty name is still a non-empty
//! path segment. Listing a scope therefore sees exactly that scope's keys; prefixes are matched
//! literally on the decoded key.
//!
//! ## Object body and TTL
//! The body is an 8-byte big-endian expiry (Unix seconds, `0` = none) followed by the value.
//! Keeping the expiry in the body rather than in object attributes makes it work on every
//! `object_store` implementation (local files reject attributes), keeps value and TTL in one
//! atomic write, and makes "`put` clears the TTL" automatic. A successful `cas` on a live key
//! keeps its expiry; creating a key (absent or expired) starts without one. Expiry is checked on read, so a
//! zero TTL is invisible immediately. Every 64th `put_with_ttl` on a store also sweeps the
//! written key's scope: it lists the scope (at most 1000 objects per sweep), reads each header
//! (16 requests in flight) and deletes the expired objects under their path lock. The sweep is
//! best-effort (a failure is logged and never fails the write), so a scope with more than 1000
//! objects is reclaimed gradually. `list_keys` reads each candidate's 8-byte header (at most 16 requests in flight) to check its expiry.
//! Counters are stored as the 8-byte big-endian value (after the header).
//!
//! ## Atomicity
//! `cas` and `increment` read the object with its version and write back conditionally:
//! `PutMode::Create` when it was absent, `PutMode::Update` with the observed e-tag/version
//! otherwise. A lost race yields `false` for `cas` and a retry (at most 64 times) for
//! `increment`. All writes also take a per-process striped lock on the object path, which is what
//! makes the operations atomic on stores without conditional update (`LocalFileSystem` returns
//! `NotImplemented` for `PutMode::Update`; the write then falls back to an unconditional put
//! under that lock). **Single-writer limitation:** on such stores atomicity holds only among
//! writers sharing one `BlobKVStore` (one process); use S3, GCS, Azure or another store with
//! conditional puts when several processes write the same keys.
//!
//! ## Configuration ([`blob_config_from_env`])
//! | Variable | Meaning | Default |
//! |---|---|---|
//! | `BLOB_PREFIX` | path prefix inside the bucket | `$HOME/plexspaces/blob` (`/tmp/plexspaces/blob` without `HOME`) |
//! | `BLOB_BACKEND` | `embedded`, `s3`, `gcp`, `azure`, `local` | `embedded` |
//! | `BLOB_BUCKET` | bucket / container | `plexspaces` |
//! | `BLOB_ENDPOINT` | S3-compatible endpoint (required for `embedded`) | unset |
//! | `BLOB_REGION` | region for `s3` | unset |
//! | `BLOB_ACCESS_KEY_ID` (or `AWS_ACCESS_KEY_ID`) | S3 access key | unset |
//! | `BLOB_SECRET_ACCESS_KEY` (or `AWS_SECRET_ACCESS_KEY`) | S3 secret key | unset |
//! | `BLOB_USE_SSL` | `true`/`false` | `false` |
//! | `GCP_SERVICE_ACCOUNT_JSON` | service account file for `gcp` | unset |
//! | `AZURE_ACCOUNT_NAME`, `AZURE_ACCOUNT_KEY` | Azure credentials | unset |
//!
//! The `local` backend roots a `LocalFileSystem` at `/`, so `BLOB_PREFIX` is the directory used.

use async_trait::async_trait;
use bytes::Bytes;
use futures::{stream, StreamExt, TryStreamExt};
use object_store::{
    aws::{AmazonS3Builder, S3ConditionalPut},
    azure::MicrosoftAzureBuilder,
    gcp::GoogleCloudStorageBuilder,
    local::LocalFileSystem,
    path::Path as ObjectPath,
    Error as StoreError, GetResult, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload,
    UpdateVersion,
};
use plexspaces_common::{
    decode_key_segment, key_segment, KeyValueStore, KeyValueStoreError, KeyValueStoreResult,
    RequestContext, RequestContextExt,
};
use plexspaces_proto::storage::v1::BlobConfig;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

use crate::error::{
    config_error, counter_overflow, decode_counter, expiry_epoch_secs, require_tenant,
    storage_error,
};

const HEADER_LEN: usize = 8;
/// Object requests in flight at once for listing and batch reads, so a large scope cannot
/// exhaust connections or file descriptors.
const CONCURRENCY: usize = 16;
const LOCK_STRIPES: usize = 64;
const MAX_INCREMENT_ATTEMPTS: usize = 64;
/// One `put_with_ttl` in this many sweeps expired objects out of the written key's scope.
const SWEEP_EVERY: u64 = 64;
/// Objects examined per sweep, bounding its cost on large scopes.
const SWEEP_LIMIT: usize = 1000;

/// Object-storage settings from the environment variables listed in the module docs.
pub fn blob_config_from_env() -> BlobConfig {
    use std::env;
    let var = |name: &str| env::var(name).unwrap_or_default();
    BlobConfig {
        backend: env::var("BLOB_BACKEND").unwrap_or_else(|_| "embedded".to_string()),
        bucket: env::var("BLOB_BUCKET").unwrap_or_else(|_| "plexspaces".to_string()),
        endpoint: var("BLOB_ENDPOINT"),
        region: var("BLOB_REGION"),
        access_key_id: env::var("BLOB_ACCESS_KEY_ID")
            .or_else(|_| env::var("AWS_ACCESS_KEY_ID"))
            .unwrap_or_default(),
        secret_access_key: env::var("BLOB_SECRET_ACCESS_KEY")
            .or_else(|_| env::var("AWS_SECRET_ACCESS_KEY"))
            .unwrap_or_default(),
        use_ssl: env::var("BLOB_USE_SSL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(false),
        prefix: env::var("BLOB_PREFIX").unwrap_or_else(|_| {
            env::var("HOME")
                .map(|home| format!("{home}/plexspaces/blob"))
                .unwrap_or_else(|_| "/tmp/plexspaces/blob".to_string())
        }),
        gcp_service_account_json: var("GCP_SERVICE_ACCOUNT_JSON"),
        azure_account_name: var("AZURE_ACCOUNT_NAME"),
        azure_account_key: var("AZURE_ACCOUNT_KEY"),
        expiry_sweep_interval_seconds: 0,
        expiry_sweep_batch_size: 0,
        expiry_sweep_jitter_percent: None,
    }
}

/// `Some(value)` unless the proto string is empty (unset).
fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// Builds the object store `config.backend` selects: `s3`, `embedded` (an S3-compatible endpoint
/// that must be configured), `gcp`, `azure` or `local` (a filesystem rooted at `/`, so
/// `config.prefix` is the directory used). Shared by the key-value store and the blob service.
///
/// # Errors
/// Fails on an unknown backend or missing required settings.
pub fn build_object_store(config: &BlobConfig) -> KeyValueStoreResult<Arc<dyn ObjectStore>> {
    match config.backend.as_str() {
        "s3" => build_s3(config, false),
        "embedded" => build_s3(config, true),
        "gcp" => {
            let mut builder = GoogleCloudStorageBuilder::new().with_bucket_name(&config.bucket);
            if let Some(path) = non_empty(&config.gcp_service_account_json) {
                builder = builder.with_service_account_path(path);
            }
            Ok(Arc::new(
                builder.build().map_err(storage_error("build GCS store"))?,
            ))
        }
        "azure" => {
            let account = non_empty(&config.azure_account_name)
                .ok_or_else(|| config_error("azure_account_name is required for azure"))?;
            let mut builder = MicrosoftAzureBuilder::new()
                .with_account(account)
                .with_container_name(&config.bucket);
            if let Some(key) = non_empty(&config.azure_account_key) {
                builder = builder.with_access_key(key);
            }
            Ok(Arc::new(
                builder
                    .build()
                    .map_err(storage_error("build Azure store"))?,
            ))
        }
        "local" => Ok(Arc::new(
            LocalFileSystem::new_with_prefix("/").map_err(storage_error("build local store"))?,
        )),
        other => Err(config_error(format!("unsupported blob backend: {other}"))),
    }
}

/// S3 or an S3-compatible endpoint (`embedded`, which requires `config.endpoint`).
fn build_s3(config: &BlobConfig, embedded: bool) -> KeyValueStoreResult<Arc<dyn ObjectStore>> {
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(&config.bucket)
        .with_conditional_put(S3ConditionalPut::ETagMatch);
    match (non_empty(&config.endpoint), embedded) {
        (None, true) => {
            return Err(config_error(
                "an endpoint is required for the embedded backend",
            ))
        }
        (Some(endpoint), embedded) => {
            builder = builder
                .with_endpoint(endpoint)
                .with_allow_http(!config.use_ssl);
            if embedded {
                builder = builder.with_virtual_hosted_style_request(false);
            }
        }
        (None, false) => {}
    }
    if let Some(region) = non_empty(&config.region) {
        builder = builder.with_region(region);
    }
    if let Some(id) = non_empty(&config.access_key_id) {
        builder = builder.with_access_key_id(id);
    }
    if let Some(secret) = non_empty(&config.secret_access_key) {
        builder = builder.with_secret_access_key(secret);
    }
    Ok(Arc::new(
        builder.build().map_err(storage_error("build S3 store"))?,
    ))
}

/// A stored object: expiry (Unix seconds, 0 = none), value, and the version it was read at.
struct Entry {
    expires_at: u64,
    value: Vec<u8>,
    version: UpdateVersion,
}

impl Entry {
    fn is_live(&self, now: u64) -> bool {
        self.expires_at == 0 || self.expires_at > now
    }
}

/// Encodes a tenant, namespace or key as one path segment that survives case-insensitive
/// filesystems: [`key_segment`] output with each uppercase letter written as `~` + lowercase.
fn path_segment(value: &str) -> String {
    let mut out = String::new();
    for c in key_segment(value).chars() {
        if c.is_ascii_uppercase() {
            out.push('~');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// Longest path segment filesystems accept; longer names would fail deep inside the store.
const MAX_SEGMENT_BYTES: usize = 250;

/// [`path_segment`] of a tenant, namespace or key, rejected when it would not fit in one path
/// segment (the encoding expands some characters, e.g. multi-byte ones to nine bytes).
fn checked_segment(what: &str, value: &str) -> KeyValueStoreResult<String> {
    let segment = path_segment(value);
    if segment.len() > MAX_SEGMENT_BYTES {
        // A property of the value, not a backend failure: callers map it to a precondition error.
        return Err(KeyValueStoreError::SerializationError(format!(
            "{what} is too long for object storage ({} encoded bytes, limit {MAX_SEGMENT_BYTES})",
            segment.len()
        )));
    }
    Ok(segment)
}

/// Inverse of [`path_segment`].
fn decode_path_segment(segment: &str) -> Option<String> {
    let mut folded = String::new();
    let mut chars = segment.chars();
    while let Some(c) = chars.next() {
        folded.push(if c == '~' {
            chars.next()?.to_ascii_uppercase()
        } else {
            c
        });
    }
    decode_key_segment(&folded)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn encode(expires_at: u64, value: &[u8]) -> Bytes {
    let mut body = Vec::with_capacity(HEADER_LEN + value.len());
    body.extend_from_slice(&expires_at.to_be_bytes());
    body.extend_from_slice(value);
    body.into()
}

/// Key-value store backed by an `object_store` implementation; see the module docs.
pub struct BlobKVStore {
    object_store: Arc<dyn ObjectStore>,
    root: ObjectPath,
    locks: Vec<Mutex<()>>,
    /// `put_with_ttl` calls so far; every [`SWEEP_EVERY`]th one sweeps.
    ttl_writes: AtomicU64,
}

impl BlobKVStore {
    /// Builds the object store described by `config` (see [`build_object_store`]).
    pub async fn new(config: &BlobConfig) -> KeyValueStoreResult<Self> {
        let object_store = build_object_store(config)?;
        Ok(Self::with_object_store(&config.prefix, object_store))
    }

    /// Uses an existing object store (tests, custom stores), keeping keys under `prefix`.
    pub fn with_object_store(prefix: &str, object_store: Arc<dyn ObjectStore>) -> Self {
        Self {
            object_store,
            root: ObjectPath::from(prefix).join("keyvalue"),
            locks: (0..LOCK_STRIPES).map(|_| Mutex::new(())).collect(),
            ttl_writes: AtomicU64::new(0),
        }
    }

    fn scope(&self, ctx: &RequestContext) -> KeyValueStoreResult<ObjectPath> {
        let path = format!(
            "{}/t{}/n{}",
            self.root,
            checked_segment("tenant", ctx.tenant_id())?,
            checked_segment("namespace", ctx.namespace())?
        );
        ObjectPath::parse(path).map_err(storage_error("scope path"))
    }

    fn path(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<ObjectPath> {
        let path = format!("{}/k{}", self.scope(ctx)?, checked_segment("key", key)?);
        ObjectPath::parse(path).map_err(storage_error("object path"))
    }

    async fn lock(&self, path: &ObjectPath) -> tokio::sync::MutexGuard<'_, ()> {
        let mut hasher = DefaultHasher::new();
        path.hash(&mut hasher);
        self.locks[hasher.finish() as usize % LOCK_STRIPES]
            .lock()
            .await
    }

    /// Reads the object at `path`, expired or not.
    async fn read(&self, path: &ObjectPath) -> KeyValueStoreResult<Option<Entry>> {
        let result: GetResult = match self.object_store.get(path).await {
            Ok(result) => result,
            Err(StoreError::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(storage_error("get object")(e)),
        };
        let version = UpdateVersion {
            e_tag: result.meta.e_tag.clone(),
            version: result.meta.version.clone(),
        };
        let body = result.bytes().await.map_err(storage_error("read object"))?;
        let (header, value) = body.split_at_checked(HEADER_LEN).ok_or_else(|| {
            KeyValueStoreError::SerializationError("object shorter than its header".into())
        })?;
        let expires_at = u64::from_be_bytes(header.try_into().expect("header is 8 bytes"));
        Ok(Some(Entry {
            expires_at,
            value: value.to_vec(),
            version,
        }))
    }

    /// The expiry stored in the header of the object at `path` (`0` = none), or `None` when the
    /// object does not exist. Reads only the header.
    async fn header_expiry(&self, path: &ObjectPath) -> KeyValueStoreResult<Option<u64>> {
        let header = match self
            .object_store
            .get_range(path, 0..HEADER_LEN as u64)
            .await
        {
            Ok(header) => header,
            Err(StoreError::NotFound { .. }) => return Ok(None),
            // A backend refuses a range that starts past a short object's end with a generic
            // error that cannot be told from a transient one. Reading the whole object
            // reports a short object as corrupt and a real failure as itself; this path is
            // the error path only.
            Err(_) => return Ok(self.read(path).await?.map(|entry| entry.expires_at)),
        };
        let header: [u8; HEADER_LEN] = header.as_ref().try_into().map_err(|_| {
            KeyValueStoreError::SerializationError("object shorter than its header".into())
        })?;
        Ok(Some(u64::from_be_bytes(header)))
    }

    /// Whether the object at `path` exists and has not expired.
    async fn is_live_object(&self, path: &ObjectPath) -> KeyValueStoreResult<bool> {
        let now = now_secs();
        Ok(self
            .header_expiry(path)
            .await?
            .is_some_and(|at| at == 0 || at > now))
    }

    /// Deletes up to [`SWEEP_LIMIT`] expired objects of `ctx`'s scope. Each candidate is checked
    /// again under its path lock, so a concurrent overwrite is never deleted.
    async fn sweep_expired(&self, ctx: &RequestContext) -> KeyValueStoreResult<()> {
        let scope = self.scope(ctx)?;
        let paths: Vec<ObjectPath> = self
            .object_store
            .list(Some(&scope))
            .take(SWEEP_LIMIT)
            .map_ok(|meta| meta.location)
            .try_collect()
            .await
            .map_err(storage_error("list objects"))?;
        stream::iter(paths)
            .map(|path| async move {
                if self.is_live_object(&path).await? {
                    return Ok(());
                }
                let _guard = self.lock(&path).await;
                if self.is_live_object(&path).await? {
                    return Ok(());
                }
                match self.object_store.delete(&path).await {
                    Ok(()) | Err(StoreError::NotFound { .. }) => Ok(()),
                    Err(e) => Err(storage_error("delete expired object")(e)),
                }
            })
            .buffer_unordered(CONCURRENCY)
            .try_collect::<()>()
            .await
    }

    /// Reads the object at `path` if it has not expired.
    async fn read_live(&self, path: &ObjectPath) -> KeyValueStoreResult<Option<Entry>> {
        Ok(self.read(path).await?.filter(|e| e.is_live(now_secs())))
    }

    /// Writes `body` unless the object changed since `observed` (`None` = it did not exist).
    /// Returns whether the write happened. Callers hold the path's lock.
    async fn write_if_unchanged(
        &self,
        path: &ObjectPath,
        observed: Option<UpdateVersion>,
        body: Bytes,
    ) -> KeyValueStoreResult<bool> {
        let mode = observed.map_or(PutMode::Create, PutMode::Update);
        let fallback = matches!(mode, PutMode::Update(_));
        let opts = PutOptions {
            mode,
            ..Default::default()
        };
        match self
            .object_store
            .put_opts(path, PutPayload::from(body.clone()), opts)
            .await
        {
            Ok(_) => Ok(true),
            Err(StoreError::AlreadyExists { .. })
            | Err(StoreError::Precondition { .. })
            | Err(StoreError::NotFound { .. }) => Ok(false),
            Err(StoreError::NotImplemented { .. }) if fallback => {
                self.write(path, body).await?;
                Ok(true)
            }
            Err(e) => Err(storage_error("conditional put")(e)),
        }
    }

    async fn write(&self, path: &ObjectPath, body: Bytes) -> KeyValueStoreResult<()> {
        self.object_store
            .put(path, PutPayload::from(body))
            .await
            .map(|_| ())
            .map_err(storage_error("put object"))
    }
}

#[async_trait]
impl KeyValueStore for BlobKVStore {
    async fn get(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<Option<Vec<u8>>> {
        require_tenant(ctx)?;
        Ok(self
            .read_live(&self.path(ctx, key)?)
            .await?
            .map(|e| e.value))
    }

    async fn put(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let path = self.path(ctx, key)?;
        let _guard = self.lock(&path).await;
        self.write(&path, encode(0, &value)).await
    }

    async fn put_with_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let path = self.path(ctx, key)?;
        let expires_at = u64::try_from(expiry_epoch_secs(ttl)).unwrap_or(0);
        {
            let _guard = self.lock(&path).await;
            self.write(&path, encode(expires_at, &value)).await?;
        }
        if self.ttl_writes.fetch_add(1, Ordering::Relaxed) % SWEEP_EVERY == SWEEP_EVERY - 1 {
            if let Err(e) = self.sweep_expired(ctx).await {
                tracing::warn!(error = %e, "sweeping expired key-value objects failed");
            }
        }
        Ok(())
    }

    async fn delete(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let path = self.path(ctx, key)?;
        let _guard = self.lock(&path).await;
        match self.object_store.delete(&path).await {
            Ok(()) | Err(StoreError::NotFound { .. }) => Ok(()),
            Err(e) => Err(storage_error("delete object")(e)),
        }
    }

    async fn exists(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<bool> {
        require_tenant(ctx)?;
        Ok(self.read_live(&self.path(ctx, key)?).await?.is_some())
    }

    async fn list_keys(
        &self,
        ctx: &RequestContext,
        prefix: &str,
    ) -> KeyValueStoreResult<Vec<String>> {
        require_tenant(ctx)?;
        let scope = self.scope(ctx)?;
        let metas: Vec<_> = self
            .object_store
            .list(Some(&scope))
            .try_collect()
            .await
            .map_err(storage_error("list objects"))?;
        let candidates = metas.into_iter().filter_map(|meta| {
            let name = meta.location.filename()?;
            let key = decode_path_segment(name.strip_prefix('k')?)?;
            key.starts_with(prefix).then_some((key, meta.location))
        });
        let checked: Vec<Option<String>> = stream::iter(candidates)
            .map(|(key, path)| async move {
                Ok::<_, KeyValueStoreError>(self.is_live_object(&path).await?.then_some(key))
            })
            .buffered(CONCURRENCY)
            .try_collect()
            .await?;
        Ok(checked.into_iter().flatten().collect())
    }

    async fn cas(
        &self,
        ctx: &RequestContext,
        key: &str,
        expected: Option<Vec<u8>>,
        new_value: Vec<u8>,
    ) -> KeyValueStoreResult<bool> {
        require_tenant(ctx)?;
        let path = self.path(ctx, key)?;
        let _guard = self.lock(&path).await;
        let entry = self.read(&path).await?;
        let current = entry.as_ref().filter(|e| e.is_live(now_secs()));
        if current.map(|e| &e.value) != expected.as_ref() {
            return Ok(false);
        }
        let expires_at = current.map_or(0, |e| e.expires_at);
        let observed = entry.map(|e| e.version);
        self.write_if_unchanged(&path, observed, encode(expires_at, &new_value))
            .await
    }

    async fn increment(
        &self,
        ctx: &RequestContext,
        key: &str,
        delta: i64,
    ) -> KeyValueStoreResult<i64> {
        require_tenant(ctx)?;
        let path = self.path(ctx, key)?;
        let _guard = self.lock(&path).await;
        for _ in 0..MAX_INCREMENT_ATTEMPTS {
            let entry = self.read(&path).await?;
            let live = entry.as_ref().filter(|e| e.is_live(now_secs()));
            let (current, expires_at) = match live {
                Some(e) => (decode_counter(&e.value)?, e.expires_at),
                None => (0, 0),
            };
            let next = current.checked_add(delta).ok_or_else(counter_overflow)?;
            let body = encode(expires_at, &next.to_be_bytes());
            if self
                .write_if_unchanged(&path, entry.map(|e| e.version), body)
                .await?
            {
                return Ok(next);
            }
        }
        Err(KeyValueStoreError::StorageError(
            "increment kept losing races to other writers".to_string(),
        ))
    }

    async fn get_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
    ) -> KeyValueStoreResult<Option<Duration>> {
        require_tenant(ctx)?;
        let now = now_secs();
        let entry = self.read_live(&self.path(ctx, key)?).await?;
        Ok(entry
            .filter(|e| e.expires_at != 0)
            .map(|e| Duration::from_secs(e.expires_at - now)))
    }

    async fn multi_get(
        &self,
        ctx: &RequestContext,
        keys: &[&str],
    ) -> KeyValueStoreResult<Vec<Option<Vec<u8>>>> {
        require_tenant(ctx)?;
        let reads: Vec<_> = keys.iter().map(|key| self.get(ctx, key)).collect();
        stream::iter(reads)
            .buffered(CONCURRENCY)
            .try_collect()
            .await
    }

    async fn multi_put(
        &self,
        ctx: &RequestContext,
        pairs: &[(&str, Vec<u8>)],
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        // Sequential, so duplicate keys resolve last-wins like the other backends.
        for (key, value) in pairs {
            self.put(ctx, key, value.clone()).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance;
    use object_store::memory::InMemory;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    #[tokio::test]
    async fn local_filesystem_conforms() {
        let dir = tempfile::tempdir().unwrap();
        let fs = LocalFileSystem::new_with_prefix(dir.path()).unwrap();
        conformance::all(Arc::new(BlobKVStore::with_object_store(
            "/kv",
            Arc::new(fs),
        )))
        .await;
    }

    #[tokio::test]
    async fn in_memory_conforms_using_conditional_puts() {
        let store = BlobKVStore::with_object_store("/kv", Arc::new(InMemory::new()));
        conformance::all(Arc::new(store)).await;
    }

    #[tokio::test]
    #[ignore = "requires S3-compatible storage"]
    async fn s3_conforms() {
        let store = BlobKVStore::new(&blob_config_from_env()).await.unwrap();
        conformance::all(Arc::new(store)).await;
    }

    #[tokio::test]
    async fn an_object_shorter_than_its_header_is_corrupt_for_both_readers() {
        let memory = Arc::new(InMemory::new());
        let store = BlobKVStore::with_object_store("/kv", memory.clone());
        let ctx = ctx("acme", "app");
        let path = store.path(&ctx, "short").unwrap();
        let empty = store.path(&ctx, "empty").unwrap();
        memory.put(&path, vec![1u8, 2, 3].into()).await.unwrap();
        // An empty object makes the store refuse the header range (`StartTooLarge`), which is
        // the case the fallback to a full read exists for; a 3-byte object only comes back short.
        memory.put(&empty, Vec::<u8>::new().into()).await.unwrap();

        for object in [&path, &empty] {
            let header = store.header_expiry(object).await.unwrap_err();
            let read = store
                .read(object)
                .await
                .err()
                .expect("a short object is not readable");
            for error in [header, read] {
                assert!(
                    matches!(error, KeyValueStoreError::SerializationError(ref m) if m.contains("shorter than its header")),
                    "{object}: {error:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn hostile_names_stay_inside_their_scope() {
        let memory = Arc::new(InMemory::new());
        let store = BlobKVStore::with_object_store("/kv", memory.clone());
        let ctx = ctx("../..", "");
        for key in ["", ".", "..", "a/../b"] {
            store.put(&ctx, key, b"v".to_vec()).await.unwrap();
            assert_eq!(store.get(&ctx, key).await.unwrap(), Some(b"v".to_vec()));
        }
        let all: Vec<_> = memory.list(None).try_collect().await.unwrap();
        assert_eq!(all.len(), 4);
        let scope = store.scope(&ctx).unwrap();
        assert!(all
            .iter()
            .all(|m| m.location.as_ref().starts_with(scope.as_ref())));
        assert_eq!(store.list_keys(&ctx, "").await.unwrap().len(), 4);
    }

    /// Number of objects stored in `memory`.
    async fn object_count(memory: &InMemory) -> usize {
        memory
            .list(None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .len()
    }

    #[tokio::test]
    async fn every_64th_ttl_write_reclaims_expired_objects_of_its_scope() {
        let memory = Arc::new(InMemory::new());
        let store = BlobKVStore::with_object_store("/kv", memory.clone());
        let (mine, other) = (ctx("t", "ns"), ctx("t", "other"));
        store
            .put_with_ttl(&other, "gone", b"v".to_vec(), Duration::ZERO)
            .await
            .unwrap();
        for i in 0..SWEEP_EVERY - 2 {
            store
                .put_with_ttl(&mine, &format!("gone{i}"), b"v".to_vec(), Duration::ZERO)
                .await
                .unwrap();
        }
        assert_eq!(
            object_count(&memory).await,
            63,
            "nothing is reclaimed before the sweep"
        );
        store
            .put_with_ttl(&mine, "live", b"v".to_vec(), Duration::from_secs(60))
            .await
            .unwrap();
        // The 64th TTL write swept `mine`: only its live key and the other scope's object remain.
        assert_eq!(object_count(&memory).await, 2);
        assert_eq!(store.get(&mine, "live").await.unwrap(), Some(b"v".to_vec()));
        assert_eq!(store.list_keys(&mine, "").await.unwrap(), ["live"]);
    }

    #[tokio::test]
    async fn sweep_keeps_live_and_untimed_objects() {
        let memory = Arc::new(InMemory::new());
        let store = BlobKVStore::with_object_store("/kv", memory.clone());
        let ctx = ctx("t", "ns");
        store.put(&ctx, "plain", b"v".to_vec()).await.unwrap();
        store
            .put_with_ttl(&ctx, "leased", b"v".to_vec(), Duration::from_secs(60))
            .await
            .unwrap();
        store
            .put_with_ttl(&ctx, "lapsed", b"v".to_vec(), Duration::ZERO)
            .await
            .unwrap();
        store.sweep_expired(&ctx).await.unwrap();
        assert_eq!(object_count(&memory).await, 2);
    }

    #[tokio::test]
    async fn large_values_round_trip() {
        let store = BlobKVStore::with_object_store("/kv", Arc::new(InMemory::new()));
        let value = vec![0xAB; 4 * 1024 * 1024];
        let ctx = ctx("t", "ns");
        store.put(&ctx, "big", value.clone()).await.unwrap();
        assert_eq!(store.get(&ctx, "big").await.unwrap(), Some(value));
    }

    #[tokio::test]
    async fn truncated_objects_are_reported() {
        let memory = Arc::new(InMemory::new());
        let store = BlobKVStore::with_object_store("/kv", memory.clone());
        let ctx = ctx("t", "ns");
        let path = store.path(&ctx, "k").unwrap();
        memory
            .put(&path, PutPayload::from_static(b"abc"))
            .await
            .unwrap();
        assert!(matches!(
            store.get(&ctx, "k").await,
            Err(KeyValueStoreError::SerializationError(_))
        ));
    }

    #[tokio::test]
    async fn unsupported_and_incomplete_configs_are_rejected() {
        let mut cfg = BlobConfig {
            prefix: "/kv".into(),
            ..Default::default()
        };
        cfg.backend = "ftp".into();
        assert!(matches!(
            BlobKVStore::new(&cfg).await,
            Err(KeyValueStoreError::StorageError(m)) if m == "configuration: unsupported blob backend: ftp"
        ));
        cfg.backend = "embedded".into();
        cfg.endpoint.clear();
        assert!(matches!(
            BlobKVStore::new(&cfg).await,
            Err(KeyValueStoreError::StorageError(m))
                if m == "configuration: an endpoint is required for the embedded backend"
        ));
        cfg.backend = "azure".into();
        cfg.azure_account_name.clear();
        assert!(matches!(
            BlobKVStore::new(&cfg).await,
            Err(KeyValueStoreError::StorageError(m))
                if m == "configuration: azure_account_name is required for azure"
        ));
    }

    #[test]
    fn azure_builds_from_an_account_name_and_key_without_network() {
        let cfg = BlobConfig {
            backend: "azure".into(),
            bucket: "container".into(),
            azure_account_name: "account".into(),
            // Base64 of "key"; the builder checks the shape, not the account.
            azure_account_key: "a2V5".into(),
            ..Default::default()
        };
        assert!(build_object_store(&cfg).is_ok());
    }

    #[test]
    fn gcp_rejects_an_unreadable_service_account_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = BlobConfig {
            backend: "gcp".into(),
            bucket: "bucket".into(),
            gcp_service_account_json: dir
                .path()
                .join("missing.json")
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        assert!(matches!(
            build_object_store(&cfg),
            Err(KeyValueStoreError::StorageError(_))
        ));
    }

    #[tokio::test]
    async fn names_too_long_for_a_path_segment_are_rejected() {
        let store = BlobKVStore::with_object_store("/kv", Arc::new(InMemory::new()));
        let scope = ctx("t", "ns");
        let err = store
            .put(&scope, &"x".repeat(300), b"v".to_vec())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("too long"), "{err}");
        let err = store
            .get(&ctx(&"t".repeat(300), "ns"), "k")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("tenant is too long"), "{err}");
    }
}
