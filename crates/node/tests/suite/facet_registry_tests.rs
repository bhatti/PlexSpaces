// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

// Integration tests for RegistryFacet with real actors.
// Tests verify that RegistryFacet intercepts registry operations and uses the
// ObjectRegistry from the node's ServiceLocator.

use super::test_helpers::{build_facet_test_node, json_message, spawn_facet_actor};
use plexspaces_actor::{ActorRef, RequestContext, RequestContextExt, ServiceLocator};
use plexspaces_actor::RegistryFacetFactory;
use plexspaces_facet::FacetFactory;
use plexspaces_node::Node;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;

const ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Spawn a GenServer with [`RegistryFacet`] backed by this node's object registry.
async fn spawn_registry_facet_actor(node: &Arc<Node>) -> ActorRef {
    let object_registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("ObjectRegistry should be registered");

    let registry_facet = RegistryFacetFactory::new(object_registry, false)
        .create(json!({ "priority": 50 }))
        .await
        .expect("registry facet");

    let ctx = RequestContext::new_without_auth(
        "test-tenant".to_string(),
        "test-namespace".to_string(),
    );
    let name = format!("reg-tbl-{}", ulid::Ulid::new());
    let (actor_ref, _) = spawn_facet_actor(
        node,
        &ctx,
        &name,
        vec![registry_facet],
    )
    .await;
    actor_ref
}

#[derive(Clone, Copy, Debug)]
enum RegistryFacetCase {
    RegisterLookup,
    Unregister,
    DiscoverThree,
}

const REGISTRY_FACET_CASES: &[RegistryFacetCase] = &[
    RegistryFacetCase::RegisterLookup,
    RegistryFacetCase::Unregister,
    RegistryFacetCase::DiscoverThree,
];

async fn run_registry_facet_case(node: &Arc<Node>, case: RegistryFacetCase, case_ulid: &str) {
    let actor_ref = spawn_registry_facet_actor(node).await;
    let ctx = RequestContext::new_without_auth(
        "test-tenant".to_string(),
        "test-namespace".to_string(),
    );

    match case {
        RegistryFacetCase::RegisterLookup => {
            let object_id = format!("tbl-{case_ulid}-lookup");
            let grpc_address = format!("http://tbl-{case_ulid}-lookup:50051");

            let register_msg = json_message(
                &json!({
                    "object_id": object_id,
                    "object_type": "Service",
                    "grpc_address": grpc_address,
                    "metadata": {"version": "1.0.0"}
                }),
                "register_object",
            );
            let reply = actor_ref
                .ask(&ctx, register_msg, ASK_TIMEOUT)
                .await
                .unwrap_or_else(|e| panic!("case={case:?} register: {e}"));
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("parse register reply");
            assert_eq!(response["status"], "ok", "case={case:?}");

            let lookup_msg = json_message(
                &json!({
                    "object_id": object_id,
                    "object_type": "Service"
                }),
                "lookup_object",
            );
            let reply = actor_ref
                .ask(&ctx, lookup_msg, ASK_TIMEOUT)
                .await
                .unwrap_or_else(|e| panic!("case={case:?} lookup: {e}"));
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("parse lookup reply");
            assert_eq!(response["object_id"], object_id, "case={case:?}");
            assert_eq!(response["grpc_address"], grpc_address, "case={case:?}");
        }
        RegistryFacetCase::Unregister => {
            let object_id = format!("tbl-{case_ulid}-unreg");
            let grpc_address = format!("http://tbl-{case_ulid}-unreg:50051");

            let register_msg = json_message(
                &json!({
                    "object_id": object_id,
                    "object_type": "Service",
                    "grpc_address": grpc_address
                }),
                "register_object",
            );
            actor_ref
                .ask(&ctx, register_msg, ASK_TIMEOUT)
                .await
                .unwrap_or_else(|e| panic!("case={case:?} register: {e}"));

            let unregister_msg = json_message(
                &json!({
                    "object_id": object_id,
                    "object_type": "Service"
                }),
                "unregister_object",
            );
            let reply = actor_ref
                .ask(&ctx, unregister_msg, ASK_TIMEOUT)
                .await
                .unwrap_or_else(|e| panic!("case={case:?} unregister: {e}"));
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("parse unregister reply");
            assert_eq!(response["status"], "ok", "case={case:?}");

            let lookup_msg = json_message(
                &json!({
                    "object_id": object_id,
                    "object_type": "Service"
                }),
                "lookup_object",
            );
            let reply = actor_ref
                .ask(&ctx, lookup_msg, ASK_TIMEOUT)
                .await
                .unwrap_or_else(|e| panic!("case={case:?} lookup after unregister: {e}"));
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("parse lookup reply");
            assert!(
                response.get("found").is_none() || response["found"] == false,
                "case={case:?} expected not found, got {response}"
            );
        }
        RegistryFacetCase::DiscoverThree => {
            let prefix = format!("tbl-{case_ulid}-disc-");
            let mut expected: Vec<String> = Vec::new();
            for i in 1..=3 {
                let object_id = format!("{prefix}{i}");
                expected.push(object_id.clone());
                let register_msg = json_message(
                    &json!({
                        "object_id": object_id,
                        "object_type": "Service",
                        "grpc_address": format!("http://tbl-{case_ulid}-disc-{i}:50051")
                    }),
                    "register_object",
                );
                actor_ref
                    .ask(&ctx, register_msg, ASK_TIMEOUT)
                    .await
                    .unwrap_or_else(|e| panic!("case={case:?} register {object_id}: {e}"));
            }

            let discover_msg = json_message(
                &json!({
                    "object_type": "Service",
                    "offset": 0,
                    "limit": 50
                }),
                "discover_objects",
            );
            let reply = actor_ref
                .ask(&ctx, discover_msg, ASK_TIMEOUT)
                .await
                .unwrap_or_else(|e| panic!("case={case:?} discover: {e}"));
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("parse discover reply");
            let objects: Vec<serde_json::Value> =
                serde_json::from_value(response["objects"].clone()).expect("parse objects array");

            let matching: Vec<&serde_json::Value> = objects
                .iter()
                .filter(|o| {
                    o["object_id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with(&prefix))
                })
                .collect();
            assert_eq!(
                matching.len(),
                3,
                "case={case:?} want 3 objects under prefix {prefix}, got {} total services",
                objects.len()
            );
            let found: HashSet<String> = matching
                .iter()
                .filter_map(|o| o["object_id"].as_str().map(String::from))
                .collect();
            for id in &expected {
                assert!(
                    found.contains(id),
                    "case={case:?} missing {id}, found={found:?}"
                );
            }
        }
    }
}

/// Rust [`RegistryFacet`] scenarios on one node (table-driven; cheap to add rows).
///
/// Each row gets a fresh ULID prefix for `object_id`s and a dedicated actor so cases stay
/// independent.
#[tokio::test]
async fn registry_facet_rust_object_registry_table() {
    let node = build_facet_test_node("test-node-registry").await;
    for case in REGISTRY_FACET_CASES {
        let case_ulid = ulid::Ulid::new().to_string();
        run_registry_facet_case(&node, *case, &case_ulid).await;
    }
}
