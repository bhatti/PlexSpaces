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

//! Fire-and-forget delivery.

use plexspaces_channel::mailbox::Mailbox;
use plexspaces_proto::actor::v1::ActorVisibility;
use plexspaces_proto::common::v1::Message;

use plexspaces_channel::mailbox::MailboxError;

use super::error::ActorRefError;
use super::reference::{ActorRef, ActorRefInner};
use super::request_id::ensure_request_id;
use crate::{ActorId, ActorRegistry};
use std::sync::Arc;
use tracing::Instrument;

impl ActorRef {
    /// Send a message to this actor (fire-and-forget)
    ///
    /// ## Purpose
    /// Unified `tell()` pattern that supports both local and remote actors.
    ///
    /// ## Arguments
    /// * `ctx` - Caller's [`crate::RequestContext`] (same tenant/namespace semantics as
    ///   [`ActorRegistry::tell`](crate::ActorRegistry::tell): JWT-derived tenant and
    ///   request-scoped namespace from gRPC/HTTP middleware, not fields on [`Message`].
    /// * `message` - Message to send
    ///
    /// ## Returns
    /// Ok(()) if message was sent successfully
    ///
    /// ## How It Works
    /// - **Local actors**: Direct mailbox delivery (fast, microseconds)
    /// - **Remote actors**: Uses gRPC client (network, milliseconds)
    ///
    /// ## Reply routing
    ///
    /// Replies addressed to a temporary-sender ActorId are intercepted in
    /// `ActorRegistry::dispatch_local_message` before any mailbox lookup.
    /// `PendingAsks::resolve()` delivers the reply directly to the waiting oneshot
    /// channel registered by `ask()`. Normal messages are delivered to the mailbox.
    ///
    /// ## Examples
    /// ```rust,ignore
    /// // Send message (works for local and remote)
    /// actor_ref.tell(&ctx, message).await?;
    ///
    /// // Also accepts mailbox Message directly (no .to_proto() needed)
    /// let msg = plexspaces_channel::mailbox::Message::json(&data)?.with_message_type("foo");
    /// actor_ref.tell(&ctx, msg).await?;
    /// ```
    pub async fn tell(
        &self,
        ctx: &crate::RequestContext,
        message: impl Into<Message>,
    ) -> Result<(), ActorRefError> {
        self.tell_impl(ctx, message.into()).await
    }

    /// Internal implementation of tell() - used by both inherent method and MessageSender trait
    pub(super) async fn tell_impl(
        &self,
        ctx: &crate::RequestContext,
        mut message: Message,
    ) -> Result<(), ActorRefError> {
        ensure_request_id(&mut message);
        self.log_tell_anomalies(&message);

        let span = tracing::span!(
            tracing::Level::TRACE,
            "actor_ref.tell",
            actor_id = %self.id,
            message_type = %message.message_type,
            sender = ?message.sender_id,
            receiver = %message.receiver_id,
            correlation_id = ?message.correlation_id
        );
        // `instrument` enters the span on each poll; a held `enter()` guard would stay entered
        // across awaits and leak into whatever the executor polls next.
        self.dispatch_tell(ctx, message).instrument(span).await
    }

    /// Routes the message by where the actor lives.
    async fn dispatch_tell(
        &self,
        ctx: &crate::RequestContext,
        message: Message,
    ) -> Result<(), ActorRefError> {
        match &self.inner {
            ActorRefInner::Local {
                mailbox,
                visibility,
                ..
            } => self.tell_local(ctx, mailbox, visibility, message).await,
            ActorRefInner::Routed { visibility, .. } => {
                let registry = self.routing_registry()?;
                self.tell_routed(ctx, &registry, visibility, message).await
            }
            ActorRefInner::Remote {
                node_id,
                visibility,
                ..
            } => {
                let registry = self.routing_registry()?;
                self.tell_remote(ctx, node_id, &registry, visibility, message)
                    .await
            }
        }
    }

