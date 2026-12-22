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

//! Repository scenarios shared by the SQLite and PostgreSQL test suites.
//!
//! Each scenario takes an empty repository and asserts the `BlobRepository` contract; the
//! backends differ only in how they build the repository.

use chrono::Utc;
use plexspaces_blob::helpers::datetime_to_timestamp;
use plexspaces_blob::{
    repository::sql::SqlBlobRepository, repository::ListFilters, BlobRepository,
};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::storage::v1::BlobMetadata;
use std::sync::Arc;

pub fn create_test_metadata(blob_id: &str, tenant_id: &str, namespace: &str) -> BlobMetadata {
    let now = Utc::now();
    BlobMetadata {
        blob_id: blob_id.to_string(),
        tenant_id: tenant_id.to_string(),
        namespace: namespace.to_string(),
        name: "test.txt".to_string(),
        sha256: "a".repeat(64),
        content_type: "text/plain".to_string(),
        content_length: 100,
        etag: String::new(),
        blob_group: String::new(),
        kind: String::new(),
        metadata: std::collections::HashMap::new(),
        tags: std::collections::HashMap::new(),
        expires_at: None,
        created_at: Some(datetime_to_timestamp(now)),
        updated_at: Some(datetime_to_timestamp(now)),
    }
}

pub fn create_test_context(tenant_id: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant_id.to_string(), namespace.to_string())
}

fn create_admin_context(tenant_id: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant_id.to_string(), String::new()).with_admin(true)
}

fn create_internal_context(tenant_id: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant_id.to_string(), String::new()).with_internal(true)
}

pub async fn test_save_and_get(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");
    let metadata = create_test_metadata("blob-1", "tenant-1", "ns-1");

    repo.save(&ctx, &metadata).await.unwrap();
    let retrieved = repo.get(&ctx, "blob-1").await.unwrap().unwrap();

    assert_eq!(retrieved.blob_id, "blob-1");
    assert_eq!(retrieved.tenant_id, "tenant-1");
    assert_eq!(retrieved.namespace, "ns-1");
}

pub async fn test_list_with_filters(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");

    let mut metadata1 = create_test_metadata("blob-1", "tenant-1", "ns-1");
    metadata1.name = "file1.txt".to_string();
    metadata1.blob_group = "group1".to_string();
    repo.save(&ctx, &metadata1).await.unwrap();

    let mut metadata2 = create_test_metadata("blob-2", "tenant-1", "ns-1");
    metadata2.name = "file2.txt".to_string();
    metadata2.blob_group = "group2".to_string();
    repo.save(&ctx, &metadata2).await.unwrap();

    let filters = ListFilters {
        blob_group: Some("group1".to_string()),
        ..Default::default()
    };
    let (results, total) = repo.list(&ctx, &filters, 10, 0).await.unwrap();

    assert_eq!(total, 1);
    assert_eq!(results[0].blob_id, "blob-1");
}

pub async fn test_delete(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");
    let metadata = create_test_metadata("blob-1", "tenant-1", "ns-1");

    repo.save(&ctx, &metadata).await.unwrap();
    assert!(repo.get(&ctx, "blob-1").await.unwrap().is_some());

    repo.delete(&ctx, "blob-1").await.unwrap();
    assert!(repo.get(&ctx, "blob-1").await.unwrap().is_none());
}

pub async fn test_tenant_isolation(repo: Arc<SqlBlobRepository>) {
    let ctx1 = create_test_context("tenant-1", "ns-1");
    let ctx2 = create_test_context("tenant-2", "ns-1");

    let metadata = create_test_metadata("blob-1", "tenant-1", "ns-1");
    repo.save(&ctx1, &metadata).await.unwrap();

    // Should be able to get from tenant-1
    assert!(repo.get(&ctx1, "blob-1").await.unwrap().is_some());

    // Should NOT be able to get from tenant-2 (tenant isolation)
    assert!(repo.get(&ctx2, "blob-1").await.unwrap().is_none());
}

pub async fn test_tenant_validation_on_save(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");

    // Try to save metadata with mismatched tenant_id
    let metadata = create_test_metadata("blob-1", "tenant-2", "ns-1");
    let result = repo.save(&ctx, &metadata).await;
    assert!(result.unwrap_err().to_string().contains("tenant_id"));
}

