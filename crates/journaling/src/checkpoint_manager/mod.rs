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

//! Checkpoint manager for periodic actor state snapshots
//!
//! Why: recovery restores a checkpoint plus a short journal delta instead of replaying the
//! whole journal. This module decides when a checkpoint is due, writes it (optionally
//! compressed), enforces retention and truncation, and validates and decompresses checkpoints
//! on load.
//!
//! ## Purpose
//! Provides automatic checkpoint creation to speed up actor recovery. Instead of replaying the
//! full journal, actors restore from a checkpoint and replay the entries after it.
//!
//! ## Architecture Context
//! Part of PlexSpaces durability. One manager serves one actor: the `DurabilityFacet` builds it
//! on attach and drops it on detach. Calls for an actor are serialized by the facet.
//!
//! ## How It Works
//! ```text
//! Normal operation:
//! 1. Actor processes messages -> journal entries written
//! 2. is_due(sequence) is true once `entry_interval` entries (or `time_interval`) have passed
//! 3. Facet captures actor state; the manager compresses and saves the checkpoint
//! 4. Older checkpoints beyond `retention_count` and, with `auto_truncate`, journal entries
//!    covered by the checkpoint are deleted
//!
//! Recovery:
//! 1. Load the latest checkpoint (validated for schema version, decompressed)
//! 2. Restore actor state, then replay the journal entries after the checkpoint
//! ```
//!
//! ## Example
//! ```rust,no_run
//! use plexspaces_common::{RequestContext, RequestContextExt};
//! use plexspaces_journaling::*;
//!
//! # async fn example() -> JournalResult<()> {
//! let config = CheckpointConfig {
//!     enabled: true,
//!     entry_interval: 100,  // every 100 journal entries
//!     time_interval: None,  // or every T seconds
//!     compression: CompressionType::CompressionTypeNone as i32,
//!     retention_count: 2,   // keep the last 2 checkpoints
//!     auto_truncate: true,  // delete entries covered by a checkpoint
//!     async_checkpointing: false,
//!     metadata: Default::default(),
//! };
//!
//! let storage: std::sync::Arc<dyn JournalStorage> =
//!     std::sync::Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
//! let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
//! let manager = CheckpointManager::new(storage, ctx, "actor-123", config, 1);
//!
//! // Called by the DurabilityFacet after each message with the journal's current sequence.
//! let actor_state = vec![1, 2, 3]; // serialized actor state
//! if let Some(checkpoint_seq) = manager.maybe_checkpoint(150, actor_state).await? {
//!     println!("Checkpoint created at sequence {checkpoint_seq}");
//! }
//! # Ok(())
//! # }
//! ```

use crate::{
    Checkpoint, CheckpointConfig, CheckpointManagerStats, CompressionType, JournalError,
    JournalResult, JournalStorage,
};
use plexspaces_common::RequestContext;
use plexspaces_proto::prost_types;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

#[cfg(all(test, feature = "sqlite-backend"))]
mod tests;

/// Zstd level used for checkpoint state: a good ratio at a cost that is acceptable off the
/// message hot path.
#[cfg(feature = "compression-zstd")]
const ZSTD_LEVEL: i32 = 3;

/// Checkpoint progress and statistics, guarded by a short synchronous lock that is never held
/// across an `.await`.
struct Progress {
    /// Sequence of the latest checkpoint, if any.
    last_sequence: Option<u64>,
    /// When the latest checkpoint was written (or the manager was created).
    last_time: Instant,
    checkpoints_created: u64,
    total_duration: Duration,
    last_checkpoint_size: u64,
    entries_truncated: u64,
    last_checkpoint_at: Option<prost_types::Timestamp>,
}

/// Checkpoint manager for one actor's periodic state snapshots
///
/// ## Purpose
/// Decides when a checkpoint is due from the entry and time intervals, writes it, manages
/// checkpoint retention and journal truncation, and enforces schema version compatibility.
///
/// ## Schema Versioning
/// - Each checkpoint stores the actor's current schema version
/// - On load, version is validated against the actor's current version
/// - Prevents loading incompatible checkpoints (forward compatibility)
pub struct CheckpointManager {
    storage: Arc<dyn JournalStorage>,
    /// Tenant and namespace every checkpoint call is scoped to.
    ctx: RequestContext,
    actor_id: String,
    config: CheckpointConfig,
    /// Actor state schema version; versions start at 1.
    schema_version: u32,
    progress: Mutex<Progress>,
}

