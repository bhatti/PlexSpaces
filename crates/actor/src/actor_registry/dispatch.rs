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

//! Local message dispatch, including on-demand virtual actor activation.
//!
//! Called by the `messaging` module after it has decided the target is on this node. A
//! virtual actor is one that is created on first message and may be passivated (stopped to
//! save memory) when idle. Invariant: every lookup here is scoped to the caller's tenant.

use std::sync::Arc;

use plexspaces_proto::common::v1::Message;

use super::error::box_err_to_registry;
use super::{ActorRegistry, ActorRegistryError};
use crate::virtual_actor_manager::{ActivationAttempt, ACTIVATION_WAIT_TIMEOUT};
use crate::{
    ActorFactory, ActorId, ActorRefError, RequestContext, RequestContextExt, VirtualActorManager,
};

/// Activation rounds one delivery attempts (waiting for another caller's activation, or
/// winning and activating) before giving up. Activations that keep failing or an actor that
/// keeps passivating between rounds would otherwise keep the sender looping.
const MAX_ACTIVATION_ROUNDS: usize = 8;

/// What happened to a message offered to the live actor of an id.
enum LiveDelivery {
    /// The actor's mailbox took the message.
    Delivered,
    /// The actor is draining for a graceful stop and handed the message back to the caller's
    /// slot.
    Refused,
    /// No actor is registered for the id; the caller's message is untouched.
    Absent,
}

impl ActorRegistry {
    async fn require_actor_factory(&self) -> Result<Arc<dyn ActorFactory>, ActorRegistryError> {
        self.actor_factory
            .read()
            .await
            .clone()
            .ok_or_else(|| ActorRegistryError::DependencyUnavailable("ActorFactory".to_string()))
    }

    async fn require_virtual_actor_manager(
        &self,
    ) -> Result<Arc<VirtualActorManager>, ActorRegistryError> {
        self.virtual_manager().ok_or_else(|| {
            ActorRegistryError::DependencyUnavailable("VirtualActorManager".to_string())
        })
    }

    /// Delivers `message` to a local actor, activating a passivated virtual actor on demand.
    ///
    /// ## Tenant isolation
    /// Every lookup is scoped to the caller's tenant, so another tenant's live actor,
    /// registration, type definition or queued message cannot be reached by any path. The
    /// live-sender fast path is keyed by the caller's tenant. The virtual paths additionally
    /// check the caller against the tenant recorded in the metadata that governs the actor
    /// (instance metadata, else the type-level definition) before anything is queued or
    /// activated.
    ///
    /// The message is passed by `&mut` through the whole send chain: it is 400 bytes, and moving
    /// it by value through every nested async fn copies it at each hop. Delivery takes it out of
    /// the slot; a refused or undeliverable message is left in the slot.
    pub(super) async fn dispatch_local_message(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: &mut Message,
    ) -> Result<(), ActorRegistryError> {
        if actor_id.is_temporary_sender() {
            return self.resolve_pending_ask(ctx, actor_id, std::mem::take(message));
        }
        // Idleness is stamped by the actor's own message loop when it handles a message, so a
        // delivery needs no bookkeeping here.
        let refused = match self.deliver_to_live_actor(ctx, actor_id, message).await? {
            LiveDelivery::Delivered => return Ok(()),
            LiveDelivery::Refused => true,
            LiveDelivery::Absent => false,
        };

        let manager = match self.virtual_manager_for(ctx, actor_id).await {
            Ok(manager) => manager,
            // Only a virtual actor has a next incarnation to take the refused message.
            Err(ActorRegistryError::ActorNotFound(_)) if refused => {
                return Err(ActorRegistryError::SendFailed(format!(
                    "Actor '{actor_id}' is stopping and not accepting new messages"
                )));
            }
            Err(error) => return Err(error),
        };
        if refused {
            return self.defer_refused(ctx, actor_id, std::mem::take(message), &manager);
        }
        // Boxed: virtual activation is the rare path, and inline it would enlarge the future of
        // every send and every reply.
        Box::pin(self.activate_and_deliver(ctx, actor_id, message, &manager)).await
    }

