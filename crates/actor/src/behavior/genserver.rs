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

//! GenServer: request/reply behavior.

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;

use super::message_type::{MessageType, MessageTypeExt};
use crate::{Actor, BehaviorError};

/// GenServer-like behavior trait for request/reply patterns
///
/// ## Design Philosophy
/// GenServer handles ONLY synchronous requests (request-reply pattern).
/// For fire-and-forget events, use GenEvent instead.
///
/// ## Single Handler
/// - `handle_request`: Synchronous request-reply (expects response)
///
/// ## Why Only One Handler?
/// - **Separation of concerns**: GenServer = requests, GenEvent = events
/// - **Simpler mental model**: "GenServer handles calls, GenEvent handles events"
/// - **Type-safe**: Return type enforces semantics (Message = must reply)
/// - **Matches Erlang/OTP**: gen_server:call vs gen_event:notify
///
/// ## Inspiration from Multiple Frameworks
/// - **Erlang/OTP**: gen_server:call (request only)
/// - **Orleans**: Grain methods returning `Task<T>` (request)
/// - **Restate**: Exclusive handlers with return value
/// - **Cloudflare Durable Objects**: fetch() HTTP request handler
///
/// ## Proto-First Design
/// This trait implements the contract defined in proto/plexspaces/v1/behaviors.proto:
/// ```protobuf
/// service GenServerService {
///   rpc HandleRequest(HandleRequestRequest) returns (HandleRequestResponse);
/// }
/// ```
///
/// ## Note
/// For event handling (fire-and-forget), use GenEvent instead.
///
/// ## Example
/// ```rust,ignore
/// struct MyGenServer {
///     state: MyState,
/// }
///
/// impl ActorBehavior for MyGenServer {
///     async fn handle_message(&mut self, ctx: BehaviorContext) -> Result<(), BehaviorError> {
///         self.route_message(ctx).await
///     }
///
///     fn behavior_type(&self) -> BehaviorType {
///         BehaviorType::GenServer
///     }
/// }
///
/// impl GenServer for MyGenServer {
///     async fn handle_request(&mut self, msg: Message, ctx: &BehaviorContext) -> Result<Message, BehaviorError> {
///         // Synchronous - MUST return a reply
///         // Like: gen_server:call, Orleans Task<T>, Cloudflare fetch()
///     }
/// }
///
/// // For events, use GenEvent instead:
/// impl ActorBehavior for MyGenEvent {
///     async fn handle_message(&mut self, ctx: BehaviorContext) -> Result<(), BehaviorError> {
///         // Handle events (fire-and-forget)
///     }
/// }
/// ```
#[async_trait]
/// GenServer trait - OTP-inspired request/reply behavior
///
/// ## Purpose
/// Trait for implementing GenServer-style actors that handle request/reply patterns.
/// This is what you implement to create a GenServer actor.
///
/// ## Note
/// Previously called `GenServerBehavior` - renamed to `GenServer` for consistency
/// with the Actor trait (removed Behavior suffix).
pub trait GenServer: Actor {
    /// Handle synchronous request (expects reply)
    ///
    /// ## Semantics
    /// - Handler uses ActorRef::send_reply() to send reply (Erlang-style)
    /// - No need to return Message - reply is sent via ActorRef::send_reply()
    /// - Blocks caller until reply is sent
    ///
    /// ## Similar To
    /// - Erlang: `gen_server:handle_call(Message, From, State)` - `From` is sender PID, use `gen_server:reply(From, Reply)`
    /// - Akka: `receive { case msg => sender() ! reply }` - `sender()` is ActorRef, reply goes directly
    /// - Orleans: Grain method returning `Task<T>`
    /// - Restate: Exclusive handler with return value
    /// - Cloudflare: `fetch()` HTTP request handler
    ///
    /// ## Proto Definition
    /// Maps to: `rpc HandleRequest(HandleRequestRequest) returns (HandleRequestResponse)`
    ///
    /// ## Go-Style Signature
    /// Context is the first parameter (Go convention), followed by the message.
    ///
    /// ## Note
    /// For fire-and-forget events, use GenEvent instead of GenServer.
    ///
    /// ## Example
    /// ```rust,ignore
    /// async fn handle_request(
    ///     &mut self,
    ///     ctx: &ActorContext,
    ///     msg: Message,
    /// ) -> Result<(), BehaviorError> {
    ///     if !msg.sender_id.is_empty() {
    ///         let mut reply = Message { payload: b"response".to_vec(), ..Default::default() };
    ///         reply.receiver_id = msg.sender_id.clone();
    ///         reply.sender_id = msg.receiver_id.clone();
    ///         if !msg.correlation_id.is_empty() {
    ///             reply.correlation_id = msg.correlation_id.clone();
    ///         }
    ///         let actor_service = ctx.service_locator.get_actor_service().await?;
    ///         actor_service.send(&msg.sender_id, reply).await?;
    ///     }
    ///     Ok(())
    /// }
    /// ```
    async fn handle_request(
        &mut self,
        ctx: &crate::ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError>;

    /// Route message to appropriate handler based on MessageType
    ///
    /// This is a convenience method that Actor::handle_message can delegate to.
    /// It examines the message type and calls the appropriate handler.
    ///
    /// ## Default Implementation
    /// Routes based on MessageType:
    /// - `MessageType::Call` → `handle_request()` (the reply is sent for the caller)
    /// - `MessageType::Cast` → `handle_request()` (fire-and-forget: the result is ignored)
    /// - `MessageType::Info` → `UnsupportedMessage` (use GenEvent for events)
    ///
    /// ## Go-Style Signature
    /// Context is the first parameter (Go convention), followed by the message.
    ///
    /// ## Note
    /// GenServer handles Call and Cast messages. For events (Info), use GenEvent instead.
    async fn route_message(
        &mut self,
        ctx: &crate::ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        let msg_type = msg.message_type();
        trace_route_start(&msg, &msg_type)?;

        match msg_type {
            MessageType::Call => {
                // Capture what the reply needs before the message moves into the handler.
                let call = CallInfo::of(&msg);
                let result = self.handle_request(ctx, msg).await;
                settle_call(ctx, &call, result).await
            }
            MessageType::Cast => {
                // Fire-and-forget: the handler may reply or not, and its result is ignored.
                let message_id = msg.id.clone();
                let target = msg.receiver_id.clone();
                let _ = self.handle_request(ctx, msg).await;
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        "[ROUTE_MESSAGE] CAST handle_request completed: message_id={}, target_actor_id={}",
                        message_id, target
                    );
                }
                Ok(())
            }
            // GenServer handles calls and casts; events belong to GenEvent.
            MessageType::Info => Err(BehaviorError::UnsupportedMessage),
            _ => Ok(()),
        }
    }
}

