// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! The accept loop every public listener of the node runs (main HTTP/gRPC port, blob REST port).
//!
//! # Purpose
//! `axum::serve` has no way to bound how long a client may take to send its request head, so a
//! client trickling one header byte at a time holds a connection (and a file descriptor)
//! forever. This loop serves the same protocols (HTTP/1 with upgrades for WebSocket, cleartext
//! HTTP/2 for gRPC and h2 WebSocket) on hyper-util and bounds the head read.
//!
//! # Design decisions
//! - The head is bounded in two places: hyper's `header_read_timeout` covers HTTP/1 once the
//!   protocol is known; [`SniffDeadline`] covers the bytes before that, because hyper-util's
//!   protocol detection waits without a limit for the 24-byte HTTP/2 preface while the bytes
//!   still match it (a client sending `P` and stalling would hold the connection).
//! - Graceful shutdown uses hyper-util's `GracefulShutdown`: when `stop` completes the listener
//!   closes, open connections finish their requests and are then waited for. Rejected
//!   alternative: dropping the serve future, which would cut the requests the drain stage
//!   waits for.
//! - The limit is a fixed 10 s (`ServeLimits::default`): the head of a request is a few KB, so
//!   a legitimate client needs far less, and a knob would only invite values that reopen the
//!   hole. An idle HTTP/1 keep-alive connection is closed by the same timer; clients reconnect.
//! - HTTP/2 has no head timeout (its streams are multiplexed); a connection that goes silent is
//!   closed by PING keep-alive instead: `runtime.grpc.keepalive_interval_seconds` of silence,
//!   then 20 s for the ack. Compliant clients (tonic, browsers) ack automatically.
//! - `runtime.grpc.max_connections` bounds the open connections of each listener with a
//!   semaphore permit held for the life of a connection. At the limit the loop stops calling
//!   `accept`, so further clients queue in the kernel backlog instead of exhausting descriptors
//!   (nginx `worker_connections` and Envoy `max_connections` behave alike). Rejected: closing
//!   the surplus connections at once, which turns a burst into failed requests.
//! - A client that sends its head and then trickles the body is bounded by
//!   [`limit_body_idle`], applied to the REST routes only: gRPC client streams and WebSocket
//!   sessions legitimately sit idle between frames.

use axum::extract::ConnectInfo;
use axum::Router;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, TryAcquireError};
use tokio::time::Sleep;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

/// How long a client may take to send its request head (HTTP/1) or the HTTP/2 preface.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Pause after an accept error that is not about one client (descriptor exhaustion), so the loop
/// does not spin at full speed while the condition lasts; the same pause as axum's.
const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

/// TLS handshakes that run at once on one listener. A handshake costs asymmetric crypto on the
/// runtime workers (more with client-certificate verification), so a flood of them must not
/// starve the connections already served; the surplus waits within its own deadline. This is
/// not a replacement for a per-address limit at the network edge.
const MAX_CONCURRENT_HANDSHAKES: usize = 256;

/// Time a client has to ack an HTTP/2 keep-alive PING before the connection is closed.
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// `runtime.grpc.max_connections` when it is 0 (unset).
const DEFAULT_MAX_CONNECTIONS: u32 = 10_000;

/// `runtime.grpc.keepalive_interval_seconds` when it is 0 (unset).
const DEFAULT_KEEPALIVE_SECONDS: u64 = 30;

/// Longest a REST request body may stall between two frames.
pub(crate) const REST_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The client connection preface of HTTP/2 (RFC 9113 section 3.4).
const H2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Limits applied to a listener and its connections.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ServeLimits {
    /// Time a client has to send its request head or the HTTP/2 preface.
    pub header_read_timeout: Duration,
    /// Open connections at once; the loop stops accepting at the limit.
    pub max_connections: usize,
    /// Silence after which an HTTP/2 connection is pinged.
    pub keepalive_interval: Duration,
    /// Time the client has to ack that ping before the connection is closed.
    pub keepalive_timeout: Duration,
}

