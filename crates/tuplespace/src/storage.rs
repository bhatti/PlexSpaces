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

//! TupleSpace Storage Backend Abstraction
//!
//! ## Purpose
//! Defines the storage backend trait that enables pluggable persistence
//! for TupleSpace operations. This follows Proto-First Design - all behavior
//! defined in tuplespace_storage.proto.
//!
//! ## Architecture Context
//! Part of **Pillar 1 (TupleSpace - Linda Model)**. Storage abstraction enables:
//! - **Development**: In-memory (fast, no setup)
//! - **Production**: Redis/PostgreSQL (durable, distributed)
//! - **Edge**: SQLite (embedded, low-resource)
//!
//! ## Storage Providers
//! All providers defined in proto/plexspaces/v1/tuplespace_storage.proto:
//! - `SQLITE`: SQLite embedded (use `:memory:` for in-memory)
//! - `REDIS`: Redis with pub/sub (distributed production)
//! - `POSTGRES`: PostgreSQL with JSONB (ACID transactions)
//! - `DYNAMODB`: DynamoDB (AWS managed)
//!
//! ## Design Decisions
//! - **Proto-First**: StorageProvider enum and configs defined in proto
//! - **Async**: All operations async for I/O efficiency
//! - **Pattern Matching**: Exact, wildcard, type-based (from proto)
//! - **Leases**: TTL-based automatic expiry with renewal (from proto)
//! - **Transactions**: Optional transaction support for consistency
//!
//! ## Scoping
//! A storage is shared by many spaces. [`TupleSpaceStorage::scoped`] returns a view limited to
//! one tenant and namespace; every operation on it touches only that scope. Spaces are built
//! from a root storage by [`crate::TupleSpaceFactory`], never by handing out the root.
//!
//! ## Usage
//! ```rust,ignore
//! use plexspaces_tuplespace::storage::TupleSpaceStorage;
//! use plexspaces_tuplespace::{Pattern, PatternField, Tuple};
//!
//! # async fn example(root: std::sync::Arc<dyn TupleSpaceStorage>) -> Result<(), plexspaces_tuplespace::TupleSpaceError> {
//! let storage = root.scoped("tenant", "namespace");
//! storage.write(Tuple::new(vec![])).await?;
//! let _tuples = storage.read(Pattern::new(vec![PatternField::Wildcard]), None).await?;
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "redis-backend")]
pub mod redis;

#[cfg(feature = "sql-backend")]
pub mod sql;

#[cfg(all(test, any(feature = "sql-backend", feature = "redis-backend", feature = "ddb-backend")))]
mod conformance;

#[cfg(feature = "ddb-backend")]
pub mod ddb;

#[cfg(feature = "ddb-backend")]
pub use ddb::DynamoDBStorage;

use async_trait::async_trait;
use plexspaces_proto::tuplespace::v1::StorageStats;

use crate::{Pattern, Tuple, TupleSpaceError};
#[cfg(any(feature = "sql-backend", feature = "redis-backend", feature = "ddb-backend"))]
use std::future::Future;
use std::time::Duration;

/// Initial and maximum delay between polls of a blocking read or take.
#[cfg(any(feature = "sql-backend", feature = "redis-backend", feature = "ddb-backend"))]
const POLL_START: Duration = Duration::from_millis(10);
#[cfg(any(feature = "sql-backend", feature = "redis-backend", feature = "ddb-backend"))]
const POLL_MAX: Duration = Duration::from_millis(500);

#[cfg(any(feature = "sql-backend", feature = "redis-backend", feature = "ddb-backend"))]
/// Calls `attempt` until it returns tuples or `timeout` passes, backing off between calls.
pub(crate) async fn poll_for_tuples<F, Fut>(timeout: Duration, mut attempt: F) -> Result<Vec<Tuple>, TupleSpaceError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<Tuple>, TupleSpaceError>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut interval = POLL_START;
    loop {
        let found = attempt().await?;
        if !found.is_empty() {
            return Ok(found);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(Vec::new());
        }
        tokio::time::sleep(interval.min(deadline - now)).await;
        interval = (interval * 2).min(POLL_MAX);
    }
}


/// Watch event message for distributed notifications
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WatchEventMessage {
    /// Event type ("Added" or "Removed")
    pub event_type: String,
    /// The tuple that triggered the event
    pub tuple: Tuple,
    /// Pattern that matched (for filtering) - serialized as JSON string
    /// Note: Pattern with Predicate variants cannot be serialized, so we use JSON string
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern_json: Option<String>,
}

/// TupleSpace storage backend trait
///
/// ## Purpose
/// Defines the contract that all storage backends must implement.
/// Follows Linda model operations: write, read, take, count.
///
/// ## Implementation Notes
/// - All methods are async for I/O efficiency
/// - Pattern matching logic handled by storage backend
/// - Lease management (TTL, renewal) handled by storage backend
/// - Transactions are optional (Some backends don't support)
///
/// ## Design from Proto
/// This trait maps directly to TupleSpace operations defined in
/// proto/plexspaces/v1/tuplespace.proto service methods.
#[async_trait]
pub trait TupleSpaceStorage: Send + Sync {
    /// A view of this storage restricted to one tenant and namespace.
    ///
    /// All operations on the returned storage read and write only that scope, so tenants that
    /// share a backend never see each other's tuples. The view shares the backend's connections.
    fn scoped(&self, tenant: &str, namespace: &str) -> std::sync::Arc<dyn TupleSpaceStorage>;