/// Ids of a call, captured before the message moves into the handler.
pub(super) struct CallInfo {
    pub(super) message_id: String,
    pub(super) correlation_id: String,
    pub(super) sender_id: String,
    pub(super) receiver_id: String,
}

impl CallInfo {
    pub(super) fn of(msg: &Message) -> Self {
        Self {
            message_id: msg.id.clone(),
            correlation_id: msg.correlation_id.clone(),
            sender_id: msg.sender_id.clone(),
            receiver_id: msg.receiver_id.clone(),
        }
    }

    /// Whether a caller is waiting for a reply (it set both a sender and a correlation id).
    pub(super) fn expects_reply(&self) -> bool {
        !self.sender_id.is_empty() && !self.correlation_id.is_empty()
    }

    /// The reply that tells a caller its request failed, so it fails fast instead of timing out.
    pub(super) fn error_reply(&self, error: &str) -> Message {
        let payload = serde_json::json!({ "error": error, "success": false });
        Message {
            id: format!("res-{}", ulid::Ulid::new()),
            payload: serde_json::to_vec(&payload).unwrap_or_default(),
            message_type: "error_reply".to_string(),
            receiver_id: self.sender_id.clone(),
            sender_id: self.receiver_id.clone(),
            correlation_id: self.correlation_id.clone(),
            ..Default::default()
        }
    }
}

/// Logs the start of routing and rejects a message that an actor sent to itself.
pub(super) fn trace_route_start(
    msg: &Message,
    msg_type: &MessageType,
) -> Result<(), BehaviorError> {
    if !msg.sender_id.is_empty() {
        if msg.sender_id == msg.receiver_id {
            tracing::error!(
                "[ROUTE_MESSAGE] self-messaging detected: sender_id={}, target_actor_id={}, message_type={:?}",
                msg.sender_id, msg.receiver_id, msg_type
            );
            return Err(BehaviorError::ProcessingError(format!(
                "Self-messaging detected: actor {} cannot send message to itself",
                msg.sender_id
            )));
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                "[ROUTE_MESSAGE] START: message_id={}, sender={}, target_actor_id={}, message_type={:?}, message_type_str={}, correlation_id={}",
                msg.id, msg.sender_id, msg.receiver_id, msg_type, msg.message_type, msg.correlation_id
            );
        }
    } else if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
            "[ROUTE_MESSAGE] START: message_id={}, no sender (fire-and-forget), target_actor_id={}, message_type={:?}, message_type_str={}",
            msg.id, msg.receiver_id, msg_type, msg.message_type
        );
    }
    Ok(())
}

/// Finishes a call after its handler ran.
///
/// Erlang `gen_server` semantics: a failed handler sends an error reply to a waiting caller and
/// the actor keeps processing. Only when nobody is waiting is the error propagated to the
/// mailbox loop, where it may trigger a supervisor restart.
async fn settle_call(
    ctx: &crate::ActorContext,
    call: &CallInfo,
    result: Result<(), BehaviorError>,
) -> Result<(), BehaviorError> {
    match &result {
        Ok(()) => {
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    "[ROUTE_MESSAGE] Completed: message_id={}, target={}, correlation_id={}",
                    call.message_id,
                    call.receiver_id,
                    call.correlation_id
                );
            }
        }
        Err(e) => {
            tracing::warn!(
                "[ROUTE_MESSAGE] Failed: message_id={}, target={}, correlation_id={}, error={}",
                call.message_id,
                call.receiver_id,
                call.correlation_id,
                e
            );
            if !call.expects_reply() {
                return result;
            }
            let from_actor_id = ctx
                .self_ref()
                .map(|r| r.id().clone())
                .or_else(|| crate::ActorId::from_canonical(&call.receiver_id).ok());
            if let Some(actor_id) = from_actor_id {
                let _ = ctx
                    .send_reply(
                        Some(&call.correlation_id),
                        &call.sender_id,
                        actor_id,
                        call.error_reply(&e.to_string()),
                    )
                    .await;
            }
        }
    }
    Ok(())
}
