// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

// Integration tests for LockFacet with real actors.
// Tests verify that LockFacet intercepts lock operations and uses the LockManager
// from the node's ServiceLocator.

use super::test_helpers::{build_facet_test_node, json_message, spawn_facet_actor};
use plexspaces_actor::{
    create_facet_from_proto, ActorRef, RequestContext, RequestContextExt, ServiceLocator,
};
use plexspaces_facet::capabilities::locks::LockFacet;
use plexspaces_node::Node;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

const ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn test_ctx() -> RequestContext {
    RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string())
}

async fn spawn_lock_actor(node: &Node, ctx: &RequestContext, prefix: &str) -> (ActorRef, String) {
    let lock_manager = node
        .service_locator()
        .get_lock_manager()
        .await
        .expect("LockManager should be registered");
    let lock_facet = LockFacet::new(lock_manager, json!({}), 50);
    let name = format!("{prefix}-{}", ulid::Ulid::new());
    let (actor_ref, actor_id) = spawn_facet_actor(
        node,
        ctx,
        &name,
        vec![Box::new(lock_facet) as Box<dyn plexspaces_facet::Facet>],
    )
    .await;
    (actor_ref, actor_id.to_string())
}

fn acquire_msg(
    lock_key: &str,
    holder_id: &str,
    message_type: &str,
) -> plexspaces_channel::mailbox::Message {
    json_message(
        &json!({
            "lock_key": lock_key,
            "holder_id": holder_id,
            "lease_duration_secs": 30
        }),
        message_type,
    )
}

async fn ask_json(
    actor_ref: &ActorRef,
    ctx: &RequestContext,
    msg: plexspaces_channel::mailbox::Message,
) -> serde_json::Value {
    let reply = actor_ref
        .ask(ctx, msg, ASK_TIMEOUT)
        .await
        .expect("ask should succeed");
    serde_json::from_slice(&reply.payload).expect("reply should be JSON")
}

#[derive(Clone, Copy)]
enum LockFacetCase {
    AcquireRelease,
    TryAcquire,
    GetLock,
    FromProto,
}

async fn run_lock_facet_case(node: &Arc<Node>, case: LockFacetCase, run_id: &str) {
    let ctx = test_ctx();

    match case {
        LockFacetCase::AcquireRelease => {
            let lock_key = format!("tbl-{run_id}-ar");
            let (actor_ref, holder) = spawn_lock_actor(node, &ctx, "lock-tbl-ar").await;

            let lock_json = ask_json(
                &actor_ref,
                &ctx,
                acquire_msg(&lock_key, &holder, "acquire_lock"),
            )
            .await;
            assert_eq!(lock_json["lock_key"], lock_key);
            assert_eq!(lock_json["holder_id"], holder);
            assert!(!lock_json["version"].as_str().unwrap().is_empty());

            let lock_json2 = ask_json(
                &actor_ref,
                &ctx,
                acquire_msg(&lock_key, &holder, "acquire_lock"),
            )
            .await;
            let version = lock_json2["version"].as_str().unwrap();

            let response = ask_json(
                &actor_ref,
                &ctx,
                json_message(
                    &json!({
                        "lock_key": lock_key,
                        "holder_id": holder,
                        "version": version,
                        "delete_lock": false
                    }),
                    "release_lock",
                ),
            )
            .await;
            assert_eq!(response["status"], "ok");
        }
        LockFacetCase::TryAcquire => {
            let lock_key = format!("tbl-{run_id}-try");
            let (actor_ref1, holder1) = spawn_lock_actor(node, &ctx, "lock-tbl-1").await;
            ask_json(
                &actor_ref1,
                &ctx,
                acquire_msg(&lock_key, &holder1, "acquire_lock"),
            )
            .await;

            let (actor_ref2, holder2) = spawn_lock_actor(node, &ctx, "lock-tbl-2").await;
            let response = ask_json(
                &actor_ref2,
                &ctx,
                acquire_msg(&lock_key, &holder2, "try_acquire_lock"),
            )
            .await;
            assert_eq!(response["acquired"], false);
        }
        LockFacetCase::GetLock => {
            let lock_key = format!("tbl-{run_id}-get");
            let (actor_ref, holder) = spawn_lock_actor(node, &ctx, "lock-tbl-get").await;

            let response =
                ask_json(&actor_ref, &ctx, json_message(&json!(lock_key), "get_lock")).await;
            assert_eq!(response["found"], false);

            ask_json(
                &actor_ref,
                &ctx,
                acquire_msg(&lock_key, &holder, "acquire_lock"),
            )
            .await;

            let lock_json =
                ask_json(&actor_ref, &ctx, json_message(&json!(lock_key), "get_lock")).await;
            assert_eq!(lock_json["lock_key"], lock_key);
            assert_eq!(lock_json["holder_id"], holder);
        }
        LockFacetCase::FromProto => {
            node.initialize_services()
                .await
                .expect("Failed to initialize services");

            let facet_registry = node
                .service_locator()
                .get_facet_registry()
                .await
                .expect("FacetRegistry should be registered")
                .inner_clone();
            let registered_types = facet_registry.list_types();
            assert!(
                registered_types.contains(&"locks".to_string()),
                "LockFacetFactory should be registered. Found types: {:?}",
                registered_types
            );

            use plexspaces_proto::common::v1::Facet as ProtoFacet;
            let proto_facet = ProtoFacet {
                r#type: "locks".to_string(),
                config: HashMap::new(),
                priority: 50,
                state: HashMap::new(),
                metadata: None,
            };
            let lock_facet = create_facet_from_proto(&proto_facet, &facet_registry)
                .await
                .expect("Failed to create LockFacet from proto");
            assert_eq!(lock_facet.facet_type(), "locks");

            let lock_key = format!("tbl-{run_id}-proto");
            let name = format!("lock-tbl-proto-{}", ulid::Ulid::new());
            let (actor_ref, actor_id) =
                spawn_facet_actor(node, &ctx, &name, vec![lock_facet]).await;
            let holder = actor_id.to_string();

            let lock_json = ask_json(
                &actor_ref,
                &ctx,
                acquire_msg(&lock_key, &holder, "acquire_lock"),
            )
            .await;
            assert_eq!(lock_json["lock_key"], lock_key);
            assert_eq!(lock_json["holder_id"], holder);
            assert!(!lock_json["version"].as_str().unwrap().is_empty());
        }
    }
}

/// Single node; table-driven cases with unique lock keys and actors per iteration.
#[tokio::test]
async fn lock_facet_integration_table() {
    let node = build_facet_test_node("test-node-locks").await;
    for case in [
        LockFacetCase::AcquireRelease,
        LockFacetCase::TryAcquire,
        LockFacetCase::GetLock,
        LockFacetCase::FromProto,
    ] {
        let run_id = ulid::Ulid::new().to_string();
        run_lock_facet_case(&node, case, &run_id).await;
    }
}
