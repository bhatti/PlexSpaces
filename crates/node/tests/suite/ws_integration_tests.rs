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

//! Integration tests for WebSocket transport.
//!
//! # Coverage
//! - Auth: valid tenant header accepted; auth-disabled skips JWT check
//! - Registration handshake: WsNodeRegister → WsNodeRegisterAck
//! - WsRegistry: session appears in `session_count()` and `list_thin_nodes()`
//! - ServiceLocator: `get_ws_registry()` returns the live registry
//! - Disconnect: session removed after close
//! - Heartbeat: WsHeartbeat → WsHeartbeatAck
//! - Tell: WsTell dispatched, no crash
//! - request_id: echoed back in AskResponse
//!
//! # Design
//! - Uses `tokio-tungstenite` to drive a raw WS connection.
//! - Port is reserved with `TcpListener::bind("127.0.0.1:0")`, then released
//!   before `NodeBuilder` is given the fixed address. This avoids port conflicts.
//! - Node is started in background via `tokio::spawn`. A TCP ready-loop waits
//!   for the port to be listening before the WebSocket is upgraded.
//! - All nodes run with auth disabled.

use super::test_helpers::EchoActor;
use plexspaces_test_utils::net::reserve_free_port;
use plexspaces_test_utils::test_db::TestDb;
use plexspaces_test_utils::wait::{wait_for, wait_until, HANG_GUARD};
use std::sync::Arc;

use futures::{SinkExt, StreamExt};
use plexspaces_actor::{RequestContext, RequestContextExt, ServiceLocator};
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::node::v1::{NodeRegistration, PingRequest, SendHeartbeatRequest};
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
use prost::Message as ProstMessage;
use tokio_tungstenite::{connect_async, tungstenite::Message as TungsteniteMessage};

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Build a node on `port` with auth disabled, start it in background, and wait
/// until the port is accepting TCP connections.
async fn start_node_on_port(name: &str, port: u16) -> (TestDb, Arc<Node>) {
    let test_db = TestDb::new();
    let addr = format!("127.0.0.1:{}", port);
    let node = Arc::new(
        NodeBuilder::new(name)
            .with_shared_db_connection_string(test_db.url())
            .with_listen_addr(&addr)
            .with_auth_disabled()
            .build()
            .await,
    );

    let node_clone = node.clone();
    tokio::spawn(async move {
        let _ = node_clone.start().await;
    });

    tokio::time::timeout(HANG_GUARD, node.wait_ready())
        .await
        .unwrap_or_else(|_| panic!("Node {name} never became ready on {addr}"))
        .unwrap_or_else(|e| panic!("Node {name} failed to start on {addr}: {e}"));

    (test_db, node)
}

/// Encode a `WsFrame` to a binary tungstenite `Message`.
fn encode_ws_frame(frame: &WsFrame) -> TungsteniteMessage {
    TungsteniteMessage::Binary(frame.encode_to_vec().into())
}

/// Decode a binary tungstenite `Message` into a `WsFrame`. Panics on failure.
fn decode_ws_message(msg: TungsteniteMessage) -> WsFrame {
    match msg {
        TungsteniteMessage::Binary(b) => WsFrame::decode(b.as_ref()).expect("decode WsFrame"),
        other => panic!("Expected binary WS frame, got {:?}", other),
    }
}

/// Context of the session a test opens with auth off and no tenant header: a context owns only
/// the thin nodes of its own tenant, which is the no-auth default.
fn session_ctx(namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(
        plexspaces_common::NO_AUTH_TENANT_ID.to_string(),
        namespace.to_string(),
    )
}

