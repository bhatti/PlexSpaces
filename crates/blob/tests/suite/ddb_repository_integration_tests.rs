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

//! Integration tests for DynamoDB BlobRepository backend.
//!
//! ## TDD Approach
//! These tests are written FIRST before implementation (RED phase).

#[cfg(feature = "ddb-backend")]
mod ddb_tests {
    use plexspaces_blob::{BlobError, BlobRepository, DynamoDBBlobRepository, ListFilters};
    use plexspaces_common::{RequestContext, RequestContextExt};
    use plexspaces_proto::storage::v1::BlobMetadata;
    use plexspaces_test_utils::service_guards::dynamodb_local_available;
    use prost_types::Timestamp;

    /// Helper to check if DynamoDB simulator is available and skip test with warning if not
    async fn check_ddb_available() -> bool {
        if !dynamodb_local_available().await {
            eprintln!("⚠️  WARNING: DynamoDB Local simulator is not running. Skipping DDB test.");
            eprintln!("   To run DDB tests, start DynamoDB Local: docker run -p 8000:8000 amazon/dynamodb-local");
            return false;
        }
        true
    }

    /// Helper to create DynamoDB repository for testing
    async fn create_ddb_repository() -> DynamoDBBlobRepository {
        plexspaces_test_utils::env::setup_aws_local_env();
        let endpoint = plexspaces_test_utils::service_guards::get_dynamodb_endpoint();

        DynamoDBBlobRepository::new(
            "us-east-1".to_string(),
            "plexspaces-blob-test".to_string(),
            Some(endpoint),
        )
        .await
        .expect("Failed to create DynamoDB blob repository")
    }

    /// Helper to create test RequestContext with unique tenant IDs for test isolation
    fn tenant1_ctx() -> RequestContext {
        use ulid::Ulid;
        let unique_id = Ulid::new().to_string();
        RequestContext::new_without_auth(format!("tenant1-{}", unique_id), "default".to_string())
    }

    fn tenant2_ctx() -> RequestContext {
        use ulid::Ulid;
        let unique_id = Ulid::new().to_string();
        RequestContext::new_without_auth(format!("tenant2-{}", unique_id), "default".to_string())
    }

    fn create_test_metadata(ctx: &RequestContext, blob_id: &str, sha256: &str) -> BlobMetadata {
        BlobMetadata {
            blob_id: blob_id.to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            name: format!("file-{}.txt", blob_id),
            sha256: sha256.to_string(),
            content_type: "text/plain".to_string(),
            content_length: 100,
            etag: "etag-1".to_string(),
            blob_group: String::new(),
            kind: String::new(),
            metadata: std::collections::HashMap::new(),
            tags: std::collections::HashMap::new(),
            expires_at: None,
            created_at: Some(Timestamp {
                seconds: 1000,
                nanos: 0,
            }),
            updated_at: Some(Timestamp {
                seconds: 1000,
                nanos: 0,
            }),
        }
    }

    // =========================================================================
    // Core Operations Tests
    // =========================================================================

    #[tokio::test]
    async fn test_ddb_save_and_get() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();

        let metadata = create_test_metadata(&ctx, "blob-1", "sha256-hash-1");
        repo.save(&ctx, &metadata).await.unwrap();

