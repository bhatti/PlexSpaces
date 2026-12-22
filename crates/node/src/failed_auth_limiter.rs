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

//! Limits how many failed authentications one client address may make.
//!
//! Token guessing is stopped by the signature, but a flood of bad tokens still costs a
//! signature check each. After [`FAILED_AUTH_MAX`] counted failures within
//! [`FAILED_AUTH_WINDOW`] a client address is answered before its token is read.
//!
//! ## Design
//! Node-local, in-memory, fixed window per client network, one outermost layer over HTTP, gRPC
//! and `/ws`. A request reserves a slot when it is checked, so the bounds hold under parallel
//! requests: at most [`FAILED_AUTH_MAX_IN_FLIGHT`] are undecided per IPv4 address or IPv6 /64
//! (the /48 aggregate counts failures only), besides the failure cap. The slot is held until the
//! auth layer reports its decision (`AuthDecision`), not until the response ends. Which failures
//! count is decided by the auth layers (a `CountedAuthFailure` marker), not here. Rejected
//! alternatives and caveats: docs/security.md, "Failed-auth limiter".

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use lru::LruCache;
use plexspaces_common::{
    canonical_ip, AuthDecision, AuthDecisionSink, Clock, CountedAuthFailure, GrpcKind,
    TrustedProxies,
};
use tonic::Status;

/// Counted failures one client address may make within [`FAILED_AUTH_WINDOW`].
pub const FAILED_AUTH_MAX: u32 = 10;
/// Requests of one IPv4 address or IPv6 /64 that may be undecided at once, on top of the failure
/// cap. Separate from the cap so ten concurrent good requests of one NAT address are not locked
/// out. docs/security.md, "Failed-auth limiter".
pub const FAILED_AUTH_MAX_IN_FLIGHT: u32 = 64;
/// Counted failures all addresses of one IPv6 /48 may make within the window: a host that rotates
/// its /64 still meets this bound. Decision: 100, ten times the per-key bound, so one site behind
/// a carrier NAT is not locked out by a few mistyped tokens; rejected: no aggregate (a /48 holds
/// 65,536 /64 networks, each with a fresh budget). docs/security.md, "Failed-auth limiter".
pub const FAILED_AUTH_MAX_PER_PREFIX_48: u32 = 100;
/// Length of the fixed window; it starts at the first counted failure of an address.
pub const FAILED_AUTH_WINDOW: Duration = Duration::from_secs(60);
/// Client addresses tracked at once; the least recently used is evicted beyond this.
pub const FAILED_AUTH_MAX_KEYS: usize = 10_000;

/// A tracked network: an IPv4 address, or the /64 or /48 network of an IPv6 one (a single host
/// controls a whole /64, so per-address keys would be free to rotate).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ClientKey {
    V4(u32),
    V6Network64(u64),
    V6Network48(u64),
}

impl ClientKey {
    /// The failures this network may make within one window.
    fn limit(self) -> u32 {
        match self {
            Self::V4(_) | Self::V6Network64(_) => FAILED_AUTH_MAX,
            Self::V6Network48(_) => FAILED_AUTH_MAX_PER_PREFIX_48,
        }
    }
}

/// The networks one client address is counted in: its own, and for IPv6 also its /48.
#[derive(Clone, Copy, Debug)]
struct ClientKeys {
    primary: ClientKey,
    aggregate: Option<ClientKey>,
}

impl ClientKeys {
    fn of(addr: IpAddr) -> Self {
        match addr {
            IpAddr::V4(v4) => Self {
                primary: ClientKey::V4(u32::from(v4)),
                aggregate: None,
            },
            IpAddr::V6(v6) => {
                let bits = u128::from(v6);
                Self {
                    primary: ClientKey::V6Network64((bits >> 64) as u64),
                    aggregate: Some(ClientKey::V6Network48((bits >> 80) as u64)),
                }
            }
        }
    }

    fn iter(self) -> impl Iterator<Item = ClientKey> {
        std::iter::once(self.primary).chain(self.aggregate)
    }
}

#[derive(Clone, Copy, Debug)]
struct Window {
    started_ms: i64,
    failures: u32,
}

impl Window {
    /// Whether the window has ended at `now_ms`. A clock stepped back before the start counts as
    /// ended, so a window can never outlast [`FAILED_AUTH_WINDOW`] on the node's own clock.
    fn is_over(&self, now_ms: i64) -> bool {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        !(0..FAILED_AUTH_WINDOW.as_millis() as i64).contains(&elapsed)
    }

    /// The time left of the window at `now_ms`.
    fn remaining(&self, now_ms: i64) -> Duration {
        let left = self.started_ms + FAILED_AUTH_WINDOW.as_millis() as i64 - now_ms;
        Duration::from_millis(left.max(0) as u64)
    }
}

/// The transport a request arrived on (metric label).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Surface {
    Http,
    Grpc,
    Ws,
}

impl Surface {
    fn of(request: &Request) -> Self {
        if request.uri().path() == crate::http_routes::ws_routes::WS_UPGRADE_PATH {
            Self::Ws
        } else if GrpcKind::of_headers(request.headers()).is_some() {
            Self::Grpc
        } else {
            Self::Http
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Grpc => "grpc",
            Self::Ws => "ws",
        }
    }
}

/// The counts the limiter keeps, behind one lock so a check and its reservation are one step.
struct LimiterState {
    windows: LruCache<ClientKey, Window>,
    /// Requests admitted and not yet answered, per network; an entry lives while one is open.
    in_flight: HashMap<ClientKey, u32>,
}

impl LimiterState {
    /// The current window of `key`; an ended window is dropped and the keys gauge follows.
    fn live_window(&mut self, key: ClientKey, now_ms: i64) -> Option<Window> {
        match self.windows.get(&key).copied() {
            Some(window) if window.is_over(now_ms) => {
                self.windows.pop(&key);
                self.publish_keys();
                None
            }
            other => other,
        }
    }

    /// Counts one failure of `key`; a window that has ended starts a new one.
    fn record_failure(&mut self, key: ClientKey, now_ms: i64) {
        match self.windows.get_mut(&key) {
            Some(window) if !window.is_over(now_ms) => {
                window.failures = window.failures.saturating_add(1);
            }
            Some(window) => {
                *window = Window {
                    started_ms: now_ms,
                    failures: 1,
                }
            }
            None => {
                // The key is absent, so a returned entry is the least recently used one evicted.
                if self
                    .windows
                    .push(
                        key,
                        Window {
                            started_ms: now_ms,
                            failures: 1,
                        },
                    )
                    .is_some()
                {
                    metrics::counter!("plexspaces_auth_limiter_evictions_total").increment(1);
                }
            }
        }
        self.publish_keys();
    }

    fn release(&mut self, key: ClientKey) {
        if let Some(open) = self.in_flight.get_mut(&key) {
            *open -= 1;
            if *open == 0 {
                self.in_flight.remove(&key);
            }
        }
    }

    fn publish_keys(&self) {
        metrics::gauge!("plexspaces_auth_limiter_keys").set(self.windows.len() as f64);
    }
}

/// The failure counts of the client addresses of one node.
pub struct FailedAuthLimiter {
    clock: Arc<dyn Clock>,
    state: Mutex<LimiterState>,
}

