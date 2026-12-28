// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// An embedder's gRPC service and HTTP route, registered through `NodeBuilder` with a role in its
// proto declaration, on a node with authentication ON: the declaration alone decides who may call,
// over gRPC and over HTTP, and the node's own policy table is not edited.

use std::convert::Infallible;
use std::sync::Arc;
use std::task::{Context, Poll};

use plexspaces_grpc_middleware::grpc_web;
use plexspaces_grpc_middleware::jwt::{sign_jwt_with_keypair, JwtClaims};
use plexspaces_grpc_middleware::JwtKeyPair;
use plexspaces_node::{Node, NodeBuilder, NodeError};
use plexspaces_proto::node::v1::SecurityConfig;
use plexspaces_proto::security::v1::JwtConfig;
use plexspaces_test_utils::net::reserve_free_port;
use plexspaces_test_utils::test_db::TestDb;
use serial_test::serial;
use tonic::body::Body;
use tonic::codegen::http::{Request, Response};

use super::test_helpers::{set_node_security, start_node_until_listening};

const SERVICE: &str = "test.embedder.v1.Operations";
const RESTART: &str = "/test.embedder.v1.Operations/Restart";

/// Descriptor set of `SERVICE` with one method declaring `access`, built with prost structs that
/// carry the option under its real field number (prost-types drops extensions when it encodes).
mod descriptors {
    use prost::Message;

