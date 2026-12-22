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

//! Backend-independent conformance checks of keyset (cursor) paging, run against every
//! repository that can be started in a test (SQLite always, PostgreSQL in the ignored docker
//! test).

use super::{DiscoverFilter, ObjectRegistryRepository, RepositoryError};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::{
    DiscoverCursor, HeartbeatFailureOutcome, ObjectKey, StaleObservation,
};

const PAGE: usize = 2;

fn registration(
    ctx: &RequestContext,
    object_type: ObjectType,
    object_id: &str,
) -> ObjectRegistration {
    ObjectRegistration {
        object_id: object_id.to_string(),
        object_type: object_type as i32,
        grpc_address: "http://node:8000".to_string(),
        tenant_id: ctx.tenant_id().to_string(),
        namespace: ctx.namespace().to_string(),
        health_status: HealthStatus::HealthStatusHealthy as i32,
        ..Default::default()
    }
}

async fn put_actors(repo: &dyn ObjectRegistryRepository, ctx: &RequestContext, count: usize) {
    for n in 0..count {
        let id = format!("actor-{n}");
        repo.put(ctx, &registration(ctx, ObjectType::ObjectTypeActor, &id))
            .await
            .unwrap();
    }
}

/// Reads one page after `cursor` and returns the ids with the cursor of the next page.
async fn page(
    repo: &dyn ObjectRegistryRepository,
    ctx: &RequestContext,
    filter: &DiscoverFilter,
    cursor: DiscoverCursor,
) -> (Vec<String>, DiscoverCursor) {
    let filter = DiscoverFilter {
        cursor: Some(cursor.clone()),
        ..filter.clone()
    };
    let found = repo.discover(ctx, &filter, 0, PAGE).await.unwrap();
    let next = found.last().map_or(cursor, DiscoverCursor::after);
    (found.into_iter().map(|r| r.object_id).collect(), next)
}

/// Walks the whole result set page by page, between pages calling `between(page ids)`.
async fn walk<F, Fut>(
    repo: &dyn ObjectRegistryRepository,
    ctx: &RequestContext,
    filter: &DiscoverFilter,
    mut between: F,
) -> Vec<String>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut cursor = DiscoverCursor::First;
    let mut all = Vec::new();
    loop {
        let (ids, next) = page(repo, ctx, filter, cursor).await;
        assert!(ids.len() <= PAGE);
        if ids.is_empty() {
            return all;
        }
        all.extend(ids.clone());
        between(ids).await;
        cursor = next;
    }
}

/// Every entry is read exactly once, in key order, whatever the page size divides into.
pub(super) async fn pages_cover_every_entry_once(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    put_actors(repo, &ctx, 7).await;
    // Same ids under another type are different keys and must be paged too.
    repo.put(
        &ctx,
        &registration(&ctx, ObjectType::ObjectTypeService, "actor-0"),
    )
    .await
    .unwrap();

    let all = walk(repo, &ctx, &DiscoverFilter::default(), |_| async {}).await;

    // Key order is (object type, object id): the actors, then the service.
    let mut expected: Vec<String> = (0..7).map(|n| format!("actor-{n}")).collect();
    expected.push("actor-0".to_string());
    assert_eq!(all, expected);
}

/// The owner of a thin-node row survives a write and is read back by `get` and by `discover`.
pub(super) async fn owner_node_id_round_trips(repo: &dyn ObjectRegistryRepository, tenant: &str) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    let mut owned = registration(&ctx, ObjectType::ObjectTypeNode, "thin:owner:c1");
    owned.owner_node_id = "node-a".to_string();
    repo.put(&ctx, &owned).await.unwrap();
    repo.put(
        &ctx,
        &registration(&ctx, ObjectType::ObjectTypeNode, "plain"),
    )
    .await
    .unwrap();

    let read = repo
        .get(&ctx, ObjectType::ObjectTypeNode, "thin:owner:c1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.owner_node_id, "node-a");
    let plain = repo
        .get(&ctx, ObjectType::ObjectTypeNode, "plain")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plain.owner_node_id, "");

    let filter = DiscoverFilter {
        object_type: Some(ObjectType::ObjectTypeNode),
        ..Default::default()
    };
    let listed = repo.discover(&ctx, &filter, 0, PAGE).await.unwrap();
    let owner_of = |id: &str| {
        listed
            .iter()
            .find(|r| r.object_id == id)
            .map(|r| r.owner_node_id.clone())
    };
    assert_eq!(owner_of("thin:owner:c1").as_deref(), Some("node-a"));
    assert_eq!(owner_of("plain").as_deref(), Some(""));
}

