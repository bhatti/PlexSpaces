// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Multi-node monitor / demonitor: `Node::monitor` / `Node::demonitor` with a peer
// registered in `NodeRegistry` (same path production uses for remote RPC).

use plexspaces_test_utils::test_db::TestDb;
use std::sync::Arc;

use plexspaces_actor::{
    ActorRegistry, ExitReason, RequestContext, RequestContextExt, ServiceLocator,
};
use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::actor::v1::actor_service_server::ActorServiceServer;
use plexspaces_proto::node::v1::NodeRegistration;
use plexspaces_services::actor_service::ActorServiceImpl;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;

use super::test_helpers::{
    helper_ctx, register_actor_for_tenant, test_runtime_actor_id, wait_for_down, HANG_GUARD,
};

/// Start `ActorService` for `node` on an ephemeral port; returns `host:port` (no scheme).
/// Polls with TCP connect until the server is actually accepting connections.
async fn start_actor_grpc_server(node: Arc<plexspaces_node::Node>) -> String {
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let service = ActorServiceImpl::new(node.service_locator(), node.id().as_str().to_string());

    let listener = TcpListener::bind(addr).await.unwrap();
    let bound_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        Server::builder()
            .add_service(ActorServiceServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .expect("ActorService test server failed");
    });

    assert!(
        plexspaces_test_utils::net::wait_until_listening(bound_addr, HANG_GUARD).await,
        "ActorService server on {bound_addr} never listened"
    );

    bound_addr.to_string()
}