/// Open a WS connection and perform the node-register handshake.
/// Returns `(write_half, read_half, assigned_node_id)`.
async fn connect_and_register(
    port: u16,
    client_node_id: &str,
) -> (
    impl SinkExt<TungsteniteMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    impl StreamExt<Item = Result<TungsteniteMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
    String,
) {
    let url = format!("ws://127.0.0.1:{}/ws", port);
    let (ws_stream, _) = connect_async(&url)
        .await
        .unwrap_or_else(|e| panic!("WS connect to {} failed: {}", url, e));

    let (mut write, mut read) = ws_stream.split();

    // Send NodeRegister handshake.
    let reg_frame = WsFrame {
        request_id: "handshake-1".to_string(),
        payload: Some(ws_frame::Payload::NodeRegister(NodeRegistration {
            node_id: client_node_id.to_string(),
            node_address: String::new(),
            capabilities: std::collections::HashMap::new(),
            ..Default::default()
        })),
    };
    write
        .send(encode_ws_frame(&reg_frame))
        .await
        .expect("send NodeRegister");

    // Receive ack.
    let ack_msg = read
        .next()
        .await
        .expect("expected ack")
        .expect("ack recv error");
    let ack = decode_ws_message(ack_msg);

    // Verify request_id is echoed back in the outer WsFrame envelope.
    assert_eq!(ack.request_id, "handshake-1", "ack must echo request_id");

    let assigned_node_id = match ack.payload {
        Some(ws_frame::Payload::NodeRegisterAck(a)) => {
            assert!(a.success, "NodeRegisterAck.success must be true");
            // Auth is off and the upgrade names no tenant, so the tenant is the no-auth default.
            let prefix = "thin:default:";
            assert!(
                a.assigned_node_id.starts_with(prefix),
                "assigned id '{}' must start with '{prefix}'",
                a.assigned_node_id
            );
            if !client_node_id.is_empty() {
                assert_eq!(a.assigned_node_id, format!("{prefix}{client_node_id}"));
            }
            a.assigned_node_id
        }
        other => panic!("Expected NodeRegisterAck, got {:?}", other),
    };

    (write, read, assigned_node_id)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

/// Auth disabled: upgrade with no auth headers should succeed.
#[tokio::test]
async fn test_ws_upgrade_auth_disabled() {
    let port = reserve_free_port();
    let (_db, _node) = start_node_on_port("ws-auth-disabled", port).await;

    let url = format!("ws://127.0.0.1:{}/ws", port);
    let result = connect_async(&url).await;
    assert!(
        result.is_ok(),
        "WS upgrade should succeed with auth disabled"
    );
}

/// After upgrading and sending the register frame, the server sends back a
/// `NodeRegisterAck` with `success=true` and the client's node_id.
#[tokio::test]
async fn test_ws_registration_handshake() {
    let port = reserve_free_port();
    let (_db, _node) = start_node_on_port("ws-reg-handshake", port).await;

    let (_write, _read, assigned_id) = connect_and_register(port, "thin-client-1").await;
    assert_eq!(assigned_id, "thin:default:thin-client-1");
}

/// If the client sends an empty node_id, the server assigns a ULID and returns it.
#[tokio::test]
async fn test_ws_server_assigns_node_id_when_empty() {
    let port = reserve_free_port();
    let (_db, _node) = start_node_on_port("ws-auto-id", port).await;

    let (_write, _read, assigned_id) = connect_and_register(port, "").await;
    assert!(
        !assigned_id.is_empty(),
        "Server must assign a non-empty node_id"
    );
    // The suggested name is a server-generated ULID (26 chars) behind the thin-node prefix.
    assert_eq!(
        assigned_id.len(),
        "thin:default:".len() + 26,
        "Server-assigned ID must be the thin prefix plus a 26-char ULID"
    );
}

/// After registration, the session appears in `WsRegistry` via `get_ws_registry()`.
#[tokio::test]
async fn test_ws_registry_accessible_via_service_locator() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-sl-registry", port).await;

    let (_write, _read, _) = connect_and_register(port, "thin-client-sl").await;

    // Register-before-ack: WsRegistry is already updated when connect_and_register returns.
    let ws_reg = node
        .service_locator()
        .get_ws_registry()
        .await
        .expect("WsRegistry must be registered in ServiceLocator after start()");

    let count = ws_reg.session_count().await;
    assert_eq!(count, 1, "Expected 1 active WS session");
}

/// Registered sessions appear in `list_thin_nodes()`.
#[tokio::test]
async fn test_ws_registry_list_thin_nodes() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-thin-list", port).await;

    let (_write, _read, _) = connect_and_register(port, "thin-node-list-1").await;

    let ws_reg = node
        .service_locator()
        .get_ws_registry()
        .await
        .expect("WsRegistry");

    let thin = ws_reg.list_thin_nodes().await;
    assert!(
        thin.contains(&"thin:default:thin-node-list-1".to_string()),
        "thin:default:thin-node-list-1 must appear in list_thin_nodes(); got {:?}",
        thin
    );
}