/// The address-key filter returns exactly the rows whose address has that canonical form,
/// whatever scheme they were registered with, and follows a re-registration to a new address.
pub(super) async fn address_key_filter_finds_one_address(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    let at = |id: &str, address: &str| {
        let mut row = registration(&ctx, ObjectType::ObjectTypeNode, id);
        row.grpc_address = address.to_string();
        row
    };
    repo.put(&ctx, &at("a", "http://host-a:9000"))
        .await
        .unwrap();
    repo.put(&ctx, &at("b", "https://host-a:9000"))
        .await
        .unwrap();
    repo.put(&ctx, &at("c", "http://host-c:9000"))
        .await
        .unwrap();

    let by_key = |key: &str| DiscoverFilter {
        object_type: Some(ObjectType::ObjectTypeNode),
        grpc_address_key: Some(key.to_string()),
        ..Default::default()
    };
    let ids = |rows: Vec<ObjectRegistration>| {
        let mut ids: Vec<String> = rows.into_iter().map(|r| r.object_id).collect();
        ids.sort();
        ids
    };
    assert_eq!(
        ids(repo
            .discover(&ctx, &by_key("host-a:9000"), 0, 10)
            .await
            .unwrap()),
        ["a", "b"]
    );
    assert_eq!(
        ids(repo
            .discover(&ctx, &by_key("host-c:9000"), 0, 10)
            .await
            .unwrap()),
        ["c"]
    );
    assert!(repo
        .discover(&ctx, &by_key("nowhere:1"), 0, 10)
        .await
        .unwrap()
        .is_empty());

    repo.put(&ctx, &at("a", "http://host-z:9000"))
        .await
        .unwrap();
    assert_eq!(
        ids(repo
            .discover(&ctx, &by_key("host-a:9000"), 0, 10)
            .await
            .unwrap()),
        ["b"]
    );
    assert_eq!(
        ids(repo
            .discover(&ctx, &by_key("host-z:9000"), 0, 10)
            .await
            .unwrap()),
        ["a"]
    );
}

/// Every discover path reports the live health columns, not the health the blob was stored
/// with: a filter on DEAD returns registrations that say DEAD with their failure counts.
pub(super) async fn discover_reports_live_health(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    for id in ["actor-0", "actor-1", "actor-2"] {
        let mut stored = registration(&ctx, ObjectType::ObjectTypeActor, id);
        stored.max_heartbeat_failures = 2;
        repo.put(&ctx, &stored).await.unwrap();
    }
    // actor-0 dies by missed heartbeats, actor-1 is administratively marked, actor-2 degrades.
    for _ in 0..2 {
        repo.record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-0")
            .await
            .unwrap();
    }
    repo.update_health_status(
        &ctx,
        ObjectType::ObjectTypeActor,
        "actor-1",
        HealthStatus::HealthStatusDead,
    )
    .await
    .unwrap();
    repo.record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-2")
        .await
        .unwrap();

    let dead = DiscoverFilter {
        health_status: Some(HealthStatus::HealthStatusDead),
        ..Default::default()
    };
    let keyset = DiscoverFilter {
        cursor: Some(DiscoverCursor::First),
        ..dead.clone()
    };
    for filter in [&dead, &keyset] {
        let found = repo.discover(&ctx, filter, 0, 10).await.unwrap();
        let mut seen: Vec<(&str, i32, u32)> = found
            .iter()
            .map(|r| {
                (
                    r.object_id.as_str(),
                    r.health_status,
                    r.heartbeat_failure_count,
                )
            })
            .collect();
        // Offset paging orders by creation time, which ties within a second.
        seen.sort();
        let dead_code = HealthStatus::HealthStatusDead as i32;
        assert_eq!(
            seen,
            [("actor-0", dead_code, 2), ("actor-1", dead_code, 0)],
            "{filter:?}"
        );
    }

    let everything = repo
        .discover(&ctx, &DiscoverFilter::default(), 0, 10)
        .await
        .unwrap();
    let degraded = everything
        .iter()
        .find(|r| r.object_id == "actor-2")
        .unwrap();
    assert_eq!(
        degraded.health_status,
        HealthStatus::HealthStatusDegraded as i32
    );
    assert_eq!(degraded.heartbeat_failure_count, 1);
    assert_eq!(degraded.max_heartbeat_failures, 2);
}

