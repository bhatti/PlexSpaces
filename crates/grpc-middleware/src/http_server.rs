// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Single-port gRPC + HTTP server assembly.
//!
//! `GrpcHttpServerBuilder` merges tonic gRPC services and thin HTTP REST bridge
//! routes onto a single TCP port. Content-type routing (`application/grpc*` vs
//! everything else) is handled automatically by tonic's axum integration.
//!
//! ```text
//! Single TCP port
//!   ├─ application/grpc*     → tonic gRPC services (binary proto, HTTP/2)
//!   ├─ application/grpc-web* → services wrapped with tonic_web::GrpcWebLayer
//!   └─ everything else       → axum HTTP REST bridge routes
//! ```
//!
//! # Usage
//! ```rust,ignore
//! use plexspaces_grpc_middleware::GrpcHttpServerBuilder;
//!
//! // Wrap individual services with tonic_web::GrpcWebLayer for gRPC-Web support.
//! let web = tonic_web::GrpcWebLayer::new();
//! let (listener, app) = GrpcHttpServerBuilder::new(addr)
//!     .grpc_service(web.layer(ActorServiceServer::new(actor_svc)))
//!     .grpc_service(web.layer(NodeServiceServer::new(node_svc)))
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

use axum::response::IntoResponse;
use axum::Router;
use tokio::net::TcpListener;
use tonic::body::Body;
use tonic::server::NamedService;
use tonic::service::Routes;
use tower::{Service, ServiceExt};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::timeout::TimeoutLayer;

/// Default TCP accept-queue depth.
///
/// macOS caps `listen(2)` backlog at `kern.ipc.somaxconn` (128 by default).
/// Set `runtime.grpc.tcp_backlog` (see [`GrpcHttpServerBuilder::tcp_backlog`]) to match the OS
/// limit (`sudo sysctl -w kern.ipc.somaxconn=4096` on macOS, already 4096+ on Linux 5.4+).
///
/// The backlog only covers the *accept queue* — the rate-limiting bottleneck is
/// the work done per connection once accepted (SWIM, WsRegistry, etc.).
/// A backlog of 1024 is more than enough for any realistic burst; larger values
/// waste kernel memory and mask underlying throughput problems.
const DEFAULT_TCP_BACKLOG: u32 = 1024;

/// The environment variable earlier releases read for the backlog; it is no longer read.
const LEGACY_TCP_BACKLOG_ENV: &str = "PLEXSPACES_TCP_BACKLOG";

/// The backlog to listen with for a configured value: 0 selects [`DEFAULT_TCP_BACKLOG`].
/// The kernel caps the result at its `somaxconn`.
fn effective_backlog(configured: u32) -> u32 {
    if configured == 0 {
        DEFAULT_TCP_BACKLOG
    } else {
        configured
    }
}

/// TLS configuration for the node's listeners: the server certificate and key, and the CA that
/// client certificates must chain to when clients are to authenticate (mutual TLS).
#[derive(Clone, PartialEq, Eq)]
pub struct TlsServerConfig {
    /// Server certificate chain in PEM format.
    pub cert_pem: Vec<u8>,
    /// Server private key in PEM format.
    pub key_pem: Vec<u8>,
    /// CA certificate in PEM format. `Some` requires every client to present a certificate that
    /// chains to it; `None` is TLS with server authentication only.
    pub client_ca_pem: Option<Vec<u8>>,
    /// Certificate revocation lists (PEM, one entry per file) the client verifier enforces;
    /// only meaningful with `client_ca_pem`.
    pub crl_pems: Vec<Vec<u8>>,
}

/// Warns when the private key file is readable by group or others (Unix): `cert_gen` writes
/// keys 0600, and a key anyone on the host can read is not a private key. Callers warn once
/// (startup), not on every reload.
#[cfg(unix)]
pub fn warn_if_key_is_shared(key_path: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(metadata) = std::fs::metadata(key_path) {
        if metadata.permissions().mode() & 0o077 != 0 {
            tracing::warn!(
                key_path,
                "the TLS private key file is readable by group or others"
            );
        }
    }
}

#[cfg(not(unix))]
pub fn warn_if_key_is_shared(_key_path: &str) {}

