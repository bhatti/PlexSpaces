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

//! Pluggable persistence for tuplespaces (in-memory, SQLite/PostgreSQL, Redis, DynamoDB).
//!
//! One storage is shared by many spaces. [`TupleSpaceStorage::scoped`] returns a view limited
//! to one tenant and namespace; every operation on it touches only that scope. Spaces are built
//! from a root storage by [`crate::TupleSpaceFactory`], never by handing out the root.
//! The provider enum and configs live in `proto/plexspaces/v1/tuplespace/`.
//!
//! # Example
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

#[cfg(all(
    test,
    any(
        feature = "sql-backend",
        feature = "redis-backend",
        feature = "ddb-backend"
    )
))]
mod conformance;

#[cfg(feature = "ddb-backend")]
pub mod ddb;

#[cfg(feature = "ddb-backend")]
pub use ddb::DynamoDBStorage;

use async_trait::async_trait;
use plexspaces_proto::tuplespace::v1::StorageStats;

use crate::{Pattern, Tuple, TupleSpaceError};
#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend"
))]
use std::future::Future;
use std::time::Duration;

/// Initial and maximum delay between polls of a blocking read or take.
#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend"
))]
const POLL_START: Duration = Duration::from_millis(10);
#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend"
))]
const POLL_MAX: Duration = Duration::from_millis(500);

#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend"
))]
/// Calls `attempt` until it returns tuples or `timeout` passes, backing off between calls.
pub(crate) async fn poll_for_tuples<F, Fut>(
    timeout: Duration,
    mut attempt: F,
) -> Result<Vec<Tuple>, TupleSpaceError>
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

/// Watch event sent between nodes through the backend pub/sub.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WatchEventMessage {
    /// "Added" or "Removed".
    pub event_type: String,
    /// The tuple that triggered the event.
    pub tuple: Tuple,
    /// Matched pattern as JSON; a `Predicate` field cannot be serialized, so it is absent then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern_json: Option<String>,
}

/// Contract every storage backend implements (Linda write/read/take/count).
///
/// Pattern matching and lease expiry happen inside the backend; transactions are optional.
/// `take` is atomic: concurrent takers never receive the same tuple.
#[async_trait]
pub trait TupleSpaceStorage: Send + Sync {
    /// A view of this storage restricted to one tenant and namespace.
    ///
    /// All operations on the returned storage read and write only that scope, so tenants that
    /// share a backend never see each other's tuples. The view shares the backend's connections.
    fn scoped(&self, tenant: &str, namespace: &str) -> std::sync::Arc<dyn TupleSpaceStorage>;

    /// Stores the tuple and returns its storage-assigned ULID.
    async fn write(&self, tuple: Tuple) -> Result<String, TupleSpaceError>;

    /// Stores many tuples and returns their ids. SQL uses one transaction, Redis one atomic
    /// pipeline; DynamoDB writes in chunks and is NOT atomic.
    async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<Vec<String>, TupleSpaceError>;

    /// Matching tuples without removing them. With `timeout`, waits until one appears or the
    /// timeout passes (then returns empty); `None` returns immediately.
    async fn read(
        &self,
        pattern: Pattern,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError>;

    /// Removes and returns up to `limit` matches (`usize::MAX` for all), oldest first. Each
    /// returned tuple was claimed by this call alone. `timeout` blocks as in `read`.
    async fn take(
        &self,
        pattern: Pattern,
        limit: usize,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError>;

    /// Number of matching tuples.
    async fn count(&self, pattern: Pattern) -> Result<usize, TupleSpaceError>;

    /// True if at least one tuple matches.
    async fn exists(&self, pattern: Pattern) -> Result<bool, TupleSpaceError>;

    /// Extends the tuple's lease (`None` reuses the original TTL) and returns the new expiry.
    /// Fails with `TupleNotFound` or `LeaseNotRenewable`.
    async fn renew_lease(
        &self,
        tuple_id: &str,
        new_ttl: Option<Duration>,
    ) -> Result<chrono::DateTime<chrono::Utc>, TupleSpaceError>;

    /// Clear all tuples in this storage's tenant and namespace
    async fn clear(&self) -> Result<(), TupleSpaceError>;

    /// Backend statistics.
    async fn stats(&self) -> Result<StorageStats, TupleSpaceError>;

    /// Starts a transaction and returns its id; `NotSupported` unless the backend overrides it.
    async fn begin_transaction(&self) -> Result<String, TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "Transactions not supported by this storage backend".to_string(),
        ))
    }

    /// Commits the transaction.
    async fn commit_transaction(&self, _tx_id: &str) -> Result<(), TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "Transactions not supported by this storage backend".to_string(),
        ))
    }

    /// Rolls the transaction back.
    async fn abort_transaction(&self, _tx_id: &str) -> Result<(), TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "Transactions not supported by this storage backend".to_string(),
        ))
    }

    /// Publishes a watch event so other nodes' watchers see it. The default is a no-op, which
    /// leaves watches local-only. Events reach only subscribers of the same tenant and namespace.
    async fn publish_watch_event(
        &self,
        _event_type: &str,
        _tuple: &Tuple,
    ) -> Result<(), TupleSpaceError> {
        Ok(())
    }

    /// Receiver of watch events published by other nodes for this scope; `NotSupported`
    /// without backend pub/sub.
    async fn subscribe_watch_events(
        &self,
    ) -> Result<tokio::sync::mpsc::Receiver<WatchEventMessage>, TupleSpaceError> {
        Err(TupleSpaceError::NotSupported(
            "Watch event subscription not supported by this storage backend".to_string(),
        ))
    }
}
