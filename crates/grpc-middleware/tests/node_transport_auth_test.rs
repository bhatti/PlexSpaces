// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Wire-level tests of how the node token travels: a real TLS handshake against a server whose
//! certificate comes from a CA generated in the test, and plaintext servers, each recording the
//! `authorization` header that actually reaches it.
//!
//! The rule under test: the token is attached only when the connection really is TLS (or the
//! operator opted in for a configured seed), and a plaintext peer never receives it.

use std::sync::{Arc, Mutex};

use plexspaces_actor::{grpc_client, GrpcConnectionManager, NodeChannel, ServiceType};
use plexspaces_grpc_middleware::{
    validate_node_token, CertificateGenerator, JwtKeyPair, NodeTokenMinter,
};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Identity, Server, ServerTlsConfig};
use tonic_health::pb::HealthCheckRequest;

/// `authorization` headers (None: absent) of every call that reached the server.
type Seen = Arc<Mutex<Vec<Option<String>>>>;

struct Certs {
    _dir: tempfile::TempDir,
    ca: String,
    cert: String,
    key: String,
}

/// A CA and a server/client certificate valid for the name the connection manager verifies.
fn certs() -> Certs {
    let dir = tempfile::tempdir().unwrap();
    let paths = CertificateGenerator::new(dir.path())
        .unwrap()
        .generate_server_cert(
            "plexspaces.local",
            vec!["plexspaces.local".to_string()],
            None,
        )
        .unwrap();
    let path = |p: &std::path::Path| p.to_str().unwrap().to_string();
    Certs {
        ca: path(&paths.ca_cert),
        cert: path(&paths.server_cert),
        key: path(&paths.server_key),
        _dir: dir,
    }
}

/// Serves the health service, over TLS when `certs` is given, on an ephemeral port.
/// Returns the address clients dial.
async fn serve(certs: Option<&Certs>) -> (String, Seen) {
    // The server's TLS config needs a process-level provider before any manager has been built;
    // tests run in parallel, so none may rely on another test having installed it.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let seen = Seen::default();
    let recorder = seen.clone();
    let (_reporter, health) = tonic_health::server::health_reporter();
    let record = tonic::service::InterceptorLayer::new(move |request: tonic::Request<()>| {
        let header = request
            .metadata()
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_string());
        recorder.lock().unwrap().push(header);
        Ok(request)
    });
    let mut server = Server::builder();
    if let Some(certs) = certs {
        let identity = Identity::from_pem(
            std::fs::read(&certs.cert).unwrap(),
            std::fs::read(&certs.key).unwrap(),
        );
        server = server
            .tls_config(ServerTlsConfig::new().identity(identity))
            .unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(
        server
            .layer(record)
            .add_service(health)
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    (address, seen)
}

fn tls_manager(certs: &Certs) -> GrpcConnectionManager {
    // The same call `Node` makes; it also installs the rustls crypto provider the server needs.
    GrpcConnectionManager::new(Some(1))
        .with_mtls(&certs.ca, &certs.cert, &certs.key)
        .unwrap()
}

fn enable_node_auth(
    manager: &GrpcConnectionManager,
    key: &Arc<JwtKeyPair>,
    allow_insecure_transport: bool,
) {
    assert!(manager.enable_node_auth(
        Arc::new(NodeTokenMinter::new(key.clone(), "n1")),
        allow_insecure_transport
    ));
}

async fn check(manager: &GrpcConnectionManager, address: &str) -> Result<(), tonic::Code> {
    let channel: NodeChannel = manager
        .get_connection(ServiceType::ServiceNameNodeService, "peer", address)
        .await
        .unwrap();
    let mut health = grpc_client!(tonic_health::pb::health_client::HealthClient, channel);
    health
        .check(HealthCheckRequest {
            service: String::new(),
        })
        .await
        .map(|_| ())
        .map_err(|status| status.code())
}

fn key() -> Arc<JwtKeyPair> {
    Arc::new(JwtKeyPair::generate_es256().unwrap())
}

#[tokio::test]
async fn the_token_is_attached_over_a_real_tls_handshake() {
    let certs = certs();
    let (address, seen) = serve(Some(&certs)).await;
    let key = key();
    let manager = tls_manager(&certs);
    enable_node_auth(&manager, &key, false);

    // The stored address is `http://`-style; with TLS configured the manager must still dial TLS.
    assert_eq!(check(&manager, &format!("http://{address}")).await, Ok(()));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let bearer = seen[0].as_deref().expect("the token reached the TLS peer");
    let token = bearer.strip_prefix("Bearer ").expect("bearer scheme");
    assert_eq!(validate_node_token(&key, token).unwrap().sub, "node:n1");
}

#[tokio::test]
async fn a_tls_manager_never_sends_the_token_to_a_plaintext_peer() {
    let certs = certs();
    let (address, seen) = serve(None).await;
    let manager = tls_manager(&certs);
    enable_node_auth(&manager, &key(), false);

    assert_eq!(
        check(&manager, &address).await,
        Err(tonic::Code::Unavailable),
        "the TLS handshake with a plaintext peer fails"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "no request, and so no token, reached the plaintext peer"
    );
}

#[tokio::test]
async fn a_plaintext_manager_withholds_the_token_from_every_peer() {
    let certs = certs();
    for (address, seen) in [serve(None).await, serve(Some(&certs)).await] {
        let manager = GrpcConnectionManager::new(Some(1));
        enable_node_auth(&manager, &key(), false);
        assert_eq!(
            check(&manager, &address).await,
            Err(tonic::Code::Unauthenticated)
        );
        assert!(seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn with_the_insecure_opt_in_only_a_trusted_seed_gets_the_token_over_plaintext() {
    let (seed, seed_seen) = serve(None).await;
    let (stranger, stranger_seen) = serve(None).await;
    let manager = GrpcConnectionManager::new(Some(1));
    enable_node_auth(&manager, &key(), true);
    manager.trust_peer(&seed);

    assert_eq!(check(&manager, &seed).await, Ok(()));
    assert!(seed_seen.lock().unwrap()[0]
        .as_deref()
        .unwrap()
        .starts_with("Bearer "));

    assert_eq!(
        check(&manager, &stranger).await,
        Err(tonic::Code::Unauthenticated)
    );
    assert!(stranger_seen.lock().unwrap().is_empty());
}
