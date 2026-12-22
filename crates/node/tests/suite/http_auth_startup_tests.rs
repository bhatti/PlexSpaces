// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Real `Node::start` wiring: the HTTP API in front of the actors accepts, rejects and
// scopes requests by their JWT, with authentication on and off. These replace the HTTP auth
// tests that lived in the services integration tests, whose `node_runner` has no HTTP gateway
// and so always skipped them.

use std::sync::Arc;

use plexspaces_grpc_middleware::jwt::{sign_jwt_with_keypair, JwtClaims};
use plexspaces_grpc_middleware::JwtKeyPair;
use plexspaces_node::NodeBuilder;
use plexspaces_proto::security::v1::GetOrCreateByEmailRequest;
use plexspaces_services::user_service::{SqlUserRepository, UserRepository};
use plexspaces_test_utils::test_db::TestDb;
use reqwest::StatusCode;
use serial_test::serial;

use plexspaces_test_utils::net::reserve_free_port;

use super::grpc_auth_startup_tests::{auth_node, start, user_token, user_token_holding};
use super::test_helpers::{start_node_until_listening, RunningNode};

/// An HTTP route that needs an authenticated caller and answers from the claims alone.
const WHO_AM_I: &str = "/api/v1/auth/me";
/// The actor API route the HTTP auth tests have always targeted; the actor does not exist, so
/// what the handler answers is not the point, only whether the caller got past authentication.
const ACTOR_ROUTE: &str = "/api/v1/actors/default/test";

/// A started node with authentication switched off.
struct OpenNode {
    port: u16,
    _running: RunningNode,
    _db: TestDb,
}

async fn open_node(name: &str) -> OpenNode {
    let db = TestDb::new();
    let port = reserve_free_port();
    let node = Arc::new(
        NodeBuilder::new(name)
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .with_auth_disabled()
            .build()
            .await,
    );
    let running = start_node_until_listening(node)
        .await
        .expect("an auth-disabled node starts");
    OpenNode {
        port,
        _running: running,
        _db: db,
    }
}

fn claims(expires_in_secs: i64) -> JwtClaims {
    let now = chrono::Utc::now().timestamp();
    JwtClaims {
        sub: "user-1".into(),
        exp: now + expires_in_secs,
        iat: now - 10,
        iss: "plexspaces".into(),
        aud: vec![],
        tenant_id: "tenant-a".into(),
        roles: vec![],
        groups: vec![],
        is_admin: false,
        ..Default::default()
    }
}

