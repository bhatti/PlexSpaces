// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Real `Node::start` wiring with authentication ON: startup refusals and the gRPC auth layer
// in front of every registered service (native gRPC and gRPC-Web).

use std::sync::Arc;

use plexspaces_test_utils::net::reserve_free_port;

use plexspaces_grpc_middleware::jwt::{sign_jwt_with_keypair, JwtClaims};
use plexspaces_grpc_middleware::JwtKeyPair;
use plexspaces_node::grpc_auth::classified_paths;
use plexspaces_node::{Node, NodeBuilder, NodeError};
use plexspaces_proto::node::v1::SecurityConfig;
use plexspaces_proto::security::v1::JwtConfig;
use plexspaces_test_utils::test_db::TestDb;
use serial_test::serial;

use plexspaces_proto::application::v1::{application_service_client, ListApplicationsRequest};
use plexspaces_proto::object_registry::v1::{
    object_registry_client, DiscoverRequest, LookupRequest, ObjectRegistration, ObjectType,
};

use super::test_helpers::{capture_logs, start_node_until_listening, RunningNode, HANG_GUARD};

pub(super) struct AuthNode {
    pub(super) node: Arc<Node>,
    pub(super) port: u16,
    pub(super) key: JwtKeyPair,
    pub(super) db: TestDb,
    _dir: tempfile::TempDir,
}

/// A node with authentication enabled (not started). `key_file` decides whether a persistent
/// JWT key is configured; `allow_insecure` is `allow_insecure_node_transport`.
pub(super) async fn auth_node(name: &str, key_file: bool, allow_insecure: bool) -> AuthNode {
    auth_node_with(name, key_file, allow_insecure, None).await
}

/// Like [`auth_node`], on a node built from `release` (e.g. an actor quota) when given.
pub(super) async fn auth_node_with(
    name: &str,
    key_file: bool,
    allow_insecure: bool,
    release: Option<plexspaces_proto::node::v1::ReleaseSpec>,
) -> AuthNode {
    let db = TestDb::new();
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("jwt-es256.pem");
    let key = JwtKeyPair::load_or_generate(&key_path).unwrap();
    let port = reserve_free_port();
    let mut builder = NodeBuilder::new(name);
    // The release spec goes first: the db connection is merged into it, not the other way round.
    if let Some(release) = release {
        builder = builder.with_release_spec(release);
    }
    let node = Arc::new(
        builder
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .build()
            .await,
    );
    super::test_helpers::set_node_security(
        &node,
        SecurityConfig {
            disable_auth: false,
            jwt: key_file.then(|| JwtConfig {
                private_key_file: key_path.to_string_lossy().to_string(),
                ..Default::default()
            }),
            allow_insecure_node_transport: allow_insecure,
            ..Default::default()
        },
    )
    .await;
    AuthNode {
        node,
        port,
        key,
        db,
        _dir: dir,
    }
}

/// Starts the node and returns once it is ready, or its start error. The server runs as long as
/// the returned guard is held.
pub(super) async fn start(auth: &AuthNode) -> Result<RunningNode, NodeError> {
    start_node_until_listening(auth.node.clone()).await
}

#[tokio::test]
#[serial]
async fn start_refuses_to_run_with_auth_but_without_a_persistent_jwt_key() {
    let auth = auth_node("startup-nokey", false, true).await;

    let error = start(&auth).await.unwrap_err();

    assert!(
        matches!(&error, NodeError::ConfigError(m) if m.contains("JWT key")),
        "{error}"
    );
}

/// Gives the node a seed node, i.e. a peer it would send its node token to.
async fn add_seed_node(auth: &AuthNode) {
    let locator = auth.node.service_locator();
    let mut config = locator.get_node_config().await.expect("node config");
    config.cluster_seed_nodes = vec!["127.0.0.1:1".to_string()];
    locator.register_node_config(config).await;
}