/// After closing the WS connection, the session is removed from the registry.
#[tokio::test]
async fn test_ws_session_removed_on_disconnect() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-disconnect", port).await;

    let (mut write, _read, _) = connect_and_register(port, "thin-disc-1").await;

    // Register-before-ack: session is already in registry when connect_and_register returns.
    let ws_reg = node
        .service_locator()
        .get_ws_registry()
        .await
        .expect("WsRegistry");
    assert_eq!(ws_reg.session_count().await, 1);

    // Close the connection and wait until the server detects it.
    let _ = write.close().await;
    assert!(
        wait_until(HANG_GUARD, || async { ws_reg.session_count().await == 0 }).await,
        "Session was not removed after WS close"
    );
}

/// WsHeartbeat → WsHeartbeatAck.
#[tokio::test]
async fn test_ws_heartbeat_ack() {
    let port = reserve_free_port();
    let (_db, _node) = start_node_on_port("ws-hb", port).await;

    let (mut write, mut read, _) = connect_and_register(port, "thin-hb-1").await;

    let hb_frame = WsFrame {
        request_id: "hb-req-1".to_string(),
        payload: Some(ws_frame::Payload::Heartbeat(SendHeartbeatRequest {
            request_id: "hb-req-1".to_string(),
            ..Default::default()
        })),
    };
    write
        .send(encode_ws_frame(&hb_frame))
        .await
        .expect("send heartbeat");

    let resp_msg = read
        .next()
        .await
        .expect("expected heartbeat ack")
        .expect("heartbeat ack recv error");
    let resp = decode_ws_message(resp_msg);

    match resp.payload {
        Some(ws_frame::Payload::HeartbeatAck(ack)) => {
            assert!(ack.acknowledged, "HeartbeatAck.acknowledged must be true");
        }
        other => panic!("Expected HeartbeatAck, got {:?}", other),
    }
    assert_eq!(
        resp.request_id, "hb-req-1",
        "request_id must be echoed back"
    );
}

/// `is_connected()` returns true for a connected session, false for unknown nodes.
#[tokio::test]
async fn test_ws_registry_is_connected() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-is-connected", port).await;

    let (_write, _read, _) = connect_and_register(port, "thin-conn-check").await;

    let ws_reg = node
        .service_locator()
        .get_ws_registry()
        .await
        .expect("WsRegistry");

    assert!(ws_reg.is_connected("thin:default:thin-conn-check").await);
    assert!(
        !ws_reg.is_connected("thin-conn-check").await,
        "the client's own spelling is not an id"
    );
    assert!(!ws_reg.is_connected("no-such-node").await);
}

/// Multiple simultaneous connections all appear in the registry.
#[tokio::test]
async fn test_ws_multiple_sessions() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-multi-sess", port).await;

    let (_w1, _r1, _) = connect_and_register(port, "thin-multi-1").await;
    let (_w2, _r2, _) = connect_and_register(port, "thin-multi-2").await;
    let (_w3, _r3, _) = connect_and_register(port, "thin-multi-3").await;

    // All three acks received means all three are already in WsRegistry (register-before-ack).
    let ws_reg = node
        .service_locator()
        .get_ws_registry()
        .await
        .expect("WsRegistry");

    assert_eq!(ws_reg.session_count().await, 3);

    let mut all = ws_reg.list_all_nodes().await;
    all.sort();
    assert_eq!(
        all,
        vec![
            "thin:default:thin-multi-1",
            "thin:default:thin-multi-2",
            "thin:default:thin-multi-3"
        ]
    );
}

