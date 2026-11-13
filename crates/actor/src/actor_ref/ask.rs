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

//! Request-reply delivery.

use std::time::Duration;

use plexspaces_proto::common::v1::Message;

use super::error::ActorRefError;
use super::reference::ActorRef;
use super::request_id::ensure_request_id;
use crate::actor_registry::ActorRegistryError;
use crate::{ActorId, RequestContextExt};
use tracing::Instrument;

impl ActorRef {
    /// Send a message and wait for a reply (request-reply pattern)
    ///
    /// ## Purpose
    /// Unified `ask()` pattern that supports both local and remote actors.
    /// No ActorContext required - ActorRef is self-contained.
    ///
    /// ## Arguments
    /// * `message` - Request message to send
    /// * `timeout` - Maximum time to wait for reply
    ///
    /// ## Returns
    /// Reply message from the actor, or `ActorRefError::Timeout` if no reply received
    ///
    /// ## How It Works
    ///
    /// ### Request Phase
    /// 1. Generates a ULID `correlation_id` for this request.
    /// 2. Registers a oneshot channel in `PendingAsks` keyed by `correlation_id`.
    /// 3. Sets `sender_id` to a virtual temporary-sender `ActorId` (no live actor created).
    /// 4. Dispatches the request to the target actor's mailbox (local) or via gRPC AskReply (remote).
    ///
    /// ### Reply Delivery Phase
    /// 1. The target actor calls `ctx.send_reply()`, routing the reply to the temporary-sender id.
    /// 2. `ActorRegistry::dispatch_local_message` intercepts: `ActorId::is_temporary_sender()` → true.
    /// 3. `PendingAsks::resolve(correlation_id, reply)` fires the oneshot channel.
    /// 4. `ask()` receives the reply via `rx.await`.
    ///
    /// ### Waiting Phase
    /// Awaits the oneshot receiver with `tokio::time::timeout`. On expiry: `PendingAsks::cancel()`
    /// is called and `ActorRefError::Timeout` is returned.
    ///
    /// ## Examples
    /// ```rust,ignore
    /// // Send request and wait for reply (works for local and remote)
    /// let request = create_test_message(b"get_state".to_vec());
    /// let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
    /// println!("Received: {:?}", reply.payload);
    /// ```
    ///
    /// ## Errors
    /// - `ActorRefError::Timeout` - No reply received within timeout
    /// - `ActorRefError::SendFailed` - Failed to send request message
    /// - `ActorRefError::ActorTerminated` - Actor terminated before reply
    ///
    /// ## Arguments
    /// * `ctx` - Caller's [`crate::RequestContext`] (JWT / gRPC / HTTP boundary), same as [`Self::tell`].
    pub async fn ask(
        &self,
        ctx: &crate::RequestContext,
        mut message: Message,
        timeout: Duration,
    ) -> Result<Message, ActorRefError> {
        let message_type = message.message_type.clone();
        let start = std::time::Instant::now();

        let span = tracing::span!(
            tracing::Level::TRACE,
            "actor_ref.ask",
            actor_id = %self.id,
            message_type = %message_type,
            timeout_secs = timeout.as_secs(),
            sender = ?message.sender_id,
            receiver = %message.receiver_id
        );

        ensure_request_id(&mut message);
        let target_actor_id = self.address_ask(&mut message)?;

        // `instrument` enters the span on each poll; a held `enter()` guard would stay entered
        // across awaits.
        let registry = self.routing_registry()?;
        let result = registry
            .ask(ctx, &target_actor_id, message, timeout)
            .instrument(span)
            .await
            .map_err(|e| ask_error_from_registry(e, &target_actor_id));

        self.record_ask_outcome(ctx, &registry, start.elapsed(), &result);
        result
    }

    /// Resolves and stamps the receiver of an ask (the message's own receiver, else this
    /// reference) and rejects an actor asking itself, which could never be answered.
    fn address_ask(&self, message: &mut Message) -> Result<ActorId, ActorRefError> {
        let target = if message.receiver_id.is_empty() {
            self.id.clone()
        } else {
            ActorId::from_canonical(&message.receiver_id).map_err(|e| {
                ActorRefError::SendFailed(format!(
                    "Invalid canonical ActorId '{}': {}",
                    message.receiver_id, e
                ))
            })?
        };
        message.receiver_id = target.to_string();

        if !message.sender_id.is_empty() && target == message.sender_id {
            tracing::error!(
                message_id = %message.id,
                sender_id = %message.sender_id,
                receiver_id = %target,
                message_type = %message.message_type,
                correlation_id = ?message.correlation_id,
                "ActorRef::ask: self-ask detected, actor {} cannot ask itself (message_id={})",
                target, message.id
            );
            return Err(ActorRefError::SendFailed(format!(
                "Self-ask detected: actor {} cannot ask itself (message_id={})",
                target, message.id
            )));
        }
        Ok(target)
    }

    /// Counts one completed ask (and its failure cause) in the caller's scope.
    fn record_ask_outcome(
        &self,
        ctx: &crate::RequestContext,
        registry: &crate::ActorRegistry,
        duration: Duration,
        result: &Result<Message, ActorRefError>,
    ) {
        registry.scope_metrics(ctx, &self.id).record_ask(result.is_ok());
        match result {
            Ok(_) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(duration_ms = duration.as_millis(), "Ask succeeded");
                }
            }
            Err(e) => {
                metrics::counter!("plexspaces_actor_ref_ask_errors_total",
                    "tenant_id" => ctx.tenant_id().to_string(),
                    "namespace" => ctx.namespace().to_string(),
                    "reason" => e.reason()
                )
                .increment(1);
                tracing::error!(error = %e, duration_ms = duration.as_millis(), "Ask failed");
            }
        }
    }
}

/// Maps a registry ask failure onto the reference-level error.
///
/// A not-found target id that does not parse falls back to a placeholder id and finally to
/// the ask target itself, so the error always names an actor.
pub(super) fn ask_error_from_registry(
    error: ActorRegistryError,
    target: &ActorId,
) -> ActorRefError {
    match error {
        ActorRegistryError::Timeout => ActorRefError::Timeout,
        ActorRegistryError::ActorNotFound(id) => {
            ActorRefError::ActorNotFound(ActorId::from_canonical(&id).unwrap_or_else(|_| {
                ActorId::new(&id, "unknown", "default", "unknown")
                    .unwrap_or_else(|_| target.clone())
            }))
        }
        other => ActorRefError::SendFailed(other.to_string()),
    }
}
