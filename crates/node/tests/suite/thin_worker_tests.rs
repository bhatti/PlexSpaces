// SPDX-License-Identifier: AGPL-3.0-or-later
//! A thin worker Node dials out to a leader and hosts actors there (`docs/websocket.md`): the
//! worker listens for nobody, yet the leader's actors ask its actors and its actors ask the
//! leader's, over the one outbound session.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::test_helpers::EchoActor;
use plexspaces_actor::{
    ActorBuilder, ActorRef, Message, RequestContext, RequestContextExt, ServiceLocator,
};
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::node::v1::{GatewayConfig, ReleaseSpec, RuntimeConfig};
use plexspaces_test_utils::net::reserve_free_port;
use plexspaces_test_utils::test_db::TestDb;
use plexspaces_test_utils::wait::{wait_until, HANG_GUARD};

const TENANT: &str = "default";
const WORKER_ID: &str = "thin:default:worker-1";
const ASK_TIMEOUT: Duration = Duration::from_secs(10);

fn ctx() -> RequestContext {
    RequestContext::new_without_auth(TENANT.to_string(), "test".to_string())
}

/// Builds and starts a node on a free port; `gateway` makes it a thin worker of that leader.
async fn start(name: &str, gateway: Option<GatewayConfig>) -> (TestDb, Arc<Node>) {
    start_with(name, gateway, None).await
}

async fn start_with(
    name: &str,
    gateway: Option<GatewayConfig>,
    outbox: Option<plexspaces_proto::node::v1::OutboxRuntimeConfig>,
) -> (TestDb, Arc<Node>) {
    let db = TestDb::new();
    let node = start_on(&db, name, gateway, outbox).await;
    (db, node)
}

/// Starts a node on `db`: a second start on the same database is a restart of the first.
async fn start_on(
    db: &TestDb,
    name: &str,
    gateway: Option<GatewayConfig>,
    outbox: Option<plexspaces_proto::node::v1::OutboxRuntimeConfig>,
) -> Arc<Node> {
    let addr = format!("127.0.0.1:{}", reserve_free_port());
    let spec = ReleaseSpec {
        runtime: Some(RuntimeConfig {
            gateway,
            outbox,
            ..Default::default()
        }),
        ..Default::default()
    };
    let node = Arc::new(
        NodeBuilder::new(name)
            .with_release_spec(spec)
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(&addr)
            .with_auth_disabled()
            .build()
            .await,
    );
    let running = node.clone();
    tokio::spawn(async move {
        let _ = running.start().await;
    });
    tokio::time::timeout(HANG_GUARD, node.wait_ready())
        .await
        .unwrap_or_else(|_| panic!("node {name} never became ready"))
        .unwrap_or_else(|e| panic!("node {name} failed to start: {e}"));
    node
}

/// A leader and a worker that has connected to it.
async fn leader_and_worker() -> (TestDb, Arc<Node>, TestDb, Arc<Node>) {
    let (leader_db, leader, worker_db, worker, _) = connected_pair(None).await;
    (leader_db, leader, worker_db, worker)
}

/// [`leader_and_worker`], with the worker's metrics interval and the leader's HTTP port.
async fn connected_pair(
    metrics_every: Option<prost_types::Duration>,
) -> (TestDb, Arc<Node>, TestDb, Arc<Node>, u16) {
    let leader_port = reserve_free_port();
    let leader_db = TestDb::new();
    let leader = Arc::new(
        NodeBuilder::new("leader-1")
            .with_shared_db_connection_string(leader_db.url())
            .with_listen_addr(&format!("127.0.0.1:{leader_port}"))
            .with_auth_disabled()
            .build()
            .await,
    );
    let running = leader.clone();
    tokio::spawn(async move {
        let _ = running.start().await;
    });
    tokio::time::timeout(HANG_GUARD, leader.wait_ready())
        .await
        .expect("the leader never became ready")
        .expect("the leader failed to start");

    let (worker_db, worker) = start(
        "worker-1",
        Some(GatewayConfig {
            ws_url: format!("ws://127.0.0.1:{leader_port}/ws"),
            tenant_id: TENANT.to_string(),
            metrics_report_interval: metrics_every,
            ..Default::default()
        }),
    )
    .await;
    let sessions = leader
        .service_locator()
        .get_ws_registry()
        .await
        .expect("the leader has a WebSocket registry");
    assert!(
        wait_until(HANG_GUARD, || async { sessions.is_connected(WORKER_ID).await }).await,
        "the worker never registered with the leader"
    );
    (leader_db, leader, worker_db, worker, leader_port)
}