/// A second client attempting to register with the same node_id as an existing
/// live session receives a WsError frame (code 9) and no NodeRegisterAck.
/// This prevents session takeover of in-flight asks on the first session.
#[tokio::test]
async fn test_ws_duplicate_node_id_rejected() {
    let port = reserve_free_port();
    let (_db, _node) = start_node_on_port("ws-dup-id", port).await;

    // First client registers successfully.
    let (_w1, _r1, _) = connect_and_register(port, "thin-dup-node").await;

    // Second client tries to register with the same node_id.
    let url = format!("ws://127.0.0.1:{}/ws", port);
    let (ws_stream2, _) = connect_async(&url).await.expect("second WS connect");
    let (mut write2, mut read2) = ws_stream2.split();

    let reg_frame = WsFrame {
        request_id: "dup-handshake".to_string(),
        payload: Some(ws_frame::Payload::NodeRegister(NodeRegistration {
            node_id: "thin-dup-node".to_string(),
            ..Default::default()
        })),
    };
    write2
        .send(encode_ws_frame(&reg_frame))
        .await
        .expect("send duplicate NodeRegister");

    let resp_msg = read2
        .next()
        .await
        .expect("expected error response")
        .expect("recv error");
    let resp = decode_ws_message(resp_msg);

    match resp.payload {
        Some(ws_frame::Payload::Error(err)) => {
            assert_eq!(
                err.code, 9,
                "Duplicate registration must return error code 9"
            );
            assert!(
                err.message.contains("already registered"),
                "Error message must mention 'already registered'; got: {}",
                err.message
            );
        }
        other => panic!("Expected WsError for duplicate node_id, got {:?}", other),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Thin-node lifecycle: NodeRegistry / SWIM integration
// ─────────────────────────────────────────────────────────────────────────────

/// After the WS handshake the thin node must be visible in NodeRegistry with
/// `node_role = NodeRoleThin`.
#[tokio::test]
async fn test_ws_connect_registers_in_node_registry() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-nr-register", port).await;

    let (_write, _read, node_id) = connect_and_register(port, "thin-nr-reg-1").await;

    let nr = node
        .service_locator()
        .get_node_registry()
        .await
        .expect("NodeRegistry must be available");
    let ctx = session_ctx("");

    // Registration is synchronous on the server side, so the first check normally holds; the
    // wait covers scheduling only.
    let reg = wait_for(HANG_GUARD, || async {
        nr.lookup_node(&ctx, &node_id).await.ok().flatten()
    })
    .await
    .expect("thin node must appear in NodeRegistry after WS handshake");
    assert_eq!(
        reg.node_role,
        plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32,
        "node_role must be NodeRoleThin"
    );
}

/// A NodePing frame sent over WS must receive a NodePingResponse carrying real
/// CPU and memory resource hints (non-zero available_cores on any real machine).
#[tokio::test]
async fn test_ws_node_ping_returns_resource_hints() {
    let port = reserve_free_port();
    let (_db, _node) = start_node_on_port("ws-ping-res", port).await;

    let (mut write, mut read, _) = connect_and_register(port, "thin-ping-1").await;

    let ping_frame = WsFrame {
        request_id: "ping-req-1".to_string(),
        payload: Some(ws_frame::Payload::NodePing(PingRequest {
            request_id: "ping-req-1".to_string(),
            source_node_id: "thin-ping-1".to_string(),
            sequence_number: 42,
            ..Default::default()
        })),
    };
    write
        .send(encode_ws_frame(&ping_frame))
        .await
        .expect("send NodePing");

    let resp_msg = read
        .next()
        .await
        .expect("expected NodePingResponse")
        .expect("recv error");
    let resp = decode_ws_message(resp_msg);

    match resp.payload {
        Some(ws_frame::Payload::NodePingResponse(pr)) => {
            assert_eq!(pr.sequence_number, 42, "sequence_number must be echoed");
            assert!(
                !pr.node_id.is_empty(),
                "node_id must be set in PingResponse"
            );
            let res = pr.resources.expect("resources must be populated");
            assert!(
                res.available_cores > 0,
                "available_cores must be > 0 on any real machine; got {}",
                res.available_cores
            );
            // cpu_percent and memory_available_mb may be 0 in CI but the field must be present.
            let _ = res.cpu_percent;
            let _ = res.memory_available_mb;
        }
        other => panic!("Expected NodePingResponse, got {:?}", other),
    }
}

/// A WS heartbeat must (a) return a HeartbeatAck AND (b) keep the thin node
/// visible in NodeRegistry (i.e. `lookup_node` still returns `Some` after the heartbeat).
#[tokio::test]
async fn test_ws_heartbeat_keeps_node_alive_in_registry() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-hb-alive", port).await;

    let (mut write, mut read, node_id) = connect_and_register(port, "thin-hb-alive-1").await;

    // Send a heartbeat.
    let hb_frame = WsFrame {
        request_id: "hb-alive-1".to_string(),
        payload: Some(ws_frame::Payload::Heartbeat(SendHeartbeatRequest {
            request_id: "hb-alive-1".to_string(),
            ..Default::default()
        })),
    };
    write
        .send(encode_ws_frame(&hb_frame))
        .await
        .expect("send heartbeat");

    // Drain the HeartbeatAck.
    let ack_msg = read.next().await.expect("expected ack").expect("ack recv");
    let ack = decode_ws_message(ack_msg);
    assert!(
        matches!(ack.payload, Some(ws_frame::Payload::HeartbeatAck(_))),
        "expected HeartbeatAck"
    );

    // After the heartbeat the node must still be registered.
    let nr = node
        .service_locator()
        .get_node_registry()
        .await
        .expect("NodeRegistry");
    let ctx = session_ctx("");
    let reg = nr
        .lookup_node(&ctx, &node_id)
        .await
        .expect("lookup_node must not error")
        .expect("thin node must still be in NodeRegistry after heartbeat");
    assert_eq!(
        reg.node_role,
        plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32
    );
}

