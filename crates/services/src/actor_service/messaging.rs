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

//! Message RPCs: `SendMessage` (tell) and `AskReply` (request-reply). Both turn the request
//! into a [`Message`] and hand it to the routing pipeline.

use std::time::{Duration, Instant};
use tonic::{Request, Response, Status};
use ulid::Ulid;

use plexspaces_actor::RequestContextExt;
use plexspaces_proto::actor::v1::{
    AskReplyRequest, AskReplyResponse, SendMessageRequest, SendMessageResponse,
};
use plexspaces_proto::common::v1::Message;

use super::service::ActorServiceImpl;

/// The routing target of a request: `actor_name:actor_type` when a name is given, so
/// resolution Steps 1-3 (registry, virtual type, definition slot) all apply. This ensures
/// definition-slot patterns (e.g. "session-1:ephemeral" where "ephemeral" is a named
/// definition) work the same as URL-based routing.
fn routing_target(actor_name: &str, actor_type: &str) -> String {
    if !actor_name.is_empty() {
        format!("{}:{}", actor_name, actor_type)
    } else {
        actor_type.to_string()
    }
}

/// The request path, defaulting to the actor's REST path.
fn request_path(path: &str, namespace: &str, actor_type: &str) -> String {
    if path.is_empty() {
        format!("/api/v1/actors/{}/{}", namespace, actor_type)
    } else {
        path.to_string()
    }
}

/// The message id of the request, generated when the caller sent none.
fn message_id(requested: &str) -> String {
    if requested.is_empty() {
        format!("req-{}", Ulid::new())
    } else {
        requested.to_string()
    }
}

/// `value`, or `default` when it is empty.
fn or_default(value: &str, default: &str) -> String {
    if value.is_empty() {
        default.to_string()
    } else {
        value.to_string()
    }
}

/// The error text of an `error_reply` payload (`{"error": "..."}`).
fn reply_error_message(payload: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(payload)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(String::from))
        .unwrap_or_else(|| "Actor handler failed".to_string())
}

/// What the routing pipeline needs of a message request, after defaults are applied.
struct RoutedRequest {
    actor_type: String,
    target: String,
    http_method: String,
    path: String,
}

/// The reply of a successful ask as the RPC response (an `error_reply` is a failed response
/// carrying the handler's error text).
fn ask_response(
    request_id: String,
    actor_id: String,
    reply: Message,
    actor_type: &str,
    start: Instant,
) -> AskReplyResponse {
    let is_error = reply.message_type == "error_reply";
    let error_message = if is_error {
        reply_error_message(&reply.payload)
    } else {
        String::new()
    };
    if tracing::enabled!(tracing::Level::TRACE) {
        tracing::trace!(
            actor_type = %actor_type,
            actor_id = %actor_id,
            duration_ms = start.elapsed().as_millis(),
            reply_size = reply.payload.len(),
            is_error = is_error,
            "ask_reply request completed"
        );
    }
    AskReplyResponse {
        request_id,
        success: !is_error,
        payload: reply.payload,
        headers: reply.headers,
        actor_id,
        error_message,
    }
}

impl ActorServiceImpl {
    /// Send a message to an actor (fire-and-forget or request-reply)
    pub(super) async fn send_message_rpc(
        &self,
        request: Request<SendMessageRequest>,
    ) -> Result<Response<SendMessageResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;

        let req = request.into_inner();
        let request_id = req.request_id.clone();
        let routing_ctx = Self::routing_context(&ctx, &req.namespace)?;
        Self::authorize_reply_addresses(&ctx, &req.sender_id, &req.reply_to)?;
        if req.actor_type.is_empty() {
            return Err(Status::invalid_argument("Missing actor_type"));
        }

        let http_method = if req.http_method.is_empty() {
            "POST".to_string()
        } else {
            req.http_method.to_uppercase()
        };
        if http_method == "GET" {
            return Err(Status::invalid_argument(
                "SendMessage does not support GET; use AskReply",
            ));
        }
        let routed = RoutedRequest {
            actor_type: req.actor_type.clone(),
            target: routing_target(&req.actor_name, &req.actor_type),
            path: request_path(&req.path, routing_ctx.namespace(), &req.actor_type),
            http_method,
        };
        let message = Self::tell_message(&req, &routed)?;

        tracing::debug!(
            tenant_id = %routing_ctx.tenant_id(),
            namespace = %routing_ctx.namespace(),
            actor_type = %routed.actor_type,
            actor_target = %routed.target,
            method = %routed.http_method,
            path = %routed.path,
            "send_message tell request started"
        );

        let start = Instant::now();
        let result = self
            .route_actor_request(routing_ctx, &routed.target, message, false, None)
            .await;

