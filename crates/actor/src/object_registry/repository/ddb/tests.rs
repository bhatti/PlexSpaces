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

//! Query planning and item layout tests; they need no DynamoDB connection.

use super::discover::{
    discover_route, fetch_limit, is_index_query, page_registrations, plan_node_cascade,
    plan_node_discover, plan_query, plan_scan, plan_stale, DiscoverRoute,
};
use super::item::{
    alias_claim_item, build_item, heartbeat_in_range, keyset_start_key, make_alias_pk, make_pk,
    make_tenant_namespace, object_key, parse_merged_registration, parse_registration, table_key,
    Item, PagedSource, ALIAS_SORT_KEY, SORT_KEY,
};
use super::paging::{collect_pages, count_pages, get_all};
use super::plan_put;
use super::schema::{
    attribute_definitions, missing_indexes, poll_until_active, under_projected_indexes, INDEXES,
    NODE_INDEX, TYPE_INDEX,
};
use super::write::{classify_cancellation, PutFailure};
use crate::object_registry::repository::{DiscoverFilter, HeartbeatFailure, RepositoryError};
use aws_sdk_dynamodb::primitives::Blob;
use aws_sdk_dynamodb::types::{AttributeValue, CancellationReason, TableStatus};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::{DiscoverCursor, ObjectKey};
use prost::Message;
use std::time::Duration;

const ACTOR: i32 = ObjectType::ObjectTypeActor as i32;

fn scoped_ctx() -> RequestContext {
    RequestContext::new_without_auth("t1".to_string(), "ns1".to_string())
}

fn registration(object_id: &str) -> ObjectRegistration {
    ObjectRegistration {
        object_id: object_id.to_string(),
        object_type: ACTOR,
        grpc_address: "http://node:8000".to_string(),
        ..Default::default()
    }
}

fn item_with_blob(registration: &ObjectRegistration) -> Item {
    Item::from([(
        "registration_blob".to_string(),
        AttributeValue::B(Blob::new(registration.encode_to_vec())),
    )])
}

fn s(value: &str) -> AttributeValue {
    AttributeValue::S(value.to_string())
}

#[test]
fn only_tenant_and_namespace_scoped_callers_without_heartbeat_ranges_use_the_index() {
    let none = DiscoverFilter::default();
    assert!(is_index_query(&scoped_ctx(), &none));
    // The admin flag of a tenant does not change how it is served; the system scope scans.
    assert!(is_index_query(&scoped_ctx().with_admin(true), &none));
    assert!(!is_index_query(&RequestContext::system_admin(), &none));
    let no_namespace = RequestContext::new_without_auth("t1".to_string(), String::new());
    assert!(!is_index_query(&no_namespace, &none));
    let ranged = DiscoverFilter {
        last_heartbeat_before: Some(5),
        ..Default::default()
    };
    assert!(
        !is_index_query(&scoped_ctx(), &ranged),
        "heartbeats are not indexed"
    );
}

#[test]
fn scan_filter_selects_registrations_in_the_callers_scope_then_applies_filters() {
    let filter = DiscoverFilter {
        object_type: Some(ObjectType::ObjectTypeNode),
        node_id: Some("n1".to_string()),
        ..Default::default()
    };
    let plan = plan_scan(&scoped_ctx(), &filter);

    assert_eq!(
        plan.filter_expression.as_deref(),
        Some("sk = :sk AND tenant_id = :tenant_id AND #ns = :namespace AND object_type = :object_type AND node_id = :node_id")
    );
    assert_eq!(plan.names["#ns"], "namespace");
    assert_eq!(
        plan.values[":sk"],
        s(SORT_KEY),
        "alias claim items are never scanned as registrations"
    );
    assert_eq!(plan.values.len(), 5);
}

#[test]
fn a_namespace_restriction_is_part_of_every_read_that_can_see_other_namespaces() {
    let restricted = DiscoverFilter {
        namespaces: Some(vec!["ns-a".to_string(), "ns-c".to_string()]),
        ..Default::default()
    };
    let tenant_wide = RequestContext::new_without_auth("t1".to_string(), String::new());

    let scan = plan_scan(&tenant_wide, &restricted);
    assert_eq!(
        scan.filter_expression.as_deref(),
        Some("sk = :sk AND #ns IN (:nsf0, :nsf1) AND tenant_id = :tenant_id")
    );
    assert_eq!(scan.names["#ns"], "namespace");
    assert_eq!(scan.values[":nsf0"], s("ns-a"));
    assert_eq!(scan.values[":nsf1"], s("ns-c"));

    let node = plan_node_discover(&tenant_wide, "n1", &restricted);
    assert_eq!(
        node.filter_expression.as_deref(),
        Some("#ns IN (:nsf0, :nsf1)")
    );
    assert_eq!(node.names["#ns"], "namespace");

    // The type index already pins one namespace: it serves a restriction that contains it, and
    // a restriction that excludes it falls back to the scan, which answers empty.
    assert!(is_index_query(
        &RequestContext::new_without_auth("t1".to_string(), "ns-a".to_string()),
        &restricted
    ));
    assert!(!is_index_query(&scoped_ctx(), &restricted));
    assert_eq!(
        discover_route(&scoped_ctx(), &restricted),
        DiscoverRoute::Table
    );
}