impl CheckpointManager {
    /// Create a checkpoint manager for `actor_id`
    ///
    /// ## Arguments
    /// * `storage` - Journal storage backend as trait object
    /// * `ctx` - Tenant and namespace the actor's checkpoints are stored under
    /// * `actor_id` - Actor whose checkpoints this manager writes and loads
    /// * `config` - Checkpoint configuration from proto
    /// * `schema_version` - Actor state schema version (1 is the initial schema)
    ///
    /// ## Example
    /// ```rust
    /// # use plexspaces_common::{RequestContext, RequestContextExt};
    /// # use plexspaces_journaling::*;
    /// # async fn example() -> JournalResult<()> {
    /// let storage: std::sync::Arc<dyn JournalStorage> =
    ///     std::sync::Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    /// let config = CheckpointConfig {
    ///     enabled: true,
    ///     entry_interval: 100,
    ///     time_interval: None,
    ///     compression: CompressionType::CompressionTypeNone as i32,
    ///     retention_count: 2,
    ///     auto_truncate: true,
    ///     async_checkpointing: false,
    ///     metadata: Default::default(),
    /// };
    /// let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
    /// let manager = CheckpointManager::new(storage, ctx, "actor-123", config, 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(
        storage: Arc<dyn JournalStorage>,
        ctx: RequestContext,
        actor_id: impl Into<String>,
        config: CheckpointConfig,
        schema_version: u32,
    ) -> Self {
        Self {
            storage,
            ctx,
            actor_id: actor_id.into(),
            config,
            schema_version,
            progress: Mutex::new(Progress {
                last_sequence: None,
                last_time: Instant::now(),
                checkpoints_created: 0,
                total_duration: Duration::ZERO,
                last_checkpoint_size: 0,
                entries_truncated: 0,
                last_checkpoint_at: None,
            }),
        }
    }

    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records that a checkpoint at `sequence` already exists, so the next interval is
    /// measured from it. Called after restoring from a checkpoint on activation.
    pub fn seed_last_checkpoint(&self, sequence: u64) {
        let mut progress = self.progress();
        progress.last_sequence = Some(sequence);
        progress.last_time = Instant::now();
    }

    /// Whether a checkpoint is due at `current_sequence`: checkpointing is enabled and either
    /// the entry interval has been reached since the last checkpoint or the time interval has
    /// elapsed. Cheap and synchronous so the facet can ask before capturing actor state.
    pub fn is_due(&self, current_sequence: u64) -> bool {
        if !self.config.enabled {
            return false;
        }
        let progress = self.progress();
        let since_last = current_sequence.saturating_sub(progress.last_sequence.unwrap_or(0));
        let entries_due = self.config.entry_interval > 0 && since_last >= self.config.entry_interval;
        let time_due = self
            .config
            .time_interval
            .as_ref()
            .and_then(|interval| Duration::try_from(interval.clone()).ok())
            .is_some_and(|interval| progress.last_time.elapsed() >= interval);
        entries_due || time_due
    }

    /// Creates a checkpoint if one is due.
    ///
    /// ## Returns
    /// `Ok(Some(sequence))` if a checkpoint was created, `Ok(None)` if none was due.
    ///
    /// ## Errors
    /// Compression or storage errors while saving, pruning or truncating.
    pub async fn maybe_checkpoint(
        &self,
        current_sequence: u64,
        state_data: Vec<u8>,
    ) -> JournalResult<Option<u64>> {
        if !self.is_due(current_sequence) {
            return Ok(None);
        }
        self.save_checkpoint_now(current_sequence, state_data).await
    }

    /// Creates and persists a checkpoint immediately, then applies retention and truncation.
    ///
    /// Used on graceful stop and EXIT so durable actors save their latest state even when the
    /// interval has not been reached. A checkpoint at a sequence that is already checkpointed
    /// is not written twice.
    ///
    /// ## Returns
    /// `Ok(Some(sequence))` if a checkpoint was written, `Ok(None)` if `sequence` was already
    /// checkpointed.
    ///
    /// ## Errors
    /// Compression or storage errors while saving, pruning or truncating.
    pub async fn save_checkpoint_now(
        &self,
        sequence: u64,
        state_data: Vec<u8>,
    ) -> JournalResult<Option<u64>> {
        if self
            .progress()
            .last_sequence
            .is_some_and(|last| last >= sequence)
        {
            return Ok(None);
        }

        let start = Instant::now();
        let checkpoint = self.encode_checkpoint(sequence, state_data)?;
        self.storage.save_checkpoint(&self.ctx, &checkpoint).await?;
        self.record_saved(&checkpoint, start.elapsed());

        if self.config.retention_count > 0 {
            self.storage
                .prune_checkpoints(&self.ctx, &self.actor_id, self.config.retention_count)
                .await?;
        }
        if self.config.auto_truncate {
            // Entries up to the checkpoint's sequence are covered by it; recovery replays
            // from the entry after it.
            let truncated = self.storage.truncate_to(&self.ctx, &self.actor_id, sequence).await?;
            self.progress().entries_truncated += truncated;
        }
        Ok(Some(sequence))
    }

    /// Updates progress and statistics after a checkpoint was saved.
    fn record_saved(&self, checkpoint: &Checkpoint, duration: Duration) {
        let mut progress = self.progress();
        progress.last_sequence = Some(checkpoint.sequence);
        progress.last_time = Instant::now();
        progress.checkpoints_created += 1;
        progress.total_duration += duration;
        progress.last_checkpoint_size = checkpoint.state_data.len() as u64;
        progress.last_checkpoint_at = checkpoint.timestamp.clone();
    }

    /// Builds the checkpoint to store: state compressed per the configuration, stamped with
    /// the current schema version.
    fn encode_checkpoint(&self, sequence: u64, state_data: Vec<u8>) -> JournalResult<Checkpoint> {
        let compression = parse_compression(self.config.compression)?;
        Ok(Checkpoint {
            actor_id: self.actor_id.clone(),
            sequence,
            timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
            state_data: compress(compression, state_data)?,
            compression: self.config.compression,
            metadata: self.config.metadata.clone(),
            state_schema_version: self.schema_version,
        })
    }

    /// Returns `checkpoint` with its state decompressed according to the compression it was
    /// stored with (not the manager's current setting), so checkpoints written before a
    /// configuration change stay readable.
    ///
    /// ## Errors
    /// `JournalError::Decompression` if the data is corrupt or the compression feature is not
    /// enabled.
    pub fn decode_checkpoint(&self, mut checkpoint: Checkpoint) -> JournalResult<Checkpoint> {
        let compression = parse_compression(checkpoint.compression)?;
        if compression != CompressionType::CompressionTypeNone {
            checkpoint.state_data = decompress(compression, checkpoint.state_data)?;
            checkpoint.compression = CompressionType::CompressionTypeNone as i32;
        }
        Ok(checkpoint)
    }

    /// Get current checkpoint manager statistics
    ///
    /// The average duration is the true mean over all checkpoints created.
    pub fn stats(&self) -> CheckpointManagerStats {
        let progress = self.progress();
        let avg_checkpoint_duration = (progress.checkpoints_created > 0)
            .then(|| progress.total_duration / progress.checkpoints_created as u32)
            .and_then(|avg| prost_types::Duration::try_from(avg).ok());
        CheckpointManagerStats {
            checkpoints_created: progress.checkpoints_created,
            avg_checkpoint_duration,
            last_checkpoint_size: progress.last_checkpoint_size,
            entries_truncated: progress.entries_truncated,
            last_checkpoint_at: progress.last_checkpoint_at.clone(),
        }
    }

    /// Sequence of the latest checkpoint this manager wrote or was seeded with, or 0.
    pub fn last_checkpoint_sequence(&self) -> u64 {
        self.progress().last_sequence.unwrap_or(0)
    }

    /// Validate checkpoint schema version compatibility
    ///
    /// ## Validation Rules
    /// - Version 0 (no version recorded): **REJECT**
    /// - Checkpoint version > current version: **REJECT** (forward incompatibility)
    /// - Same or older checkpoint version: **ACCEPT**
    ///
    /// ## Errors
    /// `JournalError::IncompatibleSchemaVersion` if the version is 0 or greater than the
    /// current version.
    pub fn validate_checkpoint_version(&self, checkpoint: &Checkpoint) -> JournalResult<()> {
        let version = checkpoint.state_schema_version;
        if version == 0 || version > self.schema_version {
            return Err(JournalError::IncompatibleSchemaVersion {
                checkpoint_version: version,
                current_version: self.schema_version,
                actor_id: checkpoint.actor_id.clone(),
            });
        }
        Ok(())
    }

    /// Load the latest checkpoint, validate its schema version and decompress its state.
    ///
    /// ## Errors
    /// - `JournalError::CheckpointNotFound` if no checkpoint exists
    /// - `JournalError::IncompatibleSchemaVersion` if the version is incompatible
    /// - `JournalError::Decompression` if the state cannot be decompressed
    pub async fn load_validated_checkpoint(&self) -> JournalResult<Checkpoint> {
        let checkpoint = self.storage.get_latest_checkpoint(&self.ctx, &self.actor_id).await?;
        self.validate_checkpoint_version(&checkpoint)?;
        self.decode_checkpoint(checkpoint)
    }

    /// Current actor state schema version managed by this CheckpointManager
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }
}