/// After the WS connection is closed the thin node must be removed from
/// NodeRegistry (lookup returns None) within a short window.
#[tokio::test]
async fn test_ws_disconnect_unregisters_from_node_registry() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-nr-unreg", port).await;

    let (mut write, _read, node_id) = connect_and_register(port, "thin-nr-unreg-1").await;

    // Verify node is registered first.
    let nr = node
        .service_locator()
        .get_node_registry()
        .await
        .expect("NodeRegistry");
    let ctx = session_ctx("");
    let initial = nr
        .lookup_node(&ctx, &node_id)
        .await
        .expect("lookup_node must not error");
    assert!(
        initial.is_some(),
        "node must be registered before disconnect"
    );

    // Close the WS connection.
    let _ = write.close().await;

    // Wait until NodeRegistry stops returning the thin node.
    assert!(
        wait_until(HANG_GUARD, || async {
            nr.lookup_node(&ctx, &node_id)
                .await
                .expect("lookup_node must not error")
                .is_none()
        })
        .await,
        "Thin node '{node_id}' was not unregistered from NodeRegistry after WS close"
    );
}

/// Opens a WS connection and registers with `registration` as sent; returns the halves and the
/// id the node assigned.
async fn connect_with_registration(
    port: u16,
    registration: NodeRegistration,
) -> (
    impl SinkExt<TungsteniteMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    impl StreamExt<Item = Result<TungsteniteMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
    String,
) {
    let url = format!("ws://127.0.0.1:{}/ws", port);
    let (ws_stream, _) = connect_async(&url).await.expect("WS connect");
    let (mut write, mut read) = ws_stream.split();
    let frame = WsFrame {
        request_id: "handshake-raw".to_string(),
        payload: Some(ws_frame::Payload::NodeRegister(registration)),
    };
    write
        .send(encode_ws_frame(&frame))
        .await
        .expect("send NodeRegister");
    let ack = decode_ws_message(read.next().await.expect("ack").expect("ack recv"));
    match ack.payload {
        Some(ws_frame::Payload::NodeRegisterAck(a)) if a.success => {
            (write, read, a.assigned_node_id)
        }
        other => panic!("Expected a successful NodeRegisterAck, got {:?}", other),
    }
}

