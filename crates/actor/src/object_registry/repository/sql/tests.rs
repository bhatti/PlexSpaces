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

//! SQLite repository behavior: CRUD, discovery filters, tenant scoping and health columns.

use super::postgres;
use super::sqlite::{self, SqliteObjectRegistryRepository};
use crate::object_registry::repository::conformance;
use crate::object_registry::repository::{
    DiscoverFilter, HeartbeatFailure, ObjectRegistryRepository,
};
use plexspaces_common::{RequestContext, RequestContextExt, SystemClock};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use std::sync::Arc;

fn create_test_registration(object_id: &str, object_type: ObjectType) -> ObjectRegistration {
    ObjectRegistration {
        object_id: object_id.to_string(),
        object_type: object_type as i32,
        grpc_address: "http://test:8000".to_string(),
        tenant_id: "test-tenant".to_string(),
        namespace: "test-namespace".to_string(),
        object_category: "GenServer".to_string(),
        health_status: HealthStatus::HealthStatusHealthy as i32,
        created_at: Some(prost_types::Timestamp {
            seconds: chrono::Utc::now().timestamp(),
            nanos: 0,
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn test_sqlite_put_and_get() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());

    let reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    repo.put(&ctx, &reg).await.unwrap();

    let found = repo
        .get(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();
    assert!(found.is_some());
    assert_eq!(found.unwrap().object_id, "actor-1");
}

#[tokio::test]
async fn test_sqlite_delete() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());

    let reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    repo.put(&ctx, &reg).await.unwrap();

    repo.delete(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();

    let found = repo
        .get(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();
    assert!(found.is_none());
}

#[tokio::test]
async fn test_sqlite_discover_by_type() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());

    let actor = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    let service = create_test_registration("service-1", ObjectType::ObjectTypeService);

    repo.put(&ctx, &actor).await.unwrap();
    repo.put(&ctx, &service).await.unwrap();

    let filter = DiscoverFilter {
        object_type: Some(ObjectType::ObjectTypeActor),
        ..Default::default()
    };

    let results = repo.discover(&ctx, &filter, 0, 100).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].object_id, "actor-1");
}