fn parse_compression(value: i32) -> JournalResult<CompressionType> {
    CompressionType::try_from(value)
        .map(|compression| match compression {
            CompressionType::CompressionTypeUnspecified => CompressionType::CompressionTypeNone,
            other => other,
        })
        .map_err(|_| JournalError::Compression(format!("Unknown compression type: {value}")))
}

fn compress(compression: CompressionType, data: Vec<u8>) -> JournalResult<Vec<u8>> {
    match compression {
        CompressionType::CompressionTypeZstd => compress_zstd(data),
        CompressionType::CompressionTypeSnappy => compress_snappy(data),
        _ => Ok(data),
    }
}

fn decompress(compression: CompressionType, data: Vec<u8>) -> JournalResult<Vec<u8>> {
    match compression {
        CompressionType::CompressionTypeZstd => decompress_zstd(data),
        CompressionType::CompressionTypeSnappy => decompress_snappy(data),
        _ => Ok(data),
    }
}

#[cfg(feature = "compression-zstd")]
fn compress_zstd(data: Vec<u8>) -> JournalResult<Vec<u8>> {
    zstd::encode_all(&data[..], ZSTD_LEVEL).map_err(|e| JournalError::Compression(e.to_string()))
}

#[cfg(not(feature = "compression-zstd"))]
fn compress_zstd(_data: Vec<u8>) -> JournalResult<Vec<u8>> {
    Err(JournalError::Compression(
        "ZSTD compression not enabled (enable 'compression-zstd' feature)".to_string(),
    ))
}