/// A client-chosen address and cluster never reach the node table: the node dials nothing a
/// client names, and the client's id is only a suggestion inside its own tenant's namespace.
#[tokio::test]
async fn test_ws_registration_cannot_choose_address_cluster_or_id() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-no-redirect", port).await;
    let nr = node
        .service_locator()
        .get_node_registry()
        .await
        .expect("NodeRegistry");
    let system = RequestContext::system_admin();

    let (_write, _read, assigned) = connect_with_registration(
        port,
        NodeRegistration {
            node_id: "evil".to_string(),
            node_address: "http://203.0.113.5:9000".to_string(),
            capabilities: std::collections::HashMap::from([(
                "cluster".to_string(),
                "east".to_string(),
            )]),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(
        assigned, "thin:default:evil",
        "auth off, no tenant header: the empty tenant"
    );
    let reg = wait_for(HANG_GUARD, || async {
        nr.lookup_node(&system, &assigned).await.ok().flatten()
    })
    .await
    .expect("the thin node is registered under its assigned id");
    assert_eq!(reg.node_address, "ws://thin:default:evil");
    assert!(
        !reg.capabilities.contains_key("cluster"),
        "{:?}",
        reg.capabilities
    );
    assert!(nr.lookup_node(&system, "evil").await.unwrap().is_none());
    assert!(nr
        .lookup_node(&system, "http://203.0.113.5:9000")
        .await
        .unwrap()
        .is_none());
}

/// A client naming the id of a real node neither overwrites that node's row nor, when its
/// session closes, unregisters it or marks its objects dead.
#[tokio::test]
async fn test_ws_session_cannot_take_over_or_unregister_a_full_node() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-no-takeover", port).await;
    let nr = node
        .service_locator()
        .get_node_registry()
        .await
        .expect("NodeRegistry");
    let system = RequestContext::system_admin();
    let own_id = node.id().as_str().to_string();
    let own = wait_for(HANG_GUARD, || async {
        nr.lookup_node(&system, &own_id).await.ok().flatten()
    })
    .await
    .expect("the node registers itself");

    let (mut write, _read, assigned) = connect_with_registration(
        port,
        NodeRegistration {
            node_id: own_id.clone(),
            node_address: own.node_address.clone(),
            ..Default::default()
        },
    )
    .await;
    assert_ne!(assigned, own_id);
    let _ = write.close().await;
    assert!(
        wait_until(HANG_GUARD, || async {
            nr.lookup_node(&system, &assigned)
                .await
                .expect("lookup")
                .is_none()
        })
        .await,
        "the thin session is unregistered on close"
    );

    let after = nr
        .lookup_node(&system, &own_id)
        .await
        .unwrap()
        .expect("the full node stays");
    assert_eq!(after.node_address, own.node_address);
    assert_eq!(after.node_role, own.node_role);
}

/// A client id outside the scope-name rule gets a failed ack and a closed socket, and leaves no
/// session or node row behind.
#[tokio::test]
async fn test_ws_bad_client_id_gets_a_failed_ack_and_no_session() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-bad-id", port).await;
    let ws_reg = node
        .service_locator()
        .get_ws_registry()
        .await
        .expect("WsRegistry");

    for bad in ["a:b", "a@b", "a\0b", "a\nb", "..", &"x".repeat(129)] {
        let url = format!("ws://127.0.0.1:{port}/ws");
        let (stream, _) = connect_async(&url).await.expect("WS connect");
        let (mut write, mut read) = stream.split();
        let frame = WsFrame {
            request_id: "bad-id".to_string(),
            payload: Some(ws_frame::Payload::NodeRegister(NodeRegistration {
                node_id: bad.to_string(),
                ..Default::default()
            })),
        };
        write
            .send(encode_ws_frame(&frame))
            .await
            .expect("send NodeRegister");

        let ack = decode_ws_message(read.next().await.expect("ack").expect("ack recv"));
        assert_eq!(ack.request_id, "bad-id");
        match ack.payload {
            Some(ws_frame::Payload::NodeRegisterAck(a)) => {
                assert!(!a.success, "{bad:?}");
                assert!(a.assigned_node_id.is_empty());
                assert!(
                    a.error_message.contains("invalid node_id"),
                    "{}",
                    a.error_message
                );
            }
            other => panic!("Expected a failed NodeRegisterAck for {bad:?}, got {other:?}"),
        }
        assert!(
            matches!(
                read.next().await,
                Some(Ok(TungsteniteMessage::Close(_))) | None | Some(Err(_))
            ),
            "the socket is closed after the refusal"
        );
    }
    assert_eq!(ws_reg.session_count().await, 0);
}

/// With auth off, a tenant header that is not a valid tenant name refuses the upgrade (400).
#[tokio::test]
async fn test_ws_upgrade_refuses_an_invalid_tenant_header() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let port = reserve_free_port();
    let (_db, _node) = start_node_on_port("ws-bad-tenant", port).await;

    let mut request = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("x-tenant-id", "a:b".parse().unwrap());

    let refused = connect_async(request).await;
    assert!(
        matches!(&refused, Err(tokio_tungstenite::tungstenite::Error::Http(response))
            if response.status() == 400),
        "an id-forging tenant must not open a session: {refused:?}"
    );
}

