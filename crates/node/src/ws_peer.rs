// SPDX-License-Identifier: AGPL-3.0-or-later
//! Runs the requests of a WebSocket session's peer against this node's actors, the same on both
//! ends.
//!
//! # Purpose
//! A session between a leader and a thin node carries `Tell`, `Ask` and `AskResponse` frames in
//! both directions (the thin node dials out, so it works behind a firewall; see
//! `docs/websocket.md`). The leader's session loop (`http_routes::ws_routes`) and the thin node's
//! outbound session (`ws_gateway`) both route frames with `plexspaces_ws_session::route_frame`
//! and hand the requests to one [`ActorFrameHandler`]: a `Tell`/`Ask` runs against the local
//! `ActorService` in the session's tenant, off the reader task, with its answer sent back by the
//! shared inbox.

use async_trait::async_trait;
use plexspaces_proto::actor::v1::{AskReplyRequest, AskReplyResponse, SendMessageRequest};
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_ws_session::{Request, RequestError, RequestHandler};
use std::sync::Arc;
use tracing::debug;

use crate::http_gateway::scoped_grpc_request;

/// Runs the requests of one session against the node's actors.
pub(crate) struct ActorFrameHandler {
    pub actor_service: Arc<ActorServiceImpl>,
    /// Tenant every request of the session runs in.
    pub tenant_id: String,
    /// Identity headers forwarded to the actor service (empty for a trusted leader).
    pub identity: axum::http::HeaderMap,
    /// Whether the node authenticates callers (see `scoped_grpc_request`).
    pub auth_enabled: bool,
}

#[async_trait]
impl RequestHandler for ActorFrameHandler {
    async fn handle(&self, request: Request) -> Result<AskReplyResponse, RequestError> {
        let outcome = match request {
            Request::Tell(tell) => {
                let actor_type = tell.actor_type.clone();
                let sent = run_tell(tell, &self.tenant_id, &self.identity, &self.actor_service, self.auth_enabled).await;
                if let Err(status) = &sent {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        debug!("WS tell failed: actor_type={actor_type}, status={}", status.message());
                    }
                }
                sent.map(|()| AskReplyResponse::default())
            }
            Request::Ask(ask) => {
                let actor_type = ask.actor_type.clone();
                let answered = run_ask(ask, &self.tenant_id, &self.identity, &self.actor_service, self.auth_enabled).await;
                if let Err(status) = &answered {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        debug!("WS ask failed: actor_type={actor_type}, status={}", status.message());
                    }
                }
                answered
            }
        };
        outcome.map_err(|status| RequestError::new(status.code() as u32, status.message()))
    }
}

/// Runs a tell against the local actor service in the session's tenant. A scope that is not a
/// valid header value fails it (it is never sent unscoped).
async fn run_tell(
    req: SendMessageRequest,
    tenant_id: &str,
    identity: &axum::http::HeaderMap,
    actors: &ActorServiceImpl,
    auth_enabled: bool,
) -> Result<(), tonic::Status> {
    use plexspaces_proto::actor::v1::actor_service_server::ActorService as ActorServiceTrait;

    let namespace = req.namespace.clone();
    let grpc_req =
        scoped_grpc_request(req, tenant_id, Some(&namespace), identity, auth_enabled)?;
    ActorServiceTrait::send_message(actors, grpc_req)
        .await
        .map(|_| ())
}

/// Runs an ask against the local actor service in the session's tenant.
async fn run_ask(
    req: AskReplyRequest,
    tenant_id: &str,
    identity: &axum::http::HeaderMap,
    actors: &ActorServiceImpl,
    auth_enabled: bool,
) -> Result<AskReplyResponse, tonic::Status> {
    use plexspaces_proto::actor::v1::actor_service_server::ActorService as ActorServiceTrait;

    let namespace = req.namespace.clone();
    let grpc_req =
        scoped_grpc_request(req, tenant_id, Some(&namespace), identity, auth_enabled)?;
    ActorServiceTrait::ask_reply(actors, grpc_req)
        .await
        .map(tonic::Response::into_inner)
}
