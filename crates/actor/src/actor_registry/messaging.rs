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
//!
//! `tell` is fire-and-forget; `ask` waits for a reply. Both check the sender's namespace
//! grant first, then deliver to the local mailbox or hand off to the `ActorService` (gRPC) for
//! an actor on another node. Messages whose type starts with `__` are framework control
//! signals and are refused here for ordinary callers.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_proto::common::v1::Message;
use ulid::Ulid;

use super::metrics::{AskFailure, TellReliableOutcome};
use super::{ActorRegistry, ActorRegistryError};
use crate::pending_asks::RegisterError;
use crate::{ActorId, PendingAsks, RequestContext, RequestContextExt};

/// What a restricted caller is told when a remote hop fails, whatever the transport said.
pub(crate) const REMOTE_HOP_FAILED: &str = "remote node is unavailable";

impl ActorRegistry {
    /// Routing metric handles for the tenant of `ctx` and the namespace of the target actor.
    ///
    /// The caller's own namespace is never a label (it is request input); a target scope that
    /// has no registered actor is counted under the shared `other` scope.
    pub(crate) fn scope_metrics(
        &self,
        ctx: &RequestContext,
        target: &ActorId,
    ) -> Arc<super::ScopeMetrics> {
        self.scoped_metrics
            .scope(ctx.tenant_id(), target.namespace())
    }

    /// Message types that may be used as labels in the scope of `ctx` and `namespace`.
    pub(crate) fn message_type_labels(
        &self,
        tenant_id: &str,
        namespace: &str,
    ) -> Arc<super::metrics::MessageTypeLabels> {
        self.scoped_metrics
            .scope(tenant_id, namespace)
            .message_types()
    }

    /// The error of a failed remote hop: one fixed text for every caller, since the transport
    /// text would reveal which node ids exist; the detail is logged. Rejected: a text that depends
    /// on the caller (admin or restricted), because the mapping to a status has no caller.
    pub fn remote_hop_error(target: &ActorId, error: impl std::fmt::Display) -> ActorRegistryError {
        tracing::debug!(target = %target, error = %error, "remote hop failed");
        ActorRegistryError::RemoteNodeUnavailable
    }

    /// Refuses a send or link whose target namespace the sender's grant does not cover.
    ///
    /// Decision: checked here on the sender side, before the lookup and before the remote hop, so
    /// the answer is identical for an existing and a missing target and a foreign node never sees
    /// the attempt. Rejected alternative: a per-registry global rule (it cannot tell guest code
    /// from the node's own sends).
    pub fn authorize_target_namespace(
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        if crate::actor_visibility::namespace_reachable_for_messaging(ctx, actor_id.namespace()) {
            Ok(())
        } else {
            Err(ActorRegistryError::NamespaceNotAllowed)
        }
    }