#[tokio::test]
async fn test_remote_monitor_then_demonitor_clears_registry_on_worker_node() {
    let test_db = TestDb::new();
    let node1 = Arc::new(
        NodeBuilder::new("demonitor-node1")
            .with_shared_db_connection_string(test_db.url())
            .with_auth_disabled()
            .build()
            .await,
    );
    let node2 = Arc::new(
        NodeBuilder::new("demonitor-node2")
            .with_shared_db_connection_string(test_db.url())
            .with_auth_disabled()
            .build()
            .await,
    );

    let node2_listen = start_actor_grpc_server(node2.clone()).await;

    let worker_id = test_runtime_actor_id("remote-w", "demonitor-node2");
    let sup_id = test_runtime_actor_id("remote-s", "demonitor-node1");

    let (sup_mailbox_inner, _rx) = Mailbox::new(
        MailboxConfig::default(),
        sup_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let sup_mailbox = Arc::new(sup_mailbox_inner);
    register_actor_for_tenant(&node1, "default", &sup_id, sup_mailbox).await;

    let (worker_mailbox_inner, _rx) = Mailbox::new(
        MailboxConfig::default(),
        worker_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let worker_mailbox = Arc::new(worker_mailbox_inner);
    register_actor_for_tenant(&node2, "default", &worker_id, worker_mailbox).await;

    let ctx = node1
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let node_registry = node1
        .service_locator()
        .get_node_registry()
        .await
        .expect("NodeRegistry should be available for remote monitor/demonitor");
    node_registry
        .register_node(
            &ctx,
            NodeRegistration {
                node_id: "demonitor-node2".to_string(),
                node_address: format!("http://{}", node2_listen),
                ..Default::default()
            },
        )
        .await
        .expect("register peer demonitor-node2");

    let reg2: Arc<ActorRegistry> = node2
        .service_locator()
        .actor_registry()
        .await
        .expect("demonitor-node2 ActorRegistry");
    assert!(
        reg2.actor_monitor()
            .get_monitors(&helper_ctx(&worker_id), &worker_id)
            .await
            .is_empty(),
        "precondition: no monitors on worker"
    );

    let monitor_ref = node1
        .monitor(&helper_ctx(&worker_id), &worker_id, &sup_id)
        .await
        .expect("remote MonitorActor RPC");

    assert_eq!(
        reg2.actor_monitor()
            .get_monitors(&helper_ctx(&worker_id), &worker_id)
            .await
            .len(),
        1,
        "monitor entry should exist on the node hosting the worker"
    );

    node1
        .demonitor(&helper_ctx(&worker_id), &worker_id, &sup_id, &monitor_ref)
        .await
        .expect("remote DemonitorActor RPC");

    assert!(
        reg2.actor_monitor()
            .get_monitors(&helper_ctx(&worker_id), &worker_id)
            .await
            .is_empty(),
        "demonitor should remove the monitor on the remote registry"
    );
}

#[tokio::test]
async fn test_cross_node_link_registers_on_both_actor_registries() {
    let test_db = TestDb::new();
    let node1 = Arc::new(
        NodeBuilder::new("link-node1")
            .with_shared_db_connection_string(test_db.url())
            .with_auth_disabled()
            .build()
            .await,
    );
    let node2 = Arc::new(
        NodeBuilder::new("link-node2")
            .with_shared_db_connection_string(test_db.url())
            .with_auth_disabled()
            .build()
            .await,
    );

    let node1_listen = start_actor_grpc_server(node1.clone()).await;
    let node2_listen = start_actor_grpc_server(node2.clone()).await;

    let a_id = test_runtime_actor_id("link-a", "link-node1");
    let b_id = test_runtime_actor_id("link-b", "link-node2");

    let (ma_inner, _rx) = Mailbox::new(
        MailboxConfig::default(),
        a_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let ma = Arc::new(ma_inner);
    let (mb_inner, _rx) = Mailbox::new(
        MailboxConfig::default(),
        b_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mb = Arc::new(mb_inner);
    register_actor_for_tenant(&node1, "default", &a_id, ma).await;
    register_actor_for_tenant(&node2, "default", &b_id, mb).await;

    let ctx_sys = node1
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let nr1 = node1
        .service_locator()
        .get_node_registry()
        .await
        .expect("node1 NodeRegistry");
    nr1.register_node(
        &ctx_sys,
        NodeRegistration {
            node_id: "link-node1".to_string(),
            node_address: format!("http://{}", node1_listen),
            ..Default::default()
        },
    )
    .await
    .expect("register link-node1 on link-node1");
    nr1.register_node(
        &ctx_sys,
        NodeRegistration {
            node_id: "link-node2".to_string(),
            node_address: format!("http://{}", node2_listen),
            ..Default::default()
        },
    )
    .await
    .expect("register link-node2 on link-node1");

    let ctx_sys2 = node2
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let nr2 = node2
        .service_locator()
        .get_node_registry()
        .await
        .expect("link-node2 NodeRegistry");
    nr2.register_node(
        &ctx_sys2,
        NodeRegistration {
            node_id: "link-node1".to_string(),
            node_address: format!("http://{}", node1_listen),
            ..Default::default()
        },
    )
    .await
    .expect("register link-node1 on link-node2");
    nr2.register_node(
        &ctx_sys2,
        NodeRegistration {
            node_id: "link-node2".to_string(),
            node_address: format!("http://{}", node2_listen),
            ..Default::default()
        },
    )
    .await
    .expect("register link-node2 on link-node2");

    let ctx = RequestContext::new_without_auth("default".to_string(), "default".to_string());
    node1
        .link(&ctx, &a_id, &b_id)
        .await
        .expect("cross-node link");

    let reg1: Arc<ActorRegistry> = node1.service_locator().actor_registry().await.unwrap();
    let reg2: Arc<ActorRegistry> = node2.service_locator().actor_registry().await.unwrap();

    let links_a = reg1.get_links(&ctx, &a_id).await;
    assert!(
        links_a.contains(&b_id),
        "node1 registry should record link from A to B: {:?}",
        links_a
    );
    let links_b = reg2.get_links(&ctx, &b_id).await;
    assert!(
        links_b.contains(&a_id),
        "node2 registry should record link from B to A: {:?}",
        links_b
    );
}

/// Remote monitor: when the **worker node** runs `handle_actor_termination` for the worker,
/// the supervisor on the **other node** receives a `__DOWN__` in its mailbox (via registry `tell`
/// routing to the supervisor's canonical `ActorId`).
#[tokio::test]
async fn test_remote_monitor_down_delivered_to_supervisor_mailbox() {
    let test_db = TestDb::new();
    let node1 = Arc::new(
        NodeBuilder::new("down-node1")
            .with_shared_db_connection_string(test_db.url())
            .with_auth_disabled()
            .build()
            .await,
    );
    let node2 = Arc::new(
        NodeBuilder::new("down-node2")
            .with_shared_db_connection_string(test_db.url())
            .with_auth_disabled()
            .build()
            .await,
    );

    let node1_listen = start_actor_grpc_server(node1.clone()).await;
    let node2_listen = start_actor_grpc_server(node2.clone()).await;

    let worker_id = test_runtime_actor_id("down-worker", "down-node2");
    let supervisor_id = test_runtime_actor_id("down-supervisor", "down-node1");

    let (supervisor_mailbox_inner, mut supervisor_rx) = Mailbox::new(
        MailboxConfig::default(),
        supervisor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let supervisor_mailbox = Arc::new(supervisor_mailbox_inner);
    register_actor_for_tenant(
        &node1,
        "default",
        &supervisor_id,
        supervisor_mailbox.clone(),
    )
    .await;

    let (worker_mailbox_inner, _rx) = Mailbox::new(
        MailboxConfig::default(),
        worker_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let worker_mailbox = Arc::new(worker_mailbox_inner);
    register_actor_for_tenant(&node2, "default", &worker_id, worker_mailbox.clone()).await;

    let ctx1 = node1
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let nr1 = node1
        .service_locator()
        .get_node_registry()
        .await
        .expect("down-node1 NodeRegistry");
    for reg in [
        NodeRegistration {
            node_id: "down-node1".to_string(),
            node_address: format!("http://{}", node1_listen),
            ..Default::default()
        },
        NodeRegistration {
            node_id: "down-node2".to_string(),
            node_address: format!("http://{}", node2_listen),
            ..Default::default()
        },
    ] {
        nr1.register_node(&ctx1, reg)
            .await
            .expect("down-node1 nr register");
    }

    let ctx2 = node2
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let nr2 = node2
        .service_locator()
        .get_node_registry()
        .await
        .expect("down-node2 NodeRegistry");
    for reg in [
        NodeRegistration {
            node_id: "down-node1".to_string(),
            node_address: format!("http://{}", node1_listen),
            ..Default::default()
        },
        NodeRegistration {
            node_id: "down-node2".to_string(),
            node_address: format!("http://{}", node2_listen),
            ..Default::default()
        },
    ] {
        nr2.register_node(&ctx2, reg)
            .await
            .expect("down-node2 nr register");
    }

    node1
        .monitor(&helper_ctx(&worker_id), &worker_id, &supervisor_id)
        .await
        .expect("establish remote monitor on node2");

    let reg2: Arc<ActorRegistry> = node2.service_locator().actor_registry().await.unwrap();
    assert_eq!(
        reg2.actor_monitor()
            .get_monitors(&helper_ctx(&worker_id), &worker_id)
            .await
            .len(),
        1
    );

    reg2.handle_actor_termination(&helper_ctx(&worker_id), &worker_id, ExitReason::Normal)
        .await;

    let down = wait_for_down(&mut supervisor_rx)
        .await
        .expect("supervisor on node1 should receive __DOWN__ after remote worker termination");
    assert!(
        down.message_type == "__DOWN__"
            || down.headers.get("type").map_or(false, |v| v == "__DOWN__"),
        "expected __DOWN__ message, got type {:?}",
        down.message_type
    );
}