async fn spawn_echo(node: &Node, name: &str) -> ActorRef {
    ActorBuilder::new(Box::new(EchoActor))
        .with_name(name)
        .with_namespace("test")
        .spawn(&ctx(), node.service_locator())
        .await
        .expect("spawn actor")
}

async fn ask(node: &Node, target: &plexspaces_actor::ActorId, payload: Vec<u8>) -> Message {
    let registry = node
        .service_locator()
        .actor_registry()
        .await
        .expect("actor registry");
    let request = Message {
        id: ulid::Ulid::new().to_string(),
        message_type: "call".to_string(),
        payload,
        ..Default::default()
    };
    registry
        .ask(&ctx(), target, request, ASK_TIMEOUT)
        .await
        .unwrap_or_else(|e| panic!("ask failed: {e}"))
}

#[tokio::test]
async fn a_worker_takes_the_thin_id_and_the_leader_asks_its_actor_over_the_outbound_session() {
    let (_leader_db, leader, _worker_db, worker) = leader_and_worker().await;
    assert_eq!(worker.id().as_str(), WORKER_ID);
    let echo = spawn_echo(&worker, "echo").await;
    let bytes = vec![0u8, 159, 255, 7];

    let reply = ask(&leader, echo.id(), bytes.clone()).await;

    assert_eq!(reply.payload, bytes, "binary payloads cross the session unchanged");
}

#[tokio::test]
async fn a_worker_actor_asks_a_leader_actor_through_its_one_session() {
    let (_leader_db, leader, _worker_db, worker) = leader_and_worker().await;
    let echo = spawn_echo(&leader, "echo").await;
    let bytes = vec![1u8, 2, 3, 255];

    let reply = ask(&worker, echo.id(), bytes.clone()).await;

    assert_eq!(reply.payload, bytes);
}

// ── A leader the test controls, to cut and restore the session ───────────────────────────────

use futures::{SinkExt, StreamExt};
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame, WsNodeRegisterAck};
use prost::Message as _;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as Wire;

/// One session a worker opened to the test leader.
struct Session {
    /// The id the worker asked to register (not the thin id the leader answers with).
    requested_id: String,
    /// Frames the worker sent; ends when the worker closes the session.
    inbound: mpsc::UnboundedReceiver<WsFrame>,
    /// Frames to the worker. Dropping this ends the session.
    outbound: mpsc::UnboundedSender<WsFrame>,
    /// Ends the session with a close frame of this code and reason, like a leader whose token
    /// check failed.
    closer: mpsc::UnboundedSender<(u16, String)>,
}

/// Accepts every connection, registers it under `thin:default:{requested id}` and hands the
/// session to the test, which decides how long it lives.
async fn test_leader() -> (String, mpsc::UnboundedReceiver<Session>, Arc<AtomicBool>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let (sessions, accepted) = mpsc::unbounded_channel();
    let open = Arc::new(AtomicBool::new(true));
    let accepting = open.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            if !accepting.load(Ordering::Acquire) {
                continue; // the connection is dropped: the leader is unreachable
            }
            let sessions = sessions.clone();
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let Some(Ok(Wire::Binary(bytes))) = socket.next().await else {
                    return;
                };
                let frame = WsFrame::decode(bytes.as_slice()).unwrap();
                let Some(ws_frame::Payload::NodeRegister(registration)) = frame.payload else {
                    return;
                };
                let ack = WsFrame {
                    request_id: frame.request_id,
                    payload: Some(ws_frame::Payload::NodeRegisterAck(WsNodeRegisterAck {
                        success: true,
                        assigned_node_id: plexspaces_common::thin_node_id(
                            TENANT,
                            &registration.node_id,
                        ),
                        ..Default::default()
                    })),
                };
                socket
                    .send(Wire::Binary(ack.encode_to_vec()))
                    .await
                    .unwrap();
                let (inbound_tx, inbound) = mpsc::unbounded_channel();
                let (outbound, mut outbound_rx) = mpsc::unbounded_channel::<WsFrame>();
                let (closer, mut closer_rx) = mpsc::unbounded_channel::<(u16, String)>();
                let _ = sessions.send(Session {
                    requested_id: registration.node_id,
                    inbound,
                    outbound,
                    closer,
                });
                loop {
                    tokio::select! {
                        message = socket.next() => match message {
                            Some(Ok(Wire::Binary(bytes))) => {
                                let _ = inbound_tx.send(WsFrame::decode(bytes.as_slice()).unwrap());
                            }
                            Some(Ok(_)) => {}
                            _ => break,
                        },
                        close = closer_rx.recv() => {
                            if let Some((code, reason)) = close {
                                let _ = socket
                                    .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                                        code: code.into(),
                                        reason: reason.into(),
                                    }))
                                    .await;
                            }
                            break;
                        }
                        frame = outbound_rx.recv() => match frame {
                            Some(frame) => {
                                if socket.send(Wire::Binary(frame.encode_to_vec())).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        },
                    }
                }
            });
        }
    });
    (url, accepted, open)
}

