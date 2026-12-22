// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Two in-process nodes over a real mutual-TLS handshake. Node 1 is a real `Node` whose
// node-to-node connection manager is built by production wiring from
// `runtime.security.mtls` (certificate files named in the release spec); node 2's NodeService is
// served by a tonic server that requires a client certificate signed by its CA.
//
// Certificates are minted per test by `CertificateGenerator` (nothing is committed). The
// manager verifies the server name `plexspaces.local`, so a valid set carries that SAN.
//
// Expired and not-yet-valid certificates are minted with
// `CertificateGenerator::generate_server_cert_valid_between`.
//
// The production node does not terminate TLS inbound (see docs/security.md), so the server half here is the tonic server, not a `Node`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use plexspaces_actor::{internal_request, ServiceLocator};
use plexspaces_grpc_middleware::CertificateGenerator;
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::node::v1::node_service_client::NodeServiceClient;
use plexspaces_proto::node::v1::node_service_server::NodeServiceServer;
use plexspaces_proto::node::v1::{
    PingRequest, PingResponse, ReleaseSpec, RuntimeConfig, SecurityConfig,
};
use plexspaces_proto::security::v1::MtlsConfig;
use plexspaces_services::node_service::NodeServiceImpl;
use plexspaces_test_utils::test_db::TestDb;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Certificate, ClientTlsConfig, Identity, Server, ServerTlsConfig};

/// The name the connection manager verifies the server certificate against.
const VERIFIED_NAME: &str = "plexspaces.local";

/// A CA and one certificate/key it signed, as files.
struct CertSet {
    _dir: tempfile::TempDir,
    ca: String,
    cert: String,
    key: String,
}

fn cert_set(san: &str) -> CertSet {
    let dir = tempfile::tempdir().unwrap();
    let paths = CertificateGenerator::new(dir.path())
        .unwrap()
        .generate_server_cert(san, vec![san.to_string()], None)
        .unwrap();
    cert_set_from(dir, paths)
}

/// Like [`cert_set`], but the certificate is valid only from `not_before` to `not_after`.
fn cert_set_valid_between(san: &str, not_before: SystemTime, not_after: SystemTime) -> CertSet {
    let dir = tempfile::tempdir().unwrap();
    let paths = CertificateGenerator::new(dir.path())
        .unwrap()
        .generate_server_cert_valid_between(san, vec![san.to_string()], not_before, not_after)
        .unwrap();
    cert_set_from(dir, paths)
}

fn cert_set_from(
    dir: tempfile::TempDir,
    paths: plexspaces_grpc_middleware::CertificatePaths,
) -> CertSet {
    let path = |p: &std::path::Path| p.to_str().unwrap().to_string();
    CertSet {
        ca: path(&paths.ca_cert),
        cert: path(&paths.server_cert),
        key: path(&paths.server_key),
        _dir: dir,
    }
}

/// Node 2: serves NodeService over TLS, trusting client certificates of `client_ca`.
struct Peer {
    address: String,
    /// Calls that reached the NodeService (passed the handshake).
    calls: Arc<AtomicUsize>,
    _node: Arc<Node>,
    _db: TestDb,
}

