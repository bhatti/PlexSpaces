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

//! Hand-over of mail refused by a draining incarnation to the next incarnation.
//!
//! A virtual actor that is being evicted or passivated refuses new mail while it drains. The
//! sender must not wait for the teardown: if the sender is the draining actor itself (a
//! self-tell, a timer, a facet) or part of a cycle through it, the teardown waits for the very
//! handler that would wait for the teardown, and any other sender would be held up for as long
//! as the drain lasts. Instead the refused message goes into the instance's activation queue
//! (bounded by [`MAX_PENDING_MESSAGES_PER_INSTANCE`](super::MAX_PENDING_MESSAGES_PER_INSTANCE),
//! FIFO, so the order of one sender's messages is kept) and a single task per instance delivers
//! the queue once the old incarnation is gone.

use std::sync::Arc;

use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Message;

use super::activation::lock;
use super::manager::VirtualActorManager;
use super::types::{InstanceKey, VirtualActorError};
use crate::ActorId;

/// Hand-over rounds without progress after which the queued mail is dropped and counted. A
/// round makes no progress when the mail it delivered was refused again (a new incarnation that
/// is already draining, or an actor that refuses without a teardown to wait for), so the task
/// cannot spin on an actor that never accepts mail.
const MAX_STALLED_ROUNDS: usize = 8;

impl VirtualActorManager {
    /// Queues a message that the live incarnation of `actor_id` refused while draining, and
    /// returns without waiting for the old incarnation to finish.
    ///
    /// A task (one per instance) waits for the teardown of the old incarnation and then sends
    /// the queued mail again, which activates the next incarnation. Fails only when the
    /// instance's queue is full; the message is then not queued.
    pub fn defer_to_successor(
        self: &Arc<Self>,
        ctx: &RequestContext,
        actor_id: &ActorId,
        message: Message,
    ) -> Result<(), VirtualActorError> {
        // Queue before registering the task: the task checks the queue after deregistering, so
        // mail queued while it winds down is seen by it or starts a task of its own.
        self.push_pending(ctx, actor_id, message)?;
        if lock(&self.registry.successor_drains).insert(InstanceKey::new(ctx, actor_id)) {
            tokio::spawn(Arc::clone(self).hand_over_queue(ctx.clone(), actor_id.clone()));
        }
        Ok(())
    }

    /// The per-instance task: waits for the old incarnation, then delivers the queue until it
    /// stays empty.
    async fn hand_over_queue(self: Arc<Self>, scope: RequestContext, actor_id: ActorId) {
        let mut stalled = 0;
        loop {
            self.actor_registry.await_teardown(&scope, &actor_id).await;
            let batch = self.take_pending_messages(&scope, &actor_id);
            if batch.is_empty() {
                if self.deregister_hand_over(&scope, &actor_id) {
                    return;
                }
                continue;
            }
            for (message, ctx) in batch {
                if let Err(error) = self.actor_registry.tell(&ctx, &actor_id, message).await {
                    tracing::warn!(
                        actor_id = %actor_id,
                        tenant_id = %ctx.tenant_id(),
                        error = %error,
                        "Message handed to the next incarnation could not be delivered; dropped"
                    );
                    self.actor_registry
                        .scope_metrics(&ctx, &actor_id)
                        .record_message_failed("successor_delivery_failed");
                }
            }
            // Mail refused again was queued again by the delivery above.
            if !self.has_pending_messages(&scope, &actor_id) {
                stalled = 0;
                continue;
            }
            stalled += 1;
            if stalled >= MAX_STALLED_ROUNDS {
                self.abandon_queue(&scope, &actor_id);
                if self.deregister_hand_over(&scope, &actor_id) {
                    return;
                }
                stalled = 0;
            }
        }
    }

    /// Ends the hand-over task of the instance unless mail arrived while it was winding down.
    /// Returns `true` when the task may exit; `false` when it must go on (mail is queued and
    /// no other task took over).
    fn deregister_hand_over(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        let key = InstanceKey::new(ctx, actor_id);
        lock(&self.registry.successor_drains).remove(&key);
        if !self.has_pending_messages(ctx, actor_id) {
            return true;
        }
        // Mail was queued after the last look; a sender may already have started a new task.
        !lock(&self.registry.successor_drains).insert(key)
    }

    /// Drops the queued mail of an instance whose hand-over makes no progress, counting each
    /// message.
    fn abandon_queue(&self, scope: &RequestContext, actor_id: &ActorId) {
        for (_, ctx) in self.take_pending_messages(scope, actor_id) {
            self.actor_registry
                .scope_metrics(&ctx, actor_id)
                .record_message_failed("successor_abandoned");
        }
        tracing::warn!(
            actor_id = %actor_id,
            tenant_id = %scope.tenant_id(),
            "Actor kept refusing mail while draining; the queued messages were dropped"
        );
    }
}