fn quick_reconnect(url: String) -> GatewayConfig {
    let delay = |nanos| Some(prost_types::Duration { seconds: 0, nanos });
    GatewayConfig {
        ws_url: url,
        tenant_id: TENANT.to_string(),
        reconnect_initial_delay: delay(10_000_000),
        reconnect_max_delay: delay(50_000_000),
        ..Default::default()
    }
}

async fn next_session(sessions: &mut mpsc::UnboundedReceiver<Session>) -> Session {
    tokio::time::timeout(HANG_GUARD, sessions.recv())
        .await
        .expect("the worker never connected")
        .expect("the test leader stopped")
}

#[tokio::test]
async fn a_node_on_the_thin_worker_profile_listens_on_no_port_and_still_dials_its_leader() {
    let (url, mut sessions, _open) = test_leader().await;
    let port = reserve_free_port();
    let db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("worker-profile")
            .as_thin_worker(quick_reconnect(url))
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(&format!("127.0.0.1:{port}"))
            .with_auth_disabled()
            .build()
            .await,
    );
    let running = node.clone();
    tokio::spawn(async move {
        let _ = running.start().await;
    });
    tokio::time::timeout(HANG_GUARD, node.wait_ready())
        .await
        .expect("the worker never became ready")
        .expect("the worker failed to start");

    let session = next_session(&mut sessions).await;

    assert_eq!(session.requested_id, "worker-profile");
    let refused = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
    assert_eq!(
        refused.expect_err("the worker listens on a port").kind(),
        std::io::ErrorKind::ConnectionRefused,
        "port {port}"
    );
    node.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[tokio::test]
