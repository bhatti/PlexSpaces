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
use crate::ActorRegistry;
use std::sync::Arc;
use tracing::Instrument;

impl ActorRef {
    /// Sends `message` without waiting for a reply (fire-and-forget).
    ///
    /// `ctx` is the caller's [`crate::RequestContext`] (tenant and namespace come from the
    /// request, not from fields on [`Message`]); it is checked as in
    /// [`ActorRegistry::tell`](crate::ActorRegistry::tell). A local actor gets a direct mailbox
    /// enqueue; others go through the registry. Also accepts a `plexspaces_channel::mailbox::Message`.
    ///
    /// # Examples
    /// ```rust,ignore
    /// actor_ref.tell(&ctx, message).await?;
    /// ```
    pub async fn tell(
        &self,
        ctx: &crate::RequestContext,
        message: impl Into<Message>,
    ) -> Result<(), ActorRefError> {
        self.tell_impl(ctx, message.into()).await
    }

    /// Shared by the inherent `tell` and the `MessageSender` impl.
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
        self.dispatch_tell(ctx, &mut message).instrument(span).await
    }

    /// Routes the message by where the actor lives. The 400-byte message is passed by `&mut`
    /// through these hops (a by-value hop copies it into every nested future) and moved out once,
    /// at the call that consumes it.
    async fn dispatch_tell(
        &self,
        ctx: &crate::RequestContext,
        message: &mut Message,
    ) -> Result<(), ActorRefError> {
        match &self.inner {
            ActorRefInner::Local {
                mailbox,
                visibility,
                ..
            } => self.tell_local(ctx, mailbox, visibility, message).await,
            // The routed and remote paths are boxed: the registry's send chain is several times
            // larger than the mailbox enqueue, and inline it would size every local tell (which
            // `MessageSender` boxes and copies per delivery) after the rare path.
            ActorRefInner::Routed { visibility, .. } => {
                let registry = self.routing_registry()?;
                Box::pin(self.tell_routed(ctx, &registry, visibility, message)).await
            }
            ActorRefInner::Remote {
                node_id,
                visibility,
                ..
            } => {
                let registry = self.routing_registry()?;
                Box::pin(self.tell_remote(ctx, node_id, &registry, visibility, message)).await
            }
        }
    }

    /// Trace-logs self-messaging and debug-logs a message addressed to a different receiver
    /// (can be intentional, so not an error).
    fn log_tell_anomalies(&self, message: &Message) {
        if !message.sender_id.is_empty()
            && self.id == message.sender_id
            && tracing::enabled!(tracing::Level::TRACE)
        {
            tracing::trace!(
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

    /// Namespace-grant and visibility checks shared by all delivery paths.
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

    /// Enqueues in the local mailbox and records routing metrics.
    async fn tell_local(
        &self,
        ctx: &crate::RequestContext,
        mailbox: &Mailbox,
        visibility: &ActorVisibility,
        message: &mut Message,
    ) -> Result<(), ActorRefError> {
        self.enforce_visibility(ctx, visibility)?;
        // The routed path gets this check from `ActorRegistry::tell`.
        if !crate::actor_visibility::claimed_sender_reachable_for_messaging(ctx, &message.sender_id)
        {
            return Err(ActorRefError::NamespaceNotAllowed);
        }
        let scope = self
            .local_registry()
            .map(|registry| registry.scope_metrics(ctx, &self.id));
        let start = scope.as_ref().and_then(|scope| scope.start_routing_clock());

        let result = mailbox.send(std::mem::take(message)).await;
        let result = result.map_err(|e| match e {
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
        if let Some(scope) = scope {
            self.record_routing(&scope, start, &result);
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
        message: &mut Message,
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
        message: &mut Message,
    ) -> Result<(), ActorRefError> {
        let scope = registry.scope_metrics(ctx, &self.id);
        let start = scope.start_routing_clock();
        self.enforce_visibility(ctx, visibility)?;

        let result = registry
            .tell(ctx, &self.id, std::mem::take(message))
            .await
            .map_err(|e| ActorRefError::SendFailed(e.to_string()));
        self.record_routing(&scope, start, &result);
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
        scope: &crate::actor_registry::ScopeMetrics,
        start: Option<std::time::Instant>,
        result: &Result<(), ActorRefError>,
    ) {
        scope.record_routed(start);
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
