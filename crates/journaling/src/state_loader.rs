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

//! StateLoader trait for automatic checkpoint state deserialization
//!
//! ## Purpose
//! Provides automatic checkpoint state loading and deserialization for actors
//! that support it. This enables Azure Durable Functions-style automatic state
//! restoration, while still allowing manual override (Restate-style) for
//! complex actors with schema migrations.
//!
//! ## Architecture Context
//! Part of Phase 9.1: Deterministic Replay. The StateLoader trait enables
//! hybrid state loading: automatic by default, manual override available.
//!
//! ## Design
//! - Optional trait (actors can implement for automatic loading)
//! - If not implemented, actor must manually call `get_latest_checkpoint()`
//! - Schema version validation happens automatically (framework-level)
//! - Actor controls deserialization format (flexible)
//!
//! ## Example
//! ```rust,no_run
//! use plexspaces_journaling::{JournalError, JournalResult, StateLoader};
//! use serde_json::Value;
//! use std::sync::atomic::{AtomicU64, Ordering};
//!
//! struct CounterActor {
//!     count: AtomicU64,
//! }
//!
//! #[async_trait::async_trait]
//! impl StateLoader for CounterActor {
//!     fn deserialize(&self, state_data: &[u8]) -> JournalResult<Value> {
//!         serde_json::from_slice(state_data)
//!             .map_err(|e| JournalError::Serialization(e.to_string()))
//!     }
//!
//!     async fn restore_state(&self, state: &Value) -> JournalResult<()> {
//!         let count = state["count"]
//!             .as_u64()
//!             .ok_or_else(|| JournalError::Serialization("missing count".to_string()))?;
//!         self.count.store(count, Ordering::SeqCst);
//!         Ok(())
//!     }
//!
//!     fn schema_version(&self) -> u32 {
//!         1
//!     }
//! }
//!
//! # async fn example() -> JournalResult<()> {
//! let actor = CounterActor { count: AtomicU64::new(0) };
//! let state = actor.deserialize(br#"{"count": 3}"#)?;
//! actor.restore_state(&state).await?;
//! assert_eq!(actor.count.load(Ordering::SeqCst), 3);
//! # Ok(())
//! # }
//! ```

use crate::JournalResult;
use async_trait::async_trait;
use serde_json::Value;

/// Trait for automatic checkpoint state loading
///
/// ## Purpose
/// Enables automatic state deserialization and restoration for actors that
/// support it. This provides Azure Durable Functions-style simplicity while
/// maintaining Restate-style flexibility (manual override available).
///
/// ## Thread Safety
/// Must be Send + Sync for use in async contexts with Arc<RwLock<>>.
///
/// ## Design
/// - Optional trait (actors can implement for automatic loading)
/// - If not implemented, actor must manually call `get_latest_checkpoint()`
/// - Schema version validation happens automatically (framework-level)
/// - Actor controls deserialization format (flexible)
#[async_trait]
pub trait StateLoader: Send + Sync {
    /// Deserialize checkpoint state data
    ///
    /// ## Arguments
    /// * `state_data` - Serialized state bytes from checkpoint
    ///
    /// ## Returns
    /// Deserialized state as JSON Value (flexible format)
    ///
    /// ## Errors
    /// - Deserialization errors (e.g., invalid format)
    /// - Corrupted state data
    fn deserialize(&self, state_data: &[u8]) -> JournalResult<Value>;

    /// Restore state to actor
    ///
    /// ## Arguments
    /// * `state` - Deserialized state (from `deserialize()`)
    ///
    /// ## Returns
    /// `Ok(())` if restoration succeeded, error otherwise
    ///
    /// ## Errors
    /// - State restoration errors (e.g., invalid state)
    /// - Type conversion errors
    ///
    /// ## Notes
    /// - Called after `deserialize()` during checkpoint loading
    /// - Actor should restore its internal state from the Value
    /// - This happens BEFORE delta replay starts
    async fn restore_state(&self, state: &Value) -> JournalResult<()>;

    /// Get current state schema version
    ///
    /// ## Returns
    /// Current schema version number (used for validation)
    ///
    /// ## Notes
    /// - Framework validates checkpoint schema version against this
    /// - Prevents loading incompatible checkpoints
    /// - Increment when making breaking state format changes
    fn schema_version(&self) -> u32;
}

/// Framework-owned bridge for automatic checkpoint capture and restoration.
///
/// Durability remains a dynamic facet capability. The runtime injects this
/// adapter automatically so actors do not need durability-specific client code.
#[async_trait]
pub trait CheckpointStateAdapter: Send + Sync {
    /// Capture the current actor state for a checkpoint.
    async fn capture_state(&self) -> JournalResult<Option<Vec<u8>>>;

    /// Restore actor state from checkpoint bytes.
    async fn restore_state(&self, state_data: &[u8]) -> JournalResult<bool>;
}
