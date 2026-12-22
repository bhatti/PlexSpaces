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

//! Static lifecycle hooks that run for every actor (`on_activate`, `on_deactivate`) and runtime
//! behavior replacement (`become`/`unbecome`).
//!
//! "Static for core, facets for dynamic": activation and deactivation are state transitions with
//! metrics, not extension points. Behavior-level init and cleanup are the `Actor::init` and
//! `Actor::terminate` hooks, called by `startup` and `shutdown`.

use tokio::sync::RwLock;
use tracing::Instrument;

use super::metrics::ActorLabels;
use super::state::transition;
use super::{ActorInstance, ActorState};
use crate::{Actor as ActorTrait, ActorError, ActorId};

impl ActorInstance {
    /// Moves the actor from `Activating` to `Active` and counts it in the active-actor gauge.
    ///
    /// Runs after init and the facet hooks; the message loop is spawned afterwards.
    pub(super) async fn on_activate(&self, labels: &ActorLabels) {
        let facet_count = self.facets.read().await.get_facet_count();
        let span = tracing::debug_span!("actor.activate", actor_id = %self.id, facet_count);
        async {
            transition(&self.state, labels, ActorState::ActorStateActive).await;

            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(actor_id = %self.id, "Actor activated");
            }
        }
        .instrument(span)
        .await;
    }

    /// Replaces the behavior; the current one is pushed on the stack so
    /// [`unbecome`](Self::unbecome) can restore it.
    pub async fn r#become(&self, new_behavior: Box<dyn ActorTrait>) -> Result<(), ActorError> {
        let mut behavior = self.behavior.write().await;
        let previous = std::mem::replace(&mut *behavior, new_behavior);
        self.behavior_stack().push(previous);
        Ok(())
    }

    /// Restores the behavior replaced by the latest [`become`](Self::become).
    pub async fn unbecome(&self) -> Result<(), ActorError> {
        let mut behavior = self.behavior.write().await;
        let previous = self.behavior_stack().pop();
        match previous {
            Some(previous) => {
                *behavior = previous;
                Ok(())
            }
            None => Err(ActorError::NoBehaviorToRestore),
        }
    }
}

/// Moves a stopping actor through `Deactivating` to `Terminated` and removes it from the
/// active-actor gauge. The only place that writes `Terminated`.
pub(super) async fn on_deactivate(
    state: &RwLock<ActorState>,
    actor_id: &ActorId,
    labels: &ActorLabels,
) {
    let span = tracing::debug_span!("actor.deactivate", actor_id = %actor_id);
    async {
        transition(state, labels, ActorState::ActorStateDeactivating).await;
        transition(state, labels, ActorState::ActorStateTerminated).await;

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id = %actor_id, "Actor deactivated");
        }
    }
    .instrument(span)
    .await;
}
