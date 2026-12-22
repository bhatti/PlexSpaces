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

//! WebSocket-first transport clients with gRPC fallback.
//!
//! # Purpose
//! `WsActorTransportClient` and `WsNodeTransportClient` implement the
//! `ActorTransportClient` and `NodeTransportClient` traits. They check
//! `WsRegistry::is_connected(node_id)` first, routing via the active WS session
//! if present, otherwise delegating to a gRPC fallback client.
//!
//! # Ask correlation
//! For ask-reply operations over WS, the response arrives asynchronously on the
//! same WS connection. A `pending_asks` map is keyed by `request_id`; the WS
//! message loop resolves the matching `oneshot::Sender` when the
//! `AskReplyResponse` frame arrives.
//!
//! # Design decisions
//! - `pending_asks` uses a `DashMap`-free plain `RwLock<HashMap>` — contention is
//!   low because entries are inserted at ask time and removed when answered.
//! - Timeout cleanup: entries that exceed the timeout are pruned during ask
//!   resolution and on WS disconnect.
//! - The gRPC fallback path is the existing `GrpcActorTransportClient` so there is
//!   no duplication of the gRPC routing logic.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_proto::actor::v1::{
    AskReplyRequest, AskReplyResponse, SendMessageRequest, SendMessageResponse,
};
use plexspaces_proto::node::v1::{PingReqRequest, PingReqResponse, PingRequest, PingResponse};
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
use plexspaces_service_traits::{ActorTransportClient, NodeTransportClient};
use prost::Message as ProstMessage;
use tokio::sync::{oneshot, RwLock};
use ulid::Ulid;

use crate::ws_registry::WsRegistry;

// ─────────────────────────────────────────────────────────────────────────────
// Shared pending ask registry
// ─────────────────────────────────────────────────────────────────────────────

/// Shared state for in-flight ask requests over WebSocket.
///
/// Two indexes under separate `RwLock`s for efficient per-operation access:
/// - `by_request`: request_id → (node_id, sender) — O(1) resolve per ask
/// - `by_node`:    node_id   → Vec<request_id>    — O(k) disconnect cancellation
pub struct WsPendingAsks {
    by_request: RwLock<HashMap<String, (String, oneshot::Sender<AskReplyResponse>)>>,
    by_node: RwLock<HashMap<String, Vec<String>>>,
}

impl WsPendingAsks {
    /// Create a new empty `WsPendingAsks` registry.
    pub fn new() -> Self {
        Self {
            by_request: RwLock::new(HashMap::new()),
            by_node: RwLock::new(HashMap::new()),
        }
    }

    /// Register a pending ask for the given node. Returns the receiver end.
    pub async fn register(
        &self,
        node_id: String,
        request_id: String,
    ) -> oneshot::Receiver<AskReplyResponse> {
        let (tx, rx) = oneshot::channel();
        // Update by_request first, then by_node. Both are separate locks; order is
        // insert-before-index so a concurrent resolve never finds a dangling index entry.
        self.by_request
            .write()
            .await
            .insert(request_id.clone(), (node_id.clone(), tx));
        self.by_node
            .write()
            .await
            .entry(node_id)
            .or_default()
            .push(request_id);
        rx
    }

    /// Resolve a pending ask with the given response, only when it was asked of `node_id`, the
    /// node whose session carried the answer. No-op (and the ask stays pending) if it is not
    /// registered or belongs to another node.
    pub async fn resolve(&self, node_id: &str, request_id: &str, response: AskReplyResponse) {
        let mut by_request = self.by_request.write().await;
        let owned = by_request
            .get(request_id)
            .is_some_and(|(owner, _)| owner == node_id);
        if !owned {
            return;
        }
        let removed = by_request.remove(request_id);
        drop(by_request);
        if let Some((node_id, tx)) = removed {
            let _ = tx.send(response);
            // Remove from the node index; ignore if already absent (e.g., cancel_for_node ran first).
            if let Some(reqs) = self.by_node.write().await.get_mut(&node_id) {
                reqs.retain(|r| r != request_id);
            }
        }
    }

