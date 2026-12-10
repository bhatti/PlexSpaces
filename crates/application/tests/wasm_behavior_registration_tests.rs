// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Tests for behavior registration patterns (embedded and WASM)

use async_trait::async_trait;
use plexspaces_test_utils::test_db::TestDb;
use plexspaces_actor::{
    Actor, BehaviorFactory, BehaviorRegistry, Message, RequestContext, RequestContextExt,
    ServiceLocator,
};
use plexspaces_node::NodeBuilder;
use std::sync::Arc;

/// Test that embedded applications can register behaviors explicitly
///
/// ## Purpose
/// Verifies that native Rust applications can register behaviors explicitly
/// using BehaviorRegistry, which is the pattern for embedded apps.
#[tokio::test]
async fn test_embedded_application_explicit_behavior_registration() {
    let test_db = TestDb::new();
    // Create a test node
    let node = NodeBuilder::new("test-node-embedded-registration")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Create a simple test behavior
    struct TestWorker;

    #[async_trait]
    impl Actor for TestWorker {
        async fn handle_message(
            &mut self,
            _ctx: &plexspaces_actor::ActorContext,
            _msg: Message,
        ) -> Result<(), plexspaces_actor::BehaviorError> {
            Ok(())
        }

        fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
            plexspaces_actor::BehaviorType::GenServer
        }
    }

    // Register behavior explicitly (embedded app pattern - async-only)
    let scope = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
    let service_locator = node.service_locator();
    let behavior_registry = service_locator.get_behavior_registry().await.unwrap();
    behavior_registry
        .register_simple(&scope, "app", "worker", || {
            Box::pin(async move {
                Ok(Box::new(TestWorker) as Box<dyn plexspaces_actor::Actor>)
            })
        })
        .await
        .unwrap();

    // Verify behavior is registered
    let registry_opt = service_locator.get_behavior_registry().await;
    assert!(
        registry_opt.is_some(),
        "BehaviorRegistry should be registered"
    );

    let registry = registry_opt.unwrap();
    assert!(
        registry.is_registered(&scope, "worker").await,
        "worker behavior should be registered"
    );
    assert!(
        !registry.is_registered(&scope, "unknown").await,
        "unknown behavior should not be registered"
    );

    // Verify behavior can be created
    let behavior_result = registry.create(&scope, "worker", &[]).await;
    assert!(
        behavior_result.is_ok(),
        "Should be able to create worker behavior"
    );
}

/// Test that BehaviorRegistry supports Arc (interior mutability)
///
/// ## Purpose
/// Verifies that BehaviorRegistry methods work with Arc, enabling sharing
/// across multiple contexts without requiring mutable access.
#[tokio::test]
async fn test_behavior_registry_arc_interior_mutability() {
    struct TestActor;

    #[async_trait]
    impl Actor for TestActor {
        async fn handle_message(
            &mut self,
            _ctx: &plexspaces_actor::ActorContext,
            _msg: Message,
        ) -> Result<(), plexspaces_actor::BehaviorError> {
            Ok(())
        }

        fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
            plexspaces_actor::BehaviorType::GenServer
        }
    }

    // Create registry and wrap in Arc
    let registry = Arc::new(BehaviorRegistry::new());
    let scope = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());

    // Register behaviors using Arc (no mutable access needed, async-only)
    registry
        .register_simple(&scope, "app", "actor1", || {
            Box::pin(async move {
                Ok(Box::new(TestActor) as Box<dyn plexspaces_actor::Actor>)
            })
        })
        .await
        .unwrap();

    registry
        .register_simple(&scope, "app", "actor2", || {
            Box::pin(async move {
                Ok(Box::new(TestActor) as Box<dyn plexspaces_actor::Actor>)
            })
        })
        .await
        .unwrap();

    // Verify behaviors are registered
    assert!(registry.is_registered(&scope, "actor1").await);
    assert!(registry.is_registered(&scope, "actor2").await);

    // Verify behaviors can be created
    let behavior1_result = registry.create(&scope, "actor1", &[]).await;
    assert!(behavior1_result.is_ok());

    let behavior2_result = registry.create(&scope, "actor2", &[]).await;
    assert!(behavior2_result.is_ok());

    // Verify registered_modules() works
    let modules = registry.registered_modules(&scope).await;
    assert_eq!(modules.len(), 2);
    assert!(modules.contains(&"actor1".to_string()));
    assert!(modules.contains(&"actor2".to_string()));
}
