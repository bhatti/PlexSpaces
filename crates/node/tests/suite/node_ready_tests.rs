// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Real `Node::start`: `Node::wait_ready` resolves when the listener serves, errors when startup
// fails, and a shutdown that comes before `start` keeps the node from ever serving.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_node::{Node, NodeBuilder, NodeError};
use plexspaces_proto::node::v1::SecurityConfig;
use plexspaces_test_utils::net::reserve_free_port;
use plexspaces_test_utils::test_db::TestDb;
use plexspaces_test_utils::wait::HANG_GUARD;

/// A node on `listen_addr` with authentication off, not started.
async fn unstarted_node(name: &str, listen_addr: String, db: &TestDb) -> Arc<Node> {
    let node = Arc::new(
        NodeBuilder::new(name)
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(listen_addr)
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
    node
}

fn spawn_start(node: &Arc<Node>) -> tokio::task::JoinHandle<Result<(), NodeError>> {
    let node = node.clone();
    tokio::spawn(async move { node.start().await })
}

#[tokio::test]
async fn wait_ready_resolves_when_the_listener_serves_and_the_shutdown_ends_start() {
    let db = TestDb::new();
    let port = reserve_free_port();
    let node = unstarted_node("ready-serving", format!("127.0.0.1:{port}"), &db).await;
    let start = spawn_start(&node);

    tokio::time::timeout(HANG_GUARD, node.wait_ready())
        .await
        .expect("the node must become ready")
        .expect("the node starts");

    // Ready means bound: the connection is accepted by the kernel at once.
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("the listener is bound");

    node.shutdown(Duration::from_secs(30))
        .await
        .expect("the node shuts down");
    let ended = tokio::time::timeout(HANG_GUARD, start)
        .await
        .unwrap()
        .unwrap();
    assert!(ended.is_ok(), "{ended:?}");
}

#[tokio::test]
async fn wait_ready_errors_when_startup_fails() {
    let db = TestDb::new();
    // The port is taken by another listener for the whole test, so binding fails.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let node = unstarted_node("ready-failing", format!("127.0.0.1:{port}"), &db).await;
    let start = spawn_start(&node);

    let waited = tokio::time::timeout(HANG_GUARD, node.wait_ready())
        .await
        .expect("must not hang");

    match waited {
        Err(NodeError::NotReady(reason)) => assert!(reason.contains("startup failed"), "{reason}"),
        other => panic!("expected NotReady, got {other:?}"),
    }
    let ended = tokio::time::timeout(HANG_GUARD, start)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(ended, Err(NodeError::NetworkError(_))),
        "{ended:?}"
    );
    drop(taken);
}

#[tokio::test]
async fn a_shutdown_before_start_means_the_node_never_serves() {
    let db = TestDb::new();
    let port = reserve_free_port();
    let node = unstarted_node("ready-shutdown-first", format!("127.0.0.1:{port}"), &db).await;
    node.shutdown(Duration::from_secs(30))
        .await
        .expect("the node shuts down");

    let ended = tokio::time::timeout(HANG_GUARD, node.clone().start())
        .await
        .expect("start must return");

    assert!(ended.is_ok(), "{ended:?}");
    assert!(matches!(
        node.wait_ready().await,
        Err(NodeError::NotReady(_))
    ));
    let connect = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
    assert_eq!(
        connect
            .expect_err("the node never bound the listener")
            .kind(),
        std::io::ErrorKind::ConnectionRefused
    );
}
