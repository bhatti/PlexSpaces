// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// Integration tests for WASM blob host functions
// Validates that all blob operations are available via WASM and working correctly
//
// NOTE: These tests are designed to run offline without network access or SSL.
// All tests use in-memory blob storage (LocalFileSystem with temp directory)
// and do not require external services or network connectivity.

#[cfg(feature = "component-model")]
mod tests {
    use object_store::local::LocalFileSystem;
    use plexspaces_actor::ActorId;
    use plexspaces_blob::{repository::sql::SqlBlobRepository, BlobService};
    use plexspaces_proto::storage::v1::BlobConfig as ProtoBlobConfig;
    use plexspaces_wasm_runtime::component_host::plexspaces::actor::blob::Host as BlobHost;
    use plexspaces_wasm_runtime::component_host::plexspaces::actor::types::Context;
    use plexspaces_wasm_runtime::component_host::BlobImpl;
    use plexspaces_wasm_runtime::HostFunctions;
    use std::sync::Arc;
    use tempfile::TempDir;

    async fn create_test_blob_service() -> (Arc<BlobService>, TempDir) {
        // Install sqlx::any default drivers before any database operations
        // This is required for AnyPool to work with sqlite
        sqlx::any::install_default_drivers();

        // Create temp directory for local filesystem
        let temp_dir = TempDir::new().unwrap();
        let local_store = Arc::new(LocalFileSystem::new_with_prefix(temp_dir.path()).unwrap());

        // Use in-memory SQLite database for tests (fast, isolated, no file cleanup needed)
        // Not recovery-related, so memory is appropriate
        // For in-memory SQLite, use max_connections=1 to ensure all operations share the same database
        use sqlx::any::AnyPoolOptions;

        let db_url = "sqlite::memory:";

        let any_pool = AnyPoolOptions::new()
            .max_connections(1)
            .connect(db_url)
            .await
            .unwrap();

        // Auto-apply migrations using new() - migrations are automatically applied
        let repository = Arc::new(
            SqlBlobRepository::new(any_pool)
                .await
                .expect("Failed to create blob repository with migrations"),
        );

        // Create blob config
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

    fn create_test_host_functions_with_blob(blob_service: Arc<BlobService>) -> Arc<HostFunctions> {
        Arc::new(
            HostFunctions::with_all_services(
                None,               // message_sender
                None,               // channel_service
                None,               // keyvalue_store
                None,               // process_group_registry
                None,               // lock_manager
                None,               // object_registry
                None,               // journal_storage
                Some(blob_service), // blob_service
                None,               // elastic_pool_service
                None,               // outbound_http_client
                None,               // shared_timer_pool
            )
            .with_tenant("tenant-a".to_string(), "test-ns".to_string()),
        )
    }

    fn create_test_blob_impl(host_functions: Arc<HostFunctions>) -> BlobImpl {
        BlobImpl {
            actor_id: ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap(),
            host_functions,
        }
    }

    // Helper to create context for tests
    fn test_context(tenant_id: &str, namespace: &str) -> Context {
        Context {
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            headers: vec![],
        }
    }

    /// A guest that names another tenant in its context still reads only its own deploy-time
    /// tenant's blobs, and its uploads land in that tenant.
    #[tokio::test]
    async fn blob_calls_ignore_the_tenant_a_guest_claims() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_a = create_test_host_functions_with_blob(service.clone());
        let host_b = Arc::new(
            HostFunctions::with_all_services(
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(service.clone()),
                None,
                None,
                None,
            )
            .with_tenant("tenant-b".to_string(), "test-ns".to_string()),
        );
        let mut a = create_test_blob_impl(host_a);
        let mut b = create_test_blob_impl(host_b);

        let uploaded = a
            .upload(
                test_context("tenant-b", "test-ns"),
                "bucket".to_string(),
                "secret.txt".to_string(),
                b"a-secret".to_vec(),
                None,
            )
            .await
            .unwrap();

        let stolen = b
            .download(
                test_context("tenant-a", "test-ns"),
                uploaded.blob_id.clone(),
                "bucket".to_string(),
                "secret.txt".to_string(),
            )
            .await;
        // Another tenant's blob looks like a missing one: the refusal does not reveal it exists.
        let refusal = stolen.expect_err("tenant-b read tenant-a's blob by claiming tenant-a");
        assert!(
            refusal.starts_with(r#"{"code":"actor-not-found""#),
            "{refusal}"
        );
        let own = a
            .download(
                test_context("tenant-b", "test-ns"),
                uploaded.blob_id,
                "bucket".to_string(),
                "secret.txt".to_string(),
            )
            .await
            .unwrap();
        assert_eq!(own, b"a-secret".to_vec());
    }

    /// The polyglot (actor-world) host scopes blob calls to the deploy-time tenant as the typed
    /// host does: another tenant's blob is not found by id or by name, and the owner reads it.
    #[tokio::test]
    async fn a_polyglot_guest_never_reads_another_tenants_blob() {
        use plexspaces_wasm_runtime::simple_component_host::plexspaces::actor::host_blob::Host as SimpleBlobHost;
        use plexspaces_wasm_runtime::simple_component_host::SimpleHostImpl;

        let (service, _temp_dir) = create_test_blob_service().await;
        let host_in = |tenant: &str| {
            let functions = HostFunctions::with_all_services(
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(service.clone()),
                None,
                None,
                None,
            )
            .with_tenant(tenant.to_string(), "test-ns".to_string());
            SimpleHostImpl::new(
                ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap(),
                Arc::new(functions),
                None,
            )
        };
        let mut owner = host_in("tenant-a");
        let mut other = host_in("tenant-b");

        let blob_id = owner
            .blob_upload(
                "secret.txt".to_string(),
                b"a-secret".to_vec(),
                "text/plain".to_string(),
            )
            .await
            .unwrap();

        for key in [blob_id.clone(), "secret.txt".to_string()] {
            let refusal = other
                .blob_download(key)
                .await
                .expect_err("tenant-b read tenant-a's blob");
            assert!(refusal.starts_with("Blob not found"), "{refusal}");
        }
        assert_eq!(
            owner.blob_download(blob_id).await.unwrap(),
            b"a-secret".to_vec()
        );
    }

    #[tokio::test]
    async fn test_blob_upload() {
        let (_service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(_service);
        let mut blob_impl = create_test_blob_impl(host_functions);

        let data = b"Hello, World!".to_vec();
        let result = blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "test-key.txt".to_string(),
                data.clone(),
                Some("text/plain".to_string()),
            )
            .await;

        assert!(result.is_ok());
        let metadata = result.unwrap();
        assert_eq!(metadata.bucket, "test-bucket");
        assert_eq!(metadata.key, "test-key.txt");
        assert_eq!(metadata.size, data.len() as u64);
        assert_eq!(metadata.content_type, Some("text/plain".to_string()));
        assert!(metadata.blob_id.len() > 0);
    }

    #[tokio::test]
    async fn test_blob_download() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(service.clone());
        let mut blob_impl = create_test_blob_impl(host_functions);

        // First upload a blob
        let data = b"Test download data".to_vec();
        let upload_result = blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "download-test.txt".to_string(),
                data.clone(),
                Some("text/plain".to_string()),
            )
            .await
            .unwrap();