impl TlsServerConfig {
    /// Load the configuration from PEM files; `client_ca_path` selects mutual TLS and
    /// `crl_paths` the revocation lists its client verifier enforces.
    pub fn from_files(
        cert_path: &str,
        key_path: &str,
        client_ca_path: Option<&str>,
        crl_paths: &[String],
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let read = |what: &str, path: &str| {
            std::fs::read(path).map_err(|e| format!("Cannot read {what} {path}: {e}"))
        };
        Ok(Self {
            cert_pem: read("cert", cert_path)?,
            key_pem: read("key", key_path)?,
            client_ca_pem: client_ca_path.map(|path| read("CA", path)).transpose()?,
            crl_pems: crl_paths
                .iter()
                .map(|path| read("CRL", path))
                .collect::<Result<_, _>>()?,
        })
    }

    /// The configured CRLs as DER. Every file must hold at least one list and none may be past
    /// its `nextUpdate`: an empty or non-PEM file would otherwise leave rustls with no list at
    /// all and silently switch revocation off, and rustls only notices an expired list at
    /// handshake time, when every client of that CA is already refused.
    ///
    /// # Errors
    /// A message naming the offending file (by position) and what is wrong with it.
    pub fn crl_ders(
        &self,
    ) -> Result<Vec<rustls::pki_types::CertificateRevocationListDer<'static>>, String> {
        use x509_parser::prelude::FromDer;
        let now = x509_parser::time::ASN1Time::now();
        let mut lists = Vec::new();
        for (index, pem) in self.crl_pems.iter().enumerate() {
            let found = rustls_pemfile::crls(&mut std::io::Cursor::new(pem))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("Invalid CRL PEM (file {}): {e}", index + 1))?;
            if found.is_empty() {
                return Err(format!(
                    "CRL file {} holds no PEM `X509 CRL` block (a DER file must be converted)",
                    index + 1
                ));
            }
            for der in found {
                let (_, parsed) =
                    x509_parser::revocation_list::CertificateRevocationList::from_der(&der)
                        .map_err(|e| format!("Invalid CRL (file {}): {e}", index + 1))?;
                if parsed.next_update().is_some_and(|next| next <= now) {
                    return Err(format!("CRL file {} is expired: refresh it", index + 1));
                }
                lists.push(der);
            }
        }
        Ok(lists)
    }

    /// Build the rustls server configuration. It offers `h2` and `http/1.1` through ALPN, the
    /// protocols the node's accept loop serves.
    pub fn build_rustls_config(
        &self,
    ) -> Result<Arc<rustls::ServerConfig>, Box<dyn std::error::Error + Send + Sync>> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls_pemfile::{certs, private_key};
        use std::io::Cursor;

        let server_certs: Vec<CertificateDer<'static>> = certs(&mut Cursor::new(&self.cert_pem))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Invalid server cert PEM: {}", e))?;
        if server_certs.is_empty() {
            return Err("No certificate found in the server cert PEM".into());
        }

        let key: PrivateKeyDer<'static> = private_key(&mut Cursor::new(&self.key_pem))
            .map_err(|e| format!("Invalid server key PEM: {}", e))?
            .ok_or("No private key found in key PEM")?;

        // The provider is named, not taken from the process default: more than one rustls
        // provider is linked into the node and the default is then not chosen for us.
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS protocol versions: {e}"))?;
        let builder = match &self.client_ca_pem {
            Some(ca_pem) => {
                let mut root_store = rustls::RootCertStore::empty();
                for ca_cert in certs(&mut Cursor::new(ca_pem)).flatten() {
                    root_store
                        .add(ca_cert)
                        .map_err(|e| format!("Invalid CA cert: {}", e))?;
                }
                if root_store.is_empty() {
                    return Err("No certificate found in the client CA PEM".into());
                }
                let crls = self.crl_ders()?;
                // Unknown revocation status is denied (the default) and an expired CRL is
                // an error: a stale list must not silently stop revoking. Only the client
                // certificate is checked: one list from its issuing CA is the usual setup, and
                // whole-chain checking would lock every client out without a list per CA.
                let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                    Arc::new(root_store),
                    provider,
                )
                .with_crls(crls)
                .only_check_end_entity_revocation()
                .enforce_revocation_expiration()
                .build()
                .map_err(|e| format!("Client verifier: {}", e))?;
                builder.with_client_cert_verifier(verifier)
            }
            None => builder.with_no_client_auth(),
        };
        let mut config = builder
            .with_single_cert(server_certs, key)
            .map_err(|e| format!("TLS config error: {}", e))?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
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
    // A value above i32::MAX would wrap negative; the kernel caps the clamped value anyway.
    socket.listen(i32::try_from(backlog).unwrap_or(i32::MAX))?;

    // Convert to a Tokio TcpListener without rebinding.
    let std_listener: std::net::TcpListener = socket.into();
    TcpListener::from_std(std_listener)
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