impl FailedAuthLimiter {
    /// A limiter that reads time from `clock`.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        const CAPACITY: NonZeroUsize = match NonZeroUsize::new(FAILED_AUTH_MAX_KEYS) {
            Some(capacity) => capacity,
            None => panic!("FAILED_AUTH_MAX_KEYS must not be zero"),
        };
        let state = LimiterState {
            windows: LruCache::new(CAPACITY),
            in_flight: HashMap::new(),
        };
        Self {
            clock,
            state: Mutex::new(state),
        }
    }

    /// Reserves a slot for a request of `client`, or `Err(retry after)` when the failures of any
    /// of its networks reached the cap or its open requests reached [`FAILED_AUTH_MAX_IN_FLIGHT`].
    ///
    /// Decision: the slot is taken here, under the same lock as the check, and turns into a
    /// failure only when the response is marked. Rejected: check, then count at the response
    /// (N parallel bad tokens all pass the check, so the in-flight bound would not hold). A
    /// poisoned lock admits the request (failing closed would lock every client out) and is
    /// counted.
    fn admit(self: &Arc<Self>, client: IpAddr) -> Result<Arc<Reservation>, Duration> {
        let keys = ClientKeys::of(client);
        let reservation = |keys| Reservation::new(self.clone(), keys);
        let Some(mut state) = self.lock() else {
            return Ok(reservation(None));
        };
        let now_ms = self.clock.now_ms();
        let mut retry_after = None;
        for key in keys.iter() {
            let window = state.live_window(key, now_ms);
            let failures = window.map_or(0, |window| window.failures);
            let rest = match window {
                Some(window) if failures >= key.limit() => Some(window.remaining(now_ms)),
                _ => None,
            };
            retry_after = retry_after.max(rest);
        }
        let open = state.in_flight.get(&keys.primary).copied().unwrap_or(0);
        if open >= FAILED_AUTH_MAX_IN_FLIGHT {
            retry_after = retry_after.max(Some(OPEN_REQUEST_RETRY));
        }
        if let Some(retry_after) = retry_after {
            return Err(retry_after);
        }
        *state.in_flight.entry(keys.primary).or_insert(0) += 1;
        Ok(reservation(Some(keys)))
    }

    /// Gives back the slots of `keys` and, when `failed`, counts the failure.
    fn settle(&self, keys: ClientKeys, failed: bool) {
        self.finish(keys, true, failed);
    }

    /// Counts a failure of `keys` whose slot was already given back.
    fn count_failure(&self, keys: ClientKeys) {
        self.finish(keys, false, true);
    }

    fn finish(&self, keys: ClientKeys, release: bool, failed: bool) {
        let Some(mut state) = self.lock() else { return };
        let now_ms = self.clock.now_ms();
        if release {
            state.release(keys.primary);
        }
        for key in keys.iter() {
            if failed {
                state.record_failure(key, now_ms);
            }
        }
    }

    fn lock(&self) -> Option<std::sync::MutexGuard<'_, LimiterState>> {
        match self.state.lock() {
            Ok(guard) => Some(guard),
            Err(_) => {
                metrics::counter!("plexspaces_auth_limiter_poisoned_total").increment(1);
                None
            }
        }
    }
}

/// How long a request refused only for the requests already open is told to wait.
const OPEN_REQUEST_RETRY: Duration = Duration::from_secs(1);

/// Where a [`Reservation`] stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Held,
    /// The slot was given back; `failure_counted` tells whether a failure was counted with it.
    Settled {
        failure_counted: bool,
    },
}

/// A slot taken by [`FailedAuthLimiter::admit`], settled by the auth layer's [`AuthDecision`], by
/// the response, or on drop. Settling again only adds a failure not yet counted (OIDC callback).
struct Reservation {
    limiter: Arc<FailedAuthLimiter>,
    /// `None` for a request admitted without a count (poisoned lock).
    keys: Option<ClientKeys>,
    slot: Mutex<Slot>,
}

impl Reservation {
    fn new(limiter: Arc<FailedAuthLimiter>, keys: Option<ClientKeys>) -> Arc<Self> {
        Arc::new(Self {
            limiter,
            keys,
            slot: Mutex::new(Slot::Held),
        })
    }

    /// Releases the slot if it is held and counts the failure if `failed` and not yet counted.
    /// Returns whether a failure was counted by this call.
    fn settle(&self, failed: bool) -> bool {
        let Some(keys) = self.keys else { return false };
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failure_counted = match *slot {
            Slot::Held => {
                self.limiter.settle(keys, failed);
                failed
            }
            Slot::Settled {
                failure_counted: false,
            } if failed => {
                self.limiter.count_failure(keys);
                true
            }
            Slot::Settled { .. } => return false,
        };
        *slot = Slot::Settled { failure_counted };
        failure_counted
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.settle(false);
    }
}

/// The limiter and the trusted proxies of one node. Clones share the counts, so every listener of
/// the node (main port, blob REST port) is wrapped with the same instance.
#[derive(Clone)]
pub struct FailedAuthGuard {
    limiter: Arc<FailedAuthLimiter>,
    proxies: Arc<TrustedProxies>,
}

impl FailedAuthGuard {
    /// A guard with empty counts that reads time from `clock`.
    pub fn new(clock: Arc<dyn Clock>, proxies: TrustedProxies) -> Self {
        Self {
            limiter: Arc::new(FailedAuthLimiter::new(clock)),
            proxies: Arc::new(proxies),
        }
    }

    /// The warning to log at startup, if the proxy list leaves the limiter keyed wrongly.
    ///
    /// With no trusted proxy, a load balancer's clients all share its address, and a reverse proxy
    /// on loopback makes every client look like loopback, which is exempt: the limiter is then
    /// off. Listing the proxy in `trusted_proxies` fixes both. Rejected: refusing to start (a
    /// node with no proxy is the normal single-host case). docs/security.md, "Failed-auth limiter".
    pub fn startup_warning(&self) -> Option<&'static str> {
        self.proxies.is_empty().then_some(
            "Failed-auth limiter keys on the socket peer: behind a load balancer set \
             security.trusted_proxies, or one attacker can lock out every client; a reverse proxy \
             on loopback that is not listed there makes every client look like loopback, which \
             turns the limiter off",
        )
    }
}

/// Wraps `app` so a client address that used up its failed authentications is answered before
/// its credentials are read.
pub(crate) fn limit_failed_auth(app: Router, guard: &FailedAuthGuard) -> Router {
    app.layer(from_fn_with_state(guard.clone(), enforce))
}