/// Only HEALTHY and DEGRADED objects take failures: a DEAD, STOPPING or STARTING object keeps
/// its status and count, and a heartbeat still restores a DEAD one.
pub(super) async fn only_live_objects_take_heartbeat_failures(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    let mut stored = registration(&ctx, ObjectType::ObjectTypeActor, "actor-0");
    stored.max_heartbeat_failures = 3;
    repo.put(&ctx, &stored).await.unwrap();

    let first = repo
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-0")
        .await
        .unwrap();
    assert_eq!(
        (first.failures, first.status),
        (1, HealthStatus::HealthStatusDegraded)
    );

    for status in [
        HealthStatus::HealthStatusDead,
        HealthStatus::HealthStatusStopping,
        HealthStatus::HealthStatusStarting,
    ] {
        let code = status.clone() as i32;
        repo.update_health_status(&ctx, ObjectType::ObjectTypeActor, "actor-0", status.clone())
            .await
            .unwrap();
        let outcome = repo
            .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-0")
            .await
            .unwrap();
        assert_eq!(
            (outcome.failures, outcome.status),
            (1, status.clone()),
            "{status:?} is not failed"
        );
        let stored = repo
            .get(&ctx, ObjectType::ObjectTypeActor, "actor-0")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.health_status, code);
        assert_eq!(stored.heartbeat_failure_count, 1);
    }

    repo.record_heartbeat(&ctx, ObjectType::ObjectTypeActor, "actor-0", 1_700_000_000)
        .await
        .unwrap();
    let revived = repo
        .get(&ctx, ObjectType::ObjectTypeActor, "actor-0")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        revived.health_status,
        HealthStatus::HealthStatusHealthy as i32
    );
    assert_eq!(revived.heartbeat_failure_count, 0);

    // A missing object stays an error.
    assert!(matches!(
        repo.record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "ghost")
            .await,
        Err(RepositoryError::NotFound(_))
    ));
}

