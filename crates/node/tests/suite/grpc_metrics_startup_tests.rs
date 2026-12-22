// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// A started node records the `grpc_server_*` series of the gRPC calls it serves.

use std::sync::Arc;

use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::node::v1::SecurityConfig;
use plexspaces_test_utils::net::reserve_free_port;
use plexspaces_test_utils::test_db::TestDb;

use super::test_helpers::start_node_until_listening;

/// The standard health check: served on every node, no authentication needed, a unary call.
const HEALTH_CHECK: &str = "/grpc.health.v1.Health/Check";

#[tokio::test]
async fn a_served_grpc_call_is_counted_by_service_method_and_code() {
    // A thread-local recorder: the test runtime is single-threaded, so the node's server tasks
    // record into it.
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _installed = metrics::set_default_local_recorder(&recorder);

    let db = TestDb::new();
    let port = reserve_free_port();
    let node = Arc::new(
        NodeBuilder::new("grpc-metrics")
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .build()
            .await,
    );
    super::test_helpers::set_node_security(
        &node,
        SecurityConfig {
            disable_auth: true,
            ..Default::default()
        },
    )
    .await;
    let _running = start_node_until_listening(node.clone())
        .await
        .expect("the node starts");

    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let response = h2
        .post(format!("http://127.0.0.1:{port}{HEALTH_CHECK}"))
        .header("content-type", "application/grpc")
        // An empty message frame: the health service answers it.
        .body(vec![0u8; 5])
        .send()
        .await
        .unwrap();
    response.bytes().await.unwrap();

    let handled: u64 = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, _, _, _)| key.key().name() == "grpc_server_handled_total")
        .filter(|(key, _, _, _)| {
            let has = |k: &str, v: &str| key.key().labels().any(|l| l.key() == k && l.value() == v);
            has("grpc_service", "Health") && has("grpc_method", "Check") && has("grpc_code", "0")
        })
        .map(|(_, _, _, value)| match value {
            DebugValue::Counter(n) => n,
            _ => 0,
        })
        .sum();
    assert_eq!(handled, 1, "one handled health check with code 0");
}