    /// Cancel only the pending asks that belong to `node_id` (on WS disconnect).
    /// O(k) where k = number of in-flight asks for this node.
    /// Asks for other connected nodes are not affected.
    pub async fn cancel_for_node(&self, node_id: &str, error_message: &str) {
        let req_ids = self
            .by_node
            .write()
            .await
            .remove(node_id)
            .unwrap_or_default();
        if req_ids.is_empty() {
            return;
        }
        let mut by_req = self.by_request.write().await;
        for req_id in req_ids {
            if let Some((_, tx)) = by_req.remove(&req_id) {
                let _ = tx.send(AskReplyResponse {
                    request_id: req_id,
                    success: false,
                    error_message: error_message.to_string(),
                    ..Default::default()
                });
            }
        }
    }

    /// Remove a single pending ask without resolving it (e.g., on timeout).
    pub async fn remove(&self, request_id: &str) {
        if let Some((node_id, _)) = self.by_request.write().await.remove(request_id) {
            if let Some(reqs) = self.by_node.write().await.get_mut(&node_id) {
                reqs.retain(|r| r != request_id);
            }
        }
    }

    /// Returns the number of pending ask requests.
    pub async fn len(&self) -> usize {
        self.by_request.read().await.len()
    }
}

impl Default for WsPendingAsks {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WsActorTransportClient
// ─────────────────────────────────────────────────────────────────────────────

/// WebSocket-first implementation of `ActorTransportClient`.
///
/// # Routing logic
/// 1. Check `WsRegistry::is_connected(node_id)`.
/// 2. If connected: wrap request in a `WsFrame` and send through the WS session.
/// 3. If not connected: delegate to `grpc_fallback`.
///
/// # Ask over WS
/// - Register the `request_id` in `pending_asks` before enqueuing the frame.
/// - Wait for the WS receive loop to call `pending_asks.resolve()`.
/// - The receive loop must call `pending_asks.resolve(request_id, response)` when
///   it receives a `WsFrame.ask_response` frame.
pub struct WsActorTransportClient {
    ws_registry: Arc<WsRegistry>,
    pending_asks: Arc<WsPendingAsks>,
    grpc_fallback: Arc<dyn ActorTransportClient>,
    default_ask_timeout: Duration,
    auth_disabled: bool,
}

impl WsActorTransportClient {
    /// Create a new `WsActorTransportClient` with a WebSocket registry, pending-ask tracker, and
    /// gRPC fallback. `auth_disabled` is the node's frozen authentication mode: with it set, all
    /// callers are one trust domain and the tenant check of a delivery does not apply.
    pub fn new(
        ws_registry: Arc<WsRegistry>,
        pending_asks: Arc<WsPendingAsks>,
        grpc_fallback: Arc<dyn ActorTransportClient>,
        auth_disabled: bool,
    ) -> Self {
        Self {
            ws_registry,
            pending_asks,
            grpc_fallback,
            default_ask_timeout: Duration::from_secs(30),
            auth_disabled,
        }
    }

