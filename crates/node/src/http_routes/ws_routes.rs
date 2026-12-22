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

//! WebSocket endpoint for PlexSpaces thin-client connections.
//!
//! # Endpoint
//! `GET /ws` — WebSocket upgrade with JWT authentication.
//!
//! # Auth
//! The HTTP auth middleware verifies the credential at upgrade time (the same check as every
//! other route, including API-token revocation and the size bound), from:
//! 1. `?token=<jwt>` query parameter (browser-friendly; wins over the header)
//! 2. `Authorization: Bearer <jwt>` header (standard)
//!
//! A session cookie is not accepted. The upgrade is rejected with 401 if auth is enabled and
//! neither is valid (503 when revocation cannot be checked).
//!
//! # Protocol flow
//! 1. Upgrade → first binary frame MUST be `WsFrame { node_register: NodeRegistration }`
//! 2. Server responds `WsFrame { node_register_ack: WsNodeRegisterAck }`
//! 3. Client sends tell/ask frames; server routes them via `ActorServiceImpl`
//! 4. Ask responses arrive back as `WsFrame { ask_response: AskReplyResponse }`
//!    with the same `request_id` the client set in the ask frame.
//! 5. Heartbeat frames keep the session alive.
//! 6. Socket close: session unregistered from WsRegistry.
//!
//! # Session cutoff
//! A token is verified at upgrade, but a session can outlive it. The session therefore ends,
//! with a WebSocket close frame (code 1008, policy violation), at the token's `exp` ("token
//! expired") and, for a token that carries a `jti` (API tokens), when a recheck made every
//! `WS_REVOCATION_RECHECK` finds it revoked ("token revoked"). A failed or impossible recheck
//! keeps the session (the upgrade already failed closed on the same lookup) and is counted in
//! `plexspaces_ws_revocation_recheck_errors_total`. With authentication off there is no cutoff.
//! The reason every session ends is counted in `plexspaces_ws_sessions_closed_total`.
//!
//! # Wire format
//! All frames: binary protobuf (`WsFrame` via prost). No JSON.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{
        ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Extension, State,
    },
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Router,
};
use futures::{SinkExt, Stream, StreamExt};
use prost::Message as ProstMessage;
use std::future::Future;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};
use ulid::Ulid;

use plexspaces_actor::ServiceLocator;
use plexspaces_common::Clock;
pub use plexspaces_proto::transport::ws::v1::WsFrame;
use plexspaces_proto::transport::ws::v1::{ws_frame, WsError, WsNodeRegisterAck};
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::user_service::{ApiTokenRepository, ApiTokenRepositoryError};

use plexspaces_actor::{NodeRegistryTrait, RequestContext, RequestContextExt};

use crate::http_gateway::{identity_of, scoped_grpc_request};
use crate::http_jwt::{JwtClaims, JwtKeyPair};
use crate::ws_registry::{
    AdmissionRefusal, Registration, SessionEnd, SessionEntryGuard, SessionLifecycle, SessionPermit,
    WsRegistry, WsSession,
};
use crate::ws_transport_client::WsPendingAsks;

// ─────────────────────────────────────────────────────────────────────────────
// State
// ─────────────────────────────────────────────────────────────────────────────

/// Cached system resource snapshot for NodePing responses.
///
/// `sysinfo::System::new_all()` calls blocking OS APIs that can take several
/// milliseconds (sysctl on macOS, /proc reads on Linux).  With many WebSocket
/// connections each sending NodePing, this becomes O(connections) `spawn_blocking`
/// calls per second.  The cache reduces this to at most one refresh every 2 s
/// regardless of connection count — stale-reads are acceptable for resource hints.
pub struct CachedSysinfo {
    /// Last computed hints; `None` before the first ping.
    pub hints: Option<plexspaces_proto::node::v1::NodeResourceHints>,
    /// When `hints` was last refreshed.
    pub refreshed_at: Instant,
    /// How long before hints are considered stale and refreshed.
    pub ttl: Duration,
}

impl CachedSysinfo {
    /// Create a `CachedSysinfo` with an immediately-stale timestamp so the first ping always refreshes.
    pub fn new() -> Self {
        Self {
            hints: None,
            refreshed_at: Instant::now()
                .checked_sub(Duration::from_secs(3600))
                .unwrap_or(Instant::now()),
            ttl: Duration::from_secs(2),
        }
    }

    /// Return `true` if the cached hints are older than the TTL.
    pub fn is_stale(&self) -> bool {
        self.refreshed_at.elapsed() >= self.ttl
    }
}

/// Shared state for the `/ws` endpoint.
#[derive(Clone)]
pub struct WsRouteState {
    /// Actor service for routing messages to actors over WebSocket.
    pub actor_service: Arc<ActorServiceImpl>,
    /// WebSocket session registry for tracking active connections.
    pub ws_registry: Arc<WsRegistry>,
    /// Pending ask registry for correlating request/reply over WebSocket.
    pub pending_asks: Arc<WsPendingAsks>,
    /// Service locator for accessing node-wide services.
    pub service_locator: Arc<dyn ServiceLocator>,
    /// Optional node registry for cluster-aware routing.
    pub node_registry: Option<Arc<dyn NodeRegistryTrait>>,
    /// When true, authentication checks are skipped.
    pub auth_disabled: bool,
    /// JWT key pair for verifying bearer tokens. None when auth is disabled.
    pub jwt_key_pair: Option<Arc<JwtKeyPair>>,
    /// Shared sysinfo cache for NodePing responses (2 s TTL).
    /// Wrapped in `Arc<RwLock<..>>` so all WS connections share one cache entry.
    pub sysinfo_cache: Arc<tokio::sync::RwLock<CachedSysinfo>>,
    /// The node's revocation list, asked every `WS_REVOCATION_RECHECK` about the `jti` of a
    /// session's token. `None` keeps such sessions open (and counts the missed recheck).
    pub token_repo: Option<Arc<dyn ApiTokenRepository>>,
    /// The node clock, read once per upgrade to turn the token's `exp` into a deadline.
    pub clock: Arc<dyn Clock>,
    /// The node's `cors_allowed_origins`: the browser origins an upgrade may come from besides
    /// the node's own pages. Empty refuses every foreign origin.
    pub cors_allowed_origins: Arc<[String]>,
    /// The node's `served_hosts`: the `Host` values whose own pages may open an upgrade.
    pub served_hosts: Arc<[String]>,
    /// Whether the node listens on a loopback address, which makes a loopback `Host` its own.
    pub loopback_bind: bool,
}

/// What `require_allowed_origin` decides with; one value so the layer state stays a single type.
#[derive(Clone)]
struct OriginPolicy {
    cors_allowed_origins: Arc<[String]>,
    served_hosts: Arc<[String]>,
    loopback_bind: bool,
}

/// The path of the WebSocket upgrade endpoint. The HTTP auth middleware recognises the upgrade
/// by this path and verifies its credentials (see `http_auth_middleware`).
pub(crate) const WS_UPGRADE_PATH: &str = "/ws";

/// How often a session whose token has a `jti` asks the revocation list whether it was revoked.
///
/// Decision: a periodic recheck bounds how long a revoked token keeps a session open to this
/// interval plus the revocation cache TTL (5 s). Rejected: cutting off at `exp` only (a revoked
/// API token, which can live for months, would keep its session until it expires), and
/// revalidating the token on every frame (a lookup per message instead of per interval). Cost:
/// one lookup per such session per interval, absorbed by the cache for sessions of one token.
const WS_REVOCATION_RECHECK: Duration = Duration::from_secs(60);

/// Longest time to the cutoff that is armed: an `exp` further away is capped at 30 years so a
/// huge claim cannot overflow the timer (the gRPC stream cutoff caps the same way).
const MAX_TIME_TO_EXPIRY: Duration = Duration::from_secs(30 * 365 * 24 * 60 * 60);

/// How long the node waits for the writer to deliver a close frame before dropping the socket.
const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// When a session must end because of its token, taken from the claims verified at upgrade.
struct SessionCutoff {
    /// The tokio-timer instant of the token's `exp`; `None` when authentication is off. It is an
    /// absolute instant fixed in the upgrade handler (the node clock is read once there and the
    /// time remaining added to `now`), so the handshake time does not delay the cutoff, and the
    /// timer is not re-derived from the wall clock, so it does not drift with clock steps.
    deadline: Option<tokio::time::Instant>,
    /// The `jti` to recheck for revocation; `None` for tokens without one (session tokens).
    jti: Option<String>,
    /// The node-side end signal of the session (reaper, replacement); set once the session
    /// exists, `None` before.
    ended: Option<watch::Receiver<Option<SessionEnd>>>,
}

impl SessionCutoff {
    /// The cutoff of a session opened with `claims` at `now_ms` (epoch milliseconds on the node
    /// clock), where `now` is the same moment on the tokio timer. An `exp` that has already
    /// passed gives a deadline of `now`: the session ends at once.
    fn of(
        auth_disabled: bool,
        claims: Option<&JwtClaims>,
        now_ms: i64,
        now: tokio::time::Instant,
    ) -> Self {
        let Some(claims) = claims.filter(|_| !auth_disabled) else {
            return Self {
                deadline: None,
                jti: None,
                ended: None,
            };
        };
        let remaining_ms = claims.exp.saturating_mul(1000).saturating_sub(now_ms);
        let exp_in = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(0));
        Self {
            deadline: Some(now + exp_in.min(MAX_TIME_TO_EXPIRY)),
            jti: claims.jti.clone(),
            ended: None,
        }
    }
}

/// Why a session ended; the closed label set of `plexspaces_ws_sessions_closed_total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseReason {
    /// The client closed the socket or the stream ended.
    Client,
    /// The token's `exp` passed.
    Expired,
    /// A recheck found the token revoked.
    Revoked,
    /// The socket failed.
    Error,
    /// The reaper saw no heartbeat within the timeout.
    Stale,
    /// The same user opened a new session with this node id.
    Replaced,
}