impl ServeLimits {
    /// The limits of `runtime.grpc`; 0 selects the default of that field.
    pub(crate) fn new(max_connections: u32, keepalive_interval_seconds: u64) -> Self {
        let max_connections = if max_connections == 0 {
            DEFAULT_MAX_CONNECTIONS
        } else {
            max_connections
        };
        let keepalive = if keepalive_interval_seconds == 0 {
            DEFAULT_KEEPALIVE_SECONDS
        } else {
            keepalive_interval_seconds
        };
        Self {
            header_read_timeout: HEADER_READ_TIMEOUT,
            max_connections: max_connections as usize,
            keepalive_interval: Duration::from_secs(keepalive),
            keepalive_timeout: KEEPALIVE_TIMEOUT,
        }
    }
}

impl Default for ServeLimits {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

/// Bounds how long a REST request body may stall between two frames (30 s). Not for gRPC or
/// WebSocket routes (see the module doc).
pub(crate) fn limit_body_idle(router: Router, idle: Duration) -> Router {
    router.layer(tower_http::timeout::RequestBodyTimeoutLayer::new(idle))
}

/// The TLS acceptor of a listener, following certificate reloads: every connection takes the
/// acceptor that is current when it is accepted, so a renewed certificate serves new connections
/// while open ones finish on the old one. A watch channel instead of a lock around the acceptor:
/// readers never wait for the reloader.
#[derive(Clone)]
pub(crate) struct ReloadableAcceptor(tokio::sync::watch::Receiver<TlsAcceptor>);

impl ReloadableAcceptor {
    /// An acceptor and the sender that replaces it.
    pub(crate) fn new(initial: TlsAcceptor) -> (tokio::sync::watch::Sender<TlsAcceptor>, Self) {
        let (tx, rx) = tokio::sync::watch::channel(initial);
        (tx, Self(rx))
    }

    /// The acceptor to use for a connection accepted now.
    pub(crate) fn current(&self) -> TlsAcceptor {
        self.0.borrow().clone()
    }

    /// Completes when the acceptor was replaced.
    #[cfg(test)]
    pub(crate) async fn changed(&mut self) -> Result<(), tokio::sync::watch::error::RecvError> {
        self.0.changed().await
    }
}

#[cfg(test)]
impl From<TlsAcceptor> for ReloadableAcceptor {
    /// A fixed acceptor that is never replaced.
    fn from(acceptor: TlsAcceptor) -> Self {
        Self::new(acceptor).1
    }
}

/// Accepts connections on `listener` and serves `app` on them until `stop` completes, then waits
/// for the connections that were open.
///
/// With `tls` every connection first completes a TLS handshake (bounded by the same head
/// deadline, so a client that stalls in the handshake holds a connection no longer than one that
/// stalls in its head); the decrypted stream is then served exactly like a plain one.
///
/// Every request carries `ConnectInfo<SocketAddr>` (the peer address) for the failed-auth
/// limiter. An accept error never ends the loop: the listener is the node's only entry.
pub(crate) async fn serve_connections(
    listener: TcpListener,
    app: Router,
    limits: ServeLimits,
    tls: Option<ReloadableAcceptor>,
    stop: impl Future<Output = ()>,
) {
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout);
    // WebSocket over HTTP/2 uses the extended CONNECT method.
    builder
        .http2()
        .enable_connect_protocol()
        .timer(TokioTimer::new())
        .keep_alive_interval(limits.keepalive_interval)
        .keep_alive_timeout(limits.keepalive_timeout);

