// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Single-port gRPC + HTTP server assembly.
//!
//! # Purpose
//! `GrpcHttpServerBuilder` merges tonic gRPC services and thin HTTP REST bridge
//! routes onto a single TCP port. Content-type routing (`application/grpc*` vs
//! everything else) is handled automatically by tonic's axum integration.
//!
//! # Architecture
//! ```text
//! Single TCP port
//!   ├─ application/grpc*     → tonic gRPC services (binary proto, HTTP/2)
//!   ├─ application/grpc-web* → services wrapped with tonic_web::enable()
//!   └─ everything else       → axum HTTP REST bridge routes
//! ```
//!
//! # Usage
//! ```rust,ignore
//! use plexspaces_grpc_middleware::GrpcHttpServerBuilder;
//!
//! // Wrap individual services with tonic_web::enable() for gRPC-Web support.
//! let (listener, app) = GrpcHttpServerBuilder::new(addr)
//!     .grpc_service(tonic_web::enable(ActorServiceServer::new(actor_svc)))
//!     .grpc_service(tonic_web::enable(NodeServiceServer::new(node_svc)))
//!     .http_routes(http_routes)
//!     .build()
//!     .await?;
//!
//! axum::serve(listener, app).await?;
//! ```

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use tonic::body::BoxBody;
use tonic::server::NamedService;
use tonic::service::Routes;
use tower::Service;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::timeout::TimeoutLayer;

/// Default TCP accept-queue depth.
///
/// macOS caps `listen(2)` backlog at `kern.ipc.somaxconn` (128 by default).
/// Override at runtime with `PLEXSPACES_TCP_BACKLOG=<n>` to match the OS limit
/// (`sudo sysctl -w kern.ipc.somaxconn=4096` on macOS,
///  already 4096+ on Linux 5.4+).
///
/// The backlog only covers the *accept queue* — the rate-limiting bottleneck is
/// the work done per connection once accepted (SWIM, WsRegistry, etc.).
/// A backlog of 1024 is more than enough for any realistic burst; larger values
/// waste kernel memory and mask underlying throughput problems.
const DEFAULT_TCP_BACKLOG: u32 = 1024;

/// mTLS configuration for the gRPC/HTTP server.
#[derive(Clone)]
pub struct MtlsServerConfig {
    /// Server certificate in PEM format.
    pub cert_pem: Vec<u8>,
    /// Server private key in PEM format.
    pub key_pem: Vec<u8>,
    /// CA certificate in PEM format (for client verification).
    pub ca_pem: Vec<u8>,
}

impl MtlsServerConfig {
    /// Load mTLS config from PEM files.
    pub fn from_files(
        cert_path: &str,
        key_path: &str,
        ca_path: &str,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self {
            cert_pem: std::fs::read(cert_path)
                .map_err(|e| format!("Cannot read cert {}: {}", cert_path, e))?,
            key_pem: std::fs::read(key_path)
                .map_err(|e| format!("Cannot read key {}: {}", key_path, e))?,
            ca_pem: std::fs::read(ca_path)
                .map_err(|e| format!("Cannot read CA {}: {}", ca_path, e))?,
        })
    }

    /// Build a rustls `ServerConfig` from the loaded PEM data.
    pub fn build_rustls_config(
        &self,
    ) -> Result<Arc<rustls::ServerConfig>, Box<dyn std::error::Error + Send + Sync>> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls_pemfile::{certs, private_key};
        use std::io::Cursor;

        let server_certs: Vec<CertificateDer<'static>> = certs(&mut Cursor::new(&self.cert_pem))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Invalid server cert PEM: {}", e))?;

        let key: PrivateKeyDer<'static> = private_key(&mut Cursor::new(&self.key_pem))
            .map_err(|e| format!("Invalid server key PEM: {}", e))?
            .ok_or("No private key found in key PEM")?;

        // Build root cert store for client cert verification (mutual TLS)
        let mut root_store = rustls::RootCertStore::empty();
        for ca_cert in certs(&mut Cursor::new(&self.ca_pem)).flatten() {
            root_store
                .add(ca_cert)
                .map_err(|e| format!("Invalid CA cert: {}", e))?;
        }
        let client_verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(root_store))
            .build()
            .map_err(|e| format!("Client verifier: {}", e))?;

        let config = rustls::ServerConfig::builder()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(server_certs, key)
            .map_err(|e| format!("TLS config error: {}", e))?;

        Ok(Arc::new(config))
    }
}

