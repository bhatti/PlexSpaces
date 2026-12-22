// SPDX-License-Identifier: AGPL-3.0-or-later

//! Integration tests: resilient client against a local axum server.

use axum::{routing::get, Router};
use plexspaces_actor::{OutboundHttpClient, OutboundHttpRequest};
use plexspaces_http_client::ResilientOutboundHttpClient;
use plexspaces_proto::circuitbreaker::prv::{CircuitBreakerConfig, FailureStrategy};
use plexspaces_proto::common::v1::RetryPolicy;
use plexspaces_proto::node::v1::{
    ClientTransportPolicy, OutboundTransport, RuntimeConfig, ServiceLinkConfig,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Binds an ephemeral port and serves `app` until the test runtime drops the task (the shutdown future never completes).
async fn spawn_axum_test_server(app: Router) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let jh = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(std::future::pending::<()>())
            .await;
    });
    tokio::task::yield_now().await;
    (addr, jh)
}

#[tokio::test]
async fn outbound_http_get_success() {
    let hits = Arc::new(AtomicU32::new(0));
    let hits_srv = hits.clone();
    let app = Router::new().route(
        "/ping",
        get(move || async move {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            "pong"
        }),
    );
    let (addr, _jh) = spawn_axum_test_server(app).await;

    let base = format!("http://{}", addr);
    let mut rt = RuntimeConfig::default();
    rt.service_links.push(ServiceLinkConfig {
        name: "test-api".to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url: base,
        ..Default::default()
    });

    let client = ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client");
    let resp = client
        .execute(
            "test-api",
            OutboundHttpRequest {
                request_id: ulid::Ulid::new().to_string(),
                method: "GET".to_string(),
                path_and_query: "/ping".to_string(),
                headers: vec![],
                body: vec![],
            },
        )
        .await
        .expect("execute");
    assert_eq!(resp.status, 200);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn outbound_http_retries_on_503_then_succeeds() {
    let attempt = Arc::new(AtomicU32::new(0));
    let a = attempt.clone();
    let app = Router::new().route(
        "/flaky",
        get(move || async move {
            let n = a.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            } else {
                axum::http::StatusCode::OK
            }
        }),
    );
    let (addr, _jh) = spawn_axum_test_server(app).await;

    let base = format!("http://{}", addr);
    let mut rt = RuntimeConfig::default();
    rt.default_outbound_client_policy = Some(ClientTransportPolicy {
        retry: Some(RetryPolicy {
            max_attempts: 4,
            initial_delay: Some(prost_types::Duration {
                seconds: 0,
                nanos: 1_000_000,
            }),
            max_delay: Some(prost_types::Duration {
                seconds: 0,
                nanos: 5_000_000,
            }),
            backoff_multiplier: 2.0,
            jitter_ratio: 0.0,
            ..Default::default()
        }),
        ..Default::default()
    });
    rt.service_links.push(ServiceLinkConfig {
        name: "flaky".to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url: base,
        ..Default::default()
    });

    let client = ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client");
    let resp = client
        .execute(
            "flaky",
            OutboundHttpRequest {
                request_id: ulid::Ulid::new().to_string(),
                method: "GET".to_string(),
                path_and_query: "/flaky".to_string(),
                headers: vec![],
                body: vec![],
            },
        )
        .await
        .expect("execute after retries");
    assert_eq!(resp.status, 200);
    assert!(attempt.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn circuit_opens_after_failures() {
    let app = Router::new().route(
        "/boom",
        get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
    );
    let (addr, _jh) = spawn_axum_test_server(app).await;

    let base = format!("http://{}", addr);
    let mut rt = RuntimeConfig::default();
    rt.service_links.push(ServiceLinkConfig {
        name: "bad".to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url: base,
        policy_template: None,
        ..Default::default()
    });
    rt.default_outbound_client_policy = Some(ClientTransportPolicy {
        retry: Some(RetryPolicy {
            max_attempts: 1,
            ..Default::default()
        }),
        circuit_breaker: Some(CircuitBreakerConfig {
            name: String::new(),
            failure_strategy: FailureStrategy::FailureStrategyConsecutive as i32,
            failure_threshold: 2,
            success_threshold: 1,
            timeout: Some(prost_types::Duration {
                seconds: 60,
                nanos: 0,
            }),
            half_open_config: None,
            sliding_window: None,
            request_timeout: None,
            max_half_open_requests: 5,
        }),
        ..Default::default()
    });

    let client = ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client");
    let req = OutboundHttpRequest {
        request_id: ulid::Ulid::new().to_string(),
        method: "GET".to_string(),
        path_and_query: "/boom".to_string(),
        headers: vec![],
        body: vec![],
    };
    // HTTP 500 is still `Ok` with status set; the breaker records failures for status >= 400.
    let r1 = client.execute("bad", req.clone()).await.expect("first");
    assert_eq!(r1.status, 500);
    let r2 = client.execute("bad", req.clone()).await.expect("second");
    assert_eq!(r2.status, 500);
    let third = client.execute("bad", req).await;
    assert!(
        matches!(
            third,
            Err(plexspaces_actor::OutboundHttpClientError::CircuitOpen { .. })
        ),
        "expected circuit open, got {:?}",
        third
    );
}

#[tokio::test]
async fn outbound_http_client_supports_concurrent_calls() {
    let hits = Arc::new(AtomicU32::new(0));
    let hits_srv = hits.clone();
    let app = Router::new().route(
        "/forecast",
        get(move || async move {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            "sunny"
        }),
    );
    let (addr, _jh) = spawn_axum_test_server(app).await;

    let mut rt = RuntimeConfig::default();
    rt.service_links.push(ServiceLinkConfig {
        name: "weather-api".to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url: format!("http://{addr}"),
        ..Default::default()
    });

    let client =
        Arc::new(ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client"));

    let mut handles = Vec::new();
    for _ in 0..24 {
        let client = client.clone();
        handles.push(tokio::spawn(async move {
            client
                .execute(
                    "weather-api",
                    OutboundHttpRequest {
                        request_id: ulid::Ulid::new().to_string(),
                        method: "GET".to_string(),
                        path_and_query: "/forecast".to_string(),
                        headers: vec![],
                        body: vec![],
                    },
                )
                .await
                .expect("execute")
        }));
    }

    for handle in handles {
        let resp = handle.await.expect("task should complete");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"sunny");
    }

    assert_eq!(hits.load(Ordering::SeqCst), 24);
}

fn get_request(path: &str, headers: Vec<(&str, &str)>) -> OutboundHttpRequest {
    OutboundHttpRequest {
        request_id: ulid::Ulid::new().to_string(),
        method: "GET".to_string(),
        path_and_query: path.to_string(),
        headers: headers
            .into_iter()
            .map(|(key, value)| plexspaces_actor::HttpHeader {
                key: key.to_string(),
                value: value.to_string(),
            })
            .collect(),
        body: vec![],
    }
}

fn client_for(
    link: &str,
    base_url: String,
    default_headers: &[(&str, &str)],
) -> ResilientOutboundHttpClient {
    let mut rt = RuntimeConfig::default();
    rt.service_links.push(ServiceLinkConfig {
        name: link.to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url,
        default_headers: default_headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..Default::default()
    });
    ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client")
}

#[tokio::test]
async fn guest_headers_cannot_replace_link_credentials_or_host() {
    let app = Router::new().route(
        "/echo",
        get(|headers: axum::http::HeaderMap| async move {
            let value = |name: &str| {
                headers
                    .get_all(name)
                    .iter()
                    .map(|v| v.to_str().unwrap_or("").to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            format!(
                "authorization={};x-api-key={};x-tag={};x-forwarded-for={};host={}",
                value("authorization"),
                value("x-api-key"),
                value("x-tag"),
                value("x-forwarded-for"),
                value("host"),
            )
        }),
    );
    let (addr, _jh) = spawn_axum_test_server(app).await;
    let client = client_for(
        "creds",
        format!("http://{addr}"),
        &[
            ("Authorization", "Bearer link-token"),
            ("X-Api-Key", "link-key"),
        ],
    );

    let resp = client
        .execute(
            "creds",
            get_request(
                "/echo",
                vec![
                    ("Authorization", "Bearer stolen"),
                    ("X-Api-Key", "guest-key"),
                    ("Host", "evil.example"),
                    ("X-Forwarded-For", "10.0.0.9"),
                    ("X-Tag", "kept"),
                ],
            ),
        )
        .await
        .expect("execute");

    let body = String::from_utf8(resp.body).unwrap();
    assert_eq!(
        body,
        format!(
            "authorization=Bearer link-token;x-api-key=link-key;x-tag=kept;x-forwarded-for=;host={addr}"
        )
    );
}

#[tokio::test]
async fn redirects_stay_within_the_link_origin() {
    let foreign_hits = Arc::new(AtomicU32::new(0));
    let foreign_hits_srv = foreign_hits.clone();
    let foreign = Router::new().route(
        "/secret",
        get(move || async move {
            foreign_hits_srv.fetch_add(1, Ordering::SeqCst);
            "secret"
        }),
    );
    let (foreign_addr, _foreign_jh) = spawn_axum_test_server(foreign).await;

    let foreign_target = format!("http://{foreign_addr}/secret");
    let app = Router::new()
        .route(
            "/same",
            get(|| async { axum::response::Redirect::temporary("/landed") }),
        )
        .route("/landed", get(|| async { "landed" }))
        .route(
            "/away",
            get(move || {
                let target = foreign_target.clone();
                async move { axum::response::Redirect::temporary(&target) }
            }),
        );
    let (addr, _jh) = spawn_axum_test_server(app).await;
    let client = client_for(
        "origin",
        format!("http://{addr}"),
        &[("X-Api-Key", "link-key")],
    );

    let followed = client
        .execute("origin", get_request("/same", vec![]))
        .await
        .expect("same-origin redirect");
    assert_eq!(followed.status, 200);
    assert_eq!(followed.body, b"landed");

    let refused = client
        .execute("origin", get_request("/away", vec![]))
        .await
        .expect("cross-origin redirect is returned, not followed");
    assert_eq!(refused.status, 307);
    assert_eq!(
        foreign_hits.load(Ordering::SeqCst),
        0,
        "no request reached the other origin"
    );
}

/// Serves one HTTP/1.1 response with `chunks` chunks of `chunk_len` bytes and no
/// `Content-Length`, so the size is only known while streaming.
fn spawn_chunked_server(chunks: usize, chunk_len: usize) -> SocketAddr {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            let chunk = vec![b'x'; chunk_len];
            for _ in 0..chunks {
                if stream
                    .write_all(format!("{chunk_len:x}\r\n").as_bytes())
                    .is_err()
                    || stream.write_all(&chunk).is_err()
                    || stream.write_all(b"\r\n").is_err()
                {
                    return;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n");
        }
    });
    addr
}

#[tokio::test]
async fn oversized_response_is_refused_from_content_length_before_buffering() {
    const OVER_CAP: usize = 16 * 1024 * 1024 + 1;
    let app = Router::new().route("/big", get(|| async { vec![b'x'; OVER_CAP] }));
    let (addr, _jh) = spawn_axum_test_server(app).await;
    let client = client_for("big", format!("http://{addr}"), &[]);

    let result = client.execute("big", get_request("/big", vec![])).await;

    assert!(
        matches!(
            result,
            Err(plexspaces_actor::OutboundHttpClientError::BodyTooLarge)
        ),
        "got {result:?}"
    );
}

#[tokio::test]
async fn oversized_chunked_response_is_cut_off_while_streaming() {
    let addr = spawn_chunked_server(17, 1024 * 1024);
    let client = client_for("chunked", format!("http://{addr}"), &[]);

    let result = client.execute("chunked", get_request("/", vec![])).await;

    assert!(
        matches!(
            result,
            Err(plexspaces_actor::OutboundHttpClientError::BodyTooLarge)
        ),
        "got {result:?}"
    );
}

#[tokio::test]
async fn chunked_response_within_the_cap_is_returned() {
    let addr = spawn_chunked_server(3, 1024);
    let client = client_for("chunked-ok", format!("http://{addr}"), &[]);

    let resp = client
        .execute("chunked-ok", get_request("/", vec![]))
        .await
        .expect("execute");

    assert_eq!(resp.body.len(), 3 * 1024);
}

#[tokio::test]
async fn oversized_request_body_and_bad_paths_are_refused_without_a_network_call() {
    let hits = Arc::new(AtomicU32::new(0));
    let hits_srv = hits.clone();
    let app = Router::new().fallback(get(move || async move {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        "reached"
    }));
    let (addr, _jh) = spawn_axum_test_server(app).await;
    let client = client_for("guarded", format!("http://{addr}"), &[]);

    let mut too_big = get_request("/ok", vec![]);
    too_big.method = "POST".to_string();
    too_big.body = vec![0u8; 16 * 1024 * 1024 + 1];
    assert!(matches!(
        client.execute("guarded", too_big).await,
        Err(plexspaces_actor::OutboundHttpClientError::RequestFailed(_))
    ));

    for bad_path in ["/a/../../etc", "/a/%2e%2e/b", "/x\r\nHost: evil"] {
        assert!(
            matches!(
                client
                    .execute("guarded", get_request(bad_path, vec![]))
                    .await,
                Err(plexspaces_actor::OutboundHttpClientError::InvalidUrl(_))
            ),
            "{bad_path:?} must be refused"
        );
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "refused requests never leave the host"
    );

    let ok = client
        .execute("guarded", get_request("/fine?x=1", vec![]))
        .await
        .expect("a valid request still works");
    assert_eq!(ok.body, b"reached");
}

fn breaker_policy(
    failure_threshold: u32,
    max_half_open_requests: u32,
    timeout_seconds: i64,
) -> ClientTransportPolicy {
    ClientTransportPolicy {
        circuit_breaker: Some(CircuitBreakerConfig {
            name: String::new(),
            failure_strategy: FailureStrategy::FailureStrategyConsecutive as i32,
            failure_threshold,
            success_threshold: 1,
            timeout: Some(prost_types::Duration {
                seconds: timeout_seconds,
                nanos: 0,
            }),
            half_open_config: None,
            sliding_window: None,
            request_timeout: None,
            max_half_open_requests,
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn malformed_requests_cannot_wedge_a_half_open_breaker() {
    let app = Router::new()
        .route(
            "/boom",
            get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .route("/ok", get(|| async { "ok" }));
    let (addr, _jh) = spawn_axum_test_server(app).await;
    let mut rt = RuntimeConfig::default();
    rt.service_links.push(ServiceLinkConfig {
        name: "shared".to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url: format!("http://{addr}"),
        ..Default::default()
    });
    // One failure opens the breaker; with a zero open timeout the next admission is the
    // half-open state, which has only two probe slots.
    rt.default_outbound_client_policy = Some(breaker_policy(1, 2, 0));
    let client = ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client");

    let tripped = client
        .execute("shared", get_request("/boom", vec![]))
        .await
        .unwrap();
    assert_eq!(tripped.status, 500);

    for _ in 0..10 {
        let mut bad_method = get_request("/ok", vec![]);
        bad_method.method = "NOT A METHOD".to_string();
        let mut oversized = get_request("/ok", vec![]);
        oversized.method = "POST".to_string();
        oversized.body = vec![0u8; 16 * 1024 * 1024 + 1];
        for (bad, refusal) in [
            (bad_method, "HTTP request failed: invalid HTTP method NOT A METHOD"),
            (
                oversized,
                "HTTP request failed: request body is 16777217 bytes, the maximum is 16777216 bytes",
            ),
            (
                get_request("/a/../b", vec![]),
                "invalid URL: path_and_query contains a '..' segment",
            ),
        ] {
            let result = client.execute("shared", bad).await;
            assert!(
                !matches!(result, Err(plexspaces_actor::OutboundHttpClientError::CircuitOpen { .. })),
                "a malformed request must not be judged by (or use up) the breaker: {result:?}"
            );
            assert_eq!(result.unwrap_err().to_string(), refusal);
        }
    }

    let ok = client
        .execute("shared", get_request("/ok", vec![]))
        .await
        .expect("the probe slots are intact, so a valid request is admitted");
    assert_eq!(ok.status, 200);
}

#[tokio::test]
async fn client_errors_do_not_open_the_breaker_but_throttling_and_server_errors_do() {
    let app = Router::new()
        .route(
            "/missing",
            get(|| async { axum::http::StatusCode::NOT_FOUND }),
        )
        .route(
            "/slow-down",
            get(|| async { axum::http::StatusCode::TOO_MANY_REQUESTS }),
        );
    let (addr, _jh) = spawn_axum_test_server(app).await;
    let mut rt = RuntimeConfig::default();
    for name in ["lenient", "throttled"] {
        rt.service_links.push(ServiceLinkConfig {
            name: name.to_string(),
            transport: OutboundTransport::OutboundTransportHttp as i32,
            base_url: format!("http://{addr}"),
            ..Default::default()
        });
    }
    rt.default_outbound_client_policy = Some(breaker_policy(2, 5, 60));
    let client = ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client");

    for _ in 0..6 {
        let response = client
            .execute("lenient", get_request("/missing", vec![]))
            .await
            .expect("a 404 never opens the breaker");
        assert_eq!(response.status, 404);
    }

    for _ in 0..2 {
        let response = client
            .execute("throttled", get_request("/slow-down", vec![]))
            .await
            .unwrap();
        assert_eq!(response.status, 429);
    }
    assert!(matches!(
        client
            .execute("throttled", get_request("/slow-down", vec![]))
            .await,
        Err(plexspaces_actor::OutboundHttpClientError::CircuitOpen { .. })
    ));
}

#[tokio::test]
async fn redirects_stay_within_the_links_base_path() {
    let app = Router::new()
        .route(
            "/api/a",
            get(|| async { axum::response::Redirect::temporary("/api/b") }),
        )
        .route("/api/b", get(|| async { "b" }))
        .route(
            "/api/out",
            get(|| async { axum::response::Redirect::temporary("/admin") }),
        )
        .route("/admin", get(|| async { "admin" }));
    let (addr, _jh) = spawn_axum_test_server(app).await;
    let client = client_for("scoped", format!("http://{addr}/api"), &[]);

    let followed = client
        .execute("scoped", get_request("/a", vec![]))
        .await
        .unwrap();
    assert_eq!(followed.body, b"b");

    let refused = client
        .execute("scoped", get_request("/out", vec![]))
        .await
        .unwrap();
    assert_eq!(
        refused.status, 307,
        "a redirect out of the base path is returned, not followed"
    );
}

#[tokio::test]
async fn links_restrict_their_users_by_allowed_tenants() {
    let mut rt = RuntimeConfig::default();
    rt.service_links.push(ServiceLinkConfig {
        name: "restricted".to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url: "http://127.0.0.1:9".to_string(),
        allowed_tenants: vec!["acme".to_string()],
        ..Default::default()
    });
    rt.service_links.push(ServiceLinkConfig {
        name: "open".to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url: "http://127.0.0.1:9".to_string(),
        ..Default::default()
    });
    let client = ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client");

    assert!(client.link_allows_tenant("restricted", "acme").await);
    assert!(!client.link_allows_tenant("restricted", "globex").await);
    assert!(client.link_allows_tenant("open", "globex").await);
    assert!(
        !client.link_allows_tenant("unknown", "acme").await,
        "an unknown link allows no one"
    );
}

#[tokio::test]
async fn malformed_requests_do_not_trip_the_shared_circuit_breaker() {
    let app = Router::new().route("/ok", get(|| async { "ok" }));
    let (addr, _jh) = spawn_axum_test_server(app).await;
    let mut rt = RuntimeConfig::default();
    rt.service_links.push(ServiceLinkConfig {
        name: "shared".to_string(),
        transport: OutboundTransport::OutboundTransportHttp as i32,
        base_url: format!("http://{addr}"),
        ..Default::default()
    });
    rt.default_outbound_client_policy = Some(ClientTransportPolicy {
        circuit_breaker: Some(CircuitBreakerConfig {
            name: String::new(),
            failure_strategy: FailureStrategy::FailureStrategyConsecutive as i32,
            failure_threshold: 2,
            success_threshold: 1,
            timeout: Some(prost_types::Duration {
                seconds: 60,
                nanos: 0,
            }),
            half_open_config: None,
            sliding_window: None,
            request_timeout: None,
            max_half_open_requests: 5,
        }),
        ..Default::default()
    });
    let client = ResilientOutboundHttpClient::from_runtime_config(&rt).expect("build client");

    for _ in 0..5 {
        let mut bad = get_request("/ok", vec![]);
        bad.method = "NOT A METHOD".to_string();
        assert!(matches!(
            client.execute("shared", bad).await,
            Err(plexspaces_actor::OutboundHttpClientError::RequestFailed(m))
                if m == "invalid HTTP method NOT A METHOD"
        ));
        assert!(matches!(
            client.execute("shared", get_request("/../x", vec![])).await,
            Err(plexspaces_actor::OutboundHttpClientError::InvalidUrl(m))
                if m == "path_and_query contains a '..' segment"
        ));
    }

    let ok = client
        .execute("shared", get_request("/ok", vec![]))
        .await
        .expect("the breaker is still closed for well-formed requests");
    assert_eq!(ok.status, 200);
}
