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

//! Unit tests for blob service using local filesystem backend

use super::service_scenarios::{
    self, assert_blob_not_found, service_scenarios, upload, walk_files,
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use object_store::local::LocalFileSystem;
use object_store::path::Path as ObjectPath;
use object_store::{
    GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMultipartOpts,
    PutOptions, PutPayload, PutResult,
};
use plexspaces_blob::{
    repository::sql::SqlBlobRepository, repository::ListFilters, BlobError, BlobRepository,
    BlobService, UploadBlobParams,
};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::storage::v1::BlobConfig as ProtoBlobConfig;
use std::sync::Arc;
use std::sync::Once;
use tempfile::TempDir;

static INIT: Once = Once::new();

pub fn init_sqlx_drivers() {
    INIT.call_once(|| {
        // Install sqlx::any default drivers before any database operations
        // This is required for AnyPool to work with sqlite
        // Using Once ensures it's only called once, even in parallel test scenarios
        sqlx::any::install_default_drivers();
    });
}

/// A service over `repository` that stores objects in a fresh temporary directory.
pub fn build_service(repository: Arc<SqlBlobRepository>) -> (Arc<BlobService>, TempDir) {
    // Create temp directory for local filesystem
    let temp_dir = TempDir::new().unwrap();
    let local_store = Arc::new(LocalFileSystem::new_with_prefix(temp_dir.path()).unwrap());

    // Create blob config (not used when using with_object_store, but needed for type)
    let config = ProtoBlobConfig {
        backend: "local".to_string(),
        bucket: "test".to_string(),
        endpoint: String::new(),
        region: String::new(),
        access_key_id: String::new(),
        secret_access_key: String::new(),
        use_ssl: false,
        prefix: "/plexspaces".to_string(),
        gcp_service_account_json: String::new(),
        azure_account_name: String::new(),
        azure_account_key: String::new(),
        expiry_sweep_interval_seconds: 0,
        expiry_sweep_batch_size: 0,
        expiry_sweep_jitter_percent: None,
    };

    // Create service with custom object store (for testing)
    let service = BlobService::with_object_store(config, local_store, repository);
    (Arc::new(service), temp_dir)
}

pub async fn create_test_service() -> (Arc<BlobService>, TempDir) {
    // Ensure sqlx drivers are installed (idempotent, safe for parallel tests)
    init_sqlx_drivers();

    // Use in-memory SQLite database for tests (fast, isolated, no file cleanup needed)
    use sqlx::any::AnyPoolOptions;

    // Use in-memory database for tests (not recovery-related, so memory is appropriate)
    // For in-memory SQLite, use max_connections=1 to ensure all operations share the same database
    let db_url = "sqlite::memory:";

    let any_pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect(db_url)
        .await
        .unwrap();

    // Migrations are auto-applied in new()
    let repository = Arc::new(SqlBlobRepository::new(any_pool).await.unwrap());

    build_service(repository)
}

macro_rules! sqlite_service_tests {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $scenario() {
                let (service, dir) = create_test_service().await;
                service_scenarios::$scenario(service, dir.path()).await;
            }
        )*
    };
}

service_scenarios!(sqlite_service_tests);

#[tokio::test]
async fn test_concurrent_uploads_of_one_name_leave_exactly_one_blob() {
    let (service, dir) = create_test_service().await;
    service_scenarios::test_concurrent_uploads_of_one_name_leave_exactly_one_blob(
        service,
        dir.path(),
        8,
    )
    .await;
}

pub fn create_test_context(tenant_id: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant_id.to_string(), namespace.to_string())
}