#[test]
fn an_empty_namespace_restriction_plans_a_condition_no_item_satisfies() {
    let nothing = DiscoverFilter {
        namespaces: Some(Vec::new()),
        ..Default::default()
    };
    let tenant_wide = RequestContext::new_without_auth("t1".to_string(), String::new());

    let scan = plan_scan(&tenant_wide, &nothing);
    assert_eq!(
        scan.filter_expression.as_deref(),
        Some("sk = :sk AND attribute_not_exists(pk) AND tenant_id = :tenant_id")
    );
    assert!(
        scan.names.is_empty(),
        "DynamoDB rejects an alias nothing references"
    );

    let node = plan_node_discover(&tenant_wide, "n1", &nothing);
    assert_eq!(
        node.filter_expression.as_deref(),
        Some("attribute_not_exists(pk)")
    );
    assert!(node.names.is_empty());

    // No namespace is in the empty set, so the type index is never the route.
    assert!(!is_index_query(&scoped_ctx(), &nothing));
}

#[test]
fn a_tenant_admin_scan_stays_in_its_tenant_while_the_system_scan_is_unscoped() {
    let tenant_admin =
        RequestContext::new_without_auth("t1".to_string(), String::new()).with_admin(true);
    let plan = plan_scan(&tenant_admin, &DiscoverFilter::default());
    assert_eq!(
        plan.filter_expression.as_deref(),
        Some("sk = :sk AND tenant_id = :tenant_id")
    );
    assert!(
        plan.names.is_empty(),
        "no namespace condition when the caller names none"
    );

    let plan = plan_scan(&RequestContext::system_admin(), &DiscoverFilter::default());
    assert_eq!(plan.filter_expression.as_deref(), Some("sk = :sk"));
    assert!(plan.names.is_empty());
}

#[test]
fn query_by_type_uses_the_type_index_with_a_prefix_condition() {
    let filter = DiscoverFilter {
        object_type: Some(ObjectType::ObjectTypeActor),
        health_status: Some(HealthStatus::HealthStatusHealthy),
        ..Default::default()
    };
    let plan = plan_query(make_tenant_namespace("t1", "ns1"), &filter);

    assert_eq!(plan.index_name, TYPE_INDEX);
    assert_eq!(
        plan.key_condition,
        "tenant_namespace = :tn AND begins_with(object_type_id, :tp)"
    );
    assert_eq!(
        plan.filter_expression.as_deref(),
        Some("health_status = :hs")
    );
    assert_eq!(plan.values[":tp"], s(&format!("{ACTOR}#")));
}

#[test]
fn several_health_statuses_become_one_in_condition_without_duplicates() {
    let filter = DiscoverFilter {
        health_status: Some(HealthStatus::HealthStatusHealthy),
        health_statuses: vec![
            HealthStatus::HealthStatusDegraded,
            HealthStatus::HealthStatusHealthy,
        ],
        ..Default::default()
    };
    let healthy = HealthStatus::HealthStatusHealthy as i32;
    let degraded = HealthStatus::HealthStatusDegraded as i32;

    let query = plan_query(make_tenant_namespace("t1", "ns1"), &filter);
    assert_eq!(
        query.filter_expression.as_deref(),
        Some("health_status IN (:hs0, :hs1)")
    );
    assert_eq!(query.values[":hs0"], AttributeValue::N(healthy.to_string()));
    assert_eq!(
        query.values[":hs1"],
        AttributeValue::N(degraded.to_string())
    );

    let scan = plan_scan(&RequestContext::system_admin(), &filter);
    assert_eq!(
        scan.filter_expression.as_deref(),
        Some("sk = :sk AND health_status IN (:health_status0, :health_status1)")
    );
    assert_eq!(
        scan.values[":health_status1"],
        AttributeValue::N(degraded.to_string())
    );
}

#[test]
fn unfiltered_query_reads_the_whole_partition() {
    let plan = plan_query(
        make_tenant_namespace("t1", "ns1"),
        &DiscoverFilter::default(),
    );
    assert_eq!(plan.index_name, TYPE_INDEX);
    assert_eq!(plan.key_condition, "tenant_namespace = :tn");
}

#[test]
fn every_attribute_a_query_filters_on_is_projected_into_its_index() {
    let type_index = INDEXES.iter().find(|i| i.name == TYPE_INDEX).unwrap();
    // The health attributes are there too, so an index read reports the same health as `get`.
    for attribute in [
        "registration_blob",
        "object_category",
        "node_id",
        "health_status",
        "heartbeat_failure_count",
        "max_heartbeat_failures",
    ] {
        assert!(
            type_index.projected.contains(&attribute),
            "type_index lacks {attribute}"
        );
    }
    let node_index = INDEXES.iter().find(|i| i.name == NODE_INDEX).unwrap();
    // Cascades filter on health and namespace; a discover by node also on type and category.
    for attribute in [
        "health_status",
        "namespace",
        "object_type",
        "object_category",
    ] {
        assert!(
            node_index.projected.contains(&attribute),
            "node_index lacks {attribute}"
        );
    }
    // The heartbeat time and `updated_at` change on every heartbeat, so no index projects them
    // and a heartbeat writes the base item only.
    for index in &INDEXES {
        for heartbeat_attribute in ["last_heartbeat", "updated_at"] {
            assert!(
                !index.projected.contains(&heartbeat_attribute),
                "{} projects {heartbeat_attribute}",
                index.name
            );
        }
    }
}

#[test]
fn an_existing_index_that_projects_too_little_is_reported() {
    let complete: Vec<(String, Vec<String>)> = INDEXES
        .iter()
        .map(|i| {
            (
                i.name.to_string(),
                i.projected.iter().map(|a| a.to_string()).collect(),
            )
        })
        .collect();
    assert!(under_projected_indexes(&complete).is_empty());

    let mut old = complete;
    old[0]
        .1
        .retain(|attribute| attribute != "heartbeat_failure_count");
    assert_eq!(under_projected_indexes(&old), [TYPE_INDEX]);
}