    let graceful = GracefulShutdown::new();
    let permits = Arc::new(Semaphore::new(limits.max_connections));
    let handshakes = Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES));
    // Owned here so that dropping this future (the shutdown bound passing) aborts what is left.
    let mut tasks = tokio::task::JoinSet::new();
    // One warning per saturation episode, not one per accepted connection.
    let mut limit_logged = false;
    tokio::pin!(stop);
    loop {
        while tasks.try_join_next().is_some() {}
        let permit = match permits.clone().try_acquire_owned() {
            Ok(permit) => {
                limit_logged = false;
                permit
            }
            Err(TryAcquireError::NoPermits) => {
                metrics::counter!("plexspaces_http_connection_limit_reached_total").increment(1);
                if !std::mem::replace(&mut limit_logged, true) {
                    tracing::warn!(
                        max_connections = limits.max_connections,
                        "connection limit reached; accepting paused"
                    );
                }
                tokio::select! {
                    () = &mut stop => break,
                    permit = permits.clone().acquire_owned() => permit.expect("never closed"),
                }
            }
            Err(TryAcquireError::Closed) => unreachable!("the semaphore is never closed"),
        };
        let accepted = tokio::select! {
            () = &mut stop => break,
            accepted = listener.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(connection) => connection,
            Err(error) => {
                if !is_client_error(&error) {
                    tracing::warn!(%error, "accept failed; backing off");
                    tokio::select! {
                        () = &mut stop => break,
                        () = tokio::time::sleep(ACCEPT_BACKOFF) => {}
                    }
                }
                continue;
            }
        };
        let connection = Connection {
            builder: builder.clone(),
            app: app.clone(),
            watcher: graceful.watcher(),
            peer,
        };
        let tls = tls.as_ref().map(ReloadableAcceptor::current);
        let handshakes = handshakes.clone();
        tasks.spawn(async move {
            let _permit = permit;
            let deadline = tokio::time::Instant::now() + limits.header_read_timeout;
            match tls {
                None => connection.serve(stream, limits.header_read_timeout).await,
                Some(acceptor) => {
                    let secured = async {
                        let _handshake = handshakes.acquire_owned().await.ok()?;
                        acceptor
                            .accept(stream)
                            .await
                            .map_err(|error| {
                                tracing::debug!(%error, %peer, "TLS handshake failed");
                            })
                            .ok()
                    };
                    match tokio::time::timeout_at(deadline, secured).await {
                        // What is left of the budget is what the client has to show its protocol.
                        Ok(Some(secured)) => {
                            let left =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            connection.serve(secured, left).await
                        }
                        Ok(None) => {}
                        Err(_) => tracing::debug!(%peer, "TLS handshake timed out"),
                    }
                }
            }
        });
    }
    // The listener closes first so new clients are refused while the open ones finish.
    drop(listener);
    graceful.shutdown().await;
    // Connections ended; this only reaps handles.
    tasks.abort_all();
}

/// What serving one accepted connection needs.
struct Connection {
    builder: auto::Builder<TokioExecutor>,
    app: Router,
    watcher: hyper_util::server::graceful::Watcher,
    peer: SocketAddr,
}

impl Connection {
    /// Serves HTTP/1 (with upgrades) or HTTP/2 on `io` until it ends or the node drains. The
    /// client has `sniff_budget` to show its protocol; the request head has the builder's full
    /// `header_read_timeout`, which hyper starts only when the head begins.
    async fn serve<IO>(self, io: IO, sniff_budget: Duration)
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let peer = self.peer;
        let service = TowerToHyperService::new(tower::service_fn({
            let app = self.app;
            move |mut request: hyper::Request<Incoming>| {
                request.extensions_mut().insert(ConnectInfo(peer));
                app.clone().oneshot(request.map(axum::body::Body::new))
            }
        }));
        let io = TokioIo::new(SniffDeadline::new(io, sniff_budget));
        let connection = self.builder.serve_connection_with_upgrades(io, service);
        if let Err(error) = self.watcher.watch(connection).await {
            tracing::debug!(%error, %peer, "connection ended with an error");
        }
    }
}

/// An accept error caused by one client that went away before it was accepted, as opposed to
/// the process running out of descriptors or memory.
fn is_client_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::Interrupted
    )
}

/// A connection whose reads fail with `TimedOut` unless the first bytes decide the protocol in
/// time.
///
/// hyper-util reads up to 24 bytes to tell HTTP/2 from HTTP/1: the first byte that differs from
/// the HTTP/2 preface means HTTP/1, 24 matching bytes mean HTTP/2. The deadline is armed at
/// construction and dropped as soon as either is seen, so it costs nothing afterwards.
struct SniffDeadline<IO> {
    io: IO,
    /// `None` once the protocol is decided.
    deadline: Option<Pin<Box<Sleep>>>,
    /// Leading bytes seen so far that match the HTTP/2 preface.
    matched: usize,
}

