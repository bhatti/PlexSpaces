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

//! Tests of spawning and stopping actors.

use super::*;

#[tokio::test]
async fn test_spawn_actor_success() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    let actor_id = test_actor_id("spawned-actor");
    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    let spec = make_spawn_spec(&actor_id, "test-type", None, HashMap::new());
    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;

    assert!(result.is_ok(), "Spawn should succeed");
    let _sender = result.unwrap();
}

/// The actor lives in the scope the spawn spec resolves to (its namespace, the caller's
/// tenant), not in the caller's own namespace, and registry registration says so.
#[tokio::test]
async fn spawned_actor_is_registered_in_the_resolved_scope() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    let actor_id = test_actor_id("scoped-actor");
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "caller-ns".to_string());
    let mut spec = make_spawn_spec(&actor_id, "test-type", None, HashMap::new());
    spec.tenant_id = "tenant-a".to_string();
    factory
        .spawn_actor(&ctx, &spec, vec![])
        .await
        .expect("spawn succeeds");

    let registry = service_locator.actor_registry().await.expect("registry");
    let spawned = ActorId::new("scoped-actor", "test-type", "default", "test-node").unwrap();
    let scope = RequestContext::new_without_auth("tenant-a".to_string(), "default".to_string());
    let sender = registry
        .lookup_actor(&scope, &spawned)
        .await
        .expect("the actor is registered under the caller's tenant");
    assert_eq!(sender.tenant_id(), Some("tenant-a"));
    assert_eq!(sender.namespace(), Some("default"));
    let other_tenant =
        RequestContext::new_without_auth("tenant-b".to_string(), "default".to_string());
    assert!(registry
        .lookup_actor(&other_tenant, &spawned)
        .await
        .is_none());
}

/// The system scope stops an actor without naming its tenant when exactly one tenant has it,
/// and refuses to guess when several do.
#[tokio::test]
async fn the_system_scope_stops_an_actor_only_when_one_tenant_has_it() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let registry = service_locator.actor_registry().await.expect("registry");
    let actor_id = test_actor_id("shared-name");
    let tenant_a = RequestContext::new_without_auth("tenant-a".to_string(), "default".to_string());
    let tenant_b = RequestContext::new_without_auth("tenant-b".to_string(), "default".to_string());
    let mut spec = make_spawn_spec(&actor_id, "test-type", None, HashMap::new());

    spec.tenant_id = "tenant-a".to_string();
    factory
        .spawn_actor(&tenant_a, &spec, vec![])
        .await
        .expect("spawn in tenant a");
    spec.tenant_id = "tenant-b".to_string();
    factory
        .spawn_actor(&tenant_b, &spec, vec![])
        .await
        .expect("spawn in tenant b");
    let stopped_id = ActorId::new("shared-name", "test-type", "default", "test-node").unwrap();
    let system = RequestContext::system_admin();

    let ambiguous = factory.stop_actor(&system, &stopped_id).await.unwrap_err();
    assert!(ambiguous.to_string().contains("2 tenants"), "{ambiguous}");
    assert!(registry
        .lookup_actor(&tenant_a, &stopped_id)
        .await
        .is_some());
    assert!(registry
        .lookup_actor(&tenant_b, &stopped_id)
        .await
        .is_some());

    factory
        .stop_actor(&tenant_a, &stopped_id)
        .await
        .expect("tenant a stops its own actor");
    factory
        .stop_actor(&system, &stopped_id)
        .await
        .expect("one tenant left");
    assert!(registry
        .lookup_actor(&tenant_b, &stopped_id)
        .await
        .is_none());

    factory
        .stop_actor(&system, &stopped_id)
        .await
        .expect("an actor no tenant has is already stopped");
}

#[tokio::test]
async fn a_tenant_cannot_stop_the_actor_of_another_tenant() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let registry = service_locator.actor_registry().await.expect("registry");
    let actor_id = test_actor_id("owned");
    let owner = RequestContext::new_without_auth("tenant-a".to_string(), "default".to_string());
    let intruder = RequestContext::new_without_auth("tenant-b".to_string(), "default".to_string());
    let mut spec = make_spawn_spec(&actor_id, "test-type", None, HashMap::new());
    spec.tenant_id = "tenant-a".to_string();
    factory
        .spawn_actor(&owner, &spec, vec![])
        .await
        .expect("spawn");
    let id = ActorId::new("owned", "test-type", "default", "test-node").unwrap();

    let error = factory.stop_actor(&intruder, &id).await.unwrap_err();
    assert!(
        matches!(
            &error,
            plexspaces_actor::ActorFactoryError::NotFound(found) if *found == id.to_string()
        ),
        "another tenant's actor is not found, not forbidden: {error}"
    );
    assert!(registry.lookup_actor(&owner, &id).await.is_some());
}