async fn stopping_the_worker_closes_its_session_to_the_leader() {
    let (url, mut sessions, _open) = test_leader().await;
    let (_db, worker) = start("worker-stop", Some(quick_reconnect(url))).await;
    let mut session = next_session(&mut sessions).await;

    worker.shutdown(Duration::from_secs(5)).await.unwrap();

    // The leader sees the session end (a close frame), not a worker that lingers.
    let ended = tokio::time::timeout(HANG_GUARD, async {
        while session.inbound.recv().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "the session to the leader was never closed");
}

#[tokio::test]
async fn a_worker_dials_again_with_the_same_id_after_the_session_is_lost_and_serves_again() {
    let (url, mut sessions, _open) = test_leader().await;
    let (_db, worker) = start("worker-1", Some(quick_reconnect(url))).await;
    let echo = spawn_echo(&worker, "echo").await;

    let first = next_session(&mut sessions).await;
    assert_eq!(first.requested_id, "worker-1");
    drop(first); // the leader goes away

    let mut second = next_session(&mut sessions).await;
    assert_eq!(second.requested_id, "worker-1", "the same id comes back");
    let ask = WsFrame {
        request_id: "from-leader".into(),
        payload: Some(ws_frame::Payload::Ask(plexspaces_proto::actor::v1::AskReplyRequest {
            request_id: "from-leader".into(),
            namespace: "test".into(),
            actor_type: echo.id().to_string(),
            http_method: "POST".into(),
            payload: vec![9, 0, 255],
            ..Default::default()
        })),
    };
    second.outbound.send(ask).unwrap();
    let answer = loop {
        let frame = tokio::time::timeout(HANG_GUARD, second.inbound.recv())
            .await
            .expect("the ask must be answered")
            .expect("session open");
        if let Some(ws_frame::Payload::AskResponse(answer)) = frame.payload {
            break answer;
        }
    };
    assert!(answer.success, "{}", answer.error_message);
    assert_eq!(answer.payload, vec![9, 0, 255]);
}

#[tokio::test]
async fn a_worker_dials_again_after_the_leader_closes_its_session_with_token_expired() {
    let (url, mut sessions, _open) = test_leader().await;
    let (_db, _worker) = start("worker-token", Some(quick_reconnect(url))).await;

    let first = next_session(&mut sessions).await;
    first.closer.send((1008, "token expired".into())).unwrap();

    let second = next_session(&mut sessions).await;
    assert_eq!(second.requested_id, "worker-token", "the same id dials again");
}

/// An outbox whose breaker stays closed through an outage, so the relay retries at its own pace.
fn patient_outbox() -> plexspaces_proto::node::v1::OutboxRuntimeConfig {
    plexspaces_proto::node::v1::OutboxRuntimeConfig {
        enabled: true,
        poll_interval_ms: 50,
        delivery: Some(plexspaces_proto::outbox::v1::DeliveryPolicy {
            circuit_breaker: Some(plexspaces_proto::circuitbreaker::prv::CircuitBreakerConfig {
                failure_threshold: 1000,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn messages_sent_while_the_leader_is_unreachable_are_stored_and_arrive_in_order_after_reconnect() {
    let (url, mut sessions, open) = test_leader().await;
    let outbox = patient_outbox();
    let (_db, worker) = start_with("worker-1", Some(quick_reconnect(url)), Some(outbox)).await;
    let registry = worker.service_locator().actor_registry().await.expect("registry");
    let outbox = worker
        .service_locator()
        .get_outbox_service()
        .await
        .expect("the outbox is enabled");
    let sink = plexspaces_actor::ActorId::from_canonical("sink//Sink::test@leader-1").unwrap();
    let tell = |payload: &str| Message {
        id: ulid::Ulid::new().to_string(),
        message_type: "cast".to_string(),
        payload: payload.as_bytes().to_vec(),
        ..Default::default()
    };

    // The leader goes away. Wait until the worker has noticed: a plain tell then fails.
    let first = next_session(&mut sessions).await;
    open.store(false, Ordering::Release);
    drop(first);
    assert!(
        wait_until(HANG_GUARD, || async {
            registry.tell(&ctx(), &sink, tell("probe")).await.is_err()
        })
        .await,
        "the worker never noticed the session was lost"
    );

    for payload in ["m1", "m2", "m3"] {
            let delivered_now = registry
            .tell_reliable_via_service(&ctx(), &sink, tell(payload), outbox.as_ref())
            .await
            .unwrap_or_else(|e| panic!("{payload} was neither sent nor stored: {e}"));
        assert!(!delivered_now, "{payload} must be stored while the leader is down");
    }

    open.store(true, Ordering::Release);
    let mut session = next_session(&mut sessions).await;
    let mut arrived = Vec::new();
    // One deadline for all three, so heartbeats arriving meanwhile cannot extend the wait.
    tokio::time::timeout(HANG_GUARD, async {
        while arrived.len() < 3 {
            let frame = session.inbound.recv().await.expect("session open");
            if let Some(ws_frame::Payload::Tell(tell)) = frame.payload {
                arrived.push(String::from_utf8(tell.payload).unwrap());
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("only {arrived:?} arrived"));
    assert_eq!(arrived, ["m1", "m2", "m3"]);
}

#[tokio::test]
async fn the_leader_serves_the_metrics_a_worker_pushes_over_its_session() {
    let (_ldb, _leader, _wdb, _worker, port) =
        connected_pair(Some(prost_types::Duration { seconds: 1, nanos: 0 })).await;
    let url = format!("http://127.0.0.1:{port}/metrics");
    let label = format!("thin_node=\"{WORKER_ID}\"");
    let served = wait_until(HANG_GUARD, || async {
        reqwest::get(&url)
            .await
            .unwrap()
            .text()
            .await
            .is_ok_and(|text| text.lines().any(|l| l.contains(&label) && l.starts_with("plexspaces_")))
    })
    .await;
    assert!(served, "the leader never served the worker's series");
}

#[tokio::test]
async fn messages_stored_before_the_worker_is_killed_arrive_in_order_after_it_restarts() {
    let (url, mut sessions, open) = test_leader().await;
    open.store(false, Ordering::Release);
    let db = Arc::new(TestDb::new());

    // The first worker lives on a runtime of its own, on a thread of its own (a runtime cannot be
    // driven from inside another one). Dropping that runtime without a shutdown is the process
    // dying: every task stops where it is, nothing is flushed or released.
    let (first_db, gateway) = (db.clone(), quick_reconnect(url.clone()));
    let (stored_tx, stored) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let doomed = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        doomed.block_on(async {
            let first = start_on(&first_db, "worker-1", Some(gateway), Some(patient_outbox())).await;
            let registry = first.service_locator().actor_registry().await.expect("registry");
            let outbox = first.service_locator().get_outbox_service().await.expect("outbox");
            let sink =
                plexspaces_actor::ActorId::from_canonical("sink//Sink::test@leader-1").unwrap();
            for payload in ["m1", "m2", "m3"] {
                let message = Message {
                    id: ulid::Ulid::new().to_string(),
                    message_type: "cast".to_string(),
                    payload: payload.as_bytes().to_vec(),
                    ..Default::default()
                };
                let delivered_now = registry
                    .tell_reliable_via_service(&ctx(), &sink, message, outbox.as_ref())
                    .await
                    .unwrap_or_else(|e| panic!("{payload} was neither sent nor stored: {e}"));
                assert!(!delivered_now, "{payload} must be stored while the leader is down");
            }
        });
        doomed.shutdown_background();
        let _ = stored_tx.send(());
    });
    tokio::time::timeout(HANG_GUARD, stored)
        .await
        .expect("the first worker never stored its messages")
        .expect("the first worker's thread died");

    open.store(true, Ordering::Release);
    let _second = start_on(&db, "worker-1", Some(quick_reconnect(url)), Some(patient_outbox())).await;
    let mut session = next_session(&mut sessions).await;
    let mut arrived = Vec::new();
    tokio::time::timeout(HANG_GUARD, async {
        while arrived.len() < 3 {
            let frame = session.inbound.recv().await.expect("session open");
            if let Some(ws_frame::Payload::Tell(tell)) = frame.payload {
                arrived.push(String::from_utf8(tell.payload).unwrap());
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("only {arrived:?} arrived after the restart"));
    assert_eq!(arrived, ["m1", "m2", "m3"]);
}

/// Starts the probe process (`tests/bin/thin_worker_probe.rs`) on `db` against `leader_url`.
fn spawn_probe(db: &TestDb, leader_url: &str, mode: &str) -> tokio::process::Child {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_thin_worker_probe"))
        .args([db.url().as_str(), leader_url, mode])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start the probe process")
}

#[tokio::test]
async fn messages_stored_by_a_worker_process_killed_with_sigkill_arrive_in_order_after_it_restarts() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let (url, mut sessions, open) = test_leader().await;
    open.store(false, Ordering::Release);
    let db = TestDb::new();

    let mut first = spawn_probe(&db, &url, "store");
    let mut lines = BufReader::new(first.stdout.take().unwrap()).lines();
    tokio::time::timeout(HANG_GUARD, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line == "STORED" {
                return;
            }
        }
        panic!("the probe exited before it stored its messages");
    })
    .await
    .expect("the probe never stored its messages");
    // SIGKILL: no shutdown hook, no flush, no lease release.
    first.kill().await.expect("kill the probe");

    open.store(true, Ordering::Release);
    let mut second = spawn_probe(&db, &url, "idle");
    let mut session = next_session(&mut sessions).await;
    let mut arrived = Vec::new();
    tokio::time::timeout(HANG_GUARD, async {
        while arrived.len() < 3 {
            let frame = session.inbound.recv().await.expect("session open");
            if let Some(ws_frame::Payload::Tell(tell)) = frame.payload {
                arrived.push(String::from_utf8(tell.payload).unwrap());
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("only {arrived:?} arrived after the restart"));
    assert_eq!(arrived, ["m1", "m2", "m3"]);
    second.kill().await.expect("stop the second probe");
}
