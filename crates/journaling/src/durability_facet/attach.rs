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

//! Activation: attach identity, restore checkpoint state, replay the journal delta.
//!
//! Why separate: `on_attach` is a sequence of distinct recovery steps (validate checkpoint,
//! restore state, read the delta, replay, load promises). Each step lives in a named method
//! here so the `Facet::on_attach` glue stays a short list of calls.

use super::config::checkpoint_config;
use super::metrics::DurabilityMetrics;
use super::{Attached, DurabilityFacet};
use crate::tenant_scope::TenantScope;
use crate::{Checkpoint, CheckpointManager, DurabilityConfig, JournalEntry, JournalError};
use plexspaces_common::RequestContextExt;
use plexspaces_facet::FacetError;
use serde_json::Value;
use std::time::Instant;

/// Maps a recovery failure to the `FacetError` activation reports.
fn attachment_error(e: impl std::fmt::Display) -> FacetError {
    FacetError::AttachmentFailed(e.to_string())
}

impl DurabilityFacet {
    /// Attaches to `actor_id`: validates the config, records identity and scope, then recovers.
    /// On failure the facet is left detached.
    pub(super) async fn activate(
        &mut self,
        actor_id: &str,
        attach_config: &Value,
    ) -> Result<(), FacetError> {
        let config = self.config.clone().map_err(FacetError::InvalidConfig)?;
        self.attach_identity(actor_id, attach_config, &config)?;

        let recovered = match self.attached.as_ref() {
            Some(attached) => self.recover(attached, &config).await,
            None => Err(attachment_error("attach state missing")),
        };
        if recovered.is_err() {
            self.reset_attachment();
        }
        recovered
    }

    /// Records the actor id plus tenant/namespace scope, resolves metric handles and builds
    /// the actor's checkpoint manager.
    fn attach_identity(
        &mut self,
        actor_id: &str,
        attach_config: &Value,
        config: &DurabilityConfig,
    ) -> Result<(), FacetError> {
        let scope = TenantScope::required("durability", attach_config)?;
        let ctx = scope.request_context();
        let metrics = DurabilityMetrics::new(&scope);
        self.context
            .bind(ctx.clone(), actor_id, metrics.entries_appended.clone());
        self.attached = Some(Attached {
            actor_id: actor_id.to_string(),
            metrics,
            checkpoints: CheckpointManager::new(
                std::sync::Arc::clone(&self.storage),
                ctx.clone(),
                actor_id,
                checkpoint_config(config),
                config.state_schema_version,
            ),
            ctx,
        });
        Ok(())
    }

    /// Drops everything bound to the actor: attach state, the execution context binding and
    /// the late-bound collaborators (they hold the actor's context and would keep it alive).
    pub(super) fn reset_attachment(&mut self) {
        self.attached = None;
        self.context.unbind();
        self.replay_handler.clear();
        self.state_loader.clear();
        self.checkpoint_state_adapter.clear();
    }

    /// Recovers actor state: checkpoint restore, then replay of the journal delta, then
    /// promise state from the same delta.
    ///
    /// The journal sequence is restored before anything is replayed so entries written during
    /// recovery never reuse a number.
    async fn recover(
        &self,
        attached: &Attached,
        config: &DurabilityConfig,
    ) -> Result<(), FacetError> {
        let checkpoint = self.load_checkpoint(attached).await?;
        let from_sequence = checkpoint.as_ref().map_or(0, |c| c.sequence + 1);
        if let Some(checkpoint) = &checkpoint {
            attached
                .checkpoints
                .seed_last_checkpoint(checkpoint.sequence);
            if config.replay_on_activation {
                self.restore_checkpoint_state(attached, checkpoint).await?;
            }
        }

        let delta = self
            .storage
            .replay_from(&attached.ctx, &attached.actor_id, from_sequence)
            .await
            .map_err(attachment_error)?;
        self.context
            .restore_sequence(Self::last_sequence(&delta, checkpoint.as_ref()));

        if config.replay_on_activation {
            let start = Instant::now();
            let replayed = self.replay_delta(attached, &delta).await;
            attached
                .metrics
                .replay_duration
                .record(start.elapsed().as_secs_f64());
            match replayed {
                Ok(replayed) => {
                    attached.metrics.replays_succeeded.increment(1);
                    Self::log_recovery(attached, from_sequence, &replayed, start.elapsed());
                }
                Err(e) => {
                    attached.metrics.replays_failed.increment(1);
                    return Err(attachment_error(e));
                }
            }
        }

        self.load_promises(&delta).await;
        Ok(())
    }