#[tokio::test]
async fn spawn_for_another_tenant_or_without_a_tenant_is_refused() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;
    let actor_id = test_actor_id("refused-actor");

    let mut spec = make_spawn_spec(&actor_id, "test-type", None, HashMap::new());
    spec.tenant_id = "tenant-b".to_string();
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let error = factory
        .spawn_actor(&ctx, &spec, vec![])
        .await
        .err()
        .expect("refused");
    assert!(
        matches!(&error, plexspaces_actor::ActorFactoryError::ScopeViolation(text)
        if text.contains("Tenant isolation violation")),
        "{error}"
    );

    let spec = make_spawn_spec(&actor_id, "test-type", None, HashMap::new());
    let no_tenant = RequestContext::new_without_auth(String::new(), "ns".to_string());
    let error = factory
        .spawn_actor(&no_tenant, &spec, vec![])
        .await
        .err()
        .expect("refused");
    assert!(
        matches!(&error, plexspaces_actor::ActorFactoryError::ScopeViolation(text)
        if text.contains("requires a caller tenant")),
        "{error}"
    );
}

#[tokio::test]
async fn a_spawn_of_an_unregistered_class_names_the_class() {
    let factory = ActorFactoryImpl::new_arc(create_test_service_locator().await, None).await;
    let actor_id = test_actor_id("no-class");
    let spec = make_spawn_spec(&actor_id, "never-registered", None, HashMap::new());
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "default".to_string());
    let error = factory
        .spawn_actor(&ctx, &spec, vec![])
        .await
        .err()
        .expect("refused");
    assert!(
        matches!(&error, plexspaces_actor::ActorFactoryError::ClassNotRegistered(c)
            if c == "never-registered"),
        "{error}"
    );
}

#[tokio::test]
async fn test_spawn_actor_sets_self_ref_before_init() {
    let service_locator = create_test_service_locator().await;
    let observed_ids = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let behavior_registry = service_locator
        .get_behavior_registry()
        .await
        .expect("behavior registry should be registered for test service locator");
    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    behavior_registry
        .register(&ctx, "test", "self_ref_init", {
            let observed_ids = observed_ids.clone();
            move |_scope, _args| {
                let observed_ids = observed_ids.clone();
                Box::pin(async move {
                    Ok(Box::new(InitReadsActorIdBehavior {
                        observed_ids: observed_ids.clone(),
                    }) as Box<dyn ActorTrait>)
                })
            }
        })
        .await
        .unwrap();

    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;
    // Build spec directly — actor_type from spec drives the spawned ActorId
    use plexspaces_proto::common::v1::ActorIdentity;
    let spec = plexspaces_actor::ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "spawned-actor-init".to_string(),
            actor_type: "self_ref_init".to_string(),
        }),
        namespace: "system".to_string(),
        ..Default::default()
    };
    let expected_actor_id =
        ActorId::new("spawned-actor-init", "self_ref_init", "system", "test-node")
            .expect("valid actor id");

    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;

    assert!(result.is_ok(), "Spawn should succeed");
    let observed_ids = observed_ids.lock().await.clone();
    assert_eq!(
        observed_ids.len(),
        1,
        "init() should be called exactly once"
    );
    assert_eq!(
        observed_ids[0].name(),
        expected_actor_id.name(),
        "init() should see the actor's canonical self_ref-backed ActorId name"
    );
    assert_eq!(
        observed_ids[0].actor_type(),
        expected_actor_id.actor_type(),
        "init() should see the actor's canonical self_ref-backed ActorId type"
    );
}