pub async fn test_namespace_validation_on_save(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");

    // Try to save metadata with mismatched namespace
    let metadata = create_test_metadata("blob-1", "tenant-1", "ns-2");
    let result = repo.save(&ctx, &metadata).await;
    assert!(result.unwrap_err().to_string().contains("namespace"));
}

pub async fn test_namespace_isolation(repo: Arc<SqlBlobRepository>) {
    let ctx1 = create_test_context("tenant-1", "ns-1");
    let ctx2 = create_test_context("tenant-1", "ns-2");

    let metadata = create_test_metadata("blob-1", "tenant-1", "ns-1");
    repo.save(&ctx1, &metadata).await.unwrap();

    // Should be able to get from ns-1
    assert!(repo.get(&ctx1, "blob-1").await.unwrap().is_some());

    // Should NOT be able to get from ns-2 (namespace isolation)
    assert!(repo.get(&ctx2, "blob-1").await.unwrap().is_none());
}

pub async fn test_tenant_and_namespace_isolation_list(repo: Arc<SqlBlobRepository>) {
    let ctx1 = create_test_context("tenant-1", "ns-1");
    let ctx2 = create_test_context("tenant-2", "ns-1");
    let ctx3 = create_test_context("tenant-1", "ns-2");

    // Create blobs in different tenants/namespaces
    let metadata1 = create_test_metadata("blob-1", "tenant-1", "ns-1");
    repo.save(&ctx1, &metadata1).await.unwrap();

    let metadata2 = create_test_metadata("blob-2", "tenant-2", "ns-1");
    repo.save(&ctx2, &metadata2).await.unwrap();

    let metadata3 = create_test_metadata("blob-3", "tenant-1", "ns-2");
    repo.save(&ctx3, &metadata3).await.unwrap();

    // Each context should only see its own blobs
    let (results1, total1) = repo
        .list(&ctx1, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total1, 1);
    assert_eq!(results1[0].blob_id, "blob-1");

    let (results2, total2) = repo
        .list(&ctx2, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total2, 1);
    assert_eq!(results2[0].blob_id, "blob-2");

    let (results3, total3) = repo
        .list(&ctx3, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total3, 1);
    assert_eq!(results3[0].blob_id, "blob-3");
}

pub async fn test_list_sha256_filter(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");
    let mut first = create_test_metadata("blob-1", "tenant-1", "ns-1");
    first.sha256 = "b".repeat(64);
    first.name = "first.txt".to_string();
    let mut second = create_test_metadata("blob-2", "tenant-1", "ns-1");
    second.sha256 = "c".repeat(64);
    second.name = "second.txt".to_string();
    repo.save(&ctx, &first).await.unwrap();
    repo.save(&ctx, &second).await.unwrap();

    let filters = ListFilters {
        sha256: Some("b".repeat(64)),
        ..Default::default()
    };
    let (results, total) = repo.list(&ctx, &filters, 10, 0).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(results[0].blob_id, "blob-1");
}

pub async fn test_list_is_newest_first_and_pages_by_offset(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");
    for (id, age_secs) in [("blob-old", 30), ("blob-new", 10), ("blob-mid", 20)] {
        let mut m = create_test_metadata(id, "tenant-1", "ns-1");
        m.name = format!("{id}.txt");
        m.created_at = Some(datetime_to_timestamp(
            Utc::now() - chrono::Duration::seconds(age_secs),
        ));
        repo.save(&ctx, &m).await.unwrap();
    }

    let (page, total) = repo
        .list(&ctx, &ListFilters::default(), 2, 1)
        .await
        .unwrap();
    assert_eq!(total, 3);
    let ids: Vec<_> = page.iter().map(|m| m.blob_id.as_str()).collect();
    assert_eq!(
        ids,
        ["blob-mid", "blob-old"],
        "offset 1 skips only the newest"
    );
}

pub async fn test_list_rejects_unservable_pages(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");
    for (page_size, offset) in [(0, 0), (-1, 0), (10, -1)] {
        let result = repo
            .list(&ctx, &ListFilters::default(), page_size, offset)
            .await;
        assert!(
            matches!(result, Err(plexspaces_blob::BlobError::InvalidInput(_))),
            "page_size={page_size} offset={offset}"
        );
    }
}