#[tokio::test]
async fn test_sqlite_discover_admin_without_namespace_returns_cross_namespace_results() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx_a = RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string());
    let ctx_b = RequestContext::new_without_auth("tenant-b".to_string(), "ns-b".to_string());
    let admin_ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);

    repo.put(
        &ctx_a,
        &create_test_registration("actor-a", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();
    repo.put(
        &ctx_b,
        &create_test_registration("actor-b", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();

    let results = repo
        .discover(
            &admin_ctx,
            &DiscoverFilter {
                object_type: Some(ObjectType::ObjectTypeActor),
                ..Default::default()
            },
            0,
            100,
        )
        .await
        .unwrap();

    assert_eq!(results.len(), 2);
}

#[tokio::test]
async fn test_sqlite_record_heartbeat_restores_health_in_one_write() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());

    let reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    repo.put(&ctx, &reg).await.unwrap();
    repo.record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();
    repo.update_health_status(
        &ctx,
        ObjectType::ObjectTypeActor,
        "actor-1",
        HealthStatus::HealthStatusDegraded,
    )
    .await
    .unwrap();

    let new_timestamp = 1234567890;
    repo.record_heartbeat(&ctx, ObjectType::ObjectTypeActor, "actor-1", new_timestamp)
        .await
        .unwrap();

    let found = repo
        .get(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.last_heartbeat.unwrap().seconds, new_timestamp);
    assert_eq!(found.heartbeat_failure_count, 0);
    assert_eq!(
        found.health_status,
        HealthStatus::HealthStatusHealthy as i32
    );
}

#[tokio::test]
async fn test_sqlite_upsert() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());

    let mut reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    repo.put(&ctx, &reg).await.unwrap();

    // Update the registration
    reg.version = "2.0.0".to_string();
    repo.put(&ctx, &reg).await.unwrap();

    let found = repo
        .get(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.version, "2.0.0");

    // Should still be only one entry
    let count = repo.count(&ctx, &DiscoverFilter::default()).await.unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn test_sqlite_count_admin_without_namespace_counts_cross_namespace_results() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx_a = RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string());
    let ctx_b = RequestContext::new_without_auth("tenant-b".to_string(), "ns-b".to_string());
    let admin_ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);

    repo.put(
        &ctx_a,
        &create_test_registration("actor-a", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();
    repo.put(
        &ctx_b,
        &create_test_registration("actor-b", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();

    let count = repo
        .count(
            &admin_ctx,
            &DiscoverFilter {
                object_type: Some(ObjectType::ObjectTypeActor),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(count, 2);
}

// ---- New method tests ----

#[tokio::test]
async fn test_sqlite_get_by_alias_scoped_to_tenant() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx_a = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let ctx_b = RequestContext::new_without_auth("tenant-b".to_string(), "ns".to_string());

    let mut reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    reg.alias = "Counter:worker:ns:tenant-a".to_string();
    repo.put(&ctx_a, &reg).await.unwrap();

    // Same alias is invisible to tenant-b
    let found_b = repo
        .get_by_alias(&ctx_b, "Counter:worker:ns:tenant-a")
        .await
        .unwrap();
    assert!(found_b.is_none());

    // Correct tenant can find it
    let found_a = repo
        .get_by_alias(&ctx_a, "Counter:worker:ns:tenant-a")
        .await
        .unwrap();
    assert!(found_a.is_some());
    assert_eq!(found_a.unwrap().object_id, "actor-1");
}

#[tokio::test]
async fn test_sqlite_record_heartbeat_failure_degrades_then_kills_and_a_heartbeat_clears_it() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    let mut reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    reg.max_heartbeat_failures = 3;
    repo.put(&ctx, &reg).await.unwrap();

    for (failures, status) in [
        (1, HealthStatus::HealthStatusDegraded),
        (2, HealthStatus::HealthStatusDegraded),
        (3, HealthStatus::HealthStatusDead),
    ] {
        let outcome = repo
            .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-1")
            .await
            .unwrap();
        assert_eq!(outcome, HeartbeatFailure { failures, status });
        let stored = repo
            .get(&ctx, ObjectType::ObjectTypeActor, "actor-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.health_status, outcome.status as i32,
            "the transition is stored with the count"
        );
    }

    repo.record_heartbeat(&ctx, ObjectType::ObjectTypeActor, "actor-1", 1)
        .await
        .unwrap();

    let found = repo
        .get(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.heartbeat_failure_count, 0);
    assert_eq!(
        found.health_status,
        HealthStatus::HealthStatusHealthy as i32
    );
}

#[tokio::test]
async fn test_sqlite_mark_dead_by_node_id_scoped_to_tenant() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx_a = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let ctx_b = RequestContext::new_without_auth("tenant-b".to_string(), "ns".to_string());

    // Register actor on node-1 for both tenants
    let mut reg_a = create_test_registration("actor-a", ObjectType::ObjectTypeActor);
    reg_a.node_id = "node-1".to_string();
    repo.put(&ctx_a, &reg_a).await.unwrap();

    let mut reg_b = create_test_registration("actor-b", ObjectType::ObjectTypeActor);
    reg_b.node_id = "node-1".to_string();
    repo.put(&ctx_b, &reg_b).await.unwrap();

    // Mark dead only for tenant-a
    let affected = repo.mark_dead_by_node_id(&ctx_a, "node-1").await.unwrap();
    assert_eq!(affected, 1);

    // tenant-a actor is DEAD
    let a = repo
        .get(&ctx_a, ObjectType::ObjectTypeActor, "actor-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.health_status, HealthStatus::HealthStatusDead as i32);

    // tenant-b actor is still HEALTHY
    let b = repo
        .get(&ctx_b, ObjectType::ObjectTypeActor, "actor-b")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.health_status, HealthStatus::HealthStatusHealthy as i32);
}

#[tokio::test]
async fn test_sqlite_find_stale_heartbeats_tenant_scoped() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let ctx_other = RequestContext::new_without_auth("t2".to_string(), "ns".to_string());

    // Actor with no heartbeat (stale by definition)
    let reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    repo.put(&ctx, &reg).await.unwrap();

    // Other tenant's actor — should not appear
    let reg2 = create_test_registration("actor-2", ObjectType::ObjectTypeActor);
    repo.put(&ctx_other, &reg2).await.unwrap();

    // threshold=0 means cutoff=now → any actor without a recent heartbeat qualifies
    let stale = repo
        .find_stale_heartbeats(&ctx, 0, None, 100)
        .await
        .unwrap();
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].object_id, "actor-1");
}