    /// Fire-and-forget send. A local actor gets the message in its mailbox; a remote one is
    /// reached through the [`ActorService`](crate::ActorService) with `ctx` in the gRPC metadata.
    /// `Ok` means "accepted", not "processed".
    ///
    /// Pass the same [`RequestContext`] you use for other scoped work (tenant from the JWT,
    /// namespace from the request). For internal fan-out use
    /// [`RequestContext::new_without_auth`] with the target's tenant and [`ActorId::namespace`].
    ///
    /// Control messages (`__` prefix: EXIT, DOWN, PING) are reserved for the framework: they
    /// take the unbounded control lane and drive supervision, so a caller cannot send one.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use plexspaces_actor::{ActorId, ActorRegistry, RequestContext};
    /// # use plexspaces_proto::common::v1::Message;
    /// # async fn demo(
    /// #     registry: &ActorRegistry, ctx: &RequestContext, target: &ActorId, msg: Message,
    /// # ) -> Result<(), Box<dyn std::error::Error>> {
    /// registry.tell(ctx, target, msg).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn tell(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<(), ActorRegistryError> {
        if crate::actor_monitor::is_ctrl_message(&message.message_type) {
            return Err(ActorRegistryError::InvalidOperation(
                "control messages are reserved for the framework",
            ));
        }
        self.tell_framework(ctx, actor_id, message).await
    }

    /// [`tell`](Self::tell) without the control-message check: the framework's own signals
    /// (link EXIT) travel this way.
    pub async fn tell_framework(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<(), ActorRegistryError> {
        Self::authorize_target_namespace(ctx, actor_id)?;
        if !crate::actor_visibility::claimed_sender_reachable_for_messaging(ctx, &message.sender_id)
        {
            return Err(ActorRegistryError::NamespaceNotAllowed);
        }
        let is_remote = self.is_remote(ctx, actor_id).await;

        let result = if is_remote {
            let svc = self.actor_service.read().await.clone();
            svc.send(ctx, actor_id.as_ref(), message)
                .await
                .map(|_| ())
                .map_err(|e| Self::remote_hop_error(actor_id, e))
        } else {
            self.dispatch_local_message(ctx, actor_id, message).await
        };

        self.scope_metrics(ctx, actor_id)
            .record_tell(result.is_ok());
        result
    }

    /// Store-and-forward tell: tries [`Self::tell`], and on any error (mailbox full, actor
    /// missing, network down) enqueues the message to `outbox_channel` for an `OutboxRelay` to
    /// retry later.
    ///
    /// Returns `Ok(true)` if delivered directly, `Ok(false)` if stored in the outbox, and `Err`
    /// only if both fail.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use plexspaces_actor::{ActorId, ActorRegistry, RequestContext};
    /// # use plexspaces_proto::common::v1::Message;
    /// # async fn demo(
    /// #     registry: &ActorRegistry, ctx: &RequestContext, target: &ActorId, msg: Message,
    /// #     outbox: &dyn plexspaces_channel::Channel,
    /// # ) -> Result<(), Box<dyn std::error::Error>> {
    /// let delivered_now = registry.tell_reliable(ctx, target, msg, outbox).await?;
    /// # let _ = delivered_now;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn tell_reliable(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
        outbox_channel: &dyn plexspaces_channel::Channel,
    ) -> Result<bool, ActorRegistryError> {
        match self.tell(ctx, actor_id, message.clone()).await {
            Ok(()) => {
                self.scope_metrics(ctx, actor_id)
                    .record_tell_reliable(TellReliableOutcome::Direct);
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
                        self.scope_metrics(ctx, actor_id)
                            .record_tell_reliable(TellReliableOutcome::Outbox);
                        Ok(false)
                    }
                    Err(channel_err) => {
                        self.scope_metrics(ctx, actor_id)
                            .record_tell_reliable(TellReliableOutcome::Failed);
                        Err(ActorRegistryError::SendFailed(format!(
                            "tell_reliable: direct delivery failed ({}), outbox fallback also failed ({})",
                            tell_err, channel_err
                        )))
                    }
                }
            }
        }
    }

    /// Like [`ActorRegistry::tell_reliable`], but the fallback is the node outbox: the message is
    /// stored durably under the actor's node and relayed with backoff, sooner when that node is
    /// seen reachable again. Delivery is at least once; see `OutboxService`.
    ///
    /// Returns `Ok(true)` if delivered directly, `Ok(false)` if stored in the outbox.
    /// Returns `Err` only if both paths fail (including a disabled outbox).
    pub async fn tell_reliable_via_service(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
        outbox: &dyn plexspaces_common::outbox_service::OutboxService,
    ) -> Result<bool, ActorRegistryError> {
        match self.tell(ctx, actor_id, message.clone()).await {
            Ok(()) => {
                self.scope_metrics(ctx, actor_id)
                    .record_tell_reliable(TellReliableOutcome::Direct);
                Ok(true)
            }
            Err(tell_err) if !tell_err.is_transient() => {
                self.scope_metrics(ctx, actor_id)
                    .record_tell_reliable(TellReliableOutcome::Failed);
                Err(tell_err)
            }
            Err(tell_err) => {
                tracing::debug!(
                    actor_id = %actor_id,
                    error = %tell_err,
                    "tell_reliable: direct delivery failed, falling back to the outbox service"
                );
                let mut outbox_msg = message;
                if outbox_msg.receiver_id.is_empty() {
                    outbox_msg.receiver_id = actor_id.to_string();
                }
                match outbox.enqueue(ctx, actor_id.node_id(), outbox_msg).await {
                    Ok(_) => {
                        self.scope_metrics(ctx, actor_id)
                            .record_tell_reliable(TellReliableOutcome::Outbox);
                        Ok(false)
                    }
                    Err(outbox_err) => {
                        self.scope_metrics(ctx, actor_id)
                            .record_tell_reliable(TellReliableOutcome::Failed);
                        Err(ActorRegistryError::SendFailed(format!(
                            "tell_reliable: direct delivery failed ({tell_err}), outbox fallback also failed ({outbox_err})"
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

    /// Sends a request and waits up to `timeout` for the reply.
    ///
    /// Local replies travel through a oneshot channel keyed by a fresh correlation id in
    /// `PendingAsks`; no actor object or mailbox is created for the caller.
    ///
    /// # Errors
    /// `Timeout` if no reply arrives in time, `ActorStopped` if the actor dropped the request,
    /// `TooManyAsksInFlight` when the tenant is at its pending-ask limit, `NamespaceNotAllowed`
    /// when the context may not reach the target, `InvalidOperation` for control messages or a
    /// reused correlation id, plus `RemoteNodeUnavailable` / `SendFailed` on delivery failure.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use std::time::Duration;
    /// # use plexspaces_actor::{ActorId, ActorRegistry, RequestContext};
    /// # use plexspaces_proto::common::v1::Message;
    /// # async fn demo(
    /// #     registry: &ActorRegistry, ctx: &RequestContext, target: &ActorId, request: Message,
    /// # ) -> Result<(), Box<dyn std::error::Error>> {
    /// let reply = registry.ask(ctx, target, request, Duration::from_secs(5)).await?;
    /// # let _ = reply;
    /// # Ok(())
    /// # }
    /// ```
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
        message: Message,
        timeout: Duration,
        correlation_id: String,
    ) -> Result<Message, ActorRegistryError> {
        if crate::actor_monitor::is_ctrl_message(&message.message_type) {
            return Err(ActorRegistryError::InvalidOperation(
                "control messages are reserved for the framework",
            ));
        }
        self.ask_framework(ctx, actor_id, message, timeout, correlation_id)
            .await
    }

    /// [`ask_with_sender`](Self::ask_with_sender) without the control-message check: the
    /// framework's own probes (`__PING__`) travel this way.
    pub async fn ask_framework(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        mut message: Message,
        timeout: Duration,
        correlation_id: String,
    ) -> Result<Message, ActorRegistryError> {
        Self::authorize_target_namespace(ctx, actor_id)?;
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
                .map_err(|e| Self::remote_hop_error(actor_id, e));
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let rx = self
            .pending_asks
            .register(correlation_id.clone(), ctx.tenant_id(), timeout)
            .map_err(|e| match e {
                RegisterError::TooManyPending => ActorRegistryError::TooManyAsksInFlight,
                RegisterError::DuplicateCorrelationId => {
                    ActorRegistryError::InvalidOperation("correlation id already in flight")
                }
            })?;
        if let Err(err) = self.dispatch_local_message(ctx, actor_id, message).await {
            self.pending_asks.cancel(&correlation_id);
            self.scope_metrics(ctx, actor_id)
                .record_ask_failure(AskFailure::Dispatch);
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => {
                // The entry is dropped without a reply by the asked actor's loop (a stop that
                // cancelled or aborted its handler) or by the expiry sweep, which can run before
                // this call's own timer when dispatch was slow: past the deadline it is a timeout.
                if tokio::time::Instant::now() >= deadline {
                    self.scope_metrics(ctx, actor_id)
                        .record_ask_failure(AskFailure::Timeout);
                    return Err(ActorRegistryError::Timeout);
                }
                self.scope_metrics(ctx, actor_id)
                    .record_ask_failure(AskFailure::ChannelClosed);
                Err(ActorRegistryError::ActorStopped)
            }
            Err(_) => {
                self.pending_asks.cancel(&correlation_id);
                self.scope_metrics(ctx, actor_id)
                    .record_ask_failure(AskFailure::Timeout);
                Err(ActorRegistryError::Timeout)
            }
        }
    }

    /// The table of in-flight asks, so an actor's loop can fail the ask of a message it will
    /// never answer.
    pub(crate) fn pending_asks_handle(&self) -> Arc<PendingAsks> {
        Arc::clone(&self.pending_asks)
    }

    /// Starts the background sweep that expires stale `PendingAsks`. Call once at node startup.
    pub fn start_pending_asks_gc(registry: Arc<Self>) {
        PendingAsks::start_gc(&registry.pending_asks);
    }
}