    /// Write tuple to storage
    ///
    /// ## Returns
    /// Tuple ID (ULID) assigned by storage
    ///
    /// ## Errors
    /// - StorageError if write fails
    /// - SerializationError if tuple can't be serialized
    async fn write(&self, tuple: Tuple) -> Result<String, TupleSpaceError>;

    /// Write multiple tuples atomically (if supported)
    ///
    /// ## Returns
    /// Vector of tuple IDs
    ///
    /// ## Notes
    /// - Some backends (PostgreSQL, Redis) support atomic writes
    /// - Others (Memory, SQLite) may write sequentially
    async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<Vec<String>, TupleSpaceError>;

    /// Read tuples matching pattern (non-destructive)
    ///
    /// ## Arguments
    /// - `pattern`: PatternField-based matching (exact, wildcard, type)
    /// - `timeout`: Optional blocking timeout (None = immediate)
    ///
    /// ## Returns
    /// Vector of matching tuples (may be empty if no match)
    ///
    /// ## Blocking Behavior
    /// - If timeout is Some and no tuples match, block until:
    ///   - A matching tuple appears, OR
    ///   - Timeout expires
    /// - If timeout is None, return immediately
    async fn read(
        &self,
        pattern: Pattern,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError>;

    /// Take up to `limit` tuples matching pattern (destructive read)
    ///
    /// ## Arguments
    /// - `pattern`: PatternField-based matching
    /// - `limit`: Maximum number of tuples to remove (`usize::MAX` for all)
    /// - `timeout`: Optional blocking timeout
    ///
    /// ## Returns
    /// The tuples removed from storage, oldest first. Each returned tuple was claimed by this
    /// call alone; concurrent takers never receive the same tuple.
    ///
    /// ## Notes
    /// - Blocks same as read() if timeout specified
    async fn take(
        &self,
        pattern: Pattern,
        limit: usize,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError>;

    /// Count tuples matching pattern
    ///
    /// ## Returns
    /// Number of tuples matching pattern
    async fn count(&self, pattern: Pattern) -> Result<usize, TupleSpaceError>;

    /// Check if any tuples match pattern
    ///
    /// ## Returns
    /// true if at least one tuple matches
    async fn exists(&self, pattern: Pattern) -> Result<bool, TupleSpaceError>;

    /// Renew lease for tuple (if renewable)
    ///
    /// ## Arguments
    /// - `tuple_id`: ID of tuple to renew
    /// - `new_ttl`: Optional new TTL (if None, use original)
    ///
    /// ## Returns
    /// New expiration timestamp
    ///
    /// ## Errors
    /// - TupleNotFound if ID doesn't exist
    /// - LeaseNotRenewable if tuple's lease has renewable=false
    async fn renew_lease(
        &self,
        tuple_id: &str,
        new_ttl: Option<Duration>,
    ) -> Result<chrono::DateTime<chrono::Utc>, TupleSpaceError>;

    /// Clear all tuples in this storage's tenant and namespace
    async fn clear(&self) -> Result<(), TupleSpaceError>;

    /// Get storage statistics (from proto StorageStats)
    async fn stats(&self) -> Result<StorageStats, TupleSpaceError>;

    /// Begin transaction (if supported)
    ///
    /// ## Returns
    /// Transaction ID
    ///
    /// ## Errors
    /// - NotSupported if backend doesn't support transactions
    async fn begin_transaction(&self) -> Result<String, TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "Transactions not supported by this storage backend".to_string(),
        ))
    }

    /// Commit transaction
    async fn commit_transaction(&self, _tx_id: &str) -> Result<(), TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "Transactions not supported by this storage backend".to_string(),
        ))
    }

    /// Abort transaction
    async fn abort_transaction(&self, _tx_id: &str) -> Result<(), TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "Transactions not supported by this storage backend".to_string(),
        ))
    }

    /// Publish watch event for distributed watch notifications (optional)
    ///
    /// ## Purpose
    /// Allows storage backends to publish watch events for cross-node watch support.
    /// If not implemented, watch events are local-only. Events reach only subscribers of the
    /// same tenant and namespace.
    ///
    /// ## Arguments
    /// * `event_type` - Type of event ("Added" or "Removed")
    /// * `tuple` - The tuple that triggered the event
    ///
    /// ## Returns
    /// Success or error (NotSupported if backend doesn't support pub/sub)
    async fn publish_watch_event(
        &self,
        _event_type: &str,
        _tuple: &Tuple,
    ) -> Result<(), TupleSpaceError> {
        // Default: no-op (local watchers only)
        Ok(())
    }

    /// Subscribe to watch events for distributed watch notifications (optional)
    ///
    /// ## Purpose
    /// Allows storage backends to subscribe to watch events from other nodes for this
    /// storage's tenant and namespace. Returns a receiver that yields watch events.
    ///
    /// ## Returns
    /// Receiver for watch events, or NotSupported if backend doesn't support pub/sub
    async fn subscribe_watch_events(
        &self,
    ) -> Result<tokio::sync::mpsc::Receiver<WatchEventMessage>, TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "Watch event subscription not supported by this storage backend".to_string(),
        ))
    }
}