#[tokio::test(start_paused = true)]
async fn waiting_for_a_table_stops_at_the_deadline_with_an_error() {
    let polls = std::cell::Cell::new(0);
    let result = poll_until_active("t", Duration::from_secs(3), Duration::from_secs(1), || {
        polls.set(polls.get() + 1);
        async { Ok(Some(TableStatus::Creating)) }
    })
    .await;
    assert!(matches!(result, Err(RepositoryError::Connection(_))));
    assert_eq!(polls.get(), 3);
}

#[tokio::test(start_paused = true)]
async fn waiting_for_a_table_returns_once_it_is_active() {
    let polls = std::cell::Cell::new(0);
    poll_until_active("t", Duration::from_secs(60), Duration::from_secs(1), || {
        polls.set(polls.get() + 1);
        let status = if polls.get() < 3 {
            TableStatus::Creating
        } else {
            TableStatus::Active
        };
        async move { Ok(Some(status)) }
    })
    .await
    .unwrap();
    assert_eq!(polls.get(), 3);
}

fn reason(code: &str) -> CancellationReason {
    CancellationReason::builder().code(code).build()
}

#[test]
fn a_failed_claim_condition_means_the_alias_is_held() {
    let reasons = [reason("ConditionalCheckFailed"), reason("None")];
    assert_eq!(classify_cancellation(&reasons, true), PutFailure::AliasHeld);
    // Without a claim item the first reason belongs to the registration put.
    assert_eq!(classify_cancellation(&reasons, false), PutFailure::Other);
}

#[test]
fn a_transaction_conflict_is_retryable_not_an_alias_verdict() {
    let reasons = [reason("TransactionConflict"), reason("None")];
    assert_eq!(classify_cancellation(&reasons, true), PutFailure::Conflict);
    let reasons = [reason("None"), reason("TransactionConflict")];
    assert_eq!(classify_cancellation(&reasons, true), PutFailure::Conflict);
    assert_eq!(classify_cancellation(&[], true), PutFailure::Other);
}

#[test]
fn paging_skips_the_offset_then_stops_at_the_limit() {
    let items: Vec<Item> = (0..5)
        .map(|i| item_with_blob(&registration(&format!("actor-{i}"))))
        .collect();

    let page = page_registrations(&items, &DiscoverFilter::default(), 1, 2).unwrap();
    let ids: Vec<_> = page.iter().map(|r| r.object_id.as_str()).collect();
    assert_eq!(ids, ["actor-1", "actor-2"]);
}

#[test]
fn paging_skips_items_that_are_not_registrations() {
    // A key-only item (a partial write of an older layout) must not fail every listing.
    let phantom = Item::from([
        ("pk".to_string(), s("2.t1/3.ns1/1/ghost")),
        ("sk".to_string(), s(SORT_KEY)),
    ]);
    let items = vec![phantom, item_with_blob(&registration("real"))];

    let page = page_registrations(&items, &DiscoverFilter::default(), 0, 10).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].object_id, "real");
}

#[test]
fn paging_applies_the_label_post_filter() {
    let mut labelled = registration("labelled");
    labelled.labels = vec!["gpu".to_string()];
    let items = vec![
        item_with_blob(&registration("plain")),
        item_with_blob(&labelled),
    ];
    let filter = DiscoverFilter {
        labels: Some(vec!["gpu".to_string()]),
        ..Default::default()
    };

    let page = page_registrations(&items, &filter, 0, 10).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].object_id, "labelled");
}

#[test]
fn fetch_limit_rejects_overflowing_pages() {
    assert_eq!(fetch_limit(5, 10).unwrap(), 15);
    assert!(matches!(
        fetch_limit(usize::MAX, 1),
        Err(RepositoryError::InvalidInput(_))
    ));
}

#[test]
fn built_item_carries_keys_and_skips_empty_optionals() {
    let mut reg = registration("actor-1");
    reg.node_id = "node-1".to_string();
    let item = build_item(&scoped_ctx(), &reg, 42);

    assert_eq!(item["pk"], s(&make_pk("t1", "ns1", ACTOR, "actor-1")));
    assert_eq!(item["tenant_namespace"], s("2.t1/3.ns1"));
    assert_eq!(item["tenant_id"], s("t1"));
    assert_eq!(item["namespace"], s("ns1"));
    assert_eq!(
        item["max_heartbeat_failures"],
        AttributeValue::N("3".to_string())
    );
    assert_eq!(
        item["heartbeat_failure_count"],
        AttributeValue::N("0".to_string())
    );
    assert!(!item.contains_key("alias"));
    assert_eq!(item["node_id"], s("node-1"));
    assert_eq!(item["last_heartbeat"], AttributeValue::N("42".to_string()));
    assert!(!item.contains_key("object_name"));
    assert_eq!(parse_registration(&item).unwrap().object_id, "actor-1");
}

#[test]
fn parsing_without_a_blob_fails_but_merged_parsing_skips() {
    let item = Item::new();
    assert!(matches!(
        parse_registration(&item),
        Err(RepositoryError::Storage(_))
    ));
    assert!(parse_merged_registration(&item).unwrap().is_none());
}

#[test]
fn merged_parsing_overlays_health_attributes() {
    let mut item = item_with_blob(&registration("actor-1"));
    item.insert("health_status".into(), AttributeValue::N("3".into()));
    item.insert(
        "heartbeat_failure_count".into(),
        AttributeValue::N("2".into()),
    );
    item.insert(
        "max_heartbeat_failures".into(),
        AttributeValue::N("0".into()),
    );

    let merged = parse_merged_registration(&item).unwrap().unwrap();
    assert_eq!(merged.health_status, 3);
    assert_eq!(merged.heartbeat_failure_count, 2);
    assert_eq!(merged.max_heartbeat_failures, 0);
}