/// Create a `TcpListener` with `SO_REUSEADDR` and a custom accept-queue depth.
///
/// Using `socket2` gives us control over the `listen(2)` backlog, which Tokio's
/// `TcpListener::bind` exposes only as the OS default (`SOMAXCONN`).  On macOS
/// that default is 128; under a 50-VU burst all slots fill instantly and new
/// SYNs are dropped, causing exponential-backoff retries (1 s, 3 s …) visible
/// as 4 s+ upgrade latency in k6.
///
/// The kernel silently clamps `backlog` to `somaxconn`, so passing 1024 on an
/// untuned macOS box behaves identically to the current code — the improvement
/// is only realised once the operator raises `kern.ipc.somaxconn` or on Linux
/// where the kernel default is already 4096.
fn bind_tcp_listener(addr: SocketAddr, backlog: u32) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    // SO_REUSEPORT is deliberately not set: it would let any other process of
    // the same user bind this port and receive a share of the connections
    // (including bearer tokens). The node binds one listener, so it gains nothing.
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(backlog as i32)?;

    // Convert to a Tokio TcpListener without rebinding.
    let std_listener: std::net::TcpListener = socket.into();
    TcpListener::from_std(std_listener)
}

/// Public return type for the TLS server (listener + router + optional TLS acceptor).
pub struct BuiltServer {
    /// Bound TCP listener ready to accept connections.
    pub listener: TcpListener,
    /// Axum router combining gRPC and HTTP routes.
    pub app: Router,
    /// Optional TLS configuration for HTTPS/gRPC-TLS.
    pub tls_config: Option<Arc<rustls::ServerConfig>>,
}

/// Errors that can occur during server assembly or binding.
#[derive(thiserror::Error, Debug)]
pub enum ServerBuildError {
    /// Failed to bind the TCP listener to the configured address.
    #[error("failed to bind {addr}: {source}")]
    Bind {
        /// The address that could not be bound.
        addr: SocketAddr,
        /// The underlying I/O error.
        source: std::io::Error,
    },
    /// A configured CORS origin is not of the form `scheme://host[:port]`.
    #[error("invalid CORS allowed origin {0:?}: expected http(s)://host[:port] without a path")]
    InvalidCorsOrigin(String),
    /// `*` is configured together with other origins, which would make the list meaningless.
    #[error("CORS allowed origins mix \"*\" with other entries")]
    CorsWildcardMixed,
}

/// Origin entry that allows every origin (development only).
const CORS_ANY_ORIGIN: &str = "*";