/// Valid JWT: the caller is authenticated and its tenant comes from the token.
#[tokio::test]
#[serial]
async fn test_jwt_http_auth() {
    let auth = auth_node("http-jwt", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let http = reqwest::Client::new();
    let token = user_token(&auth.key, false);

    let me = http
        .get(format!("{base}{WHO_AM_I}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    let me: serde_json::Value = me.json().await.unwrap();
    assert_eq!(me["user_id"], "user-1");
    assert_eq!(me["tenant_id"], "tenant-a");

    let actor = http
        .get(format!("{base}{ACTOR_ROUTE}?action=get"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(
        ![StatusCode::UNAUTHORIZED, StatusCode::SERVICE_UNAVAILABLE].contains(&actor.status()),
        "a valid token got past authentication, got {}",
        actor.status()
    );
}

/// A restricted token reaches the actor service through the HTTP bridge with the right
/// namespace (the bridge forwards the verified grant, so the service accepts it) and is refused
/// by the auth middleware outside it, with a 403 that does not list the grant.
#[tokio::test]
#[serial]
async fn a_restricted_token_reaches_the_actor_service_through_the_bridge_only_in_its_namespaces() {
    let auth = auth_node("http-namespace-grant", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let http = reqwest::Client::new();
    let restricted = user_token_holding(&auth.key, false, &["team-a"]);

    for route in [
        "/api/v1/actors/team-a/test",
        "/api/v1/actors/team-a/test/ask",
    ] {
        let inside = http
            .get(format!("{base}{route}"))
            .bearer_auth(&restricted)
            .send()
            .await
            .unwrap();
        let status = inside.status();
        assert!(
            ![
                StatusCode::UNAUTHORIZED,
                StatusCode::FORBIDDEN,
                StatusCode::SERVICE_UNAVAILABLE
            ]
            .contains(&status),
            "{route}: a namespace of the grant reaches the service, got {status}"
        );
    }
    let outside = http
        .get(format!("{base}/api/v1/actors/team-b/test"))
        .bearer_auth(&restricted)
        .send()
        .await
        .unwrap();
    assert_eq!(outside.status(), StatusCode::FORBIDDEN);
    let body = outside.text().await.unwrap();
    assert!(!body.contains("team-a"), "the grant is not listed: {body}");

    // The same denial through the header source, and for a token that reaches nothing.
    let via_header = http
        .get(format!("{base}{WHO_AM_I}"))
        .bearer_auth(&restricted)
        .header("x-namespace", "team-b")
        .send()
        .await
        .unwrap();
    assert_eq!(via_header.status(), StatusCode::FORBIDDEN);
    let none = user_token_holding(&auth.key, false, &[]);
    let nothing = http
        .get(format!("{base}/api/v1/actors/team-a/test"))
        .bearer_auth(&none)
        .send()
        .await
        .unwrap();
    assert_eq!(nothing.status(), StatusCode::FORBIDDEN);
}

/// Authentication off: a request without a JWT is served (the tenant is given out of band).
#[tokio::test]
#[serial]
async fn test_http_auth_disabled_no_jwt_succeeds() {
    let node = open_node("http-auth-disabled").await;
    let base = format!("http://127.0.0.1:{}", node.port);
    let http = reqwest::Client::new();

    let me = http.get(format!("{base}{WHO_AM_I}")).send().await.unwrap();
    assert_eq!(me.status(), StatusCode::OK);

    let actor = http
        .get(format!("{base}{ACTOR_ROUTE}?tenant_id=tenant1"))
        .header("x-tenant-id", "tenant1")
        .send()
        .await
        .unwrap();
    assert_ne!(
        actor.status(),
        StatusCode::UNAUTHORIZED,
        "auth disabled: no 401 without a JWT"
    );
    assert_ne!(actor.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// Authentication on: a request without a JWT is refused with the stable reason and no
/// environment hint.
#[tokio::test]
#[serial]
async fn test_http_auth_enabled_no_jwt_fails() {
    let auth = auth_node("http-auth-enabled", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let http = reqwest::Client::new();

    for route in [WHO_AM_I, ACTOR_ROUTE] {
        let response = http.get(format!("{base}{route}")).send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{route}: {body}");
        assert!(body.contains("missing credential"), "{route}: {body}");
        assert!(
            !body.contains("PLEXSPACES"),
            "{route}: no environment hint: {body}"
        );
    }
}

/// Authentication on: tokens that are not valid are refused, whatever is wrong with them.
#[tokio::test]
#[serial]
async fn test_http_auth_invalid_token_rejected() {
    let auth = auth_node("http-invalid-token", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let http = reqwest::Client::new();

    let stranger = JwtKeyPair::generate_es256().unwrap();
    let valid = user_token(&auth.key, false);
    let mut tampered = valid.clone();
    tampered.pop();
    tampered.push(if valid.ends_with('A') { 'B' } else { 'A' });
    let candidates = [
        ("not a jwt", "garbage".to_string()),
        (
            "signed by another key",
            sign_jwt_with_keypair(&stranger, &claims(600)).unwrap(),
        ),
        (
            "expired",
            sign_jwt_with_keypair(&auth.key, &claims(-600)).unwrap(),
        ),
        ("tampered signature", tampered),
    ];
    for (what, token) in candidates {
        let response = http
            .get(format!("{base}{WHO_AM_I}"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
    }

    // The same route accepts the valid token, so the refusals above are about the tokens.
    let accepted = http
        .get(format!("{base}{WHO_AM_I}"))
        .bearer_auth(valid)
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
}

/// Authentication on: an API token works until it is revoked, and not afterwards.
#[tokio::test]
#[serial]
async fn test_http_auth_revoked_token_rejected() {
    let auth = auth_node("http-revoked-token", true, true).await;
    let _running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let base = format!("http://127.0.0.1:{}", auth.port);
    let http = reqwest::Client::new();
    // An API token belongs to a stored user.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", auth.db.path().display()))
        .await
        .unwrap();
    let (stored_user, _) = SqlUserRepository::new(pool)
        .get_or_create_by_email(&GetOrCreateByEmailRequest {
            email: "ci@example.com".to_string(),
            tenant_id: "tenant-a".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let user = sign_jwt_with_keypair(
        &auth.key,
        &JwtClaims {
            sub: stored_user.user_id,
            ..claims(600)
        },
    )
    .unwrap();

    let created = http
        .post(format!("{base}/api/v1/auth/tokens"))
        .bearer_auth(&user)
        .json(&serde_json::json!({ "name": "ci" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        created.status(),
        StatusCode::OK,
        "{:?}",
        created.text().await
    );
    let created: serde_json::Value = created.json().await.unwrap();
    let api_token = created["token"]
        .as_str()
        .expect("the new token")
        .to_string();
    let token_id = created["token_id"]
        .as_str()
        .expect("the new token's id")
        .to_string();

    let before = http
        .get(format!("{base}{WHO_AM_I}"))
        .bearer_auth(&api_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        before.status(),
        StatusCode::OK,
        "an unrevoked API token is accepted"
    );

    let revoked = http
        .delete(format!("{base}/api/v1/auth/tokens/{token_id}"))
        .bearer_auth(&user)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::OK);

    let after = http
        .get(format!("{base}{WHO_AM_I}"))
        .bearer_auth(&api_token)
        .send()
        .await
        .unwrap();
    let status = after.status();
    let body = after.text().await.unwrap_or_default();
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("revoked"), "{body}");
}