/// Whether a browser `Origin` may use an endpoint the CORS layer cannot guard (a WebSocket
/// upgrade, which the browser sends without a preflight).
///
/// The origin must be well formed (see `validate_cors_origin`; `null` never is) and either be
/// in `allowed` exactly as the CORS layer compares it (or `allowed` holds `*`), or have the
/// authority (`host[:port]`) of the request's `Host` header while that `Host` is a name this
/// node serves: listed in `served_hosts` (compared whole, port included, ignoring case), or a
/// loopback address when `loopback_bind` says the node listens on loopback only.
///
/// Decision: the `Host` header is attacker-chosen under DNS rebinding (a page at evil.example
/// sends it as both `Origin` and `Host`), so equality alone proves nothing; the operator names
/// the hosts, and loopback is the one name that is safe without configuration. Rejected:
/// dropping the same-authority rule (breaks pages the node serves itself) and trusting a
/// loopback `Host` on any bind (a rebinding page reaches a public bind under that name).
/// One function so the WebSocket upgrade and the CORS layer cannot disagree on the list.
pub fn origin_is_allowed(
    allowed: &[String],
    served_hosts: &[String],
    loopback_bind: bool,
    origin: &str,
    host: Option<&str>,
) -> bool {
    if validate_cors_origin(origin).is_err() {
        return false;
    }
    if allowed
        .iter()
        .any(|entry| entry == CORS_ANY_ORIGIN || entry == origin)
    {
        return true;
    }
    let authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"));
    let (Some(authority), Some(host)) = (authority, host) else {
        return false;
    };
    authority.eq_ignore_ascii_case(host)
        && (served_hosts
            .iter()
            .any(|served| served.eq_ignore_ascii_case(host))
            || (loopback_bind && host_is_loopback(host)))
}

/// Whether a `Host` header value (`name[:port]`, IPv6 bracketed) is `localhost`, an address in
/// 127.0.0.0/8 or `::1`. A name that merely resolves to loopback does not count.
fn host_is_loopback(host: &str) -> bool {
    let name = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((ip, tail)) if tail.is_empty() || tail.starts_with(':') => {
                return ip
                    .parse::<std::net::Ipv6Addr>()
                    .is_ok_and(|ip| ip.is_loopback());
            }
            _ => return false,
        }
    } else {
        host.split_once(':').map_or(host, |(name, _)| name)
    };
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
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

/// Serves `service` to browsers too: gRPC-Web requests are translated to native gRPC. The node
/// wraps its own services with it and an embedder's service goes through the same wrapper.
pub fn grpc_web<S>(service: S) -> <tonic_web::GrpcWebLayer as tower::Layer<S>>::Service
where
    tonic_web::GrpcWebLayer: tower::Layer<S>,
{
    use tower::Layer as _;
    tonic_web::GrpcWebLayer::new().layer(service)
}

