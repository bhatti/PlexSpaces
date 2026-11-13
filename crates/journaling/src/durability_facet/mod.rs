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

//! Durability facet for optional actor durability
//!
//! ## Purpose
//! Provides Restate-inspired durable execution for actors through journaling
//! and deterministic replay. 100% optional via facet pattern.
//!
//! ## Architecture Context
//! Part of PlexSpaces Pillar 3 (Durability). Implements facet pattern for
//! dynamic durability attachment - actors without this facet have zero overhead.
//!
//! ## How It Works
//! ```text
//! Normal execution, per message:
//! 1. before_method -> journal MessageReceived
//! 2. The handler runs; each ctx.run(..) step is journaled as it completes (SideEffectExecuted)
//! 3. after_method  -> journal MessageProcessed (success); on_error -> MessageProcessed (failure)
//! 4. Checkpoint when the configured interval is reached
//!
//! Recovery after a crash (on_attach):
//! 1. Load the latest checkpoint (validated, decompressed) and restore actor state from it
//! 2. Read the journal entries after the checkpoint
//! 3. Replay each message that succeeded or was in flight through the actor; its ctx.run steps
//!    return their journaled results instead of running again. Messages that already failed
//!    are not re-run
//! 4. Continue normal execution
//! ```
//!
//! ## Delivery semantics
//! - A message that was in flight at the crash is delivered again (at-least-once).
//! - A `ctx.run` step that completed before the crash is never run again (effectively-once);
//!   a step in flight at the crash may run again.
//!
//! ## Configuration
//! JSON keys (all optional): `checkpoint_interval` (journal entries, 0 disables, default 100),
//! `checkpoint_timeout_secs` (also checkpoint when this much time has passed),
//! `replay_on_activation` (default true), `cache_side_effects` (default true; when false
//! `ctx.run` steps run every time and are not journaled), `compression` (`CompressionType`
//! value), `state_schema_version` (default 1), `checkpoint_retention_count` (checkpoints to
//! keep, default 2, 0 keeps all) and `auto_truncate` (delete journal entries covered by a
//! checkpoint, default false). Invalid values are rejected when the facet attaches.
//!
//! ## Example
//! ```rust,no_run
//! use plexspaces_facet::Facet;
//! use plexspaces_journaling::{create_journal_storage_from_shared_db, DurabilityFacet};
//! use plexspaces_proto::storage::v1::SharedDbConfig;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let shared_db = SharedDbConfig {
//!     connection_string: "sqlite:///tmp/journal.db".to_string(),
//!     ..Default::default()
//! };
//! let storage = create_journal_storage_from_shared_db(&shared_db).await?;
//!
//! let config = serde_json::json!({
//!     "checkpoint_interval": 100,
//!     "replay_on_activation": true,
//! });
//! let mut facet = DurabilityFacet::new(storage, config, 50);
//!
//! // Attaching restores state from the latest checkpoint and replays the journal after it.
//! facet.on_attach("actor-123", serde_json::json!({})).await?;
//! # Ok(())
//! # }
//! ```

mod attach;
mod checkpointing;
mod config;
mod facet_impl;
mod journal;
mod metrics;
mod promises;
mod replay;
#[cfg(all(test, feature = "sqlite-backend"))]
mod tests;

use crate::execution_context::ExecutionContextImpl;
use crate::{
    Checkpoint, CheckpointManager, CheckpointStateAdapter, DurabilityConfig, JournalError,
    JournalResult, JournalStorage, ReplayHandler, StateLoader,
};
use metrics::DurabilityMetrics;
use plexspaces_common::RequestContext;
use plexspaces_service_traits::SideEffectRecorder;
use promises::Promises;
use serde_json::Value;
use std::sync::{Arc, PoisonError, RwLock as StdRwLock};
use tokio::sync::RwLock;

/// Late-bound collaborator installed through a `set_*` method.
///
/// Why: the actor runtime installs the replay handler, state loader and checkpoint adapter
/// after the facet is built. Readers clone the `Arc` out under a short synchronous lock so no
/// lock is ever held across an `.await` while the collaborator runs.
struct Slot<T: ?Sized>(StdRwLock<Option<Arc<T>>>);

impl<T: ?Sized> Slot<T> {
    fn empty() -> Self {
        Self(StdRwLock::new(None))
    }

    fn set(&self, value: Arc<T>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(value);
    }

    fn get(&self) -> Option<Arc<T>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn clear(&self) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// State that exists only while the facet is attached to an actor.
struct Attached {
    /// Actor this facet journals for.
    actor_id: String,
    /// Tenant and namespace injected by the facet container; scopes every journal call.
    ctx: RequestContext,
    /// Metric handles resolved once for the tenant and namespace.
    metrics: DurabilityMetrics,
    /// Checkpoint scheduling and persistence for this actor.
    checkpoints: CheckpointManager,
}

/// Durability facet providing journaling and deterministic replay
///
/// ## Purpose
/// Implements the Facet trait to add durability to actors without modifying
/// the actor core. Transparently journals all operations and enables replay.
///
/// ## Design
/// - Wraps a JournalStorage backend (SQLite, PostgreSQL, DynamoDB)
/// - Owns the actor's execution context: journal sequence, per-message `ctx.run` steps
/// - Uses a CheckpointManager (per attachment) for periodic snapshots
/// - Intercepts before/after/error of each method call via the Facet trait
///
/// Implementation is split by concern: `config` (JSON config parsing), `attach` (checkpoint
/// restore + activation), `replay` (journal replay), `journal` (per-message entries),
/// `checkpointing` (periodic/stop/exit checkpoints), `promises` (durable promises) and
/// `facet_impl` (the `Facet` trait glue).
pub struct DurabilityFacet {
    /// Facet configuration as Value (immutable, for Facet trait)
    config_value: Value,

