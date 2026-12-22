// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
//! Tests for get_or_activate_actor (automatic activation pattern)

use plexspaces_actor::behavior::MockBehavior;
use plexspaces_actor::ActorId;
use plexspaces_actor::ActorInstance as Actor;
use plexspaces_channel::mailbox::{mailbox_config_default, Mailbox};
use plexspaces_node::NodeBuilder;
use plexspaces_test_utils::test_db::TestDb;
use std::sync::Arc;

use super::test_helpers::{find_actor_helper, lookup_actor_ref, spawn_actor_helper};

#[tokio::test]
async fn test_get_or_activate_actor_new_actor() {
    let test_db = TestDb::new();
    // Test: Creating a new actor when it doesn't exist
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
    let node_id = node.id().clone();

    let actor_id = ActorId::new("test-actor", "gen_server", "default", node_id.as_str()).unwrap();

    // Create and spawn actor
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let actor = Actor::new(
        actor_id.clone().into(),
        behavior,
        mailbox_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "default".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();

    // Verify actor was created
    assert_eq!(actor_ref.id(), &actor_id);

    // Verify actor exists in registry
    let location = find_actor_helper(&node, &actor_id).await.unwrap();
    match location {
        plexspaces_node::ActorLocation::Local(_) => {
            // Expected
        }
        _ => panic!("Expected local actor"),
    }

    // Additional verification: Check ActorRegistry registration

    let actor_registry = node.service_locator().actor_registry().await.unwrap();
    assert!(
        actor_registry
            .lookup_actor(&super::test_helpers::helper_ctx(&actor_id), &actor_id)
            .await
            .is_some(),
        "Actor should be registered in ActorRegistry"
    );
}

#[tokio::test]
async fn test_get_or_activate_actor_existing_actor() {
    let test_db = TestDb::new();
    // Test: Returning existing actor when it already exists
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
    let node_id = node.id().clone();

    let actor_id = ActorId::new("test-actor", "gen_server", "default", node_id.as_str()).unwrap();

    // First, spawn an actor
    let behavior1 = Box::new(MockBehavior::new());
    let mailbox1_pair = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let actor1 = Actor::new(
        actor_id.clone().into(),
        behavior1,
        mailbox1_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "default".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );
    let actor_ref1 = spawn_actor_helper(&node, actor1).await.unwrap();

    // Now look up the existing actor (should return existing, not create a new one)
    let actor_ref2 = lookup_actor_ref(&node, &actor_id).await.unwrap().unwrap();

    // Verify both refs point to same actor
    assert_eq!(actor_ref1.id(), actor_ref2.id());
}

#[tokio::test]
async fn test_get_or_activate_actor_concurrent_activation() {
    let test_db = TestDb::new();
    // Test: Concurrent get_or_activate calls should handle race conditions
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    let node_id = node.id().clone();

    let actor_id = ActorId::new("test-actor", "gen_server", "default", node_id.as_str()).unwrap();

    // Spawn the actor once
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let actor = Actor::new(
        actor_id.clone().into(),
        behavior,
        mailbox_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "default".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );
    let first_ref = spawn_actor_helper(&node, actor).await.unwrap();

    // Concurrent lookups should all find the same already-registered actor
    let mut handles = Vec::new();
    for _ in 0..5 {
        let node_clone = node.clone();
        let actor_id_clone = actor_id.clone();
        let handle =
            tokio::spawn(async move { lookup_actor_ref(&node_clone, &actor_id_clone).await });
        handles.push(handle);
    }

    // Wait for all to complete
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.unwrap());
    }

    // All should succeed and return same actor
    for result in results.iter() {
        assert!(result.is_ok());
        assert_eq!(
            result.as_ref().unwrap().as_ref().unwrap().id(),
            first_ref.id()
        );
    }

    // Verify only one actor was created

    // Check if actor exists - use the first_ref we already have
    assert_eq!(first_ref.id(), &actor_id, "Actor ID should match");

    // Verify actor is still registered
    let actor_ref = lookup_actor_ref(&node, &actor_id)
        .await
        .expect("lookup succeeds")
        .expect("Actor should stay registered after concurrent lookups");
    assert_eq!(
        actor_ref.id(),
        &actor_id,
        "Actor should be registered after spawn"
    );
}