        // Now download it (pass tenant/namespace from upload)
        let download_result = blob_impl
            .download(
                test_context("test-tenant", "test-namespace"),
                upload_result.blob_id.clone(),
                "test-bucket".to_string(),
                "download-test.txt".to_string(),
            )
            .await;

        assert!(
            download_result.is_ok(),
            "Download failed: {:?}",
            download_result.as_ref().err()
        );
        let downloaded_data = download_result.unwrap();
        assert_eq!(downloaded_data, data);
    }

    #[tokio::test]
    async fn test_blob_delete() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(service.clone());
        let mut blob_impl = create_test_blob_impl(host_functions);

        // Upload a blob
        let data = b"Test delete data".to_vec();
        let upload_result = blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "delete-test.txt".to_string(),
                data,
                Some("text/plain".to_string()),
            )
            .await
            .unwrap();

        // Delete it (pass tenant/namespace from upload)
        let delete_result = blob_impl
            .delete(
                test_context("test-tenant", "test-namespace"),
                upload_result.blob_id.clone(),
                "test-bucket".to_string(),
                "delete-test.txt".to_string(),
            )
            .await;

        assert!(
            delete_result.is_ok(),
            "Delete failed: {:?}",
            delete_result.as_ref().err()
        );

        // Verify it's deleted by trying to download
        let download_result = blob_impl
            .download(
                test_context("test-tenant", "test-namespace"),
                upload_result.blob_id.clone(),
                "test-bucket".to_string(),
                "delete-test.txt".to_string(),
            )
            .await;

        assert_eq!(
            download_result.unwrap_err(),
            format!(
                r#"{{"code":"actor-not-found","message":"Blob download failed: Blob not found: {}"}}"#,
                upload_result.blob_id
            )
        );
    }

    #[tokio::test]
    async fn test_blob_exists() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(service.clone());
        let mut blob_impl = create_test_blob_impl(host_functions);

        // Upload a blob
        let data = b"Test exists data".to_vec();
        let upload_result = blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "exists-test.txt".to_string(),
                data,
                Some("text/plain".to_string()),
            )
            .await
            .unwrap();

        // Check it exists (pass tenant/namespace from upload)
        let exists_result = blob_impl
            .exists(
                test_context("test-tenant", "test-namespace"),
                upload_result.blob_id.clone(),
                "test-bucket".to_string(),
                "exists-test.txt".to_string(),
            )
            .await;

        assert!(
            exists_result.is_ok(),
            "Exists check failed: {:?}",
            exists_result.as_ref().err()
        );
        assert_eq!(
            exists_result.unwrap(),
            true,
            "Blob should exist after upload"
        );

        // Check non-existent blob
        let not_exists_result = blob_impl
            .exists(
                test_context("test-tenant", "test-namespace"),
                "non-existent-id".to_string(),
                "test-bucket".to_string(),
                "non-existent.txt".to_string(),
            )
            .await;

        assert!(not_exists_result.is_ok());
        assert_eq!(not_exists_result.unwrap(), false);
    }

    #[tokio::test]
    async fn test_blob_list_blobs() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(service.clone());
        let mut blob_impl = create_test_blob_impl(host_functions);

        // Upload multiple blobs with different prefixes
        let data1 = b"File 1".to_vec();
        blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "prefix1/file1.txt".to_string(),
                data1,
                Some("text/plain".to_string()),
            )
            .await
            .unwrap();

        let data2 = b"File 2".to_vec();
        blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "prefix1/file2.txt".to_string(),
                data2,
                Some("text/plain".to_string()),
            )
            .await
            .unwrap();

        let data3 = b"File 3".to_vec();
        blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "prefix2/file3.txt".to_string(),
                data3,
                Some("text/plain".to_string()),
            )
            .await
            .unwrap();

        // List with prefix1
        let list_result = blob_impl
            .list_blobs(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "prefix1/".to_string(),
                10,
            )
            .await;

        assert!(list_result.is_ok());
        let blobs = list_result.unwrap();
        assert_eq!(blobs.len(), 2);
        assert!(blobs.iter().any(|b| b.key == "prefix1/file1.txt"));
        assert!(blobs.iter().any(|b| b.key == "prefix1/file2.txt"));
    }

    #[tokio::test]
    async fn test_blob_metadata() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(service.clone());
        let mut blob_impl = create_test_blob_impl(host_functions);

        // Upload a blob
        let data = b"Test metadata data".to_vec();
        let upload_result = blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "metadata-test.txt".to_string(),
                data.clone(),
                Some("text/plain".to_string()),
            )
            .await
            .unwrap();

        // Get metadata (pass tenant/namespace from upload)
        let metadata_result = blob_impl
            .metadata(
                test_context("test-tenant", "test-namespace"),
                upload_result.blob_id.clone(),
                "test-bucket".to_string(),
                "metadata-test.txt".to_string(),
            )
            .await;

        assert!(
            metadata_result.is_ok(),
            "Get metadata failed: {:?}",
            metadata_result.as_ref().err()
        );
        let metadata = metadata_result.unwrap();
        assert_eq!(metadata.blob_id, upload_result.blob_id);
        assert_eq!(metadata.bucket, "test-bucket");
        assert_eq!(metadata.key, "metadata-test.txt");
        assert_eq!(metadata.size, data.len() as u64);
        assert_eq!(metadata.content_type, Some("text/plain".to_string()));
    }

    #[tokio::test]
    async fn test_blob_copy() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(service.clone());
        let mut blob_impl = create_test_blob_impl(host_functions);

        // Upload source blob
        let data = b"Test copy data".to_vec();
        let upload_result = blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "source.txt".to_string(),
                data.clone(),
                Some("text/plain".to_string()),
            )
            .await
            .unwrap();

        // Copy to destination (pass tenant/namespace from upload)
        let copy_result = blob_impl
            .copy(
                test_context("test-tenant", "test-namespace"),
                upload_result.blob_id.clone(),
                "test-bucket".to_string(),
                "source.txt".to_string(),
                "test-bucket".to_string(),
                "dest.txt".to_string(),
            )
            .await;

        assert!(
            copy_result.is_ok(),
            "Copy failed: {:?}",
            copy_result.as_ref().err()
        );
        let dest_metadata = copy_result.unwrap();
        assert_eq!(dest_metadata.bucket, "test-bucket");
        assert_eq!(dest_metadata.key, "dest.txt");
        assert_eq!(dest_metadata.size, data.len() as u64);

        // Verify destination exists and has same content
        let download_result = blob_impl
            .download(
                test_context("test-tenant", "test-namespace"),
                dest_metadata.blob_id,
                "test-bucket".to_string(),
                "dest.txt".to_string(),
            )
            .await;

        assert!(download_result.is_ok());
        assert_eq!(download_result.unwrap(), data);
    }

    #[tokio::test]
    async fn test_blob_upload_without_service() {
        // Test error handling when blob service is not configured
        let host_functions = Arc::new(HostFunctions::with_all_services(
            None, None, None, None, None, None, None, None,
            None, // No blob_service, no elastic_pool
            None, // No outbound HTTP client
            None, // No shared timer pool
        ));
        let mut blob_impl = create_test_blob_impl(host_functions);

        let data = b"Test data".to_vec();
        let result = blob_impl
            .upload(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "test-key.txt".to_string(),
                data,
                Some("text/plain".to_string()),
            )
            .await;

        assert_eq!(
            result.unwrap_err(),
            r#"{"code":"not-implemented","message":"BlobService not available"}"#
        );
    }

    #[tokio::test]
    async fn test_blob_download_nonexistent() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(service);
        let mut blob_impl = create_test_blob_impl(host_functions);

        // Try to download non-existent blob
        let result = blob_impl
            .download(
                test_context("test-tenant", "test-namespace"),
                "non-existent-id".to_string(),
                "test-bucket".to_string(),
                "non-existent.txt".to_string(),
            )
            .await;

        assert_eq!(
            result.unwrap_err(),
            r#"{"code":"actor-not-found","message":"Blob download failed: Blob not found: non-existent-id"}"#
        );
    }

    #[tokio::test]
    async fn test_blob_list_empty() {
        let (service, _temp_dir) = create_test_blob_service().await;
        let host_functions = create_test_host_functions_with_blob(service);
        let mut blob_impl = create_test_blob_impl(host_functions);

        // List with no blobs
        let list_result = blob_impl
            .list_blobs(
                test_context("test-tenant", "test-namespace"),
                "test-bucket".to_string(),
                "nonexistent/".to_string(),
                10,
            )
            .await;

        assert!(list_result.is_ok());
        let blobs = list_result.unwrap();
        assert_eq!(blobs.len(), 0);
    }
}