    /// Facet priority (immutable)
    priority: i32,

    /// Parsed configuration, or the validation error reported when the facet attaches.
    config: Result<DurabilityConfig, String>,

    /// Journal storage backend
    storage: Arc<dyn JournalStorage>,

    /// Set by `on_attach`, cleared by `on_detach`
    attached: Option<Attached>,

    /// Journal writer, sequence allocator and `ctx.run` recorder, shared with the actor's
    /// `ActorContext` through [`DurabilityFacet::side_effect_recorder`].
    context: Arc<ExecutionContextImpl>,

    /// Durable promise state
    promises: RwLock<Promises>,

    /// Replay handler for deterministic message replay. Implementations carry their own
    /// `ActorContext`.
    replay_handler: Slot<dyn ReplayHandler>,

    /// State loader for automatic checkpoint state deserialization (optional)
    state_loader: Slot<dyn StateLoader>,

    /// Framework-owned adapter for automatic checkpoint capture and restore.
    checkpoint_state_adapter: Slot<dyn CheckpointStateAdapter>,
}

impl DurabilityFacet {
    /// Create a new durability facet
    ///
    /// ## Arguments
    /// * `storage` - Journal storage backend as trait object
    /// * `config` - Facet configuration as Value (can be empty `{}` for defaults); see the
    ///   module documentation for the keys. An invalid value is reported by `on_attach`.
    /// * `priority` - Facet priority (default: 50)
    ///
    /// ## Returns
    /// New DurabilityFacet ready to attach to an actor
    ///
    /// ## Example
    /// ```rust,no_run
    /// # use plexspaces_journaling::*;
    /// # use std::sync::Arc;
    /// # async fn example() -> JournalResult<()> {
    /// let storage: Arc<dyn JournalStorage> = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    /// let config = serde_json::json!({
    ///     "checkpoint_interval": 100,
    ///     "replay_on_activation": true,
    /// });
    ///
    /// let facet = DurabilityFacet::new(storage, config, 50);
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(storage: Arc<dyn JournalStorage>, config: Value, priority: i32) -> Self {
        let parsed = config::parse_config(&config);
        let cache_side_effects = parsed.as_ref().map_or(true, |c| c.cache_side_effects);
        Self {
            config_value: config,
            priority,
            config: parsed,
            context: Arc::new(ExecutionContextImpl::new(
                Arc::clone(&storage),
                cache_side_effects,
            )),
            storage,
            attached: None,
            promises: RwLock::new(Promises::default()),
            replay_handler: Slot::empty(),
            state_loader: Slot::empty(),
            checkpoint_state_adapter: Slot::empty(),
        }
    }

    /// The recorder behind `ActorContext::run`.
    ///
    /// The actor runtime installs it on the actor's context before attaching the facet, so
    /// handlers replayed during activation already receive journaled results.
    pub fn side_effect_recorder(&self) -> Arc<dyn SideEffectRecorder> {
        self.context.clone()
    }

    /// Set replay handler for deterministic message replay.
    ///
    /// # Arguments
    /// * `handler` - Replay handler that will replay messages through the actor's handler.
    ///   The handler is responsible for storing whatever context (e.g. `Arc<ActorContext>`)
    ///   it needs during replay.
    ///
    /// # Notes
    /// - Must be called before `on_attach()` if journaled messages should be replayed
    ///   through the actor; without a handler activation restores checkpoint state only.
    pub async fn set_replay_handler(&self, handler: Box<dyn ReplayHandler>) {
        self.replay_handler.set(Arc::from(handler));
    }

    /// Set state loader for automatic checkpoint state deserialization
    ///
    /// ## Arguments
    /// * `loader` - State loader that will deserialize and restore checkpoint state
    ///
    /// ## Notes
    /// - Optional: If not set, actor must manually call `get_latest_checkpoint()`
    /// - If set, checkpoint state will be automatically loaded during `on_attach()`
    pub async fn set_state_loader(&self, loader: Box<dyn StateLoader>) {
        self.state_loader.set(Arc::from(loader));
    }

    /// Set framework-owned checkpoint adapter for automatic state capture and restore.
    pub async fn set_checkpoint_state_adapter(&self, adapter: Box<dyn CheckpointStateAdapter>) {
        self.checkpoint_state_adapter.set(Arc::from(adapter));
    }

    /// Get latest checkpoint (for manual state loading)
    ///
    /// ## Returns
    /// Latest checkpoint with its state decompressed, `None` if there is no checkpoint.
    /// The schema version is not validated: manual loaders own their migrations.
    ///
    /// ## Notes
    /// - Use this for manual state loading (Restate-style)
    /// - If StateLoader is set, automatic loading will be used instead
    pub async fn get_latest_checkpoint(&self) -> JournalResult<Option<Checkpoint>> {
        let attached = self.attached_for_journal()?;
        match self.storage.get_latest_checkpoint(&attached.ctx, &attached.actor_id).await {
            Ok(checkpoint) => attached.checkpoints.decode_checkpoint(checkpoint).map(Some),
            Err(JournalError::CheckpointNotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Get storage backend (for facet recreation during reactivation)
    ///
    /// ## Returns
    /// Clone of the storage backend
    ///
    /// ## Notes
    /// This is used when reactivating suspended virtual actors to recreate the DurabilityFacet
    /// with the same storage backend.
    pub fn get_storage(&self) -> Arc<dyn JournalStorage> {
        Arc::clone(&self.storage)
    }

    /// The attach state, or the error `JournalResult` callers report when not attached.
    fn attached_for_journal(&self) -> JournalResult<&Attached> {
        self.attached.as_ref().ok_or(JournalError::NotAttached)
    }
}