    /// Hands a message that a draining incarnation refused to the next incarnation of the
    /// virtual actor, without waiting for the old one to finish (see
    /// [`VirtualActorManager::defer_to_successor`]). The sender may itself be the draining
    /// actor's handler, so waiting here could deadlock it against its own teardown.
    fn defer_refused(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
        manager: &Arc<VirtualActorManager>,
    ) -> Result<(), ActorRegistryError> {
        let metrics = self.scope_metrics(ctx, actor_id);
        manager
            .defer_to_successor(ctx, actor_id, message)
            .map_err(|error| {
                metrics.record_message_failed("successor_queue_full");
                ActorRegistryError::SendFailed(error.to_string())
            })?;
        metrics.record_deferred();
        Ok(())
    }

    /// Hands `message` to the live actor registered for `actor_id`, if any.
    ///
    /// A live actor that is draining for a graceful stop refuses the message and returns it, so
    /// the caller can deliver it to the next incarnation instead of dropping it. Any other
    /// delivery failure is final.
    async fn deliver_to_live_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: &mut Message,
    ) -> Result<LiveDelivery, ActorRegistryError> {
        let Some(sender) = self.lookup_actor(ctx, actor_id).await else {
            return Ok(LiveDelivery::Absent);
        };
        let Err(error) = sender.tell(ctx, std::mem::take(message)).await else {
            return Ok(LiveDelivery::Delivered);
        };
        match error.downcast::<ActorRefError>() {
            Ok(refusal) => match *refusal {
                ActorRefError::ActorStopping(refused) => {
                    *message = *refused;
                    Ok(LiveDelivery::Refused)
                }
                other => Err(ActorRegistryError::from(other)),
            },
            Err(other) => Err(box_err_to_registry(other)),
        }
    }

    /// Completes a pending `ask()` with a reply addressed to its temporary sender; the reply
    /// bypasses every actor mailbox. Only a reply sent in the asker's tenant resolves it.
    fn resolve_pending_ask(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<(), ActorRegistryError> {
        let corr_id = message.correlation_id.clone();
        if corr_id.is_empty() {
            return Err(ActorRegistryError::SendFailed(format!(
                "Reply to temporary sender '{}' missing correlation_id",
                actor_id
            )));
        }
        let resolved = self
            .pending_asks
            .resolve(&corr_id, ctx.tenant_id(), message);
        if !resolved && tracing::enabled!(tracing::Level::DEBUG) {
            // Entry already resolved, expired, or cancelled: not an error.
            tracing::debug!(
                correlation_id = %corr_id,
                actor_id = %actor_id,
                "PendingAsks: reply arrived for unknown/expired correlation; dropping"
            );
        }
        Ok(())
    }

    /// Returns the virtual actor manager when `actor_id` is a virtual actor of the caller's
    /// tenant and the caller is allowed to address it.
    ///
    /// The manager is optional: its absence means "no virtual actors", so callers get
    /// `ActorNotFound` rather than a dependency error. An actor that exists only in another
    /// tenant is likewise `ActorNotFound`.
    async fn virtual_manager_for(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<Arc<VirtualActorManager>, ActorRegistryError> {
        let manager = match self.require_virtual_actor_manager().await {
            Ok(m) => m,
            Err(ActorRegistryError::DependencyUnavailable(_)) => {
                return Err(ActorRegistryError::ActorNotFound(actor_id.to_string()));
            }
            Err(e) => return Err(e),
        };
        if !manager.is_virtual(ctx, actor_id).await {
            return Err(ActorRegistryError::ActorNotFound(actor_id.to_string()));
        }
        if let Some(metadata) = manager.resolve_metadata(ctx, actor_id).await {
            check_virtual_actor_tenant(ctx, metadata.tenant_id())?;
        }
        Ok(manager)
    }

    /// Activates a passivated virtual actor and delivers `message` to it.
    ///
    /// Exactly one concurrent caller activates the actor: the winner of the activation guard
    /// queues its message, activates, and releases the guard by dropping it. Other callers wait
    /// for that release (bounded by [`ACTIVATION_WAIT_TIMEOUT`]) and then deliver straight to
    /// the now-live actor; if the winner failed they become the next winner and try for
    /// themselves. A caller arriving after the release finds the live actor in its next round
    /// iteration.
    ///
    /// A live incarnation that is draining for a graceful stop refuses the message and hands it
    /// back; it is then queued for the next incarnation without waiting for the old one (see
    /// [`Self::defer_refused`]), so an eviction or passivation racing with a send never drops
    /// the message and never blocks the sender.
    ///
    /// The guard and the queued message are released on every exit path, including an error
    /// and a dropped (cancelled) caller: a failed activation leaves no message queued and
    /// blocks nobody, and the next send activates the actor again.
    async fn activate_and_deliver(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: &mut Message,
        manager: &Arc<VirtualActorManager>,
    ) -> Result<(), ActorRegistryError> {
        for _ in 0..MAX_ACTIVATION_ROUNDS {
            match self.deliver_to_live_actor(ctx, actor_id, message).await? {
                LiveDelivery::Delivered => return Ok(()),
                LiveDelivery::Refused => {
                    return self.defer_refused(ctx, actor_id, std::mem::take(message), manager);
                }
                LiveDelivery::Absent => {}
            }

            match manager.try_acquire_activation(ctx, actor_id) {
                ActivationAttempt::InFlight(wait) => {
                    wait.wait(ACTIVATION_WAIT_TIMEOUT)
                        .await
                        .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
                }
                ActivationAttempt::Winner(_guard) => {
                    // A previous winner may have finished between the lookup above and the
                    // acquire; its activation already left a live actor.
                    match self.deliver_to_live_actor(ctx, actor_id, message).await? {
                        LiveDelivery::Delivered => return Ok(()),
                        LiveDelivery::Refused => {
                            return self.defer_refused(
                                ctx,
                                actor_id,
                                std::mem::take(message),
                                manager,
                            );
                        }
                        LiveDelivery::Absent => {}
                    }
                    // The activation delivers the queued message to the new instance; the
                    // handle withdraws it if the activation fails or this future is dropped.
                    let _queued = manager
                        .queue_message(ctx, actor_id, std::mem::take(message))
                        .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
                    let actor_factory = self.require_actor_factory().await?;
                    actor_factory
                        .activate_virtual_actor(ctx, actor_id)
                        .await
                        .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
                    return Ok(());
                }
            }
        }
        Err(ActorRegistryError::SendFailed(format!(
            "virtual actor '{actor_id}' is not live after {MAX_ACTIVATION_ROUNDS} activation rounds"
        )))
    }
}

/// Enforces tenant isolation when a caller addresses a virtual actor.
///
/// Both tenants set: they must match. Actor tenant empty (system actor): allowed. Caller
/// tenant empty with an actor tenant set: allowed only for internal callers.
pub(super) fn check_virtual_actor_tenant(
    ctx: &RequestContext,
    actor_tenant: &str,
) -> Result<(), ActorRegistryError> {
    let caller_tenant = ctx.tenant_id();
    if !caller_tenant.is_empty() && !actor_tenant.is_empty() && caller_tenant != actor_tenant {
        // The owning tenant is not named: the caller must not learn who owns the actor.
        return Err(ActorRegistryError::SendFailed(format!(
            "Tenant isolation violation: caller tenant '{caller_tenant}' cannot access this virtual actor"
        )));
    }
    if caller_tenant.is_empty() && !actor_tenant.is_empty() && !ctx.is_internal() {
        return Err(ActorRegistryError::SendFailed(
            "Tenant isolation violation: unauthenticated caller cannot access this virtual actor"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tenant_isolation_errors_do_not_name_the_owning_tenant() {
        let caller =
            RequestContext::new_without_auth("caller-tenant".to_string(), "ns".to_string());
        let mismatch = check_virtual_actor_tenant(&caller, "secret-owner")
            .unwrap_err()
            .to_string();
        assert!(
            mismatch.contains("caller-tenant") && !mismatch.contains("secret-owner"),
            "{mismatch}"
        );

        let anonymous = RequestContext::new_without_auth(String::new(), "ns".to_string());
        let denied = check_virtual_actor_tenant(&anonymous, "secret-owner")
            .unwrap_err()
            .to_string();
        assert!(!denied.contains("secret-owner"), "{denied}");
    }
}