impl CloseReason {
    fn label(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
            Self::Error => "error",
            Self::Stale => "stale",
            Self::Replaced => "replaced",
        }
    }

    /// The reason for a node-side end signal.
    fn of_end(end: SessionEnd) -> Self {
        match end {
            SessionEnd::Stale => Self::Stale,
            SessionEnd::Replaced => Self::Replaced,
        }
    }

    /// The close frame the node sends for an ending it caused (1008, policy violation, with the
    /// reason text); `None` when the client or the socket already ended the session.
    fn close_frame(self) -> Option<CloseFrame> {
        let reason = match self {
            Self::Expired => "token expired",
            Self::Revoked => "token revoked",
            Self::Stale => "stale session",
            Self::Replaced => "session replaced",
            Self::Client | Self::Error => return None,
        };
        Some(CloseFrame {
            code: close_code::POLICY,
            reason: reason.into(),
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Router
// ─────────────────────────────────────────────────────────────────────────────

/// Create the `/ws` router with the given state.
pub fn ws_router(state: WsRouteState) -> Router {
    let policy = OriginPolicy {
        cors_allowed_origins: state.cors_allowed_origins.clone(),
        served_hosts: state.served_hosts.clone(),
        loopback_bind: state.loopback_bind,
    };
    Router::new()
        .route(super::policy_gate::WS.path, get(ws_upgrade_handler))
        .route_layer(axum::middleware::from_fn_with_state(
            policy,
            require_allowed_origin,
        ))
        .with_state(state)
}

/// The body of the refusal of a foreign `Origin`; fixed so it tells a caller nothing.
const ORIGIN_REFUSED_BODY: &str = r#"{"error":"origin not allowed"}"#;

/// Refuses an upgrade from a browser origin the node does not serve or list with 403.
///
/// Decision: browsers always send `Origin` on a WebSocket upgrade and never preflight it, and
/// the credential is a bearer or query token, so the check is defence in depth against a foreign
/// page that obtained a token. The layer sits inside the authentication layer, so a caller that
/// is not authenticated gets the 401 and learns nothing about the list. No `Origin` (CLI, other
/// nodes) is allowed. Rejected: relying on the token alone, and a WebSocket-only origin list
/// (two lists would drift from the CORS one).
async fn require_allowed_origin(
    State(policy): State<OriginPolicy>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::header::{CONTENT_TYPE, HOST, ORIGIN};

    let headers = request.headers();
    let permitted = match headers.get(ORIGIN) {
        None => true,
        Some(origin) => origin.to_str().is_ok_and(|origin| {
            let host = headers.get(HOST).and_then(|host| host.to_str().ok());
            plexspaces_grpc_middleware::http_server::origin_is_allowed(
                &policy.cors_allowed_origins,
                &policy.served_hosts,
                policy.loopback_bind,
                origin,
                host,
            )
        }),
    };
    if permitted {
        return next.run(request).await;
    }
    metrics::counter!("plexspaces_ws_upgrades_refused_total", "reason" => "origin").increment(1);
    (
        StatusCode::FORBIDDEN,
        [(CONTENT_TYPE, "application/json")],
        ORIGIN_REFUSED_BODY,
    )
        .into_response()
}

// ─────────────────────────────────────────────────────────────────────────────
// Upgrade handler
// ─────────────────────────────────────────────────────────────────────────────

async fn ws_upgrade_handler(
    State(state): State<WsRouteState>,
    claims: Option<Extension<JwtClaims>>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    // The session keeps the verified identity (tenant, user, admin flag, namespace grant) of the
    // upgrade request and forwards it with every tell and ask, which reach the actor service
    // in process and so skip the gRPC auth layer.
    let identity = identity_of(claims.as_ref().map(|Extension(claims)| claims));
    let user_id = session_user_id(state.auth_disabled, claims.as_ref().map(|Extension(c)| c));
    let cutoff = SessionCutoff::of(
        state.auth_disabled,
        claims.as_ref().map(|Extension(claims)| claims),
        state.clock.now_ms(),
        tokio::time::Instant::now(),
    );
    // The session's tenant comes from the claims the auth middleware verified; reject early to
    // avoid wasting a connection.
    let tenant_id = match upgrade_tenant_id(
        state.auth_disabled,
        claims.map(|Extension(claims)| claims),
        &headers,
    ) {
        Ok(tid) => tid,
        Err((status, msg)) => {
            warn!(reason = %msg, "WS upgrade rejected");
            return (status, msg).into_response();
        }
    };

    // The slot is taken before the upgrade and held until the connection ends, so a tenant
    // cannot fill the node with connections that never finish the handshake.
    let permit = match state.ws_registry.admit(&tenant_id, user_id.as_deref()) {
        Ok(permit) => permit,
        Err(refusal) => return refuse_upgrade(refusal, &tenant_id),
    };

    // Bound frame and message sizes to prevent clients from exhausting server memory
    // by sending oversized payloads (no limits = up to 64 MB frames by default).
    // The read buffer is allocated eagerly per connection; 16 KiB keeps idle sessions cheap and
    // larger frames are simply read in chunks (numbers: docs/websocket.md).
    ws.read_buffer_size(16 * 1024)
        .max_frame_size(256 * 1024) // 256 KiB per frame
        .max_message_size(1024 * 1024) // 1 MiB per reassembled message
        .on_upgrade(move |socket| {
            let who = SessionOwner {
                tenant_id,
                user_id,
                identity,
                permit,
            };
            handle_ws_connection(socket, who, cutoff, state)
        })
        .into_response()
}

/// The refusal of an upgrade over a session cap: 429 for the tenant's cap, 503 for the node's.
fn refuse_upgrade(refusal: AdmissionRefusal, tenant_id: &str) -> axum::response::Response {
    let (status, message) = match refusal {
        AdmissionRefusal::TenantCap => (
            StatusCode::TOO_MANY_REQUESTS,
            "tenant session limit reached",
        ),
        AdmissionRefusal::GlobalCap => (
            StatusCode::SERVICE_UNAVAILABLE,
            "node session limit reached",
        ),
    };
    count_cap_refusal(refusal, tenant_id);
    (status, message).into_response()
}

/// Counts a refusal over a session cap, at the upgrade or at the registration.
fn count_cap_refusal(refusal: AdmissionRefusal, tenant_id: &str) {
    let reason = match refusal {
        AdmissionRefusal::TenantCap => "tenant_cap",
        AdmissionRefusal::GlobalCap => "global_cap",
    };
    metrics::counter!("plexspaces_ws_upgrades_refused_total", "reason" => reason).increment(1);
    // The counter is the signal; a log line per refusal would let a client flood the log.
    debug!(tenant_id, reason, "WS session refused over a session cap");
}

/// Who opened a session: the tenant and user the upgrade verified and the identity forwarded
/// with its frames.
struct SessionOwner {
    tenant_id: String,
    /// `None` when authentication is off or the claims carry no subject.
    user_id: Option<String>,
    identity: axum::http::HeaderMap,
    /// The session slot, freed when the connection ends.
    permit: SessionPermit,
}

/// The user a session belongs to: the verified `sub`; none when authentication is off, where
/// there is no user to tell a reconnect of the owner from a stranger.
fn session_user_id(auth_disabled: bool, claims: Option<&JwtClaims>) -> Option<String> {
    claims
        .filter(|_| !auth_disabled)
        .map(|claims| claims.sub.clone())
        .filter(|sub| !sub.is_empty())
}

/// The tenant of the session an upgrade opens.
///
/// With authentication on, the tenant of the claims the middleware verified; no claims means
/// the middleware was bypassed, so the upgrade fails closed with 401. With authentication off,
/// the `x-tenant-id` header (empty when absent); a header that is not a valid value is a 400,
/// never an empty tenant.
fn upgrade_tenant_id(
    auth_disabled: bool,
    claims: Option<JwtClaims>,
    headers: &axum::http::HeaderMap,
) -> Result<String, (StatusCode, String)> {
    if !auth_disabled {
        return claims.map(|claims| claims.tenant_id).ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                "Missing JWT: supply ?token= or Authorization: Bearer".to_string(),
            )
        });
    }
    match headers.get(plexspaces_common::TENANT_HEADER) {
        None => {
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!("WS upgrade with auth disabled and no x-tenant-id header");
            }
            Ok(String::new())
        }
        Some(value) => {
            let tenant = value.to_str().map(str::to_string).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "x-tenant-id is not a valid header value".to_string(),
                )
            })?;
            // An empty tenant stays allowed (the id then reads `thin::{client}`); the tenant is
            // part of the node id, so it must obey the same rule as every other tenant name.
            if !tenant.is_empty() {
                plexspaces_common::validate_tenant_name(&tenant, false).map_err(|error| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("x-tenant-id is not a valid tenant: {error}"),
                    )
                })?;
            }
            Ok(tenant)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Connection handler
// ─────────────────────────────────────────────────────────────────────────────

// Thin-node connections are low-traffic: heartbeats + occasional ask/tell.
// 32 frames is ample for burst; it also keeps per-connection RAM at ~1KB
// instead of ~8KB, which matters at 100k+ concurrent connections.
const WS_CHANNEL_CAPACITY: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest a single NodeRegistry register or unregister call of a thin session may take.
const NODE_REGISTRY_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest `ThinMembership::end` waits: a register still running plus the unregister.
const MEMBERSHIP_END_TIMEOUT: Duration = Duration::from_secs(25);
/// Longest a same-user reconnect waits for the old session to close and leave the registry:
/// the worst close (flush plus membership end) and a 10 s margin, so a slow close is not a refusal.
const REPLACE_WAIT: Duration =
    Duration::from_secs(CLOSE_FLUSH_TIMEOUT.as_secs() + MEMBERSHIP_END_TIMEOUT.as_secs() + 10);

async fn handle_ws_connection(
    socket: WebSocket,
    owner: SessionOwner,
    mut cutoff: SessionCutoff,
    state: WsRouteState,
) {
    let SessionOwner {
        tenant_id,
        user_id,
        identity,
        permit,
    } = owner;
    let (mut ws_sender, mut ws_receiver) = StreamExt::split(socket);
    let (tx, rx) = mpsc::channel::<Vec<u8>>(WS_CHANNEL_CAPACITY);

    // ── Step 1: Wait for NodeRegistration handshake frame ─────────────────────
    // ws_sender is passed so error frames can be flushed before the writer task starts.
    let (node_id, node_role, node_registration, ack_request_id) =
        match await_registration(&mut ws_receiver, &mut ws_sender, &tenant_id).await {
            Ok(result) => result,
            Err(_) => return, // error already sent directly to client
        };

    // ── Step 2: Claim the node_id atomically (prevent session takeover) ─────
    // The claim is one atomic registry operation, so concurrent upgrades cannot both win.
    // Only the same authenticated user replaces a live session; anyone else is refused.
    let session_id = Ulid::new().to_string();
    let session = WsSession {
        user_id,
        lifecycle: SessionLifecycle::for_permit(&permit),
        node_id: node_id.clone(),
        session_id: session_id.clone(),
        sender: tx.clone(),
        role: node_role,
        tenant_id: tenant_id.clone(),
        connected_at: std::time::Instant::now(),
        last_heartbeat: std::time::Instant::now(),
    };
    cutoff.ended = Some(session.lifecycle.subscribe());
    // The guard frees the id even if this task panics or is aborted; `close_session` removes it
    // in order.
    let Some(_entry) =
        open_session(&mut ws_sender, &state.ws_registry, session, ack_request_id).await
    else {
        return;
    };

    // ── Step 3: Register thin node in NodeRegistry for cluster membership ───────
    // Done by one background task per session so it does not block the upgrade critical
    // path (the NodeRegistry write lock is contended at 100k+ connections) and so the
    // registration and the later unregistration of a session run in order.
    // tenant-source: the tenant fixed at the upgrade (the verified claims; with authentication
    // off, the tenant header of the upgrade request or the no-auth tenant, `upgrade_tenant_id`).
    // A node registration belongs to a tenant, not to a namespace.
    let node_registry_ctx = RequestContext::new_without_auth(tenant_id.clone(), String::new());
    let membership = start_thin_membership(&state, node_registry_ctx, &node_id, node_registration);

    // ── Step 4: Writer task — drains the mpsc channel to the WS socket ──────
    // Frames are pre-encoded by callers (encode_to_vec at enqueue time, on the
    // caller's worker thread) so this task only does I/O — no encoding work.
    let (close_tx, close_rx) = oneshot::channel();
    let mut writer_handle = spawn_writer(ws_sender, rx, close_rx);

    // ── Step 5: Reader loop — processes incoming frames until the session must end ──
    let frames_from = FrameSession {
        node_id: &node_id,
        session_id: &session_id,
        tenant_id: &tenant_id,
        tx: &tx,
        identity: &identity,
    };
    let reason = read_frames(&mut ws_receiver, &frames_from, cutoff, &state).await;

    // The close frame goes out through the writer, which owns the sink, before it is aborted.
    if let Some(frame) = reason.close_frame() {
        deliver_close(close_tx, frame, &mut writer_handle).await;
    }
    close_session(&state, membership, &node_id, &session_id).await;
    writer_handle.abort();
    record_session_closed(&node_id, reason);
}

/// Counts and logs the end of a session.
fn record_session_closed(node_id: &str, reason: CloseReason) {
    metrics::counter!("plexspaces_ws_sessions_closed_total", "reason" => reason.label())
        .increment(1);
    if tracing::enabled!(tracing::Level::INFO) {
        info!(node_id = %node_id, reason = reason.label(), "WS session closed");
    }
}

/// Hands `frame` to the writer and waits up to [`CLOSE_FLUSH_TIMEOUT`] for it to be written; an
/// ended writer takes nothing and is not waited for.
///
/// Decision: the close goes over a `oneshot` the writer polls ahead of its queue, bounded by 5 s
/// so a peer that stopped reading cannot hold the session. Rejected: one data+close channel
/// shared with `WsSession` (the close would queue behind the data).
async fn deliver_close(
    close_tx: oneshot::Sender<CloseFrame>,
    frame: CloseFrame,
    writer: &mut tokio::task::JoinHandle<()>,
) {
    if close_tx.send(frame).is_ok() {
        let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, writer).await;
    }
}