#[tokio::test]
async fn test_identical_bytes_under_the_same_name_update_the_attributes() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");

    let upload = |kind: &str, group: &str, content_type: &str, tag: &str| {
        service.upload_blob(
            &ctx,
            UploadBlobParams {
                name: "file1.txt".to_string(),
                data: b"Duplicate content".to_vec().into(),
                kind: Some(kind.to_string()),
                blob_group: Some(group.to_string()),
                content_type: Some(content_type.to_string()),
                tags: [("tag".to_string(), tag.to_string())].into(),
                expires_after: Some(chrono::Duration::hours(1)),
                ..Default::default()
            },
        )
    };
    let first = upload("report", "g1", "text/plain", "a").await.unwrap();
    assert!(first.expires_at.is_some());
    let second = upload("archive", "g2", "text/csv", "b").await.unwrap();

    let current = service
        .get_metadata_by_name(&ctx, "file1.txt")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.blob_id, second.blob_id);
    assert_eq!(current.kind, "archive");
    assert_eq!(current.blob_group, "g2");
    assert_eq!(current.content_type, "text/csv");
    assert_eq!(current.tags.get("tag").map(String::as_str), Some("b"));
    assert_eq!(current.sha256, first.sha256);
    assert_blob_not_found(
        service.get_metadata(&ctx, &first.blob_id).await,
        &first.blob_id,
    );
    assert_eq!(
        service.download_blob(&ctx, &second.blob_id).await.unwrap(),
        b"Duplicate content"
    );
    let (_, total) = service
        .list_blobs(&ctx, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 1);
}