impl<IO> SniffDeadline<IO> {
    fn new(io: IO, limit: Duration) -> Self {
        Self {
            io,
            deadline: Some(Box::pin(tokio::time::sleep(limit))),
            matched: 0,
        }
    }

    /// Drops the deadline once `received` shows the protocol: a byte that differs from the
    /// preface (HTTP/1) or the whole preface (HTTP/2), the same rule as hyper-util's detection.
    fn observe(&mut self, received: &[u8]) {
        for byte in received {
            if *byte != H2_PREFACE[self.matched] {
                self.deadline = None;
                return;
            }
            self.matched += 1;
            if self.matched == H2_PREFACE.len() {
                self.deadline = None;
                return;
            }
        }
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for SniffDeadline<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some(deadline) = this.deadline.as_mut() {
            if deadline.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        }
        let before = buf.filled().len();
        match Pin::new(&mut this.io).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if this.deadline.is_some() {
                    this.observe(&buf.filled()[before..]);
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for SniffDeadline<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_test_utils::wait::HANG_GUARD;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    /// Limits far shorter than any real client needs, for the tests that wait for the server to
    /// give up on a stalled client. Tests of well-behaved clients use `ServeLimits::default()`.
    const SHORT_LIMIT: ServeLimits = ServeLimits {
        header_read_timeout: Duration::from_millis(50),
        max_connections: 10,
        keepalive_interval: Duration::from_millis(50),
        keepalive_timeout: Duration::from_millis(50),
    };

    struct Server {
        addr: SocketAddr,
        stop: oneshot::Sender<()>,
        task: JoinHandle<()>,
    }

    impl Server {
        async fn start(app: Router, limits: ServeLimits) -> Self {
            Self::start_with_tls(app, limits, None).await
        }

        async fn start_with_tls(
            app: Router,
            limits: ServeLimits,
            tls: Option<TlsAcceptor>,
        ) -> Self {
            Self::start_with_reloadable(app, limits, tls.map(Into::into)).await
        }

        async fn start_with_reloadable(
            app: Router,
            limits: ServeLimits,
            tls: Option<ReloadableAcceptor>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (stop, stop_rx) = oneshot::channel::<()>();
            let task = tokio::spawn(serve_connections(listener, app, limits, tls, async move {
                let _ = stop_rx.await;
            }));
            Self { addr, stop, task }
        }

        async fn stop(self) {
            self.stop.send(()).unwrap();
            tokio::time::timeout(HANG_GUARD, self.task)
                .await
                .unwrap()
                .unwrap();
        }
    }

    fn peer_echo_app() -> Router {
        Router::new().route(
            "/",
            axum::routing::get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                peer.to_string()
            }),
        )
    }

    /// Reads until the server closes the connection; panics when it does not within the guard.
    async fn closed_by_server(client: &mut TcpStream) -> String {
        let mut received = Vec::new();
        tokio::time::timeout(HANG_GUARD, client.read_to_end(&mut received))
            .await
            .expect("the server must close a stalled connection")
            .ok();
        String::from_utf8_lossy(&received).into_owned()
    }

    #[tokio::test]
    async fn dropping_the_server_ends_connections_that_would_never_finish() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let app = Router::new().route(
            "/",
            axum::routing::get({
                let entered = entered.clone();
                move || {
                    let entered = entered.clone();
                    async move {
                        entered.notify_one();
                        std::future::pending::<&'static str>().await
                    }
                }
            }),
        );
        let server = Server::start(app, ServeLimits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: node\r\n\r\n")
            .await
            .unwrap();
        entered.notified().await;

        // The shutdown bound passing drops the serve future; its connections must go with it.
        server.task.abort();
        assert_eq!(closed_by_server(&mut client).await, "");
    }

    #[tokio::test]
    async fn a_request_head_that_never_completes_is_closed() {
        let server = Server::start(peer_echo_app(), SHORT_LIMIT).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: node\r\n")
            .await
            .unwrap();

        assert_eq!(closed_by_server(&mut client).await, "");
        server.stop().await;
    }