#[test]
fn object_types_with_the_same_id_have_different_keys() {
    assert_ne!(
        make_pk("t1", "ns1", ObjectType::ObjectTypeNode as i32, "x"),
        make_pk("t1", "ns1", ObjectType::ObjectTypeActor as i32, "x")
    );
    let mut node = registration("x");
    node.object_type = ObjectType::ObjectTypeNode as i32;
    let actor = registration("x");
    assert_ne!(
        build_item(&scoped_ctx(), &node, 1)["pk"],
        build_item(&scoped_ctx(), &actor, 1)["pk"]
    );
}

#[test]
fn scope_keys_are_injective_across_separator_characters() {
    // The same concatenation split differently must not collide.
    let pairs = [
        ("a", "b/c"),
        ("a/b", "c"),
        ("a/1.b", "c"),
        ("a", "1.b/c"),
        ("", "abc"),
        ("abc", ""),
    ];
    let mut seen = std::collections::HashSet::new();
    for (tenant, namespace) in pairs {
        assert!(
            seen.insert(make_tenant_namespace(tenant, namespace)),
            "{tenant:?} {namespace:?}"
        );
    }
    assert_ne!(
        make_pk("a", "b", ACTOR, "c/d"),
        make_pk("a", "b", ACTOR, "c")
    );
    assert_ne!(
        make_pk("t", "ns", ACTOR, "x"),
        make_pk("t", "n", ACTOR, "sx")
    );
    assert_ne!(
        make_alias_pk("t1", "ns", "x"),
        make_alias_pk("t2", "ns", "x")
    );
}

#[test]
fn tenants_never_share_a_partition_key() {
    let a = build_item(
        &RequestContext::new_without_auth("a".into(), "ns".into()),
        &registration("o"),
        1,
    );
    let b = build_item(
        &RequestContext::new_without_auth("b".into(), "ns".into()),
        &registration("o"),
        1,
    );
    assert_ne!(a["pk"], b["pk"]);
    assert_ne!(a["tenant_namespace"], b["tenant_namespace"]);
}

#[test]
fn alias_claims_never_collide_with_registration_keys() {
    let claim = alias_claim_item(&scoped_ctx(), "worker:a", "owner-pk");
    assert_eq!(claim["pk"], s(&make_alias_pk("t1", "ns1", "worker:a")));
    assert_eq!(claim["sk"], s(ALIAS_SORT_KEY));
    assert_eq!(claim["owner_pk"], s("owner-pk"));
    let registration_pk = build_item(&scoped_ctx(), &registration("worker:a"), 1)["pk"].clone();
    assert_ne!(claim["pk"], registration_pk);
    assert!(make_alias_pk("t1", "ns1", "a").starts_with("ALIAS#"));
}

#[test]
fn a_new_aliased_object_claims_its_alias_in_the_same_transaction() {
    let mut reg = registration("actor-1");
    reg.alias = "worker:a".to_string();
    let plan = plan_put(&scoped_ctx(), &reg, None, 1);

    let claim = plan.claim.expect("claim");
    assert_eq!(claim["pk"], s(&make_alias_pk("t1", "ns1", "worker:a")));
    assert_eq!(
        claim["owner_pk"], plan.registration["pk"],
        "the registration owns its claim"
    );
    assert_eq!(plan.registration["alias"], s("worker:a"));
    assert!(plan.release.is_none());
}

#[test]
fn replacing_an_alias_releases_the_old_claim_and_keeping_it_releases_nothing() {
    let mut reg = registration("actor-1");
    reg.alias = "worker:b".to_string();

    let moved = plan_put(&scoped_ctx(), &reg, Some("worker:a"), 1);
    let (released_pk, owner) = moved.release.expect("old alias released");
    assert_eq!(released_pk, make_alias_pk("t1", "ns1", "worker:a"));
    assert_eq!(s(&owner), moved.registration["pk"]);
    assert!(moved.claim.is_some());

    let unchanged = plan_put(&scoped_ctx(), &reg, Some("worker:b"), 1);
    assert!(unchanged.release.is_none());
    assert!(
        unchanged.claim.is_some(),
        "re-claiming our own alias is allowed by the claim condition"
    );
}

#[test]
fn dropping_the_alias_releases_the_claim_and_an_unaliased_new_object_writes_the_item_only() {
    let reg = registration("actor-1");

    let dropped = plan_put(&scoped_ctx(), &reg, Some("worker:a"), 1);
    assert!(dropped.claim.is_none());
    assert!(dropped.release.is_some());

    let fresh = plan_put(&scoped_ctx(), &reg, None, 1);
    assert!(fresh.claim.is_none() && fresh.release.is_none());
}

#[test]
fn node_cascade_of_a_scope_stays_in_its_tenant_and_namespace() {
    let plan = plan_node_cascade(&scoped_ctx(), "node-9");
    assert_eq!(plan.index_name, NODE_INDEX);
    assert_eq!(
        plan.key_condition,
        "node_id = :nid AND tenant_namespace = :tn"
    );
    assert_eq!(
        plan.filter_expression.as_deref(),
        Some("health_status IN (:h1, :h2, :h4)")
    );
    assert_eq!(plan.values[":tn"], s("2.t1/3.ns1"));
    assert_eq!(
        plan.values[":h4"],
        AttributeValue::N((HealthStatus::HealthStatusStarting as i32).to_string())
    );
    assert!(!plan
        .values
        .values()
        .any(|v| *v == AttributeValue::N((HealthStatus::HealthStatusDead as i32).to_string())));
    assert!(plan.names.is_empty());
}