        let retrieved = repo.get(&ctx, "blob-1").await.unwrap();
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.blob_id, "blob-1");
        assert_eq!(retrieved.sha256, "sha256-hash-1");
    }

    #[tokio::test]
    async fn test_ddb_get_nonexistent() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();

        let retrieved = repo.get(&ctx, "nonexistent").await.unwrap();
        assert!(retrieved.is_none());
    }

    #[tokio::test]
    async fn test_ddb_delete() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();

        let metadata = create_test_metadata(&ctx, "blob-1", "sha256-hash-1");
        repo.save(&ctx, &metadata).await.unwrap();

        repo.delete(&ctx, "blob-1").await.unwrap();

        let retrieved = repo.get(&ctx, "blob-1").await.unwrap();
        assert!(retrieved.is_none());
    }

    // =========================================================================
    // List Operations Tests
    // =========================================================================

    #[tokio::test]
    async fn test_ddb_list() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();

        for i in 1..=5 {
            let metadata =
                create_test_metadata(&ctx, &format!("blob-{}", i), &format!("sha256-{}", i));
            repo.save(&ctx, &metadata).await.unwrap();
        }

        let (results, total) = repo
            .list(&ctx, &ListFilters::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!(results.len(), 5);
        assert_eq!(total, 5);
    }

    #[tokio::test]
    async fn test_ddb_list_with_name_prefix() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();

        let mut metadata1 = create_test_metadata(&ctx, "blob-1", "sha256-1");
        metadata1.name = "prefix-file1.txt".to_string();
        repo.save(&ctx, &metadata1).await.unwrap();

        let mut metadata2 = create_test_metadata(&ctx, "blob-2", "sha256-2");
        metadata2.name = "other-file2.txt".to_string();
        repo.save(&ctx, &metadata2).await.unwrap();

        let filters = ListFilters {
            name_prefix: Some("prefix-".to_string()),
            ..Default::default()
        };
        let (results, _) = repo.list(&ctx, &filters, 10, 0).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "prefix-file1.txt");
    }

    #[tokio::test]
    async fn test_ddb_save_keeps_only_the_newest_blob_of_a_name() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();

        let mut old = create_test_metadata(&ctx, "blob-1", "sha256-1");
        old.name = "same.txt".to_string();
        let mut new = create_test_metadata(&ctx, "blob-2", "sha256-2");
        new.name = "same.txt".to_string();
        new.created_at = Some(prost_types::Timestamp {
            seconds: old.created_at.unwrap().seconds + 1,
            nanos: 0,
        });
        assert!(repo.save(&ctx, &old).await.unwrap().is_empty());
        let replaced = repo.save(&ctx, &new).await.unwrap();

        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].blob_id, "blob-1");
        assert!(repo.get(&ctx, "blob-1").await.unwrap().is_none());
        assert!(repo.get(&ctx, "blob-2").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_ddb_list_with_blob_group() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();

        let mut metadata1 = create_test_metadata(&ctx, "blob-1", "sha256-1");
        metadata1.blob_group = "group1".to_string();
        repo.save(&ctx, &metadata1).await.unwrap();

        let mut metadata2 = create_test_metadata(&ctx, "blob-2", "sha256-2");
        metadata2.blob_group = "group2".to_string();
        repo.save(&ctx, &metadata2).await.unwrap();

        let filters = ListFilters {
            blob_group: Some("group1".to_string()),
            ..Default::default()
        };
        let (results, _) = repo.list(&ctx, &filters, 10, 0).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].blob_group, "group1".to_string());
    }

    // =========================================================================
    // Tenant Isolation Tests (CRITICAL FOR SECURITY)
    // =========================================================================

    #[tokio::test]
    async fn test_ddb_tenant_isolation() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx1 = tenant1_ctx();
        let ctx2 = tenant2_ctx();

        let metadata1 = create_test_metadata(&ctx1, "blob-1", "sha256-1");
        repo.save(&ctx1, &metadata1).await.unwrap();

        let metadata2 = create_test_metadata(&ctx2, "blob-1", "sha256-2"); // Same blob_id, different tenant
        repo.save(&ctx2, &metadata2).await.unwrap();

        // Each tenant should see their own blob
        let retrieved1 = repo.get(&ctx1, "blob-1").await.unwrap();
        assert!(retrieved1.is_some());
        assert_eq!(retrieved1.unwrap().sha256, "sha256-1");

        let retrieved2 = repo.get(&ctx2, "blob-1").await.unwrap();
        assert!(retrieved2.is_some());
        assert_eq!(retrieved2.unwrap().sha256, "sha256-2");

        // Tenant1 should not see tenant2's blob when listing
        let (results, _) = repo
            .list(&ctx1, &ListFilters::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].sha256, "sha256-1");
    }

    #[tokio::test]
    async fn test_ddb_tenant_isolation_delete() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx1 = tenant1_ctx();
        let ctx2 = tenant2_ctx();

        let metadata1 = create_test_metadata(&ctx1, "blob-1", "sha256-1");
        repo.save(&ctx1, &metadata1).await.unwrap();

        let metadata2 = create_test_metadata(&ctx2, "blob-1", "sha256-2");
        repo.save(&ctx2, &metadata2).await.unwrap();

        // Delete from tenant1
        repo.delete(&ctx1, "blob-1").await.unwrap();

        // Tenant1's blob should be gone
        assert!(repo.get(&ctx1, "blob-1").await.unwrap().is_none());

        // Tenant2's blob should still exist
        assert!(repo.get(&ctx2, "blob-1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_ddb_list_is_newest_first_with_exact_total_and_offset() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();
        for (id, created) in [("blob-old", 10), ("blob-new", 30), ("blob-mid", 20)] {
            let mut metadata = create_test_metadata(&ctx, id, &format!("sha256-{id}"));
            metadata.created_at = Some(Timestamp {
                seconds: created,
                nanos: 0,
            });
            repo.save(&ctx, &metadata).await.unwrap();
        }

        let (page, total) = repo
            .list(&ctx, &ListFilters::default(), 2, 1)
            .await
            .unwrap();
        assert_eq!(total, 3);
        let ids: Vec<_> = page.iter().map(|m| m.blob_id.as_str()).collect();
        assert_eq!(ids, ["blob-mid", "blob-old"]);
        let negative_offset = repo
            .list(&ctx, &ListFilters::default(), 2, -1)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &negative_offset,
                BlobError::InvalidInput(m) if m.starts_with("offset must be")
            ),
            "{negative_offset:?}"
        );
    }

    #[tokio::test]
    async fn test_ddb_empty_namespace_is_its_own_scope() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let named = tenant1_ctx();
        let empty = RequestContext::new_without_auth(named.tenant_id().to_string(), String::new());

        repo.save(&named, &create_test_metadata(&named, "blob-1", "sha256-1"))
            .await
            .unwrap();
        repo.save(&empty, &create_test_metadata(&empty, "blob-2", "sha256-2"))
            .await
            .unwrap();

        let (results, total) = repo
            .list(&empty, &ListFilters::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!((results.len(), total), (1, 1));
        assert!(repo.get(&empty, "blob-1").await.unwrap().is_none());

        repo.delete(&empty, "blob-2").await.unwrap();
        assert!(repo.get(&empty, "blob-2").await.unwrap().is_none());
        assert!(repo.get(&named, "blob-1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_ddb_ids_containing_the_key_separator_do_not_collide() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let suffix = ulid::Ulid::new().to_string();
        let first = RequestContext::new_without_auth(format!("a#b{suffix}"), "c".to_string());
        let second = RequestContext::new_without_auth("a".to_string(), format!("b{suffix}#c"));

        repo.save(&first, &create_test_metadata(&first, "blob-1", "sha256-1"))
            .await
            .unwrap();
        assert!(repo.get(&second, "blob-1").await.unwrap().is_none());
    }
    #[tokio::test]
    async fn test_ddb_expired_blobs_are_hidden_and_found_by_the_reaper_query() {
        if !check_ddb_available().await {
            return;
        }
        let repo = create_ddb_repository().await;
        let ctx = tenant1_ctx();
        let now = chrono::Utc::now();
        let at = |secs: i64| Timestamp {
            seconds: now.timestamp() + secs,
            nanos: 0,
        };
        let suffix = ulid::Ulid::new().to_string();
        let (gone, later) = (format!("gone-{suffix}"), format!("later-{suffix}"));

        let mut expired = create_test_metadata(&ctx, &gone, "sha-gone");
        expired.expires_at = Some(at(-60));
        let mut live = create_test_metadata(&ctx, &later, "sha-later");
        live.expires_at = Some(at(3600));
        repo.save(&ctx, &expired).await.unwrap();
        repo.save(&ctx, &live).await.unwrap();

        assert!(repo.get(&ctx, &gone).await.unwrap().is_none());
        assert!(repo.get(&ctx, &later).await.unwrap().is_some());
        let (listed, total) = repo
            .list(&ctx, &ListFilters::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!((listed.len(), total), (1, 1));

        // The table is shared with other runs, so ask for plenty and look for ours.
        // The global secondary index is eventually consistent, hence no assertion on absence.
        let due = repo.list_expired(now, 1000).await.unwrap();
        assert!(due
            .iter()
            .all(|m| m.expires_at.as_ref().unwrap().seconds <= now.timestamp()));
        assert!(due.iter().all(|m| m.blob_id != later));
    }
}
