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

//! Tests of activation of virtual actors.

use super::*;

#[tokio::test]
async fn test_activate_virtual_actor_success() {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
    let test_id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let actor_id = test_actor_id(&format!("test-actor-{test_id}"));

    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    // Get services
    let manager: Arc<VirtualActorManager> = service_locator.virtual_actor_manager().await.unwrap();

    let facet_config = serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "lazy"
    });

    // Register as virtual actor first (needed for activate_virtual_actor to recognize it)
    use plexspaces_journaling::virtual_actor_facet_to_lifecycle_facet;
    let facet_box = {
        let f = virtual_actor_facet_to_lifecycle_facet(
            VirtualActorFacet::new(facet_config, 100).unwrap(),
        );
        Arc::new(tokio::sync::RwLock::new(f))
    };
    {
        use plexspaces_actor::ActorSpawnSpec;
        use plexspaces_proto::common::v1::ActorIdentity;
        let spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: actor_id.name().to_string(),
                actor_type: "gen_server".to_string(),
            }),
            tenant_id: "default".to_string(),
            namespace: "default".to_string(),
            visibility: 0,
            labels: HashMap::from([("source".to_string(), "test".to_string())]),
            ..Default::default()
        };
        manager
            .register(&default_ctx(), actor_id.clone(), facet_box, spec)
            .await
            .unwrap();
    }

    // Activate - this should rebuild the actor from virtual metadata.
    let result = factory
        .activate_virtual_actor(&default_ctx(), &actor_id)
        .await;
    assert!(
        result.is_ok(),
        "Activation should succeed: {:?}",
        result.err()
    );

    let registry: Arc<ActorRegistry> = service_locator.actor_registry().await.unwrap();
    assert!(
        registry
            .get_actor_instance(&default_ctx(), &actor_id)
            .await
            .is_some(),
        "activation should register a running actor instance"
    );
}

#[tokio::test]
async fn test_activate_virtual_actor_already_active() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    // Get services
    let manager: Arc<VirtualActorManager> = service_locator.virtual_actor_manager().await.unwrap();
    let registry: Arc<ActorRegistry> = service_locator.actor_registry().await.unwrap();

    // Register as virtual actor
    let facet_box = {
        use plexspaces_journaling::virtual_actor_facet_to_lifecycle_facet;
        let f = virtual_actor_facet_to_lifecycle_facet(
            VirtualActorFacet::new(
                serde_json::json!({"idle_timeout": "5m", "activation_strategy": "lazy"}),
                100,
            )
            .unwrap(),
        );
        Arc::new(tokio::sync::RwLock::new(f))
    };
    {
        use plexspaces_actor::ActorSpawnSpec;
        use plexspaces_proto::common::v1::ActorIdentity;
        let spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: "test-actor".to_string(),
                actor_type: "gen_server".to_string(),
            }),
            tenant_id: "default".to_string(),
            namespace: "default".to_string(),
            visibility: 0,
            ..Default::default()
        };
        manager
            .register(&default_ctx(), test_actor_id("test-actor"), facet_box, spec)
            .await
            .unwrap();
    }

    // Actually create and start a real actor (not just a mock)
    // This is needed for is_active() to return true
    let behavior = Box::new(TestBehavior::new());
    // Same ServiceLocator as the factory so Actor::start can register in ActorRegistry
    let mut actor = ActorBuilder::new(behavior)
        .with_name("test-actor")
        .with_namespace("default".to_string())
        .with_tenant_id("default".to_string())
        .build(service_locator.clone(), registry.local_node_id())
        .await
        .unwrap();

    // Start the actor (this registers it and sets state to Active)
    actor.start().await.unwrap();

    // Register the actor instance in the registry
    use plexspaces_actor::MessageSender;
    let actor_id = test_actor_id("test-actor");
    let actor_ref = ActorRef::local(
        actor_id.clone(),
        "default".to_string(),
        "default".to_string(),
        actor.mailbox().clone(),
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
    );
    let wrapper: Arc<dyn MessageSender> = Arc::new(actor_ref);

    let ctx = default_ctx();
    registry
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id: actor_id.clone(),
                sender: wrapper,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: Some(Arc::new(actor) as Arc<dyn plexspaces_actor::ActorStateHandle>),
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    manager.mark_activated(&ctx, &actor_id).await.unwrap();

    // Try to activate - should return Ok immediately (actor is already active)
    let result = factory.activate_virtual_actor(&ctx, &actor_id).await;
    assert!(result.is_ok(), "Activation should succeed (already active)");
}

