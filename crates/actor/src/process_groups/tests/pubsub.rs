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

//! Tests of process group pubsub.

use super::*;

/// TEST 16: Can publish message to group
#[tokio::test]
async fn test_recipients_for_publish() {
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
    registry
        .join_group(&test_ctx(), "test-group", &test_actor_id("actor-3"), vec![])
        .await
        .unwrap();

    // Publish message to group
    let recipients = registry
        .recipients_for_publish(&ctx, "test-group", None)
        .await
        .unwrap();

    // Should have published to all 3 members
    assert_eq!(recipients.len(), 3);
    assert!(recipients.contains(&test_actor_id("actor-1")));
    assert!(recipients.contains(&test_actor_id("actor-2")));
    assert!(recipients.contains(&test_actor_id("actor-3")));
}
/// TEST 17: Cannot publish to non-existent group
#[tokio::test]
async fn test_cannot_publish_to_nonexistent_group() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    let result = registry
        .recipients_for_publish(&ctx, "nonexistent", None)
        .await;
    assert!(matches!(result, Err(ProcessGroupError::GroupNotFound(_))));
}
/// TEST 18: Publish to empty group returns empty list
#[tokio::test]
async fn test_publish_to_empty_group() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    registry
        .create_group(&test_ctx(), "test-group")
        .await
        .unwrap();

    let recipients = registry
        .recipients_for_publish(&ctx, "test-group", None)
        .await
        .unwrap();

    // Empty group returns empty recipient list
    assert_eq!(recipients.len(), 0);
}
/// TEST 19: Topic-based pub/sub - actors subscribe to specific topics
#[tokio::test]
async fn test_topic_based_pubsub() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    registry.create_group(&test_ctx(), "events").await.unwrap();

    // Actor 1 subscribes to "user.login" topic
    registry
        .join_group(
            &test_ctx(),
            "events",
            &test_actor_id("actor-1"),
            vec!["user.login".to_string()],
        )
        .await
        .unwrap();

    // Actor 2 subscribes to "user.logout" topic
    registry
        .join_group(
            &test_ctx(),
            "events",
            &test_actor_id("actor-2"),
            vec!["user.logout".to_string()],
        )
        .await
        .unwrap();

    // Actor 3 subscribes to both topics
    registry
        .join_group(
            &test_ctx(),
            "events",
            &test_actor_id("actor-3"),
            vec!["user.login".to_string(), "user.logout".to_string()],
        )
        .await
        .unwrap();

    // Actor 4 subscribes to all topics (empty list)
    registry
        .join_group(&test_ctx(), "events", &test_actor_id("actor-4"), vec![])
        .await
        .unwrap();

    // Publish to "user.login" topic - should reach actor-1, actor-3, and actor-4
    let recipients = registry
        .recipients_for_publish(&ctx, "events", Some("user.login"))
        .await
        .unwrap();

    assert_eq!(recipients.len(), 3);
    assert!(recipients.contains(&test_actor_id("actor-1")));
    assert!(recipients.contains(&test_actor_id("actor-3")));
    assert!(recipients.contains(&test_actor_id("actor-4")));
    assert!(!recipients.contains(&test_actor_id("actor-2")));

    // Publish to "user.logout" topic - should reach actor-2, actor-3, and actor-4
    let recipients = registry
        .recipients_for_publish(&ctx, "events", Some("user.logout"))
        .await
        .unwrap();

    assert_eq!(recipients.len(), 3);
    assert!(recipients.contains(&test_actor_id("actor-2")));
    assert!(recipients.contains(&test_actor_id("actor-3")));
    assert!(recipients.contains(&test_actor_id("actor-4")));
    assert!(!recipients.contains(&test_actor_id("actor-1")));

    // Publish without topic (broadcast to all) - should reach all actors
    let recipients = registry
        .recipients_for_publish(&ctx, "events", None)
        .await
        .unwrap();

    assert_eq!(recipients.len(), 4);
}
/// TEST 20: Topic merging on multiple joins
#[tokio::test]
async fn test_topic_merging_on_multiple_joins() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    registry.create_group(&test_ctx(), "events").await.unwrap();

    // Join with topic "user.login"
    registry
        .join_group(
            &test_ctx(),
            "events",
            &test_actor_id("actor-1"),
            vec!["user.login".to_string()],
        )
        .await
        .unwrap();

    // Join again with topic "user.logout" - should merge topics
    registry
        .join_group(
            &test_ctx(),
            "events",
            &test_actor_id("actor-1"),
            vec!["user.logout".to_string()],
        )
        .await
        .unwrap();

    // Actor should now receive both topics
    let recipients1 = registry
        .recipients_for_publish(&ctx, "events", Some("user.login"))
        .await
        .unwrap();
    assert!(recipients1.contains(&test_actor_id("actor-1")));

    let recipients2 = registry
        .recipients_for_publish(&ctx, "events", Some("user.logout"))
        .await
        .unwrap();
    assert!(recipients2.contains(&test_actor_id("actor-1")));
}
/// TEST 24: Topic filtering edge cases
#[tokio::test]
async fn test_topic_filtering_edge_cases() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    registry.create_group(&test_ctx(), "topics").await.unwrap();

    // Actor with empty topics (receives all)
    registry
        .join_group(&test_ctx(), "topics", &test_actor_id("actor-all"), vec![])
        .await
        .unwrap();

    // Actor with specific topic
    registry
        .join_group(
            &test_ctx(),
            "topics",
            &test_actor_id("actor-specific"),
            vec!["topic1".to_string()],
        )
        .await
        .unwrap();

    // Publish to non-existent topic - only actor-all receives
    let recipients = registry
        .recipients_for_publish(&ctx, "topics", Some("nonexistent"))
        .await
        .unwrap();
    assert_eq!(recipients.len(), 1);
    assert_eq!(recipients[0], test_actor_id("actor-all"));

    // Publish to topic1 - both receive
    let recipients = registry
        .recipients_for_publish(&ctx, "topics", Some("topic1"))
        .await
        .unwrap();
    assert_eq!(recipients.len(), 2);
    assert!(recipients.contains(&test_actor_id("actor-all")));
    assert!(recipients.contains(&test_actor_id("actor-specific")));
}
/// TEST 30: Publish with empty group (no members)
#[tokio::test]
async fn test_publish_empty_group() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();

    registry
        .create_group(&test_ctx(), "empty-group")
        .await
        .unwrap();

    let recipients = registry
        .recipients_for_publish(&ctx, "empty-group", None)
        .await
        .unwrap();

    assert_eq!(recipients.len(), 0);
}
#[test]
fn merge_topics_is_a_union_without_duplicates() {
    let mut existing = vec!["a".to_string(), "b".to_string()];
    crate::process_groups::merge_topics(&mut existing, vec!["b".to_string(), "c".to_string()]);
    existing.sort();
    assert_eq!(existing, vec!["a", "b", "c"]);
}
#[test]
fn merge_topics_without_new_topics_keeps_the_subscriptions() {
    let mut existing = vec!["b".to_string(), "a".to_string()];
    crate::process_groups::merge_topics(&mut existing, vec![]);
    assert_eq!(existing, vec!["b", "a"]);

    let mut all_topics: Vec<String> = Vec::new();
    crate::process_groups::merge_topics(&mut all_topics, vec![]);
    assert!(all_topics.is_empty());
}