/// A session that ends leaves its id free, and the next session of the same id is registered and
/// stays registered: the old session's unregistration neither overtakes the new registration nor
/// marks the new session's objects dead.
#[tokio::test]
async fn test_ws_reconnect_after_close_keeps_the_new_session_and_its_objects() {
    use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};

    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-reconnect", port).await;
    let ws_reg = node
        .service_locator()
        .get_ws_registry()
        .await
        .expect("WsRegistry");
    let object_registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("ObjectRegistry");

    let (mut first_write, _first_read, node_id) = connect_and_register(port, "reconnect-1").await;
    let _ = first_write.close().await;
    assert!(
        wait_until(HANG_GUARD, || async {
            !ws_reg.is_connected(&node_id).await
        })
        .await,
        "the first session ends"
    );

    let (_write, _read, again) = connect_and_register(port, "reconnect-1").await;
    assert_eq!(again, node_id);
    let ctx = session_ctx("ns");
    object_registry
        .register(
            &ctx,
            ObjectRegistration {
                object_id: "thin-actor".to_string(),
                object_type: ObjectType::ObjectTypeActor as i32,
                node_id: node_id.clone(),
                namespace: "ns".to_string(),
                grpc_address: "http://localhost:1".to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("register an object on the new session's node");

    // The registration of the new session is in place, which is after the old unregistration.
    let nr = node
        .service_locator()
        .get_node_registry()
        .await
        .expect("NodeRegistry");
    let system = RequestContext::system_admin();
    assert!(
        wait_until(HANG_GUARD, || async {
            nr.lookup_node(&system, &node_id)
                .await
                .ok()
                .flatten()
                .is_some()
        })
        .await,
        "the new session is registered in the NodeRegistry"
    );
    assert!(ws_reg.is_connected(&node_id).await, "the new session stays");
    let object = object_registry
        .lookup_full(&ctx, ObjectType::ObjectTypeActor, "thin-actor")
        .await
        .unwrap()
        .expect("the object");
    assert_ne!(object.health_status, HealthStatus::HealthStatusDead as i32);
}

/// Two upgrades of the same id at once: exactly one gets an ack, the other the duplicate error.
#[tokio::test]
async fn test_ws_concurrent_upgrades_of_one_id_have_exactly_one_winner() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-concurrent", port).await;
    let ws_reg = node
        .service_locator()
        .get_ws_registry()
        .await
        .expect("WsRegistry");

    let attempt = || async move {
        let url = format!("ws://127.0.0.1:{port}/ws");
        let (stream, _) = connect_async(&url).await.expect("WS connect");
        let (mut write, mut read) = stream.split();
        let frame = WsFrame {
            request_id: "race".to_string(),
            payload: Some(ws_frame::Payload::NodeRegister(NodeRegistration {
                node_id: "contended".to_string(),
                ..Default::default()
            })),
        };
        write
            .send(encode_ws_frame(&frame))
            .await
            .expect("send NodeRegister");
        let answer = decode_ws_message(read.next().await.expect("answer").expect("recv"));
        (
            matches!(answer.payload, Some(ws_frame::Payload::NodeRegisterAck(ref a)) if a.success),
            write,
            read,
        )
    };
    let ((won_a, _wa, _ra), (won_b, _wb, _rb)) = tokio::join!(attempt(), attempt());

    assert_ne!(won_a, won_b, "exactly one upgrade wins");
    assert_eq!(ws_reg.session_count().await, 1);
}

/// Ask frames dispatched over WS are forwarded to `ActorServiceImpl::ask_reply`.
/// Because no actor is registered, the response must be a WsAskResponse carrying
/// a non-success flag (actor not found) — not a raw WsError.
/// This verifies the ask-reply round trip works end-to-end over the WS transport.
#[tokio::test]
async fn test_ws_ask_reply_round_trip() {
    use plexspaces_proto::actor::v1::AskReplyRequest;

    let port = reserve_free_port();
    let (_db, _node) = start_node_on_port("ws-ask-rt", port).await;

    let (mut write, mut read, _) = connect_and_register(port, "thin-ask-1").await;

    // Send an ask for a non-existent actor — expect an AskResponse (not an Error frame).
    let ask_req = AskReplyRequest {
        request_id: "ask-rt-001".to_string(),
        actor_type: "non-existent-actor".to_string(),
        namespace: "default".to_string(),
        ..Default::default()
    };
    let ask_frame = WsFrame {
        request_id: "ask-rt-001".to_string(),
        payload: Some(ws_frame::Payload::Ask(ask_req)),
    };
    write
        .send(encode_ws_frame(&ask_frame))
        .await
        .expect("send ask frame");

    let resp_msg = read
        .next()
        .await
        .expect("expected ask response")
        .expect("recv error");
    let resp = decode_ws_message(resp_msg);

    // The response must be an AskResponse frame, not an Error frame.
    match resp.payload {
        Some(ws_frame::Payload::AskResponse(ar)) => {
            // request_id is echoed back for correlation.
            assert_eq!(ar.request_id, "ask-rt-001", "request_id must be echoed");
            // Actor not found means success=false, but the transport itself worked.
            assert!(!ar.success, "Expect success=false for non-existent actor");
        }
        other => panic!("Expected AskResponse, got {:?}", other),
    }
}

