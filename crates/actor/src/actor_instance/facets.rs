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

//! Runtime attachment and detachment of facets, including the wiring a `DurabilityFacet`
//! needs to replay messages, checkpoint state and record side effects through this actor.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_facet::{Facet, FacetContainer};
use plexspaces_journaling::DurabilityFacet;
use tokio::sync::RwLock;

use super::replay::{ActorCheckpointStateAdapter, ActorReplayHandler};
use super::ActorInstance;
use crate::{Actor as ActorTrait, ActorContext, ActorError};

/// Facet type name of the durability facet.
const DURABILITY_FACET_TYPE: &str = "durability";

/// Upper bound for flushing a durable mailbox when the durability facet is detached.
const MAILBOX_FLUSH_TIMEOUT: Duration = Duration::from_secs(30);

/// Connects a `DurabilityFacet` to the actor: replay handler, checkpoint adapter and the
/// `ctx.run` side-effect recorder.
///
/// Facets are trait objects, so the facet is recognised through its `as_any_mut` hook; any other
/// facet type is left untouched. Called before the facet attaches so handlers replayed during
/// activation already receive journaled results.
async fn wire_durability_facet(
    facet: &mut dyn Facet,
    behavior: &Arc<RwLock<Box<dyn ActorTrait>>>,
    context: &Arc<ActorContext>,
) {
    let Some(durability) = facet.as_any_mut().downcast_mut::<DurabilityFacet>() else {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                "Facet of type durability is not a DurabilityFacet; replay uses default mode"
            );
        }
        return;
    };
    let replay_signal = behavior.read().await.replay_signal();
    let replay_handler = ActorReplayHandler {
        behavior: Arc::clone(behavior),
        context: Arc::clone(context),
        replay_signal,
    };
    durability
        .set_replay_handler(Box::new(replay_handler))
        .await;
    let checkpoint_adapter = ActorCheckpointStateAdapter {
        behavior: Arc::clone(behavior),
        context: Arc::clone(context),
    };
    durability
        .set_checkpoint_state_adapter(Box::new(checkpoint_adapter))
        .await;
    context.install_side_effect_recorder(durability.side_effect_recorder());
}

impl ActorInstance {
    /// Attaches a facet at runtime and returns its type.
    ///
    /// The facet's configuration and priority come from the facet itself. The actor's tenant and
    /// namespace are injected into the facet configuration so facets build properly scoped
    /// request contexts. A durability facet is additionally wired to the behavior (see
    /// `wire_durability_facet`) and the mailbox gauges are recorded.
    pub async fn attach_facet(&self, mut facet: Box<dyn Facet>) -> Result<String, ActorError> {
        let facet_type = facet.facet_type().to_string();
        let is_durability = facet_type == DURABILITY_FACET_TYPE;
        // The recorder goes in before the attach, so replay during activation already sees it; a
        // failed attach must put back whatever was installed, not wipe another facet's recorder.
        let previous_recorder = self.context.side_effect_recorder();
        if is_durability {
            wire_durability_facet(&mut *facet, &self.behavior, &self.context).await;
        }

        let attached = self
            .facets
            .write()
            .await
            .attach_with_tenant_context(
                facet,
                &self.id,
                Some(self.context.tenant_id.clone()),
                Some(self.context.namespace.clone()),
            )
            .await
            .map_err(ActorError::FacetError);
        if attached.is_err() && is_durability {
            match previous_recorder {
                Some(recorder) => self.context.install_side_effect_recorder(recorder),
                None => self.context.clear_side_effect_recorder(),
            }
        }
        attached
    }

    /// Detaches the facet of type `facet_type`.
    ///
    /// Detaching the durability facet first flushes the durable mailbox, so pending messages
    /// reach the backend, and then removes the facet's recorder from the context.
    pub async fn detach_facet(&self, facet_type: &str) -> Result<(), ActorError> {
        let is_durability = facet_type == DURABILITY_FACET_TYPE;
        if is_durability {
            self.mailbox
                .graceful_shutdown(Some(MAILBOX_FLUSH_TIMEOUT))
                .await
                .map_err(|e| {
                    ActorError::MailboxError(format!("Failed to gracefully shutdown mailbox: {e}"))
                })?;
            self.log_final_mailbox_stats();
        }

        let detached = self
            .facets
            .write()
            .await
            .detach(facet_type, &self.id)
            .await
            .map_err(ActorError::FacetError);
        if is_durability {
            self.context.clear_side_effect_recorder();
        }
        detached
    }

    /// Types of the attached facets.
    pub async fn list_facets(&self) -> Vec<String> {
        self.facets.read().await.list_facets()
    }

    /// The facet of type `facet_type` (e.g. "timer", "reminder"), if attached.
    pub async fn get_facet(&self, facet_type: &str) -> Option<Arc<RwLock<Box<dyn Facet>>>> {
        self.facets.read().await.get_facet(facet_type)
    }

    /// The facet container, shared with the node's facet service.
    pub fn facets(&self) -> Arc<RwLock<FacetContainer>> {
        self.facets.clone()
    }

    /// Logs the mailbox state when the durability facet detaches. Queue depth is read from
    /// `Mailbox::get_stats`; the mailbox owner (channel crate) publishes the mailbox series.
    fn log_final_mailbox_stats(&self) {
        let stats = self.mailbox.get_stats();
        tracing::info!(
            actor_id = %self.id,
            mailbox_backend = %stats.backend_type,
            mailbox_size = stats.total_size(),
            data_queue_size = stats.data_queue_size,
            ctrl_queue_size = stats.ctrl_queue_size,
            total_enqueued = stats.total_enqueued,
            total_dequeued = stats.total_dequeued,
            "Detaching durability facet; final mailbox stats"
        );
    }
}
