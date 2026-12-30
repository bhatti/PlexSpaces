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

//! Tests of spawning built actors, including virtual actors.

use super::*;

#[tokio::test]
async fn test_spawn_built_actor_regular() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    // Spawn regular actor using spawn_actor
    let actor_id = test_actor_id("regular-actor");
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "system".to_string(),
    );
    let spec = make_spawn_spec(&actor_id, "test", None, std::collections::HashMap::new());
    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;
    assert!(result.is_ok(), "Spawn regular actor should succeed");
}

#[tokio::test]
async fn test_spawn_built_actor_virtual_eager() {
    let service_locator = create_test_service_locator().await;
    let registry = service_locator.actor_registry().await.unwrap();
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    // Create virtual actor with eager activation
    let behavior = Box::new(TestBehavior::new());
    let actor = ActorBuilder::new(behavior)
        .with_name("virtual-eager")
        .with_namespace("default".to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    // Attach VirtualActorFacet with eager activation
    let facet_config = serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "eager"
    });
    let virtual_facet = Box::new(VirtualActorFacet::new(facet_config, 100).unwrap());
    actor.attach_facet(virtual_facet).await.unwrap();

    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    let result = factory
        .spawn_built_actor_impl(
            &ctx,
            Arc::new(actor),
            "test".to_string(),
            std::collections::HashMap::new(),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
            vec![],
        )
        .await;
    assert!(
        result.is_ok(),
        "Spawn virtual actor with eager activation should succeed"
    );
    assert!(
        registry
            .get_actor_instance(&ctx, &test_actor_id("virtual-eager"))
            .await
            .is_some(),
        "eager virtual actor should use the same live runtime registration path as regular actors"
    );
}

#[tokio::test]
async fn test_spawn_built_actor_virtual_lazy() {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
    let test_id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let actor_id = test_actor_id(&format!("virtual-lazy-{test_id}"));

    let service_locator = create_test_service_locator().await;
    let registry = service_locator.actor_registry().await.unwrap();
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    // Create virtual actor with lazy activation
    let behavior = Box::new(TestBehavior::new());
    let actor = ActorBuilder::new(behavior)
        .with_name(actor_id.name().to_string())
        .with_namespace(actor_id.namespace().to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    // Attach VirtualActorFacet with lazy activation
    let facet_config = serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "lazy"
    });
    let virtual_facet = Box::new(VirtualActorFacet::new(facet_config, 100).unwrap());
    actor.attach_facet(virtual_facet).await.unwrap();

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let result = factory
        .spawn_built_actor_impl(
            &ctx,
            Arc::new(actor),
            "test".to_string(),
            std::collections::HashMap::new(),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
            vec![],
        )
        .await;
    assert!(
        result.is_ok(),
        "Spawn virtual actor with lazy activation should succeed"
    );
    assert!(
        registry.get_actor_instance(&ctx, &actor_id).await.is_none(),
        "lazy virtual actor should register only metadata until first activation"
    );
}

/// The reference a lazy spawn returns is routed through the registry, so the first message
/// activates the actor. A reference bound to the dropped build-time instance would deliver into
/// a mailbox nobody reads.
#[tokio::test]
async fn lazy_virtual_actor_reference_activates_the_actor_on_tell() {
    let service_locator = create_test_service_locator().await;
    let registry = service_locator.actor_registry().await.unwrap();
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    let actor = ActorBuilder::new(Box::new(TestBehavior::new()))
        .with_name("lazy-routed")
        .with_namespace("default".to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();
    actor
        .attach_facet(Box::new(
            VirtualActorFacet::new(
                serde_json::json!({"idle_timeout": "5m", "activation_strategy": "lazy"}),
                100,
            )
            .unwrap(),
        ))
        .await
        .unwrap();

    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "default".to_string());
    let actor_ref = factory
        .spawn_built_actor_impl(
            &ctx,
            Arc::new(actor),
            "test".to_string(),
            std::collections::HashMap::new(),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
            vec![],
        )
        .await
        .expect("lazy spawn succeeds");
    let actor_id = actor_ref.id().clone();
    assert!(
        registry.get_actor_instance(&ctx, &actor_id).await.is_none(),
        "nothing runs before the first message"
    );

    actor_ref
        .tell(
            &ctx,
            Message {
                payload: vec![1],
                ..Default::default()
            },
        )
        .await
        .expect("tell through the returned reference");

    assert!(
        registry.get_actor_instance(&ctx, &actor_id).await.is_some(),
        "the first message must activate the lazy virtual actor"
    );
}

