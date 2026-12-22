// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// Consolidated facet tests from:
// - facet_service_debug.rs (4 tests)
// - facet_service_integration.rs (5 tests + 1 feature-gated)
// - facet_storage_test.rs (1 test)
// Total: 10 tests (+1 feature-gated)

use super::test_helpers::{
    check_virtual_actor_exists_triplet, lookup_actor_ref, registry_tell, spawn_actor_helper,
    test_runtime_actor_id,
};

use plexspaces_actor::ActorBuilder;
use plexspaces_actor::{Actor as ActorTrait, ActorContext, Message};
use plexspaces_journaling::TimerFacet;
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_test_utils::messages::create_test_message;
use plexspaces_test_utils::test_db::TestDb;
use std::sync::Arc;
use std::time::Duration;

// =============================================================================
// COMMON HELPERS
// =============================================================================

/// Simple behavior for testing
struct TestBehavior;

#[async_trait::async_trait]
impl ActorTrait for TestBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), plexspaces_actor::BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenServer
    }
}

/// Helper to create a test node
async fn create_test_node() -> (TestDb, Arc<Node>) {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
    (test_db, Arc::new(node))
}

async fn create_timer_facet(
    service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
) -> Box<TimerFacet> {
    let actor_service = service_locator
        .get_actor_service()
        .await
        .expect("ActorService registered on node");
    Box::new(TimerFacet::new(serde_json::json!({}), 50, actor_service))
}

// =============================================================================
// FACET DEBUG TESTS (from facet_service_debug.rs - 4 tests)
// =============================================================================

/// Test 1: Spawn actor WITHOUT facets - should not hang
#[tokio::test]
async fn test_spawn_actor_no_facets() {
    let (_db, node) = create_test_node().await;

    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("test-actor")
        .with_tenant_id("test-tenant")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let actor_id = actor_ref.id().clone();

    let registration_future = async {
        loop {
            if lookup_actor_ref(&node, &actor_id)
                .await
                .ok()
                .flatten()
                .is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), registration_future)
        .await
        .expect("Actor should be registered within 5 seconds");

    assert_eq!(actor_id, test_runtime_actor_id("test-actor", "test-node"));
}

/// Test 2: Attach facet WITHOUT spawning - should not hang
#[tokio::test]
async fn test_attach_facet_no_spawn() {
    let (_db, node) = create_test_node().await;
    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("test-actor")
        .with_tenant_id("test-tenant")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let timer_facet = create_timer_facet(node.service_locator()).await;
    actor.attach_facet(timer_facet).await.unwrap();

    let facets = actor.facets();
    let facets_guard = facets.read().await;
    let facet_types = facets_guard.list_facets();
    assert!(facet_types.contains(&"timer".to_string()));
}

/// Test 3: Spawn actor WITH facet - isolate where hang occurs
#[tokio::test]
async fn test_spawn_actor_with_facet() {
    let (_db, node) = create_test_node().await;

    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("test-actor")
        .with_tenant_id("test-tenant")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let timer_facet = create_timer_facet(node.service_locator()).await;
    actor.attach_facet(timer_facet).await.unwrap();

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let actor_id = actor_ref.id().clone();

    let registration_future = async {
        loop {
            if lookup_actor_ref(&node, &actor_id)
                .await
                .ok()
                .flatten()
                .is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), registration_future)
        .await
        .expect("Actor should be registered within 5 seconds");

    assert_eq!(actor_id, test_runtime_actor_id("test-actor", "test-node"));
}

/// Test 4: Check facet storage after spawn
#[tokio::test]
async fn test_facet_storage_after_spawn() {
    let (_db, node) = create_test_node().await;

    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("test-actor")
        .with_tenant_id("test-tenant")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let timer_facet = create_timer_facet(node.service_locator()).await;
    actor.attach_facet(timer_facet).await.unwrap();

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let actor_id = actor_ref.id().clone();

    let facets = node
        .service_locator()
        .facet_manager()
        .await
        .expect("facet manager registered")
        .facet_container_for_actor(
            &super::test_helpers::helper_ctx(&actor_id),
            actor_id.as_str(),
        )
        .await;
    if let Some(facets_arc) = facets {
        let facets_guard = facets_arc.read().await;
        let _timer_facet_arc = facets_guard.get_facet("timer");
    }
}

// =============================================================================
// FACET SERVICE INTEGRATION TESTS (from facet_service_integration.rs - 5 tests)
// =============================================================================

#[tokio::test]
async fn test_facet_service_get_facet_normal_actor() {
    let (_db, node) = create_test_node().await;

    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("test-actor")
        .with_tenant_id("test-tenant")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let timer_facet = create_timer_facet(node.service_locator()).await;
    actor.attach_facet(timer_facet).await.unwrap();

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let actor_id = actor_ref.id().clone();

    assert!(actor_id.as_str().contains("test-actor"));
    assert!(actor_id.as_str().contains("@"));

    let facets = node
        .service_locator()
        .facet_manager()
        .await
        .expect("facet manager registered")
        .facet_container_for_actor(
            &super::test_helpers::helper_ctx(&actor_id),
            actor_id.as_str(),
        )
        .await;
    assert!(
        facets.is_some(),
        "Facets should be stored for normal actor (actor_id={:?})",
        actor_id
    );

    let facets_arc = facets.unwrap();
    let facets_guard = facets_arc.read().await;
    let timer_facet_arc = facets_guard.get_facet("timer");
    assert!(
        timer_facet_arc.is_some(),
        "TimerFacet should be retrievable"
    );
}