/// Checks that `origin` is what a browser sends in `Origin`: `http` or `https`, a host (a
/// name, an IPv4 address or a bracketed IPv6 address) and an optional port, with no userinfo,
/// path (not even a trailing slash), query or fragment. `null` and other opaque origins
/// are not matchable and are refused.
fn validate_cors_origin(origin: &str) -> Result<(), ServerBuildError> {
    let invalid = || ServerBuildError::InvalidCorsOrigin(origin.to_string());
    let authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .ok_or_else(invalid)?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => {
            let (ipv6, after) = rest.split_once(']').ok_or_else(invalid)?;
            if ipv6.is_empty() || !ipv6.chars().all(|c| c.is_ascii_hexdigit() || c == ':') {
                return Err(invalid());
            }
            (ipv6, after.strip_prefix(':'))
        }
        None => match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    let host_ok = !host.is_empty()
        && (authority.starts_with('[')
            || host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.'));
    let port_ok = port.is_none_or(|p| {
        p.len() <= 5
            && p.chars().all(|c| c.is_ascii_digit())
            && p.parse::<u32>().is_ok_and(|n| (1..=65_535).contains(&n))
    });
    // A bracketed host must be followed by nothing or `:port`.
    let bracket_tail_ok = !authority.starts_with('[')
        || authority
            .split_once(']')
            .is_some_and(|(_, tail)| tail.is_empty() || tail.starts_with(':'));
    if host_ok && port_ok && bracket_tail_ok {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Builds the CORS layer for the configured origins, or `None` when the list is empty.
///
/// Fails closed: with no origins no CORS headers are sent, so browsers keep their
/// same-origin policy. Methods and headers are the fixed set the REST bridge and
/// gRPC-Web clients use rather than "any", and credentials are never allowed.
fn cors_layer(allowed_origins: &[String]) -> Result<Option<CorsLayer>, ServerBuildError> {
    use axum::http::{header, HeaderName, HeaderValue, Method};

    if allowed_origins.is_empty() {
        return Ok(None);
    }
    let origin = if allowed_origins.iter().any(|o| o == CORS_ANY_ORIGIN) {
        if allowed_origins.len() > 1 {
            return Err(ServerBuildError::CorsWildcardMixed);
        }
        AllowOrigin::any()
    } else {
        let parsed = allowed_origins
            .iter()
            .map(|o| {
                validate_cors_origin(o)?;
                HeaderValue::from_str(o).map_err(|_| ServerBuildError::InvalidCorsOrigin(o.clone()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        AllowOrigin::list(parsed)
    };
    Ok(Some(
        CorsLayer::new()
            .allow_origin(origin)
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                HeaderName::from_static("x-grpc-web"),
                HeaderName::from_static("x-user-agent"),
                HeaderName::from_static("grpc-timeout"),
                HeaderName::from_static(plexspaces_common::NAMESPACE_HEADER),
                HeaderName::from_static("x-accept-content-transfer-encoding"),
            ])
            .expose_headers([
                HeaderName::from_static("grpc-status"),
                HeaderName::from_static("grpc-message"),
                HeaderName::from_static("grpc-status-details-bin"),
            ]),
    ))
}

/// Builder for a single-port server that combines tonic gRPC services with
/// axum HTTP REST bridge routes.
///
/// Services may optionally be wrapped with `tonic_web::enable()` before
/// passing to `grpc_service()` to support gRPC-Web browser clients.
pub struct GrpcHttpServerBuilder {
    addr: SocketAddr,
    routes: Option<Routes>,
    http_routes: Router,
    grpc_wrapper: Option<Box<dyn FnOnce(Router) -> Router + Send>>,
    service_names: Vec<&'static str>,
    cors_allowed_origins: Vec<String>,
}

impl GrpcHttpServerBuilder {
    /// Create a new builder for the given bind address.
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            routes: None,
            http_routes: Router::new(),
            grpc_wrapper: None,
            service_names: Vec::new(),
            cors_allowed_origins: Vec::new(),
        }
    }

    /// Browser origins allowed to call the server cross-origin (default: none).
    ///
    /// The policy covers the whole merged app, gRPC-Web included, because gRPC-Web is
    /// what browsers use to reach the gRPC services. `"*"` allows any origin.
    pub fn cors_allowed_origins(mut self, origins: Vec<String>) -> Self {
        self.cors_allowed_origins = origins;
        self
    }

    /// Fully qualified names of the gRPC services added so far.
    pub fn service_names(&self) -> &[&'static str] {
        &self.service_names
    }

    /// Wrap every gRPC service (and nothing else) in a layer, for example authentication.
    ///
    /// `wrap` receives the router of all services added with [`Self::grpc_service`] and runs
    /// in [`Self::build`], so it covers services added before or after this call. Calling it
    /// again replaces the previous wrapper.
    pub fn wrap_grpc_routes(mut self, wrap: impl FnOnce(Router) -> Router + Send + 'static) -> Self {
        self.grpc_wrapper = Some(Box::new(wrap));
        self
    }

    /// Add a tonic gRPC service.
    ///
    /// Wrap with `tonic_web::enable(svc)` before calling this to support gRPC-Web.
    pub fn grpc_service<S>(mut self, svc: S) -> Self
    where
        S: Service<
                tonic::codegen::http::Request<BoxBody>,
                Response = tonic::codegen::http::Response<BoxBody>,
                Error = Infallible,
            > + NamedService
            + Clone
            + Send
            + 'static,
        S::Future: Send + 'static,
    {
        self.service_names.push(S::NAME);
        self.routes = Some(match self.routes.take() {
            None => Routes::new(svc),
            Some(r) => r.add_service(svc),
        });
        self
    }

    /// Merge additional axum HTTP routes (thin REST bridge routes).
    pub fn http_routes(mut self, router: Router) -> Self {
        self.http_routes = self.http_routes.merge(router);
        self
    }

    /// Build: convert gRPC routes into axum, merge HTTP bridge routes, bind listener.
    ///
    /// Returns `(TcpListener, Router<()>)`. Caller drives with
    /// `axum::serve(listener, app).await`.
    ///
    /// The TCP listener is created via `socket2` so we can set:
    /// - `SO_REUSEADDR`: allows fast server restart without TIME_WAIT delays
    /// - Custom backlog: defaults to `DEFAULT_TCP_BACKLOG` (1024), overridable
    ///   via `PLEXSPACES_TCP_BACKLOG` env var (capped at the OS `somaxconn`
    ///   ceiling automatically by the kernel)
    pub async fn build(self) -> Result<(TcpListener, Router), ServerBuildError> {
        let grpc_router: Router = match self.routes {
            Some(routes) => routes.into_axum_router(),
            None => Router::new(),
        };
        let grpc_router = match self.grpc_wrapper {
            Some(wrap) => wrap(grpc_router),
            None => grpc_router,
        };

        // Validate before binding so a bad origin does not leave a listening socket behind.
        let cors = cors_layer(&self.cors_allowed_origins)?;

        // Timeout on HTTP REST routes (not gRPC streaming). 5 minutes allows WASM file uploads.
        let http_with_timeout = self
            .http_routes
            .layer(TimeoutLayer::new(Duration::from_secs(300)));

        // The CORS layer is outermost so preflight requests (which carry no
        // credentials) are answered before authentication sees them.
        let app = grpc_router.merge(http_with_timeout);
        let app = match cors {
            Some(cors) => app.layer(cors),
            None => app,
        };

        let backlog = std::env::var("PLEXSPACES_TCP_BACKLOG")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(DEFAULT_TCP_BACKLOG);

        let listener = bind_tcp_listener(self.addr, backlog).map_err(|e| ServerBuildError::Bind {
            addr: self.addr,
            source: e,
        })?;

        Ok((listener, app))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Method, Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    async fn app_with_origins(origins: Vec<String>) -> Result<Router, ServerBuildError> {
        let routes = Router::new().route("/ping", get(|| async { "pong" }));
        GrpcHttpServerBuilder::new("127.0.0.1:0".parse().unwrap())
            .http_routes(routes)
            .cors_allowed_origins(origins)
            .build()
            .await
            .map(|(_listener, app)| app)
    }

    fn preflight(origin: &str) -> Request<Body> {
        Request::builder()
            .method(Method::OPTIONS)
            .uri("/ping")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
            .body(Body::empty())
            .unwrap()
    }

    fn allow_origin(response: &axum::response::Response) -> Option<String> {
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .map(|v| v.to_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn no_configured_origins_sends_no_cors_headers() {
        let app = app_with_origins(vec![]).await.unwrap();
        let response = app.oneshot(preflight("https://evil.example")).await.unwrap();
        assert_eq!(allow_origin(&response), None);
    }

    #[tokio::test]
    async fn only_listed_origins_are_allowed() {
        let app = app_with_origins(vec!["https://console.example.com".into()])
            .await
            .unwrap();
        let allowed = app
            .clone()
            .oneshot(preflight("https://console.example.com"))
            .await
            .unwrap();
        assert_eq!(
            allow_origin(&allowed).as_deref(),
            Some("https://console.example.com")
        );
        let denied = app.oneshot(preflight("https://evil.example")).await.unwrap();
        assert_eq!(allow_origin(&denied), None);
    }

    #[tokio::test]
    async fn wildcard_entry_allows_any_origin_but_never_credentials() {
        let app = app_with_origins(vec!["*".into()]).await.unwrap();
        let response = app.oneshot(preflight("https://dev.example")).await.unwrap();
        assert_eq!(allow_origin(&response).as_deref(), Some("*"));
        assert!(response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .is_none());
    }

    #[tokio::test]
    async fn actual_requests_still_work_and_carry_cors_header_when_allowed() {
        let app = app_with_origins(vec!["https://console.example.com".into()])
            .await
            .unwrap();
        let request = Request::builder()
            .uri("/ping")
            .header(header::ORIGIN, "https://console.example.com")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(allow_origin(&response).is_some());
    }

    #[tokio::test]
    async fn unparseable_origin_fails_the_build() {
        let error = app_with_origins(vec!["bad\norigin".into()]).await.unwrap_err();
        assert!(matches!(error, ServerBuildError::InvalidCorsOrigin(_)));
    }

    #[test]
    fn origins_must_be_scheme_host_and_optional_port() {
        for ok in [
            "https://console.example.com",
            "http://localhost:3000",
            "http://127.0.0.1:8080",
            "https://[::1]:8443",
            "https://[2001:db8::1]",
            "http://dev-box.local",
        ] {
            assert!(validate_cors_origin(ok).is_ok(), "{ok} is a valid origin");
        }
        for bad in [
            "null",
            "console.example.com",
            "ftp://example.com",
            "https://example.com/",
            "https://example.com/path",
            "https://example.com?x=1",
            "https://example.com#frag",
            "https://user@example.com",
            "https://",
            "https://:8080",
            "https://example.com:",
            "https://example.com:0",
            "https://example.com:99999",
            "https://example.com:80a",
            "https://exa mple.com",
            "https://[::1",
            "https://[::1]x",
            "https://[]:80",
            "*.example.com",
            "https://exa_mple.com",
        ] {
            assert!(validate_cors_origin(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[tokio::test]
    async fn a_path_or_null_origin_fails_the_build() {
        for bad in ["https://console.example.com/", "null", "https://console.example.com/app"] {
            let error = app_with_origins(vec![bad.into()]).await.unwrap_err();
            assert!(matches!(error, ServerBuildError::InvalidCorsOrigin(_)), "{bad}");
        }
    }

    #[tokio::test]
    async fn the_wildcard_cannot_be_mixed_with_other_origins() {
        let error = app_with_origins(vec!["*".into(), "https://console.example.com".into()])
            .await
            .unwrap_err();
        assert!(matches!(error, ServerBuildError::CorsWildcardMixed));
    }

    #[tokio::test]
    async fn browser_clients_may_send_the_namespace_and_grpc_web_encoding_headers() {
        let app = app_with_origins(vec!["https://console.example.com".into()])
            .await
            .unwrap();
        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/ping")
            .header(header::ORIGIN, "https://console.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "x-namespace,x-accept-content-transfer-encoding",
            )
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let allowed = response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(allowed.contains("x-namespace"), "{allowed}");
        assert!(allowed.contains("x-accept-content-transfer-encoding"), "{allowed}");
    }

    #[tokio::test]
    async fn listener_does_not_share_its_port_with_other_sockets() {
        let (listener, _app) = GrpcHttpServerBuilder::new("127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        let taken = listener.local_addr().unwrap();
        let second = bind_tcp_listener(taken, 16);
        assert!(second.is_err(), "a second bind of {taken} must be refused");
    }
}