    #[tokio::test]
    async fn a_connection_that_stalls_inside_the_http2_preface_is_closed() {
        let server = Server::start(peer_echo_app(), SHORT_LIMIT).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client.write_all(&H2_PREFACE[..3]).await.unwrap();

        assert_eq!(closed_by_server(&mut client).await, "");
        server.stop().await;
    }

    #[tokio::test]
    async fn a_connection_that_sends_nothing_is_closed() {
        let server = Server::start(peer_echo_app(), SHORT_LIMIT).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();

        assert_eq!(closed_by_server(&mut client).await, "");
        server.stop().await;
    }

    #[tokio::test]
    async fn a_request_carries_the_peer_address_as_connect_info() {
        let server = Server::start(peer_echo_app(), ServeLimits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: node\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();

        let response = closed_by_server(&mut client).await;
        assert!(
            response.ends_with(&client.local_addr().unwrap().to_string()),
            "{response}"
        );
        server.stop().await;
    }

    #[tokio::test]
    async fn cleartext_http2_is_served_for_grpc() {
        let server = Server::start(peer_echo_app(), ServeLimits::default()).await;
        let client = reqwest::Client::builder()
            .http2_prior_knowledge()
            .build()
            .unwrap();
        let response = client
            .get(format!("http://{}/", server.addr))
            .send()
            .await
            .unwrap();

        assert_eq!(response.version(), reqwest::Version::HTTP_2);
        assert_eq!(response.status(), 200);
        server.stop().await;
    }

    #[tokio::test]
    async fn a_websocket_upgrade_is_served() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use futures::{SinkExt, StreamExt};

        async fn echo(mut socket: WebSocket) {
            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                if socket.send(Message::Text(text)).await.is_err() {
                    break;
                }
            }
        }
        let app = Router::new().route(
            "/ws",
            axum::routing::get(|upgrade: WebSocketUpgrade| async move { upgrade.on_upgrade(echo) }),
        );
        let server = Server::start(app, ServeLimits::default()).await;

        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", server.addr))
            .await
            .unwrap();
        socket
            .send(tokio_tungstenite::tungstenite::Message::text("ping"))
            .await
            .unwrap();
        let reply = tokio::time::timeout(HANG_GUARD, socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(reply.into_text().unwrap().as_str(), "ping");
        socket.close(None).await.unwrap();
        server.stop().await;
    }

    #[tokio::test]
    async fn a_silent_http2_connection_is_closed_when_it_does_not_ack_the_keepalive_ping() {
        let server = Server::start(peer_echo_app(), SHORT_LIMIT).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        // The preface and an empty SETTINGS frame; the client then never answers a PING.
        client.write_all(H2_PREFACE).await.unwrap();
        client
            .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
            .await
            .unwrap();

        closed_by_server(&mut client).await;
        server.stop().await;
    }

    fn body_echo_app() -> Router {
        let app = Router::new().route(
            "/",
            axum::routing::post(|body: axum::body::Bytes| async move { body.len().to_string() }),
        );
        limit_body_idle(app, Duration::from_millis(50))
    }