#[tokio::test]
async fn test_activate_virtual_actor_not_virtual() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    // Try to activate non-virtual actor
    let result = factory
        .activate_virtual_actor(&default_ctx(), &test_actor_id("regular-actor"))
        .await;
    assert!(result
        .expect_err("Should fail for non-virtual actor")
        .to_string()
        .contains("not a virtual actor"));
}

#[tokio::test]
async fn test_activate_virtual_actor_not_found() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    // Try to activate actor that was never registered - should fail because no metadata
    let result = factory
        .activate_virtual_actor(&default_ctx(), &test_actor_id("test-actor"))
        .await;
    assert_eq!(
        result.as_ref().unwrap_err().to_string(),
        format!(
            "Actor {} is not a virtual actor",
            test_actor_id("test-actor")
        ),
        "Should fail when virtual actor not found in VirtualActorManager"
    );
    let err_msg = format!("{}", result.as_ref().unwrap_err());
    assert!(
        err_msg.contains("not found") || err_msg.contains("not a virtual actor"),
        "Error should mention not found, got: {}",
        err_msg
    );
}

#[tokio::test]
async fn test_activate_virtual_actor_service_not_found() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    // Try to activate without services registered
    let result = factory
        .activate_virtual_actor(&default_ctx(), &test_actor_id("test-actor"))
        .await;
    let error = result.expect_err("Should fail when ActorRegistry not found");
    assert!(error.to_string().contains("not a virtual actor"), "{error}");
}

/// WS5c: Verify that virtual actor rebuild (activate_virtual_actor) uses the configured
/// idle_timeout from type-level metadata rather than the hard-coded DEFAULT_IDLE_TIMEOUT_SECONDS.
///
/// Before the WS3b fix, rebuild always created a VirtualActorFacet with the default 5-minute
/// idle_timeout regardless of what was configured in annotations or app-config.toml.
#[tokio::test]
async fn test_rebuild_virtual_actor_preserves_idle_timeout() {
    use plexspaces_actor::VirtualActorManager;

    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let manager: Arc<VirtualActorManager> = service_locator.virtual_actor_manager().await.unwrap();

    let actor_id = test_actor_id("idle-timeout-test");
    let actor_type = "gen_server";

    // Step 1: Register type-level metadata with idle_timeout="10m" (non-default).
    manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &actor_type.to_string(),
            &"default".to_string(),
            &"default".to_string(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "10m"), ("activation_strategy", "lazy")],
            )],
        ))
        .await
        .unwrap();

    // Step 2: Register an instance-level virtual actor entry (simulates a registered-but-deactivated actor).
    use plexspaces_journaling::virtual_actor_facet_to_lifecycle_facet;
    let facet_box = {
        let f = virtual_actor_facet_to_lifecycle_facet(
            VirtualActorFacet::new(
                serde_json::json!({"idle_timeout": "5m", "activation_strategy": "lazy"}),
                100,
            )
            .unwrap(),
        );
        Arc::new(tokio::sync::RwLock::new(f))
    };
    {
        use plexspaces_actor::ActorSpawnSpec;
        use plexspaces_proto::common::v1::ActorIdentity;
        let spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: actor_id.name().to_string(),
                actor_type: actor_type.to_string(),
            }),
            tenant_id: "default".to_string(),
            namespace: "default".to_string(),
            visibility: 0,
            ..Default::default()
        };
        manager
            .register(&default_ctx(), actor_id.clone(), facet_box, spec)
            .await
            .unwrap();
    }

    // Step 3: Activate (rebuild) — should pick up idle_timeout from type-level metadata.
    let result = factory
        .activate_virtual_actor(&default_ctx(), &actor_id)
        .await;
    assert!(result.is_ok(), "Activation must succeed: {:?}", result);

    // Step 4: Check the VirtualActorFacet config attached to the spawned actor.
    let actor_registry = service_locator.actor_registry().await.unwrap();
    let facet_manager = actor_registry.facet_manager();
    let facet_container = facet_manager
        .get_facets("default", actor_id.namespace(), actor_id.to_string())
        .await
        .expect("actor should have facets after activation");
    let container = facet_container.read().await;
    let virtual_facet = container
        .get_facet("virtual_actor")
        .expect("VirtualActorFacet must exist after activation");
    let facet_guard = virtual_facet.read().await;
    let config = facet_guard.get_config();

    // The rebuild must use type-level idle_timeout (10m), not the instance default (5m).
    assert_eq!(
        config["idle_timeout"].as_str().unwrap_or(""),
        "10m",
        "Rebuild must honor type-level idle_timeout=10m, not the 5m default; got config={:?}",
        config
    );
}