pub async fn test_name_filters_are_literal_and_case_sensitive(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");
    for (id, name) in [
        ("b1", "a_b.txt"),
        ("b2", "axb.txt"),
        ("b3", "a%b.txt"),
        ("b4", "A_B.txt"),
    ] {
        let mut m = create_test_metadata(id, "tenant-1", "ns-1");
        m.name = name.to_string();
        repo.save(&ctx, &m).await.unwrap();
    }
    let ids = |filters: ListFilters| {
        let repo = repo.clone();
        let ctx = ctx.clone();
        async move {
            let (results, _) = repo.list(&ctx, &filters, 10, 0).await.unwrap();
            let mut ids: Vec<_> = results.into_iter().map(|m| m.blob_id).collect();
            ids.sort();
            ids
        }
    };

    let prefix = |p: &str| ListFilters {
        name_prefix: Some(p.to_string()),
        ..Default::default()
    };
    assert_eq!(
        ids(prefix("a_")).await,
        ["b1"],
        "_ is not a wildcard, case differs"
    );
    assert_eq!(ids(prefix("a%")).await, ["b3"], "% is not a wildcard");
    assert_eq!(
        ids(prefix("A")).await,
        ["b4"],
        "prefix match is case-sensitive"
    );
    let exact = ListFilters {
        name: Some("a_b.txt".to_string()),
        ..Default::default()
    };
    assert_eq!(ids(exact).await, ["b1"]);
}

pub async fn test_empty_namespace_is_its_own_scope(repo: Arc<SqlBlobRepository>) {
    let ctx_ns1 = create_test_context("tenant-1", "ns-1");
    let ctx_empty = create_test_context("tenant-1", "");

    repo.save(
        &ctx_ns1,
        &create_test_metadata("blob-1", "tenant-1", "ns-1"),
    )
    .await
    .unwrap();
    repo.save(&ctx_empty, &create_test_metadata("blob-2", "tenant-1", ""))
        .await
        .unwrap();

    // The empty namespace sees only its own blobs, never the tenant's other namespaces.
    let (results, total) = repo
        .list(&ctx_empty, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(results[0].blob_id, "blob-2");
    assert!(repo.get(&ctx_empty, "blob-1").await.unwrap().is_none());
    assert!(repo.get(&ctx_ns1, "blob-2").await.unwrap().is_none());
}

pub async fn test_delete_in_the_empty_namespace_removes_the_row(repo: Arc<SqlBlobRepository>) {
    let ctx_empty = create_test_context("tenant-1", "");
    repo.save(&ctx_empty, &create_test_metadata("blob-1", "tenant-1", ""))
        .await
        .unwrap();

    repo.delete(&ctx_empty, "blob-1").await.unwrap();
    assert!(repo.get(&ctx_empty, "blob-1").await.unwrap().is_none());
    let (_, total) = repo
        .list(&ctx_empty, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 0, "row must be gone, not just hidden from get");
}

pub async fn test_delete_never_crosses_tenant_or_namespace(repo: Arc<SqlBlobRepository>) {
    let owner = create_test_context("tenant-1", "ns-1");
    repo.save(&owner, &create_test_metadata("blob-1", "tenant-1", "ns-1"))
        .await
        .unwrap();

    let other_tenant = create_test_context("tenant-2", "ns-1");
    let other_namespace = create_test_context("tenant-1", "ns-2");
    let blank_tenant = create_test_context("", "ns-1");
    let internal = create_internal_context("tenant-1");
    let admin = create_admin_context("tenant-1");
    let internal_blank = create_internal_context("");
    for ctx in [
        other_tenant,
        other_namespace,
        blank_tenant,
        internal,
        admin,
        internal_blank,
    ] {
        repo.delete(&ctx, "blob-1").await.unwrap();
        assert!(
            repo.get(&owner, "blob-1").await.unwrap().is_some(),
            "delete from tenant={:?} namespace={:?} removed another scope's row",
            ctx.tenant_id(),
            ctx.namespace()
        );
    }
}

pub async fn test_admin_and_internal_contexts_do_not_widen_scope(repo: Arc<SqlBlobRepository>) {
    let ctx_ns1 = create_test_context("tenant-1", "ns-1");
    repo.save(
        &ctx_ns1,
        &create_test_metadata("blob-1", "tenant-1", "ns-1"),
    )
    .await
    .unwrap();

    for ctx in [
        create_admin_context("tenant-1"),
        create_internal_context("tenant-1"),
    ] {
        assert!(repo.get(&ctx, "blob-1").await.unwrap().is_none());
        let (results, total) = repo
            .list(&ctx, &ListFilters::default(), 10, 0)
            .await
            .unwrap();
        assert!(results.is_empty());
        assert_eq!(total, 0);
    }
}

pub async fn test_save_replaces_the_blob_of_the_same_name_and_reports_it(
    repo: Arc<SqlBlobRepository>,
) {
    let ctx = create_test_context("tenant-1", "ns-1");
    let mut first = create_test_metadata("blob-1", "tenant-1", "ns-1");
    first.kind = "old".to_string();
    let mut second = create_test_metadata("blob-2", "tenant-1", "ns-1");
    second.kind = "new".to_string();

    assert!(repo.save(&ctx, &first).await.unwrap().is_empty());
    let replaced = repo.save(&ctx, &second).await.unwrap();

    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].blob_id, "blob-1");
    assert_eq!(replaced[0].kind, "old");
    assert!(repo.get(&ctx, "blob-1").await.unwrap().is_none());
    let (rows, total) = repo
        .list(&ctx, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows[0].blob_id, "blob-2");
    assert_eq!(rows[0].kind, "new");
}