#[tokio::test]
#[serial]
async fn start_refuses_to_send_the_node_token_over_plaintext_without_the_opt_in() {
    let auth = auth_node("startup-plaintext", true, false).await;
    add_seed_node(&auth).await;

    let error = start(&auth).await.unwrap_err();

    assert!(
        matches!(&error, NodeError::ConfigError(m) if m.contains("plaintext")),
        "{error}"
    );
}

#[tokio::test]
#[serial]
async fn a_node_without_seed_nodes_needs_neither_tls_nor_the_plaintext_opt_in() {
    // A lone node dials no configured peer, so it never has a node token to send; the
    // connection manager's interceptor still refuses to send one over plaintext.
    let auth = auth_node("startup-lone", true, false).await;

    let _running = start(&auth)
        .await
        .expect("a lone node starts with auth on and no TLS");
}

/// Points the node's JWT config at `key_path`, which need not exist.
async fn use_key_file(auth: &AuthNode, key_path: &std::path::Path) {
    super::test_helpers::set_node_security(
        &auth.node,
        SecurityConfig {
            disable_auth: false,
            jwt: Some(JwtConfig {
                private_key_file: key_path.to_string_lossy().to_string(),
                ..Default::default()
            }),
            allow_insecure_node_transport: true,
            ..Default::default()
        },
    )
    .await;
}

#[tokio::test]
#[serial]
async fn start_refuses_to_generate_a_missing_key_file_when_the_node_has_seed_nodes() {
    let auth = auth_node("startup-seeds-nokeyfile", true, true).await;
    add_seed_node(&auth).await;
    let missing = auth._dir.path().join("absent-jwt-es256.pem");
    use_key_file(&auth, &missing).await;

    let error = start(&auth).await.unwrap_err();

    let named = missing.to_string_lossy().to_string();
    assert!(
        matches!(&error, NodeError::ConfigError(m) if m.contains(&named)),
        "{error}"
    );
    assert!(
        !missing.exists(),
        "a clustered node must not create its own key"
    );
}

#[tokio::test]
#[serial]
async fn a_node_without_seed_nodes_still_generates_a_missing_key_file() {
    let auth = auth_node("startup-lone-nokeyfile", true, false).await;
    let missing = auth._dir.path().join("generated-jwt-es256.pem");
    use_key_file(&auth, &missing).await;

    let _running = start(&auth)
        .await
        .expect("a lone node may generate its key");

    assert!(missing.exists());
}

/// A node with the given auth switch and public-bind opt-in, listening on `listen_addr`
/// (`{port}` is replaced by a free port).
async fn unauthenticated_node(name: &str, listen_addr: &str, allow_public_bind: bool) -> AuthNode {
    let db = TestDb::new();
    let port = reserve_free_port();
    let node = Arc::new(
        NodeBuilder::new(name)
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(listen_addr.replace("{port}", &port.to_string()))
            .build()
            .await,
    );
    super::test_helpers::set_node_security(
        &node,
        SecurityConfig {
            disable_auth: true,
            allow_unauthenticated_public_bind: allow_public_bind,
            ..Default::default()
        },
    )
    .await;
    AuthNode {
        node,
        port,
        key: JwtKeyPair::generate_es256().unwrap(),
        db,
        _dir: tempfile::tempdir().unwrap(),
    }
}

#[tokio::test]
#[serial]
async fn disabled_auth_on_a_loopback_bind_starts() {
    let auth = unauthenticated_node("startup-open-loopback", "127.0.0.1:{port}", false).await;

    let _running = start(&auth).await.expect("loopback needs no opt-in");
}

#[tokio::test]
#[serial]
async fn disabled_auth_on_a_public_bind_is_refused_without_the_opt_in() {
    let auth = unauthenticated_node("startup-open-public", "0.0.0.0:{port}", false).await;

    let error = start(&auth).await.unwrap_err();

    assert!(
        matches!(&error, NodeError::ConfigError(m) if m.contains("allow_unauthenticated_public_bind")),
        "{error}"
    );
}

