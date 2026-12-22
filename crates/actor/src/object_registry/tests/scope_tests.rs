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

//! Who sees what: tenant scoping, the system scope, per-type ids, node-death cascade.

use super::*;

/// Options that list everything (the default limit is zero).
fn all() -> DiscoverOptions {
    DiscoverOptions {
        limit: 100,
        ..Default::default()
    }
}

fn tenant(id: &str) -> RequestContext {
    RequestContext::new_without_auth(id.to_string(), "ns".to_string())
}

#[tokio::test]
async fn a_tenant_admin_cannot_discover_another_tenant() {
    let registry = new_registry().await;
    registry
        .register(
            &tenant("tenant-a"),
            create_test_registration("actor-a", ObjectType::ObjectTypeActor),
        )
        .await
        .unwrap();
    registry
        .register(
            &tenant("tenant-b"),
            create_test_registration("actor-b", ObjectType::ObjectTypeActor),
        )
        .await
        .unwrap();

    // The admin flag comes from a tenant-bound JWT claim; it must not widen the scope.
    let tenant_a_admin = tenant("tenant-a").with_admin(true);
    let found = registry.discover(&tenant_a_admin, all()).await.unwrap();
    let ids: Vec<_> = found.iter().map(|r| r.object_id.as_str()).collect();
    assert_eq!(ids, ["actor-a"]);

    let without_namespace =
        RequestContext::new_without_auth("tenant-a".into(), String::new()).with_admin(true);
    let found = registry.discover(&without_namespace, all()).await.unwrap();
    assert!(found.iter().all(|r| r.tenant_id == "tenant-a"), "{found:?}");
    assert_eq!(registry.count(&tenant_a_admin, None).await.unwrap(), 1);
}