    /// Debug-logs self-messaging and warns when the message is addressed to another actor
    /// (it may be routed elsewhere on purpose, so this is not an error).
    fn log_tell_anomalies(&self, message: &Message) {
        if !message.sender_id.is_empty()
            && self.id == message.sender_id
            && tracing::enabled!(tracing::Level::DEBUG)
        {
            tracing::debug!(
                message_id = %message.id,
                sender_id = %message.sender_id,
                receiver_id = %self.id,
                message_type = %message.message_type,
                correlation_id = ?message.correlation_id,
                "ActorRef::tell: self-messaging detected"
            );
        }
        if self.id != message.receiver_id && tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                receiver_id = %message.receiver_id,
                actor_ref_id = %self.id,
                message_type = %message.message_type,
                "ActorRef::tell: message is addressed to another receiver"
            );
        }
    }

    /// Visibility check shared by the local and remote paths.
    fn enforce_visibility(
        &self,
        ctx: &crate::RequestContext,
        visibility: &ActorVisibility,
    ) -> Result<(), ActorRefError> {
        // The grant check comes first: a refused namespace never reaches the visibility text.
        if !crate::actor_visibility::namespace_reachable_for_messaging(ctx, self.namespace()) {
            return Err(ActorRefError::NamespaceNotAllowed);
        }
        crate::actor_visibility::enforce_visibility_for_actor_ref_messaging(
            ctx,
            self.tenant_id(),
            self.namespace(),
            visibility.clone(),
        )
        .map_err(ActorRefError::VisibilityDenied)
    }

    /// Delivers to the local mailbox and records routing metrics.
    async fn tell_local(
        &self,
        ctx: &crate::RequestContext,
        mailbox: &Mailbox,
        visibility: &ActorVisibility,
        message: Message,
    ) -> Result<(), ActorRefError> {
        let start = std::time::Instant::now();
        self.enforce_visibility(ctx, visibility)?;
        // The routed path gets this check from `ActorRegistry::tell`.
        if !crate::actor_visibility::claimed_sender_reachable_for_messaging(ctx, &message.sender_id)
        {
            return Err(ActorRefError::NamespaceNotAllowed);
        }
        let registry = self.local_registry();

        let result = mailbox.send(message).await.map_err(|e| match e {
            MailboxError::Full {
                depth,
                capacity,
                retry_after_ms,
            } => ActorRefError::MailboxFull {
                depth,
                capacity,
                retry_after_ms,
            },
            MailboxError::Closed(message) => ActorRefError::ActorStopping(message),
            other => {
                tracing::error!(
                    actor_ref_id = %self.id,
                    error = %other,
                    "Mailbox send failed"
                );
                ActorRefError::SendFailed(format!("Mailbox send failed: {}", other))
            }
        });
        if let Some(registry) = registry {
            self.record_routing(ctx, &registry, start, &result);
        }
        result
    }

    /// Forwards to the target node through the registry and records routing metrics.
    ///
    /// A remote reference that points at the local node is a construction error, reported
    /// before any routing is attempted.
    async fn tell_remote(
        &self,
        ctx: &crate::RequestContext,
        node_id: &str,
        registry: &ActorRegistry,
        visibility: &ActorVisibility,
        message: Message,
    ) -> Result<(), ActorRefError> {
        let local_node_id = registry.local_node_id();
        if local_node_id == node_id {
            return Err(ActorRefError::SendFailed(format!(
                "Invalid Remote ActorRef: node_id={} matches local_node_id={}. Use ActorRef::local() for local actors, not ActorRef::remote() with local node_id.",
                node_id, local_node_id
            )));
        }
        self.tell_routed(ctx, registry, visibility, message).await
    }

    /// Sends through the registry, which delivers locally (activating a passivated virtual
    /// actor first) or forwards to the actor's node, and records routing metrics.
    async fn tell_routed(
        &self,
        ctx: &crate::RequestContext,
        registry: &ActorRegistry,
        visibility: &ActorVisibility,
        message: Message,
    ) -> Result<(), ActorRefError> {
        let start = std::time::Instant::now();
        self.enforce_visibility(ctx, visibility)?;

        let target_id = ActorId::from_canonical(self.id.as_ref()).map_err(|e| {
            ActorRefError::InvalidActorId(format!("Invalid actor ID '{}': {}", self.id, e))
        })?;
        let result = registry
            .tell(ctx, &target_id, message)
            .await
            .map_err(|e| ActorRefError::SendFailed(e.to_string()));
        self.record_routing(ctx, registry, start, &result);
        result
    }

    /// The registry of a local reference, if it is still alive.
    fn local_registry(&self) -> Option<Arc<ActorRegistry>> {
        match &self.inner {
            ActorRefInner::Local { registry, .. } => registry.upgrade(),
            _ => None,
        }
    }

    /// Records the routing metrics for one delivery attempt in the caller's scope.
    fn record_routing(
        &self,
        ctx: &crate::RequestContext,
        registry: &ActorRegistry,
        start: std::time::Instant,
        result: &Result<(), ActorRefError>,
    ) {
        let scope = registry.scope_metrics(ctx, &self.id);
        scope.record_routed(start.elapsed());
        if let Err(error) = result {
            scope.record_message_failed(error.reason());
            if matches!(error, ActorRefError::ActorStopping(_)) {
                // Expected during passivation and eviction: the registry re-delivers the message
                // to a fresh incarnation.
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(actor_id = %self.id, "Message refused by a draining actor");
                }
            } else {
                tracing::error!(actor_id = %self.id, reason = error.reason(), error = %error, "Message routing failed");
            }
        }
    }
}