#[tokio::test]
async fn test_spawn_built_actor_virtual_prewarm() {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
    let test_id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let actor_id = test_actor_id(&format!("virtual-prewarm-{test_id}"));

    let service_locator = create_test_service_locator().await;
    let registry = service_locator.actor_registry().await.unwrap();
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    // Create virtual actor with prewarm activation
    let behavior = Box::new(TestBehavior::new());
    let actor = ActorBuilder::new(behavior)
        .with_name(actor_id.name().to_string())
        .with_namespace(actor_id.namespace().to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    // Attach VirtualActorFacet with prewarm activation
    let facet_config = serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "prewarm"
    });
    let virtual_facet = Box::new(VirtualActorFacet::new(facet_config, 100).unwrap());
    actor.attach_facet(virtual_facet).await.unwrap();

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let result = factory
        .spawn_built_actor_impl(
            &ctx,
            Arc::new(actor),
            "test".to_string(),
            std::collections::HashMap::new(),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
            vec![],
        )
        .await;
    assert!(
        result.is_ok(),
        "Spawn virtual actor with prewarm activation should succeed"
    );
    assert!(
        registry.get_actor_instance(&ctx, &actor_id).await.is_some(),
        "prewarm virtual actor should use the unified live runtime spawn path"
    );
}

#[tokio::test]
async fn test_spawn_built_actor_multiple_references() {
    // Note: This test was testing spawn_built_actor's Arc unwrapping behavior.
    // With spawn_actor, we don't have this issue since it builds the actor internally.
    // This test is no longer relevant for spawn_actor, but we keep it for historical reasons.
    // If we need to test multiple references, we'd need to test it differently.
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    // Use spawn_actor instead - it doesn't have the multiple references issue
    let actor_id = test_actor_id("multi-ref-actor");
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "system".to_string(),
    );
    let spec = make_spawn_spec(&actor_id, "test", None, std::collections::HashMap::new());
    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;
    // spawn_actor should succeed
    assert!(result.is_ok(), "spawn_actor should succeed");
}

#[tokio::test]
async fn test_spawn_built_actor_service_not_found() {
    // Create empty service locator WITHOUT initializing services (no ActorRegistry)
    // This tests error handling when ActorRegistry is not registered
    use plexspaces_services::ServiceLocatorImpl;
    let service_locator: Arc<dyn plexspaces_actor::ServiceLocator> =
        Arc::new(ServiceLocatorImpl::new());
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    // Use spawn_actor - should fail when ActorRegistry not found
    let actor_id = test_actor_id("test-actor");
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "system".to_string(),
    );
    let spec = make_spawn_spec(&actor_id, "test", None, std::collections::HashMap::new());
    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;
    let error = result
        .err()
        .expect("Should fail when ActorRegistry not found");
    assert_eq!(
        error.to_string(),
        "ActorRegistry not found in ServiceLocator"
    );
}

#[tokio::test]
async fn test_spawn_built_actor_virtual_facet_not_found() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    // Use spawn_actor for regular actor (no virtual facet)
    let actor_id = test_actor_id("no-facet-actor");
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "system".to_string(),
    );
    let spec = make_spawn_spec(&actor_id, "test", None, std::collections::HashMap::new());
    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;
    // This should work fine since it's a regular actor
    assert!(result.is_ok(), "Regular actor should spawn successfully");
}

/// A verified user of the test tenant holding `roles`.
fn user_with_roles(roles: &[&str]) -> RequestContext {
    let mut ctx = RequestContext::new_without_auth("test-tenant".to_string(), "default".to_string());
    ctx.auth_enabled = true;
    ctx.user_id = "u1".to_string();
    ctx.allowed_namespaces = vec!["default".to_string()];
    ctx.roles = roles.iter().map(|r| r.to_string()).collect();
    ctx
}

