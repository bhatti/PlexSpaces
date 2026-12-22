// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Wire-level tests of gRPC compression: a real `GrpcHttpServerBuilder` server and a client
//! created through `GrpcConnectionManager`, with a layer that records the `grpc-encoding`
//! and `grpc-accept-encoding` headers that actually cross the wire.

use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use plexspaces_actor::{
    grpc_client, grpc_server, GrpcCompression, GrpcConnectionManager, ServiceType,
};
use plexspaces_grpc_middleware::GrpcHttpServerBuilder;
use plexspaces_proto::node::v1::{
    GrpcCompressionAlgorithm, GrpcCompressionConfig, GrpcCompressionMode,
};
use tonic_health::pb::HealthCheckRequest;

/// Headers of one call, as seen on the server side of the wire.
#[derive(Debug, Default, PartialEq, Eq)]
struct Wire {
    request_encoding: Option<String>,
    request_accept: Option<String>,
    response_encoding: Option<String>,
}

type Recorded = Arc<Mutex<Vec<Wire>>>;

fn header(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

async fn record(State(recorded): State<Recorded>, request: Request, next: Next) -> Response {
    let request_encoding = header(request.headers(), "grpc-encoding");
    let request_accept = header(request.headers(), "grpc-accept-encoding");
    let response = next.run(request).await;
    recorded.lock().unwrap().push(Wire {
        request_encoding,
        request_accept,
        response_encoding: header(response.headers(), "grpc-encoding"),
    });
    response
}

fn compression(mode: GrpcCompressionMode, algorithm: GrpcCompressionAlgorithm) -> GrpcCompression {
    GrpcCompression::from_config(Some(&GrpcCompressionConfig {
        mode: mode as i32,
        algorithm: algorithm as i32,
    }))
}

fn gzip(mode: GrpcCompressionMode) -> GrpcCompression {
    compression(mode, GrpcCompressionAlgorithm::GrpcCompressionAlgorithmGzip)
}

/// Serves the standard health service configured with `server`, behind the recording layer.
async fn serve(server: &GrpcCompression) -> (String, Recorded) {
    let recorded = Recorded::default();
    let (_reporter, health) = tonic_health::server::health_reporter();
    let layer_state = recorded.clone();
    let (listener, app) = GrpcHttpServerBuilder::new("127.0.0.1:0".parse().unwrap())
        .grpc_service(grpc_server!(health, server))
        .wrap_grpc_routes(move |routes| routes.layer(from_fn_with_state(layer_state, record)))
        .build()
        .await
        .unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, recorded)
}

/// One health check from a node whose manager uses `client`.
async fn check(
    server: GrpcCompression,
    client: GrpcCompression,
) -> (Result<(), tonic::Code>, Wire) {
    let (address, recorded) = serve(&server).await;
    let manager = GrpcConnectionManager::new(Some(1)).with_compression(client);
    let channel = manager
        .get_connection(ServiceType::ServiceNameNodeService, "peer", &address)
        .await
        .unwrap();
    let mut health = grpc_client!(tonic_health::pb::health_client::HealthClient, channel);
    let result = health
        .check(HealthCheckRequest {
            service: String::new(),
        })
        .await
        .map(|_| ())
        .map_err(|status| status.code());
    let wire = recorded
        .lock()
        .unwrap()
        .pop()
        .expect("the call reached the server");
    (result, wire)
}

fn wire(request: Option<&str>, accept: Option<&str>, response: Option<&str>) -> Wire {
    Wire {
        request_encoding: request.map(str::to_string),
        request_accept: accept.map(str::to_string),
        response_encoding: response.map(str::to_string),
    }
}

#[tokio::test]
async fn disabled_on_both_sides_sends_everything_uncompressed() {
    let (result, seen) = check(GrpcCompression::off(), GrpcCompression::off()).await;
    assert_eq!(result, Ok(()));
    assert_eq!(seen, wire(None, None, None));
}

#[tokio::test]
async fn enabled_on_both_sides_compresses_the_request_and_the_response() {
    let (result, seen) = check(
        gzip(GrpcCompressionMode::GrpcCompressionModeEnabled),
        gzip(GrpcCompressionMode::GrpcCompressionModeEnabled),
    )
    .await;
    assert_eq!(result, Ok(()));
    assert_eq!(
        seen,
        wire(Some("gzip"), Some("gzip,zstd,identity"), Some("gzip"))
    );
}

#[tokio::test]
async fn zstd_is_used_when_configured() {
    let zstd = compression(
        GrpcCompressionMode::GrpcCompressionModeEnabled,
        GrpcCompressionAlgorithm::GrpcCompressionAlgorithmZstd,
    );
    let (result, seen) = check(zstd.clone(), zstd).await;
    assert_eq!(result, Ok(()));
    assert_eq!(seen.request_encoding.as_deref(), Some("zstd"));
    // tonic answers with the first encoding the caller advertises, which the caller decodes.
    assert!(seen.response_encoding.is_some());
}

#[tokio::test]
async fn accept_only_nodes_compress_responses_but_not_requests() {
    let (result, seen) = check(
        gzip(GrpcCompressionMode::GrpcCompressionModeAcceptOnly),
        gzip(GrpcCompressionMode::GrpcCompressionModeAcceptOnly),
    )
    .await;
    assert_eq!(result, Ok(()));
    assert_eq!(seen.request_encoding, None);
    assert_eq!(seen.response_encoding.as_deref(), Some("gzip"));
}

#[tokio::test]
async fn a_peer_that_does_not_compress_still_interoperates() {
    // Compressing server, plain client: the client never advertised support, so the
    // response stays uncompressed.
    let (result, seen) = check(
        gzip(GrpcCompressionMode::GrpcCompressionModeEnabled),
        GrpcCompression::off(),
    )
    .await;
    assert_eq!(result, Ok(()));
    assert_eq!(seen, wire(None, None, None));

    // Plain server, accepting client: nothing is compressed in either direction.
    let (result, seen) = check(
        GrpcCompression::off(),
        gzip(GrpcCompressionMode::GrpcCompressionModeAcceptOnly),
    )
    .await;
    assert_eq!(result, Ok(()));
    assert_eq!(seen.request_encoding, None);
    assert_eq!(seen.response_encoding, None);
}

#[tokio::test]
async fn compressing_requests_to_a_peer_that_does_not_accept_them_is_refused() {
    // Why the rollout is two steps (ACCEPT_ONLY everywhere, then ENABLED): tonic cannot learn
    // that a server refuses compressed requests before sending one.
    let (result, _) = check(
        GrpcCompression::off(),
        gzip(GrpcCompressionMode::GrpcCompressionModeEnabled),
    )
    .await;
    assert_eq!(result, Err(tonic::Code::Unimplemented));
}
