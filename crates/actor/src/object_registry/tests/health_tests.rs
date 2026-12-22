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

//! Heartbeats, failure counting, health transitions and stale scans.

use super::*;

#[tokio::test]
async fn test_heartbeat() {
    let registry = new_registry().await;

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let registration = create_test_registration("test-actor@node1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, registration).await.unwrap();

    // Update heartbeat
    registry
        .heartbeat(&ctx, ObjectType::ObjectTypeActor, "test-actor@node1")
        .await
        .unwrap();

    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "test-actor@node1")
        .await
        .unwrap()
        .unwrap();

    assert!(found.last_heartbeat.is_some());
}

#[tokio::test]
async fn test_update_health_status() {
    let registry = new_registry().await;

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());

    let reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, reg).await.unwrap();

    registry
        .update_health_status(
            &ctx,
            ObjectType::ObjectTypeActor,
            "actor-1",
            HealthStatus::HealthStatusDead,
        )
        .await
        .unwrap();

    // Verify by discovering with health filter
    let unhealthy = registry
        .discover(
            &ctx,
            DiscoverOptions {
                health_status: Some(HealthStatus::HealthStatusDead),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(unhealthy.len(), 1);
    assert_eq!(unhealthy[0].object_id, "actor-1");
}

#[tokio::test]
async fn test_record_heartbeat_failure_degraded_then_dead() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    let mut reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    reg.max_heartbeat_failures = 3;
    registry.register(&ctx, reg).await.unwrap();

    // First failure → DEGRADED
    let status = registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();
    assert_eq!(status, HealthStatus::HealthStatusDegraded);

    // Second failure → still DEGRADED (count=2 < max=3)
    let status = registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();
    assert_eq!(status, HealthStatus::HealthStatusDegraded);

    // Third failure → DEAD (count=3 >= max=3)
    let status = registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();
    assert_eq!(status, HealthStatus::HealthStatusDead);

    // Verify stored health status
    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.health_status, HealthStatus::HealthStatusDead as i32);
}

#[tokio::test]
async fn a_failure_after_a_heartbeat_counts_from_zero_again() {
    let registry = new_registry().await;
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let mut reg = create_test_registration("actor-reset", ObjectType::ObjectTypeActor);
    reg.max_heartbeat_failures = 2;
    registry.register(&ctx, reg).await.unwrap();

    let first = registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-reset")
        .await
        .unwrap();
    registry
        .heartbeat(&ctx, ObjectType::ObjectTypeActor, "actor-reset")
        .await
        .unwrap();
    let after_heartbeat = registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-reset")
        .await
        .unwrap();

    assert_eq!(first, HealthStatus::HealthStatusDegraded);
    assert_eq!(
        after_heartbeat,
        HealthStatus::HealthStatusDegraded,
        "the restored health and zeroed count are not overwritten by an earlier failure"
    );
}

#[tokio::test]
async fn test_heartbeat_resets_failure_count_and_restores_healthy() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    let mut reg = create_test_registration("actor-2", ObjectType::ObjectTypeActor);
    reg.max_heartbeat_failures = 3;
    registry.register(&ctx, reg).await.unwrap();

    // Two failures → DEGRADED
    registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-2")
        .await
        .unwrap();
    registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-2")
        .await
        .unwrap();

    // Successful heartbeat restores HEALTHY
    registry
        .heartbeat(&ctx, ObjectType::ObjectTypeActor, "actor-2")
        .await
        .unwrap();

    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "actor-2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.health_status,
        HealthStatus::HealthStatusHealthy as i32
    );
    assert_eq!(found.heartbeat_failure_count, 0);
}

#[tokio::test]
async fn test_custom_max_heartbeat_failures() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    let mut reg = create_test_registration("actor-3", ObjectType::ObjectTypeActor);
    reg.max_heartbeat_failures = 2;
    registry.register(&ctx, reg).await.unwrap();

    // First failure → DEGRADED
    let status = registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-3")
        .await
        .unwrap();
    assert_eq!(status, HealthStatus::HealthStatusDegraded);

    // Second failure → DEAD (max=2)
    let status = registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-3")
        .await
        .unwrap();
    assert_eq!(status, HealthStatus::HealthStatusDead);
}

#[tokio::test]
async fn test_node_dead_cascades_to_objects() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    // Register node
    let node_ctx = RequestContext::system_admin();
    let mut node_reg = create_test_registration("node-1", ObjectType::ObjectTypeNode);
    node_reg.node_id = "node-1".to_string();
    node_reg.max_heartbeat_failures = 1;
    registry.register(&node_ctx, node_reg).await.unwrap();

    // Register actors on that node
    let mut actor1 = create_test_registration("actor-a", ObjectType::ObjectTypeActor);
    actor1.node_id = "node-1".to_string();
    registry.register(&ctx, actor1).await.unwrap();

    let mut actor2 = create_test_registration("actor-b", ObjectType::ObjectTypeActor);
    actor2.node_id = "node-1".to_string();
    registry.register(&ctx, actor2).await.unwrap();

    // Node fails enough → DEAD, cascades to actors
    registry
        .record_heartbeat_failure(&node_ctx, ObjectType::ObjectTypeNode, "node-1")
        .await
        .unwrap();

    // Actors on node should be DEAD
    let actor_a = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "actor-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actor_a.health_status, HealthStatus::HealthStatusDead as i32);

    let actor_b = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "actor-b")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actor_b.health_status, HealthStatus::HealthStatusDead as i32);
}