#[tokio::test]
#[serial]
async fn disabled_auth_on_a_public_bind_starts_with_the_explicit_opt_in_and_warns() {
    let auth = unauthenticated_node("startup-open-optin", "0.0.0.0:{port}", true).await;
    let (logs, _subscriber) = capture_logs();

    let _running = start(&auth)
        .await
        .expect("the opt-in allows a public unauthenticated bind");

    let output = logs.output();
    assert!(output.contains("AUTHENTICATION IS DISABLED"), "{output}");
}

#[tokio::test]
#[serial]
async fn the_auth_switch_is_frozen_when_the_node_starts() {
    let auth = auth_node("startup-frozen", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let locator = auth.node.service_locator();
    assert!(!locator.is_auth_disabled().await);

    // Neither a later security config nor the environment-backed live reading can switch the
    // running node's handlers to "auth disabled" while its gRPC layer enforces auth.
    locator
        .register_security_config(SecurityConfig {
            disable_auth: true,
            ..Default::default()
        })
        .await.expect("valid security config");
    assert!(!locator.is_auth_disabled().await);
}

#[tokio::test]
#[serial]
async fn every_classified_method_exists_on_the_real_server() {
    // Auth is off so the policy layer lets every request through to the routers: a path that
    // names no service or method there is answered UNIMPLEMENTED (12) by the generated server.
    let db = TestDb::new();
    let port = reserve_free_port();
    let node = Arc::new(
        NodeBuilder::new("startup-routes")
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .with_auth_disabled()
            .build()
            .await,
    );
    let auth = AuthNode {
        node,
        port,
        key: JwtKeyPair::generate_es256().unwrap(),
        db,
        _dir: tempfile::tempdir().unwrap(),
    };
    let _running = start(&auth).await.expect("an auth-disabled node starts");

    let base = format!("http://127.0.0.1:{port}");
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    // Per service: (methods the server routes, methods it answers UNIMPLEMENTED). A service the
    // node does not register in this setup (blob storage, dashboard) is unrouted as a whole;
    // for any service it does register, every classified method must be routed.
    let mut routed: std::collections::BTreeMap<String, (usize, Vec<String>)> = Default::default();
    for path in classified_paths() {
        let response = h2
            .post(format!("{base}{path}"))
            .header("content-type", "application/grpc")
            .send()
            .await
            .unwrap();
        // The generated router answers an unknown path with a bare UNIMPLEMENTED; a handler
        // that is itself unimplemented says why in `grpc-message`.
        let unimplemented = response
            .headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok())
            == Some("12")
            && !response.headers().contains_key("grpc-message");
        let service = path.rsplit_once('/').unwrap().0.to_string();
        let entry = routed.entry(service).or_default();
        if unimplemented {
            entry.1.push(path.to_string());
        } else {
            entry.0 += 1;
        }
    }
    for (service, (served, missing)) in &routed {
        assert!(
            *served == 0 || missing.is_empty(),
            "{service} is registered but the server does not route {missing:?}"
        );
    }
    // Exactly two classified services are not routed by this node: the Firecracker VM service
    // is built but never registered, and the blob service is registered only when blob
    // storage initializes, which this node (no blob backend) skips. Any other unrouted
    // service would be a classified service the node forgot to register.
    let unrouted: Vec<&str> = routed
        .iter()
        .filter(|(_, (served, _))| *served == 0)
        .map(|(service, _)| service.trim_start_matches('/'))
        .collect();
    assert_eq!(
        unrouted,
        vec![
            "plexspaces.firecracker.v1.FirecrackerVmService",
            "plexspaces.storage.v1.BlobService"
        ],
        "{routed:?}"
    );
}

/// A user token of `tenant-a` that reaches every namespace of its tenant (`"*"`).
pub(super) fn user_token(key: &JwtKeyPair, admin: bool) -> String {
    user_token_holding(key, admin, &["*"])
}