#[tokio::test]
async fn the_system_scope_discovers_every_tenant() {
    let registry = new_registry().await;
    registry
        .register(
            &tenant("tenant-a"),
            create_test_registration("actor-a", ObjectType::ObjectTypeActor),
        )
        .await
        .unwrap();
    registry
        .register(
            &tenant("tenant-b"),
            create_test_registration("actor-b", ObjectType::ObjectTypeActor),
        )
        .await
        .unwrap();

    let found = registry
        .discover(&RequestContext::system_admin(), all())
        .await
        .unwrap();

    assert_eq!(found.len(), 2);
    assert_eq!(
        registry
            .count(&RequestContext::system_admin(), None)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn only_the_system_scope_registers_a_node_row() {
    let registry = new_registry().await;
    let node = || {
        let mut node = create_test_registration("node-1", ObjectType::ObjectTypeNode);
        node.node_id = "node-1".to_string();
        node
    };

    for ctx in [tenant("tenant-a"), tenant("tenant-a").with_admin(true)] {
        let refused = registry.register(&ctx, node()).await;
        assert!(
            matches!(refused, Err(ObjectRegistryError::InvalidInput(_))),
            "{refused:?}"
        );
        let refused = registry
            .register_with_unique_alias(&ctx, node(), false)
            .await;
        assert!(
            matches!(refused, Err(ObjectRegistryError::InvalidInput(_))),
            "{refused:?}"
        );
    }
    let system = RequestContext::system_admin().with_namespace("ns".to_string());
    registry.register(&system, node()).await.unwrap();
    assert!(registry
        .lookup(&system, ObjectType::ObjectTypeNode, "node-1")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn ids_are_unique_per_object_type() {
    let registry = new_registry().await;
    let ctx = tenant("t1");
    let node_ctx = RequestContext::system_admin().with_namespace("ns".to_string());
    let mut node = create_test_registration("shared", ObjectType::ObjectTypeNode);
    node.grpc_address = "http://node:1".to_string();
    let mut actor = create_test_registration("shared", ObjectType::ObjectTypeActor);
    actor.grpc_address = "http://actor:2".to_string();
    registry.register(&node_ctx, node).await.unwrap();
    registry.register(&ctx, actor).await.unwrap();

    let node = registry
        .lookup(&node_ctx, ObjectType::ObjectTypeNode, "shared")
        .await
        .unwrap()
        .unwrap();
    let actor = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "shared")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (node.grpc_address.as_str(), actor.grpc_address.as_str()),
        ("http://node:1", "http://actor:2")
    );

    registry
        .unregister(&ctx, ObjectType::ObjectTypeActor, "shared")
        .await
        .unwrap();
    assert!(registry
        .lookup(&node_ctx, ObjectType::ObjectTypeNode, "shared")
        .await
        .unwrap()
        .is_some());
    assert!(registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "shared")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn an_unspecified_object_type_is_rejected() {
    let registry = new_registry().await;
    let ctx = tenant("t1");

    assert!(matches!(
        registry
            .lookup(&ctx, ObjectType::ObjectTypeUnspecified, "x")
            .await,
        Err(ObjectRegistryError::InvalidInput(_))
    ));
    assert!(matches!(
        registry
            .unregister(&ctx, ObjectType::ObjectTypeUnspecified, "x")
            .await,
        Err(ObjectRegistryError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn a_node_death_cascades_across_tenants_for_the_system_scope() {
    let registry = new_registry().await;
    for (name, id) in [("tenant-a", "actor-a"), ("tenant-b", "actor-b")] {
        let mut actor = create_test_registration(id, ObjectType::ObjectTypeActor);
        actor.node_id = "node-1".to_string();
        registry.register(&tenant(name), actor).await.unwrap();
    }

    // A tenant-scoped cascade stays in its tenant.
    assert_eq!(
        registry
            .mark_objects_dead_by_node(&tenant("tenant-a"), "node-1")
            .await
            .unwrap(),
        1
    );
    let b = registry
        .lookup(&tenant("tenant-b"), ObjectType::ObjectTypeActor, "actor-b")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.health_status, HealthStatus::HealthStatusHealthy as i32);

    // The system scope reaches the objects of tenants with a real id.
    assert_eq!(
        registry
            .mark_objects_dead_by_node(&RequestContext::system_admin(), "node-1")
            .await
            .unwrap(),
        1
    );
    let b = registry
        .lookup(&tenant("tenant-b"), ObjectType::ObjectTypeActor, "actor-b")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.health_status, HealthStatus::HealthStatusDead as i32);
}

#[tokio::test]
async fn a_node_reaching_dead_by_missed_heartbeats_takes_every_tenants_actors_with_it() {
    let registry = new_registry().await;
    // Node registrations belong to no tenant, so the scope that records the failure is the
    // tenantless one; the cascade must still reach the actors of every tenant.
    let node_scope = RequestContext::system_admin();
    let mut node = create_test_registration("node-1", ObjectType::ObjectTypeNode);
    node.node_id = "node-1".to_string();
    node.max_heartbeat_failures = 1;
    registry.register(&node_scope, node).await.unwrap();
    for (name, id) in [("tenant-a", "actor-a"), ("tenant-b", "actor-b")] {
        let mut actor = create_test_registration(id, ObjectType::ObjectTypeActor);
        actor.node_id = "node-1".to_string();
        registry.register(&tenant(name), actor).await.unwrap();
    }

    let status = registry
        .record_heartbeat_failure(&node_scope, ObjectType::ObjectTypeNode, "node-1")
        .await
        .unwrap();

    assert_eq!(status, HealthStatus::HealthStatusDead);
    for (name, id) in [("tenant-a", "actor-a"), ("tenant-b", "actor-b")] {
        let actor = registry
            .lookup(&tenant(name), ObjectType::ObjectTypeActor, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            actor.health_status,
            HealthStatus::HealthStatusDead as i32,
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_failed_heartbeat_of_a_missing_object_creates_nothing() {
    let registry = new_registry().await;
    let ctx = tenant("t1");

    let error = registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "ghost")
        .await
        .unwrap_err();

    assert!(
        matches!(error, ObjectRegistryError::ObjectNotFound(_)),
        "{error}"
    );
    assert_eq!(registry.count(&ctx, None).await.unwrap(), 0);
}

#[tokio::test]
async fn racing_registrations_for_one_alias_have_exactly_one_winner() {
    use crate::RegisterResult;
    let registry = std::sync::Arc::new(new_registry().await);
    let ctx = tenant("t1");
    let attempts = 8;
    let mut handles = Vec::new();
    for n in 0..attempts {
        let registry = std::sync::Arc::clone(&registry);
        let ctx = ctx.clone();
        handles.push(tokio::spawn(async move {
            let mut reg =
                create_test_registration(&format!("actor-{n}"), ObjectType::ObjectTypeActor);
            reg.alias = "Counter:solo:ns:t1".to_string();
            registry
                .register_with_unique_alias(&ctx, reg, true)
                .await
                .unwrap()
        }));
    }

    let mut winners = 0;
    for handle in handles {
        if matches!(handle.await.unwrap(), RegisterResult::Registered) {
            winners += 1;
        }
    }

    assert_eq!(winners, 1);
    assert_eq!(
        registry
            .count(&ctx, Some(ObjectType::ObjectTypeActor))
            .await
            .unwrap(),
        1
    );
}