#[tokio::test]
async fn sqlite_stale_scan_covers_every_namespace_of_the_tenant_unless_one_is_named() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let in_ns =
        |namespace: &str| RequestContext::new_without_auth("t1".to_string(), namespace.to_string());
    repo.put(
        &in_ns("ns-a"),
        &create_test_registration("a", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();
    repo.put(
        &in_ns("ns-b"),
        &create_test_registration("b", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();

    let ids = |stale: Vec<ObjectRegistration>| {
        let mut ids: Vec<String> = stale.into_iter().map(|r| r.object_id).collect();
        ids.sort();
        ids
    };
    // The rule of discover, Postgres and DynamoDB: an empty namespace is not a namespace.
    assert_eq!(
        ids(repo
            .find_stale_heartbeats(&in_ns(""), 0, None, 100)
            .await
            .unwrap()),
        ["a", "b"]
    );
    assert_eq!(
        ids(repo
            .find_stale_heartbeats(&in_ns("ns-a"), 0, None, 100)
            .await
            .unwrap()),
        ["a"]
    );
}

#[tokio::test]
async fn sqlite_stale_entries_of_other_types_cannot_crowd_out_the_type_asked_for() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let admin = RequestContext::system_admin();
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    // More stale actors than the limit, stored before the one stale node.
    for n in 0..5 {
        let actor = create_test_registration(&format!("actor-{n}"), ObjectType::ObjectTypeActor);
        repo.put(&ctx, &actor).await.unwrap();
    }
    let mut node = create_test_registration("node-1", ObjectType::ObjectTypeNode);
    node.node_id = "node-1".to_string();
    repo.put(&ctx, &node).await.unwrap();

    // Without the filter the limit is spent on actors; with it the node is found, in the
    // system scope and in the tenant's own scope.
    let crowded = repo
        .find_stale_heartbeats(&admin, 0, None, 3)
        .await
        .unwrap();
    assert_eq!(crowded.len(), 3);
    for scope in [&admin, &ctx] {
        let nodes = repo
            .find_stale_heartbeats(scope, 0, Some(ObjectType::ObjectTypeNode), 3)
            .await
            .unwrap();
        assert_eq!(
            nodes
                .iter()
                .map(|r| r.object_id.as_str())
                .collect::<Vec<_>>(),
            ["node-1"]
        );
    }
}

#[tokio::test]
async fn sqlite_node_filter_combines_with_health_filter_and_cursor() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    for (id, node, health) in [
        ("a1", "node-a", HealthStatus::HealthStatusHealthy),
        ("a2", "node-a", HealthStatus::HealthStatusDead),
        ("a3", "node-a", HealthStatus::HealthStatusDegraded),
        ("b1", "node-b", HealthStatus::HealthStatusHealthy),
    ] {
        let mut registration = create_test_registration(id, ObjectType::ObjectTypeActor);
        registration.node_id = node.to_string();
        registration.health_status = health as i32;
        repo.put(&ctx, &registration).await.unwrap();
    }

    let owned_live = DiscoverFilter {
        node_id: Some("node-a".to_string()),
        health_statuses: vec![
            HealthStatus::HealthStatusHealthy,
            HealthStatus::HealthStatusDegraded,
        ],
        cursor: Some(plexspaces_service_traits::DiscoverCursor::First),
        ..Default::default()
    };
    let first = repo.discover(&ctx, &owned_live, 0, 1).await.unwrap();
    assert_eq!(
        first
            .iter()
            .map(|r| r.object_id.as_str())
            .collect::<Vec<_>>(),
        ["a1"]
    );
    let next = DiscoverFilter {
        cursor: Some(plexspaces_service_traits::DiscoverCursor::after(&first[0])),
        ..owned_live
    };
    let second = repo.discover(&ctx, &next, 0, 5).await.unwrap();
    assert_eq!(
        second
            .iter()
            .map(|r| r.object_id.as_str())
            .collect::<Vec<_>>(),
        ["a3"]
    );
}

#[tokio::test]
async fn test_sqlite_find_stale_cross_tenant_with_admin_ctx() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx_a = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let ctx_b = RequestContext::new_without_auth("t2".to_string(), "ns".to_string());
    let admin = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);

    let reg_a = create_test_registration("actor-a", ObjectType::ObjectTypeActor);
    repo.put(&ctx_a, &reg_a).await.unwrap();
    let reg_b = create_test_registration("actor-b", ObjectType::ObjectTypeActor);
    repo.put(&ctx_b, &reg_b).await.unwrap();

    // Admin with empty tenant sees all stale entries
    let stale = repo
        .find_stale_heartbeats(&admin, 0, None, 100)
        .await
        .unwrap();
    assert_eq!(stale.len(), 2);
}

