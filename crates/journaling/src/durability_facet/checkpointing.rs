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

//! Checkpoint scheduling: periodic (after a message), graceful stop, and EXIT signal.
//!
//! Why separate: three triggers share one mechanism (capture state via the framework adapter,
//! carry pending promises past the checkpoint, hand the state to the
//! [`crate::CheckpointManager`]) but differ in when they fire and how failures are reported.
//! Keeping them together makes the differences explicit.

use super::metrics::CheckpointMetrics;
use super::{Attached, DurabilityFacet};
use plexspaces_common::RequestContextExt;
use plexspaces_facet::FacetError;
use std::time::Instant;

fn checkpoint_error(e: impl std::fmt::Display) -> FacetError {
    FacetError::InterceptionFailed(e.to_string())
}

impl DurabilityFacet {
    /// Writes a checkpoint after a message when the manager says one is due and the actor
    /// exposes state through the checkpoint adapter.
    pub(super) async fn checkpoint_if_due(&self, attached: &Attached) -> Result<(), FacetError> {
        if !attached.checkpoints.is_due(self.context.current_sequence()) {
            return Ok(());
        }
        self.write_checkpoint(attached, &attached.metrics.checkpoint_interval)
            .await
    }

    /// Writes a checkpoint unconditionally during graceful stop, if the actor exposes state.
    pub(super) async fn checkpoint_on_stop(&self) -> Result<(), FacetError> {
        let Some(attached) = self.attached.as_ref() else {
            return Ok(());
        };
        self.write_checkpoint(attached, &attached.metrics.checkpoint_stop)
            .await
    }

    /// Writes a checkpoint of the actor's current state when an EXIT signal arrives, as on
    /// stop. Failure is logged, never fatal, so the exit signal is always processed.
    pub(super) async fn checkpoint_on_exit(&self) {
        let Some(attached) = self.attached.as_ref() else {
            return;
        };
        if let Err(e) = self
            .write_checkpoint(attached, &attached.metrics.checkpoint_exit)
            .await
        {
            tracing::warn!(
                actor_id = %attached.actor_id,
                tenant_id = %attached.ctx.tenant_id(),
                namespace = %attached.ctx.namespace(),
                error = %e,
                "Failed to save checkpoint on EXIT signal"
            );
        }
    }

    /// Captures the actor's state and saves it as a checkpoint at the current sequence. Without
    /// a state adapter or exposed state there is nothing to checkpoint: an empty checkpoint
    /// would restore as an empty actor.
    ///
    /// Pending promises are re-journaled first, after the checkpoint's sequence, so the
    /// journal delta that recovery reads (and truncation leaves behind) still holds them.
    async fn write_checkpoint(
        &self,
        attached: &Attached,
        metrics: &CheckpointMetrics,
    ) -> Result<(), FacetError> {
        let Some(adapter) = self.checkpoint_state_adapter.get() else {
            return Ok(());
        };
        let start = Instant::now();
        let result = async {
            let sequence = self.context.current_sequence();
            let Some(state) = adapter.capture_state().await.map_err(checkpoint_error)? else {
                return Ok(false);
            };
            self.carry_forward_pending_promises()
                .await
                .map_err(checkpoint_error)?;
            let written = attached
                .checkpoints
                .save_checkpoint_now(sequence, state)
                .await
                .map_err(checkpoint_error)?;
            Ok(written.is_some())
        }
        .await;

        match result {
            Ok(true) => {
                metrics.created.increment(1);
                metrics.duration.record(start.elapsed().as_secs_f64());
                Ok(())
            }
            Ok(false) => Ok(()),
            Err(e) => {
                metrics.errors.increment(1);
                Err(e)
            }
        }
    }
}
