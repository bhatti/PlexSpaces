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

//! BlobService scenarios shared by the SQLite and PostgreSQL test suites.
//!
//! Each scenario takes a service over an empty repository and the directory holding its objects.

use super::service_tests::create_test_context;
use plexspaces_blob::{repository::ListFilters, BlobError, BlobService, UploadBlobParams};
use plexspaces_common::RequestContext;
use std::path::Path;
use std::sync::Arc;

/// Asserts that `result` is the not-found refusal for `id`: a blob that does not exist and one
/// that belongs to another tenant or namespace are reported the same way.
pub fn assert_blob_not_found<T>(result: Result<T, BlobError>, id: &str) {
    assert!(
        matches!(&result, Err(BlobError::NotFound(found)) if found == id),
        "expected BlobError::NotFound({id:?})"
    );
}

pub async fn test_upload_and_download(service: Arc<BlobService>, _temp_dir: &Path) {
    let ctx = create_test_context("tenant-1", "ns-1");

    let data = b"Hello, World!".to_vec();
    let metadata = service
        .upload_blob(
            &ctx,
            UploadBlobParams {
                name: "test.txt".to_string(),
                data: data.clone().into(),
                content_type: Some("text/plain".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(metadata.tenant_id, "tenant-1");
    assert_eq!(metadata.namespace, "ns-1");
    assert_eq!(metadata.name, "test.txt");
    assert_eq!(metadata.content_length, data.len() as i64);
    assert!(!metadata.blob_id.is_empty());
    assert_eq!(metadata.sha256.len(), 64);

    // Download
    let downloaded = service
        .download_blob(&ctx, &metadata.blob_id)
        .await
        .unwrap();
    assert_eq!(downloaded, data);
}

pub async fn test_list_blobs(service: Arc<BlobService>, _temp_dir: &Path) {
    let ctx = create_test_context("tenant-1", "ns-1");

    // Upload multiple blobs
    for i in 1..=5 {
        service
            .upload_blob(
                &ctx,
                UploadBlobParams {
                    name: format!("file{}.txt", i),
                    data: format!("content{}", i).into_bytes().into(),
                    blob_group: Some(if i % 2 == 0 { "even" } else { "odd" }.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    // List all
    let (blobs, total) = service
        .list_blobs(&ctx, &ListFilters::default(), 10, 0)
        .await
        .unwrap();

    assert_eq!(total, 5);
    assert_eq!(blobs.len(), 5);

    // Filter by blob_group
    let filters = ListFilters {
        blob_group: Some("even".to_string()),
        ..Default::default()
    };
    let (blobs, total) = service.list_blobs(&ctx, &filters, 10, 0).await.unwrap();

    assert_eq!(total, 2);
    assert_eq!(blobs.len(), 2);
}

pub async fn test_delete_blob(service: Arc<BlobService>, _temp_dir: &Path) {
    let ctx = create_test_context("tenant-1", "ns-1");

    let metadata = service
        .upload_blob(
            &ctx,
            UploadBlobParams {
                name: "test.txt".to_string(),
                data: b"content".to_vec().into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Verify exists
    assert!(service.get_metadata(&ctx, &metadata.blob_id).await.is_ok());

    // Delete
    service.delete_blob(&ctx, &metadata.blob_id).await.unwrap();

    // Verify deleted
    assert_blob_not_found(
        service.get_metadata(&ctx, &metadata.blob_id).await,
        &metadata.blob_id,
    );
    assert_blob_not_found(
        service.download_blob(&ctx, &metadata.blob_id).await,
        &metadata.blob_id,
    );
}

pub async fn test_expiration(service: Arc<BlobService>, _temp_dir: &Path) {
    let ctx = create_test_context("tenant-1", "ns-1");

    use chrono::Duration;
    let metadata = service
        .upload_blob(
            &ctx,
            UploadBlobParams {
                name: "test.txt".to_string(),
                data: b"content".to_vec().into(),
                expires_after: Some(Duration::hours(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert!(metadata.expires_at.is_some());
}

pub async fn test_multi_tenancy_isolation(service: Arc<BlobService>, _temp_dir: &Path) {
    let ctx1 = create_test_context("tenant-1", "ns-1");
    let ctx2 = create_test_context("tenant-2", "ns-1");

    // Upload to tenant-1
    let metadata1 = service
        .upload_blob(
            &ctx1,
            UploadBlobParams {
                name: "file.txt".to_string(),
                data: b"tenant1".to_vec().into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Upload to tenant-2
    let metadata2 = service
        .upload_blob(
            &ctx2,
            UploadBlobParams {
                name: "file.txt".to_string(),
                data: b"tenant2".to_vec().into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // List tenant-1 blobs
    let (blobs, _) = service
        .list_blobs(&ctx1, &ListFilters::default(), 10, 0)
        .await
        .unwrap();

    // Should only see tenant-1 blob
    assert!(blobs.iter().any(|b| b.blob_id == metadata1.blob_id));
    assert!(!blobs.iter().any(|b| b.blob_id == metadata2.blob_id));

    // List tenant-2 blobs
    let (blobs, _) = service
        .list_blobs(&ctx2, &ListFilters::default(), 10, 0)
        .await
        .unwrap();

    // Should only see tenant-2 blob
    assert!(blobs.iter().any(|b| b.blob_id == metadata2.blob_id));
    assert!(!blobs.iter().any(|b| b.blob_id == metadata1.blob_id));

    // Try to access tenant-1 blob from tenant-2 context (should fail)
    assert_blob_not_found(
        service.get_metadata(&ctx2, &metadata1.blob_id).await,
        &metadata1.blob_id,
    );
    assert_blob_not_found(
        service.download_blob(&ctx2, &metadata1.blob_id).await,
        &metadata1.blob_id,
    );
}

pub async fn test_same_name_upload_replaces_the_previous_blob(service: Arc<BlobService>, _temp_dir: &Path) {
    let ctx = create_test_context("tenant-1", "ns-1");

    let old = upload(&service, &ctx, "report.txt", b"v1").await.unwrap();
    let new = upload(&service, &ctx, "report.txt", b"v2").await.unwrap();

    assert_ne!(old.blob_id, new.blob_id);
    assert_eq!(
        service
            .download_blob_by_name(&ctx, "report.txt")
            .await
            .unwrap(),
        b"v2"
    );
    assert_blob_not_found(
        service.get_metadata(&ctx, &old.blob_id).await,
        &old.blob_id,
    );
    let (_, total) = service
        .list_blobs(&ctx, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 1);
}

pub async fn test_concurrent_uploads_of_one_name_leave_exactly_one_blob(
    service: Arc<BlobService>,
    temp_dir: &Path,
    uploads: usize,
) {
    let ctx = create_test_context("tenant-1", "ns-1");

    let tasks = (0..uploads).map(|i| {
        let service = Arc::clone(&service);
        let ctx = ctx.clone();
        tokio::spawn(async move {
            upload(&service, &ctx, "shared.txt", format!("v{i}").as_bytes())
                .await
                .unwrap()
        })
    });
    let uploaded = futures::future::join_all(tasks).await;
    assert_eq!(uploaded.len(), uploads);

    let (live, total) = service
        .list_blobs(&ctx, &ListFilters::default(), 100, 0)
        .await
        .unwrap();
    assert_eq!(total, 1, "{live:?}");
    let survivor = service.download_blob(&ctx, &live[0].blob_id).await.unwrap();
    let survivor = String::from_utf8(survivor).unwrap();
    assert!(
        (0..uploads).any(|i| survivor == format!("v{i}")),
        "the surviving content must be one of the uploads, got {survivor:?}"
    );
    let objects = walk_files(temp_dir);
    assert_eq!(objects, 1, "replaced objects must be removed");
}

pub fn walk_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk_files(&path)
            } else {
                1
            }
        })
        .sum()
}

pub async fn upload(
    service: &BlobService,
    ctx: &RequestContext,
    name: &str,
    data: &[u8],
) -> Result<plexspaces_proto::storage::v1::BlobMetadata, BlobError> {
    service
        .upload_blob(
            ctx,
            UploadBlobParams {
                name: name.to_string(),
                data: data.to_vec().into(),
                ..Default::default()
            },
        )
        .await
}

/// Calls `$run!(scenario_name, ...)` with every plain service scenario (those that take no
/// parameters beyond the service and its object directory).
macro_rules! service_scenarios {
    ($run:ident) => {
        $run!(
            test_upload_and_download,
            test_list_blobs,
            test_delete_blob,
            test_expiration,
            test_multi_tenancy_isolation,
            test_same_name_upload_replaces_the_previous_blob
        );
    };
}
pub(crate) use service_scenarios;