// ----- Alias placement tests -----

async fn make_registry_for_stale_tests() -> Arc<ObjectRegistryImpl> {
    let repo = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap(),
    );
    Arc::new(ObjectRegistryImpl::new(repo))
}

fn healthy_actor_reg(id: &str) -> ObjectRegistration {
    ObjectRegistration {
        object_id: id.to_string(),
        object_type: ObjectType::ObjectTypeActor as i32,
        grpc_address: "http://test:8000".to_string(),
        health_status: HealthStatus::HealthStatusHealthy as i32,
        max_heartbeat_failures: 3,
        ..Default::default()
    }
}

#[tokio::test]
async fn test_stale_scan_transitions_to_degraded() {
    let registry = make_registry_for_stale_tests().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let admin_ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);

    registry
        .register(&ctx, healthy_actor_reg("actor-stale-1"))
        .await
        .unwrap();

    // threshold=0 → all objects with any heartbeat record are stale
    let stale = registry
        .find_stale_heartbeats(&admin_ctx, 0, None, 100)
        .await
        .unwrap();
    for reg in &stale {
        let tenant_ctx =
            RequestContext::new_without_auth(reg.tenant_id.clone(), reg.namespace.clone());
        registry
            .record_heartbeat_failure(&tenant_ctx, ObjectType::ObjectTypeActor, &reg.object_id)
            .await
            .unwrap();
    }

    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "actor-stale-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.health_status,
        HealthStatus::HealthStatusDegraded as i32
    );
}

#[tokio::test]
async fn test_stale_scan_max_failures_transitions_to_dead() {
    let registry = make_registry_for_stale_tests().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let admin_ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);

    let mut reg = healthy_actor_reg("actor-stale-2");
    reg.max_heartbeat_failures = 2;
    registry.register(&ctx, reg).await.unwrap();

    let scan = |registry: Arc<ObjectRegistryImpl>, admin_ctx: RequestContext| async move {
        let stale = registry
            .find_stale_heartbeats(&admin_ctx, 0, None, 100)
            .await
            .unwrap();
        for r in &stale {
            let tenant_ctx =
                RequestContext::new_without_auth(r.tenant_id.clone(), r.namespace.clone());
            let _ = registry
                .record_heartbeat_failure(&tenant_ctx, ObjectType::ObjectTypeActor, &r.object_id)
                .await;
        }
    };

    scan(registry.clone(), admin_ctx.clone()).await; // count=1 → DEGRADED
    scan(registry.clone(), admin_ctx.clone()).await; // count=2 >= max=2 → DEAD

    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "actor-stale-2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.health_status, HealthStatus::HealthStatusDead as i32);
}

#[tokio::test]
async fn test_fresh_heartbeat_not_returned_by_stale_scan() {
    let registry = make_registry_for_stale_tests().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let admin_ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);

    registry
        .register(&ctx, healthy_actor_reg("actor-stale-3"))
        .await
        .unwrap();

    // Record a fresh heartbeat for this object.
    registry
        .heartbeat(&ctx, ObjectType::ObjectTypeActor, "actor-stale-3")
        .await
        .unwrap();

    // Use a 1-hour threshold → object is not stale.
    let stale = registry
        .find_stale_heartbeats(&admin_ctx, 3600, None, 100)
        .await
        .unwrap();
    assert!(
        stale.iter().all(|r| r.object_id != "actor-stale-3"),
        "freshly heartbeated actor must not appear in stale scan"
    );

    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "actor-stale-3")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.health_status,
        HealthStatus::HealthStatusHealthy as i32
    );
}

/// Staleness follows the injected clock: a heartbeat is stale only when strictly older than the
/// threshold, and moving the clock is the only thing that ages it.
#[tokio::test]
async fn staleness_follows_the_injected_clock() {
    use plexspaces_common::ManualClock;
    const THRESHOLD_SECS: i64 = 30;

    let clock = Arc::new(ManualClock::new());
    let repo = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", clock.clone())
            .await
            .unwrap(),
    );
    let registry = ObjectRegistryImpl::new(repo);
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    registry
        .register(&ctx, healthy_actor_reg("a"))
        .await
        .unwrap();
    registry
        .heartbeat(&ctx, ObjectType::ObjectTypeActor, "a")
        .await
        .unwrap();

    async fn stale_count(registry: &ObjectRegistryImpl, ctx: &RequestContext) -> usize {
        registry
            .find_stale_heartbeats(ctx, THRESHOLD_SECS, None, 10)
            .await
            .unwrap()
            .len()
    }

    assert_eq!(stale_count(&registry, &ctx).await, 0, "just heartbeated");
    clock.advance(std::time::Duration::from_secs(THRESHOLD_SECS as u64));
    assert_eq!(
        stale_count(&registry, &ctx).await,
        0,
        "exactly the threshold old is not stale"
    );
    clock.advance(std::time::Duration::from_secs(1));
    assert_eq!(
        stale_count(&registry, &ctx).await,
        1,
        "older than the threshold"
    );

    registry
        .heartbeat(&ctx, ObjectType::ObjectTypeActor, "a")
        .await
        .unwrap();
    assert_eq!(
        stale_count(&registry, &ctx).await,
        0,
        "a new heartbeat is stamped from the clock"
    );
}

// ── Alias LRU cache tests ─────────────────────────────────────