/// Spawns the task that drains `rx` to the socket and sends the frame arriving on `close_rx`
/// ahead of any queued data.
///
/// Decision: one task owns the sink (`biased` select, close first), so writes are ordered and the
/// close is last. Rejected: a sink behind a lock shared with the handler (a slow peer would block
/// the handler); see [`deliver_close`].
fn spawn_writer<W>(
    mut ws_sender: W,
    mut rx: mpsc::Receiver<Vec<u8>>,
    mut close_rx: oneshot::Receiver<CloseFrame>,
) -> tokio::task::JoinHandle<()>
where
    W: futures::Sink<Message> + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                close = &mut close_rx => {
                    if let Ok(frame) = close {
                        let _ = ws_sender.send(Message::Close(Some(frame))).await;
                    }
                    break;
                }
                bytes = rx.recv() => match bytes {
                    Some(bytes) => {
                        if ws_sender.send(Message::Binary(bytes.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
    })
}

/// Sends the client a `WsError` answering its registration frame.
async fn send_registration_error<S>(
    ws_sender: &mut S,
    ack_request_id: String,
    code: u32,
    message: String,
) where
    S: futures::Sink<Message> + Unpin,
{
    let err = WsFrame {
        request_id: ack_request_id,
        payload: Some(ws_frame::Payload::Error(WsError {
            request_id: ulid::Ulid::new().to_string(),
            code,
            message,
        })),
    };
    let _ = ws_sender
        .send(Message::Binary(err.encode_to_vec().into()))
        .await;
}

/// `WsError` code of an `ALREADY_EXISTS` refusal (the node id is held).
const WS_ERROR_ALREADY_EXISTS: u32 = 9;
/// `WsError` code of a `RESOURCE_EXHAUSTED` refusal (the session does not fit the caps).
const WS_ERROR_RESOURCE_EXHAUSTED: u32 = 8;

/// Registers `session` in the WsRegistry BEFORE sending the ack and returns the guard that frees
/// its entry. On a refusal it sends the client the matching `WsError` and returns `None`: code 9
/// when the node id is held by a session this user may not replace, code 8 (counted like the
/// upgrade refusals) when the session replaced nothing and the caps are full.
///
/// Registering first ensures the client only proceeds once server state is consistent;
/// any test or code that checks is_connected()/session_count() after receiving the ack
/// will see the session already present with no sleep required. The guard exists before the
/// ack send, so a cancel during the send cannot leave the entry behind.
async fn open_session<S>(
    ws_sender: &mut S,
    ws_registry: &Arc<WsRegistry>,
    session: WsSession,
    ack_request_id: String,
) -> Option<SessionEntryGuard>
where
    S: futures::Sink<Message> + Unpin,
{
    let node_id = session.node_id.clone();
    let tenant_id = session.tenant_id.clone();
    let session_id = session.session_id.clone();
    match ws_registry.register_or_replace(session, REPLACE_WAIT).await {
        Registration::Registered => {}
        Registration::IdHeld => {
            warn!(node_id = %node_id, "WS duplicate node_id rejected (session takeover prevention)");
            let message = format!("node_id '{node_id}' already registered");
            send_registration_error(ws_sender, ack_request_id, WS_ERROR_ALREADY_EXISTS, message)
                .await;
            return None;
        }
        Registration::DoesNotFitCaps(refusal) => {
            count_cap_refusal(refusal, &tenant_id);
            let message = "session limit reached".to_string();
            send_registration_error(
                ws_sender,
                ack_request_id,
                WS_ERROR_RESOURCE_EXHAUSTED,
                message,
            )
            .await;
            return None;
        }
    }
    let entry = ws_registry.entry_guard(&node_id, &session_id);
    let active_after_connect = ws_registry.session_count().await as f64;
    metrics::gauge!("plexspaces_ws_thin_nodes_active").set(active_after_connect);

    // Send ack — writer task not yet running so send directly.
    let ack_frame = WsFrame {
        request_id: ack_request_id,
        payload: Some(ws_frame::Payload::NodeRegisterAck(WsNodeRegisterAck {
            success: true,
            assigned_node_id: node_id.clone(),
            error_message: String::new(),
        })),
    };
    let ack_bytes = ack_frame.encode_to_vec();
    let _ = ws_sender.send(Message::Binary(ack_bytes.into())).await;

    info!(node_id = %node_id, tenant_id = %tenant_id, "WS session registered");
    Some(entry)
}

/// The NodeRegistry membership of one session: a single task registers the thin node, waits for
/// the session to end and unregisters it, so the two never run out of order.
///
/// Decision: one task per session, awaited by [`close_session`] BEFORE the session leaves the
/// WsRegistry, so a reconnect with the same id cannot register until the old unregistration
/// finished and cannot be unregistered by it. See docs/security.md, "Thin node registration".
///
/// Every NodeRegistry call is bounded by [`NODE_REGISTRY_CALL_TIMEOUT`] and [`end`](Self::end)
/// by [`MEMBERSHIP_END_TIMEOUT`], so a stuck registry cannot hold a session or its id forever;
/// each timeout is counted in `plexspaces_ws_thin_node_registry_timeouts_total` and logged.
struct ThinMembership {
    /// Tells the task the session ended; taken by `end`.
    ended: Option<oneshot::Sender<()>>,
    /// Set by the task once it waits for the end signal.
    waiting: Arc<std::sync::atomic::AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ThinMembership {
    /// Ends the membership and waits until the node is unregistered, at most
    /// [`MEMBERSHIP_END_TIMEOUT`]; a task still running then is aborted.
    async fn end(mut self) {
        if let Some(ended) = self.ended.take() {
            let _ = ended.send(());
        }
        let Some(mut task) = self.task.take() else {
            return;
        };
        match tokio::time::timeout(MEMBERSHIP_END_TIMEOUT, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(error = %error, "thin node membership task failed"),
            Err(_) => {
                task.abort();
                record_registry_timeout("end");
            }
        }
    }
}

impl Drop for ThinMembership {
    /// A membership dropped without `end` unregisters through the dropped sender once its task
    /// waits; a task that has not reached the wait (a stuck registration) is aborted.
    fn drop(&mut self) {
        let reached_wait = self.waiting.load(std::sync::atomic::Ordering::SeqCst);
        if let Some(task) = self.task.take().filter(|_| !reached_wait) {
            task.abort();
        }
    }
}

/// Counts and logs a NodeRegistry operation of a thin session that ran out of time.
fn record_registry_timeout(operation: &'static str) {
    metrics::counter!("plexspaces_ws_thin_node_registry_timeouts_total", "operation" => operation)
        .increment(1);
    warn!(operation, "thin node NodeRegistry operation timed out");
}

/// Starts the membership task of the thin node `node_id`; `None` when no NodeRegistry is
/// configured.
fn start_thin_membership(
    state: &WsRouteState,
    ctx: RequestContext,
    node_id: &str,
    registration: plexspaces_proto::node::v1::NodeRegistration,
) -> Option<ThinMembership> {
    let nr = state.node_registry.clone()?;
    let node_id = node_id.to_string();
    let (ended, ended_rx) = oneshot::channel();
    let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task_waiting = waiting.clone();
    let task = tokio::spawn(async move {
        let registered = tokio::time::timeout(
            NODE_REGISTRY_CALL_TIMEOUT,
            nr.register_node(&ctx, registration),
        );
        match registered.await {
            Ok(Ok(_)) => {
                metrics::counter!("plexspaces_ws_thin_node_registered_total").increment(1);
            }
            Ok(Err(e)) => {
                warn!(node_id = %node_id, error = %e, "failed to register thin node in NodeRegistry");
                metrics::counter!("plexspaces_ws_thin_node_registration_errors_total").increment(1);
            }
            Err(_) => record_registry_timeout("register"),
        }
        task_waiting.store(true, std::sync::atomic::Ordering::SeqCst);
        // A dropped sender (the handler went away) also ends the membership.
        let _ = ended_rx.await;
        match tokio::time::timeout(
            NODE_REGISTRY_CALL_TIMEOUT,
            nr.unregister_node(&ctx, &node_id),
        )
        .await
        {
            Ok(Ok(_)) => {
                metrics::counter!("plexspaces_ws_thin_node_unregistered_total").increment(1);
            }
            Ok(Err(e)) => {
                warn!(node_id = %node_id, error = %e, "failed to unregister thin node from NodeRegistry");
                metrics::counter!("plexspaces_ws_thin_node_unregistration_errors_total")
                    .increment(1);
            }
            Err(_) => record_registry_timeout("unregister"),
        }
    });
    Some(ThinMembership {
        ended: Some(ended),
        waiting,
        task: Some(task),
    })
}

/// Processes incoming frames until the socket closes or errors or the token's cutoff is reached;
/// returns why the session ended.
async fn read_frames(
    ws_receiver: &mut futures::stream::SplitStream<WebSocket>,
    session: &FrameSession<'_>,
    cutoff: SessionCutoff,
    state: &WsRouteState,
) -> CloseReason {
    let is_revoked = state.token_repo.clone().map(|repo| {
        move |jti: String| {
            let repo = repo.clone();
            async move { repo.is_revoked(&jti).await }
        }
    });
    serve_until_ended(
        ws_receiver,
        cutoff,
        is_revoked,
        |data: axum::body::Bytes| handle_binary(data, session, state),
    )
    .await
}

/// The session a frame arrived on. Frame handlers answer through `tx` and look the session up by
/// `session_id`, never by `node_id` alone, so a handler of an ended session cannot act on the
/// session that holds the id now.
#[derive(Clone, Copy)]
struct FrameSession<'a> {
    node_id: &'a str,
    session_id: &'a str,
    tenant_id: &'a str,
    tx: &'a mpsc::Sender<Vec<u8>>,
    identity: &'a axum::http::HeaderMap,
}

/// Decodes a binary frame and dispatches it; an undecodable one is answered with an error frame.
async fn handle_binary(data: axum::body::Bytes, session: &FrameSession<'_>, state: &WsRouteState) {
    match WsFrame::decode(data) {
        Ok(frame) => dispatch_frame(frame, session, state).await,
        Err(e) => {
            warn!(node_id = %session.node_id, error = %e, "WS frame decode failed");
            // No request_id available — frame couldn't be decoded.
            let _ = send_error(session.tx, "", 13, &format!("Decode error: {}", e)).await;
        }
    }
}

/// The session loop over any message stream (testable under paused time): hands each binary
/// frame to `on_binary` until the stream ends, `exp` passes, or a recheck finds the token revoked.
///
/// The cutoff is checked first (`biased`); each frame handler and revocation lookup is raced
/// against the deadline and end signal ([`cut_off_by`]) and dropped when the session ends.
///
/// Decision: the work is raced INSIDE the branch bodies, since a `select!` body blocks the other
/// branches and a hung handler would outlive `exp`. Rejected: a task per frame (outlives the
/// session, unordered), a timeout on the revocation lookup alone (a blocked handler still holds it).
///
/// `is_revoked` is `None` without a revocation list: a session with a `jti` still ticks and each
/// tick counts as a failed recheck. The first recheck is one period out and late ones use `Delay`.
async fn serve_until_ended<S, F, Fut, H, HFut>(
    messages: &mut S,
    cutoff: SessionCutoff,
    is_revoked: Option<F>,
    mut on_binary: H,
) -> CloseReason
where
    S: Stream<Item = Result<Message, axum::Error>> + Unpin,
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<bool, ApiTokenRepositoryError>>,
    H: FnMut(axum::body::Bytes) -> HFut,
    HFut: Future<Output = ()>,
{
    let deadline = cutoff.deadline;
    let mut ended = cutoff.ended;
    let mut recheck = cutoff.jti.as_ref().map(|_| {
        let start = tokio::time::Instant::now() + WS_REVOCATION_RECHECK;
        let mut interval = tokio::time::interval_at(start, WS_REVOCATION_RECHECK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval
    });
    loop {
        tokio::select! {
            biased;
            () = until(deadline) => return CloseReason::Expired,
            end = end_signalled(&mut ended) => return CloseReason::of_end(end),
            () = next_tick(&mut recheck) => {
                if let Some(jti) = &cutoff.jti {
                    let lookup = recheck_revoked(jti, is_revoked.as_ref());
                    match cut_off_by(deadline, &mut ended, lookup).await {
                        Err(reason) => return reason,
                        Ok(true) => return CloseReason::Revoked,
                        Ok(false) => {}
                    }
                }
            }
            message = messages.next() => match message {
                Some(Ok(Message::Binary(data))) => {
                    if let Err(reason) = cut_off_by(deadline, &mut ended, on_binary(data)).await {
                        return reason;
                    }
                }
                Some(Ok(Message::Close(_))) | None => return CloseReason::Client,
                Some(Err(_)) => return CloseReason::Error,
                Some(Ok(_)) => {} // Ping/Pong are answered by axum; text frames are not supported
            },
        }
    }
}

/// Runs `work` unless the deadline passes or the node signals the end first; the error is the
/// reason and `work` was dropped. The deadline wins a tie (`biased`). A frame handler blocked on
/// a full channel must not hold a session the node already ended (stale, replaced). See
/// [`serve_until_ended`] for why the work is raced here rather than left to the outer `select!`.
async fn cut_off_by<T>(
    deadline: Option<tokio::time::Instant>,
    ended: &mut Option<watch::Receiver<Option<SessionEnd>>>,
    work: impl Future<Output = T>,
) -> Result<T, CloseReason> {
    tokio::select! {
        biased;
        () = until(deadline) => Err(CloseReason::Expired),
        end = end_signalled(ended) => Err(CloseReason::of_end(end)),
        output = work => Ok(output),
    }
}

/// Waits until `deadline`; never completes without one.
async fn until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Waits until the node signals the session to end; never completes without a signal source.
async fn end_signalled(ended: &mut Option<watch::Receiver<Option<SessionEnd>>>) -> SessionEnd {
    if let Some(receiver) = ended {
        if let Ok(signal) = receiver.wait_for(Option::is_some).await {
            if let Some(end) = *signal {
                return end;
            }
        }
    }
    std::future::pending().await
}

/// Waits for the next tick of `interval`; never completes without one.
async fn next_tick(interval: &mut Option<tokio::time::Interval>) {
    match interval {
        Some(interval) => {
            interval.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Asks the revocation list about `jti`: true only when it is revoked. A failed lookup or no
/// list at all keeps the session open and is counted: the upgrade checked the token, and one
/// database blip must not end every session of the node.
async fn recheck_revoked<F, Fut>(jti: &str, is_revoked: Option<&F>) -> bool
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<bool, ApiTokenRepositoryError>>,
{
    let Some(is_revoked) = is_revoked else {
        metrics::counter!("plexspaces_ws_revocation_recheck_errors_total").increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!("WS revocation recheck skipped: the node has no revocation list");
        }
        return false;
    };
    match is_revoked(jti.to_string()).await {
        Ok(revoked) => revoked,
        Err(error) => {
            metrics::counter!("plexspaces_ws_revocation_recheck_errors_total").increment(1);
            if tracing::enabled!(tracing::Level::WARN) {
                warn!(error = %error, "WS revocation recheck failed; the session stays open");
            }
            false
        }
    }
}

/// Ends the session `session_id` of `node_id`: unregisters the node from the NodeRegistry, then
/// removes the session from the WsRegistry (in that order, see [`ThinMembership`]) and cancels
/// its pending asks.
async fn close_session(
    state: &WsRouteState,
    membership: Option<ThinMembership>,
    node_id: &str,
    session_id: &str,
) {
    // Cancels asks addressed to this node id. The session still holds the id here (the reaper
    // and a replacement only signal it), so no successor exists whose asks this could cancel.
    state
        .pending_asks
        .cancel_for_node(node_id, "WS session closed")
        .await;
    if let Some(membership) = membership {
        membership.end().await;
    }
    state.ws_registry.unregister(node_id, session_id).await;
    let active_after_disconnect = state.ws_registry.session_count().await as f64;
    metrics::gauge!("plexspaces_ws_thin_nodes_active").set(active_after_disconnect);
}

/// Wait for the mandatory first NodeRegistration frame (with timeout).
///
/// Takes the raw `ws_sender` split half so that error frames can be flushed to the
/// client before the writer task is spawned. The writer task must not start until
/// this function returns — if it did, error frames sent during a failed handshake
/// would sit in the mpsc buffer and never be drained.
///
/// Returns `(node_id, node_role, registration, ack_request_id)` on success: the id the client
/// registered under (a fresh ULID when it sent none), the role (always thin), the canonical
/// registration, and the `request_id` of the handshake frame, which the caller echoes in the ack
/// once the session is registered. `Err(())` means an error frame was already sent.
async fn await_registration(
    ws_receiver: &mut futures::stream::SplitStream<WebSocket>,
    ws_sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    tenant_id: &str,
) -> Result<
    (
        String,
        plexspaces_proto::node::v1::NodeRole,
        plexspaces_proto::node::v1::NodeRegistration,
        String,
    ),
    (),
> {
    let frame = match read_handshake_frame(ws_receiver).await {
        Ok(f) => f,
        Err(HandshakeError::Failed(e)) => {
            send_ws_error(ws_sender, 9, &e).await;
            warn!(tenant_id = %tenant_id, error = %e, "WS handshake failed");
            return Err(());
        }
        Err(HandshakeError::TimedOut) => {
            send_ws_error(ws_sender, 4, "Handshake timeout").await;
            warn!(tenant_id = %tenant_id, "WS handshake timed out");
            return Err(());
        }
    };

    // Expect node_register payload
    let Some(ws_frame::Payload::NodeRegister(reg)) = frame.payload else {
        send_ws_error(ws_sender, 9, "First frame must be node_register").await;
        return Err(());
    };

    // The client only suggests a name; the node id is built for the verified tenant.
    // See docs/security.md, "Thin node registration".
    let client_id = if reg.node_id.is_empty() {
        Ulid::new().to_string()
    } else {
        reg.node_id
    };
    if let Err(error) = plexspaces_common::validate_node_client_id(&client_id) {
        warn!(tenant_id = %tenant_id, error = %error, "WS registration refused: invalid node_id");
        refuse_registration(
            ws_sender,
            frame.request_id,
            &format!("invalid node_id: {error}"),
        )
        .await;
        return Err(());
    }
    let node_id = plexspaces_common::thin_node_id(tenant_id, &client_id);

    // /ws is for thin clients only (full nodes use gRPC), so the role is Thin whatever the
    // client declared.
    let node_role = plexspaces_proto::node::v1::NodeRole::NodeRoleThin;

    let registration = thin_registration(&node_id, reg.capabilities);

    // Return the ack request_id without sending — caller must register in WsRegistry first,
    // then send the ack so the client only proceeds after the server state is consistent.
    Ok((node_id, node_role, registration, frame.request_id))
}

/// Answers a handshake the node refuses with a failed `WsNodeRegisterAck` that echoes the
/// handshake `request_id`, then closes the socket (1008, policy violation). The writer task is
/// not running yet, so the frames go out directly.
async fn refuse_registration(
    ws_sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    request_id: String,
    error_message: &str,
) {
    let ack = WsFrame {
        request_id,
        payload: Some(ws_frame::Payload::NodeRegisterAck(WsNodeRegisterAck {
            success: false,
            assigned_node_id: String::new(),
            error_message: error_message.to_string(),
        })),
    };
    let _ = ws_sender
        .send(Message::Binary(ack.encode_to_vec().into()))
        .await;
    let frame = CloseFrame {
        code: close_code::POLICY,
        reason: "registration refused".into(),
    };
    let _ = ws_sender.send(Message::Close(Some(frame))).await;
}

/// The registration of the thin node `node_id`: the address is always synthesized (it is never
/// dialed) and the client's capabilities are kept without `cluster`, which would choose the
/// namespace the row is stored under.
fn thin_registration(
    node_id: &str,
    mut capabilities: std::collections::HashMap<String, String>,
) -> plexspaces_proto::node::v1::NodeRegistration {
    capabilities.remove("cluster");
    plexspaces_proto::node::v1::NodeRegistration {
        node_id: node_id.to_string(),
        node_address: plexspaces_common::thin_node_address(node_id),
        node_role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32,
        capabilities,
        ..Default::default()
    }
}

/// Why no handshake frame could be read.
enum HandshakeError {
    /// The socket closed, errored or sent an undecodable frame.
    Failed(String),
    /// No binary frame arrived within `HANDSHAKE_TIMEOUT`.
    TimedOut,
}

/// The first binary frame of the socket; non-binary frames are skipped.
async fn read_handshake_frame(
    ws_receiver: &mut futures::stream::SplitStream<WebSocket>,
) -> Result<WsFrame, HandshakeError> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        loop {
            match ws_receiver.next().await {
                Some(Ok(Message::Binary(data))) => {
                    return WsFrame::decode(data.as_ref()).map_err(|e| format!("Decode: {}", e));
                }
                Some(Ok(Message::Close(_))) => {
                    return Err("Client closed before handshake".to_string());
                }
                Some(Err(e)) => return Err(format!("Socket error: {}", e)),
                None => return Err("Socket closed".to_string()),
                Some(Ok(Message::Text(_) | Message::Ping(_) | Message::Pong(_))) => {}
            }
        }
    })
    .await
    .map_err(|_elapsed| HandshakeError::TimedOut)?
    .map_err(HandshakeError::Failed)
}

/// Sends an error frame directly on the socket (the writer task is not running yet).
/// `request_id` is fresh for pre-registration errors (no request to correlate against).
async fn send_ws_error(
    ws_sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    code: u32,
    message: &str,
) {
    let frame = WsFrame {
        request_id: ulid::Ulid::new().to_string(),
        payload: Some(ws_frame::Payload::Error(WsError {
            request_id: ulid::Ulid::new().to_string(),
            code,
            message: message.to_string(),
        })),
    };
    let bytes = frame.encode_to_vec();
    let _ = ws_sender.send(Message::Binary(bytes.into())).await;
}

/// Dispatch a decoded `WsFrame` to the appropriate handler.
async fn dispatch_frame(frame: WsFrame, session: &FrameSession<'_>, state: &WsRouteState) {
    let request_id = frame.request_id.clone();
    let node_id = session.node_id;
    match frame.payload {
        Some(ws_frame::Payload::Tell(req)) => {
            handle_tell(request_id, req, session, state).await;
        }
        Some(ws_frame::Payload::Ask(req)) => {
            handle_ask(request_id, req, session, state).await;
        }
        Some(ws_frame::Payload::AskResponse(resp)) => {
            // Response from a remote node to an outbound ask
            state.pending_asks.resolve(node_id, &request_id, resp).await;
        }
        Some(ws_frame::Payload::Heartbeat(_hb)) => {
            handle_heartbeat(request_id, session, state).await;
        }
        Some(ws_frame::Payload::NodePing(req)) => {
            handle_node_ping(request_id, req.sequence_number, session, state).await;
        }
        Some(ws_frame::Payload::MetricsRequest(_)) => {
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!(node_id, "WS metrics request ignored (not yet implemented)");
            }
        }
        Some(ws_frame::Payload::NodeRegister(_)) => {
            warn!(node_id, "WS duplicate node_register frame ignored");
        }
        None
        | Some(ws_frame::Payload::Error(_))
        | Some(ws_frame::Payload::NodeRegisterAck(_))
        | Some(ws_frame::Payload::TellResponse(_))
        | Some(ws_frame::Payload::HeartbeatAck(_))
        | Some(ws_frame::Payload::NodePingResponse(_))
        | Some(ws_frame::Payload::MetricsResponse(_)) => {
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!(node_id, "WS server-to-client or unknown frame ignored");
            }
        }
    }
}

