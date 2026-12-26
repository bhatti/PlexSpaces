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
use super::remote_delivery::SpillKey;
use crate::actor_context::ActorSendError;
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

    /// Control messages (`__` prefix) are reserved for the framework.
    fn reject_control_message(message: &Message) -> Result<(), ActorRegistryError> {
        if crate::actor_monitor::is_ctrl_message(&message.message_type) {
            return Err(ActorRegistryError::InvalidOperation(
                "control messages are reserved for the framework",
            ));
        }
        Ok(())
    }

    /// Namespace-grant checks of the target and of the claimed sender, before any hop.
    fn authorize_send(
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: &Message,
    ) -> Result<(), ActorRegistryError> {
        Self::authorize_target_namespace(ctx, actor_id)?;
        if !crate::actor_visibility::claimed_sender_reachable_for_messaging(ctx, &message.sender_id)
        {
            return Err(ActorRegistryError::NamespaceNotAllowed);
        }
        Ok(())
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
    pub fn tell<'a>(
        &'a self,
        ctx: &'a RequestContext,
        actor_id: &'a ActorId,
        message: Message,
    ) -> impl std::future::Future<Output = Result<(), ActorRegistryError>> + 'a {
        self.send_checked(ctx, actor_id, message, false)
    }

    /// [`tell`](Self::tell) without the control-message check: the framework's own signals
    /// (link EXIT) travel this way.
    pub fn tell_framework<'a>(
        &'a self,
        ctx: &'a RequestContext,
        actor_id: &'a ActorId,
        message: Message,
    ) -> impl std::future::Future<Output = Result<(), ActorRegistryError>> + 'a {
        self.send_checked(ctx, actor_id, message, true)
    }

    /// The one send implementation. The public entry points return this future directly instead
    /// of wrapping it in `async fn`s: each wrapper would hold its own copy of the 400-byte message.
    async fn send_checked(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        mut message: Message,
        framework: bool,
    ) -> Result<(), ActorRegistryError> {
        if !framework {
            Self::reject_control_message(&message)?;
        }
        Self::authorize_send(ctx, actor_id, &message)?;
        let is_remote = self.is_remote(ctx, actor_id).await;

        let result = if is_remote {
            // Boxed: a remote hop is not the local hot path, and inline it would enlarge the
            // future of every local send and reply.
            match Box::pin(self.remote_hop(ctx, actor_id, std::mem::take(&mut message))).await {
                Hop::Delivered => Ok(()),
                // One fixed error for every failed hop: see `remote_hop`.
                Hop::Unreachable | Hop::Rejected(_) => Err(ActorRegistryError::RemoteNodeUnavailable),
            }
        } else {
            self.dispatch_local_message(ctx, actor_id, &mut message).await
        };

        self.scope_metrics(ctx, actor_id)
            .record_tell(result.is_ok());
        result
    }

    /// One remote hop, guarded by the node's circuit breaker: an open circuit fails at once
    /// without a connection attempt. Only an unreachable node counts against the circuit; an
    /// answer about the actor (even a refusal) means the node is up.
    async fn remote_hop(&self, ctx: &RequestContext, actor_id: &ActorId, message: Message) -> Hop {
        let Some(probe) = self.remote_delivery.admit(actor_id.node_id()).await else {
            return Hop::Unreachable;
        };
        let svc = self.actor_service.read().await.clone();
        match svc.send(ctx, actor_id.as_ref(), message).await {
            Ok(_) => {
                probe.reachable().await;
                Hop::Delivered
            }
            Err(error) => {
                let hop = match &error {
                    ActorSendError::Unavailable(_) => Hop::Unreachable,
                    ActorSendError::NotFound(_) => {
                        Hop::Rejected(ActorRegistryError::ActorNotFound(actor_id.to_string()))
                    }
                    ActorSendError::Failed(_) => Hop::Rejected(ActorRegistryError::SendFailed(
                        "the remote node refused the message".to_string(),
                    )),
                };
                match hop {
                    Hop::Unreachable => probe.unreachable().await,
                    _ => probe.reachable().await,
                }
                tracing::debug!(target = %actor_id, %error, "remote hop failed");
                hop
            }
        }
    }

    /// Reliable tell to a LOCAL actor: direct only. A full mailbox goes back to the caller, since
    /// storing the message would hide the backpressure and reorder it behind later sends.
    async fn tell_local_reliable(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<bool, ActorRegistryError> {
        let metrics = self.scope_metrics(ctx, actor_id);
        // `reliable_send` already refused control messages, so the unchecked entry point avoids
        // refusing them a second time.
        match self.tell_framework(ctx, actor_id, message).await {
            Ok(()) => {
                metrics.record_tell_reliable(TellReliableOutcome::Direct);
                Ok(true)
            }
            Err(e) => {
                metrics.record_tell_reliable(match e {
                    ActorRegistryError::MailboxFull { .. } => TellReliableOutcome::RejectedLocalFull,
                    _ => TellReliableOutcome::Failed,
                });
                Err(e)
            }
        }
    }

    /// The one decision behind both reliable variants (they differ only in `store`).
    ///
    /// Local target: direct only. Remote target: direct while the node's circuit is closed and
    /// its backlog (if any) is empty; stored when the node is unreachable; a refusal by the node
    /// is returned, never stored, because a retry cannot change it.
    async fn reliable_send(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
        store: SpillStore<'_>,
    ) -> Result<bool, ActorRegistryError> {
        Self::reject_control_message(&message)?;
        if !self.is_remote(ctx, actor_id).await {
            return self.tell_local_reliable(ctx, actor_id, message).await;
        }
        // Boxed: the remote path's state is large and the local path (the hot one) never runs it.
        Box::pin(self.reliable_send_remote(ctx, actor_id, message, store)).await
    }

    /// The remote half of [`Self::reliable_send`].
    async fn reliable_send_remote(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
        store: SpillStore<'_>,
    ) -> Result<bool, ActorRegistryError> {
        Self::authorize_send(ctx, actor_id, &message)?;
        let metrics = self.scope_metrics(ctx, actor_id);
        let key = SpillKey::new(ctx.tenant_id(), ctx.namespace(), actor_id.node_id());

        if !self.queued_behind_backlog(ctx, actor_id, &key, &store).await {
            // One copy: the hop consumes the message and a failed send must still be storable.
            match self.remote_hop(ctx, actor_id, message.clone()).await {
                Hop::Delivered => {
                    metrics.record_tell(true);
                    metrics.record_tell_reliable(TellReliableOutcome::Direct);
                    return Ok(true);
                }
                Hop::Rejected(e) => {
                    metrics.record_tell(false);
                    metrics.record_tell_reliable(TellReliableOutcome::Failed);
                    return Err(e);
                }
                Hop::Unreachable => metrics.record_tell(false),
            }
        }

        let stored = self.spill(ctx, actor_id, message, &key, &store).await;
        metrics.record_tell_reliable(match stored {
            Ok(()) => TellReliableOutcome::Outbox,
            Err(_) => TellReliableOutcome::Failed,
        });
        stored.map(|()| false)
    }

    /// True while `key` has stored messages that a new one must queue behind. Clears the flag
    /// once the target node's stored messages are all delivered. An unreadable backlog counts as
    /// one (storing keeps order; sending could overtake).
    async fn queued_behind_backlog(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        key: &SpillKey,
        store: &SpillStore<'_>,
    ) -> bool {
        if !self.remote_delivery.spill_active() {
            return false;
        }
        let Some(epoch) = self.remote_delivery.spill_epoch(key) else {
            return false;
        };
        match store.pending(ctx, actor_id).await {
            Some(0) => {
                self.remote_delivery.clear_spilled(key, epoch);
                false
            }
            _ => true,
        }
    }

    /// Stores a message for an unreachable node, within the policy's spill mode and cap.
    async fn spill(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        mut message: Message,
        key: &SpillKey,
        store: &SpillStore<'_>,
    ) -> Result<(), ActorRegistryError> {
        if !self.remote_delivery.spill_allowed() {
            return Err(ActorRegistryError::RemoteNodeUnavailable);
        }
        // A status error skips the cap: refusing to store would lose the message outright.
        if let (Some(cap), Some(pending)) =
            (self.remote_delivery.max_spill_messages(), store.pending(ctx, actor_id).await)
        {
            if pending >= cap {
                return Err(ActorRegistryError::LimitReached(
                    "the outbox holds the maximum of stored messages for unreachable nodes",
                ));
            }
        }
        if message.receiver_id.is_empty() {
            message.receiver_id = actor_id.to_string();
        }
        self.limit_spill_age(&mut message);
        store
            .put(ctx, actor_id, message)
            .await
            .map_err(|e| {
                ActorRegistryError::SendFailed(format!(
                    "tell_reliable: node unreachable, outbox fallback also failed ({e})"
                ))
            })?;
        self.remote_delivery.mark_spilled(key.clone());
        Ok(())
    }

    /// Applies the policy's `max_spill_age` as the message's ttl, counted from now: the receiving
    /// actor drops a message that waited longer. A ttl the message already carried keeps what
    /// was left of it, because restamping the message would otherwise give it a fresh ttl.
    fn limit_spill_age(&self, message: &mut Message) {
        let Some(age) = self.remote_delivery.max_spill_age() else {
            return;
        };
        let now = std::time::SystemTime::now();
        let left = plexspaces_channel::mailbox::get_ttl(message).map(|own| {
            let elapsed = message.timestamp.as_ref().map_or(Duration::ZERO, |stamp| {
                let created = std::time::UNIX_EPOCH
                    + Duration::new(stamp.seconds.max(0) as u64, stamp.nanos.clamp(0, 999_999_999) as u32);
                now.duration_since(created).unwrap_or_default()
            });
            own.saturating_sub(elapsed)
        });
        let ttl = left.map_or(age, |left| left.min(age));
        message.ttl = Some(prost_types::Duration {
            seconds: ttl.as_secs() as i64,
            nanos: ttl.subsec_nanos() as i32,
        });
        message.timestamp = Some(now.into());
    }

    /// Store-and-forward tell. A LOCAL target is delivered directly only: a full mailbox is
    /// returned to the caller, never stored. A REMOTE target is sent directly while its node's
    /// circuit is closed; when the node is unreachable the message is enqueued to
    /// `outbox_channel` for an `OutboxRelay` to retry. A refusal by the node (unknown actor,
    /// denied namespace) is returned, not stored. Stored and later direct messages stay in
    /// order, as for [`tell_reliable_via_service`](Self::tell_reliable_via_service).
    ///
    /// Returns `Ok(true)` if delivered directly, `Ok(false)` if stored in the outbox, and `Err`
    /// when neither works.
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
        self.reliable_send(ctx, actor_id, message, SpillStore::Channel(outbox_channel))
            .await
    }

    /// Like [`ActorRegistry::tell_reliable`], but the store is the node outbox: the message is
    /// stored durably under the actor's node and relayed with backoff, sooner when that node is
    /// seen reachable again. Delivery is at least once; see `OutboxService`.
    ///
    /// Order: once a message of this tenant and namespace was stored for a node, later ones are
    /// stored behind it until the scope's outbox has nothing pending (so a message sent after an
    /// earlier one was stored never overtakes it; concurrent sends have no defined order).
    ///
    /// Returns `Ok(true)` if delivered directly, `Ok(false)` if stored in the outbox. `Err` for a
    /// refusal, a refused store (disabled outbox, spill cap, `SPILL_MODE_NEVER`) or an
    /// unreachable node whose store failed.
    pub async fn tell_reliable_via_service(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
        outbox: &dyn plexspaces_common::outbox_service::OutboxService,
    ) -> Result<bool, ActorRegistryError> {
        self.reliable_send(ctx, actor_id, message, SpillStore::Outbox(outbox))
            .await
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
    pub fn ask<'a>(
        &'a self,
        ctx: &'a RequestContext,
        actor_id: &'a ActorId,
        message: Message,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<Message, ActorRegistryError>> + 'a {
        self.ask_checked(ctx, actor_id, message, timeout, Ulid::new().to_string(), false)
    }

    /// Ask with a caller-supplied correlation id, so one logical operation (shard-group
    /// fanout) can run N concurrent asks that each own a correlation id.
    ///
    /// `message.sender_id` and `message.correlation_id` are set here; `message.receiver_id`
    /// defaults to `actor_id`.
    pub fn ask_with_sender<'a>(
        &'a self,
        ctx: &'a RequestContext,
        actor_id: &'a ActorId,
        message: Message,
        timeout: Duration,
        correlation_id: String,
    ) -> impl std::future::Future<Output = Result<Message, ActorRegistryError>> + 'a {
        self.ask_checked(ctx, actor_id, message, timeout, correlation_id, false)
    }

    /// [`ask_with_sender`](Self::ask_with_sender) without the control-message check: the
    /// framework's own probes (`__PING__`) travel this way.
    pub fn ask_framework<'a>(
        &'a self,
        ctx: &'a RequestContext,
        actor_id: &'a ActorId,
        message: Message,
        timeout: Duration,
        correlation_id: String,
    ) -> impl std::future::Future<Output = Result<Message, ActorRegistryError>> + 'a {
        self.ask_checked(ctx, actor_id, message, timeout, correlation_id, true)
    }

    /// The one ask implementation; see [`Self::send_checked`] for why the entry points are not
    /// `async fn`s.
    async fn ask_checked(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        mut message: Message,
        timeout: Duration,
        correlation_id: String,
        framework: bool,
    ) -> Result<Message, ActorRegistryError> {
        if !framework && crate::actor_monitor::is_ctrl_message(&message.message_type) {
            return Err(ActorRegistryError::InvalidOperation(
                "control messages are reserved for the framework",
            ));
        }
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
        if let Err(err) = self
            .dispatch_local_message(ctx, actor_id, &mut message)
            .await
        {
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

/// Outcome of one remote hop, typed so reliable send stores only for an unreachable node.
enum Hop {
    Delivered,
    /// Circuit open, or the node or the route to it could not be reached.
    Unreachable,
    /// The node answered and refused; a retry cannot change that.
    Rejected(ActorRegistryError),
}

/// Where a reliable send keeps a message for an unreachable node. The two variants share one
/// decision (`reliable_send`) and differ only here.
enum SpillStore<'a> {
    /// Any channel the caller passes; its pending count is `ChannelStats::messages_pending`.
    Channel(&'a dyn plexspaces_channel::Channel),
    /// The node outbox: durable, relayed per node, and able to report its backlog.
    Outbox(&'a dyn plexspaces_common::outbox_service::OutboxService),
}

impl SpillStore<'_> {
    /// Messages stored for the target node (the outbox) or in the whole channel passed by the
    /// caller (the `Channel` variant); `None` when unknown or not reported.
    async fn pending(&self, ctx: &RequestContext, actor_id: &ActorId) -> Option<u64> {
        match self {
            Self::Channel(channel) => channel.get_stats().await.ok().map(|s| s.messages_pending),
            Self::Outbox(outbox) => outbox.backlog(ctx, actor_id.node_id()).await.ok(),
        }
    }

    async fn put(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<(), String> {
        match self {
            Self::Channel(channel) => channel.send(message).await.map(|_| ()).map_err(|e| e.to_string()),
            Self::Outbox(outbox) => outbox
                .enqueue(ctx, actor_id.node_id(), message)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
        }
    }
}