/// A user token of `tenant-a` that holds exactly `namespaces` (empty: none).
pub(super) fn user_token_holding(key: &JwtKeyPair, admin: bool, namespaces: &[&str]) -> String {
    tenant_token(key, "tenant-a", admin, namespaces)
}

/// A user token of `tenant_id` holding exactly `namespaces`, signed with the node's `key`.
pub(super) fn tenant_token(
    key: &JwtKeyPair,
    tenant_id: &str,
    admin: bool,
    namespaces: &[&str],
) -> String {
    let now = chrono::Utc::now().timestamp();
    sign_jwt_with_keypair(
        key,
        &JwtClaims {
            sub: "user-1".into(),
            exp: now + 600,
            iat: now,
            iss: "plexspaces".into(),
            aud: vec![],
            tenant_id: tenant_id.into(),
            roles: vec![],
            groups: vec![],
            is_admin: admin,
            namespaces: namespaces.iter().map(|ns| ns.to_string()).collect(),
            ..Default::default()
        },
    )
    .unwrap()
}

#[tokio::test]
#[serial]
async fn the_started_node_rejects_unauthenticated_calls_to_every_service_and_enforces_the_policy() {
    let auth = auth_node("startup-wired", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let grpc_status = |r: &reqwest::Response| {
        r.headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };

    let mut checked = 0;
    for path in classified_paths() {
        if path == "/grpc.health.v1.Health/Check" {
            continue;
        }
        // Native gRPC: trailers-only UNAUTHENTICATED (16).
        let response = h2
            .post(format!("{base}{path}"))
            .header("content-type", "application/grpc")
            .send()
            .await
            .unwrap();
        assert_eq!(grpc_status(&response).as_deref(), Some("16"), "{path}");
        // gRPC-Web: the same status plus HTTP 401.
        let response = h2
            .post(format!("{base}{path}"))
            .header("content-type", "application/grpc-web+proto")
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path}"
        );
        checked += 1;
    }
    assert!(checked > 100, "the whole policy table was exercised");

    // Liveness stays open.
    let open = h2
        .post(format!("{base}/grpc.health.v1.Health/Check"))
        .header("content-type", "application/grpc")
        .send()
        .await
        .unwrap();
    assert_ne!(grpc_status(&open).as_deref(), Some("16"));

    // A non-admin user is denied the control plane; the layer is in front of the handler.
    let member = user_token(&auth.key, false);
    let denied = h2
        .post(format!(
            "{base}/plexspaces.node.v1.NodeService/ConnectNodes"
        ))
        .header("content-type", "application/grpc")
        .bearer_auth(&member)
        .send()
        .await
        .unwrap();
    assert_eq!(grpc_status(&denied).as_deref(), Some("7"));

    // A cookie does not authenticate an RPC.
    let cookie = h2
        .post(format!(
            "{base}/plexspaces.actor.v1.ActorService/ListActors"
        ))
        .header("content-type", "application/grpc")
        .header("cookie", format!("plexspaces_token={member}"))
        .send()
        .await
        .unwrap();
    assert_eq!(grpc_status(&cookie).as_deref(), Some("16"));
}

#[tokio::test]
#[serial]
async fn the_shutdown_rpc_is_system_only_and_a_denied_call_does_not_stop_the_node() {
    let auth = auth_node("startup-shutdown-denied", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();

    // A tenant admin is still not the system: the policy layer answers PERMISSION_DENIED (7)
    // before the handler could start the shutdown.
    for admin in [false, true] {
        let denied = h2
            .post(format!(
                "{base}/plexspaces.system.v1.SystemService/Shutdown"
            ))
            .header("content-type", "application/grpc")
            .bearer_auth(user_token(&auth.key, admin))
            .send()
            .await
            .unwrap();
        let status = denied
            .headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok());
        assert_eq!(status, Some("7"), "admin={admin}");
    }

    // The node never started its shutdown, so a caller that asks for it starts the first one.
    use plexspaces_service_traits::NodeShutdown;
    assert!(
        auth.node.shutdown_in_background(),
        "no denied call started a shutdown"
    );
    tokio::time::timeout(HANG_GUARD, auth.node.shutdown(HANG_GUARD))
        .await
        .expect("the shutdown did not finish")
        .expect("the shutdown succeeded");
}