#[tokio::test]
async fn file_store_uses_the_shared_sqlite_pool_settings() {
    let dir = tempfile::tempdir().unwrap();
    let repo = SqliteObjectRegistryRepository::new(
        dir.path().join("registry.db").to_str().unwrap(),
        Arc::new(SystemClock),
    )
    .await
    .unwrap();
    let busy: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
        .fetch_one(&repo.pool)
        .await
        .unwrap();
    let checkpoint: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
        .fetch_one(&repo.pool)
        .await
        .unwrap();
    assert_eq!(busy, plexspaces_db::SQLITE_BUSY_TIMEOUT.as_millis() as i64);
    assert_eq!(checkpoint, 1000);
}

#[test]
fn postgres_filter_clause_numbers_placeholders_after_tenant_and_namespace() {
    let filter = DiscoverFilter {
        object_type: Some(ObjectType::ObjectTypeActor),
        node_id: Some("n1".to_string()),
        last_heartbeat_before: Some(10),
        ..Default::default()
    };
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns1".to_string());
    let (clause, last_param) = postgres::filter_clause(&ctx, &filter);
    assert_eq!(
        clause,
        "tenant_id = $1 AND namespace = $2 AND object_type = $3 AND node_id = $4 \
         AND (last_heartbeat IS NULL OR last_heartbeat < $5)"
    );
    assert_eq!(last_param, 5);
}

#[test]
fn postgres_filter_clause_crosses_tenants_for_the_system_scope_only() {
    let filter = DiscoverFilter {
        object_type: Some(ObjectType::ObjectTypeActor),
        ..Default::default()
    };
    let system = RequestContext::system_admin();
    assert_eq!(
        postgres::filter_clause(&system, &filter),
        ("object_type = $1".to_string(), 1)
    );
    assert_eq!(
        postgres::filter_clause(&system, &DiscoverFilter::default()),
        ("TRUE".to_string(), 0)
    );

    // An admin flag on a tenant-bound context does not widen the scope.
    let tenant_admin =
        RequestContext::new_without_auth("t1".to_string(), String::new()).with_admin(true);
    assert_eq!(
        postgres::filter_clause(&tenant_admin, &filter),
        ("tenant_id = $1 AND object_type = $2".to_string(), 2)
    );
}

#[test]
fn postgres_tenant_listing_clause_only_numbers_the_filters_it_applies() {
    let tenant_scoped = RequestContext::new_without_auth("t1".to_string(), "ns1".to_string());
    assert_eq!(
        postgres::tenant_listing_clause(&tenant_scoped),
        (
            "object_type = $1 AND tenant_id = $2 AND namespace = $3".to_string(),
            3
        )
    );

    let admin = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    assert_eq!(
        postgres::tenant_listing_clause(&admin),
        ("object_type = $1".to_string(), 1)
    );

    let tenant_admin =
        RequestContext::new_without_auth("t1".to_string(), String::new()).with_admin(true);
    assert_eq!(
        postgres::tenant_listing_clause(&tenant_admin),
        ("object_type = $1 AND tenant_id = $2".to_string(), 2),
        "a tenant admin lists its own tenant only"
    );
}