/// An idempotent failure record counts once per (observed heartbeat, slot): a duplicate of the
/// same slot is `AlreadyRecorded`, a later slot records again, a heartbeat clears the slot and
/// invalidates observations of the old heartbeat, and a missing object is an error.
pub(super) async fn stale_failures_are_recorded_once_per_heartbeat_and_slot(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
) {
    const HEARTBEAT: i64 = 1_700_000_000;
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    let kind = ObjectType::ObjectTypeNode;
    let mut stored = registration(&ctx, kind.clone(), "node-0");
    stored.max_heartbeat_failures = 3;
    stored.last_heartbeat = Some(prost_types::Timestamp {
        seconds: HEARTBEAT,
        nanos: 0,
    });
    repo.put(&ctx, &stored).await.unwrap();
    let seen = |heartbeat: Option<i64>, slot: i64| StaleObservation {
        last_heartbeat_secs: heartbeat,
        slot,
    };
    let record = |observed: StaleObservation| {
        let (repo, ctx, kind) = (repo, ctx.clone(), kind.clone());
        async move {
            repo.record_stale_heartbeat_failure(&ctx, kind, "node-0", observed)
                .await
                .unwrap()
        }
    };
    let degraded = HealthStatus::HealthStatusDegraded;

    assert_eq!(
        record(seen(Some(HEARTBEAT), 3)).await,
        HeartbeatFailureOutcome::Recorded(degraded.clone())
    );
    assert_eq!(
        record(seen(Some(HEARTBEAT), 3)).await,
        HeartbeatFailureOutcome::AlreadyRecorded(degraded.clone())
    );
    assert_eq!(
        record(seen(Some(HEARTBEAT), 2)).await,
        HeartbeatFailureOutcome::AlreadyRecorded(degraded.clone()),
        "earlier slot"
    );
    assert_eq!(
        record(seen(Some(HEARTBEAT + 5), 4)).await,
        HeartbeatFailureOutcome::AlreadyRecorded(degraded.clone()),
        "a heartbeat the scanner did not see"
    );
    assert_eq!(
        repo.get(&ctx, kind.clone(), "node-0")
            .await
            .unwrap()
            .unwrap()
            .heartbeat_failure_count,
        1
    );

    assert_eq!(
        record(seen(Some(HEARTBEAT), 4)).await,
        HeartbeatFailureOutcome::Recorded(degraded.clone())
    );
    assert_eq!(
        repo.get(&ctx, kind.clone(), "node-0")
            .await
            .unwrap()
            .unwrap()
            .heartbeat_failure_count,
        2
    );

    // A heartbeat resets the count and the slot: the new heartbeat records from slot 0 again,
    // the old observation no longer matches.
    repo.record_heartbeat(&ctx, kind.clone(), "node-0", HEARTBEAT + 10)
        .await
        .unwrap();
    assert_eq!(
        record(seen(Some(HEARTBEAT), 9)).await,
        HeartbeatFailureOutcome::AlreadyRecorded(HealthStatus::HealthStatusHealthy)
    );
    assert_eq!(
        record(seen(Some(HEARTBEAT + 10), 3)).await,
        HeartbeatFailureOutcome::Recorded(degraded.clone())
    );
    assert_eq!(
        repo.get(&ctx, kind.clone(), "node-0")
            .await
            .unwrap()
            .unwrap()
            .heartbeat_failure_count,
        1
    );

    // The failure budget still ends in DEAD, and a DEAD object takes no more.
    assert_eq!(
        record(seen(Some(HEARTBEAT + 10), 4)).await,
        HeartbeatFailureOutcome::Recorded(degraded.clone())
    );
    assert_eq!(
        record(seen(Some(HEARTBEAT + 10), 5)).await,
        HeartbeatFailureOutcome::Recorded(HealthStatus::HealthStatusDead)
    );
    assert_eq!(
        record(seen(Some(HEARTBEAT + 10), 6)).await,
        HeartbeatFailureOutcome::AlreadyRecorded(HealthStatus::HealthStatusDead)
    );

    // An object that never heartbeated is observed with no heartbeat.
    repo.put(&ctx, &registration(&ctx, kind.clone(), "node-1"))
        .await
        .unwrap();
    let first = repo
        .record_stale_heartbeat_failure(&ctx, kind.clone(), "node-1", seen(None, 1))
        .await
        .unwrap();
    assert_eq!(first, HeartbeatFailureOutcome::Recorded(degraded.clone()));
    let again = repo
        .record_stale_heartbeat_failure(&ctx, kind.clone(), "node-1", seen(None, 1))
        .await
        .unwrap();
    assert_eq!(again, HeartbeatFailureOutcome::AlreadyRecorded(degraded));

    assert!(matches!(
        repo.record_stale_heartbeat_failure(&ctx, kind, "ghost", seen(None, 1))
            .await,
        Err(RepositoryError::NotFound(_))
    ));
}