#[test]
fn node_cascade_of_the_system_scope_reaches_every_tenant() {
    let plan = plan_node_cascade(&RequestContext::system_admin(), "node-9");
    assert_eq!(
        plan.key_condition, "node_id = :nid",
        "no tenant in the key: all tenants"
    );
    assert!(!plan.values.contains_key(":tn"));
    assert_eq!(
        plan.filter_expression.as_deref(),
        Some("health_status IN (:h1, :h2, :h4)")
    );

    let in_namespace =
        RequestContext::new_without_auth(String::new(), "ns1".to_string()).with_admin(true);
    let plan = plan_node_cascade(&in_namespace, "node-9");
    assert_eq!(
        plan.filter_expression.as_deref(),
        Some("health_status IN (:h1, :h2, :h4) AND #ns = :ns")
    );
    assert_eq!(plan.names["#ns"], "namespace");
}

#[test]
fn a_tenant_admin_node_cascade_does_not_leave_the_tenant() {
    let tenant_admin = scoped_ctx().with_admin(true);
    assert_eq!(
        plan_node_cascade(&tenant_admin, "n").key_condition,
        "node_id = :nid AND tenant_namespace = :tn"
    );
}

#[test]
fn stale_scan_is_confined_to_the_scope_unless_it_is_the_system_scope() {
    let scoped = plan_stale(&scoped_ctx(), 100, None);
    assert_eq!(
        scoped.filter_expression.unwrap(),
        "sk = :sk AND health_status IN (:h1, :h2) AND (attribute_not_exists(last_heartbeat) OR last_heartbeat < :cutoff) \
         AND tenant_id = :tid AND #ns = :ns"
    );
    assert_eq!(scoped.names["#ns"], "namespace");
    assert_eq!(
        scoped.values[":cutoff"],
        AttributeValue::N("100".to_string())
    );

    let all = plan_stale(&RequestContext::system_admin(), 100, None);
    assert!(!all.filter_expression.unwrap().contains("tenant_id"));
    assert!(all.names.is_empty());
    assert!(!all.values.contains_key(":tid"));
}

#[test]
fn stale_scan_filters_the_object_type_inside_the_filter_expression() {
    let typed = plan_stale(
        &RequestContext::system_admin(),
        100,
        Some(&ObjectType::ObjectTypeNode),
    );
    assert!(typed
        .filter_expression
        .unwrap()
        .contains("object_type = :object_type"));
    assert_eq!(
        typed.values[":object_type"],
        AttributeValue::N((ObjectType::ObjectTypeNode as i32).to_string())
    );

    let untyped = plan_stale(&RequestContext::system_admin(), 100, None);
    assert!(!untyped.filter_expression.unwrap().contains("object_type"));
    assert!(!untyped.values.contains_key(":object_type"));
}

#[test]
fn stale_scan_with_a_tenant_but_no_namespace_has_no_empty_namespace_condition() {
    let ctx = RequestContext::new_without_auth("t1".to_string(), String::new());
    let plan = plan_stale(&ctx, 100, None);
    let expression = plan.filter_expression.unwrap();
    assert!(expression.contains("tenant_id = :tid"));
    assert!(!expression.contains("#ns"), "{expression}");
    assert!(plan.names.is_empty());
    assert!(!plan.values.contains_key(":ns"));
}

#[test]
fn table_declares_every_index_and_its_key_attributes_once() {
    let names: Vec<_> = INDEXES.iter().map(|i| i.name).collect();
    assert_eq!(names, [TYPE_INDEX, NODE_INDEX]);

    let attributes = attribute_definitions();
    let declared: Vec<_> = attributes.iter().map(|(n, _)| *n).collect();
    let unique: std::collections::HashSet<_> = declared.iter().collect();
    assert_eq!(
        declared.len(),
        unique.len(),
        "duplicate attribute definition"
    );
    for index in &INDEXES {
        assert!(
            declared.contains(&index.hash.0),
            "{} hash undeclared",
            index.name
        );
        if let Some((range, _)) = index.range {
            assert!(declared.contains(&range), "{} range undeclared", index.name);
        }
    }
    assert!(declared.contains(&"pk") && declared.contains(&"sk"));
}

#[test]
fn every_item_key_attribute_matches_a_declared_index_key() {
    // Items written by build_item must carry the key attributes of the sparse indexes they
    // belong to, or the index silently omits them.
    let mut reg = registration("actor-1");
    reg.node_id = "n".to_string();
    reg.object_category = "c".to_string();
    let item = build_item(&scoped_ctx(), &reg, 1);
    for index in &INDEXES {
        assert!(
            item.contains_key(index.hash.0),
            "{} hash missing from item",
            index.name
        );
        if let Some((range, _)) = index.range {
            assert!(
                item.contains_key(range),
                "{} range missing from item",
                index.name
            );
        }
        for attribute in index.projected {
            assert!(item.contains_key(*attribute), "{attribute} is not written");
        }
    }
}

#[test]
fn startup_check_reports_the_indexes_an_old_table_lacks() {
    let old = vec![TYPE_INDEX.to_string()];
    assert_eq!(missing_indexes(&old), [NODE_INDEX]);
    let all: Vec<String> = INDEXES.iter().map(|i| i.name.to_string()).collect();
    assert!(missing_indexes(&all).is_empty());
}

fn key_item(n: usize) -> Item {
    Item::from([("k".to_string(), AttributeValue::N(n.to_string()))])
}

#[tokio::test]
async fn pages_are_followed_until_enough_items_matched() {
    // Pages 0 and 1 are empty after filtering, as DynamoDB can return; items only on page 2.
    let calls = std::cell::Cell::new(0usize);
    let items = collect_pages(2, None, |start| {
        let call = calls.get();
        calls.set(call + 1);
        assert_eq!(
            start.is_some(),
            call > 0,
            "start key only after the first page"
        );
        async move {
            Ok(match call {
                0 | 1 => (vec![], Some(key_item(call))),
                2 => (
                    vec![key_item(10), key_item(11), key_item(12)],
                    Some(key_item(2)),
                ),
                _ => panic!("fetched past the requested count"),
            })
        }
    })
    .await
    .unwrap();

    assert_eq!(items.len(), 2);
    assert_eq!(calls.get(), 3);
}