    /// Return a reference to the `WsPendingAsks` map so the WS receive loop can
    /// resolve in-flight asks when `AskReplyResponse` frames arrive.
    pub fn pending_asks(&self) -> Arc<WsPendingAsks> {
        self.pending_asks.clone()
    }
}

/// Allows a delivery to the WS session of tenant `session_tenant` only for a caller of that
/// tenant or for the node itself (an internal call, system scope). A delegated call of another
/// tenant, one without a tenant and one without a call kind are refused: the session's id names
/// its tenant, but the node id alone is not an authorization (docs/security.md, "Thin node
/// registration"). With authentication off every caller is one trust domain (the session's tenant
/// is an unchecked header), so nothing is refused.
fn authorize_delivery(
    auth_disabled: bool,
    metadata: &tonic::metadata::MetadataMap,
    session_tenant: &str,
    node_id: &str,
) -> Result<(), tonic::Status> {
    if auth_disabled {
        return Ok(());
    }
    let kind = metadata
        .get(plexspaces_actor::NODE_CALL_KIND_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(plexspaces_actor::NodeCallKind::parse);
    let caller_tenant = metadata
        .get(plexspaces_common::TENANT_HEADER)
        .and_then(|value| value.to_str().ok());
    match (kind, caller_tenant) {
        (Some(plexspaces_actor::NodeCallKind::Internal), _) => Ok(()),
        (Some(plexspaces_actor::NodeCallKind::Delegated), Some(tenant))
            if tenant == session_tenant =>
        {
            Ok(())
        }
        (Some(plexspaces_actor::NodeCallKind::Delegated), Some(_))
        | (Some(plexspaces_actor::NodeCallKind::Delegated), None)
        | (None, _) => Err(tonic::Status::permission_denied(format!(
            "Caller may not deliver to node '{node_id}'"
        ))),
    }
}

#[async_trait]
impl ActorTransportClient for WsActorTransportClient {
    async fn send_message(
        &self,
        node_id: &str,
        request: tonic::Request<SendMessageRequest>,
    ) -> Result<tonic::Response<SendMessageResponse>, tonic::Status> {
        let metadata = request.metadata().clone();
        let inner = request.into_inner();
        let request_id = if inner.request_id.is_empty() {
            Ulid::new().to_string()
        } else {
            inner.request_id.clone()
        };

        if let Some((sender, session_tenant)) = self.ws_registry.get_route(node_id).await {
            authorize_delivery(self.auth_disabled, &metadata, &session_tenant, node_id)?;
            let frame = WsFrame {
                request_id: request_id.clone(),
                payload: Some(ws_frame::Payload::Tell(inner)),
            };
            sender.send(frame.encode_to_vec()).await.map_err(|_| {
                tonic::Status::unavailable(format!("WS session to '{}' closed", node_id))
            })?;

            // Fire-and-forget: return immediate success
            Ok(tonic::Response::new(SendMessageResponse {
                request_id,
                success: true,
                ..Default::default()
            }))
        } else {
            // gRPC fallback — reconstruct request preserving original metadata
            let mut fallback_req = tonic::Request::new(inner);
            *fallback_req.metadata_mut() = metadata;
            self.grpc_fallback.send_message(node_id, fallback_req).await
        }
    }

    async fn ask_reply(
        &self,
        node_id: &str,
        request: tonic::Request<AskReplyRequest>,
    ) -> Result<tonic::Response<AskReplyResponse>, tonic::Status> {
        let metadata = request.metadata().clone();
        let inner = request.into_inner();
        let request_id = if inner.request_id.is_empty() {
            Ulid::new().to_string()
        } else {
            inner.request_id.clone()
        };

        if let Some((sender, session_tenant)) = self.ws_registry.get_route(node_id).await {
            authorize_delivery(self.auth_disabled, &metadata, &session_tenant, node_id)?;
            // Register before sending so the response can't arrive before we register.
            // node_id is stored with the entry so cancel_for_node() only cancels this session.
            let rx = self
                .pending_asks
                .register(node_id.to_string(), request_id.clone())
                .await;

            let timeout_duration = inner
                .timeout
                .as_ref()
                .map(|t| Duration::new(t.seconds as u64, t.nanos as u32))
                .unwrap_or(self.default_ask_timeout);

            let frame = WsFrame {
                request_id: request_id.clone(),
                payload: Some(ws_frame::Payload::Ask(inner)),
            };
            if let Err(_) = sender.send(frame.encode_to_vec()).await {
                // Session closed between registry lookup and send — clean up so the
                // pending entry doesn't leak until the disconnect cancel_for_node runs.
                self.pending_asks.remove(&request_id).await;
                return Err(tonic::Status::unavailable(format!(
                    "WS session to '{}' closed",
                    node_id
                )));
            }

            match tokio::time::timeout(timeout_duration, rx).await {
                Ok(Ok(resp)) => Ok(tonic::Response::new(resp)),
                Ok(Err(_)) => Err(tonic::Status::internal(format!(
                    "Ask channel closed for request '{}'",
                    request_id
                ))),
                Err(_) => {
                    // Timeout — clean up the pending entry
                    self.pending_asks.remove(&request_id).await;
                    Err(tonic::Status::deadline_exceeded(format!(
                        "Ask to '{}' timed out (request_id: {})",
                        node_id, request_id
                    )))
                }
            }
        } else {
            // gRPC fallback — reconstruct request preserving original metadata
            let mut fallback_req = tonic::Request::new(inner);
            *fallback_req.metadata_mut() = metadata;
            self.grpc_fallback.ask_reply(node_id, fallback_req).await
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WsNodeTransportClient
// ─────────────────────────────────────────────────────────────────────────────

/// WebSocket-first implementation of `NodeTransportClient`.
///
/// All three trait methods delegate to the gRPC fallback: thin nodes are excluded
/// from SWIM indirect ping selection, so the WS path for node pings is never
/// exercised. The `ws_registry` field is kept for WS-native pings, which need a pending-ping table.
pub struct WsNodeTransportClient {
    // Why: node pings never take the WS path today (see the type docs); the registry is held for WS-native pings.
    #[allow(dead_code)]
    ws_registry: Arc<WsRegistry>,
    grpc_fallback: Arc<dyn NodeTransportClient>,
}

impl WsNodeTransportClient {
    /// Create a new `WsNodeTransportClient` with a WebSocket registry, pending-ask tracker (unused), and gRPC fallback.
    pub fn new(
        ws_registry: Arc<WsRegistry>,
        _pending_asks: Arc<WsPendingAsks>,
        grpc_fallback: Arc<dyn NodeTransportClient>,
    ) -> Self {
        Self {
            ws_registry,
            grpc_fallback,
        }
    }
}

#[async_trait]
impl NodeTransportClient for WsNodeTransportClient {
    async fn ping(
        &self,
        node_id: &str,
        address: &str,
        request: PingRequest,
        timeout: Duration,
    ) -> Result<PingResponse, Box<dyn std::error::Error + Send + Sync>> {
        // Thin nodes (WS-only) don't serve the NodeService gRPC interface, so pings
        // from SWIM to a WS-connected node go through gRPC if available, or are skipped
        // by the SWIM exclusion logic.
        self.grpc_fallback
            .ping(node_id, address, request, timeout)
            .await
    }

    async fn ping_req(
        &self,
        node_id: &str,
        address: &str,
        request: PingReqRequest,
        timeout: Duration,
    ) -> Result<PingReqResponse, Box<dyn std::error::Error + Send + Sync>> {
        // Thin nodes don't serve as SWIM intermediaries — always use gRPC fallback
        self.grpc_fallback
            .ping_req(node_id, address, request, timeout)
            .await
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_actor::RequestContextExt;
    use plexspaces_proto::actor::v1::{AskReplyRequest, SendMessageRequest};
    use plexspaces_proto::node::v1::NodeRole;
    use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
    use plexspaces_service_traits::ActorTransportClient;
    use prost::Message as ProstMessage;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    // ─── Mock gRPC fallback ────────────────────────────────────────────────

    struct MockGrpcActorFallback;

    #[async_trait]
    impl ActorTransportClient for MockGrpcActorFallback {
        async fn send_message(
            &self,
            _node_id: &str,
            request: tonic::Request<SendMessageRequest>,
        ) -> Result<tonic::Response<SendMessageResponse>, tonic::Status> {
            Ok(tonic::Response::new(SendMessageResponse {
                request_id: request.into_inner().request_id,
                success: true,
                message_id: "grpc-msg".to_string(),
                ..Default::default()
            }))
        }

        async fn ask_reply(
            &self,
            _node_id: &str,
            request: tonic::Request<AskReplyRequest>,
        ) -> Result<tonic::Response<AskReplyResponse>, tonic::Status> {
            Ok(tonic::Response::new(AskReplyResponse {
                request_id: request.into_inner().request_id,
                success: true,
                payload: b"grpc-reply".to_vec(),
                ..Default::default()
            }))
        }
    }

    // ─── Helper ───────────────────────────────────────────────────────────

    fn make_ws_transport(
        registry: Arc<WsRegistry>,
        pending: Arc<WsPendingAsks>,
    ) -> WsActorTransportClient {
        WsActorTransportClient::new(registry, pending, Arc::new(MockGrpcActorFallback), false)
    }

    #[tokio::test]
    async fn test_send_message_uses_ws_when_connected() {
        let registry = Arc::new(WsRegistry::new());
        let pending = Arc::new(WsPendingAsks::new());
        let transport = make_ws_transport(registry.clone(), pending);

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        let session = crate::ws_registry::WsSession {
            user_id: None,
            lifecycle: Default::default(),
            node_id: "ws-node".to_string(),
            session_id: "session-1".to_string(),
            sender: tx,
            role: NodeRole::NodeRoleThin,
            tenant_id: "tenant-1".to_string(),
            connected_at: std::time::Instant::now(),
            last_heartbeat: std::time::Instant::now(),
        };
        assert_eq!(
            registry
                .register_or_replace(session, std::time::Duration::ZERO)
                .await,
            crate::ws_registry::Registration::Registered
        );

        let req = SendMessageRequest {
            request_id: "req-001".to_string(),
            actor_type: "counter".to_string(),
            ..Default::default()
        };
        let resp = transport
            .send_message("ws-node", delegated_request("tenant-1", req))
            .await
            .unwrap();
        assert!(resp.into_inner().success);

        // Verify the WS frame was enqueued (pre-encoded — decode to inspect)
        let bytes = rx.recv().await.expect("Expected WS frame bytes");
        let frame = WsFrame::decode(bytes.as_slice()).expect("Decode frame");
        assert_eq!(frame.request_id, "req-001");
        assert!(matches!(frame.payload, Some(ws_frame::Payload::Tell(_))));
    }

    #[tokio::test]
    async fn test_send_message_falls_back_to_grpc_when_not_connected() {
        let registry = Arc::new(WsRegistry::new());
        let pending = Arc::new(WsPendingAsks::new());
        let transport = make_ws_transport(registry, pending);

        let req = SendMessageRequest {
            request_id: "req-grpc".to_string(),
            actor_type: "echo".to_string(),
            ..Default::default()
        };
        let resp = transport
            .send_message("grpc-only-node", tonic::Request::new(req))
            .await
            .unwrap();
        let inner = resp.into_inner();
        assert!(inner.success);
        assert_eq!(inner.message_id, "grpc-msg");
    }

    #[tokio::test]
    async fn test_ask_reply_over_ws_with_correlation() {
        let registry = Arc::new(WsRegistry::new());
        let pending = Arc::new(WsPendingAsks::new());
        let transport = make_ws_transport(registry.clone(), pending.clone());

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        let session = crate::ws_registry::WsSession {
            user_id: None,
            lifecycle: Default::default(),
            node_id: "ws-ask-node".to_string(),
            session_id: "session-1".to_string(),
            sender: tx,
            role: NodeRole::NodeRoleThin,
            tenant_id: "tenant-1".to_string(),
            connected_at: std::time::Instant::now(),
            last_heartbeat: std::time::Instant::now(),
        };
        assert_eq!(
            registry
                .register_or_replace(session, std::time::Duration::ZERO)
                .await,
            crate::ws_registry::Registration::Registered
        );

        // Spawn a task that acts as the WS receive loop — decode and resolve the ask
        let pending2 = pending.clone();
        tokio::spawn(async move {
            if let Some(bytes) = rx.recv().await {
                let frame = WsFrame::decode(bytes.as_slice()).expect("Decode ask frame");
                pending2
                    .resolve(
                        "ws-ask-node",
                        &frame.request_id,
                        AskReplyResponse {
                            request_id: frame.request_id.clone(),
                            success: true,
                            payload: b"ws-pong".to_vec(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
        });

        let req = AskReplyRequest {
            request_id: "ask-001".to_string(),
            actor_type: "echo".to_string(),
            ..Default::default()
        };
        let resp = transport
            .ask_reply("ws-ask-node", delegated_request("tenant-1", req))
            .await
            .unwrap();
        let inner = resp.into_inner();
        assert!(inner.success);
        assert_eq!(inner.payload, b"ws-pong");
    }

    /// A request the node forwards for a caller of `tenant`, as `remote_send`/`remote_ask` build it.
    fn delegated_request<T>(tenant: &str, message: T) -> tonic::Request<T> {
        let ctx = plexspaces_actor::RequestContext::new_without_auth(
            tenant.to_string(),
            "ns".to_string(),
        );
        let mut request = tonic::Request::new(message);
        plexspaces_actor::apply_request_context_to_grpc_metadata(&ctx, request.metadata_mut());
        request
    }

    async fn register_thin_session(
        registry: &WsRegistry,
        node_id: &str,
        tenant: &str,
    ) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(16);
        let session = crate::ws_registry::WsSession {
            user_id: None,
            lifecycle: Default::default(),
            node_id: node_id.to_string(),
            session_id: "session-1".to_string(),
            sender: tx,
            role: NodeRole::NodeRoleThin,
            tenant_id: tenant.to_string(),
            connected_at: std::time::Instant::now(),
            last_heartbeat: std::time::Instant::now(),
        };
        assert_eq!(
            registry
                .register_or_replace(session, std::time::Duration::ZERO)
                .await,
            crate::ws_registry::Registration::Registered
        );
        rx
    }

    #[tokio::test]
    async fn another_tenants_tell_or_ask_to_a_thin_node_is_refused() {
        let registry = Arc::new(WsRegistry::new());
        let transport = make_ws_transport(registry.clone(), Arc::new(WsPendingAsks::new()));
        let mut rx = register_thin_session(&registry, "thin:a:c1", "a").await;

        let tell = transport
            .send_message(
                "thin:a:c1",
                delegated_request("b", SendMessageRequest::default()),
            )
            .await
            .unwrap_err();
        assert_eq!(tell.code(), tonic::Code::PermissionDenied);
        let ask = transport
            .ask_reply(
                "thin:a:c1",
                delegated_request("b", AskReplyRequest::default()),
            )
            .await
            .unwrap_err();
        assert_eq!(ask.code(), tonic::Code::PermissionDenied);
        // A request that names no caller is refused too, never treated as the session's tenant.
        let anonymous = transport
            .send_message(
                "thin:a:c1",
                tonic::Request::new(SendMessageRequest::default()),
            )
            .await
            .unwrap_err();
        assert_eq!(anonymous.code(), tonic::Code::PermissionDenied);
        assert_eq!(
            rx.try_recv().unwrap_err(),
            mpsc::error::TryRecvError::Empty,
            "nothing was queued for the session"
        );
    }

    #[tokio::test]
    async fn the_sessions_own_tenant_and_the_node_itself_may_deliver() {
        let registry = Arc::new(WsRegistry::new());
        let transport = make_ws_transport(registry.clone(), Arc::new(WsPendingAsks::new()));
        let mut rx = register_thin_session(&registry, "thin:a:c1", "a").await;

        transport
            .send_message(
                "thin:a:c1",
                delegated_request("a", SendMessageRequest::default()),
            )
            .await
            .unwrap();
        let system = plexspaces_actor::RequestContext::system_admin();
        let mut internal = tonic::Request::new(SendMessageRequest::default());
        plexspaces_actor::apply_request_context_to_grpc_metadata(&system, internal.metadata_mut());
        transport.send_message("thin:a:c1", internal).await.unwrap();
        assert!(rx.recv().await.is_some());
        assert!(rx.recv().await.is_some());
    }

    #[tokio::test]
    async fn without_authentication_a_caller_of_any_tenant_reaches_a_thin_node() {
        let registry = Arc::new(WsRegistry::new());
        let transport = WsActorTransportClient::new(
            registry.clone(),
            Arc::new(WsPendingAsks::new()),
            Arc::new(MockGrpcActorFallback),
            true,
        );
        // Authentication off: the session's tenant is the unchecked header (here empty), the
        // caller's the no-auth tenant.
        let mut rx = register_thin_session(&registry, "thin::c1", "").await;

        transport
            .send_message(
                "thin::c1",
                delegated_request("default", SendMessageRequest::default()),
            )
            .await
            .expect("auth off is one trust domain");
        assert!(
            rx.recv().await.is_some(),
            "the message was delivered to the session"
        );
    }

    #[tokio::test]
    async fn test_ask_reply_falls_back_to_grpc() {
        let registry = Arc::new(WsRegistry::new());
        let pending = Arc::new(WsPendingAsks::new());
        let transport = make_ws_transport(registry, pending);

        let req = AskReplyRequest {
            request_id: "ask-grpc".to_string(),
            actor_type: "echo".to_string(),
            ..Default::default()
        };
        let resp = transport
            .ask_reply("grpc-node", tonic::Request::new(req))
            .await
            .unwrap();
        let inner = resp.into_inner();
        assert!(inner.success);
        assert_eq!(inner.payload, b"grpc-reply");
    }

    struct MetadataCapturingFallback {
        captured_metadata: Arc<tokio::sync::Mutex<Option<tonic::metadata::MetadataMap>>>,
    }

    #[async_trait]
    impl ActorTransportClient for MetadataCapturingFallback {
        async fn send_message(
            &self,
            _node_id: &str,
            request: tonic::Request<SendMessageRequest>,
        ) -> Result<tonic::Response<SendMessageResponse>, tonic::Status> {
            *self.captured_metadata.lock().await = Some(request.metadata().clone());
            Ok(tonic::Response::new(SendMessageResponse {
                request_id: request.into_inner().request_id,
                success: true,
                ..Default::default()
            }))
        }

        async fn ask_reply(
            &self,
            _node_id: &str,
            request: tonic::Request<AskReplyRequest>,
        ) -> Result<tonic::Response<AskReplyResponse>, tonic::Status> {
            *self.captured_metadata.lock().await = Some(request.metadata().clone());
            Ok(tonic::Response::new(AskReplyResponse {
                request_id: request.into_inner().request_id,
                success: true,
                ..Default::default()
            }))
        }
    }

    #[tokio::test]
    async fn test_ask_reply_grpc_fallback_preserves_metadata() {
        let captured = Arc::new(tokio::sync::Mutex::new(None));
        let fallback = MetadataCapturingFallback {
            captured_metadata: captured.clone(),
        };
        let registry = Arc::new(WsRegistry::new());
        let pending = Arc::new(WsPendingAsks::new());
        let transport = WsActorTransportClient::new(registry, pending, Arc::new(fallback), false);

        let req = AskReplyRequest {
            request_id: "ask-meta".to_string(),
            actor_type: "echo".to_string(),
            ..Default::default()
        };
        let mut grpc_req = tonic::Request::new(req);
        grpc_req.metadata_mut().insert(
            "x-tenant-id",
            tonic::metadata::MetadataValue::from_static("test-tenant"),
        );
        grpc_req.metadata_mut().insert(
            "x-namespace",
            tonic::metadata::MetadataValue::from_static("test-ns"),
        );

        let resp = transport.ask_reply("no-ws-node", grpc_req).await.unwrap();
        assert!(resp.into_inner().success);

        let md = captured.lock().await;
        let md = md.as_ref().expect("metadata should be captured");
        assert_eq!(
            md.get("x-tenant-id").unwrap().to_str().unwrap(),
            "test-tenant"
        );
        assert_eq!(md.get("x-namespace").unwrap().to_str().unwrap(), "test-ns");
    }

    #[tokio::test]
    async fn test_send_message_grpc_fallback_preserves_metadata() {
        let captured = Arc::new(tokio::sync::Mutex::new(None));
        let fallback = MetadataCapturingFallback {
            captured_metadata: captured.clone(),
        };
        let registry = Arc::new(WsRegistry::new());
        let pending = Arc::new(WsPendingAsks::new());
        let transport = WsActorTransportClient::new(registry, pending, Arc::new(fallback), false);

        let req = SendMessageRequest {
            request_id: "send-meta".to_string(),
            actor_type: "echo".to_string(),
            ..Default::default()
        };
        let mut grpc_req = tonic::Request::new(req);
        grpc_req.metadata_mut().insert(
            "x-tenant-id",
            tonic::metadata::MetadataValue::from_static("my-tenant"),
        );

        let resp = transport
            .send_message("no-ws-node", grpc_req)
            .await
            .unwrap();
        assert!(resp.into_inner().success);

        let md = captured.lock().await;
        let md = md.as_ref().expect("metadata should be captured");
        assert_eq!(
            md.get("x-tenant-id").unwrap().to_str().unwrap(),
            "my-tenant"
        );
    }

    #[tokio::test]
    async fn test_pending_asks_resolve_and_cancel_for_node() {
        let pending = Arc::new(WsPendingAsks::new());

        // node-a has two in-flight asks, node-b has one
        let rx_a1 = pending
            .register("node-a".to_string(), "id-a1".to_string())
            .await;
        let rx_a2 = pending
            .register("node-a".to_string(), "id-a2".to_string())
            .await;
        let rx_b1 = pending
            .register("node-b".to_string(), "id-b1".to_string())
            .await;
        assert_eq!(pending.len().await, 3);

        // Another node's session cannot answer node-a's ask: it stays pending.
        pending
            .resolve(
                "node-b",
                "id-a1",
                AskReplyResponse {
                    request_id: "id-a1".to_string(),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(pending.len().await, 3);

        // Resolve one ask from node-a normally
        pending
            .resolve(
                "node-a",
                "id-a1",
                AskReplyResponse {
                    request_id: "id-a1".to_string(),
                    success: true,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(pending.len().await, 2);

        let resp_a1 = rx_a1.await.unwrap();
        assert!(resp_a1.success);

        // Disconnect node-a: only node-a's remaining asks are cancelled
        pending.cancel_for_node("node-a", "node disconnected").await;
        assert_eq!(pending.len().await, 1); // node-b's ask must survive

        let resp_a2 = rx_a2.await.unwrap();
        assert!(!resp_a2.success);
        assert_eq!(resp_a2.request_id, "id-a2"); // request_id echoed for correlation
        assert!(resp_a2.error_message.contains("node disconnected"));

        // node-b's ask is still pending
        assert_eq!(pending.len().await, 1);
        pending.cancel_for_node("node-b", "test teardown").await;
        let resp_b1 = rx_b1.await.unwrap();
        assert!(!resp_b1.success);
        assert_eq!(pending.len().await, 0);
    }
}