#[cfg(feature = "compression-zstd")]
fn decompress_zstd(data: Vec<u8>) -> JournalResult<Vec<u8>> {
    zstd::decode_all(&data[..]).map_err(|e| JournalError::Decompression(e.to_string()))
}

#[cfg(not(feature = "compression-zstd"))]
fn decompress_zstd(_data: Vec<u8>) -> JournalResult<Vec<u8>> {
    Err(JournalError::Decompression(
        "ZSTD compression not enabled (enable 'compression-zstd' feature)".to_string(),
    ))
}

#[cfg(feature = "compression-snappy")]
fn compress_snappy(data: Vec<u8>) -> JournalResult<Vec<u8>> {
    snap::raw::Encoder::new()
        .compress_vec(&data)
        .map_err(|e| JournalError::Compression(e.to_string()))
}

#[cfg(not(feature = "compression-snappy"))]
fn compress_snappy(_data: Vec<u8>) -> JournalResult<Vec<u8>> {
    Err(JournalError::Compression(
        "Snappy compression not enabled (enable 'compression-snappy' feature)".to_string(),
    ))
}

#[cfg(feature = "compression-snappy")]
fn decompress_snappy(data: Vec<u8>) -> JournalResult<Vec<u8>> {
    snap::raw::Decoder::new()
        .decompress_vec(&data)
        .map_err(|e| JournalError::Decompression(e.to_string()))
}

#[cfg(not(feature = "compression-snappy"))]
fn decompress_snappy(_data: Vec<u8>) -> JournalResult<Vec<u8>> {
    Err(JournalError::Decompression(
        "Snappy compression not enabled (enable 'compression-snappy' feature)".to_string(),
    ))
}