#[tokio::test]
async fn paging_stops_at_the_last_page() {
    let calls = std::cell::Cell::new(0usize);
    let items = collect_pages(100, None, |_| {
        calls.set(calls.get() + 1);
        async { Ok((vec![key_item(1)], None)) }
    })
    .await
    .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(calls.get(), 1);
}

#[tokio::test]
async fn paging_propagates_fetch_errors() {
    let result = collect_pages(5, None, |_| async {
        Err(RepositoryError::Storage("boom".into()))
    })
    .await;
    assert!(matches!(result, Err(RepositoryError::Storage(_))));
}

#[tokio::test]
async fn counting_follows_every_page_without_a_ceiling() {
    // 25 pages of 1,000 matches: far beyond any fixed in-memory limit.
    let calls = std::cell::Cell::new(0usize);
    let total = count_pages(|start| {
        let call = calls.get();
        calls.set(call + 1);
        assert_eq!(start.is_some(), call > 0);
        async move { Ok((1_000, (call < 24).then(|| key_item(call)))) }
    })
    .await
    .unwrap();

    assert_eq!(total, 25_000);
    assert_eq!(calls.get(), 25);
}

#[tokio::test]
async fn counting_propagates_fetch_errors() {
    let result = count_pages(|_| async { Err(RepositoryError::Storage("boom".into())) }).await;
    assert!(matches!(result, Err(RepositoryError::Storage(_))));
}

#[test]
fn a_cursor_maps_to_the_exclusive_start_key_of_the_read_path() {
    let key = ObjectKey {
        tenant_id: "t1".to_string(),
        namespace: "ns1".to_string(),
        object_type: ACTOR,
        object_id: "a/b".to_string(),
    };

    let table = keyset_start_key(&key, PagedSource::Table);
    assert_eq!(table.len(), 2, "a scan resumes by table key alone");
    assert_eq!(table["pk"], s(&make_pk("t1", "ns1", ACTOR, "a/b")));
    assert_eq!(table["sk"], s(SORT_KEY));

    let index = keyset_start_key(&key, PagedSource::TypeIndex);
    assert_eq!(index["pk"], table["pk"]);
    assert_eq!(
        index["tenant_namespace"],
        s(&make_tenant_namespace("t1", "ns1"))
    );
    assert_eq!(index["object_type_id"], s(&format!("{ACTOR}#a/b")));
}

#[test]
fn a_node_index_cursor_resumes_by_table_key_node_and_scope() {
    let key = ObjectKey {
        tenant_id: "t1".to_string(),
        namespace: "ns1".to_string(),
        object_type: ACTOR,
        object_id: "a".to_string(),
    };

    let start = keyset_start_key(&key, PagedSource::NodeIndex("node-9"));

    assert_eq!(start["pk"], s(&make_pk("t1", "ns1", ACTOR, "a")));
    assert_eq!(start["sk"], s(SORT_KEY));
    assert_eq!(start["node_id"], s("node-9"));
    assert_eq!(
        start["tenant_namespace"],
        s(&make_tenant_namespace("t1", "ns1"))
    );
    assert_eq!(start.len(), 4);
}

#[test]
fn a_discover_naming_a_node_never_scans_unless_the_type_index_serves_it() {
    let on_node = DiscoverFilter {
        node_id: Some("n1".to_string()),
        ..Default::default()
    };
    let system = RequestContext::system_admin();
    assert_eq!(
        discover_route(&system, &on_node),
        DiscoverRoute::NodeIndex("n1")
    );
    let no_namespace = RequestContext::new_without_auth("t1".to_string(), String::new());
    assert_eq!(
        discover_route(&no_namespace, &on_node),
        DiscoverRoute::NodeIndex("n1")
    );
    // One tenant and namespace without a heartbeat range: the type index keeps serving it.
    assert_eq!(
        discover_route(&scoped_ctx(), &on_node),
        DiscoverRoute::TypeIndex
    );
    let ranged = DiscoverFilter {
        node_id: Some("n1".to_string()),
        last_heartbeat_before: Some(5),
        ..Default::default()
    };
    assert_eq!(
        discover_route(&scoped_ctx(), &ranged),
        DiscoverRoute::NodeIndex("n1")
    );
    // Nothing names a node: the wide scope still scans.
    assert_eq!(
        discover_route(&system, &DiscoverFilter::default()),
        DiscoverRoute::Table
    );
}

#[test]
fn node_discover_of_the_system_scope_reaches_every_tenant_through_the_node_key() {
    let filter = DiscoverFilter {
        object_type: Some(ObjectType::ObjectTypeActor),
        object_category: Some("worker".to_string()),
        health_status: Some(HealthStatus::HealthStatusHealthy),
        ..Default::default()
    };
    let plan = plan_node_discover(&RequestContext::system_admin(), "n1", &filter);

    assert_eq!(plan.index_name, NODE_INDEX);
    assert_eq!(plan.key_condition, "node_id = :nid");
    assert_eq!(
        plan.filter_expression.as_deref(),
        Some("object_type = :ot AND object_category = :cat AND health_status = :hs")
    );
    assert_eq!(plan.values[":nid"], s("n1"));
    assert!(plan.names.is_empty());

    let in_namespace =
        RequestContext::new_without_auth(String::new(), "ns1".to_string()).with_admin(true);
    let plan = plan_node_discover(&in_namespace, "n1", &DiscoverFilter::default());
    assert_eq!(plan.filter_expression.as_deref(), Some("#ns = :ns"));
    assert_eq!(plan.names["#ns"], "namespace");
    assert_eq!(plan.values[":ns"], s("ns1"));
}