#[test]
fn sqlite_filter_clause_scopes_non_admin_callers_to_their_tenant() {
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns1".to_string());
    let (clause, bindings) = sqlite::filter_clause(&ctx, &DiscoverFilter::default());
    assert_eq!(clause, "tenant_id = ? AND namespace = ?");
    assert_eq!(bindings, ["t1", "ns1"]);

    let admin = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
    let (clause, bindings) = sqlite::filter_clause(&admin, &DiscoverFilter::default());
    assert_eq!(clause, "1 = 1");
    assert!(bindings.is_empty());

    let tenant_admin =
        RequestContext::new_without_auth("t1".to_string(), "ns1".to_string()).with_admin(true);
    let (clause, bindings) = sqlite::filter_clause(&tenant_admin, &DiscoverFilter::default());
    assert_eq!(
        clause, "tenant_id = ? AND namespace = ?",
        "an admin flag does not cross tenants"
    );
    assert_eq!(bindings, ["t1", "ns1"]);
}

// `discover` and `count` answer an empty namespace set before building a query, so the clause
// builders below are reached directly: they are what keeps a path that forgot the early
// return closed instead of unrestricted.

#[test]
fn the_sql_clauses_restrict_to_the_namespace_set_and_fail_closed_on_the_empty_one() {
    let tenant_wide = RequestContext::new_without_auth("t1".to_string(), String::new());
    let set = |names: &[&str]| DiscoverFilter {
        namespaces: Some(names.iter().map(|name| name.to_string()).collect()),
        ..Default::default()
    };

    let (clause, bindings) = sqlite::filter_clause(&tenant_wide, &set(&["ns-a", "ns-c"]));
    assert_eq!(clause, "namespace IN (?, ?) AND tenant_id = ?");
    assert_eq!(bindings, ["ns-a", "ns-c", "t1"]);
    assert_eq!(
        postgres::filter_clause(&tenant_wide, &set(&["ns-a", "ns-c"])),
        ("tenant_id = $1 AND namespace = ANY($2)".to_string(), 2)
    );

    // The empty set is a condition no row satisfies, never the absence of a restriction.
    let (clause, bindings) = sqlite::filter_clause(&tenant_wide, &set(&[]));
    assert_eq!(clause, "1 = 0 AND tenant_id = ?");
    assert_eq!(bindings, ["t1"]);
    assert_eq!(
        postgres::filter_clause(&tenant_wide, &set(&[])),
        ("tenant_id = $1 AND namespace = ANY($2)".to_string(), 2),
        "an empty array binds to ANY(), which matches no row"
    );

    // No set: no namespace condition.
    let (clause, _) = sqlite::filter_clause(&tenant_wide, &DiscoverFilter::default());
    assert_eq!(clause, "tenant_id = ?");
}