    #[tokio::test]
    async fn a_request_body_that_stalls_is_refused() {
        let server = Server::start(body_echo_app(), ServeLimits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client
            .write_all(b"POST / HTTP/1.1\r\nHost: node\r\nContent-Length: 10\r\n\r\nabc")
            .await
            .unwrap();

        let response = closed_by_server(&mut client).await;
        assert!(!response.starts_with("HTTP/1.1 200"), "{response}");
        server.stop().await;
    }

    #[tokio::test]
    async fn a_request_body_that_arrives_is_served() {
        let server = Server::start(body_echo_app(), ServeLimits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client
            .write_all(
                b"POST / HTTP/1.1\r\nHost: node\r\nContent-Length: 3\r\n\
                Connection: close\r\n\r\nabc",
            )
            .await
            .unwrap();

        let response = closed_by_server(&mut client).await;
        assert!(
            response.starts_with("HTTP/1.1 200") && response.ends_with('3'),
            "{response}"
        );
        server.stop().await;
    }

    #[tokio::test]
    async fn at_the_connection_limit_a_new_client_waits_until_a_connection_closes() {
        let hold = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(tokio::sync::Notify::new());
        let app = Router::new().route(
            "/",
            axum::routing::get({
                let (hold, started) = (hold.clone(), started.clone());
                move || async move {
                    started.notify_one();
                    hold.notified().await;
                    "done"
                }
            }),
        );
        let limits = ServeLimits {
            max_connections: 1,
            ..ServeLimits::default()
        };
        let server = Server::start(app, limits).await;
        let request = b"GET / HTTP/1.1\r\nHost: node\r\nConnection: close\r\n\r\n";
        let mut first = TcpStream::connect(server.addr).await.unwrap();
        first.write_all(request).await.unwrap();
        tokio::time::timeout(HANG_GUARD, started.notified())
            .await
            .unwrap();

        // The kernel completes the handshake, but the loop does not accept it: no handler runs.
        // The short timeout can only pass spuriously, never fail under load, and the first
        // mutation (no limit) makes the second handler start at once and fail it.
        let mut second = TcpStream::connect(server.addr).await.unwrap();
        second.write_all(request).await.unwrap();
        let waited = tokio::time::timeout(Duration::from_millis(200), started.notified()).await;
        let error = waited.expect_err("the second client must wait for a free slot");
        assert_eq!(error.to_string(), "deadline has elapsed");

        hold.notify_one();
        assert!(closed_by_server(&mut first).await.ends_with("done"));
        hold.notify_one();
        assert!(closed_by_server(&mut second).await.ends_with("done"));
        server.stop().await;
    }

    /// A CA and a certificate for `localhost` signed by it, written to a temp directory.
    struct Pki {
        _dir: tempfile::TempDir,
        paths: plexspaces_grpc_middleware::CertificatePaths,
    }

    impl Pki {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let generator =
                plexspaces_grpc_middleware::CertificateGenerator::new(dir.path()).unwrap();
            let paths = generator
                .generate_all("localhost", vec!["localhost".to_string()])
                .unwrap();
            Self { _dir: dir, paths }
        }

        fn acceptor(&self, mutual: bool) -> TlsAcceptor {
            let ca = mutual.then(|| self.paths.ca_cert.to_str().unwrap());
            let config = plexspaces_grpc_middleware::TlsServerConfig::from_files(
                self.paths.server_cert.to_str().unwrap(),
                self.paths.server_key.to_str().unwrap(),
                ca,
                &[],
            )
            .unwrap()
            .build_rustls_config()
            .unwrap();
            TlsAcceptor::from(config)
        }

        /// A client that trusts the CA, presenting the certificate (signed by that CA) when asked.
        fn connector(&self, identity: Option<&Pki>) -> tokio_rustls::TlsConnector {
            self.connector_with_alpn(identity, vec![])
        }

        /// Like [`Self::connector`], offering `alpn` protocols.
        fn connector_with_alpn(
            &self,
            identity: Option<&Pki>,
            alpn: Vec<Vec<u8>>,
        ) -> tokio_rustls::TlsConnector {
            use rustls::pki_types::{CertificateDer, PrivateKeyDer};
            let read = |path: &std::path::Path| std::fs::read(path).unwrap();
            let ca = rustls_pemfile::certs(&mut read(&self.paths.ca_cert).as_slice())
                .collect::<Result<Vec<CertificateDer<'static>>, _>>()
                .unwrap();
            let mut roots = rustls::RootCertStore::empty();
            roots.add_parsable_certificates(ca);
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let builder = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots);
            let mut config = if let Some(identity) = identity {
                let chain =
                    rustls_pemfile::certs(&mut read(&identity.paths.server_cert).as_slice())
                        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
                        .unwrap();
                let key: PrivateKeyDer<'static> =
                    rustls_pemfile::private_key(&mut read(&identity.paths.server_key).as_slice())
                        .unwrap()
                        .unwrap();
                builder.with_client_auth_cert(chain, key).unwrap()
            } else {
                builder.with_no_client_auth()
            };
            config.alpn_protocols = alpn;
            tokio_rustls::TlsConnector::from(Arc::new(config))
        }
    }