    /// Highest sequence in the journal: the delta's tail, else the checkpoint's (a fully
    /// truncated journal still has the checkpoint to continue from), else 0.
    fn last_sequence(delta: &[JournalEntry], checkpoint: Option<&Checkpoint>) -> u64 {
        delta
            .last()
            .map(|entry| entry.sequence)
            .or_else(|| checkpoint.map(|c| c.sequence))
            .unwrap_or(0)
    }

    /// Loads the latest checkpoint, validated for schema version and decompressed.
    async fn load_checkpoint(&self, attached: &Attached) -> Result<Option<Checkpoint>, FacetError> {
        match attached.checkpoints.load_validated_checkpoint().await {
            Ok(checkpoint) => Ok(Some(checkpoint)),
            Err(JournalError::CheckpointNotFound(_)) => Ok(None),
            Err(e) => Err(attachment_error(format!("Failed to load checkpoint: {e}"))),
        }
    }

    /// Restores actor state from `checkpoint`.
    ///
    /// The framework-installed [`crate::CheckpointStateAdapter`] is tried first; it reports
    /// `Ok(false)` when the behavior does not handle checkpoint bytes. Then an optional
    /// [`crate::StateLoader`]. If neither restores state the actor loads it manually through
    /// [`DurabilityFacet::get_latest_checkpoint`].
    async fn restore_checkpoint_state(
        &self,
        attached: &Attached,
        checkpoint: &Checkpoint,
    ) -> Result<(), FacetError> {
        if let Some(adapter) = self.checkpoint_state_adapter.get() {
            let restored = adapter
                .restore_state(&checkpoint.state_data)
                .await
                .map_err(|e| {
                    attachment_error(format!("Failed to restore checkpoint state: {e}"))
                })?;
            if restored {
                Self::log_checkpoint_restored(attached, checkpoint, "adapter");
                return Ok(());
            }
        }

        if let Some(loader) = self.state_loader.get() {
            let state = loader.deserialize(&checkpoint.state_data).map_err(|e| {
                attachment_error(format!("Failed to deserialize checkpoint state: {e}"))
            })?;
            loader.restore_state(&state).await.map_err(|e| {
                attachment_error(format!("Failed to restore checkpoint state: {e}"))
            })?;
            Self::log_checkpoint_restored(attached, checkpoint, "state_loader");
        }
        Ok(())
    }

    fn log_checkpoint_restored(attached: &Attached, checkpoint: &Checkpoint, restorer: &str) {
        tracing::info!(
            actor_id = %attached.actor_id,
            tenant_id = %attached.ctx.tenant_id(),
            namespace = %attached.ctx.namespace(),
            sequence = checkpoint.sequence,
            schema_version = checkpoint.state_schema_version,
            restorer,
            "Checkpoint state restored"
        );
    }

    fn log_recovery(
        attached: &Attached,
        from_sequence: u64,
        replayed: &super::replay::Replayed,
        duration: std::time::Duration,
    ) {
        tracing::info!(
            actor_id = %attached.actor_id,
            tenant_id = %attached.ctx.tenant_id(),
            namespace = %attached.ctx.namespace(),
            from_sequence,
            entries = replayed.entries,
            messages_replayed = replayed.messages,
            messages_skipped = replayed.skipped_failed,
            duration_ms = duration.as_millis() as u64,
            "Actor state recovered from journal"
        );
    }
}
