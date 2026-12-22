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

//! `StateLoader`: optional trait that lets the framework deserialize and restore an actor's
//! checkpoint automatically. Actors that skip it call `get_latest_checkpoint()` and restore by
//! hand, which suits state with schema migrations. The framework validates the checkpoint's
//! schema version against [`StateLoader::schema_version`] before restoring.
//!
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

/// Optional hook for automatic checkpoint restore. Must be `Send + Sync`.
#[async_trait]
pub trait StateLoader: Send + Sync {
    /// Decode checkpoint bytes into JSON; errors on invalid or corrupted data.
    fn deserialize(&self, state_data: &[u8]) -> JournalResult<Value>;

    /// Restore the actor from the decoded state, before delta replay starts.
    async fn restore_state(&self, state: &Value) -> JournalResult<()>;

    /// Current state schema version; bump it on breaking state-format changes so incompatible
    /// checkpoints are refused.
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
