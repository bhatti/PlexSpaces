// SPDX-License-Identifier: AGPL-3.0-or-later
//! Cost of the session under concurrent access.
//!
//! `pending_asks`: register + resolve from 1, 4 and 16 threads at once (the lock every ask on a
//! session takes twice). `session_asks`: asks answered by a loopback leader over one real
//! WebSocket session, 1, 8 and 64 askers at once, 64 B and 4 KiB payloads. Run with
//! `cargo bench -p plexspaces-ws-session`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use futures::{SinkExt, StreamExt};
use plexspaces_proto::actor::v1::{AskReplyRequest, AskReplyResponse};
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame, WsNodeRegisterAck};
use plexspaces_ws_session::{
    ask_response_frame, connect, start, Message, Request, RequestError, RequestHandler,
    SessionRequest, WsPendingAsks,
};
use prost::Message as _;
use tokio::net::TcpListener;

const PEER: &str = "leader";

fn answer(id: &str) -> AskReplyResponse {
    AskReplyResponse {
        request_id: id.to_string(),
        success: true,
        ..Default::default()
    }
}

fn pending_asks(c: &mut Criterion) {
    let mut group = c.benchmark_group("pending_asks");
    for threads in [1usize, 4, 16] {
        const OPS: u64 = 20_000;
        group.throughput(Throughput::Elements(OPS * threads as u64));
        group.bench_with_input(BenchmarkId::new("register_resolve", threads), &threads, |b, &threads| {
            b.iter_custom(|iterations| {
                let asks = Arc::new(WsPendingAsks::new());
                let started = Instant::now();
                for _ in 0..iterations {
                    let workers: Vec<_> = (0..threads)
                        .map(|t| {
                            let asks = asks.clone();
                            std::thread::spawn(move || {
                                for i in 0..OPS {
                                    let id = format!("{t}-{i}");
                                    let _rx = asks.register(PEER.into(), id.clone());
                                    asks.resolve(PEER, &id, answer(&id));
                                }
                            })
                        })
                        .collect();
                    for worker in workers {
                        worker.join().unwrap();
                    }
                }
                started.elapsed()
            });
        });
    }
    group.finish();
}

struct Idle;

#[async_trait::async_trait]
impl RequestHandler for Idle {
    async fn handle(&self, _: Request) -> Result<AskReplyResponse, RequestError> {
        Ok(AskReplyResponse::default())
    }
}

/// A leader that registers one session and answers every ask with its payload.
async fn echo_leader() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        socket.next().await.unwrap().unwrap();
        let ack = WsFrame {
            request_id: String::new(),
            payload: Some(ws_frame::Payload::NodeRegisterAck(WsNodeRegisterAck {
                success: true,
                assigned_node_id: "thin:t:bench".into(),
                ..Default::default()
            })),
        };
        socket.send(Message::Binary(ack.encode_to_vec())).await.unwrap();
        while let Some(Ok(Message::Binary(bytes))) = socket.next().await {
            let frame = WsFrame::decode(bytes.as_slice()).unwrap();
            if let Some(ws_frame::Payload::Ask(ask)) = frame.payload {
                let reply = AskReplyResponse {
                    success: true,
                    payload: ask.payload,
                    ..Default::default()
                };
                let frame = ask_response_frame(frame.request_id, Ok(reply));
                socket.send(Message::Binary(frame.encode_to_vec())).await.unwrap();
            }
        }
    });
    url
}

fn session_asks(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let mut group = c.benchmark_group("session_asks");
    group.measurement_time(Duration::from_secs(8));
    for payload_len in [64usize, 4096] {
        for askers in [1usize, 8, 64] {
            const ASKS_PER_ASKER: usize = 200;
            group.throughput(Throughput::Elements((askers * ASKS_PER_ASKER) as u64));
            group.bench_with_input(
                BenchmarkId::new(format!("{payload_len}B"), askers),
                &askers,
                |b, &askers| {
                    b.to_async(&runtime).iter_custom(|iterations| async move {
                        let url = echo_leader().await;
                        let connected = connect(&SessionRequest {
                            ws_url: &url,
                            jwt_token: None,
                            node_id: Some("bench"),
                            tenant: "t",
                            namespace: "",
                        })
                        .await
                        .unwrap();
                        let (handle, session) = start(connected, Arc::new(Idle));
                        let asks = Arc::new(WsPendingAsks::new());
                        let running = {
                            let asks = asks.clone();
                            tokio::spawn(async move { session.run(PEER, &asks, |_| {}).await })
                        };
                        let out = handle.sender().clone();
                        let started = Instant::now();
                        for _ in 0..iterations {
                            let tasks: Vec<_> = (0..askers)
                                .map(|a| {
                                    let (asks, out) = (asks.clone(), out.clone());
                                    tokio::spawn(async move {
                                        for i in 0..ASKS_PER_ASKER {
                                            let id = format!("{a}-{i}");
                                            let rx = asks.register(PEER.into(), id.clone());
                                            let frame = WsFrame {
                                                request_id: id.clone(),
                                                payload: Some(ws_frame::Payload::Ask(AskReplyRequest {
                                                    request_id: id,
                                                    payload: vec![7; payload_len],
                                                    ..Default::default()
                                                })),
                                            };
                                            out.send(frame.encode_to_vec()).await.unwrap();
                                            assert!(rx.await.unwrap().success);
                                        }
                                    })
                                })
                                .collect();
                            for task in tasks {
                                task.await.unwrap();
                            }
                        }
                        let elapsed = started.elapsed();
                        handle.stop();
                        let _ = running.await;
                        elapsed
                    });
                },
            );
        }
    }
    group.finish();
}

criterion_group!(benches, pending_asks, session_asks);
criterion_main!(benches);
