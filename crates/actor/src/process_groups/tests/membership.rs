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

//! Tests of process group membership.

use super::super::*;
use super::*;

/// TEST 5: Can join group
#[tokio::test]
async fn test_join_group() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();

    let ctx =
        RequestContext::new_without_auth(TEST_TENANT.to_string(), TEST_NAMESPACE.to_string());
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0], test_actor_id("actor-1"));
}
/// TEST 6: Cannot join non-existent group
#[tokio::test]
async fn test_cannot_join_nonexistent_group() {
    let registry = create_test_registry().await;

    let result = registry
        .join_group(
            &test_ctx(),
            "nonexistent",
            &test_actor_id("actor-1"),
            vec![],
        )
        .await;
    assert!(matches!(result, Err(ProcessGroupError::GroupNotFound(_))));
}
/// TEST 7: Can join same group multiple times (join_count semantics)
#[tokio::test]
async fn test_multiple_joins() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();

    // Join 3 times
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();

    // Should still appear once in members list
    let ctx = test_ctx();
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0], test_actor_id("actor-1"));
}
/// TEST 8: Can leave group
#[tokio::test]
async fn test_leave_group() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();
    let ctx =
        RequestContext::new_without_auth(TEST_TENANT.to_string(), TEST_NAMESPACE.to_string());
    registry
        .leave_group(&ctx, "test-group", &test_actor_id("actor-1"))
        .await
        .unwrap();

    let ctx = test_ctx();
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 0);
}
/// TEST 9: Leave decrements join_count (must leave equal times to joined)
#[tokio::test]
async fn test_leave_decrements_join_count() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();

    // Join 3 times
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();

    let ctx = test_ctx();
    // Leave twice - should still be member
    registry
        .leave_group(&ctx, "test-group", &test_actor_id("actor-1"))
        .await
        .unwrap();
    registry
        .leave_group(&ctx, "test-group", &test_actor_id("actor-1"))
        .await
        .unwrap();

    let ctx = test_ctx();
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 1);

    // Leave third time - now fully removed
    registry
        .leave_group(&ctx, "test-group", &test_actor_id("actor-1"))
        .await
        .unwrap();

    let ctx = test_ctx();
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 0);
}
/// TEST 10: Cannot leave group not joined
#[tokio::test]
async fn test_cannot_leave_unjoined_group() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();

    let ctx = test_ctx();
    let result = registry
        .leave_group(&ctx, "test-group", &test_actor_id("actor-1"))
        .await;
    assert!(matches!(
        result,
        Err(ProcessGroupError::ActorNotInGroup { .. })
    ));
}
/// TEST 11: Can get all members
#[tokio::test]
async fn test_get_all_members() {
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
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-3"), vec![])
        .await
        .unwrap();

    let ctx = test_ctx();
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 3);
    assert!(members.contains(&test_actor_id("actor-1")));
    assert!(members.contains(&test_actor_id("actor-2")));
    assert!(members.contains(&test_actor_id("actor-3")));
}
/// TEST 12: Can get local members only
#[tokio::test]
async fn test_get_local_members() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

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

    // All actors are local (same node_id)
    let local_members = registry
        .get_local_members(&ctx, "test-group")
        .await
        .unwrap();
    assert_eq!(local_members.len(), 2);
}
/// TEST 15: Member count updated on join/leave
#[tokio::test]
async fn test_member_count_tracking() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();

    // Join actors
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-1"), vec![])
        .await
        .unwrap();
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-2"), vec![])
        .await
        .unwrap();

    let ctx = test_ctx();
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 2);

    // Leave one actor
    registry
        .leave_group(&ctx, "test-group", &test_actor_id("actor-1"))
        .await
        .unwrap();

    let ctx = test_ctx();
    let members = registry.get_members(&ctx, "test-group").await.unwrap();
    assert_eq!(members.len(), 1);
}
/// TEST 21: Large cluster performance - many members
#[tokio::test]
async fn test_large_cluster_performance() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    registry
        .create_group(&test_ctx(), "large-group")
        .await
        .unwrap();

    // Add 100 actors
    for i in 0..100 {
        registry
            .join_group(
                &test_ctx(),
                "large-group",
                &test_actor_id(&format!("actor-{}", i)),
                vec![],
            )
            .await
            .unwrap();
    }

    // Verify all members
    let members = registry.get_members(&ctx, "large-group").await.unwrap();
    assert_eq!(members.len(), 100);

    // Publish to all - should reach all 100
    let recipients = registry
        .recipients_for_publish(&ctx, "large-group", None)
        .await
        .unwrap();
    assert_eq!(recipients.len(), 100);
}
/// TEST 22: Sequential operations (concurrent testing simplified)
#[tokio::test]
async fn test_sequential_operations() {
    let registry = create_test_registry().await;

    registry
        .create_group(&test_ctx(), "sequential-group")
        .await
        .unwrap();

    // Sequential joins (simulating concurrent behavior)
    for i in 0..10 {
        registry
            .join_group(
                &test_ctx(),
                "sequential-group",
                &test_actor_id(&format!("actor-{}", i)),
                vec![],
            )
            .await
            .unwrap();
    }

    // Verify all members
    let ctx = test_ctx();
    let members = registry
        .get_members(&ctx, "sequential-group")
        .await
        .unwrap();
    assert_eq!(members.len(), 10);

    // Sequential leaves
    for i in 0..10 {
        registry
            .leave_group(
                &ctx,
                "sequential-group",
                &test_actor_id(&format!("actor-{}", i)),
            )
            .await
            .unwrap();
    }

    // Verify all removed
    let members = registry
        .get_members(&ctx, "sequential-group")
        .await
        .unwrap();
    assert_eq!(members.len(), 0);
}
/// TEST 27: Error paths - leave non-existent group
#[tokio::test]
async fn test_leave_nonexistent_group() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();

    let result = registry
        .leave_group(&ctx, "test-group", &test_actor_id("nonexistent-actor"))
        .await;
    assert!(matches!(
        result,
        Err(ProcessGroupError::ActorNotInGroup { .. })
    ));
}
/// TEST 28: Member count accuracy after multiple operations
#[tokio::test]
async fn test_member_count_accuracy() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();
    registry
        .create_group(&test_ctx(), "count-test")
        .await
        .unwrap();

    // Join 3 actors
    for i in 1..=3 {
        registry
            .join_group(
                &test_ctx(),
                "count-test",
                &test_actor_id(&format!("actor-{}", i)),
                vec![],
            )
            .await
            .unwrap();
    }

    // Verify count
    let members = registry.get_members(&ctx, "count-test").await.unwrap();
    assert_eq!(members.len(), 3);

    // Leave one
    registry
        .leave_group(&ctx, "count-test", &test_actor_id("actor-1"))
        .await
        .unwrap();

    // Verify count updated
    let members = registry.get_members(&ctx, "count-test").await.unwrap();
    assert_eq!(members.len(), 2);
}