/// Entries whose health changes between pages are neither skipped nor read twice.
pub(super) async fn paging_is_stable_while_health_changes(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    put_actors(repo, &ctx, 7).await;
    let healthy = DiscoverFilter {
        health_status: Some(HealthStatus::HealthStatusHealthy),
        ..Default::default()
    };
    let mut pages = 0;

    let read = walk(repo, &ctx, &healthy, |ids| {
        pages += 1;
        let first_page = pages == 1;
        let ctx = &ctx;
        async move {
            // Every entry just read leaves the filtered set, as a recorded failure does.
            for id in &ids {
                repo.update_health_status(
                    ctx,
                    ObjectType::ObjectTypeActor,
                    id,
                    HealthStatus::HealthStatusDegraded,
                )
                .await
                .unwrap();
            }
            if first_page {
                // An entry not read yet dies meanwhile: legitimately never read.
                repo.update_health_status(
                    ctx,
                    ObjectType::ObjectTypeActor,
                    "actor-4",
                    HealthStatus::HealthStatusDead,
                )
                .await
                .unwrap();
            }
        }
    })
    .await;

    let expected: Vec<String> = [
        "actor-0", "actor-1", "actor-2", "actor-3", "actor-5", "actor-6",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(
        read, expected,
        "offset paging would have skipped entries here"
    );
}

/// A multi-status filter reads every matching entry once even as the reads move entries between
/// the statuses it names, and a single `health_status` joins the set rather than replacing it.
pub(super) async fn health_set_reads_each_entry_once(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    put_actors(repo, &ctx, 7).await;
    for (id, status) in [
        ("actor-1", HealthStatus::HealthStatusDegraded),
        ("actor-2", HealthStatus::HealthStatusDead),
        ("actor-4", HealthStatus::HealthStatusStarting),
        ("actor-5", HealthStatus::HealthStatusDegraded),
    ] {
        repo.update_health_status(&ctx, ObjectType::ObjectTypeActor, id, status)
            .await
            .unwrap();
    }
    let live = DiscoverFilter {
        health_statuses: vec![
            HealthStatus::HealthStatusHealthy,
            HealthStatus::HealthStatusDegraded,
        ],
        ..Default::default()
    };

    let read = walk(repo, &ctx, &live, |ids| {
        let ctx = &ctx;
        async move {
            // A sweep records a miss on what it read: HEALTHY becomes DEGRADED, DEGRADED DEAD.
            for id in &ids {
                let current = repo
                    .get(ctx, ObjectType::ObjectTypeActor, id)
                    .await
                    .unwrap()
                    .unwrap();
                let next = if current.health_status == HealthStatus::HealthStatusHealthy as i32 {
                    HealthStatus::HealthStatusDegraded
                } else {
                    HealthStatus::HealthStatusDead
                };
                repo.update_health_status(ctx, ObjectType::ObjectTypeActor, id, next)
                    .await
                    .unwrap();
            }
        }
    })
    .await;
    assert_eq!(
        read,
        ["actor-0", "actor-1", "actor-3", "actor-5", "actor-6"].map(String::from)
    );

    // `health_status` and `health_statuses` together match the union.
    let union = DiscoverFilter {
        health_status: Some(HealthStatus::HealthStatusStarting),
        health_statuses: vec![HealthStatus::HealthStatusDegraded],
        ..Default::default()
    };
    let found = walk(repo, &ctx, &union, |_| async {}).await;
    assert_eq!(
        found,
        ["actor-0", "actor-3", "actor-4", "actor-6"].map(String::from)
    );
}

/// The label and capability filters run after the database limit, yet a page still fills up.
pub(super) async fn sparse_matches_still_fill_a_page(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    put_actors(repo, &ctx, 6).await;
    let mut labelled = registration(&ctx, ObjectType::ObjectTypeActor, "actor-5");
    labelled.labels = vec!["wanted".to_string()];
    repo.put(&ctx, &labelled).await.unwrap();
    let filter = DiscoverFilter {
        labels: Some(vec!["wanted".to_string()]),
        ..Default::default()
    };

    let (ids, next) = page(repo, &ctx, &filter, DiscoverCursor::First).await;

    assert_eq!(ids, ["actor-5"], "five non-matching rows precede the match");
    let (rest, _) = page(repo, &ctx, &filter, next).await;
    assert!(rest.is_empty());
}

/// A namespace restriction is applied in the query: keyset pages stay full, the walk visits
/// exactly the allowed rows once, and the count and the offset path agree with it.
pub(super) async fn namespace_restriction_keeps_pages_exact(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
    other_tenant: &str,
) {
    let scoped = |ns: &str| RequestContext::new_without_auth(tenant.to_string(), ns.to_string());
    put_actors(repo, &scoped("ns-a"), 3).await;
    put_actors(repo, &scoped("ns-b"), 3).await;
    put_actors(repo, &scoped("ns-c"), 2).await;
    // The same namespace name in another tenant is never reached.
    let foreign = RequestContext::new_without_auth(other_tenant.to_string(), "ns-a".to_string());
    put_actors(repo, &foreign, 2).await;

    let caller = scoped("");
    let restricted = DiscoverFilter {
        namespaces: Some(vec!["ns-a".to_string(), "ns-c".to_string()]),
        ..Default::default()
    };

    // Pages of two: [a0, a1], [a2, c0], [c1]; ns-b rows never shorten a page.
    let (first, next) = page(repo, &caller, &restricted, DiscoverCursor::First).await;
    assert_eq!(first, ["actor-0", "actor-1"]);
    let (second, next) = page(repo, &caller, &restricted, next).await;
    assert_eq!(
        second,
        ["actor-2", "actor-0"],
        "the page crosses from ns-a into ns-c"
    );
    let (third, next) = page(repo, &caller, &restricted, next).await;
    assert_eq!(third, ["actor-1"]);
    assert!(page(repo, &caller, &restricted, next).await.0.is_empty());

    assert_eq!(repo.count(&caller, &restricted).await.unwrap(), 5);
    assert_eq!(
        repo.discover(&caller, &restricted, 0, 100)
            .await
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        repo.discover(&caller, &restricted, 3, 100)
            .await
            .unwrap()
            .len(),
        2
    );

    // Unrestricted: every namespace of the tenant.
    assert_eq!(
        repo.count(&caller, &DiscoverFilter::default())
            .await
            .unwrap(),
        8
    );

    // The empty restriction matches no row, on every path, and is not "no restriction".
    let nothing = DiscoverFilter {
        namespaces: Some(Vec::new()),
        ..Default::default()
    };
    assert!(repo
        .discover(&caller, &nothing, 0, 100)
        .await
        .unwrap()
        .is_empty());
    assert!(repo
        .discover(
            &caller,
            &DiscoverFilter {
                cursor: Some(DiscoverCursor::First),
                ..nothing.clone()
            },
            0,
            100
        )
        .await
        .unwrap()
        .is_empty());
    assert_eq!(repo.count(&caller, &nothing).await.unwrap(), 0);

    // Both conditions hold: the context's namespace and the restriction.
    let in_b = scoped("ns-b");
    assert!(repo
        .discover(&in_b, &restricted, 0, 100)
        .await
        .unwrap()
        .is_empty());
    let in_a = scoped("ns-a");
    assert_eq!(
        repo.discover(&in_a, &restricted, 0, 100)
            .await
            .unwrap()
            .len(),
        3
    );
}

/// A cursor never leaves the caller's tenant and namespace; an offset cannot be combined.
pub(super) async fn cursors_are_tenant_scoped(
    repo: &dyn ObjectRegistryRepository,
    tenant: &str,
    other_tenant: &str,
) {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    let other = RequestContext::new_without_auth(other_tenant.to_string(), "ns".to_string());
    put_actors(repo, &ctx, 3).await;
    put_actors(repo, &other, 3).await;

    // Another tenant's rows never show up, whichever page.
    let all = walk(repo, &ctx, &DiscoverFilter::default(), |_| async {}).await;
    assert_eq!(all.len(), 3);

    // A genuine cursor of the other tenant is rejected, not honoured.
    let foreign = repo
        .discover(&other, &DiscoverFilter::default(), 0, 1)
        .await
        .unwrap();
    let foreign_cursor = DiscoverCursor::after(&foreign[0]);
    let with = |cursor| DiscoverFilter {
        cursor: Some(cursor),
        ..Default::default()
    };
    assert!(matches!(
        repo.discover(&ctx, &with(foreign_cursor), 0, PAGE).await,
        Err(RepositoryError::InvalidInput(_))
    ));

    // A cursor rewritten to name another namespace of the same tenant is rejected too.
    let tampered = DiscoverCursor::After(ObjectKey {
        tenant_id: tenant.to_string(),
        namespace: "other-ns".to_string(),
        object_type: ObjectType::ObjectTypeActor as i32,
        object_id: "actor-0".to_string(),
    });
    assert!(matches!(
        repo.discover(&ctx, &with(tampered), 0, PAGE).await,
        Err(RepositoryError::InvalidInput(_))
    ));

    // A tenant admin is still confined to its tenant.
    let admin =
        RequestContext::new_without_auth(tenant.to_string(), String::new()).with_admin(true);
    let foreign_for_admin = DiscoverCursor::After(ObjectKey {
        tenant_id: other_tenant.to_string(),
        namespace: "ns".to_string(),
        object_type: ObjectType::ObjectTypeActor as i32,
        object_id: "actor-0".to_string(),
    });
    assert!(matches!(
        repo.discover(&admin, &with(foreign_for_admin), 0, PAGE)
            .await,
        Err(RepositoryError::InvalidInput(_))
    ));

    // Offset and cursor are exclusive.
    assert!(matches!(
        repo.discover(&ctx, &with(DiscoverCursor::First), 1, PAGE)
            .await,
        Err(RepositoryError::InvalidInput(_))
    ));
}