/// Counts what it receives and wakes the test.
struct SignalActor {
    handled: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl plexspaces_actor::Actor for SignalActor {
    async fn handle_message(
        &mut self,
        _ctx: &plexspaces_actor::ActorContext,
        _msg: plexspaces_actor::Message,
    ) -> Result<(), plexspaces_actor::BehaviorError> {
        self.handled.notify_one();
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenServer
    }
}

/// A thin session reaches an actor of the full node by its canonical id: with auth
/// off the session and the actor are both in the no-auth default tenant.
#[tokio::test]
async fn test_ws_tell_reaches_a_full_node_actor_by_canonical_id() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-tell-actor", port).await;
    let handled = Arc::new(tokio::sync::Notify::new());
    let ctx = session_ctx("test");
    let actor = plexspaces_actor::ActorBuilder::new(Box::new(SignalActor { handled: handled.clone() }))
        .with_name("ingest")
        .with_namespace("test")
        .spawn(&ctx, node.service_locator())
        .await
        .expect("spawn actor");
    let (mut write, mut read, _) = connect_and_register(port, "thin-tell-1").await;

    let tell = WsFrame {
        request_id: "tell-1".to_string(),
        payload: Some(ws_frame::Payload::Tell(plexspaces_proto::actor::v1::SendMessageRequest {
            namespace: "test".to_string(),
            actor_type: actor.id().to_string(),
            payload: b"hello".to_vec(),
            ..Default::default()
        })),
    };
    write.send(encode_ws_frame(&tell)).await.expect("send tell");

    // Either the actor handles the message or the server answers with an error frame.
    tokio::select! {
        () = handled.notified() => {}
        frame = read.next() => panic!("the tell was refused: {:?}", frame.map(|m| m.map(decode_ws_message))),
        () = tokio::time::sleep(HANG_GUARD) => panic!("the actor never received the tell"),
    }
}

/// A thin session asks an actor of the full node and gets its binary answer back unchanged
///: the payload is not UTF-8, so any JSON or text detour would corrupt it.
#[tokio::test]
async fn test_ws_ask_reaches_a_full_node_actor_and_returns_binary_bytes() {
    let port = reserve_free_port();
    let (_db, node) = start_node_on_port("ws-ask-bytes", port).await;
    let ctx = session_ctx("test");
    let actor = plexspaces_actor::ActorBuilder::new(Box::new(EchoActor))
        .with_name("echo")
        .with_namespace("test")
        .spawn(&ctx, node.service_locator())
        .await
        .expect("spawn actor");
    let (mut write, mut read, _) = connect_and_register(port, "thin-ask-bytes").await;
    let bytes = vec![0u8, 159, 255, 1, 2, 3];

    let ask = WsFrame {
        request_id: "ask-bytes-1".to_string(),
        payload: Some(ws_frame::Payload::Ask(plexspaces_proto::actor::v1::AskReplyRequest {
            request_id: "ask-bytes-1".to_string(),
            namespace: "test".to_string(),
            actor_type: actor.id().to_string(),
            // POST makes the server pass the payload bytes through (GET reads query params).
            http_method: "POST".to_string(),
            payload: bytes.clone(),
            ..Default::default()
        })),
    };
    write.send(encode_ws_frame(&ask)).await.expect("send ask");

    let answer = tokio::time::timeout(HANG_GUARD, read.next())
        .await
        .expect("the ask must be answered")
        .expect("socket open")
        .expect("recv");
    match decode_ws_message(answer).payload {
        Some(ws_frame::Payload::AskResponse(response)) => {
            assert!(response.success, "ask failed: {}", response.error_message);
            assert_eq!(response.payload, bytes);
        }
        other => panic!("expected AskResponse, got {other:?}"),
    }
}