#[tokio::test]
async fn test_spawn_actor_with_config() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    let actor_id = test_actor_id("spawned-actor-config");
    let config = Some(plexspaces_proto::v1::actor::ActorConfig {
        mailbox: Some(plexspaces_proto::mailbox::v1::MailboxConfig { capacity: 1000, ..Default::default() }),
        enable_persistence: false,
        ..Default::default()
    });

    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    let spec = make_spawn_spec(&actor_id, "test-type", config, HashMap::new());
    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;

    assert!(result.is_ok(), "Spawn with config should succeed");
}

#[tokio::test]
async fn test_spawn_actor_with_labels() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    let actor_id = test_actor_id("spawned-actor-labels");
    let mut labels = HashMap::new();
    labels.insert("namespace".to_string(), "production".to_string());
    labels.insert("env".to_string(), "prod".to_string());

    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    let spec = make_spawn_spec(&actor_id, "test-type", None, labels);
    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;

    assert!(result.is_ok(), "Spawn with labels should succeed");
}

#[tokio::test]
async fn test_spawn_actor_normalize_id() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;

    // Test with actor ID without @ format
    let actor_id = test_actor_id("spawned-actor");
    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    let spec = make_spawn_spec(&actor_id, "test-type", None, HashMap::new());
    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;

    assert!(result.is_ok(), "Spawn should normalize actor ID");
}

/// A class an application registered in its own tenant and namespace is spawnable there and
/// nowhere else: another namespace of the tenant and another tenant get the same "unknown
/// class" as for a class nobody registered, and no behavior is created for them.
#[tokio::test]
async fn a_class_is_spawnable_only_in_the_scope_it_was_registered_in() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let service_locator = create_test_service_locator().await;
    let created = Arc::new(AtomicUsize::new(0));
    let owner = RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string());
    service_locator
        .get_behavior_registry()
        .await
        .expect("behavior registry")
        .register(&owner, "app-a", "private-class", {
            let created = created.clone();
            move |_scope, _args| {
                created.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(Box::new(TestBehavior::new()) as Box<dyn ActorTrait>) })
            }
        })
        .await
        .unwrap();
    let factory = ActorFactoryImpl::new_arc(service_locator, None).await;
    let spawn_in = |ctx: RequestContext, name: &str| {
        let id = ActorId::new(name, "private-class", ctx.namespace(), "test-node").unwrap();
        let spec = make_spawn_spec(&id, "private-class", None, HashMap::new());
        let factory = factory.clone();
        async move { factory.spawn_actor(&ctx, &spec, vec![]).await }
    };

    for (tenant, namespace) in [("tenant-a", "ns-b"), ("tenant-b", "ns-a")] {
        let ctx = RequestContext::new_without_auth(tenant.to_string(), namespace.to_string());
        let error = spawn_in(ctx, "intruder")
            .await
            .err()
            .expect("must be refused");
        assert!(
            matches!(&error, plexspaces_actor::ActorFactoryError::ClassNotRegistered(c)
                if c == "private-class"),
            "{error}"
        );
    }
    assert_eq!(
        created.load(Ordering::SeqCst),
        0,
        "a refused spawn created a behavior"
    );

    spawn_in(owner.clone(), "own")
        .await
        .expect("the owner spawns its own class");
    assert_eq!(created.load(Ordering::SeqCst), 1);
}

/// The build step a supervisor restarts from creates the actor in the spec's scope but neither
/// starts nor registers it, and refuses what a spawn refuses.
#[tokio::test]
async fn building_from_a_spec_creates_an_unregistered_actor_and_refuses_a_foreign_tenant() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let registry = service_locator.actor_registry().await.expect("registry");
    let actor_id = test_actor_id("built-only");
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "caller-ns".to_string());
    let mut spec = make_spawn_spec(&actor_id, "test-type", None, HashMap::new());
    spec.tenant_id = "tenant-a".to_string();

    let actor = factory
        .build_actor_from_spec(&ctx, &spec)
        .await
        .expect("build");

    assert_eq!(actor.context().tenant_id, "tenant-a");
    assert_eq!(actor.context().namespace, "default");
    let scope = RequestContext::new_without_auth("tenant-a".to_string(), "default".to_string());
    assert!(registry.lookup_actor(&scope, actor.id()).await.is_none());

    spec.tenant_id = "tenant-b".to_string();
    let error = factory
        .build_actor_from_spec(&ctx, &spec)
        .await
        .err()
        .expect("refused");
    assert!(
        error.to_string().contains("Tenant isolation violation"),
        "{error}"
    );
}
