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

/// Request/reply behavior (Erlang `gen_server:call`): the caller waits for an answer.
///
/// Implement [`Actor::handle_message`] to call [`Self::route_message`], and put your logic in
/// [`Self::handle_request`]. A `call` message expects a reply; a `cast` message is
/// fire-and-forget. For events with no reply use `GenEvent`. In application code the SDK macro
/// `#[gen_server_actor]` writes this boilerplate for you.
///
/// # Examples
/// ```rust,no_run
/// use async_trait::async_trait;
/// use plexspaces_actor::{Actor, ActorContext, BehaviorError, BehaviorType, GenServer};
/// use plexspaces_proto::common::v1::Message;
///
/// struct Echo;
///
/// #[async_trait]
/// impl Actor for Echo {
///     async fn handle_message(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
///         self.route_message(ctx, msg).await
///     }
///     fn behavior_type(&self) -> BehaviorType {
///         BehaviorType::GenServer
///     }
/// }
///
/// #[async_trait]
/// impl GenServer for Echo {
///     async fn handle_request(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
///         let reply = Message { payload: msg.payload.clone(), ..Default::default() };
///         let correlation = (!msg.correlation_id.is_empty()).then_some(msg.correlation_id.as_str());
///         ctx.send_reply(correlation, &msg.sender_id, ctx.actor_id().clone(), reply)
///             .await
///             .map_err(|e| BehaviorError::ProcessingError(e.to_string()))
///     }
/// }
/// ```
#[async_trait]
pub trait GenServer: Actor {
    /// Handles one `call` or `cast` message.
    ///
    /// The reply is not returned: send it with `ctx.send_reply(...)`, addressed to
    /// `msg.sender_id` with `msg.correlation_id` so the caller can match it. Return `Err` to
    /// fail the request: a waiting caller then gets an error reply and the actor keeps
    /// running (see [`Self::route_message`]).
    async fn handle_request(
        &mut self,
        ctx: &crate::ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError>;

    /// Routes a message by its type; call it from [`Actor::handle_message`].
    ///
    /// - `call`: runs `handle_request`; if it fails, a waiting caller gets an error reply.
    /// - `cast`: runs `handle_request` and ignores its result.
    /// - `info`: `UnsupportedMessage` (events belong to `GenEvent`).
    /// - A message whose sender is the actor itself is rejected with `ProcessingError`.
    async fn route_message(
        &mut self,
        ctx: &crate::ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        let msg_type = msg.message_type();
        trace_route_start(&msg, &msg_type)?;

        match msg_type {
            MessageType::Call => {
                // The message moves into the handler, so keep the ids the error reply needs.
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
            id: crate::actor_ref::prefixed_ulid("res-"),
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
