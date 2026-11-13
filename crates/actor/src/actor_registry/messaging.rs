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

//! Public tell/ask entry points with local/remote routing.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_proto::common::v1::Message;
use ulid::Ulid;

use super::metrics::{AskFailure, TellReliableOutcome};
use super::{ActorRegistry, ActorRegistryError};
use crate::{ActorId, PendingAsks, RequestContext, RequestContextExt};

impl ActorRegistry {
    /// Routing metric handles for the tenant of `ctx` and the namespace of the target actor.
    ///
    /// The caller's own namespace is never a label (it is request input); a target scope that
    /// has no registered actor is counted under the shared `other` scope.
    pub(crate) fn scope_metrics(&self, ctx: &RequestContext, target: &ActorId) -> Arc<super::ScopeMetrics> {
        self.scoped_metrics.scope(ctx.tenant_id(), target.namespace())
    }

    /// Message types that may be used as labels in the scope of `ctx` and `namespace`.
    pub(crate) fn message_type_labels(
        &self,
        tenant_id: &str,
        namespace: &str,
    ) -> Arc<super::metrics::MessageTypeLabels> {
        self.scoped_metrics.scope(tenant_id, namespace).message_types()
    }

    /// Sends a message to an actor, routing locally or remotely as needed.
    ///
    /// If the actor's node_id matches the local node, dispatches via the local
    /// mailbox (fast path). If the actor is on a different node and [`ActorService`](crate::ActorService)
    /// has been wired up, routes via gRPC with `ctx` attached to outbound metadata
    /// (same pattern as [`Self::ask`]). Returns an error if the actor is not found
    /// locally and no [`ActorService`](crate::ActorService) is available.
    ///
    /// Callers must pass the same [`RequestContext`] they use for other scoped work
    /// (JWT-derived tenant when auth is enabled; namespace from the request boundary
    /// or WASM application scope). For framework-internal fan-out where only the
    /// target namespace is known, use [`RequestContext::new_without_auth`] with the
    /// appropriate tenant and [`ActorId::namespace`].
    pub async fn tell(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<(), ActorRegistryError> {
        let is_remote = self.is_remote(ctx, actor_id).await;

        let result = if is_remote {
            // Remote node: route via ActorService (gRPC).
            let svc = self.actor_service.read().await.clone();
            svc.send(ctx, actor_id.as_ref(), message)
                .await
                .map(|_| ())
                .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))
        } else {
            self.dispatch_local_message(ctx, actor_id, message).await
        };

        self.scope_metrics(ctx, actor_id).record_tell(result.is_ok());
        result
    }

    /// Store-and-forward tell: tries direct delivery first, falls back to
    /// an outbox channel on failure.
    ///
    /// Fast path: `tell()` delivers directly to the actor's mailbox (local or remote).
    /// Fallback: on any error (mailbox full, actor not found, network failure),
    /// the message is enqueued to the provided `outbox_channel` for asynchronous
    /// retry by an `OutboxRelay`.
    ///
    /// Returns `Ok(true)` if delivered directly, `Ok(false)` if stored in outbox.
    /// Returns `Err` only if both paths fail.
    pub async fn tell_reliable(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
        outbox_channel: &dyn plexspaces_channel::Channel,
    ) -> Result<bool, ActorRegistryError> {
        match self.tell(ctx, actor_id, message.clone()).await {
            Ok(()) => {
                self.scope_metrics(ctx, actor_id).record_tell_reliable(TellReliableOutcome::Direct);
                Ok(true)
            }
            Err(tell_err) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %actor_id,
                        error = %tell_err,
                        "tell_reliable: direct delivery failed, falling back to outbox"
                    );
                }

                let mut outbox_msg = message;
                if outbox_msg.receiver_id.is_empty() {
                    outbox_msg.receiver_id = actor_id.to_string();
                }

                match outbox_channel.send(outbox_msg).await {
                    Ok(_msg_id) => {
                        self.scope_metrics(ctx, actor_id).record_tell_reliable(TellReliableOutcome::Outbox);
                        Ok(false)
                    }
                    Err(channel_err) => {
                        self.scope_metrics(ctx, actor_id).record_tell_reliable(TellReliableOutcome::Failed);
                        Err(ActorRegistryError::SendFailed(format!(
                            "tell_reliable: direct delivery failed ({}), outbox fallback also failed ({})",
                            tell_err, channel_err
                        )))
                    }
                }
            }
        }
    }

    /// Whether `actor_id` must be reached through the actor service rather than a local
    /// mailbox: it names another node and has no local sender in the caller's tenant.
    ///
    /// The local-sender check covers aliased actors that carry a remote-looking node id but
    /// are backed by a local sender. `tell` and `ask` share this single routing rule.
    async fn is_remote(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        !actor_id.is_on_node(&self.local_node_id) && !self.is_actor_activated(ctx, actor_id).await
    }

    /// Sends a request and waits for the reply.
    ///
    /// Local replies travel through a oneshot channel keyed by a fresh correlation id in
    /// `PendingAsks`; no actor object or mailbox is created for the caller.
    pub async fn ask(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
        timeout: Duration,
    ) -> Result<Message, ActorRegistryError> {
        self.ask_with_sender(ctx, actor_id, message, timeout, Ulid::new().to_string())
            .await
    }

    /// Ask with a caller-supplied correlation id, so one logical operation (shard-group
    /// fanout) can run N concurrent asks that each own a correlation id.
    ///
    /// `message.sender_id` and `message.correlation_id` are set here; `message.receiver_id`
    /// defaults to `actor_id`.
    pub async fn ask_with_sender(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        mut message: Message,
        timeout: Duration,
        correlation_id: String,
    ) -> Result<Message, ActorRegistryError> {
        let temp_sender_id =
            ActorId::temporary_sender(&correlation_id, ctx.namespace(), &self.local_node_id)
                .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;

        message.sender_id = temp_sender_id.to_string();
        message.correlation_id = correlation_id.clone();
        if message.receiver_id.is_empty() {
            message.receiver_id = actor_id.to_string();
        }

        if self.is_remote(ctx, actor_id).await {
            let svc = self.actor_service.read().await.clone();
            return svc
                .send_and_wait(ctx, actor_id.as_ref(), message, Some(timeout))
                .await
                .map_err(|e| ActorRegistryError::SendFailed(e.to_string()));
        }

        let rx = self
            .pending_asks
            .register(correlation_id.clone(), ctx.tenant_id(), timeout)
            .map_err(|_| ActorRegistryError::TooManyAsksInFlight)?;
        if let Err(err) = self.dispatch_local_message(ctx, actor_id, message).await {
            self.pending_asks.cancel(&correlation_id);
            self.scope_metrics(ctx, actor_id).record_ask_failure(AskFailure::Dispatch);
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => {
                self.scope_metrics(ctx, actor_id).record_ask_failure(AskFailure::ChannelClosed);
                Err(ActorRegistryError::SendFailed(
                    "ask() reply channel closed before reply arrived".to_string(),
                ))
            }
            Err(_) => {
                self.pending_asks.cancel(&correlation_id);
                self.scope_metrics(ctx, actor_id).record_ask_failure(AskFailure::Timeout);
                Err(ActorRegistryError::Timeout)
            }
        }
    }

    /// Start the background GC task for `PendingAsks`.
    ///
    /// Delegates to `PendingAsks::start_gc()`. Call once at node startup.
    pub fn start_pending_asks_gc(registry: Arc<Self>) {
        PendingAsks::start_gc(&registry.pending_asks);
    }
}