async fn serve_peer(server: &CertSet, client_ca: &CertSet) -> Peer {
    // tonic's TLS config needs a process-level provider before any manager has installed one.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("mtls-node2")
            .with_shared_db_connection_string(db.url())
            .build()
            .await,
    );
    let (host_metrics, process_sampler) = plexspaces_services::host_metrics::test_samplers();
    let nodes = NodeServiceImpl::new(
        node.service_locator(),
        "mtls-node2".to_string(),
        tokio::time::Instant::now(),
        host_metrics,
        process_sampler,
        std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let count_calls = tonic::service::InterceptorLayer::new(move |request: tonic::Request<()>| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(request)
    });
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(
            std::fs::read(&server.cert).unwrap(),
            std::fs::read(&server.key).unwrap(),
        ))
        .client_ca_root(Certificate::from_pem(std::fs::read(&client_ca.ca).unwrap()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("https://{}", listener.local_addr().unwrap());
    tokio::spawn(
        Server::builder()
            .tls_config(tls)
            .unwrap()
            .layer(count_calls)
            .add_service(NodeServiceServer::new(nodes))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    Peer {
        address,
        calls,
        _node: node,
        _db: db,
    }
}

/// Node 1 with outbound mTLS configured from the release spec: trusts `ca`, presents `cert`/`key`.
async fn node_with_mtls(ca: &str, cert: &str, key: &str) -> (Arc<Node>, TestDb) {
    let db = TestDb::new();
    let release = ReleaseSpec {
        name: "mtls-node1".to_string(),
        runtime: Some(RuntimeConfig {
            security: Some(SecurityConfig {
                mtls: Some(MtlsConfig {
                    enable_mtls: true,
                    ca_certificate_path: ca.to_string(),
                    server_certificate_path: cert.to_string(),
                    server_key_path: key.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let node = Arc::new(
        NodeBuilder::new("mtls-node1")
            .with_release_spec(release)
            .with_shared_db_connection_string(db.url())
            .build()
            .await,
    );
    (node, db)
}

fn ping_request() -> PingRequest {
    PingRequest {
        request_id: ulid::Ulid::new().to_string(),
        source_node_id: "mtls-node1".to_string(),
        sequence_number: 7,
        updates: vec![],
    }
}

/// Node 1 pings `address` through the pooled connection manager its production wiring built.
async fn ping_from(node1: &Node, address: &str) -> Result<PingResponse, tonic::Status> {
    let connections = node1
        .service_locator()
        .get_grpc_connection_manager()
        .await
        .unwrap();
    assert!(
        connections.has_mtls(),
        "the release spec's mtls section reached the manager"
    );
    let channel = connections
        .get_node_service_connection("mtls-node2", address)
        .await
        .unwrap();
    NodeServiceClient::new(channel)
        .ping(internal_request(ping_request()))
        .await
        .map(|response| response.into_inner())
}

#[tokio::test]
async fn a_node_with_a_certificate_of_the_peers_ca_reaches_the_peer() {
    let certs = cert_set(VERIFIED_NAME);
    let peer = serve_peer(&certs, &certs).await;
    let (node1, _db) = node_with_mtls(&certs.ca, &certs.cert, &certs.key).await;

    let response = ping_from(&node1, &peer.address)
        .await
        .expect("mutual TLS call succeeds");

    assert_eq!(response.node_id, "mtls-node2");
    assert_eq!(response.sequence_number, 7);
    assert_eq!(peer.calls.load(Ordering::SeqCst), 1);
}

/// The call of a client certificate the peer refuses. TLS 1.3 completes the client's handshake
/// first, so the peer's rejection arrives as a connection error on the first call, which tonic
/// reports as `Unknown`; the code is the contract, not tonic's rendering of the error.
fn assert_refused_at_handshake(status: &tonic::Status, peer: &Peer) {
    assert_eq!(status.code(), tonic::Code::Unknown, "{status}");
    assert_eq!(
        peer.calls.load(Ordering::SeqCst),
        0,
        "no call passed the handshake"
    );
}

#[tokio::test]
async fn a_node_whose_certificate_is_of_another_ca_is_refused_by_the_peer() {
    let cluster = cert_set(VERIFIED_NAME);
    let stranger = cert_set(VERIFIED_NAME);
    let peer = serve_peer(&cluster, &cluster).await;
    // Node 1 trusts the cluster CA (so it accepts the server) but presents the stranger's cert.
    let (node1, _db) = node_with_mtls(&cluster.ca, &stranger.cert, &stranger.key).await;

    let status = ping_from(&node1, &peer.address).await.unwrap_err();

    assert_refused_at_handshake(&status, &peer);
}

#[tokio::test]
async fn a_client_without_a_certificate_is_refused_by_the_peer() {
    let certs = cert_set(VERIFIED_NAME);
    let peer = serve_peer(&certs, &certs).await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    // Trusts the server's CA, but presents no identity.
    let channel = tonic::transport::Endpoint::from_shared(peer.address.clone())
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(std::fs::read(&certs.ca).unwrap()))
                .domain_name(VERIFIED_NAME),
        )
        .unwrap()
        .connect_lazy();

    let status = NodeServiceClient::new(channel)
        .ping(ping_request())
        .await
        .unwrap_err();

    assert_refused_at_handshake(&status, &peer);
}

#[tokio::test]
async fn a_node_refuses_a_peer_whose_certificate_does_not_name_the_verified_host() {
    // The server's certificate is valid and signed by the CA node 1 trusts, but for another name.
    let wrong_name = cert_set("other.example");
    let peer = serve_peer(&wrong_name, &wrong_name).await;
    let (node1, _db) = node_with_mtls(&wrong_name.ca, &wrong_name.cert, &wrong_name.key).await;

    let status = ping_from(&node1, &peer.address).await.unwrap_err();

    assert_eq!(status.code(), tonic::Code::Unavailable, "{status}");
    assert_eq!(
        peer.calls.load(Ordering::SeqCst),
        0,
        "node 1 never sent a call to the peer"
    );
}

const DAY: Duration = Duration::from_secs(86_400);

/// Node 1 trusts the server's CA and presents `client` (issued by the CA the peer trusts for
/// clients); the peer's server certificate is valid, so only the client certificate can fail.
async fn ping_with_client_certificate(
    client: &CertSet,
) -> (Result<PingResponse, tonic::Status>, Peer) {
    let server = cert_set(VERIFIED_NAME);
    let peer = serve_peer(&server, client).await;
    let (node1, _db) = node_with_mtls(&server.ca, &client.cert, &client.key).await;
    let result = ping_from(&node1, &peer.address).await;
    (result, peer)
}

#[tokio::test]
async fn a_node_with_an_expired_certificate_is_refused_by_the_peer() {
    let now = SystemTime::now();
    let expired = cert_set_valid_between(VERIFIED_NAME, now - 3 * DAY, now - DAY);

    let (result, peer) = ping_with_client_certificate(&expired).await;

    assert_refused_at_handshake(&result.unwrap_err(), &peer);
}

#[tokio::test]
async fn a_node_with_a_not_yet_valid_certificate_is_refused_by_the_peer() {
    let now = SystemTime::now();
    let future = cert_set_valid_between(VERIFIED_NAME, now + DAY, now + 3 * DAY);

    let (result, peer) = ping_with_client_certificate(&future).await;

    assert_refused_at_handshake(&result.unwrap_err(), &peer);
}

#[tokio::test]
async fn a_node_refuses_a_peer_whose_certificate_has_expired() {
    let now = SystemTime::now();
    // The expired server certificate chains to a CA node 1 trusts and names the verified host.
    let expired = cert_set_valid_between(VERIFIED_NAME, now - 3 * DAY, now - DAY);
    let clients = cert_set(VERIFIED_NAME);
    let peer = serve_peer(&expired, &clients).await;
    let (node1, _db) = node_with_mtls(&expired.ca, &clients.cert, &clients.key).await;

    let status = ping_from(&node1, &peer.address).await.unwrap_err();

    assert_eq!(status.code(), tonic::Code::Unavailable, "{status}");
    assert_eq!(
        peer.calls.load(Ordering::SeqCst),
        0,
        "node 1 never sent a call to the peer"
    );
}

#[tokio::test]
async fn a_node_does_not_trust_a_peer_whose_certificate_is_of_another_ca() {
    let cluster = cert_set(VERIFIED_NAME);
    let impostor = cert_set(VERIFIED_NAME);
    // The peer presents the impostor's certificate; node 1 trusts only the cluster CA.
    let peer = serve_peer(&impostor, &cluster).await;
    let (node1, _db) = node_with_mtls(&cluster.ca, &cluster.cert, &cluster.key).await;

    let status = ping_from(&node1, &peer.address).await.unwrap_err();

    assert_eq!(status.code(), tonic::Code::Unavailable, "{status}");
    assert_eq!(
        peer.calls.load(Ordering::SeqCst),
        0,
        "node 1 never sent a call to the impostor"
    );
}

/// Node 2 as a real node: `Node::start` with `inbound_tls: mtls` terminates TLS in its own
/// accept loop (not a hand-built tonic server), requiring client certificates of `client_ca`.
struct RealPeer {
    address: String,
    node: Arc<Node>,
    task: tokio::task::JoinHandle<Result<(), plexspaces_node::NodeError>>,
    _db: TestDb,
}

async fn start_real_peer(server: &CertSet, client_ca: &CertSet) -> RealPeer {
    use plexspaces_proto::security::v1::InboundTlsMode;
    let _ = rustls::crypto::ring::default_provider().install_default();
    // A free port: bound, read and released; nothing else in this test binary binds ephemeral
    // ports between the release and the node's own bind.
    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let db = TestDb::new();
    let release = ReleaseSpec {
        name: "mtls-node2".to_string(),
        runtime: Some(RuntimeConfig {
            security: Some(SecurityConfig {
                disable_auth: true,
                mtls: Some(MtlsConfig {
                    inbound_tls_mode: InboundTlsMode::InboundTlsModeMtls as i32,
                    ca_certificate_path: client_ca.ca.clone(),
                    server_certificate_path: server.cert.clone(),
                    server_key_path: server.key.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let node = Arc::new(
        NodeBuilder::new("mtls-node2")
            .with_release_spec(release)
            .with_shared_db_connection_string(db.url())
            .with_auth_disabled()
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .build()
            .await,
    );
    let task = tokio::spawn({
        let node = node.clone();
        async move { node.start().await }
    });
    node.wait_ready()
        .await
        .expect("the node with inbound mTLS becomes ready");
    RealPeer {
        address: format!("https://127.0.0.1:{port}"),
        node,
        task,
        _db: db,
    }
}

impl RealPeer {
    async fn stop(self) {
        self.node.shutdown(Duration::from_secs(5)).await.ok();
        let _ = self.task.await;
    }
}

#[tokio::test]
async fn a_real_node_with_inbound_mtls_serves_a_peer_with_a_certificate_of_its_ca() {
    let certs = cert_set(VERIFIED_NAME);
    let peer = start_real_peer(&certs, &certs).await;
    let (node1, _db) = node_with_mtls(&certs.ca, &certs.cert, &certs.key).await;

    let response = ping_from(&node1, &peer.address)
        .await
        .expect("mutual TLS call succeeds");

    assert_eq!(response.node_id, "mtls-node2");
    assert_eq!(response.sequence_number, 7);
    peer.stop().await;
}

#[tokio::test]
async fn a_real_node_with_inbound_mtls_refuses_a_peer_with_a_certificate_of_another_ca() {
    let cluster = cert_set(VERIFIED_NAME);
    let stranger = cert_set(VERIFIED_NAME);
    let peer = start_real_peer(&cluster, &cluster).await;
    let (node1, _db) = node_with_mtls(&cluster.ca, &stranger.cert, &stranger.key).await;

    let status = ping_from(&node1, &peer.address).await.unwrap_err();

    assert_eq!(status.code(), tonic::Code::Unknown, "{status}");
    peer.stop().await;
}