#[test]
fn node_discover_of_a_tenant_stays_in_the_tenant_by_range_key() {
    let plan = plan_node_discover(&scoped_ctx(), "n1", &DiscoverFilter::default());
    assert_eq!(
        plan.key_condition,
        "node_id = :nid AND tenant_namespace = :tn"
    );
    assert_eq!(plan.values[":tn"], s(&make_tenant_namespace("t1", "ns1")));
    assert!(plan.filter_expression.is_none());

    // Without a namespace the tenant's every namespace qualifies, and no other tenant's.
    let no_namespace =
        RequestContext::new_without_auth("t1".to_string(), String::new()).with_admin(true);
    let plan = plan_node_discover(&no_namespace, "n1", &DiscoverFilter::default());
    assert_eq!(
        plan.key_condition,
        "node_id = :nid AND begins_with(tenant_namespace, :tp)"
    );
    let prefix = match &plan.values[":tp"] {
        AttributeValue::S(prefix) => prefix.clone(),
        other => panic!("{other:?}"),
    };
    assert!(make_tenant_namespace("t1", "any").starts_with(&prefix));
    assert!(make_tenant_namespace("t1", "").starts_with(&prefix));
    assert!(
        !make_tenant_namespace("t10", "any").starts_with(&prefix),
        "length prefix keeps t10 out"
    );
    assert!(!make_tenant_namespace("t2", "any").starts_with(&prefix));
}

#[test]
fn heartbeat_range_is_checked_on_the_stored_item() {
    let mut item = item_with_blob(&registration("a"));
    item.insert(
        "last_heartbeat".to_string(),
        AttributeValue::N("100".to_string()),
    );
    let between = DiscoverFilter {
        last_heartbeat_after: Some(50),
        last_heartbeat_before: Some(150),
        ..Default::default()
    };
    assert!(heartbeat_in_range(&item, &between));
    assert!(heartbeat_in_range(&item, &DiscoverFilter::default()));
    let too_late = DiscoverFilter {
        last_heartbeat_after: Some(100),
        ..Default::default()
    };
    assert!(
        !heartbeat_in_range(&item, &too_late),
        "the bounds are exclusive"
    );
    let too_early = DiscoverFilter {
        last_heartbeat_before: Some(100),
        ..Default::default()
    };
    assert!(!heartbeat_in_range(&item, &too_early));

    // No heartbeat attribute: a range matches nothing, as in a filter expression.
    item.remove("last_heartbeat");
    assert!(!heartbeat_in_range(&item, &between));
    assert!(heartbeat_in_range(&item, &DiscoverFilter::default()));
}

#[test]
fn an_index_entry_without_table_keys_cannot_be_read_back() {
    let entry = Item::from([("pk".to_string(), s("p")), ("sk".to_string(), s(SORT_KEY))]);
    let key = table_key(&entry).unwrap();
    assert_eq!(
        (key["pk"].clone(), key["sk"].clone()),
        (s("p"), s(SORT_KEY))
    );
    assert_eq!(key.len(), 2, "only the table key is requested");
    assert!(table_key(&Item::from([("pk".to_string(), s("p"))])).is_none());
}

#[tokio::test(start_paused = true)]
async fn unprocessed_keys_are_requested_again_until_all_are_read() {
    let calls = std::cell::RefCell::new(Vec::<usize>::new());
    let found = get_all(vec![key_item(1), key_item(2), key_item(3)], |keys| {
        calls.borrow_mut().push(keys.len());
        // Every round processes one key and leaves the rest unprocessed.
        let mut rest = keys;
        let first = rest.remove(0);
        async move { Ok((vec![first], rest)) }
    })
    .await
    .unwrap();

    assert_eq!(found.len(), 3);
    assert_eq!(*calls.borrow(), [3, 2, 1]);
}

#[tokio::test(start_paused = true)]
async fn keys_that_stay_unprocessed_are_an_error_not_missing_items() {
    let result = get_all(
        vec![key_item(1)],
        |keys| async move { Ok((Vec::new(), keys)) },
    )
    .await;
    assert!(
        matches!(result, Err(RepositoryError::Storage(message)) if message.contains("unprocessed"))
    );
}

#[test]
fn the_cursor_of_a_stored_item_round_trips_to_its_key() {
    let ctx = scoped_ctx();
    let item = build_item(&ctx, &registration("actor-7"), 0);

    let key = object_key(&item).expect("a stored registration names its key");

    assert_eq!(
        (
            key.tenant_id.as_str(),
            key.namespace.as_str(),
            key.object_type,
            key.object_id.as_str()
        ),
        ("t1", "ns1", ACTOR, "actor-7")
    );
    let token = DiscoverCursor::After(key.clone()).to_token();
    assert_eq!(
        DiscoverCursor::from_token(&token).unwrap(),
        DiscoverCursor::After(key)
    );
    let mut incomplete = item;
    incomplete.remove("pk");
    assert!(object_key(&incomplete).is_none());
}

/// An entry of `type_index` carries the table keys and the projected attributes only, which is
/// all a keyset page needs to continue from its last entry.
#[test]
fn the_key_of_an_index_entry_is_decoded_from_its_table_key() {
    for (tenant, namespace, object_id) in [
        ("t1", "ns1", "actor-7"),
        ("tenant/with.dots", "ns 2", "id/with/slashes"),
        ("tenant-é", "", "12.3/4"),
    ] {
        let ctx = RequestContext::new_without_auth(tenant.to_string(), namespace.to_string());
        let stored = build_item(&ctx, &registration(object_id), 0);
        let entry: Item = INDEXES[0]
            .projected
            .iter()
            .chain(["pk", "sk", "tenant_namespace", "object_type_id"].iter())
            .filter_map(|name| stored.get(*name).map(|v| (name.to_string(), v.clone())))
            .collect();
        assert!(
            !entry.contains_key("tenant_id"),
            "the entry has no key attributes"
        );

        let key = object_key(&entry).expect("decoded from pk");

        assert_eq!(
            (
                key.tenant_id.as_str(),
                key.namespace.as_str(),
                key.object_type,
                key.object_id.as_str()
            ),
            (tenant, namespace, ACTOR, object_id)
        );
    }
}