async fn enforce(
    State(state): State<FailedAuthGuard>,
    mut request: Request,
    next: Next,
) -> Response {
    let client = match client_address(&request, &state.proxies) {
        Ok(client) => client,
        Err(reason) => {
            // Decision: a request with no client to key on is neither counted nor blocked, and the
            // counter makes the gap visible. Both serve branches attach the peer address, so a
            // missing one is an in-process caller; failing closed would refuse those. A trusted
            // proxy that names no client must not lock out the clients behind it.
            metrics::counter!("plexspaces_auth_limiter_unkeyed_requests_total", "reason" => reason.label())
                .increment(1);
            tracing::debug!(
                reason = reason.label(),
                "failed-auth limiter: no client to key on"
            );
            return next.run(request).await;
        }
    };
    // Decision: loopback is exempt from counting and blocking, so local tooling and the node's
    // own probes never lock themselves out. A loopback proxy is not a loopback client: the
    // address is the forwarded one when the peer is trusted.
    if client.is_loopback() {
        return next.run(request).await;
    }
    let surface = Surface::of(&request);
    let reservation = match state.limiter.admit(client) {
        Ok(reservation) => reservation,
        Err(retry_after) => {
            metrics::counter!("plexspaces_auth_rate_limited_total", "surface" => surface.label())
                .increment(1);
            return too_many_failures(&request, retry_after);
        }
    };
    // The auth layer settles the slot at its decision; the reservation is also settled when the
    // response is known and, if this future is cancelled, on drop.
    let sink = Arc::new(DecisionSink {
        reservation: reservation.clone(),
        surface,
    });
    request.extensions_mut().insert(AuthDecision::new(sink));
    let response = next.run(request).await;
    count_metric(
        surface,
        reservation.settle(response.extensions().get::<CountedAuthFailure>().is_some()),
    );
    response
}

/// The reservation of one request with the surface its counted failure is labelled by.
struct DecisionSink {
    reservation: Arc<Reservation>,
    surface: Surface,
}

impl AuthDecisionSink for DecisionSink {
    fn decided(&self, failed: bool) {
        count_metric(self.surface, self.reservation.settle(failed));
    }
}

fn count_metric(surface: Surface, counted: bool) {
    if counted {
        metrics::counter!("plexspaces_auth_failures_counted_total", "surface" => surface.label())
            .increment(1);
    }
}

/// Why a request has no client address to key on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unkeyed {
    NoPeer,
    ProxyWithoutClient,
}

impl Unkeyed {
    fn label(self) -> &'static str {
        match self {
            Self::NoPeer => "no_peer",
            Self::ProxyWithoutClient => "proxy_without_client",
        }
    }
}

/// The client of the request: the peer, or when the peer is a trusted proxy the client it names.
fn client_address(request: &Request, proxies: &TrustedProxies) -> Result<IpAddr, Unkeyed> {
    let ConnectInfo(peer) = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .ok_or(Unkeyed::NoPeer)?;
    let peer = canonical_ip(peer.ip());
    if !proxies.contains(peer) {
        return Ok(peer);
    }
    forwarded_client(request.headers(), proxies).ok_or(Unkeyed::ProxyWithoutClient)
}

/// The rightmost `X-Forwarded-For` entry that parses and is not a trusted proxy. Entries are read
/// right to left and none to the left of the answer is parsed: those are written by the client
/// and can be anything. Only `X-Forwarded-For` is read; `Forwarded` and `X-Real-IP` are ignored.
fn forwarded_client(headers: &HeaderMap, proxies: &TrustedProxies) -> Option<IpAddr> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .rev()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.rsplit(','))
        .filter_map(forwarded_entry)
        .find(|address| !proxies.contains(*address))
}

/// The address of one `X-Forwarded-For` entry: `ip`, `ip:port`, `[v6]` or `[v6]:port`.
fn forwarded_entry(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    entry
        .parse::<IpAddr>()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|socket| socket.ip()))
        .or_else(|| entry.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
        .map(canonical_ip)
}