/// Builder for a single-port server that combines tonic gRPC services with
/// axum HTTP REST bridge routes.
///
/// Services may optionally be wrapped with `tonic_web::GrpcWebLayer` before
/// passing to `grpc_service()` to support gRPC-Web browser clients.
pub struct GrpcHttpServerBuilder {
    addr: SocketAddr,
    routes: Option<Routes>,
    http_routes: Router,
    grpc_wrapper: Option<Box<dyn FnOnce(Router) -> Router + Send>>,
    service_names: Vec<&'static str>,
    cors_allowed_origins: Vec<String>,
    tcp_backlog: u32,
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
            tcp_backlog: 0,
        }
    }

    /// Listen backlog of the TCP socket; 0 (the default) selects 1024. The kernel caps it at
    /// its `somaxconn`.
    pub fn tcp_backlog(mut self, backlog: u32) -> Self {
        self.tcp_backlog = backlog;
        self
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
    pub fn wrap_grpc_routes(
        mut self,
        wrap: impl FnOnce(Router) -> Router + Send + 'static,
    ) -> Self {
        self.grpc_wrapper = Some(Box::new(wrap));
        self
    }

    /// Add a tonic gRPC service.
    ///
    /// Wrap with `tonic_web::GrpcWebLayer` before calling this to support gRPC-Web.
    pub fn grpc_service<S>(mut self, svc: S) -> Self
    where
        S: Service<
                tonic::codegen::http::Request<Body>,
                Response = tonic::codegen::http::Response<Body>,
                Error = Infallible,
            > + NamedService
            + Clone
            + Send
            + Sync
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
    /// - Custom backlog: defaults to `DEFAULT_TCP_BACKLOG` (1024), set with
    ///   [`Self::tcp_backlog`] (capped at the OS `somaxconn` ceiling by the kernel)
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
        let http_with_timeout = self.http_routes.layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(300),
        ));

        // Only gRPC requests that match no HTTP route reach the gRPC guard; any other unknown
        // URL is a plain 404 (docs/security.md, "HTTP gateway"). CORS is outermost so a
        // preflight, which carries no credentials, is answered before authentication.
        let app = http_with_timeout.fallback_service(tower::service_fn(
            move |request: axum::extract::Request| {
                let grpc_router = grpc_router.clone();
                async move {
                    if is_grpc_request(&request) {
                        grpc_router.oneshot(request).await
                    } else {
                        Ok(axum::http::StatusCode::NOT_FOUND.into_response())
                    }
                }
            },
        ));
        let app = match cors {
            Some(cors) => app.layer(cors),
            None => app,
        };

        // An operator who still sets the variable must learn it no longer has an effect.
        if std::env::var_os(LEGACY_TCP_BACKLOG_ENV).is_some() {
            tracing::warn!(
                variable = LEGACY_TCP_BACKLOG_ENV,
                config_key = "runtime.grpc.tcp_backlog",
                "environment variable is ignored; set the config key instead"
            );
        }
        let backlog = effective_backlog(self.tcp_backlog);

        let listener =
            bind_tcp_listener(self.addr, backlog).map_err(|e| ServerBuildError::Bind {
                addr: self.addr,
                source: e,
            })?;

        Ok((listener, app))
    }
}