/// Queues `frame` for the session writer without waiting. The frame is dropped when the
/// channel is full: the client is backed up, and heartbeat acks and pongs are advisory (the
/// client retries on its next interval). `what` names the frame in the debug log.
fn try_send_logged(tx: &mpsc::Sender<Vec<u8>>, frame: WsFrame, what: &str, node_id: &str) {
    if tx.try_send(frame.encode_to_vec()).is_err() && tracing::enabled!(tracing::Level::DEBUG) {
        debug!(node_id, what, "WS frame dropped: channel full");
    }
}

/// Acks a heartbeat and forwards it to the NodeRegistry so SWIM treats the thin node as alive
/// while connected.
async fn handle_heartbeat(request_id: String, session: &FrameSession<'_>, state: &WsRouteState) {
    let FrameSession {
        node_id,
        session_id,
        tenant_id,
        tx,
        ..
    } = *session;
    // A session that no longer holds the id neither acks nor refreshes the successor's row.
    if !state
        .ws_registry
        .update_heartbeat(node_id, session_id)
        .await
    {
        return;
    }
    let ack = WsFrame {
        request_id,
        payload: Some(ws_frame::Payload::HeartbeatAck(
            plexspaces_proto::node::v1::SendHeartbeatResponse {
                request_id: ulid::Ulid::new().to_string(),
                acknowledged: true,
                server_time: None,
            },
        )),
    };
    try_send_logged(tx, ack, "heartbeat ack", node_id);
    if let Some(ref nr) = state.node_registry {
        // tenant-source: the session's tenant, fixed at the upgrade (see `handle_ws_connection`;
        // with authentication off it came from the upgrade request's tenant header or is the
        // no-auth tenant). A node registration belongs to a tenant, not to a namespace.
        let ctx = RequestContext::new_without_auth(tenant_id.to_string(), String::new());
        if let Err(e) = nr.send_heartbeat(&ctx, node_id, None).await {
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!(node_id, error = %e, "WS heartbeat to NodeRegistry failed");
            }
        }
    }
}

