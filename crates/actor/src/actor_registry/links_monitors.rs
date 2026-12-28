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

//! Link and monitor operations, local and location-transparent.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use super::{ActorRegistry, ActorRegistryError};
use crate::actor_monitor::LinkError;
use crate::{ActorId, RequestContext, RequestContextExt};

/// Why an operand outside the caller's namespace is refused; it depends on names only, so an
/// existing and a missing actor look alike.
pub(super) const OWN_NAMESPACE_ONLY: &str =
    "link and monitor operands must be in the caller's own namespace";

/// Why a peer's half of a link or unlink is refused for an actor of another node: it is recorded
/// here, never relayed.
const PEER_HALF_IS_LOCAL: &str = "a peer-originated link or unlink must name an actor of this node";

/// Why a peer's half without a delegated tenant is refused: a link belongs to one tenant, and
/// the system scope has none.
const PEER_HALF_NEEDS_TENANT: &str =
    "a peer-originated link or unlink must carry the caller's tenant";

/// Why the watcher of a remote monitor is refused: only a registered actor of this node can
/// receive the DOWN.
const WATCHER_MUST_BE_LOCAL: &str = "the watcher of a remote monitor must be an actor of this node";

/// Longest a remote `monitor_actor` call may take. The transport has no call deadline of its own
/// (only a connect timeout), so a peer that accepts the connection and never answers would
/// otherwise hold the announcement and the watcher's slot for good.
pub(super) const REMOTE_MONITOR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Longest the cleanup `demonitor_actor` of a monitor whose caller is gone may take.
pub(super) const ORPHAN_DEMONITOR_TIMEOUT: std::time::Duration = REMOTE_MONITOR_TIMEOUT;

/// An outgoing monitor announcement that is closed as abandoned when dropped, so a panic or
/// cancellation anywhere before it is disarmed cannot leave it open.
pub(super) struct OpenAnnouncement {
    monitor: Arc<crate::actor_monitor::ActorMonitor>,
    ctx: RequestContext,
    watcher: ActorId,
    target: ActorId,
    armed: bool,
}

impl OpenAnnouncement {
    pub(super) fn new(
        monitor: Arc<crate::actor_monitor::ActorMonitor>,
        ctx: RequestContext,
        watcher: ActorId,
        target: ActorId,
    ) -> Self {
        Self {
            monitor,
            ctx,
            watcher,
            target,
            armed: true,
        }
    }

    /// The caller closes the announcement itself from here on.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OpenAnnouncement {
    fn drop(&mut self) {
        if self.armed {
            self.monitor
                .abandon_outgoing_monitor(&self.ctx, &self.watcher, &self.target);
        }
    }
}

/// Pairs with a link or unlink in flight: tenant plus the two actor ids, lower first.
pub(super) type PairsInFlight = Arc<Mutex<HashSet<(String, String, String)>>>;

/// Holds a pair of [`PairsInFlight`] until it is dropped, including when the call is cancelled.
struct PairGuard {
    pairs: PairsInFlight,
    key: (String, String, String),
}