/// The namespace grant is enforced by the layer of a started node: a header namespace outside
/// the token is `PERMISSION_DENIED` (7) before any handler, one inside gets past it, and a
/// forged grant header makes no difference.
#[tokio::test]
#[serial]
async fn a_started_node_refuses_a_namespace_outside_the_token_grant() {
    let auth = auth_node("startup-namespace-grant", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let restricted = user_token_holding(&auth.key, false, &["team-a"]);
    let call = |namespace: &'static str, token: String| {
        h2.post(format!(
            "{base}/plexspaces.actor.v1.ActorService/ListActors"
        ))
        .header("content-type", "application/grpc")
        .header("x-namespace", namespace)
        .header("x-allowed-namespaces", "*")
        .bearer_auth(token)
        .send()
    };

    let outside = call("team-b", restricted.clone()).await.unwrap();
    assert_eq!(outside.headers()["grpc-status"], "7");
    let message = outside.headers()["grpc-message"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        !message.contains("team-a"),
        "the grant is not listed: {message}"
    );

    let inside = call("team-a", restricted).await.unwrap();
    assert_ne!(inside.headers()["grpc-status"], "7");
    assert_ne!(inside.headers()["grpc-status"], "16");

    let none = call("team-a", user_token_holding(&auth.key, false, &[]))
        .await
        .unwrap();
    assert_eq!(
        none.headers()["grpc-status"],
        "7",
        "a token without namespaces reaches none"
    );
}