    /// Sends one request over TLS and returns the response text, or the error of the handshake
    /// or of the first read (a rejected client certificate surfaces there under TLS 1.3).
    async fn https_get(
        addr: SocketAddr,
        connector: &tokio_rustls::TlsConnector,
    ) -> io::Result<String> {
        let tcp = TcpStream::connect(addr).await?;
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls = connector.connect(name, tcp).await?;
        tls.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = Vec::new();
        tokio::time::timeout(HANG_GUARD, tls.read_to_end(&mut response))
            .await
            .expect("the answer must arrive")?;
        Ok(String::from_utf8_lossy(&response).into_owned())
    }

    #[tokio::test]
    async fn a_tls_listener_serves_a_client_that_trusts_its_certificate() {
        let pki = Pki::new();
        let server = Server::start_with_tls(
            peer_echo_app(),
            ServeLimits::default(),
            Some(pki.acceptor(false)),
        )
        .await;

        let response = https_get(server.addr, &pki.connector(None)).await.unwrap();

        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        server.stop().await;
    }

    #[tokio::test]
    async fn a_renewed_certificate_serves_new_connections_while_open_ones_finish() {
        let (old, new) = (Pki::new(), Pki::new());
        let (replace, acceptor) = ReloadableAcceptor::new(old.acceptor(false));
        let server =
            Server::start_with_reloadable(peer_echo_app(), ServeLimits::default(), Some(acceptor))
                .await;
        // Open before the swap: it was accepted with the old certificate.
        let tcp = TcpStream::connect(server.addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut open = old.connector(None).connect(name, tcp).await.unwrap();

        replace.send_replace(new.acceptor(false));

        assert!(https_get(server.addr, &new.connector(None))
            .await
            .unwrap()
            .starts_with("HTTP/1.1 200"));
        let refused = https_get(server.addr, &old.connector(None))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("certificate"), "{refused}");
        open.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(HANG_GUARD, open.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"));
        server.stop().await;
    }

    #[tokio::test]
    async fn http2_is_negotiated_and_served_over_tls() {
        use hyper_util::rt::{TokioExecutor, TokioIo};
        let pki = Pki::new();
        let server = Server::start_with_tls(
            peer_echo_app(),
            ServeLimits::default(),
            Some(pki.acceptor(false)),
        )
        .await;
        let tcp = TcpStream::connect(server.addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let tls = pki
            .connector_with_alpn(None, vec![b"h2".to_vec()])
            .connect(name, tcp)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));

        let (mut send, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
        tokio::spawn(connection);
        let request = hyper::Request::get("https://localhost/")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let response = tokio::time::timeout(HANG_GUARD, send.send_request(request))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(response.version(), hyper::Version::HTTP_2);
        assert_eq!(response.status(), 200);
        server.stop().await;
    }

    #[tokio::test]
    async fn a_secure_websocket_upgrade_is_served_over_tls() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use futures::{SinkExt, StreamExt};

        async fn echo(mut socket: WebSocket) {
            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                if socket.send(Message::Text(text)).await.is_err() {
                    break;
                }
            }
        }
        let app = Router::new().route(
            "/ws",
            axum::routing::get(|upgrade: WebSocketUpgrade| async move { upgrade.on_upgrade(echo) }),
        );
        let pki = Pki::new();
        let server =
            Server::start_with_tls(app, ServeLimits::default(), Some(pki.acceptor(false))).await;
        let tcp = TcpStream::connect(server.addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let tls = pki
            .connector_with_alpn(None, vec![b"http/1.1".to_vec()])
            .connect(name, tcp)
            .await
            .unwrap();

        let (mut socket, _) = tokio_tungstenite::client_async("wss://localhost/ws", tls)
            .await
            .unwrap();
        socket
            .send(tokio_tungstenite::tungstenite::Message::text("ping"))
            .await
            .unwrap();
        let reply = tokio::time::timeout(HANG_GUARD, socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(reply.into_text().unwrap().as_str(), "ping");
        socket.close(None).await.unwrap();
        server.stop().await;
    }

    #[tokio::test]
    async fn a_plain_client_gets_no_answer_from_a_tls_listener() {
        let pki = Pki::new();
        let server = Server::start_with_tls(
            peer_echo_app(),
            ServeLimits::default(),
            Some(pki.acceptor(false)),
        )
        .await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: node\r\n\r\n")
            .await
            .unwrap();

        let answer = closed_by_server(&mut client).await;

        assert!(!answer.contains("200 OK"), "{answer:?}");
        server.stop().await;
    }

    #[tokio::test]
    async fn mutual_tls_refuses_a_client_without_a_certificate_and_serves_one_with() {
        let pki = Pki::new();
        let server = Server::start_with_tls(
            peer_echo_app(),
            ServeLimits::default(),
            Some(pki.acceptor(true)),
        )
        .await;

        let refused = https_get(server.addr, &pki.connector(None)).await;
        // TLS 1.3 reports the rejected certificate as an alert on the first read.
        let error = refused.expect_err("no client certificate must not be served");
        let alert = matches!(
            error.kind(),
            io::ErrorKind::InvalidData
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
        );
        assert!(alert, "{error:?}");
        let served = https_get(server.addr, &pki.connector(Some(&pki)))
            .await
            .unwrap();
        assert!(served.starts_with("HTTP/1.1 200"), "{served}");
        server.stop().await;
    }

    #[tokio::test]
    async fn mutual_tls_refuses_a_certificate_of_another_ca() {
        let pki = Pki::new();
        let stranger = Pki::new();
        let server = Server::start_with_tls(
            peer_echo_app(),
            ServeLimits::default(),
            Some(pki.acceptor(true)),
        )
        .await;

        let refused = https_get(server.addr, &pki.connector(Some(&stranger))).await;

        let error = refused.expect_err("a certificate of another CA must not be served");
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::InvalidData
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            ),
            "{error:?}"
        );
        server.stop().await;
    }

    #[tokio::test]
    async fn a_client_that_stalls_in_the_tls_handshake_is_closed() {
        let pki = Pki::new();
        let server =
            Server::start_with_tls(peer_echo_app(), SHORT_LIMIT, Some(pki.acceptor(false))).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        // The first bytes of a ClientHello record, then silence.
        client.write_all(&[0x16, 0x03, 0x01]).await.unwrap();

        closed_by_server(&mut client).await;
        server.stop().await;
    }

    #[test]
    fn zero_selects_the_default_limits() {
        let limits = ServeLimits::new(0, 0);
        assert_eq!(limits.max_connections, 10_000);
        assert_eq!(limits.keepalive_interval, Duration::from_secs(30));
        let set = ServeLimits::new(7, 5);
        assert_eq!(
            (set.max_connections, set.keepalive_interval),
            (7, Duration::from_secs(5))
        );
    }

    #[test]
    fn only_errors_about_one_client_skip_the_accept_backoff() {
        assert!(is_client_error(&io::ErrorKind::ConnectionAborted.into()));
        assert!(is_client_error(&io::ErrorKind::ConnectionRefused.into()));
        assert!(is_client_error(&io::ErrorKind::ConnectionReset.into()));
        assert!(
            !is_client_error(&io::Error::from_raw_os_error(24)),
            "EMFILE must back off"
        );
        assert!(!is_client_error(&io::ErrorKind::OutOfMemory.into()));
    }

    #[tokio::test]
    async fn the_protocol_is_decided_by_the_first_byte_that_leaves_the_http2_preface() {
        let decided_after = |received: &[u8]| {
            let mut io = SniffDeadline::new((), Duration::from_secs(1));
            io.observe(received);
            io.deadline.is_none()
        };
        assert!(decided_after(b"GET"), "HTTP/1 is known at the first byte");
        assert!(
            decided_after(b"PO"),
            "a method that starts like the preface leaves it at byte 2"
        );
        assert!(
            !decided_after(b"PRI * HTTP"),
            "a matching prefix is still undecided"
        );
        assert!(decided_after(H2_PREFACE), "the full preface decides HTTP/2");
    }
}