impl Drop for PairGuard {
    fn drop(&mut self) {
        self.pairs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl ActorRegistry {
    /// Claims the pair for one link or unlink, in either operand order. A concurrent duplicate is
    /// refused (retryable) instead of queued, so two calls never record or roll back each
    /// other's halves.
    fn begin_pair_operation(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<PairGuard, ActorRegistryError> {
        let (first, second) = if actor1_id.as_str() <= actor2_id.as_str() {
            (actor1_id, actor2_id)
        } else {
            (actor2_id, actor1_id)
        };
        let key = (
            ctx.tenant_id().to_string(),
            first.to_string(),
            second.to_string(),
        );
        let claimed = self
            .pairs_in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone());
        if !claimed {
            return Err(ActorRegistryError::OperationInProgress);
        }
        Ok(PairGuard {
            pairs: self.pairs_in_flight.clone(),
            key,
        })
    }

    /// Authorizes a peer's half of a link or unlink for the actor of this node it names, with the
    /// checks of [`Self::link`]: the flag only drops the call back, never a check.
    async fn admit_peer_half(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        linked_actor_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        Self::authorize_operand_namespaces(ctx, &[actor_id, linked_actor_id])?;
        if ctx.tenant_id().is_empty() {
            return Err(ActorRegistryError::LinkMonitorDenied(
                PEER_HALF_NEEDS_TENANT.to_string(),
            ));
        }
        if !actor_id.is_on_node(&self.local_node_id) {
            return Err(ActorRegistryError::LinkMonitorDenied(
                PEER_HALF_IS_LOCAL.to_string(),
            ));
        }
        self.validate_link_monitor_operand_scope(ctx, &[actor_id, linked_actor_id])
            .await
    }

    /// Records this node's half of a link a peer issued, and calls nobody back. Holds the pair
    /// like [`Self::link`], so the two cannot interleave on one pair.
    pub async fn link_from_peer(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        linked_actor_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        self.admit_peer_half(ctx, actor_id, linked_actor_id).await?;
        if actor_id == linked_actor_id {
            return Err(LinkError::SelfLink.into());
        }
        let _pair = self.begin_pair_operation(ctx, actor_id, linked_actor_id)?;
        self.local_link(ctx, actor_id, linked_actor_id)
            .await
            .map(|_| ())
    }

    /// Removes this node's half of a link a peer removed, and calls nobody back. Holds the pair
    /// like [`Self::unlink`].
    pub async fn unlink_from_peer(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        linked_actor_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        self.admit_peer_half(ctx, actor_id, linked_actor_id).await?;
        let _pair = self.begin_pair_operation(ctx, actor_id, linked_actor_id)?;
        self.local_unlink(ctx, actor_id, linked_actor_id)
            .await
            .map(|_| ())
    }

    /// Authorizes every operand, local or remote, before anything is forwarded: inside the
    /// caller's grant (`NamespaceNotAllowed`) and in the caller's own namespace
    /// (`LinkMonitorDenied`). The grant covers sends only; a link or monitor lets a termination
    /// signal reach the operand, so extras do not apply. Rejected: checking remote operands on
    /// the peer only (a foreign node would see the attempt).
    fn authorize_operand_namespaces(
        ctx: &RequestContext,
        operands: &[&ActorId],
    ) -> Result<(), ActorRegistryError> {
        let unrestricted = ctx.internal || ctx.should_skip_namespace_filter();
        operands.iter().try_for_each(|id| {
            Self::authorize_target_namespace(ctx, id)?;
            if unrestricted || id.namespace() == ctx.namespace() {
                Ok(())
            } else {
                Err(ActorRegistryError::LinkMonitorDenied(
                    OWN_NAMESPACE_ONLY.to_string(),
                ))
            }
        })
    }

    /// For operands **on this node** (others skipped): `ActorId::namespace` must match
    /// `ctx.namespace()` unless `ctx` is internal or [`RequestContext::should_skip_namespace_filter`].
    ///
    /// When **`ctx.auth_enabled`**, the actor must appear under this node’s registry inventory for
    /// **`(ctx.tenant_id(), ctx.namespace(), actor_id)`** (live sender or registered entry). No
    /// extra scans beyond that keyed check. Remote-only operands are validated on the peer when
    /// `ActorService` forwards the RPC.
    pub async fn validate_link_monitor_operand_scope(
        &self,
        ctx: &RequestContext,
        operands: &[&ActorId],
    ) -> Result<(), ActorRegistryError> {
        if ctx.internal || ctx.should_skip_namespace_filter() {
            return Ok(());
        }
        for id in operands {
            if !id.is_on_node(&self.local_node_id) {
                continue;
            }
            self.validate_one_local_operand_scope(ctx, id).await?;
        }
        Ok(())
    }

    async fn validate_one_local_operand_scope(
        &self,
        ctx: &RequestContext,
        id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        if id.namespace() != ctx.namespace() {
            return Err(ActorRegistryError::LinkMonitorDenied(format!(
                "actor {} namespace '{}' does not match request namespace '{}'",
                id,
                id.namespace(),
                ctx.namespace()
            )));
        }
        if !ctx.auth_enabled {
            return Ok(());
        }
        if self.is_actor_registered(ctx, id).await {
            return Ok(());
        }
        Err(ActorRegistryError::LinkMonitorDenied(format!(
            "actor {} is not registered under tenant '{}' namespace '{}' on this node",
            id,
            ctx.tenant_id(),
            ctx.namespace()
        )))
    }

    /// Adds a two-way link between two **local** actors (delegates to `ActorMonitor`). Returns
    /// `false` if the link already existed.
    ///
    /// An error or kill exit propagates over the link; a normal or shutdown exit does not. A linked
    /// actor with `trap_exit` receives the EXIT as a message, any other terminates.
    pub async fn local_link(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<bool, ActorRegistryError> {
        Ok(self
            .actor_monitor
            .add_link(ctx, actor1_id, actor2_id)
            .await?)
    }

    /// Removes the two-way link between two **local** actors; returns whether one existed.
    pub async fn local_unlink(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<bool, ActorRegistryError> {
        Ok(self
            .actor_monitor
            .remove_link(ctx, actor1_id, actor2_id)
            .await)
    }

    /// All actors linked to `actor_id` in the tenant of `ctx` (delegates to `ActorMonitor`).
    pub async fn get_links(&self, ctx: &RequestContext, actor_id: &ActorId) -> Vec<ActorId> {
        self.actor_monitor.get_links(ctx, actor_id).await
    }

    /// Register a one-way monitor in the local `ActorMonitor` only.
    ///
    /// `ctx` must be the authenticated [`RequestContext`] for the monitor-establishing
    /// operation (edge gRPC/JWT or explicit caller scope). It is stored and replayed
    /// when delivering `__DOWN__` to a remote supervisor.
    pub async fn local_monitor(
        &self,
        ctx: &RequestContext,
        target_id: &ActorId,
        monitor_id: &ActorId,
        monitor_ref: String,
    ) -> Result<(), ActorRegistryError> {
        self.actor_monitor
            .add_monitor(target_id, monitor_id, monitor_ref, ctx.clone())
            .await
            .map_err(ActorRegistryError::from)
    }

    /// Remove the monitor `supervisor_id` set on `target_id` with `monitor_ref`, on this node
    /// only; another actor's monitor with the same reference stays.
    pub async fn local_demonitor(
        &self,
        ctx: &RequestContext,
        target_id: &ActorId,
        supervisor_id: &ActorId,
        monitor_ref: &str,
    ) -> Result<(), ActorRegistryError> {
        self.actor_monitor
            .remove_monitor(ctx, target_id, supervisor_id, monitor_ref)
            .await;
        Ok(())
    }

    /// Establish a monitor (location-transparent): local targets update this node's monitor table;
    /// remote targets are forwarded via [`ActorService::monitor_actor`](crate::ActorService::monitor_actor).
    ///
    /// # Passivated virtual actors
    ///
    /// A monitor needs a live process to observe, so a **passivated** lazy virtual actor
    /// (registered but not activated) is reported as `ActorNotFound`; callers that need it
    /// monitored activate it first.
    pub async fn monitor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        supervisor_id: &ActorId,
    ) -> Result<String, ActorRegistryError> {
        Self::authorize_operand_namespaces(ctx, &[actor_id, supervisor_id])?;
        self.authorize_control(ctx, actor_id).await?;
        self.authorize_control(ctx, supervisor_id).await?;
        if actor_id.is_on_node(&self.local_node_id) {
            self.validate_link_monitor_operand_scope(ctx, &[actor_id, supervisor_id])
                .await?;
            if !self.is_actor_activated(ctx, actor_id).await {
                return Err(ActorRegistryError::ActorNotFound(actor_id.to_string()));
            }
            let monitor_ref = ulid::Ulid::new().to_string();
            self.local_monitor(ctx, actor_id, supervisor_id, monitor_ref.clone())
                .await?;
            Ok(monitor_ref)
        } else {
            let svc = self.actor_service.read().await.clone();
            let callback = self.local_listen_base_url().await;
            if callback.is_empty() {
                return Err(ActorRegistryError::DependencyUnavailable(
                    "local listen URL unset; call set_local_listen_addr before cross-node monitor"
                        .into(),
                ));
            }
            // Only a monitor this node issued lets a DOWN be accepted, so the watcher must be a
            // registered actor of this node and the call is announced before it is made.
            if !supervisor_id.is_on_node(&self.local_node_id)
                || !self.is_actor_registered(ctx, supervisor_id).await
            {
                return Err(ActorRegistryError::LinkMonitorDenied(
                    WATCHER_MUST_BE_LOCAL.to_string(),
                ));
            }
            self.actor_monitor
                .begin_outgoing_monitor(ctx, supervisor_id, actor_id)?;
            // Decision: a detached task owns the call, so a caller that drops this future cannot
            // leave a monitor on the peer that nobody can name. Rejected: a caller-chosen
            // reference (proto change) and a drop guard alone (the peer's reference is unknown).
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(Self::run_remote_monitor(
                self.actor_monitor.clone(),
                svc,
                ctx.clone(),
                actor_id.clone(),
                supervisor_id.clone(),
                callback,
                reply_tx,
            ));
            match reply_rx.await {
                Ok(reply) => reply.map_err(|e| Self::remote_hop_error(actor_id, e)),
                Err(_) => Err(Self::remote_hop_error(
                    actor_id,
                    "the monitor call ended without an answer",
                )),
            }
        }
    }

    /// Makes the remote monitor call announced by [`Self::monitor`] and closes its announcement.
    /// When the caller is gone by the time the peer answers, nothing is recorded and the monitor
    /// the peer set is removed with the reference it returned. A call that panics or exceeds
    /// [`REMOTE_MONITOR_TIMEOUT`] fails like a refusal by the peer.
    async fn run_remote_monitor(
        monitor: Arc<crate::actor_monitor::ActorMonitor>,
        svc: Arc<dyn crate::ActorService>,
        ctx: RequestContext,
        target: ActorId,
        watcher: ActorId,
        callback: String,
        reply_tx: tokio::sync::oneshot::Sender<Result<String, String>>,
    ) {
        // The call runs in its own task so a panic in the transport is a failed call here (the
        // announcement is still closed) and a timeout can abort it.
        let mut call = tokio::spawn({
            let (svc, ctx, target, watcher) =
                (svc.clone(), ctx.clone(), target.clone(), watcher.clone());
            async move {
                svc.monitor_actor(&ctx, target.as_str(), watcher.as_str(), &callback)
                    .await
            }
        });
        let mut open = OpenAnnouncement::new(
            monitor.clone(),
            ctx.clone(),
            watcher.clone(),
            target.clone(),
        );
        let outcome = match tokio::time::timeout(REMOTE_MONITOR_TIMEOUT, &mut call).await {
            Ok(Ok(result)) => result.map_err(|error| error.to_string()),
            Ok(Err(_)) => Err("the monitor call panicked".to_string()),
            Err(_) => {
                call.abort();
                Err("the monitor call timed out".to_string())
            }
        };
        // Decision: no await between here and the close, so the task cannot be cancelled with the
        // announcement taken but the monitor unrecorded. Rejected: documenting the shutdown window.
        open.disarm();
        match outcome {
            Err(error) => {
                monitor.abandon_outgoing_monitor(&ctx, &watcher, &target);
                reply_tx.send(Err(error)).ok();
            }
            Ok(monitor_ref) => {
                monitor.finish_outgoing_monitor(&ctx, &watcher, &target, Some(&monitor_ref));
                if reply_tx.send(Ok(monitor_ref.clone())).is_err() {
                    monitor.cancel_outgoing_monitor(&ctx, &watcher, &target, &monitor_ref);
                    let demonitor =
                        svc.demonitor_actor(&ctx, target.as_str(), watcher.as_str(), &monitor_ref);
                    match tokio::time::timeout(ORPHAN_DEMONITOR_TIMEOUT, demonitor).await {
                        Ok(Err(error)) => {
                            tracing::debug!(target = %target, error = %error, "demonitor of a dropped monitor failed");
                        }
                        Err(_) => {
                            tracing::debug!(target = %target, "demonitor of a dropped monitor timed out")
                        }
                        Ok(Ok(())) => {}
                    }
                }
            }
        }
    }

    /// Cancel a monitor (location-transparent).
    pub async fn demonitor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        supervisor_id: &ActorId,
        monitor_ref: &str,
    ) -> Result<(), ActorRegistryError> {
        Self::authorize_operand_namespaces(ctx, &[actor_id, supervisor_id])?;
        self.authorize_control(ctx, actor_id).await?;
        self.authorize_control(ctx, supervisor_id).await?;
        if actor_id.is_on_node(&self.local_node_id) {
            self.validate_link_monitor_operand_scope(ctx, &[actor_id, supervisor_id])
                .await?;
            self.local_demonitor(ctx, actor_id, supervisor_id, monitor_ref)
                .await
        } else {
            let svc = self.actor_service.read().await.clone();
            svc.demonitor_actor(ctx, actor_id.as_str(), supervisor_id.as_str(), monitor_ref)
                .await
                .map_err(|e| Self::remote_hop_error(actor_id, e))?;
            self.actor_monitor
                .cancel_outgoing_monitor(ctx, supervisor_id, actor_id, monitor_ref);
            Ok(())
        }
    }

    /// Bidirectional link between two actors (location-transparent via [`ActorService`](crate::ActorService)).
    ///
    /// # Passivated virtual actors
    ///
    /// Same policy as [`Self::monitor`]: a link needs live processes on both ends, so a
    /// passivated lazy virtual actor must be activated before it can be linked.
    pub async fn link(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        Self::authorize_operand_namespaces(ctx, &[actor1_id, actor2_id])?;
        self.authorize_control(ctx, actor1_id).await?;
        self.authorize_control(ctx, actor2_id).await?;
        if actor1_id == actor2_id {
            return Err(LinkError::SelfLink.into());
        }
        // Everything is validated before the first hop, so a refused operand is never forwarded.
        self.validate_link_monitor_operand_scope(ctx, &[actor1_id, actor2_id])
            .await?;
        let _pair = self.begin_pair_operation(ctx, actor1_id, actor2_id)?;
        let local = &self.local_node_id;
        match (actor1_id.is_on_node(local), actor2_id.is_on_node(local)) {
            (true, true) => self.local_link(ctx, actor1_id, actor2_id).await.map(|_| ()),
            (true, false) => self.link_with_remote(ctx, actor1_id, actor2_id).await,
            (false, true) => self.link_with_remote(ctx, actor2_id, actor1_id).await,
            (false, false) => {
                let svc = self.actor_service.read().await.clone();
                svc.peer_link_actor(ctx, actor1_id.as_str(), actor2_id.as_str())
                    .await
                    .map_err(|e| Self::remote_hop_error(actor1_id, e))?;
                // A refusal by the second peer undoes the first. The peer does not say whether
                // its half is new, so the undo is unconditional; the peer side is idempotent.
                if let Err(e) = svc
                    .peer_link_actor(ctx, actor2_id.as_str(), actor1_id.as_str())
                    .await
                {
                    if let Err(rollback) = svc
                        .peer_unlink_actor(ctx, actor1_id.as_str(), actor2_id.as_str())
                        .await
                    {
                        tracing::warn!(error = %rollback, "could not roll back the first half of a remote link");
                    }
                    return Err(Self::remote_hop_error(actor2_id, e));
                }
                Ok(())
            }
        }
    }

    /// Links a local actor to one on another node: the local half, then the peer's half (which
    /// the peer records without calling back). A refusal by the peer removes the local half only
    /// when this call added it, and the peer's error is the one returned.
    async fn link_with_remote(
        &self,
        ctx: &RequestContext,
        local: &ActorId,
        remote: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        let added = self.local_link(ctx, local, remote).await?;
        let svc = self.actor_service.read().await.clone();
        if let Err(e) = svc
            .peer_link_actor(ctx, remote.as_str(), local.as_str())
            .await
        {
            if added {
                if let Err(rollback) = self.local_unlink(ctx, local, remote).await {
                    tracing::warn!(error = %rollback, "could not undo the local half of a refused link");
                }
            }
            return Err(Self::remote_hop_error(remote, e));
        }
        Ok(())
    }

    /// Removes the link of a local actor to one on another node: the local half, then the peer's.
    /// When the peer refuses, the local half is restored only if this call removed it.
    async fn unlink_with_remote(
        &self,
        ctx: &RequestContext,
        local: &ActorId,
        remote: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        let removed = self.local_unlink(ctx, local, remote).await?;
        let svc = self.actor_service.read().await.clone();
        if let Err(e) = svc
            .peer_unlink_actor(ctx, remote.as_str(), local.as_str())
            .await
        {
            if removed {
                if let Err(rollback) = self.local_link(ctx, local, remote).await {
                    tracing::warn!(error = %rollback, "could not restore the local half of a refused unlink");
                }
            }
            return Err(Self::remote_hop_error(remote, e));
        }
        Ok(())
    }

    /// Remove a bidirectional link (location-transparent via [`ActorService`](crate::ActorService)).
    pub async fn unlink(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        Self::authorize_operand_namespaces(ctx, &[actor1_id, actor2_id])?;
        self.authorize_control(ctx, actor1_id).await?;
        self.authorize_control(ctx, actor2_id).await?;
        self.validate_link_monitor_operand_scope(ctx, &[actor1_id, actor2_id])
            .await?;
        let _pair = self.begin_pair_operation(ctx, actor1_id, actor2_id)?;
        let local = &self.local_node_id;
        match (actor1_id.is_on_node(local), actor2_id.is_on_node(local)) {
            (true, true) => self
                .local_unlink(ctx, actor1_id, actor2_id)
                .await
                .map(|_| ()),
            (true, false) => self.unlink_with_remote(ctx, actor1_id, actor2_id).await,
            (false, true) => self.unlink_with_remote(ctx, actor2_id, actor1_id).await,
            (false, false) => {
                // No undo when the second peer refuses: the peer does not say whether it held
                // a half, and re-adding one it never had would leave a one-sided link. A retry
                // finishes the unlink.
                let svc = self.actor_service.read().await.clone();
                svc.peer_unlink_actor(ctx, actor1_id.as_str(), actor2_id.as_str())
                    .await
                    .map_err(|e| Self::remote_hop_error(actor1_id, e))?;
                svc.peer_unlink_actor(ctx, actor2_id.as_str(), actor1_id.as_str())
                    .await
                    .map_err(|e| Self::remote_hop_error(actor2_id, e))?;
                Ok(())
            }
        }
    }
}