/// An application that starts and stops without doing anything; its name is its namespace.
struct Idle(&'static str);

#[async_trait::async_trait]
impl plexspaces_application::Application for Idle {
    fn name(&self) -> &str {
        self.0
    }
    fn version(&self) -> &str {
        "1.0.0"
    }
    async fn start(
        &mut self,
        _node: Arc<dyn plexspaces_application::ApplicationNode>,
    ) -> Result<(), plexspaces_application::ApplicationError> {
        Ok(())
    }
    async fn stop(
        &mut self,
        _limit: std::time::Duration,
    ) -> Result<(), plexspaces_application::ApplicationError> {
        Ok(())
    }
}

/// `message` as a client sends it with `token`, naming `namespace` ("" = none) in `x-namespace`
/// and forging a wildcard grant header, which the layer must strip.
pub(super) fn with_token<T>(message: T, token: &str, namespace: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    let metadata = request.metadata_mut();
    metadata.insert("authorization", format!("Bearer {token}").parse().unwrap());
    metadata.insert("x-allowed-namespaces", "*".parse().unwrap());
    if !namespace.is_empty() {
        metadata.insert("x-namespace", namespace.parse().unwrap());
    }
    request
}

/// A started node of tenant `tenant-a` holding an actor and an application in each of the
/// namespaces `team-a` and `team-b`, with gRPC clients and the three tokens of the tests below.
struct TwoNamespaces {
    _auth: AuthNode,
    _running: RunningNode,
    objects: object_registry_client::ObjectRegistryClient<tonic::transport::Channel>,
    applications: application_service_client::ApplicationServiceClient<tonic::transport::Channel>,
    /// Holds `team-a` only.
    restricted: String,
    /// Holds `*`.
    wildcard: String,
    /// Holds no namespace.
    nothing: String,
}

async fn two_namespaces(name: &str) -> TwoNamespaces {
    use plexspaces_actor::ServiceLocator as _;
    use plexspaces_common::{RequestContext, RequestContextExt};

    let auth = auth_node(name, true, true).await;
    let running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let registry = auth
        .node
        .service_locator()
        .get_object_registry()
        .await
        .expect("registry");
    for namespace in ["team-a", "team-b"] {
        let ctx = RequestContext::new_without_auth("tenant-a".to_string(), namespace.to_string());
        let worker = ObjectRegistration {
            object_id: "worker-1".to_string(),
            object_type: ObjectType::ObjectTypeActor as i32,
            tenant_id: "tenant-a".to_string(),
            namespace: namespace.to_string(),
            grpc_address: "http://127.0.0.1:1".to_string(),
            ..Default::default()
        };
        registry.register(&ctx, worker).await.unwrap();
        auth.node
            .application_manager()
            .register(&ctx, Box::new(Idle(namespace)))
            .await
            .unwrap();
    }
    let channel = tonic::transport::Channel::from_shared(format!("http://127.0.0.1:{}", auth.port))
        .unwrap()
        .connect()
        .await
        .unwrap();
    TwoNamespaces {
        objects: object_registry_client::ObjectRegistryClient::new(channel.clone()),
        applications: application_service_client::ApplicationServiceClient::new(channel),
        restricted: user_token_holding(&auth.key, false, &["team-a"]),
        wildcard: user_token_holding(&auth.key, false, &["*"]),
        nothing: user_token_holding(&auth.key, false, &[]),
        _auth: auth,
        _running: running,
    }
}

fn lookup_of_worker() -> LookupRequest {
    LookupRequest {
        object_id: "worker-1".to_string(),
        object_type: ObjectType::ObjectTypeActor as i32,
        ..Default::default()
    }
}

fn discover_actors() -> DiscoverRequest {
    DiscoverRequest {
        object_type: ObjectType::ObjectTypeActor as i32,
        page_size: 100,
        ..Default::default()
    }
}

fn namespaces_of(rows: Vec<ObjectRegistration>) -> Vec<String> {
    let mut namespaces: Vec<String> = rows.into_iter().map(|row| row.namespace).collect();
    namespaces.sort();
    namespaces
}

/// Point reads over real gRPC: a namespace outside the grant, or none at all, is
/// `PERMISSION_DENIED` before any row is looked at; the grant decides, not what the client says.
#[tokio::test]
#[serial]
async fn a_registry_lookup_is_refused_outside_the_tokens_grant_and_finds_inside_it() {
    // The fixture is kept whole: dropping it stops the node.
    let fixture = two_namespaces("startup-restricted-lookup").await;
    let mut objects = fixture.objects.clone();
    let (restricted, wildcard) = (&fixture.restricted, &fixture.wildcard);
    let nothing = &fixture.nothing;
    let lookup = lookup_of_worker();

    let own = objects
        .lookup(with_token(lookup.clone(), &restricted, "team-a"))
        .await
        .unwrap();
    let found = own.into_inner();
    assert!(found.found);
    assert_eq!(found.registration.unwrap().namespace, "team-a");
    for namespace in ["team-b", ""] {
        let denied = objects
            .lookup(with_token(lookup.clone(), &restricted, namespace))
            .await;
        assert_eq!(
            denied.unwrap_err().code(),
            tonic::Code::PermissionDenied,
            "{namespace:?}"
        );
    }
    let other = objects
        .lookup(with_token(lookup.clone(), &wildcard, "team-b"))
        .await
        .unwrap();
    assert_eq!(other.into_inner().registration.unwrap().namespace, "team-b");
    for namespace in ["team-a", "team-b", ""] {
        let denied = objects
            .lookup(with_token(lookup.clone(), &nothing, namespace))
            .await;
        assert_eq!(
            denied.unwrap_err().code(),
            tonic::Code::PermissionDenied,
            "{namespace:?}"
        );
    }
}

/// Tenant-wide lists over real gRPC show each token exactly the namespaces it holds, and a token
/// that holds none sees nothing.
#[tokio::test]
#[serial]
async fn registry_and_application_lists_show_each_token_only_its_namespaces() {
    let fixture = two_namespaces("startup-restricted-lists").await;
    let (mut objects, mut applications) = (fixture.objects.clone(), fixture.applications.clone());

    for (label, token, visible) in [
        ("restricted", &fixture.restricted, vec!["team-a"]),
        ("wildcard", &fixture.wildcard, vec!["team-a", "team-b"]),
        ("no grant", &fixture.nothing, vec![]),
    ] {
        let rows = objects
            .discover(with_token(discover_actors(), token, ""))
            .await
            .unwrap();
        assert_eq!(
            namespaces_of(rows.into_inner().registrations),
            visible,
            "discover / {label}"
        );

        let listed = applications
            .list_applications(with_token(ListApplicationsRequest::default(), token, ""))
            .await
            .unwrap()
            .into_inner();
        let names: Vec<_> = listed
            .applications
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(names, visible, "list applications / {label}");
    }
}

/// A namespace named in the header or in the body that the grant does not hold is refused, never
/// answered with an empty list.
#[tokio::test]
#[serial]
async fn a_list_naming_a_namespace_outside_the_grant_is_refused_not_emptied() {
    let fixture = two_namespaces("startup-restricted-named").await;
    let (mut objects, mut applications) = (fixture.objects.clone(), fixture.applications.clone());
    let restricted = &fixture.restricted;

    let named = DiscoverRequest {
        namespace: "team-b".to_string(),
        ..discover_actors()
    };
    let denied = objects.discover(with_token(named, &restricted, "")).await;
    assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
    let denied = objects
        .discover(with_token(discover_actors(), &restricted, "team-b"))
        .await;
    assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
    let own_rows = objects
        .discover(with_token(discover_actors(), &restricted, "team-a"))
        .await;
    assert_eq!(
        namespaces_of(own_rows.unwrap().into_inner().registrations),
        ["team-a"]
    );
    let denied = applications
        .list_applications(with_token(
            ListApplicationsRequest::default(),
            &restricted,
            "team-b",
        ))
        .await;
    assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
}

#[tokio::test]
#[serial]
async fn http_metrics_and_node_listing_are_closed_to_other_tenants_on_a_started_node() {
    let auth = auth_node("startup-http-metrics", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let http = reqwest::Client::new();
    // The recorder is installed by the node, so series recorded now are exposed.
    metrics::counter!("plexspaces_isolation_http_total", "tenant_id" => "tenant-a").increment(1);
    metrics::counter!("plexspaces_isolation_http_total", "tenant_id" => "tenant-b").increment(1);
    metrics::gauge!("plexspaces_isolation_http_node_level").set(1.0);

    // The scrape endpoint is not anonymous any more.
    let anonymous = http.get(format!("{base}/metrics")).send().await.unwrap();
    assert_eq!(anonymous.status(), reqwest::StatusCode::UNAUTHORIZED);

    // A tenant's scrape token yields that tenant's series and nothing else.
    let body = http
        .get(format!("{base}/metrics"))
        .bearer_auth(user_token(&auth.key, false))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        body.contains("plexspaces_isolation_http_total{tenant_id=\"tenant-a\"} 1"),
        "{body}"
    );
    assert!(
        !body.contains("tenant-b"),
        "another tenant's series leaked: {body}"
    );
    assert!(
        !body.contains("plexspaces_isolation_http_node_level"),
        "node-level series leaked: {body}"
    );

    // The node list is cluster infrastructure: closed to every user token, admin or not.
    for admin in [false, true] {
        let response = http
            .get(format!("{base}/api/v1/nodes"))
            .bearer_auth(user_token(&auth.key, admin))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::FORBIDDEN,
            "admin={admin}"
        );
    }
}