/// Answers a node ping with the node's resource hints. Best-effort: a full channel drops the
/// pong.
async fn handle_node_ping(
    request_id: String,
    sequence_number: u64,
    session: &FrameSession<'_>,
    state: &WsRouteState,
) {
    let FrameSession { node_id, tx, .. } = *session;
    let pong = WsFrame {
        request_id,
        payload: Some(ws_frame::Payload::NodePingResponse(
            plexspaces_proto::node::v1::PingResponse {
                node_id: node_id.to_string(),
                sequence_number,
                resources: resource_hints(state).await,
                ..Default::default()
            },
        )),
    };
    try_send_logged(tx, pong, "node-ping pong", node_id);
}

/// The node's resource hints from the shared cache (2 s TTL).
///
/// A fresh entry costs a short RwLock read. A stale one is refreshed with a `spawn_blocking`
/// (sysinfo blocks on OS APIs): at most one refresh per TTL per ping that observes staleness;
/// concurrent stale readers may each refresh. The refresh result is written back whether or not
/// it succeeded; concurrent refreshes write equivalent data, so the last write wins harmlessly.
async fn resource_hints(
    state: &WsRouteState,
) -> Option<plexspaces_proto::node::v1::NodeResourceHints> {
    {
        let guard = state.sysinfo_cache.read().await;
        if !guard.is_stale() {
            if let Some(hints) = guard.hints.clone() {
                return Some(hints);
            }
        }
    }
    let fresh =
        tokio::task::spawn_blocking(plexspaces_services::node_service::local_resource_hints)
            .await
            .ok();
    let mut guard = state.sysinfo_cache.write().await;
    guard.hints = fresh.clone();
    guard.refreshed_at = Instant::now();
    fresh
}

/// Handle a tell frame — fire-and-forget actor message.
async fn handle_tell(
    request_id: String,
    req: plexspaces_proto::actor::v1::SendMessageRequest,
    session: &FrameSession<'_>,
    state: &WsRouteState,
) {
    use plexspaces_proto::actor::v1::actor_service_server::ActorService as ActorServiceTrait;

    let FrameSession {
        tenant_id,
        tx,
        identity,
        ..
    } = *session;
    let namespace = req.namespace.clone();
    let actor_type = req.actor_type.clone();
    // A scope that is not a valid header value fails the tell (it is never sent unscoped).
    let result = match scoped_grpc_request(
        req,
        tenant_id,
        Some(&namespace),
        identity,
        !state.auth_disabled,
    ) {
        Ok(grpc_req) => ActorServiceTrait::send_message(&*state.actor_service, grpc_req).await,
        Err(status) => Err(status),
    };

    match result {
        Ok(_) => {
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!(
                    "WS tell dispatched: actor_type={}, request_id={}",
                    actor_type, request_id
                );
            }
        }
        Err(status) => {
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!(
                    "WS tell failed: actor_type={}, status={}",
                    actor_type,
                    status.message()
                );
            }
            let _ = send_error(tx, &request_id, status.code() as u32, status.message()).await;
        }
    }
}

/// Handle an ask frame — request-reply actor message, send response back.
async fn handle_ask(
    request_id: String,
    req: plexspaces_proto::actor::v1::AskReplyRequest,
    session: &FrameSession<'_>,
    state: &WsRouteState,
) {
    use plexspaces_proto::actor::v1::actor_service_server::ActorService as ActorServiceTrait;

    let FrameSession {
        tenant_id,
        tx,
        identity,
        ..
    } = *session;
    let namespace = req.namespace.clone();
    let actor_type = req.actor_type.clone();

    // A scope that is not a valid header value fails the ask (it is never sent unscoped).
    let result = match scoped_grpc_request(
        req,
        tenant_id,
        Some(&namespace),
        identity,
        !state.auth_disabled,
    ) {
        Ok(grpc_req) => ActorServiceTrait::ask_reply(&*state.actor_service, grpc_req)
            .await
            .map(tonic::Response::into_inner),
        Err(status) => Err(status),
    };
    if let Err(status) = &result {
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                "WS ask failed: actor_type={}, status={}",
                actor_type,
                status.message()
            );
        }
    }
    // Awaiting send, unlike heartbeat acks and pongs: an ask reply must not be dropped.
    let _ = tx
        .send(ask_response_frame(request_id, result).encode_to_vec())
        .await;
}

/// The frame answering an ask: the reply, or an unsuccessful reply carrying the status message.
/// Either way it carries the WS-layer `request_id` (the gRPC layer may set its own).
fn ask_response_frame(
    request_id: String,
    result: Result<plexspaces_proto::actor::v1::AskReplyResponse, tonic::Status>,
) -> WsFrame {
    let response = match result {
        Ok(mut resp) => {
            resp.request_id = request_id.clone();
            resp
        }
        Err(status) => plexspaces_proto::actor::v1::AskReplyResponse {
            request_id: request_id.clone(),
            success: false,
            error_message: status.message().to_string(),
            ..Default::default()
        },
    };
    WsFrame {
        request_id,
        payload: Some(ws_frame::Payload::AskResponse(response)),
    }
}