        Self::tell_outcome(result, &routed, start, request_id)
    }

    /// Logs how a tell request ended and turns it into the RPC response.
    fn tell_outcome(
        result: Result<(String, String, Option<Message>), Status>,
        routed: &RoutedRequest,
        start: Instant,
        request_id: String,
    ) -> Result<Response<SendMessageResponse>, Status> {
        match result {
            Ok((resolved_actor_id, message_id, _)) => {
                tracing::debug!(
                    actor_type = %routed.actor_type,
                    actor_id = %resolved_actor_id,
                    message_id = %message_id,
                    duration_ms = start.elapsed().as_millis(),
                    "send_message tell request completed"
                );
                Ok(Response::new(SendMessageResponse {
                    request_id,
                    success: true,
                    message_id,
                    actor_id: resolved_actor_id,
                    error_message: String::new(),
                }))
            }
            Err(status) => {
                tracing::debug!(
                    actor_type = %routed.actor_type,
                    error = %status,
                    duration_ms = start.elapsed().as_millis(),
                    "send_message tell request failed"
                );
                Err(status)
            }
        }
    }

    /// The cast message of a `SendMessage` request; a `call` is delivered as a cast.
    fn tell_message(req: &SendMessageRequest, routed: &RoutedRequest) -> Result<Message, Status> {
        let payload =
            Self::build_request_payload(&req.payload, &req.query_params, &routed.http_method)?;
        let mut message = Message {
            id: message_id(&req.message_id),
            sender_id: req.sender_id.clone(),
            receiver_id: routed.target.clone(),
            message_type: or_default(&req.message_type, "cast"),
            payload,
            headers: Self::build_message_metadata(&req.headers, &req.path, &req.subpath),
            correlation_id: req.correlation_id.clone(),
            reply_to: req.reply_to.clone(),
            uri_path: routed.path.clone(),
            uri_method: routed.http_method.clone(),
            ..Default::default()
        };
        if message.message_type == "call" {
            message.message_type = "cast".to_string();
        }
        Ok(message)
    }

    /// The call message of an `AskReply` request.
    fn ask_message(req: &AskReplyRequest, routed: &RoutedRequest) -> Result<Message, Status> {
        let payload =
            Self::build_request_payload(&req.payload, &req.query_params, &routed.http_method)?;
        Ok(Message {
            id: message_id(&req.message_id),
            sender_id: req.sender_id.clone(),
            receiver_id: routed.target.clone(),
            message_type: or_default(&req.message_type, "call"),
            payload,
            headers: Self::build_message_metadata(&req.headers, &req.path, &req.subpath),
            correlation_id: req.correlation_id.clone(),
            reply_to: req.reply_to.clone(),
            uri_path: routed.path.clone(),
            uri_method: routed.http_method.clone(),
            ..Default::default()
        })
    }

    pub(super) async fn ask_reply_rpc(
        &self,
        request: Request<AskReplyRequest>,
    ) -> Result<Response<AskReplyResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;

        let req = request.into_inner();
        let request_id = req.request_id.clone();
        let routing_ctx = Self::routing_context(&ctx, &req.namespace)?;
        Self::authorize_reply_addresses(&ctx, &req.sender_id, &req.reply_to)?;
        if req.actor_type.is_empty() {
            return Err(Status::invalid_argument("Missing actor_type"));
        }

        let routed = RoutedRequest {
            actor_type: req.actor_type.clone(),
            target: routing_target(&req.actor_name, &req.actor_type),
            path: request_path(&req.path, routing_ctx.namespace(), &req.actor_type),
            http_method: or_default(&req.http_method.to_uppercase(), "GET"),
        };
        let message = Self::ask_message(&req, &routed)?;
        let timeout =
            Self::duration_from_proto(req.timeout).or_else(|| Some(Duration::from_secs(5)));

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                tenant_id = %routing_ctx.tenant_id(),
                namespace = %routing_ctx.namespace(),
                actor_type = %routed.actor_type,
                actor_target = %routed.target,
                method = %routed.http_method,
                path = %routed.path,
                "ask_reply request started"
            );
        }

        let start = Instant::now();
        let result = self
            .route_actor_request(routing_ctx, &routed.target, message, true, timeout)
            .await;

        match result {
            Ok((resolved_actor_id, _message_id, Some(reply))) => Ok(Response::new(ask_response(
                request_id,
                resolved_actor_id,
                reply,
                &routed.actor_type,
                start,
            ))),
            Ok((_resolved_actor_id, _message_id, None)) => {
                Err(Status::internal("No reply received from actor"))
            }
            Err(status) => {
                tracing::debug!(
                    actor_type = %routed.actor_type,
                    error = %status,
                    duration_ms = start.elapsed().as_millis(),
                    "ask_reply request failed"
                );
                Err(status)
            }
        }
    }
}