#[test]
fn a_malformed_table_key_has_no_registry_key() {
    for pk in [
        "",
        "x",
        "2.t1/3.ns/1",
        "2.t1",
        "9.t1/2.ns/1/id",
        "2.t1/2.ns/x/id",
        "2.t1/2.ns1/id",
    ] {
        let item = Item::from([("pk".to_string(), s(pk))]);
        assert!(object_key(&item).is_none(), "{pk:?}");
    }
}

/// The failure outcome the DynamoDB compare-and-set writes, from a stored item.
fn failure_after(status: HealthStatus, count: u32, max: u32) -> (u32, HealthStatus) {
    let mut item = item_with_blob(&registration("a"));
    item.insert(
        "health_status".to_string(),
        AttributeValue::N((status as i32).to_string()),
    );
    item.insert(
        "heartbeat_failure_count".to_string(),
        AttributeValue::N(count.to_string()),
    );
    item.insert(
        "max_heartbeat_failures".to_string(),
        AttributeValue::N(max.to_string()),
    );
    let current = parse_merged_registration(&item).unwrap().unwrap();
    let outcome = HeartbeatFailure::after(&current);
    (outcome.failures, outcome.status)
}

#[test]
fn live_objects_count_failures_until_the_budget_is_spent() {
    assert_eq!(
        failure_after(HealthStatus::HealthStatusHealthy, 0, 3),
        (1, HealthStatus::HealthStatusDegraded)
    );
    assert_eq!(
        failure_after(HealthStatus::HealthStatusDegraded, 1, 3),
        (2, HealthStatus::HealthStatusDegraded)
    );
    assert_eq!(
        failure_after(HealthStatus::HealthStatusDegraded, 2, 3),
        (3, HealthStatus::HealthStatusDead)
    );
}

#[test]
fn objects_that_are_not_live_keep_their_status_and_count() {
    for status in [
        HealthStatus::HealthStatusDead,
        HealthStatus::HealthStatusStopping,
        HealthStatus::HealthStatusStarting,
        HealthStatus::HealthStatusUnknown,
    ] {
        assert_eq!(
            failure_after(status.clone(), 1, 3),
            (1, status.clone()),
            "{status:?}"
        );
    }
}

#[test]
fn merged_parsing_overlays_the_heartbeat_time_too() {
    let mut item = item_with_blob(&registration("a"));
    item.insert(
        "last_heartbeat".to_string(),
        AttributeValue::N("1234".to_string()),
    );
    let merged = parse_merged_registration(&item).unwrap().unwrap();
    assert_eq!(merged.last_heartbeat.unwrap().seconds, 1234);
}

fn stale_item(heartbeat: Option<i64>, slot: Option<i64>) -> super::item::Item {
    let mut item = item_with_blob(&registration("a"));
    if let Some(heartbeat) = heartbeat {
        item.insert(
            "last_heartbeat".to_string(),
            AttributeValue::N(heartbeat.to_string()),
        );
    }
    if let Some(slot) = slot {
        item.insert(
            "failure_slot".to_string(),
            AttributeValue::N(slot.to_string()),
        );
    }
    item
}

#[test]
fn a_failure_is_already_recorded_for_the_same_or_a_later_slot_or_a_new_heartbeat() {
    use super::item::failure_already_recorded;
    use plexspaces_service_traits::StaleObservation;
    let observed = StaleObservation {
        last_heartbeat_secs: Some(100),
        slot: 4,
    };

    assert!(
        !failure_already_recorded(&stale_item(Some(100), None), &observed),
        "no slot yet"
    );
    assert!(
        !failure_already_recorded(&stale_item(Some(100), Some(3)), &observed),
        "earlier slot"
    );
    assert!(
        failure_already_recorded(&stale_item(Some(100), Some(4)), &observed),
        "same slot"
    );
    assert!(
        failure_already_recorded(&stale_item(Some(100), Some(5)), &observed),
        "later slot"
    );
    assert!(
        failure_already_recorded(&stale_item(Some(130), None), &observed),
        "new heartbeat"
    );
    assert!(
        failure_already_recorded(&stale_item(None, None), &observed),
        "heartbeat vanished"
    );

    let none_observed = StaleObservation {
        last_heartbeat_secs: None,
        slot: 1,
    };
    assert!(!failure_already_recorded(
        &stale_item(None, None),
        &none_observed
    ));
    assert!(failure_already_recorded(
        &stale_item(Some(1), None),
        &none_observed
    ));
}

#[test]
fn the_failure_condition_guards_heartbeat_and_slot_only_for_a_stale_observation() {
    use super::write::failure_expressions;
    use plexspaces_service_traits::StaleObservation;

    let (update, condition) = failure_expressions(None);
    assert!(!update.contains("failure_slot") && !condition.contains("failure_slot"));

    let (update, condition) = failure_expressions(Some(&StaleObservation {
        last_heartbeat_secs: Some(1),
        slot: 2,
    }));
    assert!(update.ends_with(", failure_slot = :slot"));
    assert!(
        condition.contains("failure_slot < :slot")
            && condition.ends_with("last_heartbeat = :obs_hb")
    );

    let (_, condition) = failure_expressions(Some(&StaleObservation {
        last_heartbeat_secs: None,
        slot: 2,
    }));
    assert!(condition.ends_with("attribute_not_exists(last_heartbeat)"));
}