#[tokio::test]
async fn sqlite_tenant_listing_for_authenticated_non_admin_is_the_own_tenant() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let mut ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    ctx.auth_enabled = true;

    let tenants = repo
        .list_tenant_ids_by_object_type(&ctx, ObjectType::ObjectTypeActor, 0, 10)
        .await
        .unwrap();
    assert_eq!(tenants, ["t1"]);
    assert_eq!(
        repo.count_tenant_ids_by_object_type(&ctx, ObjectType::ObjectTypeActor)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn sqlite_exists_is_scoped_to_tenant_and_namespace() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let other = RequestContext::new_without_auth("t2".to_string(), "ns".to_string());
    repo.put(
        &ctx,
        &create_test_registration("actor-1", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();

    assert!(repo
        .exists(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap());
    assert!(!repo
        .exists(&other, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap());
    assert!(
        !repo
            .exists(&ctx, ObjectType::ObjectTypeNode, "actor-1")
            .await
            .unwrap(),
        "ids are per object type"
    );
}

#[tokio::test]
async fn sqlite_health_updates_report_not_found_for_missing_objects() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    assert!(matches!(
        repo.record_heartbeat(&ctx, ObjectType::ObjectTypeActor, "missing", 1)
            .await,
        Err(crate::object_registry::repository::RepositoryError::NotFound(_))
    ));
    assert!(matches!(
        repo.update_health_status(&ctx, ObjectType::ObjectTypeActor, "missing", HealthStatus::HealthStatusDead)
            .await,
        Err(crate::object_registry::repository::RepositoryError::NotFound(id)) if id == "missing"
    ));
    assert!(matches!(
        repo.record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "missing").await,
        Err(crate::object_registry::repository::RepositoryError::NotFound(id)) if id == "missing"
    ));
}

#[tokio::test]
async fn sqlite_objects_of_different_types_with_the_same_id_are_different_objects() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let mut node = create_test_registration("shared-id", ObjectType::ObjectTypeNode);
    node.version = "node".to_string();
    let mut actor = create_test_registration("shared-id", ObjectType::ObjectTypeActor);
    actor.version = "actor".to_string();
    repo.put(&ctx, &node).await.unwrap();
    repo.put(&ctx, &actor).await.unwrap();

    let found_node = repo
        .get(&ctx, ObjectType::ObjectTypeNode, "shared-id")
        .await
        .unwrap()
        .unwrap();
    let found_actor = repo
        .get(&ctx, ObjectType::ObjectTypeActor, "shared-id")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (found_node.version.as_str(), found_actor.version.as_str()),
        ("node", "actor")
    );

    repo.delete(&ctx, ObjectType::ObjectTypeActor, "shared-id")
        .await
        .unwrap();
    assert!(repo
        .get(&ctx, ObjectType::ObjectTypeNode, "shared-id")
        .await
        .unwrap()
        .is_some());
    assert!(repo
        .get(&ctx, ObjectType::ObjectTypeActor, "shared-id")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn sqlite_mark_dead_cascades_across_tenants_for_the_system_scope_only() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx_a = RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string());
    let ctx_b = RequestContext::new_without_auth("tenant-b".to_string(), "ns-b".to_string());
    for (ctx, id) in [(&ctx_a, "actor-a"), (&ctx_b, "actor-b")] {
        let mut reg = create_test_registration(id, ObjectType::ObjectTypeActor);
        reg.node_id = "node-1".to_string();
        repo.put(ctx, &reg).await.unwrap();
    }

    // A tenant admin marks its own objects only.
    let tenant_admin = RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string())
        .with_admin(true);
    assert_eq!(
        repo.mark_dead_by_node_id(&tenant_admin, "node-1")
            .await
            .unwrap(),
        1
    );
    let b = repo
        .get(&ctx_b, ObjectType::ObjectTypeActor, "actor-b")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.health_status, HealthStatus::HealthStatusHealthy as i32);

    // The system scope reaches the remaining tenant, whatever its namespace.
    assert_eq!(
        repo.mark_dead_by_node_id(&RequestContext::system_admin(), "node-1")
            .await
            .unwrap(),
        1
    );
    let b = repo
        .get(&ctx_b, ObjectType::ObjectTypeActor, "actor-b")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.health_status, HealthStatus::HealthStatusDead as i32);
    // Already dead: nothing more to mark.
    assert_eq!(
        repo.mark_dead_by_node_id(&RequestContext::system_admin(), "node-1")
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn sqlite_discover_and_stale_scan_do_not_cross_tenants_for_a_tenant_admin() {
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx_a = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let ctx_b = RequestContext::new_without_auth("tenant-b".to_string(), "ns".to_string());
    repo.put(
        &ctx_a,
        &create_test_registration("actor-a", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();
    repo.put(
        &ctx_b,
        &create_test_registration("actor-b", ObjectType::ObjectTypeActor),
    )
    .await
    .unwrap();

    let tenant_admin = ctx_a.clone().with_admin(true);
    let found = repo
        .discover(&tenant_admin, &DiscoverFilter::default(), 0, 100)
        .await
        .unwrap();
    assert_eq!(
        found
            .iter()
            .map(|r| r.object_id.as_str())
            .collect::<Vec<_>>(),
        ["actor-a"]
    );
    assert_eq!(
        repo.count(&tenant_admin, &DiscoverFilter::default())
            .await
            .unwrap(),
        1
    );
    let stale = repo
        .find_stale_heartbeats(&tenant_admin, 0, None, 100)
        .await
        .unwrap();
    assert_eq!(stale.len(), 1);
    // An empty tenant without the admin flag is not the system scope either.
    let nobody = RequestContext::new_without_auth(String::new(), String::new());
    assert!(repo
        .find_stale_heartbeats(&nobody, 0, None, 100)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn sqlite_an_alias_has_one_holder_per_scope_and_is_released_with_it() {
    use crate::object_registry::repository::RepositoryError;
    let repo = SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap();
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let other_tenant = RequestContext::new_without_auth("t2".to_string(), "ns".to_string());
    let mut first = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    first.alias = "worker:a".to_string();
    let mut second = create_test_registration("actor-2", ObjectType::ObjectTypeActor);
    second.alias = "worker:a".to_string();

    repo.put(&ctx, &first).await.unwrap();
    assert!(matches!(
        repo.put(&ctx, &second).await,
        Err(RepositoryError::AlreadyExists(_))
    ));
    // Re-registering the holder is an update, and another tenant may use the same alias.
    repo.put(&ctx, &first).await.unwrap();
    repo.put(&other_tenant, &second).await.unwrap();

    repo.delete(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();
    repo.put(&ctx, &second).await.unwrap();
    assert_eq!(
        repo.get_by_alias(&ctx, "worker:a")
            .await
            .unwrap()
            .unwrap()
            .object_id,
        "actor-2"
    );
}

async fn sqlite_repo() -> SqliteObjectRegistryRepository {
    SqliteObjectRegistryRepository::new(":memory:", Arc::new(SystemClock))
        .await
        .unwrap()
}

#[tokio::test]
async fn sqlite_cursor_pages_cover_every_entry_once() {
    conformance::pages_cover_every_entry_once(&sqlite_repo().await, "t-cover").await;
}

#[tokio::test]
async fn sqlite_cursor_paging_is_stable_while_health_changes() {
    conformance::paging_is_stable_while_health_changes(&sqlite_repo().await, "t-health").await;
}

#[tokio::test]
async fn sqlite_stale_failures_are_recorded_once_per_heartbeat_and_slot() {
    conformance::stale_failures_are_recorded_once_per_heartbeat_and_slot(
        &sqlite_repo().await,
        "t-stale",
    )
    .await;
}

/// Recorders racing for one observation: exactly one writes, whatever the interleaving.
#[tokio::test]
async fn sqlite_concurrent_recorders_of_one_slot_count_one_failure() {
    use plexspaces_service_traits::{HeartbeatFailureOutcome, StaleObservation};
    const RECORDERS: usize = 16;
    const HEARTBEAT: i64 = 1_700_000_000;
    let repo = Arc::new(sqlite_repo().await);
    let ctx = RequestContext::new_without_auth("t-race".to_string(), "ns".to_string());
    let mut stored = create_test_registration("node-0", ObjectType::ObjectTypeNode);
    stored.tenant_id = "t-race".to_string();
    stored.namespace = "ns".to_string();
    stored.last_heartbeat = Some(prost_types::Timestamp {
        seconds: HEARTBEAT,
        nanos: 0,
    });
    repo.put(&ctx, &stored).await.unwrap();
    let observed = StaleObservation {
        last_heartbeat_secs: Some(HEARTBEAT),
        slot: 3,
    };

    let tasks: Vec<_> = (0..RECORDERS)
        .map(|_| {
            let (repo, ctx) = (repo.clone(), ctx.clone());
            tokio::spawn(async move {
                repo.record_stale_heartbeat_failure(
                    &ctx,
                    ObjectType::ObjectTypeNode,
                    "node-0",
                    observed,
                )
                .await
                .unwrap()
            })
        })
        .collect();
    let mut recorded = 0;
    for task in tasks {
        if matches!(task.await.unwrap(), HeartbeatFailureOutcome::Recorded(_)) {
            recorded += 1;
        }
    }

    assert_eq!(recorded, 1);
    let found = repo
        .get(&ctx, ObjectType::ObjectTypeNode, "node-0")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.heartbeat_failure_count, 1);
}

#[tokio::test]
async fn sqlite_health_set_reads_each_entry_once() {
    conformance::health_set_reads_each_entry_once(&sqlite_repo().await, "t-set").await;
}

#[tokio::test]
async fn sqlite_cursor_page_fills_when_matches_are_sparse() {
    conformance::sparse_matches_still_fill_a_page(&sqlite_repo().await, "t-sparse").await;
}

#[tokio::test]
async fn sqlite_discover_reports_live_health() {
    conformance::discover_reports_live_health(&sqlite_repo().await, "t-live").await;
}

#[tokio::test]
async fn sqlite_address_key_filter_finds_one_address() {
    conformance::address_key_filter_finds_one_address(&sqlite_repo().await, "t-address").await;
}

#[tokio::test]
async fn sqlite_owner_node_id_round_trips() {
    conformance::owner_node_id_round_trips(&sqlite_repo().await, "t-owner").await;
}

#[tokio::test]
async fn sqlite_only_live_objects_take_heartbeat_failures() {
    conformance::only_live_objects_take_heartbeat_failures(&sqlite_repo().await, "t-failures")
        .await;
}

#[tokio::test]
async fn sqlite_cursors_are_tenant_scoped() {
    conformance::cursors_are_tenant_scoped(&sqlite_repo().await, "t-a", "t-b").await;
}

#[tokio::test]
async fn sqlite_namespace_restriction_keeps_pages_exact() {
    conformance::namespace_restriction_keeps_pages_exact(
        &sqlite_repo().await,
        "t-ns",
        "t-ns-other",
    )
    .await;
}

#[test]
fn sql_filter_clauses_number_the_namespace_restriction() {
    let ctx = RequestContext::new_without_auth("t1".to_string(), String::new());
    let filter = DiscoverFilter {
        namespaces: Some(vec!["a".to_string(), "b".to_string()]),
        object_type: Some(ObjectType::ObjectTypeActor),
        ..Default::default()
    };
    let (clause, bindings) = sqlite::filter_clause(&ctx, &filter);
    assert_eq!(
        clause,
        "namespace IN (?, ?) AND tenant_id = ? AND object_type = ?"
    );
    let actor = (ObjectType::ObjectTypeActor as i32).to_string();
    assert_eq!(bindings, ["a", "b", "t1", actor.as_str()]);
    // One array placeholder, numbered between the tenant and the type.
    assert_eq!(
        postgres::filter_clause(&ctx, &filter),
        (
            "tenant_id = $1 AND namespace = ANY($2) AND object_type = $3".to_string(),
            3
        )
    );

    // The empty restriction never drops out of the clause: no row satisfies it.
    let nothing = DiscoverFilter {
        namespaces: Some(Vec::new()),
        ..Default::default()
    };
    assert_eq!(
        sqlite::filter_clause(&ctx, &nothing),
        (
            "1 = 0 AND tenant_id = ?".to_string(),
            vec!["t1".to_string()]
        )
    );
    assert_eq!(
        postgres::filter_clause(&ctx, &nothing),
        ("tenant_id = $1 AND namespace = ANY($2)".to_string(), 2)
    );
}

/// PostgreSQL conformance; needs a server with the unified migrations' table or an empty
/// database (the table is created here from the migration). Run with
/// `PLEXSPACES_TEST_POSTGRES_URL=postgres://... cargo test -p plexspaces-actor --lib -- --ignored postgres_cursor`.
#[tokio::test]
#[ignore = "needs a PostgreSQL server (docker)"]
async fn postgres_cursor_conformance() {
    let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
        .expect("PLEXSPACES_TEST_POSTGRES_URL must point at a test database");
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::raw_sql(include_str!(
        "../../../../../../db/migrations/postgres/002_object_registrations.up.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let repo = postgres::PostgresObjectRegistryRepository::new(&url, Arc::new(SystemClock))
        .await
        .unwrap();
    // Unique tenants keep the runs independent of earlier data.
    let run = ulid::Ulid::new().to_string();
    conformance::pages_cover_every_entry_once(&repo, &format!("cover-{run}")).await;
    conformance::paging_is_stable_while_health_changes(&repo, &format!("health-{run}")).await;
    conformance::health_set_reads_each_entry_once(&repo, &format!("set-{run}")).await;
    conformance::sparse_matches_still_fill_a_page(&repo, &format!("sparse-{run}")).await;
    conformance::discover_reports_live_health(&repo, &format!("live-{run}")).await;
    conformance::owner_node_id_round_trips(&repo, &format!("owner-{run}")).await;
    conformance::address_key_filter_finds_one_address(&repo, &format!("address-{run}")).await;
    conformance::only_live_objects_take_heartbeat_failures(&repo, &format!("failures-{run}")).await;
    conformance::stale_failures_are_recorded_once_per_heartbeat_and_slot(
        &repo,
        &format!("stale-{run}"),
    )
    .await;
    conformance::cursors_are_tenant_scoped(&repo, &format!("a-{run}"), &format!("b-{run}")).await;
    conformance::namespace_restriction_keeps_pages_exact(
        &repo,
        &format!("ns-{run}"),
        &format!("ns-other-{run}"),
    )
    .await;
}