#[tokio::test]
async fn test_facet_service_get_facet_virtual_actor() {
    let (_db, node) = create_test_node().await;

    // Register BehaviorRegistry so lazy virtual actor can be activated via registry_tell
    use plexspaces_actor::ServiceLocator;
    let registry = node
        .service_locator()
        .get_behavior_registry()
        .await
        .unwrap();
    registry
        .register_simple(
            &super::test_helpers::default_behavior_scope(),
            "test",
            "gen_server",
            || {
                Box::pin(
                    async move { Ok(Box::new(TestBehavior) as Box<dyn plexspaces_actor::Actor>) },
                )
            },
        )
        .await
        .unwrap();

    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("virtual-actor")
        .with_tenant_id("test-tenant")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    use plexspaces_journaling::VirtualActorFacet;
    let virtual_facet = Box::new(VirtualActorFacet::new(serde_json::json!({}), 50).unwrap());
    actor.attach_facet(virtual_facet).await.unwrap();

    let timer_facet = create_timer_facet(node.service_locator()).await;
    actor.attach_facet(timer_facet).await.unwrap();

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let actor_id = actor_ref.id().clone();

    // Lazy virtual actor: use registry_tell to activate (routes through ActorRegistry → dispatch_local_message)
    let message = create_test_message(b"activate".to_vec());
    registry_tell(&node, &actor_id, message).await.unwrap();

    let facets =
        plexspaces_test_utils::wait::wait_for(plexspaces_test_utils::wait::HANG_GUARD, || async {
            let (exists, is_active, _) =
                check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
            if !(exists && is_active) {
                return None;
            }
            node.service_locator()
                .facet_manager()
                .await?
                .facet_container_for_actor(
                    &super::test_helpers::helper_ctx(&actor_id),
                    actor_id.as_str(),
                )
                .await
        })
        .await;

    assert!(
        facets.is_some(),
        "Facets should be stored for virtual actor after activation (actor_id={:?})",
        actor_id
    );

    let facets_arc = facets.unwrap();
    let facets_guard = facets_arc.read().await;
    let timer_facet_arc = facets_guard.get_facet("timer");
    assert!(
        timer_facet_arc.is_some(),
        "TimerFacet should be retrievable for virtual actor"
    );
}

#[tokio::test]
async fn test_facet_service_get_facet_not_found() {
    let (_db, node) = create_test_node().await;

    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("no-facet-actor")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let actor_id = actor_ref.id().clone();

    let facets = node
        .service_locator()
        .facet_manager()
        .await
        .expect("facet manager registered")
        .facet_container_for_actor(
            &super::test_helpers::helper_ctx(&actor_id),
            actor_id.as_str(),
        )
        .await;
    if let Some(facets_arc) = facets {
        let facets_guard = facets_arc.read().await;
        let timer_facet_arc = facets_guard.get_facet("timer");
        assert!(timer_facet_arc.is_none(), "TimerFacet should not be found");
    }
}

#[tokio::test]
async fn test_facet_service_facets_cleaned_up_on_unregister() {
    let (_db, node) = create_test_node().await;

    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("cleanup-actor")
        .with_tenant_id("test-tenant")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let timer_facet = create_timer_facet(node.service_locator()).await;
    actor.attach_facet(timer_facet).await.unwrap();

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let actor_id = actor_ref.id().clone();

    let facets = node
        .service_locator()
        .facet_manager()
        .await
        .expect("facet manager registered")
        .facet_container_for_actor(
            &super::test_helpers::helper_ctx(&actor_id),
            actor_id.as_str(),
        )
        .await;
    assert!(facets.is_some(), "Facets should be stored");

    let actor_registry = node.service_locator().actor_registry().await.unwrap();
    actor_registry
        .unregister_with_cleanup(&super::test_helpers::helper_ctx(&actor_id), &actor_id)
        .await
        .unwrap();

    let facets_after = node
        .service_locator()
        .facet_manager()
        .await
        .expect("facet manager registered")
        .facet_container_for_actor(
            &super::test_helpers::helper_ctx(&actor_id),
            actor_id.as_str(),
        )
        .await;
    assert!(
        facets_after.is_none(),
        "Facets should be cleaned up after unregister"
    );
}

// =============================================================================
// FACET STORAGE DIRECT TEST (from facet_storage_test.rs - 1 test)
// =============================================================================

#[tokio::test]
async fn test_facet_storage_direct() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let behavior = Box::new(TestBehavior);
    let actor = ActorBuilder::new(behavior)
        .with_name("test-actor")
        .with_tenant_id("test-tenant")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let timer_facet = create_timer_facet(node.service_locator()).await;
    actor.attach_facet(timer_facet).await.unwrap();

    let facets_before = actor.facets();
    let facets_guard_before = facets_before.read().await;
    let facet_types_before = facets_guard_before.list_facets();
    assert!(
        facet_types_before.contains(&"timer".to_string()),
        "TimerFacet should be attached before spawn"
    );
    drop(facets_guard_before);

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let actor_id = actor_ref.id().clone();

    let facets_arc = node
        .service_locator()
        .facet_manager()
        .await
        .expect("facet manager registered")
        .facet_container_for_actor(
            &super::test_helpers::helper_ctx(&actor_id),
            actor_id.as_str(),
        )
        .await;

    if facets_arc.is_none() {
        panic!("Facets not found for actor_id: {}", actor_id);
    }

    let facets_arc = facets_arc.unwrap();
    let facets_guard = facets_arc.read().await;
    let timer_facet_arc = facets_guard.get_facet("timer");
    assert!(
        timer_facet_arc.is_some(),
        "TimerFacet should be retrievable"
    );
}