/// Send an error frame to the client.
/// `request_id` echoes the frame that triggered the error so clients can correlate
/// it to an in-flight ask/tell on a multiplexed connection.
async fn send_error(
    tx: &mpsc::Sender<Vec<u8>>,
    request_id: &str,
    code: u32,
    message: &str,
) -> Result<(), ()> {
    let frame = WsFrame {
        request_id: request_id.to_string(),
        payload: Some(ws_frame::Payload::Error(WsError {
            request_id: request_id.to_string(),
            code,
            message: message.to_string(),
        })),
    };
    tx.send(frame.encode_to_vec()).await.map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::Instant;
    use tokio_stream::wrappers::ReceiverStream;

    const RECHECK_ERRORS: &str = "plexspaces_ws_revocation_recheck_errors_total";

    type Lookup = std::future::Ready<Result<bool, ApiTokenRepositoryError>>;
    type LookupFn = fn(String) -> Lookup;

    /// A message stream the test feeds by hand; it stays open while the sender is alive.
    fn feed() -> (
        mpsc::Sender<Result<Message, axum::Error>>,
        ReceiverStream<Result<Message, axum::Error>>,
    ) {
        let (sender, receiver) = mpsc::channel(8);
        (sender, ReceiverStream::new(receiver))
    }

    fn cutoff(exp_in: Option<Duration>, jti: Option<&str>) -> SessionCutoff {
        SessionCutoff {
            deadline: exp_in.map(|exp_in| Instant::now() + exp_in),
            jti: jti.map(str::to_string),
            ended: None,
        }
    }

    /// Runs the session loop with no frame handling; returns how it ended and after how long.
    async fn run<F, Fut>(cutoff: SessionCutoff, is_revoked: Option<F>) -> (CloseReason, Duration)
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<bool, ApiTokenRepositoryError>>,
    {
        let (_keep_open, mut messages) = feed();
        let start = Instant::now();
        let reason = serve_until_ended(&mut messages, cutoff, is_revoked, |_| async {}).await;
        (reason, start.elapsed())
    }

    /// A lookup that answers `answers` in order (the last answer repeats) and counts its calls.
    fn lookup(
        answers: Vec<Result<bool, &'static str>>,
        calls: Arc<AtomicUsize>,
    ) -> impl Fn(String) -> Lookup {
        move |_jti| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let answer = answers[call.min(answers.len() - 1)];
            std::future::ready(answer.map_err(|e| ApiTokenRepositoryError::Database(e.into())))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_session_ends_at_exp_with_reason_expired() {
        let (reason, elapsed) = run(
            cutoff(Some(Duration::from_secs(30)), None),
            None::<LookupFn>,
        )
        .await;

        assert_eq!(reason, CloseReason::Expired);
        assert_eq!(elapsed, Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn an_already_expired_token_ends_the_session_at_once_without_handling_a_frame() {
        let (sender, mut messages) = feed();
        sender
            .send(Ok(Message::Binary(vec![1].into())))
            .await
            .unwrap();
        let handled = AtomicUsize::new(0);
        let start = Instant::now();

        let reason = serve_until_ended(
            &mut messages,
            cutoff(Some(Duration::ZERO), None),
            None::<LookupFn>,
            |_| async {
                handled.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;

        assert_eq!(reason, CloseReason::Expired);
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(handled.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_revoked_token_ends_the_session_at_the_next_recheck() {
        let calls = Arc::new(AtomicUsize::new(0));
        let check = lookup(vec![Ok(false), Ok(true)], calls.clone());

        let (reason, elapsed) = run(
            cutoff(Some(Duration::from_secs(3600)), Some("jti-1")),
            Some(check),
        )
        .await;

        assert_eq!(reason, CloseReason::Revoked);
        assert_eq!(elapsed, 2 * WS_REVOCATION_RECHECK);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_recheck_comes_one_interval_after_the_upgrade() {
        let calls = Arc::new(AtomicUsize::new(0));
        let check = lookup(vec![Ok(true)], calls.clone());

        let (reason, elapsed) = run(
            cutoff(Some(Duration::from_secs(3600)), Some("jti-1")),
            Some(check),
        )
        .await;

        assert_eq!(
            (reason, elapsed),
            (CloseReason::Revoked, WS_REVOCATION_RECHECK)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_recheck_keeps_the_session_and_is_counted() {
        let totals = plexspaces_actor::test_metrics::counter_totals_async_paused(async {
            let calls = Arc::new(AtomicUsize::new(0));
            let check = lookup(vec![Err("db down")], calls.clone());

            let (reason, elapsed) = run(
                cutoff(Some(Duration::from_secs(150)), Some("jti-1")),
                Some(check),
            )
            .await;

            // Ticks at 60 s and 120 s failed; the session lived until its exp.
            assert_eq!(reason, CloseReason::Expired);
            assert_eq!(elapsed, Duration::from_secs(150));
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        });

        let counted: u64 = totals
            .iter()
            .filter(|((name, _), _)| name == RECHECK_ERRORS)
            .map(|(_, count)| count)
            .sum();
        assert_eq!(counted, 2);
    }

    #[test]
    fn a_node_without_a_revocation_list_keeps_the_session_and_counts_each_missed_recheck() {
        let totals = plexspaces_actor::test_metrics::counter_totals_async_paused(async {
            let (reason, elapsed) = run(
                cutoff(Some(Duration::from_secs(150)), Some("jti-1")),
                None::<LookupFn>,
            )
            .await;

            assert_eq!(reason, CloseReason::Expired);
            assert_eq!(elapsed, Duration::from_secs(150));
        });

        let counted: u64 = totals
            .iter()
            .filter(|((name, _), _)| name == RECHECK_ERRORS)
            .map(|(_, count)| count)
            .sum();
        assert_eq!(counted, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_without_a_jti_is_never_rechecked() {
        let calls = Arc::new(AtomicUsize::new(0));
        let check = lookup(vec![Ok(true)], calls.clone());

        let (reason, elapsed) =
            run(cutoff(Some(Duration::from_secs(300)), None), Some(check)).await;

        assert_eq!(
            (reason, elapsed),
            (CloseReason::Expired, Duration::from_secs(300))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn with_authentication_off_the_session_has_no_cutoff() {
        let (sender, mut messages) = feed();
        let mut session = Box::pin(serve_until_ended(
            &mut messages,
            cutoff(None, None),
            None::<LookupFn>,
            |_| async {},
        ));

        // A virtual day passes without the session ending.
        tokio::time::advance(Duration::from_secs(24 * 3600)).await;
        assert!(
            futures::FutureExt::now_or_never(&mut session).is_none(),
            "the session ended"
        );
        sender.send(Ok(Message::Close(None))).await.unwrap();

        assert_eq!(session.await, CloseReason::Client);
    }

    #[tokio::test(start_paused = true)]
    async fn binary_frames_reach_the_handler_and_a_client_close_ends_the_session() {
        let (sender, mut messages) = feed();
        sender
            .send(Ok(Message::Binary(vec![7].into())))
            .await
            .unwrap();
        sender.send(Ok(Message::Ping(vec![].into()))).await.unwrap();
        sender
            .send(Ok(Message::Binary(vec![8, 9].into())))
            .await
            .unwrap();
        sender.send(Ok(Message::Close(None))).await.unwrap();
        let mut seen = Vec::new();

        let reason = serve_until_ended(
            &mut messages,
            cutoff(Some(Duration::from_secs(60)), None),
            None::<LookupFn>,
            |data| {
                seen.push(data);
                async {}
            },
        )
        .await;

        assert_eq!(reason, CloseReason::Client);
        assert_eq!(seen, vec![vec![7], vec![8, 9]]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_socket_error_ends_the_session_with_reason_error() {
        let (sender, mut messages) = feed();
        sender.send(Err(axum::Error::new("reset"))).await.unwrap();

        let reason = serve_until_ended(
            &mut messages,
            cutoff(None, None),
            None::<LookupFn>,
            |_| async {},
        )
        .await;

        assert_eq!(reason, CloseReason::Error);
    }

    #[tokio::test(start_paused = true)]
    async fn a_frame_handler_that_never_completes_is_cut_off_at_exp() {
        let (sender, mut messages) = feed();
        sender
            .send(Ok(Message::Binary(vec![1].into())))
            .await
            .unwrap();
        let start = Instant::now();

        let reason = serve_until_ended(
            &mut messages,
            cutoff(Some(Duration::from_secs(30)), None),
            None::<LookupFn>,
            |_| std::future::pending::<()>(),
        )
        .await;

        assert_eq!(reason, CloseReason::Expired);
        assert_eq!(start.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn a_revocation_lookup_that_never_completes_is_cut_off_at_exp() {
        let never = |_jti: String| std::future::pending::<Result<bool, ApiTokenRepositoryError>>();

        let (reason, elapsed) = run(
            cutoff(Some(Duration::from_secs(90)), Some("jti-1")),
            Some(never),
        )
        .await;

        // The lookup started at 60 s and was still pending at exp.
        assert_eq!(reason, CloseReason::Expired);
        assert_eq!(elapsed, Duration::from_secs(90));
    }

    #[test]
    fn every_session_ending_is_counted_under_its_reason() {
        let totals = plexspaces_actor::test_metrics::counter_totals_async(async {
            for reason in [
                CloseReason::Expired,
                CloseReason::Expired,
                CloseReason::Revoked,
                CloseReason::Client,
                CloseReason::Error,
            ] {
                record_session_closed("node-1", reason);
            }
        });

        let closed = |label| {
            plexspaces_actor::test_metrics::counter_sum(
                &totals,
                "plexspaces_ws_sessions_closed_total",
                "reason",
                label,
            )
        };
        assert_eq!(
            [
                closed("expired"),
                closed("revoked"),
                closed("client"),
                closed("error")
            ],
            [2, 1, 1, 1]
        );
    }

    /// A sink that records what the writer sends it.
    fn recording_sink() -> (
        impl futures::Sink<Message, Error = std::convert::Infallible> + Unpin + Send + 'static,
        mpsc::UnboundedReceiver<Message>,
    ) {
        let (recorded, received) = mpsc::unbounded_channel();
        let sink = futures::sink::unfold(recorded, |recorded, message: Message| async move {
            recorded.send(message).ok();
            Ok::<_, std::convert::Infallible>(recorded)
        });
        (Box::pin(sink), received)
    }

    /// Everything a finished writer sent to its sink, in order.
    fn sent(mut received: mpsc::UnboundedReceiver<Message>) -> Vec<Message> {
        let mut messages = Vec::new();
        while let Ok(message) = received.try_recv() {
            messages.push(message);
        }
        messages
    }

    fn expired_close() -> CloseFrame {
        CloseReason::Expired
            .close_frame()
            .expect("expired sends a close frame")
    }

    #[tokio::test(start_paused = true)]
    async fn the_writer_sends_queued_frames_in_order_until_its_queue_closes() {
        let (sink, received) = recording_sink();
        let (tx, rx) = mpsc::channel(4);
        let (_close_tx, close_rx) = oneshot::channel();
        tx.send(vec![1]).await.unwrap();
        tx.send(vec![2]).await.unwrap();
        drop(tx);

        spawn_writer(sink, rx, close_rx).await.unwrap();

        assert_eq!(
            sent(received),
            vec![
                Message::Binary(vec![1].into()),
                Message::Binary(vec![2].into())
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_close_frame_is_delivered_and_the_flush_wait_ends_when_the_writer_does() {
        let (sink, received) = recording_sink();
        let (_tx, rx) = mpsc::channel(4);
        let (close_tx, close_rx) = oneshot::channel();
        let mut writer = spawn_writer(sink, rx, close_rx);
        let start = Instant::now();

        deliver_close(close_tx, expired_close(), &mut writer).await;

        assert!(writer.is_finished());
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(sent(received), vec![Message::Close(Some(expired_close()))]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_close_frame_goes_out_ahead_of_frames_still_queued() {
        let (sink, received) = recording_sink();
        let (tx, rx) = mpsc::channel(4);
        let (close_tx, close_rx) = oneshot::channel();
        tx.send(vec![1]).await.unwrap();
        tx.send(vec![2]).await.unwrap();
        assert!(close_tx.send(expired_close()).is_ok());

        spawn_writer(sink, rx, close_rx).await.unwrap();

        assert_eq!(sent(received), vec![Message::Close(Some(expired_close()))]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_writer_that_already_ended_gets_no_close_frame_and_is_not_waited_for() {
        let failing = futures::sink::unfold((), |(), _message: Message| async move {
            Err::<(), _>(axum::Error::new("closed"))
        });
        let (tx, rx) = mpsc::channel(4);
        let (close_tx, close_rx) = oneshot::channel();
        tx.send(vec![1]).await.unwrap();
        let mut writer = spawn_writer(Box::pin(failing), rx, close_rx);
        (&mut writer).await.unwrap();
        let start = Instant::now();

        // The writer ended on the failed send and dropped its receiver, so the send fails; the
        // finished handle would panic if it were polled again.
        deliver_close(close_tx, expired_close(), &mut writer).await;

        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_sink_is_given_the_flush_timeout_and_no_longer() {
        let stuck = futures::sink::unfold((), |(), _message: Message| async move {
            std::future::pending::<()>().await;
            Ok::<_, std::convert::Infallible>(())
        });
        let (_tx, rx) = mpsc::channel(4);
        let (close_tx, close_rx) = oneshot::channel();
        let mut writer = spawn_writer(Box::pin(stuck), rx, close_rx);
        let start = Instant::now();

        deliver_close(close_tx, expired_close(), &mut writer).await;

        assert_eq!(start.elapsed(), CLOSE_FLUSH_TIMEOUT);
        assert!(!writer.is_finished());
        writer.abort();
    }

    fn claims(exp: i64, jti: Option<&str>) -> JwtClaims {
        JwtClaims {
            exp,
            jti: jti.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn the_deadline_is_the_upgrade_instant_plus_the_time_remaining_to_exp_on_the_node_clock() {
        let now_ms = 1_700_000_000_000;
        let now = Instant::now();
        let token = claims(1_700_000_100, Some("jti-1"));

        let built = SessionCutoff::of(false, Some(&token), now_ms, now);

        assert_eq!(built.deadline, Some(now + Duration::from_secs(100)));
        assert_eq!(built.jti.as_deref(), Some("jti-1"));
    }

    #[test]
    fn an_exp_in_the_past_gives_a_deadline_of_now() {
        let now = Instant::now();
        let built = SessionCutoff::of(
            false,
            Some(&claims(1_699_999_000, None)),
            1_700_000_000_000,
            now,
        );

        assert_eq!(built.deadline, Some(now));
    }

    #[test]
    fn a_huge_exp_is_capped_so_the_timer_cannot_overflow() {
        let now = Instant::now();
        let built = SessionCutoff::of(false, Some(&claims(i64::MAX, None)), 1_700_000_000_000, now);

        assert_eq!(built.deadline, Some(now + MAX_TIME_TO_EXPIRY));
    }

    #[test]
    fn with_authentication_off_there_is_no_cutoff_even_with_claims() {
        let now = Instant::now();
        let built = SessionCutoff::of(
            true,
            Some(&claims(1, Some("jti-1"))),
            1_700_000_000_000,
            now,
        );
        let without_claims = SessionCutoff::of(false, None, 1_700_000_000_000, now);

        assert_eq!((built.deadline, built.jti), (None, None));
        assert_eq!((without_claims.deadline, without_claims.jti), (None, None));
    }

    #[test]
    fn only_the_endings_the_node_causes_send_a_policy_close_frame() {
        for (reason, label, text) in [
            (CloseReason::Expired, "expired", Some("token expired")),
            (CloseReason::Revoked, "revoked", Some("token revoked")),
            (CloseReason::Client, "client", None),
            (CloseReason::Error, "error", None),
        ] {
            assert_eq!(reason.label(), label);
            let frame = reason.close_frame();
            assert_eq!(frame.as_ref().map(|f| f.code), text.map(|_| 1008));
            assert_eq!(frame.as_ref().map(|f| f.reason.as_ref()), text);
        }
    }

    #[test]
    fn a_thin_registration_has_a_synthesized_address_and_no_cluster() {
        let capabilities = std::collections::HashMap::from([
            ("cluster".to_string(), "east".to_string()),
            ("lang".to_string(), "go".to_string()),
        ]);

        let registration = thin_registration("thin:acme:c1", capabilities);

        assert_eq!(registration.node_id, "thin:acme:c1");
        assert_eq!(registration.node_address, "ws://thin:acme:c1");
        assert_eq!(
            registration.node_role,
            plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32
        );
        assert_eq!(registration.capabilities.len(), 1);
        assert_eq!(
            registration.capabilities.get("lang").map(String::as_str),
            Some("go")
        );
    }

    #[test]
    fn ask_response_frame_carries_the_ws_request_id_for_replies_and_failures() {
        use plexspaces_proto::actor::v1::AskReplyResponse;

        let reply = AskReplyResponse {
            request_id: "grpc-id".into(),
            success: true,
            ..Default::default()
        };
        let failure = tonic::Status::not_found("no such actor");
        for (result, success, error_message) in [
            (Ok(reply), true, ""),
            (Err(failure), false, "no such actor"),
        ] {
            let frame = ask_response_frame("ws-id".into(), result);
            assert_eq!(frame.request_id, "ws-id");
            let Some(ws_frame::Payload::AskResponse(resp)) = frame.payload else {
                panic!("expected an ask response payload");
            };
            assert_eq!(resp.request_id, "ws-id");
            assert_eq!(resp.success, success);
            assert_eq!(resp.error_message, error_message);
        }
    }

    #[test]
    fn upgrade_tenant_id_with_auth_disabled_uses_header() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-tenant-id", "my-tenant".parse().unwrap());

        assert_eq!(
            upgrade_tenant_id(true, None, &headers).unwrap(),
            "my-tenant"
        );
    }

    #[test]
    fn upgrade_tenant_id_with_auth_disabled_no_header_returns_empty() {
        let headers = axum::http::HeaderMap::new();

        assert_eq!(upgrade_tenant_id(true, None, &headers).unwrap(), "");
    }

    #[test]
    fn upgrade_tenant_id_with_auth_disabled_refuses_an_invalid_header_value() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-tenant-id",
            axum::http::HeaderValue::from_bytes(b"caf\xe9").unwrap(),
        );

        let (status, _) = upgrade_tenant_id(true, None, &headers).unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn upgrade_tenant_id_with_auth_disabled_refuses_a_header_that_is_not_a_valid_tenant_name() {
        for bad in ["a:b", "a@b", "a b", "..", "system", &"a".repeat(129)] {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("x-tenant-id", bad.parse().unwrap());

            let (status, _) = upgrade_tenant_id(true, None, &headers).unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-tenant-id", "".parse().unwrap());
        assert_eq!(upgrade_tenant_id(true, None, &headers).unwrap(), "");
    }

    #[test]
    fn upgrade_tenant_id_with_auth_enabled_and_no_claims_is_unauthorized() {
        let headers = axum::http::HeaderMap::new();

        let (status, _) = upgrade_tenant_id(false, None, &headers).unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn upgrade_tenant_id_with_verified_claims_is_the_claims_tenant() {
        let claims = JwtClaims {
            sub: "user-1".to_string(),
            exp: 0,
            iat: 0,
            iss: "test".to_string(),
            aud: vec![],
            tenant_id: "tenant-1".to_string(),
            roles: vec![],
            groups: vec![],
            is_admin: false,
            ..Default::default()
        };
        // The header of an authenticated caller is ignored: the tenant is the verified one.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-tenant-id", "victim".parse().unwrap());

        assert_eq!(
            upgrade_tenant_id(false, Some(claims), &headers).unwrap(),
            "tenant-1"
        );
    }

    const BRIDGE_NODE: &str = "bridge-node";
    const DENIED: &str = plexspaces_common::NAMESPACE_NOT_ALLOWED_MESSAGE;

    /// The WS route state over an ActorService with authentication on (frozen as the node does
    /// at start), and the receiver of the session `BRIDGE_NODE`, which gets every answer.
    async fn bridge_state() -> (WsRouteState, mpsc::Receiver<Vec<u8>>) {
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(false).unwrap();
        locator
            .register_actor_registry(Arc::new(plexspaces_actor::ActorRegistry::new(
                "node-1".to_string(),
                plexspaces_actor::in_memory_object_registry().await,
                Arc::new(plexspaces_actor::NoMetricScopes),
            )))
            .await;
        let actor_service = Arc::new(ActorServiceImpl::new(locator.clone(), "node-1".to_string()));
        let ws_registry = Arc::new(WsRegistry::new());
        let (sender, receiver) = mpsc::channel(8);
        let bridge = WsSession {
            user_id: None,
            lifecycle: Default::default(),
            node_id: BRIDGE_NODE.to_string(),
            session_id: "bridge-session".to_string(),
            sender,
            role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin,
            tenant_id: "t1".to_string(),
            connected_at: std::time::Instant::now(),
            last_heartbeat: std::time::Instant::now(),
        };
        assert_eq!(
            ws_registry
                .register_or_replace(bridge, Duration::ZERO)
                .await,
            Registration::Registered
        );
        let state = WsRouteState {
            actor_service,
            ws_registry,
            pending_asks: Arc::new(WsPendingAsks::new()),
            service_locator: locator,
            node_registry: None,
            auth_disabled: false,
            jwt_key_pair: None,
            sysinfo_cache: Arc::new(tokio::sync::RwLock::new(CachedSysinfo::new())),
            token_repo: None,
            clock: Arc::new(plexspaces_common::SystemClock),
            cors_allowed_origins: Arc::default(),
            served_hosts: Arc::default(),
            loopback_bind: false,
        };
        (state, receiver)
    }

    /// The verified claims of a user of tenant `t1` holding `namespaces`.
    fn holding(namespaces: &[&str]) -> JwtClaims {
        JwtClaims {
            sub: "user-1".to_string(),
            tenant_id: "t1".to_string(),
            namespaces: namespaces.iter().map(|ns| ns.to_string()).collect(),
            ..Default::default()
        }
    }

    /// Sends the `payload` frame through the dispatcher a session uses for its decoded frames,
    /// as a session holding `claims`, and returns the frame it answered with.
    async fn answer_to(payload: ws_frame::Payload, claims: &JwtClaims) -> ws_frame::Payload {
        let (state, mut answers) = bridge_state().await;
        let frame = WsFrame {
            request_id: "r-1".to_string(),
            payload: Some(payload),
        };
        let identity = identity_of(Some(claims));

        let (tx, _) = state.ws_registry.get_route(BRIDGE_NODE).await.unwrap();
        let session = FrameSession {
            node_id: BRIDGE_NODE,
            session_id: "bridge-session",
            tenant_id: &claims.tenant_id,
            tx: &tx,
            identity: &identity,
        };

        dispatch_frame(frame, &session, &state).await;

        let bytes = answers.recv().await.expect("the session was answered");
        WsFrame::decode(&bytes[..])
            .unwrap()
            .payload
            .expect("a payload")
    }

    fn tell(namespace: &str) -> ws_frame::Payload {
        ws_frame::Payload::Tell(plexspaces_proto::actor::v1::SendMessageRequest {
            namespace: namespace.to_string(),
            actor_type: "worker".to_string(),
            http_method: "POST".to_string(),
            ..Default::default()
        })
    }

    fn ask(namespace: &str) -> ws_frame::Payload {
        ws_frame::Payload::Ask(plexspaces_proto::actor::v1::AskReplyRequest {
            namespace: namespace.to_string(),
            actor_type: "worker".to_string(),
            ..Default::default()
        })
    }

    /// The error a refused or failed tell/ask carries: `(grpc code, message)`.
    fn failure_of(answer: ws_frame::Payload) -> (u32, String) {
        match answer {
            ws_frame::Payload::Error(error) => (error.code, error.message),
            ws_frame::Payload::AskResponse(reply) => {
                assert!(!reply.success);
                (u32::MAX, reply.error_message)
            }
            other => panic!("unexpected answer {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_restricted_token_cannot_tell_or_ask_outside_its_grant_through_the_bridge() {
        let restricted = holding(&["ns-a"]);
        let denied_code = tonic::Code::PermissionDenied as u32;

        for namespace in ["ns-b", ""] {
            let told = failure_of(answer_to(tell(namespace), &restricted).await);
            assert_eq!(
                told,
                (denied_code, DENIED.to_string()),
                "tell in {namespace:?}"
            );
            // An ask answers with an unsuccessful reply carrying the status message.
            let asked = failure_of(answer_to(ask(namespace), &restricted).await);
            assert_eq!(
                asked,
                (u32::MAX, DENIED.to_string()),
                "ask in {namespace:?}"
            );
        }
        // A token without any grant reaches no named namespace.
        let none = holding(&[]);
        assert_eq!(
            failure_of(answer_to(ask("ns-a"), &none).await),
            (u32::MAX, DENIED.to_string())
        );
    }

    /// A NodeRegistry whose register call can hang and whose unregister call waits for `release`.
    struct GatedRegistry {
        block_register: bool,
        /// The register call answers an error.
        fail_register: bool,
        register_entered: Arc<tokio::sync::Notify>,
        unregister_entered: Arc<tokio::sync::Notify>,
        release_unregister: Arc<tokio::sync::Notify>,
        held_while_registering: Arc<()>,
    }

    impl GatedRegistry {
        fn new(block_register: bool) -> Arc<Self> {
            Arc::new(Self {
                block_register,
                fail_register: false,
                register_entered: Arc::default(),
                unregister_entered: Arc::default(),
                release_unregister: Arc::default(),
                held_while_registering: Arc::new(()),
            })
        }

        /// A registry whose register call fails at once.
        fn refusing_register() -> Arc<Self> {
            Arc::new(Self {
                block_register: false,
                fail_register: true,
                register_entered: Arc::default(),
                unregister_entered: Arc::default(),
                release_unregister: Arc::default(),
                held_while_registering: Arc::new(()),
            })
        }
    }

    type FakeResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[async_trait::async_trait]
    impl NodeRegistryTrait for GatedRegistry {
        async fn lookup_node(
            &self,
            _ctx: &RequestContext,
            _node_id: &str,
        ) -> FakeResult<Option<plexspaces_proto::node::v1::NodeRegistration>> {
            Ok(None)
        }
        async fn register_node(
            &self,
            _ctx: &RequestContext,
            _registration: plexspaces_proto::node::v1::NodeRegistration,
        ) -> FakeResult<()> {
            let _held = self.held_while_registering.clone();
            self.register_entered.notify_one();
            if self.block_register {
                std::future::pending::<()>().await;
            }
            if self.fail_register {
                return Err("registry down".into());
            }
            Ok(())
        }
        async fn unregister_node(&self, _ctx: &RequestContext, _node_id: &str) -> FakeResult<()> {
            self.unregister_entered.notify_one();
            self.release_unregister.notified().await;
            Ok(())
        }
        async fn list_nodes(
            &self,
            _ctx: &RequestContext,
            _cluster: Option<&str>,
            _page_size: u32,
            _page_token: &str,
        ) -> FakeResult<(Vec<plexspaces_proto::node::v1::NodeRegistration>, String)> {
            Ok((Vec::new(), String::new()))
        }
        async fn send_heartbeat(
            &self,
            _ctx: &RequestContext,
            _node_id: &str,
            _capacity: Option<plexspaces_proto::node::v1::NodeCapacity>,
        ) -> FakeResult<()> {
            Ok(())
        }
        async fn kickoff_seed_reconcile_ping(&self, _: String, _: String) -> FakeResult<()> {
            Ok(())
        }
        fn start_gossip_protocol(&self) {}
        async fn stop_gossip_protocol(&self) {}
        fn is_gossip_running(&self) -> bool {
            false
        }
        async fn cache_stats(&self) -> (usize, usize, Duration) {
            (0, 0, Duration::ZERO)
        }
    }

    fn thin_ctx() -> RequestContext {
        RequestContext::new_without_auth("t1".to_string(), String::new())
    }

    fn registration() -> plexspaces_proto::node::v1::NodeRegistration {
        thin_registration(BRIDGE_NODE, Default::default())
    }

    #[tokio::test]
    async fn the_id_stays_taken_until_the_unregistration_has_completed() {
        let (mut state, _answers) = bridge_state().await;
        let fake = GatedRegistry::new(false);
        state.node_registry = Some(fake.clone());
        let membership = start_thin_membership(&state, thin_ctx(), BRIDGE_NODE, registration());
        fake.register_entered.notified().await;

        let closing = {
            let state = state.clone();
            tokio::spawn(async move {
                close_session(&state, membership, BRIDGE_NODE, "bridge-session").await;
            })
        };
        fake.unregister_entered.notified().await;

        assert!(
            state.ws_registry.is_connected(BRIDGE_NODE).await,
            "still connected"
        );
        let (sender, _rx) = mpsc::channel(1);
        let contender = |session_id: &str, sender: mpsc::Sender<Vec<u8>>| WsSession {
            user_id: None,
            lifecycle: Default::default(),
            node_id: BRIDGE_NODE.to_string(),
            session_id: session_id.to_string(),
            sender,
            role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin,
            tenant_id: "t1".to_string(),
            connected_at: std::time::Instant::now(),
            last_heartbeat: std::time::Instant::now(),
        };
        let early = contender("early", sender.clone());
        assert_eq!(
            state
                .ws_registry
                .register_or_replace(early, Duration::ZERO)
                .await,
            Registration::IdHeld
        );

        fake.release_unregister.notify_one();
        closing.await.unwrap();

        assert!(!state.ws_registry.is_connected(BRIDGE_NODE).await);
        let later = contender("later", sender);
        assert_eq!(
            state
                .ws_registry
                .register_or_replace(later, Duration::ZERO)
                .await,
            Registration::Registered
        );
    }

    #[tokio::test]
    async fn a_stuck_unregistration_releases_the_session_after_the_call_timeout() {
        // Time is paused after the state is built: its database pool needs real time to open.
        let (mut state, _answers) = bridge_state().await;
        tokio::time::pause();
        let fake = GatedRegistry::new(false);
        state.node_registry = Some(fake.clone());
        let membership = start_thin_membership(&state, thin_ctx(), BRIDGE_NODE, registration());
        let started = tokio::time::Instant::now();

        close_session(&state, membership, BRIDGE_NODE, "bridge-session").await;

        let waited = started.elapsed();
        assert!(waited >= NODE_REGISTRY_CALL_TIMEOUT && waited < 2 * NODE_REGISTRY_CALL_TIMEOUT);
        assert!(!state.ws_registry.is_connected(BRIDGE_NODE).await);
    }

    #[tokio::test]
    async fn dropping_a_membership_that_never_reached_the_wait_aborts_its_task() {
        let (mut state, _answers) = bridge_state().await;
        let fake = GatedRegistry::new(true);
        state.node_registry = Some(fake.clone());
        let membership = start_thin_membership(&state, thin_ctx(), BRIDGE_NODE, registration());
        fake.register_entered.notified().await;
        assert_eq!(
            Arc::strong_count(&fake.held_while_registering),
            2,
            "register is running"
        );

        drop(membership);

        while Arc::strong_count(&fake.held_while_registering) > 1 {
            tokio::task::yield_now().await;
        }
    }

    /// The value of the unlabelled counter `name`, 0 when it was never emitted.
    fn count_of(totals: &plexspaces_actor::test_metrics::CounterTotals, name: &str) -> u64 {
        totals
            .get(&(name.to_string(), Vec::new()))
            .copied()
            .unwrap_or(0)
    }

    #[test]
    fn a_thin_membership_counts_its_registration_and_its_unregistration() {
        let totals = plexspaces_actor::test_metrics::counter_totals_async(async {
            let (mut state, _answers) = bridge_state().await;
            let fake = GatedRegistry::new(false);
            state.node_registry = Some(fake.clone());
            let membership = start_thin_membership(&state, thin_ctx(), BRIDGE_NODE, registration())
                .expect("a registry is configured");
            fake.register_entered.notified().await;
            // The permit is kept until the task waits for it, so the order does not matter.
            fake.release_unregister.notify_one();

            membership.end().await;
        });

        assert_eq!(
            count_of(&totals, "plexspaces_ws_thin_node_registered_total"),
            1
        );
        assert_eq!(
            count_of(&totals, "plexspaces_ws_thin_node_unregistered_total"),
            1
        );
        assert_eq!(
            count_of(&totals, "plexspaces_ws_thin_node_registration_errors_total"),
            0
        );
        assert_eq!(
            count_of(
                &totals,
                "plexspaces_ws_thin_node_unregistration_errors_total"
            ),
            0
        );
    }

    #[test]
    fn a_refused_thin_registration_is_counted_as_an_error_and_not_as_a_registration() {
        let totals = plexspaces_actor::test_metrics::counter_totals_async(async {
            let (mut state, _answers) = bridge_state().await;
            let fake = GatedRegistry::refusing_register();
            state.node_registry = Some(fake.clone());
            let membership = start_thin_membership(&state, thin_ctx(), BRIDGE_NODE, registration())
                .expect("a registry is configured");
            fake.register_entered.notified().await;
            fake.release_unregister.notify_one();

            membership.end().await;
        });

        assert_eq!(
            count_of(&totals, "plexspaces_ws_thin_node_registration_errors_total"),
            1
        );
        assert_eq!(
            count_of(&totals, "plexspaces_ws_thin_node_registered_total"),
            0
        );
        // The session still ends with an unregistration of the id.
        assert_eq!(
            count_of(&totals, "plexspaces_ws_thin_node_unregistered_total"),
            1
        );
    }

    #[test]
    fn an_upgrade_over_a_cap_is_counted_under_the_cap_that_refused_it() {
        use plexspaces_actor::test_metrics::counter_sum;
        let ((tenant_status, node_status), totals) = {
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let statuses = metrics::with_local_recorder(&recorder, || {
                (
                    refuse_upgrade(AdmissionRefusal::TenantCap, "t1").status(),
                    refuse_upgrade(AdmissionRefusal::GlobalCap, "t1").status(),
                )
            });
            (
                statuses,
                plexspaces_actor::test_metrics::counter_totals(&snapshotter),
            )
        };

        assert_eq!(tenant_status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(node_status, StatusCode::SERVICE_UNAVAILABLE);
        let name = "plexspaces_ws_upgrades_refused_total";
        assert_eq!(counter_sum(&totals, name, "reason", "tenant_cap"), 1);
        assert_eq!(counter_sum(&totals, name, "reason", "global_cap"), 1);
    }

    #[test]
    fn the_node_side_end_reasons_close_with_policy_frames() {
        for (end, reason, text) in [
            (SessionEnd::Stale, CloseReason::Stale, "stale session"),
            (
                SessionEnd::Replaced,
                CloseReason::Replaced,
                "session replaced",
            ),
        ] {
            assert_eq!(CloseReason::of_end(end), reason);
            let frame = reason
                .close_frame()
                .expect("a node-side end sends a close frame");
            assert_eq!(
                (frame.code, frame.reason.to_string()),
                (close_code::POLICY, text.into())
            );
        }
    }

    #[test]
    fn a_session_belongs_to_the_verified_subject_and_to_nobody_with_auth_off() {
        let claims = holding(&[]);
        assert_eq!(
            session_user_id(false, Some(&claims)).as_deref(),
            Some("user-1")
        );
        assert_eq!(session_user_id(true, Some(&claims)), None);
        assert_eq!(session_user_id(false, None), None);
        let blank = JwtClaims {
            sub: String::new(),
            ..claims
        };
        assert_eq!(session_user_id(false, Some(&blank)), None);
    }

    #[tokio::test]
    async fn a_session_whose_end_is_signalled_stops_with_the_signalled_reason() {
        let lifecycle = SessionLifecycle::default();
        let mut cutoff = SessionCutoff {
            deadline: None,
            jti: None,
            ended: None,
        };
        cutoff.ended = Some(lifecycle.subscribe());
        let registry = WsRegistry::new();
        let (sender, _rx) = mpsc::channel(1);
        let mut old = WsSession {
            user_id: Some("user-1".to_string()),
            lifecycle,
            node_id: "n".to_string(),
            session_id: "s".to_string(),
            sender,
            role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin,
            tenant_id: "t1".to_string(),
            connected_at: std::time::Instant::now(),
            last_heartbeat: std::time::Instant::now(),
        };
        old.last_heartbeat -= Duration::from_secs(600);
        assert_eq!(
            registry.register_or_replace(old, Duration::ZERO).await,
            Registration::Registered
        );
        registry.scan_and_reap_stale(Duration::from_secs(30));

        let mut messages = futures::stream::pending::<Result<Message, axum::Error>>();
        let reason =
            serve_until_ended(&mut messages, cutoff, None::<NeverRevoked>, |_| async {}).await;

        assert_eq!(reason, CloseReason::Stale);
    }

    #[tokio::test]
    async fn a_frame_handler_blocked_on_a_full_channel_does_not_hold_an_ended_session() {
        let lifecycle = SessionLifecycle::default();
        let cutoff = SessionCutoff {
            deadline: None,
            jti: None,
            ended: Some(lifecycle.subscribe()),
        };
        let registry = Arc::new(WsRegistry::new());
        let (tx, _rx) = mpsc::channel(1);
        let mut session = WsSession {
            user_id: None,
            lifecycle,
            node_id: "n".to_string(),
            session_id: "s".to_string(),
            sender: tx,
            role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin,
            tenant_id: "t1".to_string(),
            connected_at: std::time::Instant::now(),
            last_heartbeat: std::time::Instant::now(),
        };
        session.last_heartbeat -= Duration::from_secs(600);
        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registration::Registered
        );
        let (sender, mut messages) = feed();
        sender
            .send(Ok(Message::Binary(vec![1].into())))
            .await
            .unwrap();
        // The handler blocks as `handle_ask` does on a full channel; the node then ends the session.
        let started = Arc::new(tokio::sync::Notify::new());
        let signaller = {
            let (started, registry) = (started.clone(), registry.clone());
            tokio::spawn(async move {
                started.notified().await;
                registry.scan_and_reap_stale(Duration::from_secs(30));
            })
        };

        let reason = serve_until_ended(&mut messages, cutoff, None::<NeverRevoked>, |_| {
            started.notify_one();
            std::future::pending::<()>()
        })
        .await;

        assert_eq!(reason, CloseReason::Stale);
        signaller.await.unwrap();
    }

    #[test]
    fn an_upgrade_over_a_cap_is_refused_with_a_status_naming_the_cap() {
        assert_eq!(
            refuse_upgrade(AdmissionRefusal::TenantCap, "t1").status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            refuse_upgrade(AdmissionRefusal::GlobalCap, "t1").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_heartbeat_of_a_session_that_lost_its_id_is_not_acked() {
        let (state, mut answers) = bridge_state().await;
        let (tx, _) = state.ws_registry.get_route(BRIDGE_NODE).await.unwrap();
        let identity = axum::http::HeaderMap::new();
        let stale = FrameSession {
            node_id: BRIDGE_NODE,
            session_id: "an-ended-session",
            tenant_id: "t1",
            tx: &tx,
            identity: &identity,
        };

        handle_heartbeat("r-1".to_string(), &stale, &state).await;

        let nothing = answers.try_recv();
        assert!(
            matches!(nothing, Err(mpsc::error::TryRecvError::Empty)),
            "no ack: {nothing:?}"
        );
        let current = FrameSession {
            session_id: "bridge-session",
            ..stale
        };
        handle_heartbeat("r-2".to_string(), &current, &state).await;
        assert!(
            answers.try_recv().is_ok(),
            "the session that holds the id is acked"
        );
    }

    type NeverRevoked = fn(String) -> std::future::Ready<Result<bool, ApiTokenRepositoryError>>;

    #[tokio::test]
    async fn a_token_inside_its_grant_gets_past_authorization_through_the_bridge() {
        // Its own namespace and a wildcard reach the routing, which finds no such actor.
        for (claims, namespace) in [(holding(&["ns-a"]), "ns-a"), (holding(&["*"]), "ns-b")] {
            let (_, message) = failure_of(answer_to(ask(namespace), &claims).await);
            assert_ne!(message, DENIED, "{claims:?} in {namespace:?}");
            assert!(message.contains("not found"), "{message}");
        }
    }

    fn session_under(permit: &SessionPermit, node_id: &str, session_id: &str) -> WsSession {
        WsSession {
            user_id: Some("user-1".to_string()),
            lifecycle: SessionLifecycle::for_permit(permit),
            node_id: node_id.to_string(),
            session_id: session_id.to_string(),
            sender: mpsc::channel(1).0,
            role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin,
            tenant_id: "t1".to_string(),
            connected_at: std::time::Instant::now(),
            last_heartbeat: std::time::Instant::now(),
        }
    }

    #[tokio::test]
    async fn a_session_refused_after_admission_gets_resource_exhausted_and_is_counted() {
        use crate::ws_registry::SessionLimits;
        use plexspaces_actor::test_metrics::{counter_sum, counter_totals};

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let registry = Arc::new(WsRegistry::with_limits(SessionLimits {
            per_tenant: 1,
            global: 5,
        }));
        let held_permit = registry.admit("t1", Some("user-1")).unwrap();
        let held = session_under(&held_permit, "node-held", "held");
        assert_eq!(
            registry.register_or_replace(held, Duration::ZERO).await,
            Registration::Registered
        );
        // The same user gets a provisional slot at the cap; a new node id replaces nothing, so
        // the slot does not fit once the session is registered.
        let permit = registry.admit("t1", Some("user-1")).unwrap();
        let mut sent: Vec<Message> = Vec::new();

        let entry = open_session(
            &mut sent,
            &registry,
            session_under(&permit, "node-new", "new"),
            "req-1".into(),
        )
        .await;

        assert!(entry.is_none());
        let [Message::Binary(frame)] = sent.as_slice() else {
            panic!("one binary frame, got {sent:?}")
        };
        let answer = WsFrame::decode(frame.as_ref()).unwrap();
        let Some(ws_frame::Payload::Error(error)) = answer.payload else {
            panic!("an error frame: {answer:?}")
        };
        assert_eq!(
            (answer.request_id.as_str(), error.code),
            ("req-1", WS_ERROR_RESOURCE_EXHAUSTED)
        );
        let totals = counter_totals(&snapshotter);
        assert_eq!(
            counter_sum(
                &totals,
                "plexspaces_ws_upgrades_refused_total",
                "reason",
                "tenant_cap"
            ),
            1
        );
        assert_eq!(
            registry.session_count().await,
            1,
            "the refused session was not registered"
        );
    }
}