/// The refusal: a trailers-only `ResourceExhausted` for gRPC, 429 with `Retry-After` otherwise.
/// It names no address and no count. Gives the wait in whole seconds, rounded up, never zero.
fn too_many_failures(request: &Request, retry_after: Duration) -> Response {
    const MESSAGE: &str = "too many failed authentication attempts; retry later";
    let seconds = retry_after.as_millis().div_ceil(1000).max(1) as u64;
    let kind = GrpcKind::of_headers(request.headers());
    let mut response = match kind {
        // gRPC clients read the status from headers, so the refusal is HTTP 200 with grpc-status.
        Some(kind) => {
            crate::grpc_auth::rejection_response(Status::resource_exhausted(MESSAGE), kind.is_web())
        }
        None => {
            let body = serde_json::json!({ "code": 429, "message": MESSAGE }).to_string();
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
        }
    };
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use plexspaces_common::ManualClock;
    use tower::ServiceExt;

    const BAD_TOKEN_PATH: &str = "/bad-token";
    const NO_CREDENTIAL_PATH: &str = "/no-credential";
    const OK_PATH: &str = "/ok";
    const GRPC_PATH: &str = "/plexspaces.test.v1.TestService/Call";
    const WS_PATH: &str = "/ws";
    const CLIENT: &str = "203.0.113.9:4000";

    fn counted(status: StatusCode) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(Body::empty())
            .unwrap();
        response.extensions_mut().insert(CountedAuthFailure);
        response
    }

    fn uncounted(status: StatusCode) -> Response {
        Response::builder()
            .status(status)
            .body(Body::empty())
            .unwrap()
    }

    /// An app whose routes answer with the outcome each auth layer would mark.
    fn app(clock: Arc<ManualClock>, proxies: &[&str]) -> Router {
        let routes = Router::new()
            .route(
                BAD_TOKEN_PATH,
                get(|| async { counted(StatusCode::UNAUTHORIZED) }),
            )
            .route(GRPC_PATH, post(|| async { counted(StatusCode::OK) }))
            .route(WS_PATH, get(|| async { counted(StatusCode::UNAUTHORIZED) }))
            .route(
                NO_CREDENTIAL_PATH,
                get(|| async { uncounted(StatusCode::UNAUTHORIZED) }),
            )
            .route(
                "/forbidden",
                get(|| async { uncounted(StatusCode::FORBIDDEN) }),
            )
            .route(
                "/unavailable",
                get(|| async { uncounted(StatusCode::SERVICE_UNAVAILABLE) }),
            )
            .route(OK_PATH, get(|| async { uncounted(StatusCode::OK) }));
        let proxies: Vec<String> = proxies.iter().map(|p| p.to_string()).collect();
        let guard = FailedAuthGuard::new(clock, TrustedProxies::parse(&proxies).unwrap());
        limit_failed_auth(routes, &guard)
    }

    fn request(method: &str, path: &str, peer: &str, forwarded: &[&str]) -> Request {
        let mut builder = Request::builder().method(method).uri(path);
        for value in forwarded {
            builder = builder.header("x-forwarded-for", *value);
        }
        if path == GRPC_PATH {
            builder = builder.header(header::CONTENT_TYPE, "application/grpc");
        }
        let mut request = builder.body(Body::empty()).unwrap();
        let peer: SocketAddr = peer.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        request
    }

    async fn status_of(app: &Router, path: &str, peer: &str) -> StatusCode {
        let method = if path == GRPC_PATH { "POST" } else { "GET" };
        app.clone()
            .oneshot(request(method, path, peer, &[]))
            .await
            .unwrap()
            .status()
    }

    async fn fail_times(app: &Router, path: &str, peer: &str, times: u32) {
        for _ in 0..times {
            assert_ne!(
                status_of(app, path, peer).await,
                StatusCode::TOO_MANY_REQUESTS
            );
        }
    }

    #[tokio::test]
    async fn the_tenth_failure_passes_and_the_eleventh_request_is_refused_before_the_handler() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        fail_times(&app, BAD_TOKEN_PATH, CLIENT, FAILED_AUTH_MAX).await;

        let response = app
            .clone()
            .oneshot(request("GET", OK_PATH, CLIENT, &[]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "60");
    }

    #[tokio::test]
    async fn another_client_is_not_affected_and_retry_after_is_the_rest_of_the_window() {
        let clock = Arc::new(ManualClock::new());
        let app = app(clock.clone(), &[]);
        fail_times(&app, BAD_TOKEN_PATH, CLIENT, FAILED_AUTH_MAX).await;
        clock.advance(Duration::from_secs(45));

        let blocked = app
            .clone()
            .oneshot(request("GET", OK_PATH, CLIENT, &[]))
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(blocked.headers()[header::RETRY_AFTER], "15");
        assert_eq!(
            status_of(&app, OK_PATH, "203.0.113.10:4000").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn the_window_resets_after_sixty_seconds() {
        let clock = Arc::new(ManualClock::new());
        let app = app(clock.clone(), &[]);
        fail_times(&app, BAD_TOKEN_PATH, CLIENT, FAILED_AUTH_MAX).await;
        assert_eq!(
            status_of(&app, OK_PATH, CLIENT).await,
            StatusCode::TOO_MANY_REQUESTS
        );

        clock.advance(FAILED_AUTH_WINDOW);
        assert_eq!(status_of(&app, OK_PATH, CLIENT).await, StatusCode::OK);
        // A new window: the tenth failure of it passes again.
        fail_times(&app, BAD_TOKEN_PATH, CLIENT, FAILED_AUTH_MAX).await;
        assert_eq!(
            status_of(&app, OK_PATH, CLIENT).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn only_marked_failures_count() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        for path in [NO_CREDENTIAL_PATH, "/forbidden", "/unavailable", OK_PATH] {
            fail_times(&app, path, CLIENT, FAILED_AUTH_MAX * 2).await;
        }
        assert_eq!(status_of(&app, OK_PATH, CLIENT).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_refused_request_does_not_extend_the_window() {
        let clock = Arc::new(ManualClock::new());
        let app = app(clock.clone(), &[]);
        fail_times(&app, BAD_TOKEN_PATH, CLIENT, FAILED_AUTH_MAX).await;
        clock.advance(Duration::from_secs(59));
        for _ in 0..50 {
            assert_eq!(
                status_of(&app, BAD_TOKEN_PATH, CLIENT).await,
                StatusCode::TOO_MANY_REQUESTS
            );
        }
        clock.advance(Duration::from_secs(1));
        assert_eq!(status_of(&app, OK_PATH, CLIENT).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn grpc_is_refused_with_a_trailers_only_resource_exhausted() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        fail_times(&app, GRPC_PATH, CLIENT, FAILED_AUTH_MAX).await;

        let response = app
            .clone()
            .oneshot(request("POST", GRPC_PATH, CLIENT, &[]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["grpc-status"],
            (tonic::Code::ResourceExhausted as i32).to_string().as_str()
        );
        assert_eq!(response.headers()[header::RETRY_AFTER], "60");
    }

    #[tokio::test]
    async fn a_websocket_upgrade_counts_and_is_refused_like_any_request() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        fail_times(&app, WS_PATH, CLIENT, FAILED_AUTH_MAX).await;
        assert_eq!(
            status_of(&app, WS_PATH, CLIENT).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn failures_are_shared_across_surfaces_of_one_client() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        fail_times(&app, BAD_TOKEN_PATH, CLIENT, 4).await;
        fail_times(&app, GRPC_PATH, CLIENT, 3).await;
        fail_times(&app, WS_PATH, CLIENT, 3).await;
        assert_eq!(
            status_of(&app, OK_PATH, CLIENT).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn ipv6_clients_are_keyed_by_their_slash_64() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        fail_times(&app, BAD_TOKEN_PATH, "[2001:db8:1:2::1]:4000", 5).await;
        fail_times(&app, BAD_TOKEN_PATH, "[2001:db8:1:2:ffff::9]:4000", 5).await;
        assert_eq!(
            status_of(&app, OK_PATH, "[2001:db8:1:2::77]:4000").await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_of(&app, OK_PATH, "[2001:db8:1:3::1]:4000").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn loopback_is_never_counted_or_blocked() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        for peer in ["127.0.0.1:4000", "[::1]:4000", "[::ffff:127.0.0.1]:4000"] {
            fail_times(&app, BAD_TOKEN_PATH, peer, FAILED_AUTH_MAX * 2).await;
            assert_eq!(status_of(&app, OK_PATH, peer).await, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn a_connection_without_a_peer_address_is_not_limited() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        for _ in 0..FAILED_AUTH_MAX * 2 {
            let request = Request::builder()
                .uri(BAD_TOKEN_PATH)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    }

    async fn forwarded_status(
        app: &Router,
        peer: &str,
        forwarded: &[&str],
        path: &str,
    ) -> StatusCode {
        app.clone()
            .oneshot(request("GET", path, peer, forwarded))
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn forwarded_for_is_ignored_from_a_peer_that_is_not_a_trusted_proxy() {
        let app = app(Arc::new(ManualClock::new()), &["10.0.0.0/8"]);
        // One client rotating the header cannot dodge the limit, nor frame another address.
        for i in 0..FAILED_AUTH_MAX {
            let spoofed = format!("198.51.100.{i}");
            assert_eq!(
                forwarded_status(&app, CLIENT, &[&spoofed], BAD_TOKEN_PATH).await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            forwarded_status(&app, CLIENT, &["198.51.100.250"], OK_PATH).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_of(&app, OK_PATH, "198.51.100.0:1").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn a_trusted_proxy_is_keyed_by_the_rightmost_untrusted_forwarded_address() {
        let app = app(Arc::new(ManualClock::new()), &["10.0.0.0/8"]);
        let proxy = "10.1.1.1:5000";
        // The leftmost entry is client-written; the rightmost untrusted one was added by the proxy.
        for i in 0..FAILED_AUTH_MAX {
            let header = format!("1.1.1.{i}, 203.0.113.9, 10.2.2.2");
            forwarded_status(&app, proxy, &[&header], BAD_TOKEN_PATH).await;
        }
        assert_eq!(
            forwarded_status(&app, proxy, &["9.9.9.9, 203.0.113.9"], OK_PATH).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            forwarded_status(&app, proxy, &["203.0.113.77"], OK_PATH).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn a_trusted_proxy_that_names_no_client_is_neither_counted_nor_blocked() {
        for header in ["not-an-ip", "garbage, , nonsense", "10.3.3.3, 10.4.4.4"] {
            let app = app(Arc::new(ManualClock::new()), &["10.0.0.0/8"]);
            let proxy = "10.1.1.1:5000";
            for _ in 0..FAILED_AUTH_MAX * 2 {
                assert_eq!(
                    forwarded_status(&app, proxy, &[header], BAD_TOKEN_PATH).await,
                    StatusCode::UNAUTHORIZED,
                    "{header}"
                );
            }
            // The proxy is not locked out, so the other clients behind it keep their budget.
            assert_eq!(
                forwarded_status(&app, proxy, &[], OK_PATH).await,
                StatusCode::OK
            );
            assert_eq!(
                forwarded_status(&app, proxy, &["203.0.113.50"], OK_PATH).await,
                StatusCode::OK
            );
        }
    }

    #[tokio::test]
    async fn forwarded_entries_are_read_right_to_left_and_those_left_of_the_answer_are_not_parsed()
    {
        let app = app(Arc::new(ManualClock::new()), &["10.0.0.0/8"]);
        let proxy = "10.1.1.1:5000";
        // The entry the proxy added is right of a client-written garbage entry: it still keys.
        for _ in 0..FAILED_AUTH_MAX {
            forwarded_status(&app, proxy, &["garbage, 203.0.113.9"], BAD_TOKEN_PATH).await;
        }
        assert_eq!(
            forwarded_status(&app, proxy, &["x, 203.0.113.9"], OK_PATH).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        // A malformed entry right of the client is skipped, not read as a reason to give up.
        assert_eq!(
            forwarded_status(&app, proxy, &["203.0.113.9, nonsense"], OK_PATH).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn a_forwarded_entry_may_carry_a_port_or_brackets() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        for (entry, expected) in [
            ("203.0.113.9", "203.0.113.9"),
            (" 203.0.113.9:4711 ", "203.0.113.9"),
            ("2001:db8::7", "2001:db8::7"),
            ("[2001:db8::7]", "2001:db8::7"),
            ("[2001:db8::7]:443", "2001:db8::7"),
            ("::ffff:203.0.113.9", "203.0.113.9"),
            ("[::ffff:203.0.113.9]:80", "203.0.113.9"),
        ] {
            assert_eq!(forwarded_entry(entry), Some(ip(expected)), "{entry}");
        }
        for entry in [
            "",
            "unknown",
            "203.0.113.9:port",
            "[2001:db8::7",
            "203.0.113.9:70000",
        ] {
            assert_eq!(forwarded_entry(entry), None, "{entry}");
        }
    }

    #[tokio::test]
    async fn a_forwarded_header_split_over_several_lines_is_read_as_one_list() {
        let app = app(Arc::new(ManualClock::new()), &["10.0.0.0/8"]);
        let proxy = "10.1.1.1:5000";
        // Right to left across the lines: the last line holds the proxy's own entries.
        let lines = ["1.1.1.1, 2.2.2.2", "203.0.113.9", "10.2.2.2"];
        for _ in 0..FAILED_AUTH_MAX {
            forwarded_status(&app, proxy, &lines, BAD_TOKEN_PATH).await;
        }
        assert_eq!(
            forwarded_status(&app, proxy, &["203.0.113.9"], OK_PATH).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(status_of(&app, OK_PATH, "2.2.2.2:1").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_non_loopback_ipv4_mapped_peer_is_keyed_as_its_ipv4_address() {
        let app = app(Arc::new(ManualClock::new()), &[]);
        fail_times(
            &app,
            BAD_TOKEN_PATH,
            "[::ffff:203.0.113.9]:4000",
            FAILED_AUTH_MAX,
        )
        .await;
        assert_eq!(
            status_of(&app, OK_PATH, "203.0.113.9:4000").await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_of(&app, OK_PATH, "[::ffff:203.0.113.9]:1").await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn clients_behind_a_loopback_proxy_are_not_exempt() {
        let app = app(Arc::new(ManualClock::new()), &["127.0.0.1"]);
        for _ in 0..FAILED_AUTH_MAX {
            forwarded_status(&app, "127.0.0.1:5000", &["203.0.113.9"], BAD_TOKEN_PATH).await;
        }
        assert_eq!(
            forwarded_status(&app, "127.0.0.1:5000", &["203.0.113.9"], OK_PATH).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn parallel_failing_requests_pass_the_in_flight_allowance_and_no_more() {
        const PARALLEL: usize = 200;
        let allowance = FAILED_AUTH_MAX_IN_FLIGHT as usize;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let held = gate.clone();
        let routes = Router::new().route(
            BAD_TOKEN_PATH,
            get(move || {
                let gate = held.clone();
                async move {
                    let _permit = gate.acquire().await.unwrap();
                    counted(StatusCode::UNAUTHORIZED)
                }
            }),
        );
        let guard = FailedAuthGuard::new(Arc::new(ManualClock::new()), TrustedProxies::default());
        let app = limit_failed_auth(routes, &guard);
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..PARALLEL {
            let app = app.clone();
            requests.spawn(async move {
                app.oneshot(request("GET", BAD_TOKEN_PATH, CLIENT, &[]))
                    .await
                    .unwrap()
                    .status()
            });
        }

        // The admitted requests wait at the gate, so the first answers are the refusals.
        let hang_guard = Duration::from_secs(30);
        for _ in 0..PARALLEL - allowance {
            let status = tokio::time::timeout(hang_guard, requests.join_next()).await;
            assert_eq!(
                status.unwrap().unwrap().unwrap(),
                StatusCode::TOO_MANY_REQUESTS
            );
        }
        gate.add_permits(PARALLEL);
        // All requests were open together, so exactly the allowance passed.
        for _ in 0..allowance {
            let status = tokio::time::timeout(hang_guard, requests.join_next()).await;
            assert_eq!(status.unwrap().unwrap().unwrap(), StatusCode::UNAUTHORIZED);
        }
        assert_eq!(
            status_of(&app, BAD_TOKEN_PATH, CLIENT).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn slow_authenticated_calls_are_not_held_against_the_allowance_after_the_decision() {
        const PARALLEL: usize = FAILED_AUTH_MAX_IN_FLIGHT as usize + 36;
        let decided = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (signal, held) = (decided.clone(), gate.clone());
        let routes = Router::new().route(
            OK_PATH,
            get(move |request: Request| {
                let (signal, gate) = (signal.clone(), held.clone());
                async move {
                    // The auth layer's decision: authenticated, then a long call.
                    AuthDecision::report(request.extensions(), false);
                    signal.add_permits(1);
                    let _permit = gate.acquire().await.unwrap();
                    uncounted(StatusCode::OK)
                }
            }),
        );
        let guard = FailedAuthGuard::new(Arc::new(ManualClock::new()), TrustedProxies::default());
        let app = limit_failed_auth(routes, &guard);
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..PARALLEL {
            let app = app.clone();
            requests.spawn(async move {
                app.oneshot(request("GET", OK_PATH, CLIENT, &[]))
                    .await
                    .unwrap()
                    .status()
            });
        }

        // Every call reached its decision while all are still open: none was refused.
        let hang_guard = Duration::from_secs(30);
        let all_decided = decided.acquire_many(PARALLEL as u32);
        drop(
            tokio::time::timeout(hang_guard, all_decided)
                .await
                .unwrap()
                .unwrap(),
        );
        gate.add_permits(PARALLEL);
        for _ in 0..PARALLEL {
            let status = tokio::time::timeout(hang_guard, requests.join_next()).await;
            assert_eq!(status.unwrap().unwrap().unwrap(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn a_failure_reported_at_the_decision_is_counted_once_with_the_response_marker() {
        let routes = Router::new().route(
            BAD_TOKEN_PATH,
            get(|request: Request| async move {
                AuthDecision::report(request.extensions(), true);
                counted(StatusCode::UNAUTHORIZED)
            }),
        );
        let guard = FailedAuthGuard::new(Arc::new(ManualClock::new()), TrustedProxies::default());
        let app = limit_failed_auth(routes, &guard);

        fail_times(&app, BAD_TOKEN_PATH, CLIENT, FAILED_AUTH_MAX).await;

        assert_eq!(
            status_of(&app, BAD_TOKEN_PATH, CLIENT).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn a_decision_gives_the_slot_back_once_and_a_cancelled_request_gives_it_back_on_drop() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        let open: Vec<_> = (0..FAILED_AUTH_MAX_IN_FLIGHT)
            .map(|_| limiter.admit(v4(7)).unwrap())
            .collect();
        assert_eq!(limiter.admit(v4(7)).err(), Some(OPEN_REQUEST_RETRY));

        assert!(
            !open[0].settle(false),
            "an accepted caller counts no failure"
        );
        assert!(!open[0].settle(false), "a second decision changes nothing");
        let replacement = limiter
            .admit(v4(7))
            .expect("the decided request holds no slot");
        assert_eq!(limiter.admit(v4(7)).err(), Some(OPEN_REQUEST_RETRY));

        drop(open);
        drop(replacement);
        assert!(
            limiter.admit(v4(7)).is_ok(),
            "cancelled requests gave their slots back"
        );
    }

    #[test]
    fn a_failure_is_counted_once_however_often_it_is_reported() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        let reservation = limiter.admit(v4(7)).unwrap();
        assert!(reservation.settle(true));
        assert!(!reservation.settle(true));
        let handler_marked = limiter.admit(v4(7)).unwrap();
        assert!(!handler_marked.settle(false));
        assert!(
            handler_marked.settle(true),
            "a failure marked after an accepted decision counts"
        );
    }

    #[test]
    fn the_startup_warning_names_the_load_balancer_and_the_loopback_proxy_hazard() {
        let clock = Arc::new(ManualClock::new());
        let none = FailedAuthGuard::new(clock.clone(), TrustedProxies::default());
        let warning = none
            .startup_warning()
            .expect("no trusted proxy is warned about");
        assert!(
            warning.contains("load balancer") && warning.contains("loopback"),
            "{warning}"
        );

        let listed = TrustedProxies::parse(&["127.0.0.1".to_string()]).unwrap();
        assert_eq!(FailedAuthGuard::new(clock, listed).startup_warning(), None);
    }

    /// The limiter over the real HTTP authentication layer, so the marker the layer sets is what
    /// decides what counts.
    mod over_the_http_auth_layer {
        use super::*;
        use crate::http_gateway::test_support::{
            bearer, behind_auth, gateway_state, signed_api_token_for, test_key,
        };
        use plexspaces_grpc_middleware::JwtKeyPair;

        fn stack(revocation: Result<bool, &'static str>) -> (Router, Arc<JwtKeyPair>) {
            let key = test_key();
            let routes = Router::new()
                .route("/api/v1/x", get(|| async { "ok" }))
                .route("/ws", get(|| async { "ok" }));
            let guarded = behind_auth(routes, gateway_state(Some(key.clone()), revocation));
            let guard =
                FailedAuthGuard::new(Arc::new(ManualClock::new()), TrustedProxies::default());
            let limited = limit_failed_auth(guarded, &guard);
            (limited, key)
        }

        async fn send(app: &Router, uri: &str, authorization: Option<&str>) -> Response {
            let mut builder = Request::builder().uri(uri);
            if let Some(value) = authorization {
                builder = builder.header("authorization", value);
            }
            let mut request = builder.body(Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(CLIENT.parse::<SocketAddr>().unwrap()));
            app.clone().oneshot(request).await.unwrap()
        }

        async fn blocked_after(app: &Router, uri: &str, authorization: Option<&str>) -> bool {
            for _ in 0..FAILED_AUTH_MAX {
                let status = send(app, uri, authorization).await.status();
                assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
            }
            send(app, "/api/v1/x", None).await.status() == StatusCode::TOO_MANY_REQUESTS
        }

        fn expired_token(key: &JwtKeyPair) -> String {
            let now = chrono::Utc::now().timestamp();
            plexspaces_grpc_middleware::sign_jwt_with_keypair(
                key,
                &plexspaces_grpc_middleware::JwtClaims {
                    sub: "user-1".into(),
                    exp: now - 3600,
                    iat: now - 7200,
                    iss: "plexspaces".into(),
                    tenant_id: "tenant-a".into(),
                    ..Default::default()
                },
            )
            .unwrap()
        }

        #[tokio::test]
        async fn bad_signature_and_malformed_tokens_count_and_the_next_request_is_refused_unread() {
            let (app, key) = stack(Ok(false));
            let foreign = bearer(&JwtKeyPair::generate_es256().unwrap(), false);
            assert!(blocked_after(&app, "/api/v1/x", Some(&foreign)).await);

            // A valid token is refused too: the answer comes before the token is read.
            let valid = bearer(&key, false);
            let refused = send(&app, "/api/v1/x", Some(&valid)).await;
            assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        }

        #[tokio::test]
        async fn a_malformed_token_counts() {
            let (app, _) = stack(Ok(false));
            assert!(blocked_after(&app, "/api/v1/x", Some("Bearer not.a.token")).await);
        }

        #[tokio::test]
        async fn a_revoked_token_counts() {
            let (app, key) = stack(Ok(true));
            assert!(blocked_after(&app, "/api/v1/x", Some(&bearer(&key, false))).await);
        }

        #[tokio::test]
        async fn a_websocket_upgrade_token_in_the_query_counts() {
            let (app, _) = stack(Ok(false));
            assert!(blocked_after(&app, "/ws?token=garbage", None).await);
        }

        /// Sends `FAILED_AUTH_MAX * 2` requests carrying `token` only in the session cookie and
        /// says whether the next request is then refused.
        async fn blocked_after_cookie_requests(app: &Router, token: &str) -> bool {
            for _ in 0..FAILED_AUTH_MAX * 2 {
                let mut request = Request::builder()
                    .uri("/api/v1/x")
                    .header("cookie", format!("plexspaces_token={token}"))
                    .body(Body::empty())
                    .unwrap();
                request
                    .extensions_mut()
                    .insert(ConnectInfo(CLIENT.parse::<SocketAddr>().unwrap()));
                let response = app.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            }
            send(app, "/api/v1/x", None).await.status() == StatusCode::TOO_MANY_REQUESTS
        }

        #[tokio::test]
        async fn a_session_cookie_that_fails_is_not_counted_but_the_same_token_as_bearer_is() {
            let (app, _) = stack(Ok(false));
            let stale = bearer(&JwtKeyPair::generate_es256().unwrap(), false);
            let stale = stale.strip_prefix("Bearer ").unwrap().to_string();
            assert!(!blocked_after_cookie_requests(&app, &stale).await);
            assert!(!blocked_after_cookie_requests(&app, "not.a.token").await);
            assert!(blocked_after(&app, "/api/v1/x", Some(&format!("Bearer {stale}"))).await);

            // A revoked token in the cookie is not a guess either.
            let (revoked, key) = stack(Ok(true));
            let valid = bearer(&key, false);
            let valid = valid.strip_prefix("Bearer ").unwrap().to_string();
            assert!(!blocked_after_cookie_requests(&revoked, &valid).await);
        }

        #[tokio::test]
        async fn expired_missing_unavailable_and_forbidden_requests_do_not_count() {
            let (app, key) = stack(Ok(false));
            let expired = format!("Bearer {}", expired_token(&key));
            assert!(!blocked_after(&app, "/api/v1/x", Some(&expired)).await);
            assert!(!blocked_after(&app, "/api/v1/x", None).await);
            let restricted = signed_api_token_for(&key, "tenant-a", false, &["a"]);
            for _ in 0..FAILED_AUTH_MAX * 2 {
                let mut request = Request::builder()
                    .uri("/api/v1/x")
                    .header("authorization", format!("Bearer {restricted}"))
                    .header("x-namespace", "b")
                    .body(Body::empty())
                    .unwrap();
                request
                    .extensions_mut()
                    .insert(ConnectInfo(CLIENT.parse::<SocketAddr>().unwrap()));
                let response = app.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }

            let (unavailable, key) = stack(Err("db down"));
            let token = bearer(&key, false);
            assert!(!blocked_after(&unavailable, "/api/v1/x", Some(&token)).await);
        }
    }

    fn limiter(clock: &Arc<ManualClock>) -> Arc<FailedAuthLimiter> {
        Arc::new(FailedAuthLimiter::new(clock.clone()))
    }

    fn v4(n: u32) -> IpAddr {
        IpAddr::V4(std::net::Ipv4Addr::from(0xC000_0200 + n))
    }

    fn fail(limiter: &Arc<FailedAuthLimiter>, client: IpAddr) {
        limiter
            .admit(client)
            .expect("the client is not blocked")
            .settle(true);
    }

    fn fail_up_to_the_bound(limiter: &Arc<FailedAuthLimiter>, client: IpAddr) {
        for _ in 0..FAILED_AUTH_MAX {
            fail(limiter, client);
        }
    }

    #[test]
    fn the_least_recently_used_address_is_evicted_at_the_cap() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        // Addresses 0 and 1 are blocked; the others fill the table to its cap.
        fail_up_to_the_bound(&limiter, v4(0));
        fail_up_to_the_bound(&limiter, v4(1));
        for n in 2..FAILED_AUTH_MAX_KEYS as u32 {
            fail(&limiter, v4(n));
        }
        // Asking about address 0 makes address 1 the least recently used.
        assert_eq!(limiter.admit(v4(0)).err(), Some(FAILED_AUTH_WINDOW));
        fail(&limiter, v4(FAILED_AUTH_MAX_KEYS as u32));

        assert_eq!(
            limiter.admit(v4(0)).err(),
            Some(FAILED_AUTH_WINDOW),
            "a recently used address keeps its count"
        );
        assert!(
            limiter.admit(v4(1)).is_ok(),
            "the least recently used address was evicted"
        );
    }

    #[test]
    fn a_poisoned_lock_admits_requests() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        let poisoner = limiter.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.state.lock().unwrap();
            panic!("poison the lock");
        })
        .join();

        for _ in 0..FAILED_AUTH_MAX * 2 {
            limiter
                .admit(v4(1))
                .expect("a poisoned limiter admits")
                .settle(true);
        }
    }

    #[test]
    fn open_requests_do_not_count_toward_the_failure_cap() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        let _open: Vec<_> = (0..FAILED_AUTH_MAX * 2)
            .map(|_| limiter.admit(v4(7)).unwrap())
            .collect();
        assert!(
            limiter.admit(v4(7)).is_ok(),
            "twice the failure cap of requests may be open"
        );
    }

    #[test]
    fn the_in_flight_allowance_is_per_network_and_a_cancelled_request_gives_its_slot_back() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        let mut open: Vec<_> = (0..FAILED_AUTH_MAX_IN_FLIGHT)
            .map(|_| limiter.admit(v4(7)).unwrap())
            .collect();
        assert_eq!(
            limiter.admit(v4(7)).err(),
            Some(OPEN_REQUEST_RETRY),
            "the open requests reached the allowance"
        );
        assert!(
            limiter.admit(v4(8)).is_ok(),
            "another address has its own allowance"
        );

        // A request that is answered without a failure, and one that is dropped, free a slot.
        open.pop().unwrap().settle(false);
        open.pop();
        let reserved = [limiter.admit(v4(7)).unwrap(), limiter.admit(v4(7)).unwrap()];
        assert_eq!(limiter.admit(v4(7)).err(), Some(OPEN_REQUEST_RETRY));

        // Slots that turn into failures use up the failure cap of the window.
        for reservation in open.into_iter().chain(reserved) {
            reservation.settle(true);
        }
        assert_eq!(limiter.admit(v4(7)).err(), Some(FAILED_AUTH_WINDOW));
    }

    #[test]
    fn the_in_flight_allowance_is_held_on_the_64_only_not_on_the_48_aggregate() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        let in_48 =
            |network: u16| -> IpAddr { format!("2001:db8:1:{network:x}::1").parse().unwrap() };
        let _open: Vec<_> = (0..FAILED_AUTH_MAX_IN_FLIGHT)
            .map(|_| limiter.admit(in_48(1)).unwrap())
            .collect();
        assert_eq!(
            limiter.admit(in_48(1)).err(),
            Some(OPEN_REQUEST_RETRY),
            "the /64 reached its allowance"
        );
        assert!(
            limiter.admit(in_48(2)).is_ok(),
            "another /64 of the /48 has its own allowance"
        );
    }

    #[test]
    fn an_open_request_refusal_asks_for_a_short_wait() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        let _open: Vec<_> = (0..FAILED_AUTH_MAX_IN_FLIGHT)
            .map(|_| limiter.admit(v4(7)).unwrap())
            .collect();
        assert_eq!(limiter.admit(v4(7)).err(), Some(OPEN_REQUEST_RETRY));
    }

    #[test]
    fn a_window_that_ended_is_dropped_and_the_keys_gauge_follows() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let clock = Arc::new(ManualClock::new());
        metrics::with_local_recorder(&recorder, || {
            let limiter = limiter(&clock);
            fail(&limiter, v4(1));
            assert_eq!(metric_values::keys_gauge(&snapshotter), Some(1.0));
            clock.advance(FAILED_AUTH_WINDOW);
            limiter.admit(v4(1)).unwrap().settle(false);
        });
        assert_eq!(metric_values::keys_gauge(&snapshotter), Some(0.0));
    }

    #[test]
    fn a_window_does_not_outlast_a_clock_stepped_back() {
        let clock = Arc::new(ManualClock::new());
        let limiter = limiter(&clock);
        fail_up_to_the_bound(&limiter, v4(1));
        assert_eq!(limiter.admit(v4(1)).err(), Some(FAILED_AUTH_WINDOW));

        clock.set(ManualClock::DEFAULT_START_MS - 3_600_000);
        assert!(
            limiter.admit(v4(1)).is_ok(),
            "the window began after `now`: it is over"
        );
    }

    #[test]
    fn the_window_boundary_allows_a_burst_of_twice_the_bound_across_two_windows() {
        let clock = Arc::new(ManualClock::new());
        let limiter = limiter(&clock);
        // The first window starts at the first failure: the bound fits at its very end ...
        fail(&limiter, v4(1));
        clock.advance(FAILED_AUTH_WINDOW - Duration::from_secs(1));
        for _ in 1..FAILED_AUTH_MAX {
            fail(&limiter, v4(1));
        }
        assert_eq!(limiter.admit(v4(1)).err(), Some(Duration::from_secs(1)));
        // ... and a full bound again fits right after it ends: 2x in two seconds.
        clock.advance(Duration::from_secs(1));
        fail_up_to_the_bound(&limiter, v4(1));
        assert_eq!(limiter.admit(v4(1)).err(), Some(FAILED_AUTH_WINDOW));
    }

    #[test]
    fn retry_after_is_rounded_up_to_whole_seconds() {
        let clock = Arc::new(ManualClock::new());
        let limiter = limiter(&clock);
        fail_up_to_the_bound(&limiter, v4(1));
        clock.advance(Duration::from_millis(44_500));
        let wait = limiter.admit(v4(1)).err().unwrap();
        assert_eq!(wait, Duration::from_millis(15_500));
        let request = Request::builder().uri("/").body(Body::empty()).unwrap();
        let response = too_many_failures(&request, wait);
        assert_eq!(response.headers()[header::RETRY_AFTER], "16");
    }

    #[test]
    fn an_ipv6_host_rotating_its_slash_64_meets_the_slash_48_bound() {
        let limiter = limiter(&Arc::new(ManualClock::new()));
        let in_48 =
            |network: u16| -> IpAddr { format!("2001:db8:1:{network:x}::1").parse().unwrap() };
        // Each /64 stays under its own bound of 10, the /48 reaches 100.
        for network in 0..FAILED_AUTH_MAX_PER_PREFIX_48 as u16 / 5 {
            for _ in 0..5 {
                fail(&limiter, in_48(network));
            }
        }
        assert_eq!(
            limiter.admit(in_48(0xfff)).err(),
            Some(FAILED_AUTH_WINDOW),
            "a fresh /64 of the blocked /48 is refused"
        );
        let elsewhere: IpAddr = "2001:db8:2::1".parse().unwrap();
        assert!(limiter.admit(elsewhere).is_ok());
    }

    /// The values the limiter's metrics took, read from a recorder that is local to the test.
    mod metric_values {
        use super::*;
        use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};

        fn counter(snapshotter: &Snapshotter, name: &str, surface: Option<&str>) -> u64 {
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter_map(|(key, _, _, value)| {
                    let key = key.key();
                    let on_surface = surface.map_or(true, |s| {
                        key.labels().any(|l| l.key() == "surface" && l.value() == s)
                    });
                    match value {
                        DebugValue::Counter(n) if key.name() == name && on_surface => Some(n),
                        _ => None,
                    }
                })
                .sum()
        }

        pub(super) fn keys_gauge(snapshotter: &Snapshotter) -> Option<f64> {
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| match value {
                    DebugValue::Gauge(v) if key.key().name() == "plexspaces_auth_limiter_keys" => {
                        Some(v.into_inner())
                    }
                    _ => None,
                })
        }

        #[test]
        fn counted_failures_and_refusals_carry_their_surface_and_the_keys_gauge_follows() {
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            metrics::with_local_recorder(&recorder, || {
                runtime.block_on(async {
                    let app = app(Arc::new(ManualClock::new()), &[]);
                    fail_times(&app, BAD_TOKEN_PATH, CLIENT, FAILED_AUTH_MAX).await;
                    assert_eq!(
                        status_of(&app, OK_PATH, CLIENT).await,
                        StatusCode::TOO_MANY_REQUESTS
                    );
                    fail_times(&app, GRPC_PATH, "203.0.113.10:4000", 3).await;
                });
            });

            let counted = "plexspaces_auth_failures_counted_total";
            assert_eq!(
                counter(&snapshotter, counted, Some("http")),
                u64::from(FAILED_AUTH_MAX)
            );
            assert_eq!(counter(&snapshotter, counted, Some("grpc")), 3);
            let limited = "plexspaces_auth_rate_limited_total";
            assert_eq!(counter(&snapshotter, limited, Some("http")), 1);
            assert_eq!(counter(&snapshotter, limited, None), 1);
            assert_eq!(keys_gauge(&snapshotter), Some(2.0));
        }

        #[test]
        fn a_request_without_a_client_is_passed_and_counted_by_reason() {
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            metrics::with_local_recorder(&recorder, || {
                runtime.block_on(async {
                    let app = app(Arc::new(ManualClock::new()), &["10.0.0.0/8"]);
                    let no_peer = Request::builder()
                        .uri(BAD_TOKEN_PATH)
                        .body(Body::empty())
                        .unwrap();
                    assert_eq!(app.clone().oneshot(no_peer).await.unwrap().status(), 401);
                    for _ in 0..2 {
                        let status =
                            forwarded_status(&app, "10.1.1.1:5000", &["garbage"], BAD_TOKEN_PATH);
                        assert_eq!(status.await, StatusCode::UNAUTHORIZED);
                    }
                });
            });

            let unkeyed = "plexspaces_auth_limiter_unkeyed_requests_total";
            let reason = |reason: &str| {
                snapshotter
                    .snapshot()
                    .into_vec()
                    .into_iter()
                    .filter_map(|(key, _, _, value)| {
                        let key = key.key();
                        let named = key
                            .labels()
                            .any(|l| l.key() == "reason" && l.value() == reason);
                        match value {
                            DebugValue::Counter(n) if key.name() == unkeyed && named => Some(n),
                            _ => None,
                        }
                    })
                    .sum::<u64>()
            };
            assert_eq!(reason("no_peer"), 1);
            assert_eq!(reason("proxy_without_client"), 2);
        }

        #[test]
        fn an_eviction_at_the_cap_is_counted_and_the_gauge_stays_at_the_cap() {
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            metrics::with_local_recorder(&recorder, || {
                let limiter = limiter(&Arc::new(ManualClock::new()));
                for n in 0..FAILED_AUTH_MAX_KEYS as u32 + 2 {
                    fail(&limiter, v4(n));
                }
            });

            assert_eq!(
                counter(
                    &snapshotter,
                    "plexspaces_auth_limiter_evictions_total",
                    None
                ),
                2
            );
            assert_eq!(keys_gauge(&snapshotter), Some(FAILED_AUTH_MAX_KEYS as f64));
        }

        #[test]
        fn a_poisoned_lock_is_counted_when_it_is_met() {
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let limiter = limiter(&Arc::new(ManualClock::new()));
            let poisoner = limiter.clone();
            let _ = std::thread::spawn(move || {
                let _guard = poisoner.state.lock().unwrap();
                panic!("poison the lock");
            })
            .join();

            metrics::with_local_recorder(&recorder, || {
                fail(&limiter, v4(1));
            });

            assert_eq!(
                counter(&snapshotter, "plexspaces_auth_limiter_poisoned_total", None),
                1
            );
        }
    }
}
