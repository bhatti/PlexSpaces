// SPDX-License-Identifier: AGPL-3.0-or-later
//! Test-only process for `thin_worker_tests`: a thin-worker `Node` the test can kill with
//! SIGKILL. A node cannot be killed from inside its own test process, and the shipped CLI has no
//! actor that sends, so this binary builds the same node the CLI builds and drives it.
//!
//! Usage: `thin_worker_probe <db_url> <leader_ws_url> <store|idle>`. With `store` it sends
//! `m1`, `m2`, `m3` reliably to a sink on the leader, prints `STORED` when all three are in the
//! outbox, then waits; with `idle` it only waits. It never exits by itself.

use plexspaces_actor::{ActorId, Message, RequestContext, RequestContextExt, ServiceLocator};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::node::v1::{GatewayConfig, OutboxRuntimeConfig, ReleaseSpec, RuntimeConfig};

const TENANT: &str = "default";

/// An outbox whose breaker stays closed through a leader outage, so the relay retries at its own
/// pace (the same policy as `patient_outbox` in `thin_worker_tests`).
fn patient_outbox() -> OutboxRuntimeConfig {
    OutboxRuntimeConfig {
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

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [db_url, ws_url, mode] = args.as_slice() else {
        panic!("usage: thin_worker_probe <db_url> <leader_ws_url> <store|idle>");
    };
    let delay = |nanos| Some(prost_types::Duration { seconds: 0, nanos });
    let gateway = GatewayConfig {
        ws_url: ws_url.clone(),
        tenant_id: TENANT.to_string(),
        reconnect_initial_delay: delay(10_000_000),
        reconnect_max_delay: delay(50_000_000),
        ..Default::default()
    };
    let spec = ReleaseSpec {
        runtime: Some(RuntimeConfig {
            gateway: Some(gateway),
            outbox: Some(patient_outbox()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // The node binds its listener, so it needs a free port of its own.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let node = std::sync::Arc::new(
        NodeBuilder::new("worker-1")
            .with_release_spec(spec)
            .with_shared_db_connection_string(db_url)
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .with_auth_disabled()
            .build()
            .await,
    );
    let running = node.clone();
    tokio::spawn(async move {
        let _ = running.start().await;
    });
    node.wait_ready().await.expect("the worker failed to start");

    if mode == "store" {
        let ctx = RequestContext::new_without_auth(TENANT.to_string(), "test".to_string());
        let registry = node.service_locator().actor_registry().await.expect("registry");
        let outbox = node.service_locator().get_outbox_service().await.expect("outbox");
        let sink = ActorId::from_canonical("sink//Sink::test@leader-1").unwrap();
        for payload in ["m1", "m2", "m3"] {
            let message = Message {
                id: ulid::Ulid::new().to_string(),
                message_type: "cast".to_string(),
                payload: payload.as_bytes().to_vec(),
                ..Default::default()
            };
            let delivered_now = registry
                .tell_reliable_via_service(&ctx, &sink, message, outbox.as_ref())
                .await
                .unwrap_or_else(|e| panic!("{payload} was neither sent nor stored: {e}"));
            assert!(!delivered_now, "{payload} must be stored while the leader is down");
        }
        println!("STORED");
    }
    std::future::pending::<()>().await;
}