    #[derive(Clone, PartialEq, Message)]
    struct Access {
        #[prost(int32, tag = "1")]
        user: i32,
        #[prost(string, repeated, tag = "2")]
        roles: Vec<String>,
        #[prost(int32, tag = "3")]
        node: i32,
        #[prost(uint32, tag = "4")]
        max_request_bytes: u32,
    }
    #[derive(Clone, PartialEq, Message)]
    struct MethodOptions {
        #[prost(message, optional, tag = "50100")]
        access: Option<Access>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct Method {
        #[prost(string, tag = "1")]
        name: String,
        #[prost(string, tag = "2")]
        input_type: String,
        #[prost(string, tag = "3")]
        output_type: String,
        #[prost(message, optional, tag = "4")]
        options: Option<MethodOptions>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct Service {
        #[prost(string, tag = "1")]
        name: String,
        #[prost(message, repeated, tag = "2")]
        method: Vec<Method>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct Empty {
        #[prost(string, tag = "1")]
        name: String,
    }
    #[derive(Clone, PartialEq, Message)]
    struct File {
        #[prost(string, tag = "1")]
        name: String,
        #[prost(string, tag = "2")]
        package: String,
        #[prost(message, repeated, tag = "4")]
        message_type: Vec<Empty>,
        #[prost(message, repeated, tag = "6")]
        service: Vec<Service>,
        #[prost(string, tag = "12")]
        syntax: String,
    }
    #[derive(Clone, PartialEq, Message)]
    struct Set {
        #[prost(message, repeated, tag = "1")]
        file: Vec<File>,
    }

    /// `user`: 1 public, 2 member, 3 tenant admin, 0 unspecified.
    pub(super) fn set(user: Option<i32>, roles: &[&str]) -> Vec<u8> {
        set_with(user, roles, 0, 0)
    }

    /// As `set`, also declaring the node access and request limit only the node's own protos may.
    pub(super) fn set_with(
        user: Option<i32>,
        roles: &[&str],
        node: i32,
        max_request_bytes: u32,
    ) -> Vec<u8> {
        Set {
            file: vec![File {
                name: "test/embedder.proto".into(),
                package: "test.embedder.v1".into(),
                message_type: vec![Empty { name: "Nothing".into() }],
                service: vec![Service {
                    name: "Operations".into(),
                    method: vec![Method {
                        name: "Restart".into(),
                        input_type: ".test.embedder.v1.Nothing".into(),
                        output_type: ".test.embedder.v1.Nothing".into(),
                        options: user.map(|user| MethodOptions {
                            access: Some(Access {
                                user,
                                roles: roles.iter().map(|r| r.to_string()).collect(),
                                node,
                                max_request_bytes,
                            }),
                        }),
                    }],
                }],
                syntax: "proto3".into(),
            }],
        }
        .encode_to_vec()
    }
}

/// A gRPC service that answers every call with an empty OK; what matters is who gets that far.
#[derive(Clone)]
struct Operations;

impl tonic::server::NamedService for Operations {
    const NAME: &'static str = SERVICE;
}

impl tower::Service<Request<Body>> for Operations {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Request<Body>) -> Self::Future {
        std::future::ready(Ok(Response::builder()
            .header("content-type", "application/grpc")
            .header("grpc-status", "0")
            .body(Body::empty())
            .expect("a static response")))
    }
}

struct Embedded {
    node: Arc<Node>,
    key: JwtKeyPair,
    port: u16,
    _db: TestDb,
    _dir: tempfile::TempDir,
}

/// A node with authentication on and the embedder's service and route registered (not started).
async fn embedded(descriptor_set: Vec<u8>, http_method: &str) -> Embedded {
    embedded_with(descriptor_set, http_method, None).await
}

/// [`embedded`] with the admin the node creates at start (`security.bootstrap_admin`).
async fn embedded_with(
    descriptor_set: Vec<u8>,
    http_method: &str,
    bootstrap_admin: Option<plexspaces_proto::node::v1::BootstrapAdmin>,
) -> Embedded {
    let db = TestDb::new();
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("jwt-es256.pem");
    let key = JwtKeyPair::load_or_generate(&key_path).unwrap();
    let port = reserve_free_port();
    let node = Arc::new(
        NodeBuilder::new("embedder-auth")
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .with_grpc_service(descriptor_set, |mount| mount.service(grpc_web(Operations)))
            .with_http_route(
                http_method,
                axum::Router::new()
                    .route("/embedder/restart", axum::routing::post(|| async { "ok" })),
            )
            .build()
            .await,
    );
    set_node_security(
        &node,
        SecurityConfig {
            disable_auth: false,
            jwt: Some(JwtConfig {
                private_key_file: key_path.to_string_lossy().to_string(),
                ..Default::default()
            }),
            allow_insecure_node_transport: true,
            bootstrap_admin,
            ..Default::default()
        },
    )
    .await;
    Embedded {
        node,
        key,
        port,
        _db: db,
        _dir: dir,
    }
}

fn token(key: &JwtKeyPair, roles: &[&str]) -> String {
    let now = chrono::Utc::now().timestamp();
    sign_jwt_with_keypair(
        key,
        &JwtClaims {
            sub: "user-1".into(),
            exp: now + 600,
            iat: now,
            iss: "plexspaces".into(),
            tenant_id: "tenant-a".into(),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            namespaces: vec!["*".into()],
            ..Default::default()
        },
    )
    .unwrap()
}

#[tokio::test]
#[serial]
async fn a_role_declared_in_the_proto_decides_who_may_call_over_grpc_and_http() {
    let setup = embedded(descriptors::set(Some(2), &["operator"]), RESTART).await;
    let _running = start_node_until_listening(setup.node.clone())
        .await
        .expect("a node with an embedder service starts");
    let base = format!("http://127.0.0.1:{}", setup.port);
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let grpc = |bearer: Option<String>| {
        let mut request = h2
            .post(format!("{base}{RESTART}"))
            .header("content-type", "application/grpc");
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        async move {
            let response = request.send().await.unwrap();
            response
                .headers()
                .get("grpc-status")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        }
    };
    let operator = token(&setup.key, &["operator"]);
    let other = token(&setup.key, &["viewer"]);

    assert_eq!(grpc(None).await.as_deref(), Some("16"), "no token");
    assert_eq!(grpc(Some(other.clone())).await.as_deref(), Some("7"), "wrong role");
    assert_eq!(
        grpc(Some(token(&setup.key, &[]))).await.as_deref(),
        Some("7"),
        "no role"
    );
    assert_eq!(grpc(Some(operator.clone())).await.as_deref(), Some("0"), "the role");

    let http = |bearer: Option<String>| {
        let mut request = h2.post(format!("{base}/embedder/restart"));
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        async move { request.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(http(None).await, 401, "no token");
    assert_eq!(http(Some(other)).await, 403, "wrong role");
    assert_eq!(http(Some(operator)).await, 200, "the role");
}

#[tokio::test]
#[serial]
async fn a_method_that_declares_no_access_stops_the_node_from_starting() {
    let setup = embedded(descriptors::set(None, &[]), RESTART).await;
    let error = start_node_until_listening(setup.node.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, NodeError::ConfigError(m) if m.contains(RESTART) && m.contains("does not declare")),
        "{error}"
    );
}

/// Starts a node whose service declares `user`/`roles` and whose HTTP route names `http_method`,
/// and returns why it refused to start.
async fn start_error(user: Option<i32>, roles: &[&str], http_method: &str) -> String {
    let setup = embedded(descriptors::set(user, roles), http_method).await;
    match start_node_until_listening(setup.node.clone()).await {
        Err(NodeError::ConfigError(message)) => message,
        Err(other) => panic!("expected a ConfigError, got {other}"),
        Ok(_) => panic!("the node must refuse to start"),
    }
}

#[tokio::test]
#[serial]
async fn a_declaration_that_cannot_be_enforced_stops_the_node_from_starting() {
    assert!(start_error(Some(0), &[], RESTART).await.contains("declares no user access"));
    assert!(start_error(Some(7), &[], RESTART).await.contains("declares no user access"));
    assert!(start_error(Some(1), &["operator"], RESTART)
        .await
        .contains("cannot also require roles"));
    assert!(start_error(Some(2), &[""], RESTART).await.contains("invalid role"));
    assert!(start_error(Some(2), &["a,admin"], RESTART).await.contains("invalid role"));
}

#[tokio::test]
#[serial]
async fn an_embedder_cannot_declare_what_only_the_node_s_own_protos_may() {
    for (user, node, limit) in [(4, 0, 0), (2, 1, 0), (2, 2, 0), (2, 3, 0), (2, 0, 1 << 30)] {
        let setup = embedded(descriptors::set_with(Some(user), &[], node, limit), RESTART).await;
        match start_node_until_listening(setup.node.clone()).await {
            Err(NodeError::ConfigError(_)) => {}
            Err(other) => panic!("expected a ConfigError, got {other}"),
            Ok(_) => panic!("({user}, {node}, {limit}) must be refused"),
        }
    }
}

#[tokio::test]
#[serial]
async fn an_http_route_must_name_a_method_the_embedder_declares_and_that_needs_a_user() {
    // A built-in method is not the embedder's to borrow a policy from.
    let built_in = "/plexspaces.application.v1.ApplicationService/ListApplications";
    assert!(start_error(Some(2), &[], built_in).await.contains("which no service added"));
    assert!(start_error(Some(2), &[], "/test.embedder.v1.Operations/Missing")
        .await
        .contains("which no service added"));
    assert!(start_error(Some(1), &[], RESTART).await.contains("public method"));
}

/// With authentication on and no identity provider, the configured admin gets a first API
/// token through the node's normal token route, that token mints an `operator` token, and
/// revoking it closes both doors.
#[tokio::test]
#[serial]
async fn a_bootstrap_admin_mints_a_revocable_operator_token_without_an_identity_provider() {
    let setup = embedded_with(
        descriptors::set(Some(2), &["operator"]),
        RESTART,
        Some(plexspaces_proto::node::v1::BootstrapAdmin {
            email: "ops@example.com".into(),
            tenant_id: "acme".into(),
        }),
    )
    .await;
    let _running = start_node_until_listening(setup.node.clone())
        .await
        .expect("a node with a bootstrap admin starts");
    let base = format!("http://127.0.0.1:{}", setup.port);
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();

    // What `plexspaces token create` does: a short admin JWT from the key file, no user row needed.
    let now = chrono::Utc::now().timestamp();
    let cli = sign_jwt_with_keypair(
        &setup.key,
        &JwtClaims {
            sub: "plexspaces-cli".into(),
            exp: now + 300,
            iat: now,
            iss: "plexspaces".into(),
            tenant_id: "acme".into(),
            is_admin: true,
            roles: vec!["admin".into()],
            namespaces: vec!["*".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let found: serde_json::Value = h2
        .get(format!("{base}/api/v1/auth/users?email=ops%40example.com"))
        .bearer_auth(&cli)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(found["users"].as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found["users"][0]["admin"], true);
    let admin_id = found["users"][0]["user_id"].as_str().unwrap().to_string();

    let mint = |bearer: String, body: serde_json::Value| {
        let h2 = h2.clone();
        let url = format!("{base}/api/v1/auth/tokens");
        async move {
            let response = h2.post(url).bearer_auth(bearer).json(&body).send().await.unwrap();
            let status = response.status().as_u16();
            (status, response.json::<serde_json::Value>().await.unwrap())
        }
    };
    let (status, admin) = mint(
        cli.clone(),
        serde_json::json!({"name": "bootstrap", "user_id": admin_id, "roles": ["admin"], "namespaces": ["*"]}),
    )
    .await;
    assert_eq!(status, 200, "{admin}");
    let admin_token = admin["token"].as_str().unwrap().to_string();

    let (status, operator) = mint(
        admin_token.clone(),
        serde_json::json!({"name": "ci", "roles": ["operator"], "namespaces": ["*"]}),
    )
    .await;
    assert_eq!(status, 200, "{operator}");
    let operator_token = operator["token"].as_str().unwrap().to_string();
    let operator_id = operator["token_id"].as_str().unwrap().to_string();
    let (status, viewer) = mint(
        admin_token.clone(),
        serde_json::json!({"name": "viewer", "roles": ["viewer"], "namespaces": ["*"]}),
    )
    .await;
    assert_eq!(status, 200, "{viewer}");
    let viewer_token = viewer["token"].as_str().unwrap().to_string();

    let grpc = |bearer: String| {
        let request = h2
            .post(format!("{base}{RESTART}"))
            .header("content-type", "application/grpc")
            .bearer_auth(bearer);
        async move {
            request
                .send()
                .await
                .unwrap()
                .headers()
                .get("grpc-status")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        }
    };
    let http = |bearer: String| {
        let request = h2.post(format!("{base}/embedder/restart")).bearer_auth(bearer);
        async move { request.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(grpc(operator_token.clone()).await.as_deref(), Some("0"));
    assert_eq!(http(operator_token.clone()).await, 200);
    assert_eq!(grpc(viewer_token.clone()).await.as_deref(), Some("7"));
    assert_eq!(http(viewer_token).await, 403);

    // The admin sees the operator token in its own tenant listing (what `token list --user` does).
    let listed: serde_json::Value = h2
        .get(format!("{base}/api/v1/auth/tokens?user_id={admin_id}"))
        .bearer_auth(&cli)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = listed["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["token_id"].as_str())
        .collect();
    assert!(ids.contains(&operator_id.as_str()), "{listed}");

    let revoked = h2
        .delete(format!("{base}/api/v1/auth/tokens/{operator_id}"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status().as_u16(), 200);
    assert_eq!(grpc(operator_token.clone()).await.as_deref(), Some("16"));
    assert_eq!(http(operator_token).await, 401);
}