pub async fn test_same_name_in_other_scopes_is_not_replaced(repo: Arc<SqlBlobRepository>) {
    let a = create_test_context("tenant-1", "ns-1");
    let b = create_test_context("tenant-1", "ns-2");
    let c = create_test_context("tenant-2", "ns-1");
    for (ctx, id, tenant, ns) in [
        (&a, "blob-1", "tenant-1", "ns-1"),
        (&b, "blob-2", "tenant-1", "ns-2"),
        (&c, "blob-3", "tenant-2", "ns-1"),
    ] {
        let replaced = repo
            .save(ctx, &create_test_metadata(id, tenant, ns))
            .await
            .unwrap();
        assert!(replaced.is_empty());
    }
    for (ctx, id) in [(&a, "blob-1"), (&b, "blob-2"), (&c, "blob-3")] {
        assert!(repo.get(ctx, id).await.unwrap().is_some());
    }
}

pub async fn test_every_field_round_trips_with_millisecond_timestamps(
    repo: Arc<SqlBlobRepository>,
) {
    let ctx = create_test_context("tenant-1", "ns-1");
    let at = |millis: i64| {
        datetime_to_timestamp(chrono::DateTime::from_timestamp_millis(millis).unwrap())
    };
    let mut saved = create_test_metadata("blob-1", "tenant-1", "ns-1");
    saved.content_length = 5_000_000_000; // above i32::MAX
    saved.etag = "etag-1".to_string();
    saved.blob_group = "group".to_string();
    saved.kind = "kind".to_string();
    saved.metadata = [("k".to_string(), "v".to_string())].into();
    saved.tags = [("t".to_string(), "w".to_string())].into();
    saved.created_at = Some(at(1_700_000_000_123));
    saved.updated_at = Some(at(1_700_000_001_456));
    saved.expires_at = Some(at(1_800_000_000_789));
    repo.save(&ctx, &saved).await.unwrap();

    assert_eq!(repo.get(&ctx, "blob-1").await.unwrap().unwrap(), saved);
    let (listed, _) = repo
        .list(&ctx, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(listed, [saved.clone()]);

    let mut no_expiry = create_test_metadata("blob-2", "tenant-1", "ns-1");
    no_expiry.name = "other.txt".to_string();
    repo.save(&ctx, &no_expiry).await.unwrap();
    assert!(repo
        .get(&ctx, "blob-2")
        .await
        .unwrap()
        .unwrap()
        .expires_at
        .is_none());
}

/// A blob saved with an expiry `secs` seconds from now (negative: already expired).
fn expiring(blob_id: &str, tenant: &str, namespace: &str, secs: i64) -> BlobMetadata {
    let mut m = create_test_metadata(blob_id, tenant, namespace);
    m.name = format!("{blob_id}.txt");
    m.expires_at = Some(datetime_to_timestamp(
        Utc::now() + chrono::Duration::seconds(secs),
    ));
    m
}

pub async fn test_expired_blobs_are_hidden_from_get_and_list(repo: Arc<SqlBlobRepository>) {
    let ctx = create_test_context("tenant-1", "ns-1");
    repo.save(&ctx, &expiring("gone", "tenant-1", "ns-1", -60))
        .await
        .unwrap();
    repo.save(&ctx, &expiring("later", "tenant-1", "ns-1", 3600))
        .await
        .unwrap();
    repo.save(&ctx, &create_test_metadata("forever", "tenant-1", "ns-1"))
        .await
        .unwrap();

    assert!(repo.get(&ctx, "gone").await.unwrap().is_none());
    assert!(repo.get(&ctx, "later").await.unwrap().is_some());
    let (listed, total) = repo
        .list(&ctx, &ListFilters::default(), 10, 0)
        .await
        .unwrap();
    let mut ids: Vec<_> = listed.iter().map(|m| m.blob_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!((ids, total), (vec!["forever", "later"], 2));
}

pub async fn test_list_expired_spans_scopes_oldest_first_within_the_limit(
    repo: Arc<SqlBlobRepository>,
) {
    let a = create_test_context("tenant-a", "ns-1");
    let b = create_test_context("tenant-b", "ns-2");
    repo.save(&a, &expiring("newest", "tenant-a", "ns-1", -10))
        .await
        .unwrap();
    repo.save(&b, &expiring("oldest", "tenant-b", "ns-2", -300))
        .await
        .unwrap();
    repo.save(&a, &expiring("middle", "tenant-a", "ns-1", -100))
        .await
        .unwrap();
    repo.save(&a, &expiring("live", "tenant-a", "ns-1", 3600))
        .await
        .unwrap();
    repo.save(&a, &create_test_metadata("forever", "tenant-a", "ns-1"))
        .await
        .unwrap();

    let ids = |v: Vec<BlobMetadata>| v.into_iter().map(|m| m.blob_id).collect::<Vec<_>>();
    let now = Utc::now();
    assert_eq!(
        ids(repo.list_expired(now, 2).await.unwrap()),
        ["oldest", "middle"]
    );
    assert_eq!(
        ids(repo.list_expired(now, 10).await.unwrap()),
        ["oldest", "middle", "newest"]
    );

    // The reaper deletes through the blob's own scope; the rows then no longer list.
    repo.delete(&b, "oldest").await.unwrap();
    assert_eq!(
        ids(repo.list_expired(now, 10).await.unwrap()),
        ["middle", "newest"]
    );
}

/// Calls `$run!(scenario_name, ...)` with every repository scenario.
macro_rules! repository_scenarios {
    ($run:ident) => {
        $run!(
            test_save_and_get,
            test_list_with_filters,
            test_delete,
            test_tenant_isolation,
            test_tenant_validation_on_save,
            test_namespace_validation_on_save,
            test_namespace_isolation,
            test_tenant_and_namespace_isolation_list,
            test_list_sha256_filter,
            test_list_is_newest_first_and_pages_by_offset,
            test_list_rejects_unservable_pages,
            test_name_filters_are_literal_and_case_sensitive,
            test_empty_namespace_is_its_own_scope,
            test_delete_in_the_empty_namespace_removes_the_row,
            test_delete_never_crosses_tenant_or_namespace,
            test_admin_and_internal_contexts_do_not_widen_scope,
            test_save_replaces_the_blob_of_the_same_name_and_reports_it,
            test_same_name_in_other_scopes_is_not_replaced,
            test_every_field_round_trips_with_millisecond_timestamps,
            test_expired_blobs_are_hidden_from_get_and_list,
            test_list_expired_spans_scopes_oldest_first_within_the_limit
        );
    };
}
pub(crate) use repository_scenarios;