/// Whether `request` is a gRPC or gRPC-Web call: its content type starts with `application/grpc`.
fn is_grpc_request(request: &axum::extract::Request) -> bool {
    plexspaces_common::GrpcKind::of_headers(request.headers()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn generated(dir: &std::path::Path) -> crate::CertificatePaths {
        crate::CertificateGenerator::new(dir)
            .unwrap()
            .generate_all("localhost", vec!["localhost".to_string()])
            .unwrap()
    }

    #[test]
    fn tls_config_loads_a_matching_pair_and_refuses_a_key_of_another_certificate() {
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (one, two) = (generated(first.path()), generated(second.path()));
        let path = |p: &std::path::Path| p.to_str().unwrap().to_string();

        let config =
            TlsServerConfig::from_files(&path(&one.server_cert), &path(&one.server_key), None, &[])
                .unwrap()
                .build_rustls_config()
                .unwrap();
        assert_eq!(
            config.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );

        let mismatched =
            TlsServerConfig::from_files(&path(&one.server_cert), &path(&two.server_key), None, &[])
                .unwrap();
        let error = mismatched
            .build_rustls_config()
            .err()
            .expect("a foreign key must be refused");
        assert!(error.to_string().contains("TLS config error"), "{error}");

        let missing =
            TlsServerConfig::from_files("/no/such/cert.pem", &path(&one.server_key), None, &[]);
        assert!(missing
            .err()
            .unwrap()
            .to_string()
            .contains("Cannot read cert"));
    }

    /// A CA, a server certificate and two client certificates (serials 7 and 8), plus a CRL of
    /// the CA that revokes serial 7.
    struct CrlPki {
        ca_pem: Vec<u8>,
        server_cert: Vec<u8>,
        server_key: Vec<u8>,
        clients: [(Vec<u8>, Vec<u8>); 2],
        crl_pem: Vec<u8>,
    }

    fn crl_pki() -> CrlPki {
        crl_pki_valid_until(2999)
    }

    /// As `crl_pki`, with the CRL's `nextUpdate` in January of `next_update_year`.
    fn crl_pki_valid_until(next_update_year: i32) -> CrlPki {
        use rcgen::{
            BasicConstraints, CertificateParams, CertificateRevocationListParams, IsCa,
            KeyIdMethod, KeyPair, KeyUsagePurpose, RevocationReason, RevokedCertParams,
            SerialNumber,
        };
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(vec![]).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf = |serial: u64| {
            let key = KeyPair::generate().unwrap();
            let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
            params.serial_number = Some(SerialNumber::from(serial));
            let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
            (cert.pem().into_bytes(), key.serialize_pem().into_bytes())
        };
        let (server_cert, server_key) = leaf(1);
        let crl = CertificateRevocationListParams {
            this_update: rcgen::date_time_ymd(2000, 1, 1),
            next_update: rcgen::date_time_ymd(next_update_year, 1, 1),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: vec![RevokedCertParams {
                serial_number: SerialNumber::from(7u64),
                revocation_time: rcgen::date_time_ymd(2000, 1, 2),
                reason_code: Some(RevocationReason::KeyCompromise),
                invalidity_date: None,
            }],
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&ca, &ca_key)
        .unwrap();
        CrlPki {
            ca_pem: ca.pem().into_bytes(),
            server_cert,
            server_key,
            clients: [leaf(7), leaf(8)],
            crl_pem: crl.pem().unwrap().into_bytes(),
        }
    }

    /// Runs a TLS handshake in memory between the server config and a client presenting
    /// `client`; the server's verdict on the client certificate is the result.
    fn mutual_handshake(
        server: Arc<rustls::ServerConfig>,
        pki: &CrlPki,
        client: &(Vec<u8>, Vec<u8>),
    ) -> Result<(), rustls::Error> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(
            rustls_pemfile::certs(&mut pki.ca_pem.as_slice())
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
        );
        let chain = rustls_pemfile::certs(&mut client.0.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = rustls_pemfile::private_key(&mut client.1.as_slice())
            .unwrap()
            .unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)
            .unwrap();
        let mut c = rustls::ClientConnection::new(
            Arc::new(client_config),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut s = rustls::ServerConnection::new(server).unwrap();
        // Bounded: a handshake needs a handful of flights, never this many.
        for _ in 0..16 {
            let mut buffer = Vec::new();
            while c.wants_write() {
                c.write_tls(&mut buffer).unwrap();
            }
            s.read_tls(&mut buffer.as_slice()).unwrap();
            s.process_new_packets()?;
            let mut buffer = Vec::new();
            while s.wants_write() {
                s.write_tls(&mut buffer).unwrap();
            }
            c.read_tls(&mut buffer.as_slice()).unwrap();
            c.process_new_packets()?;
            if !s.is_handshaking() && !c.is_handshaking() {
                // TLS 1.3: the client's certificate reaches the server in its last flight.
                let mut buffer = Vec::new();
                while c.wants_write() {
                    c.write_tls(&mut buffer).unwrap();
                }
                if !buffer.is_empty() {
                    s.read_tls(&mut buffer.as_slice()).unwrap();
                    s.process_new_packets()?;
                }
                return Ok(());
            }
        }
        panic!("the handshake did not finish");
    }

    #[test]
    fn a_revoked_client_certificate_is_refused_and_an_unlisted_one_is_served() {
        let pki = crl_pki();
        let config = |crls: Vec<Vec<u8>>| {
            TlsServerConfig {
                cert_pem: pki.server_cert.clone(),
                key_pem: pki.server_key.clone(),
                client_ca_pem: Some(pki.ca_pem.clone()),
                crl_pems: crls,
            }
            .build_rustls_config()
            .unwrap()
        };

        let with_crl = config(vec![pki.crl_pem.clone()]);
        assert!(mutual_handshake(with_crl.clone(), &pki, &pki.clients[1]).is_ok());
        let error = mutual_handshake(with_crl, &pki, &pki.clients[0]).unwrap_err();
        assert!(format!("{error:?}").contains("Revoked"), "{error:?}");

        // Without the list the revoked certificate is still accepted: revocation is opt-in.
        assert!(mutual_handshake(config(vec![]), &pki, &pki.clients[0]).is_ok());
    }

    #[test]
    fn a_malformed_crl_fails_the_build_instead_of_being_ignored() {
        let pki = crl_pki();
        let result = TlsServerConfig {
            cert_pem: pki.server_cert,
            key_pem: pki.server_key,
            client_ca_pem: Some(pki.ca_pem),
            crl_pems: vec![
                b"-----BEGIN X509 CRL-----\nbm90IGEgY3Js\n-----END X509 CRL-----\n".to_vec(),
            ],
        }
        .build_rustls_config();
        let error = result
            .err()
            .expect("a malformed CRL must be refused")
            .to_string();
        assert!(error.contains("Invalid CRL"), "{error}");
    }

    /// The set of `pki` with `crls` as its revocation files, built.
    fn build_with_crls(
        pki: &CrlPki,
        crls: Vec<Vec<u8>>,
    ) -> Result<Arc<rustls::ServerConfig>, Box<dyn std::error::Error + Send + Sync>> {
        TlsServerConfig {
            cert_pem: pki.server_cert.clone(),
            key_pem: pki.server_key.clone(),
            client_ca_pem: Some(pki.ca_pem.clone()),
            crl_pems: crls,
        }
        .build_rustls_config()
    }

    #[test]
    fn a_crl_file_without_a_crl_is_refused_instead_of_switching_revocation_off() {
        let pki = crl_pki();
        // Empty (a refresher truncating the file), a DER file and a certificate PEM all
        // parse to no list, which rustls would treat as "revocation not configured".
        for (what, file) in [
            ("empty", Vec::new()),
            ("der", vec![0x30, 0x03, 0x02, 0x01, 0x01]),
            ("certificate", pki.ca_pem.clone()),
        ] {
            let error = build_with_crls(&pki, vec![file]).err().unwrap().to_string();
            assert!(
                error.contains("holds no PEM `X509 CRL` block"),
                "{what}: {error}"
            );
        }
    }

    #[test]
    fn an_expired_crl_is_refused_at_load_and_a_current_one_is_served() {
        let expired = build_with_crls(
            &crl_pki_valid_until(2001),
            vec![crl_pki_valid_until(2001).crl_pem],
        );
        let error = expired
            .err()
            .expect("an expired CRL must be refused")
            .to_string();
        assert!(error.contains("expired"), "{error}");

        let pki = crl_pki();
        assert!(build_with_crls(&pki, vec![pki.crl_pem.clone()]).is_ok());
    }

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
        let response = app
            .oneshot(preflight("https://evil.example"))
            .await
            .unwrap();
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
        let denied = app
            .oneshot(preflight("https://evil.example"))
            .await
            .unwrap();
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
        let error = app_with_origins(vec!["bad\norigin".into()])
            .await
            .unwrap_err();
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
            let refused = validate_cors_origin(bad);
            assert!(
                matches!(refused, Err(ServerBuildError::InvalidCorsOrigin(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn an_origin_is_allowed_when_listed_or_when_it_is_a_served_host() {
        let listed = vec!["https://console.example.com".to_string()];
        let served = vec!["node.example:8080".to_string(), "other.example".to_string()];
        let host = Some("node.example:8080");
        for (allowed, origin, host, expected) in [
            (&listed[..], "https://console.example.com", host, true),
            (&listed[..], "https://other.example.com", host, false),
            // A listed Host with the same authority, either scheme, case-insensitive.
            (&[][..], "http://node.example:8080", host, true),
            (&[][..], "https://NODE.example:8080", host, true),
            (
                &[][..],
                "http://node.example:8080",
                Some("NODE.example:8080"),
                true,
            ),
            // The port must match the listed entry, and a portless entry matches only no port.
            (
                &[][..],
                "http://node.example:9090",
                Some("node.example:9090"),
                false,
            ),
            (&[][..], "http://node.example", Some("node.example"), false),
            (&[][..], "http://other.example", Some("other.example"), true),
            (
                &[][..],
                "http://other.example:80",
                Some("other.example:80"),
                false,
            ),
            (&[][..], "http://node.example:8080", None, false),
            // Origin and Host differ: the Host is served but the Origin is not that page.
            (&[][..], "http://evil.example", host, false),
            // The list is compared exactly, like the CORS layer: no prefix, no case folding.
            (&listed[..], "https://console.example.com:443", host, false),
            (&listed[..], "https://CONSOLE.example.com", host, false),
            // Not an origin: refused even when it equals a listed entry or the host.
            (&["null".to_string()][..], "null", host, false),
            (&[][..], "node.example:8080", host, false),
            (
                &["https://a.example/".to_string()][..],
                "https://a.example/",
                host,
                false,
            ),
            // The wildcard admits every well-formed origin, as the CORS layer does.
            (
                &["*".to_string()][..],
                "https://anything.example",
                host,
                true,
            ),
            (&["*".to_string()][..], "null", host, false),
        ] {
            assert_eq!(
                origin_is_allowed(allowed, &served, false, origin, host),
                expected,
                "{origin} {host:?} {allowed:?}"
            );
        }
    }

    #[test]
    fn dns_rebinding_with_origin_equal_to_an_unlisted_host_is_refused() {
        for loopback_bind in [false, true] {
            assert!(
                !origin_is_allowed(
                    &[],
                    &[],
                    loopback_bind,
                    "http://evil.example",
                    Some("evil.example")
                ),
                "bind loopback: {loopback_bind}"
            );
            // Listing another host does not admit this one.
            let served = vec!["node.example".to_string()];
            assert!(!origin_is_allowed(
                &[],
                &served,
                loopback_bind,
                "https://evil.example:443",
                Some("evil.example:443")
            ));
        }
    }

    #[test]
    fn a_loopback_host_is_served_only_on_a_loopback_bind() {
        for host in [
            "localhost:8000",
            "LOCALHOST",
            "127.0.0.1:8000",
            "127.9.9.9",
            "[::1]:8000",
        ] {
            let origin = format!("http://{host}");
            assert!(
                origin_is_allowed(&[], &[], true, &origin, Some(host)),
                "{host}"
            );
            assert!(
                !origin_is_allowed(&[], &[], false, &origin, Some(host)),
                "{host}"
            );
        }
        // Names and addresses that are not loopback never take the shortcut.
        for host in [
            "localhost.evil.example",
            "128.0.0.1",
            "127.0.0.1.evil.example",
            "[::2]:80",
            "[::1]x",
            "0.0.0.0:80",
        ] {
            let origin = format!("http://{host}");
            assert!(
                !origin_is_allowed(&[], &[], true, &origin, Some(host)),
                "{host}"
            );
        }
    }

    #[test]
    fn a_listed_cors_origin_is_allowed_whatever_the_host_and_bind() {
        let listed = vec!["https://console.example.com".to_string()];
        for host in [None, Some("evil.example"), Some("localhost:8000")] {
            for loopback_bind in [false, true] {
                assert!(origin_is_allowed(
                    &listed,
                    &[],
                    loopback_bind,
                    "https://console.example.com",
                    host
                ));
            }
        }
    }

    #[test]
    fn the_backlog_is_the_configured_value_or_the_default_for_zero() {
        assert_eq!(effective_backlog(0), DEFAULT_TCP_BACKLOG);
        assert_eq!(effective_backlog(1), 1);
        assert_eq!(effective_backlog(4096), 4096);
        assert_eq!(effective_backlog(u32::MAX), u32::MAX);
    }

    #[tokio::test]
    async fn a_server_builds_with_a_configured_backlog() {
        for backlog in [0, 16] {
            let (listener, _app) = GrpcHttpServerBuilder::new("127.0.0.1:0".parse().unwrap())
                .tcp_backlog(backlog)
                .build()
                .await
                .unwrap();
            assert!(listener.local_addr().is_ok(), "backlog {backlog}");
        }
    }

    #[tokio::test]
    async fn a_path_or_null_origin_fails_the_build() {
        for bad in [
            "https://console.example.com/",
            "null",
            "https://console.example.com/app",
        ] {
            let error = app_with_origins(vec![bad.into()]).await.unwrap_err();
            assert!(
                matches!(error, ServerBuildError::InvalidCorsOrigin(_)),
                "{bad}"
            );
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
        assert!(
            allowed.contains("x-accept-content-transfer-encoding"),
            "{allowed}"
        );
    }

    #[tokio::test]
    async fn listener_does_not_share_its_port_with_other_sockets() {
        let (listener, _app) = GrpcHttpServerBuilder::new("127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        let taken = listener.local_addr().unwrap();
        let second = bind_tcp_listener(taken, 16);
        let refused = second.expect_err("a second bind must be refused");
        assert_eq!(refused.kind(), std::io::ErrorKind::AddrInUse, "{taken}");
    }
}
