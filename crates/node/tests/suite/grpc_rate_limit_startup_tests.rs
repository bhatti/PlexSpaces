// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// `runtime.grpc.rate_limit` is enforced by a started node.

use std::sync::Arc;

use plexspaces_common::ManualClock;
use plexspaces_node::NodeBuilder;
use plexspaces_proto::node::v1::{GrpcConfig, GrpcRateLimitConfig, ReleaseSpec, RuntimeConfig};
use plexspaces_test_utils::net::reserve_free_port;
use plexspaces_test_utils::test_db::TestDb;

use super::grpc_auth_startup_tests::{auth_node_with, start, tenant_token};
use super::test_helpers::start_node_until_listening;

/// A call that reaches the limiter (with authentication on, its token grants the namespace).
const LIST_ACTORS: &str = "/plexspaces.actor.v1.ActorService/ListActors";

/// The standard health check: public, so no limit applies to it.
const HEALTH_CHECK: &str = "/grpc.health.v1.Health/Check";

#[tokio::test]
async fn a_node_refuses_calls_over_the_configured_rate() {
    let db = TestDb::new();
    let port = reserve_free_port();
    // A manual clock that never moves: nothing refills, so the second call is over the limit.
    let release = ReleaseSpec {
        runtime: Some(RuntimeConfig {
            grpc: Some(GrpcConfig {
                enabled: true,
                rate_limit: Some(GrpcRateLimitConfig {
                    requests_per_second: 1.0,
                    burst: 1,
                    max_tenants: 0,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let node = Arc::new(
        NodeBuilder::new("grpc-rate-limit")
            // The release first: the database setter merges into the spec it finds.
            .with_release_spec(release)
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .with_auth_disabled()
            .with_clock(Arc::new(ManualClock::new()))
            .build()
            .await,
    );
    let _running = start_node_until_listening(node.clone())
        .await
        .expect("the node starts");

    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let health_check = || async {
        h2.post(format!("http://127.0.0.1:{port}{LIST_ACTORS}"))
            .header("content-type", "application/grpc")
            .header("x-namespace", "ns")
            .body(vec![0u8; 5])
            .send()
            .await
            .unwrap()
    };
    let admitted = health_check().await;
    assert_ne!(
        admitted.headers().get("grpc-status").map(|v| v.as_bytes()),
        Some(&b"8"[..])
    );
    admitted.bytes().await.unwrap();

    let refused = health_check().await;
    // RESOURCE_EXHAUSTED (8), with the hint of when to come back.
    assert_eq!(refused.headers()["grpc-status"], "8");
    assert!(refused.headers().contains_key("grpc-retry-pushback-ms"));
}

#[tokio::test]
async fn the_limit_is_per_verified_tenant_and_not_per_header() {
    let release = ReleaseSpec {
        runtime: Some(RuntimeConfig {
            grpc: Some(GrpcConfig {
                enabled: true,
                // One call of burst, a refill of one per 1000 s: nothing refills during the test.
                rate_limit: Some(GrpcRateLimitConfig {
                    requests_per_second: 0.001,
                    burst: 1,
                    max_tenants: 0,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let auth = auth_node_with("grpc-rate-limit-auth", true, true, Some(release)).await;
    let _running = start(&auth).await.expect("the node starts");
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let call = |path: &'static str, token: Option<String>, forged_tenant: Option<&'static str>| {
        let mut request = h2
            .post(format!("http://127.0.0.1:{}{path}", auth.port))
            .header("content-type", "application/grpc")
            .header("x-namespace", "ns")
            .body(vec![0u8; 5]);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(tenant) = forged_tenant {
            request = request.header("x-tenant-id", tenant);
        }
        async move {
            let response = request.send().await.unwrap();
            let status = response
                .headers()
                .get("grpc-status")
                .map(|v| v.to_str().unwrap().to_string());
            response.bytes().await.unwrap();
            status
        }
    };
    let token_a = tenant_token(&auth.key, "tenant-a", false, &["*"]);
    let token_b = tenant_token(&auth.key, "tenant-b", false, &["*"]);

    assert_ne!(
        call(LIST_ACTORS, Some(token_a.clone()), None)
            .await
            .as_deref(),
        Some("8")
    );
    // A header naming another tenant does not buy a fresh bucket: the verified tenant counts.
    let forged = call(LIST_ACTORS, Some(token_a), Some("tenant-b")).await;
    assert_eq!(forged.as_deref(), Some("8"));
    // Tenant B has its own bucket.
    assert_ne!(
        call(LIST_ACTORS, Some(token_b), None).await.as_deref(),
        Some("8")
    );
    // Anonymous callers of the public liveness check are never limited.
    for _ in 0..3 {
        assert_ne!(call(HEALTH_CHECK, None, None).await.as_deref(), Some("8"));
    }
}
