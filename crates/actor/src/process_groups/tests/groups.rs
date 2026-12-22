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

//! Tests of process group groups.

use super::super::*;
use super::*;

/// TEST 1: Can create empty group
#[tokio::test]
async fn test_create_empty_group() {
    let registry = create_test_registry().await;

    let group = registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();

    assert_eq!(group.group_name, "test-group");
    assert_eq!(group.tenant_id, TEST_TENANT);
    assert_eq!(group.namespace, TEST_NAMESPACE);
    assert_eq!(group.member_count, 0);
    assert!(group.member_ids.is_empty());
    assert!(group.created_at.is_some());
}
/// TEST 2: Cannot create duplicate group
#[tokio::test]
async fn test_cannot_create_duplicate_group() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();

    let result = registry.create_group(&test_ctx(), "test-group").await;
    assert!(matches!(
        result,
        Err(ProcessGroupError::GroupAlreadyExists(_))
    ));
}
/// TEST 3: Can delete group
#[tokio::test]
async fn test_delete_group() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();
    let ctx = test_ctx();
    registry.delete_group(&ctx, "test-group").await.unwrap();

    // Verify group no longer exists
    let groups = registry.list_groups(&ctx).await.unwrap();
    assert!(!groups.contains(&"test-group".to_string()));
}
/// TEST 4: Delete is idempotent
#[tokio::test]
async fn test_delete_group_idempotent() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();
    let ctx = test_ctx();
    registry.delete_group(&ctx, "test-group").await.unwrap();

    // Delete again - should succeed (idempotent)
    let result = registry.delete_group(&ctx, "test-group").await;
    assert!(result.is_ok());
}
/// TEST 13: Can list all groups
#[tokio::test]
async fn test_list_groups() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    registry.create_group(&test_ctx(), "group-1").await.unwrap();
    registry.create_group(&test_ctx(), "group-2").await.unwrap();
    registry.create_group(&test_ctx(), "group-3").await.unwrap();

    let groups = registry.list_groups(&ctx).await.unwrap();
    assert_eq!(groups.len(), 3);
    assert!(groups.contains(&"group-1".to_string()));
    assert!(groups.contains(&"group-2".to_string()));
    assert!(groups.contains(&"group-3".to_string()));
}
/// TEST 14: Delete group removes all members
#[tokio::test]
async fn test_delete_group_removes_members() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-2"), vec![])
        .await
        .unwrap();

    let ctx = test_ctx();
    registry.delete_group(&ctx, "test-group").await.unwrap();

    // Re-create group - should be empty
    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 0);
}
/// TEST 23: Multi-tenant isolation
#[tokio::test]
async fn test_multi_tenant_isolation() {
    let registry = create_test_registry().await;
    let ctx1 = RequestContext::new_without_auth("tenant-1".to_string(), TEST_NAMESPACE.to_string());
    let ctx2 = RequestContext::new_without_auth("tenant-2".to_string(), TEST_NAMESPACE.to_string());

    // Create same group name in different tenants
    registry.create_group(&ctx1, "shared-group").await.unwrap();
    registry.create_group(&ctx2, "shared-group").await.unwrap();

    // Join different tenants (use same namespace as create)
    registry
        .join_group(&ctx1, "shared-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();
    registry
        .join_group(&ctx2, "shared-group", &test_actor_id("actor-2"), vec![])
        .await
        .unwrap();

    // Verify isolation
    let members_1 = registry.get_members(&ctx1, "shared-group").await.unwrap();
    assert_eq!(members_1.len(), 1);
    assert_eq!(members_1[0], test_actor_id("actor-1"));

    let members_2 = registry.get_members(&ctx2, "shared-group").await.unwrap();
    assert_eq!(members_2.len(), 1);
    assert_eq!(members_2[0], test_actor_id("actor-2"));
}
/// TEST 25: Error paths - get_members on non-existent group
#[tokio::test]
async fn test_get_members_nonexistent_group() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    let result = registry.get_members(&ctx, "nonexistent").await;
    assert!(matches!(result, Err(ProcessGroupError::GroupNotFound(_))));
}
/// TEST 26: Error paths - get_local_members on non-existent group
#[tokio::test]
async fn test_get_local_members_nonexistent_group() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    let result = registry.get_local_members(&ctx, "nonexistent").await;
    assert!(matches!(result, Err(ProcessGroupError::GroupNotFound(_))));
}
/// TEST 29: List groups with multiple groups
#[tokio::test]
async fn test_list_groups_multiple() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    // Create multiple groups
    for i in 1..=5 {
        registry
            .create_group(&ctx, &format!("group-{}", i))
            .await
            .unwrap();
    }

    let groups = registry.list_groups(&ctx).await.unwrap();
    assert_eq!(groups.len(), 5);
    for i in 1..=5 {
        assert!(groups.contains(&format!("group-{}", i)));
    }
}

/// Process-group series are labelled by tenant and namespace; failures add a closed `reason`.
/// Group names, actor ids and topics are never labels.
#[test]
fn process_group_series_carry_exactly_tenant_namespace_and_reason() {
    use crate::test_metrics::{keys, series_label_keys_async};

    let series = series_label_keys_async(async {
        let registry = create_test_registry().await;
        let ctx = test_ctx();
        registry.create_group(&ctx, "workers").await.unwrap();
        registry.create_group(&ctx, "workers").await.unwrap_err();
        registry
            .join_group(&ctx, "workers", &test_actor_id("w1"), vec![])
            .await
            .unwrap();
        registry
            .join_group(&ctx, "missing", &test_actor_id("w1"), vec![])
            .await
            .unwrap_err();
        registry
            .recipients_for_publish(&ctx, "workers", None)
            .await
            .unwrap();
        registry
            .leave_group(&ctx, "workers", &test_actor_id("w1"))
            .await
            .unwrap();
        registry.delete_group(&ctx, "workers").await.unwrap();
    });

    let scope = keys(&["tenant_id", "namespace"]);
    let failure = keys(&["tenant_id", "namespace", "reason"]);
    for (name, key_set) in [
        ("plexspaces_process_groups_created_total", &scope),
        ("plexspaces_process_groups_create_errors_total", &failure),
        ("plexspaces_process_groups_joins_total", &scope),
        ("plexspaces_process_groups_join_errors_total", &failure),
        ("plexspaces_process_groups_publish_total", &scope),
        ("plexspaces_process_groups_leaves_total", &scope),
        ("plexspaces_process_groups_deleted_total", &scope),
    ] {
        let found = series
            .get(name)
            .unwrap_or_else(|| panic!("{name} missing in {:?}", series.keys()));
        assert_eq!(found, &[key_set.clone()], "{name}");
    }
    assert!(
        series
            .keys()
            .all(|n| !n.ends_with("_seconds") && !n.ends_with("fanout_size")),
        "{:?}",
        series.keys()
    );
}