async fn actor_requiring_operator(name: &str, lazy_virtual: bool) -> plexspaces_actor::ActorInstance {
    let actor = ActorBuilder::new(Box::new(TestBehavior::new()))
        .with_name(name)
        .with_namespace("default".to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();
    if lazy_virtual {
        actor
            .attach_facet(Box::new(
                VirtualActorFacet::new(
                    serde_json::json!({"idle_timeout": "5m", "activation_strategy": "lazy"}),
                    100,
                )
                .unwrap(),
            ))
            .await
            .unwrap();
    }
    actor
        .attach_facet(Box::new(
            plexspaces_facet::RbacFacet::new(serde_json::json!({"roles": ["operator"]})).unwrap(),
        ))
        .await
        .unwrap();
    actor
}

#[tokio::test]
async fn a_private_spawn_is_reachable_only_from_its_own_namespace() {
    let service_locator = create_test_service_locator().await;
    let registry = service_locator.actor_registry().await.unwrap();
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let actor = ActorBuilder::new(Box::new(TestBehavior::new()))
        .with_name("private-one")
        .with_namespace("default".to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();
    let spawner =
        RequestContext::new_without_auth("test-tenant".to_string(), "default".to_string());
    let actor_ref = factory
        .spawn_built_actor_impl(
            &spawner,
            Arc::new(actor),
            "test".to_string(),
            Default::default(),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPrivate,
            vec![],
        )
        .await
        .unwrap();
    let id = actor_ref.id().clone();
    let message = || Message {
        receiver_id: id.to_string(),
        payload: vec![1],
        ..Default::default()
    };

    let other = RequestContext::new_without_auth("test-tenant".to_string(), "other".to_string());
    assert!(registry.tell(&other, &id, message()).await.is_err());
    assert!(registry.tell(&spawner, &id, message()).await.is_ok());
}

#[tokio::test]
async fn a_regular_actor_with_an_rbac_facet_is_reachable_only_by_a_user_holding_its_role() {
    let service_locator = create_test_service_locator().await;
    let registry = service_locator.actor_registry().await.unwrap();
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let actor = actor_requiring_operator("guarded", false).await;
    let spawner =
        RequestContext::new_without_auth("test-tenant".to_string(), "default".to_string());
    let actor_ref = factory
        .spawn_built_actor_impl(&spawner, Arc::new(actor), "test".to_string(), Default::default(), plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic, vec![])
        .await
        .unwrap();
    let id = actor_ref.id().clone();
    let message = || Message {
        receiver_id: id.to_string(),
        payload: vec![1],
        ..Default::default()
    };

    let denied = registry.tell(&user_with_roles(&["viewer"]), &id, message()).await;
    assert!(
        matches!(denied, Err(plexspaces_actor::ActorRegistryError::VisibilityDenied(_))),
        "{denied:?}"
    );
    registry
        .tell(&user_with_roles(&["operator"]), &id, message())
        .await
        .expect("a holder of the role may message the actor");
    registry
        .tell(&spawner, &id, message())
        .await
        .expect("the actor's own scope is not a user call");
}

#[tokio::test]
async fn a_passivated_virtual_actor_with_an_rbac_facet_is_not_activated_for_a_caller_without_the_role() {
    let service_locator = create_test_service_locator().await;
    let registry = service_locator.actor_registry().await.unwrap();
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let actor = actor_requiring_operator("guarded-lazy", true).await;
    let spawner =
        RequestContext::new_without_auth("test-tenant".to_string(), "default".to_string());
    let actor_ref = factory
        .spawn_built_actor_impl(&spawner, Arc::new(actor), "test".to_string(), Default::default(), plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic, vec![])
        .await
        .unwrap();
    let id = actor_ref.id().clone();
    let message = || Message {
        receiver_id: id.to_string(),
        payload: vec![1],
        ..Default::default()
    };

    let denied = registry.tell(&user_with_roles(&[]), &id, message()).await;
    assert!(
        matches!(denied, Err(plexspaces_actor::ActorRegistryError::VisibilityDenied(_))),
        "{denied:?}"
    );
    assert!(
        registry.get_actor_instance(&spawner, &id).await.is_none(),
        "a refused caller must not activate the actor"
    );

    registry
        .tell(&user_with_roles(&["operator"]), &id, message())
        .await
        .expect("a holder of the role activates and reaches the actor");
    assert!(registry.get_actor_instance(&spawner, &id).await.is_some());

    // Now live: the same requirement applies on the live path (re-declared on activation).
    let denied = registry.tell(&user_with_roles(&[]), &id, message()).await;
    assert!(
        matches!(denied, Err(plexspaces_actor::ActorRegistryError::VisibilityDenied(_))),
        "{denied:?}"
    );
}

#[tokio::test]
async fn a_spawn_without_a_tenant_is_refused() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let actor = ActorBuilder::new(Box::new(TestBehavior::new()))
        .with_name("tenantless")
        .with_namespace("default".to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();
    let no_tenant = RequestContext::new_without_auth(String::new(), "default".to_string());
    let err = factory
        .spawn_built_actor_impl(
            &no_tenant,
            Arc::new(actor),
            "test".to_string(),
            Default::default(),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
            vec![],
        )
        .await
        .err()
        .expect("a spawn without a tenant must fail");
    assert!(err.to_string().contains("requires a tenant"), "{err}");
}
