// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Real `Node::start` wiring: every gRPC service the node registers must accept compressed
// requests when `runtime.grpc.compression` asks for it, and refuse them when it does not.

use std::collections::BTreeSet;
use std::sync::Arc;

use plexspaces_test_utils::net::reserve_free_port;

use plexspaces_node::grpc_auth::classified_paths;
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::node::v1::{
    GrpcCompressionAlgorithm, GrpcCompressionConfig, GrpcCompressionMode, GrpcConfig, ReleaseSpec,
    RuntimeConfig, SecurityConfig,
};
use plexspaces_test_utils::test_db::TestDb;

use super::test_helpers::{start_node_until_listening, RunningNode};

/// `SystemService.Shutdown`: it stops the node, so the sweeps below do not call it.
const SHUTDOWN_METHOD: &str = "/plexspaces.system.v1.SystemService/Shutdown";

struct StartedNode {
    port: u16,
    _running: RunningNode,
    _node: Arc<Node>,
    _db: TestDb,
}

/// Starts a node with authentication off and the given `runtime.grpc.compression`.
async fn start_node(name: &str, mode: GrpcCompressionMode) -> StartedNode {
    let db = TestDb::new();
    let port = reserve_free_port();
    let node = Arc::new(
        NodeBuilder::new(name)
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .build()
            .await,
    );
    node.set_release_spec(ReleaseSpec {
        name: name.to_string(),
        runtime: Some(RuntimeConfig {
            // The private database: a spec without one makes the node open the home database.
            db: db.release_spec().runtime.and_then(|runtime| runtime.db),
            security: Some(SecurityConfig {
                disable_auth: true,
                ..Default::default()
            }),
            grpc: Some(GrpcConfig {
                compression: Some(GrpcCompressionConfig {
                    mode: mode as i32,
                    algorithm: GrpcCompressionAlgorithm::GrpcCompressionAlgorithmGzip as i32,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;

    let running = start_node_until_listening(node.clone())
        .await
        .expect("the node starts");
    StartedNode {
        port,
        _running: running,
        _node: node,
        _db: db,
    }
}

/// Method paths whose service refused the request's `grpc-encoding: gzip`.
async fn paths_refusing_gzip(node: &StartedNode) -> BTreeSet<&'static str> {
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let mut refused = BTreeSet::new();
    for path in classified_paths() {
        // The probe sends a well-formed empty message, so the handler runs; this one would stop
        // the node under test. The system service is still covered by its other methods.
        if path == SHUTDOWN_METHOD {
            continue;
        }
        let response = h2
            .post(format!("http://127.0.0.1:{}{path}", node.port))
            .header("content-type", "application/grpc")
            .header("grpc-encoding", "gzip")
            // An empty, uncompressed message frame: only the encoding header matters.
            .body(vec![0u8; 5])
            .send()
            .await
            .unwrap();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        };
        if header("grpc-status") == "12"
            && header("grpc-message").ends_with("which%20isn't%20supported")
        {
            refused.insert(path);
        }
    }
    refused
}

#[tokio::test]
async fn every_registered_service_accepts_compressed_requests_when_enabled() {
    let off = start_node(
        "compression-off",
        GrpcCompressionMode::GrpcCompressionModeOff,
    )
    .await;
    let served = paths_refusing_gzip(&off).await;
    // Without compression the registered services refuse the encoding, which tells us which
    // of the classified methods the node really serves.
    assert!(
        served.len() > 100,
        "the node serves the policy table: {}",
        served.len()
    );

    let on = start_node(
        "compression-accept",
        GrpcCompressionMode::GrpcCompressionModeAcceptOnly,
    )
    .await;
    let still_refusing = paths_refusing_gzip(&on).await;
    assert!(
        still_refusing.is_empty(),
        "services that did not accept compressed requests: {still_refusing:?}"
    );
}

/// A compressed request that inflates past the 5 MiB limit of the service is refused while it is
/// decompressed: a few KiB on the wire must not make the node allocate the inflated body.
/// `ApplicationService` is the service the limit is set for (the module-hosting services have
/// their own, larger one).
#[tokio::test]
async fn a_compressed_request_that_inflates_past_the_service_limit_is_refused() {
    use plexspaces_proto::application::v1::application_service_client::ApplicationServiceClient;
    use plexspaces_proto::application::v1::ListApplicationsRequest;
    use tonic::codec::CompressionEncoding;

    const SERVICE_LIMIT: usize = 5 * 1024 * 1024;
    let node = start_node(
        "compression-bound",
        GrpcCompressionMode::GrpcCompressionModeAcceptOnly,
    )
    .await;
    let mut client = ApplicationServiceClient::connect(format!("http://127.0.0.1:{}", node.port))
        .await
        .expect("the node accepts connections")
        .send_compressed(CompressionEncoding::Gzip);

    // Control: under the limit the body is decoded (whatever the handler then says), so the
    // refusal below comes from the bound and not from compression being unusable.
    let under = ListApplicationsRequest {
        request_id: "a".repeat(SERVICE_LIMIT / 2),
        ..Default::default()
    };
    // Decoded: the handler answers, or request validation refuses the oversized id.
    let decoded = client.list_applications(under).await;
    assert!(
        matches!(&decoded, Ok(_))
            || matches!(&decoded, Err(s) if s.code() == tonic::Code::InvalidArgument),
        "{decoded:?}"
    );

    let inflated = ListApplicationsRequest {
        request_id: "a".repeat(SERVICE_LIMIT + 1024 * 1024),
        ..Default::default()
    };
    let refusal = client
        .list_applications(inflated)
        .await
        .expect_err("the inflated body is refused");

    assert_eq!(
        refusal.code(),
        tonic::Code::ResourceExhausted,
        "{refusal:?}"
    );
}