#[tokio::test]
async fn test_same_content_under_another_name_keeps_both_names_downloadable() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");
    let data = b"Shared content".to_vec();

    for name in ["file1.txt", "file2.txt"] {
        service
            .upload_blob(
                &ctx,
                UploadBlobParams {
                    name: name.to_string(),
                    data: data.clone().into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    for name in ["file1.txt", "file2.txt"] {
        assert_eq!(
            service.download_blob_by_name(&ctx, name).await.unwrap(),
            data
        );
    }
}

#[tokio::test]
async fn test_get_metadata() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");

    let metadata = service
        .upload_blob(
            &ctx,
            UploadBlobParams {
                name: "test.txt".to_string(),
                data: b"content".to_vec().into(),
                content_type: Some("text/plain".to_string()),
                blob_group: Some("group1".to_string()),
                kind: Some("ARTIFACTS".to_string()),
                metadata: [("key1".to_string(), "value1".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let retrieved = service.get_metadata(&ctx, &metadata.blob_id).await.unwrap();
    assert_eq!(retrieved.blob_id, metadata.blob_id);
    assert_eq!(retrieved.content_type, "text/plain");
    assert_eq!(retrieved.blob_group, "group1");
    assert_eq!(retrieved.kind, "ARTIFACTS");
    assert_eq!(retrieved.metadata.get("key1"), Some(&"value1".to_string()));
}

#[tokio::test]
async fn test_empty_blob_is_stored_and_downloaded() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");

    let metadata = upload(&service, &ctx, "empty.txt", b"").await.unwrap();

    assert_eq!(metadata.content_length, 0);
    assert!(service
        .download_blob(&ctx, &metadata.blob_id)
        .await
        .unwrap()
        .is_empty());
    assert!(service
        .download_blob_by_name(&ctx, "empty.txt")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_invalid_expiry_and_name_are_rejected_without_storing_anything() {
    let (service, temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");

    for after in [
        chrono::Duration::seconds(-1),
        chrono::Duration::seconds(i64::MAX / 1000),
    ] {
        let result = service
            .upload_blob(
                &ctx,
                UploadBlobParams {
                    name: "x".to_string(),
                    data: b"x".to_vec().into(),
                    expires_after: Some(after),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(result, Err(BlobError::InvalidInput(_))),
            "{after:?}"
        );
    }
    let too_long = "n".repeat(513);
    let result = upload(&service, &ctx, &too_long, b"x").await;
    assert!(matches!(result, Err(BlobError::InvalidInput(_))));
    assert_eq!(walk_files(temp_dir.path()), 0);
}

#[tokio::test]
async fn test_a_call_without_a_tenant_is_refused_and_stores_nothing() {
    let (service, temp_dir) = create_test_service().await;
    let no_tenant = create_test_context("", "ns-1");

    let result = upload(&service, &no_tenant, "x", b"x").await;
    assert!(matches!(result, Err(BlobError::Unauthenticated(_))));
    assert!(matches!(
        service.get_metadata(&no_tenant, "any").await,
        Err(BlobError::Unauthenticated(_))
    ));
    assert!(matches!(
        service.get_metadata_by_name(&no_tenant, "x").await,
        Err(BlobError::Unauthenticated(_))
    ));
    assert!(matches!(
        service
            .list_blobs(&no_tenant, &Default::default(), 10, 0)
            .await,
        Err(BlobError::Unauthenticated(_))
    ));
    assert_eq!(walk_files(temp_dir.path()), 0);
}

#[tokio::test]
async fn test_not_found_error() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");

    assert_blob_not_found(
        service.get_metadata(&ctx, "nonexistent").await,
        "nonexistent",
    );
    assert_blob_not_found(
        service.download_blob(&ctx, "nonexistent").await,
        "nonexistent",
    );
    assert_blob_not_found(
        service.delete_blob(&ctx, "nonexistent").await,
        "nonexistent",
    );
}

// =============================================================================
// Tests merged from error_tests.rs (3 tests)
// =============================================================================

#[test]
fn test_error_from_str() {
    let err: BlobError = "test error".into();
    match err {
        BlobError::InternalError(msg) => assert_eq!(msg, "test error"),
        _ => panic!("Expected InternalError"),
    }
}

#[test]
fn test_error_from_string() {
    let err: BlobError = "test error".to_string().into();
    match err {
        BlobError::InternalError(msg) => assert_eq!(msg, "test error"),
        _ => panic!("Expected InternalError"),
    }
}

#[test]
fn test_error_display() {
    let err = BlobError::ConfigError("invalid config".to_string());
    assert!(format!("{}", err).contains("invalid config"));

    let err = BlobError::NotFound("blob-1".to_string());
    assert!(format!("{}", err).contains("blob-1"));

    let err = BlobError::InvalidInput("empty data".to_string());
    assert!(format!("{}", err).contains("empty data"));
}

// =============================================================================
// Tests for stale metadata cleanup (blob exists in DB but not in object store)
// =============================================================================

/// Test that stale metadata (blob in DB but not in object store) is detected
/// and replaced when the same name and content are uploaded again.
///
/// This simulates the scenario where:
/// 1. A blob is uploaded and exists in both DB and object store
/// 2. The object store is cleared (e.g., store restart) but DB metadata remains
/// 3. A new upload with the same content should detect the stale metadata,
///    clean it up, and proceed with a fresh upload
#[tokio::test]
async fn test_stale_metadata_is_replaced_by_a_fresh_upload() {
    let (service, temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");
    let data = b"Content for stale metadata test".to_vec();

    // Step 1: Upload a blob
    let metadata1 = service
        .upload_blob(
            &ctx,
            UploadBlobParams {
                name: "stale_test.txt".to_string(),
                data: data.clone().into(),
                content_type: Some("text/plain".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let original_blob_id = metadata1.blob_id.clone();

    // Verify blob exists and can be downloaded
    let downloaded = service
        .download_blob(&ctx, &original_blob_id)
        .await
        .unwrap();
    assert_eq!(downloaded, data);

    // Step 2: Delete the blob file from object store DIRECTLY (simulating store restart)
    // The metadata still exists in the database (stale state)
    let storage_path = format!(
        "/plexspaces/{}/{}/{}",
        metadata1.tenant_id, metadata1.namespace, metadata1.blob_id
    );
    let full_path = temp_dir.path().join(storage_path.trim_start_matches('/'));
    if full_path.exists() {
        std::fs::remove_file(&full_path).expect("Failed to delete blob file");
    }

    // Verify blob file is gone but metadata still exists
    let metadata_exists = service.get_metadata(&ctx, &original_blob_id).await.is_ok();
    assert!(metadata_exists, "Metadata should still exist in DB");

    // Download should now fail (blob missing from object store)
    let download_result = service.download_blob(&ctx, &original_blob_id).await;
    match download_result {
        Err(BlobError::StorageError(message)) => assert!(
            message.starts_with("Failed to download blob:"),
            "blob missing from the object store: {message}"
        ),
        other => panic!("expected a storage error for the missing object, got {other:?}"),
    }

    // Step 3: Upload same content again - should detect stale metadata and clean up
    let metadata2 = service
        .upload_blob(
            &ctx,
            UploadBlobParams {
                name: "stale_test.txt".to_string(),
                data: data.clone().into(),
                content_type: Some("text/plain".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Should get a NEW blob_id (not the stale one)
    assert_ne!(
        metadata2.blob_id, original_blob_id,
        "Should get new blob_id after stale metadata cleanup"
    );

    // Step 4: Verify the new blob works correctly
    let downloaded2 = service
        .download_blob(&ctx, &metadata2.blob_id)
        .await
        .unwrap();
    assert_eq!(downloaded2, data);

    // Step 5: Verify the stale metadata was cleaned up
    let stale_metadata_result = service.get_metadata(&ctx, &original_blob_id).await;
    assert!(
        matches!(
            &stale_metadata_result,
            Err(BlobError::NotFound(id)) if *id == original_blob_id
        ),
        "Stale metadata should have been cleaned up: {stale_metadata_result:?}"
    );
}

/// Test download_blob_by_name and delete_blob_by_name work correctly
#[tokio::test]
async fn test_blob_operations_by_name() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");

    let data = b"Content for name-based test".to_vec();
    let blob_name = "assets/images/logo.png";

    // Upload blob
    let metadata = service
        .upload_blob(
            &ctx,
            UploadBlobParams {
                name: blob_name.to_string(),
                data: data.clone().into(),
                content_type: Some("image/png".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(metadata.name, blob_name);

    // Download by name
    let downloaded = service
        .download_blob_by_name(&ctx, blob_name)
        .await
        .unwrap();
    assert_eq!(downloaded, data);

    // Get metadata by name
    let found_metadata = service.get_metadata_by_name(&ctx, blob_name).await.unwrap();
    assert!(found_metadata.is_some());
    assert_eq!(found_metadata.unwrap().blob_id, metadata.blob_id);

    // Delete by name
    service.delete_blob_by_name(&ctx, blob_name).await.unwrap();

    // Verify deleted
    let deleted_metadata = service.get_metadata_by_name(&ctx, blob_name).await.unwrap();
    assert!(deleted_metadata.is_none());
}

// =============================================================================
// Upsert, scoping and streaming semantics
// =============================================================================

/// Object store whose writes can be switched off, to prove an upload stores the new object
/// before it touches the previous version.
#[derive(Debug)]
struct SwitchablePutStore {
    inner: LocalFileSystem,
    puts_fail: std::sync::atomic::AtomicBool,
}

impl std::fmt::Display for SwitchablePutStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SwitchablePutStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for SwitchablePutStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        if self.puts_fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(object_store::Error::Generic {
                store: "SwitchablePutStore",
                source: "put disabled".into(),
            });
        }
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &ObjectPath,
        opts: PutMultipartOpts,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &ObjectPath,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<ObjectPath>>,
    ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[tokio::test]
async fn test_failed_replacement_upload_keeps_the_previous_version() {
    init_sqlx_drivers();
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(SwitchablePutStore {
        inner: LocalFileSystem::new_with_prefix(temp_dir.path()).unwrap(),
        puts_fail: std::sync::atomic::AtomicBool::new(false),
    });
    let pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let repository = Arc::new(SqlBlobRepository::new(pool).await.unwrap());
    let config = ProtoBlobConfig {
        backend: "local".to_string(),
        prefix: "/plexspaces".to_string(),
        ..Default::default()
    };
    let service = BlobService::with_object_store(config, store.clone(), repository);
    let ctx = create_test_context("tenant-1", "ns-1");

    upload(&service, &ctx, "report.txt", b"v1").await.unwrap();
    store
        .puts_fail
        .store(true, std::sync::atomic::Ordering::SeqCst);
    match upload(&service, &ctx, "report.txt", b"v2").await {
        Err(BlobError::StorageError(message)) => assert!(
            message.starts_with("Failed to upload blob:"),
            "the object store refused the put: {message}"
        ),
        other => panic!("expected a storage error for the failed put, got {other:?}"),
    }

    assert_eq!(
        service
            .download_blob_by_name(&ctx, "report.txt")
            .await
            .unwrap(),
        b"v1"
    );
}

#[tokio::test]
async fn test_upload_requires_a_name() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");
    let err = upload(&service, &ctx, "", b"data").await.unwrap_err();
    assert!(matches!(err, BlobError::InvalidInput(_)));
}

#[tokio::test]
async fn test_scopes_with_separators_in_their_ids_do_not_alias() {
    let (service, temp_dir) = create_test_service().await;
    let nested = create_test_context("a", "b/c");
    let other = create_test_context("a/b", "c");

    let first = upload(&service, &nested, "same.txt", b"nested")
        .await
        .unwrap();
    let second = upload(&service, &other, "same.txt", b"other")
        .await
        .unwrap();

    assert_eq!(
        service
            .download_blob(&nested, &first.blob_id)
            .await
            .unwrap(),
        b"nested"
    );
    assert_eq!(
        service
            .download_blob(&other, &second.blob_id)
            .await
            .unwrap(),
        b"other"
    );
    assert_blob_not_found(
        service.download_blob(&other, &first.blob_id).await,
        &first.blob_id,
    );
    assert!(
        !temp_dir.path().join("plexspaces/a/b/c").exists(),
        "separators must be encoded, not become directories"
    );
}

#[tokio::test]
async fn test_empty_namespace_is_a_scope_of_its_own() {
    let (service, _temp_dir) = create_test_service().await;
    let named = create_test_context("tenant-1", "ns-1");
    let empty = create_test_context("tenant-1", "");

    let in_named = upload(&service, &named, "n.txt", b"named").await.unwrap();
    let in_empty = upload(&service, &empty, "e.txt", b"empty").await.unwrap();

    let (blobs, total) = service
        .list_blobs(&empty, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!((blobs.len(), total), (1, 1));
    assert_blob_not_found(
        service.get_metadata(&empty, &in_named.blob_id).await,
        &in_named.blob_id,
    );
    assert_blob_not_found(
        service.get_metadata(&named, &in_empty.blob_id).await,
        &in_empty.blob_id,
    );
}

#[tokio::test]
async fn test_delete_in_the_empty_namespace_removes_metadata_and_object() {
    let (service, temp_dir) = create_test_service().await;
    let empty = create_test_context("tenant-1", "");
    let blob = upload(&service, &empty, "e.txt", b"empty").await.unwrap();
    let object = temp_dir
        .path()
        .join(format!("plexspaces/tenant-1/{}", blob.blob_id));
    assert!(object.exists(), "object stored at {object:?}");

    service.delete_blob(&empty, &blob.blob_id).await.unwrap();

    assert!(!object.exists());
    let (_, total) = service
        .list_blobs(&empty, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 0, "the metadata row must be gone");
}

#[tokio::test]
async fn test_list_blobs_offset_is_not_rounded_to_a_page() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");
    for i in 0..5 {
        upload(
            &service,
            &ctx,
            &format!("f{i}.txt"),
            format!("c{i}").as_bytes(),
        )
        .await
        .unwrap();
    }

    let (all, _) = service
        .list_blobs(&ctx, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    let (window, total) = service
        .list_blobs(&ctx, &ListFilters::default(), 2, 1)
        .await
        .unwrap();

    assert_eq!(total, 5);
    let expected: Vec<_> = all[1..3].iter().map(|b| &b.blob_id).collect();
    assert_eq!(
        window.iter().map(|b| &b.blob_id).collect::<Vec<_>>(),
        expected
    );
    let negative_offset = service
        .list_blobs(&ctx, &ListFilters::default(), 2, -1)
        .await
        .unwrap_err();
    assert!(
        matches!(&negative_offset, BlobError::InvalidInput(m) if m.starts_with("offset must be")),
        "{negative_offset:?}"
    );
    let empty_page = service
        .list_blobs(&ctx, &ListFilters::default(), 0, 0)
        .await
        .unwrap_err();
    assert!(
        matches!(&empty_page, BlobError::InvalidInput(m) if m.starts_with("page_size must be")),
        "{empty_page:?}"
    );
}

#[tokio::test]
async fn test_open_blob_streams_the_content() {
    use futures::StreamExt;
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");
    let data = vec![7u8; 300_000];
    let blob = upload(&service, &ctx, "big.bin", &data).await.unwrap();

    let (metadata, object) = service.open_blob(&ctx, &blob.blob_id).await.unwrap();
    let mut stream = object.into_stream();
    let mut streamed = Vec::new();
    while let Some(chunk) = stream.next().await {
        streamed.extend_from_slice(&chunk.unwrap());
    }

    assert_eq!(metadata.content_length, data.len() as i64);
    assert_eq!(streamed, data);
    let other = create_test_context("tenant-2", "ns-1");
    assert_blob_not_found(
        service.open_blob(&other, &blob.blob_id).await,
        &blob.blob_id,
    );
}

#[tokio::test]
async fn test_presigned_urls_are_unavailable_for_local_backend() {
    let (service, _temp_dir) = create_test_service().await;
    let ctx = create_test_context("tenant-1", "ns-1");
    let blob = upload(&service, &ctx, "a.txt", b"a").await.unwrap();

    let url = service
        .generate_presigned_url(&ctx, &blob.blob_id, "GET", chrono::Duration::hours(1))
        .await
        .unwrap();
    assert!(url.is_none());
    let missing = service
        .generate_presigned_url(&ctx, "nope", "GET", chrono::Duration::hours(1))
        .await;
    assert!(matches!(missing, Err(BlobError::NotFound(_))));
}

#[tokio::test]
async fn test_reaper_removes_expired_blobs_across_scopes_and_keeps_the_rest() {
    init_sqlx_drivers();
    let pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let repository = Arc::new(SqlBlobRepository::new(pool).await.unwrap());
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(LocalFileSystem::new_with_prefix(temp_dir.path()).unwrap());
    // A batch of one makes the sweep loop over several batches.
    let config = ProtoBlobConfig {
        backend: "local".to_string(),
        prefix: "/plexspaces".to_string(),
        expiry_sweep_batch_size: 1,
        ..Default::default()
    };
    let service = BlobService::with_object_store(config, store, repository.clone());

    let scopes = [("tenant-1", "ns-1"), ("tenant-2", "ns-2")];
    let mut expired = Vec::new();
    for (tenant, namespace) in scopes {
        let ctx = create_test_context(tenant, namespace);
        for name in ["a.txt", "b.txt"] {
            let mut metadata = upload(&service, &ctx, name, b"data").await.unwrap();
            // Re-saving under the same name replaces the row with one that already expired.
            metadata.expires_at = Some(plexspaces_blob::helpers::datetime_to_timestamp(
                chrono::Utc::now() - chrono::Duration::seconds(5),
            ));
            repository.save(&ctx, &metadata).await.unwrap();
            expired.push((ctx.clone(), metadata.blob_id));
        }
    }
    let ctx = create_test_context("tenant-1", "ns-1");
    upload(&service, &ctx, "live.txt", b"data").await.unwrap();
    assert_eq!(walk_files(temp_dir.path()), 5);

    // Hidden from reads before the reaper runs.
    for (ctx, blob_id) in &expired {
        assert!(matches!(
            service.download_blob(ctx, blob_id).await,
            Err(BlobError::NotFound(_))
        ));
    }

    assert_eq!(service.reap_expired().await.unwrap(), 4);
    assert_eq!(
        walk_files(temp_dir.path()),
        1,
        "only the live blob's object remains"
    );
    assert!(repository
        .list_expired(chrono::Utc::now(), 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(service.reap_expired().await.unwrap(), 0);
    assert_eq!(
        service
            .download_blob_by_name(&ctx, "live.txt")
            .await
            .unwrap(),
        b"data"
    );
}
