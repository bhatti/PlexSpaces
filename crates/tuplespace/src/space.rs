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

//! The tuple space engine: in-memory storage, optional external storage, and watchers.

use crate::error::TupleSpaceError;
use crate::pattern::Pattern;
use crate::tuple::Tuple;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};

/// Storage backend (optional - if None, uses in-memory storage)
enum TupleSpaceBackend {
    /// In-memory storage (default)
    InMemory { tuples: Arc<RwLock<Vec<Tuple>>> },
    /// Pluggable storage backend (SQL, Redis, etc.)
    External(Arc<dyn crate::storage::TupleSpaceStorage>),
}

/// TupleSpace for coordination
pub struct TupleSpace {
    /// Storage backend (in-memory or external)
    storage: TupleSpaceBackend,
    /// Watchers for pattern changes
    watchers: Arc<RwLock<HashMap<String, Watcher>>>,
    /// Operation counters (lock-free, so they never serialize operations)
    counters: Counters,
    /// Tenant this TupleSpace belongs to (for multi-tenancy)
    tenant: String,
    /// Namespace within the tenant (for environment isolation)
    namespace: String,
    /// Capabilities of this TupleSpace provider
    capabilities: HashMap<String, String>,
    /// Whether remote watch events are already being relayed to local watchers
    watch_forwarding: AtomicBool,
}

/// Operation counters behind [`TupleSpaceStats`].
#[derive(Default)]
struct Counters {
    writes: AtomicU64,
    reads: AtomicU64,
    takes: AtomicU64,
}

/// Watcher for tuple changes
struct Watcher {
    pattern: Pattern,
    sender: mpsc::Sender<WatchEvent>,
}

/// Watch event
#[derive(Debug, Clone)]
pub enum WatchEvent {
    /// Tuple added matching pattern
    Added(Tuple),
    /// Tuple removed matching pattern
    Removed(Tuple),
}

/// Snapshot of a space's statistics.
#[derive(Debug, Default, Clone)]
pub struct TupleSpaceStats {
    total_writes: u64,
    total_reads: u64,
    total_takes: u64,
    current_size: usize,
}

impl TupleSpaceStats {
    /// Get total number of write operations
    pub fn total_writes(&self) -> u64 {
        self.total_writes
    }

    /// Get total number of read operations
    pub fn total_reads(&self) -> u64 {
        self.total_reads
    }

    /// Get total number of take operations
    pub fn total_takes(&self) -> u64 {
        self.total_takes
    }

    /// Get current number of tuples in the space
    pub fn current_size(&self) -> usize {
        self.current_size
    }
}

impl TupleSpace {
    /// In-memory space for one tenant and namespace; neither has a default.
    pub fn with_tenant_namespace(tenant: &str, namespace: &str) -> Self {
        let mut capabilities = HashMap::new();
        capabilities.insert("storage".to_string(), "memory".to_string());
        capabilities.insert("storage.persistent".to_string(), "false".to_string());
        capabilities.insert("storage.distributed".to_string(), "false".to_string());
        capabilities.insert("replication".to_string(), "none".to_string());
        capabilities.insert("leases".to_string(), "enabled".to_string());

        TupleSpace {
            storage: TupleSpaceBackend::InMemory {
                tuples: Arc::new(RwLock::new(Vec::new())),
            },
            watchers: Arc::new(RwLock::new(HashMap::new())),
            counters: Counters::default(),
            tenant: tenant.to_string(),
            namespace: namespace.to_string(),
            capabilities,
            watch_forwarding: AtomicBool::new(false),
        }
    }

    /// Create a TupleSpace backed by external storage, scoped to `tenant` and `namespace`.
    ///
    /// `storage` is the shared backend; the space asks it for its own scope
    /// ([`crate::storage::TupleSpaceStorage::scoped`]), so it can only reach its own tuples.
    pub fn with_storage(
        storage: Arc<dyn crate::storage::TupleSpaceStorage>,
        tenant: &str,
        namespace: &str,
    ) -> Self {
        let mut capabilities = HashMap::new();
        capabilities.insert("storage".to_string(), "external".to_string());
        capabilities.insert("storage.persistent".to_string(), "true".to_string());
        capabilities.insert("storage.distributed".to_string(), "false".to_string());
        capabilities.insert("replication".to_string(), "none".to_string());
        capabilities.insert("leases".to_string(), "enabled".to_string());

        TupleSpace {
            storage: TupleSpaceBackend::External(storage.scoped(tenant, namespace)),
            watchers: Arc::new(RwLock::new(HashMap::new())),
            counters: Counters::default(),
            tenant: tenant.to_string(),
            namespace: namespace.to_string(),
            capabilities,
            watch_forwarding: AtomicBool::new(false),
        }
    }

    /// Starts relaying other nodes' watch events to local watchers, once, when the storage can
    /// deliver them.
    fn ensure_watch_forwarding(&self) {
        let TupleSpaceBackend::External(storage) = &self.storage else {
            return;
        };
        if self.watch_forwarding.swap(true, Ordering::AcqRel) {
            return;
        }
        tokio::spawn(forward_remote_watch_events(
            Arc::clone(storage),
            Arc::clone(&self.watchers),
            self.tenant.clone(),
            self.namespace.clone(),
        ));
    }

    /// Write a tuple to the space
    pub async fn write(&self, tuple: Tuple) -> Result<(), TupleSpaceError> {
        self.write_to_storage(&tuple).await?;
        self.notify_watchers(&tuple, WatchEvent::Added, "Added")
            .await;
        Ok(())
    }

    /// Read a tuple (non-destructive)
    pub async fn read(&self, pattern: Pattern) -> Result<Option<Tuple>, TupleSpaceError> {
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                let tuples_guard = tuples.read().await;
                self.counters.reads.fetch_add(1, Ordering::Relaxed);

                // Find first matching tuple
                for tuple in tuples_guard.iter() {
                    if !tuple.is_expired() && tuple.matches(&pattern) {
                        return Ok(Some(tuple.clone()));
                    }
                }

                Ok(None)
            }
            TupleSpaceBackend::External(storage) => {
                self.counters.reads.fetch_add(1, Ordering::Relaxed);
                let tuples = storage.read(pattern, None).await?;
                Ok(tuples.into_iter().next())
            }
        }
    }

    /// Take a tuple (destructive read)
    pub async fn take(&self, pattern: Pattern) -> Result<Option<Tuple>, TupleSpaceError> {
        let tuple = self.take_from_storage(&pattern).await?;
        if let Some(ref t) = tuple {
            self.notify_watchers(t, WatchEvent::Removed, "Removed")
                .await;
        }
        Ok(tuple)
    }

    /// Read all matching tuples
    pub async fn read_all(&self, pattern: Pattern) -> Result<Vec<Tuple>, TupleSpaceError> {
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                let tuples_guard = tuples.read().await;
                self.counters.reads.fetch_add(1, Ordering::Relaxed);

                let matching: Vec<Tuple> = tuples_guard
                    .iter()
                    .filter(|t| !t.is_expired() && t.matches(&pattern))
                    .cloned()
                    .collect();

                Ok(matching)
            }
            TupleSpaceBackend::External(storage) => {
                self.counters.reads.fetch_add(1, Ordering::Relaxed);
                storage.read(pattern, None).await
            }
        }
    }

    /// Take all matching tuples
    pub async fn take_all(&self, pattern: Pattern) -> Result<Vec<Tuple>, TupleSpaceError> {
        let taken = self.remove_matching(&pattern).await?;
        for tuple in &taken {
            self.notify_watchers(tuple, WatchEvent::Removed, "Removed")
                .await;
        }
        Ok(taken)
    }

    /// Removes and returns every live tuple matching `pattern`.
    async fn remove_matching(&self, pattern: &Pattern) -> Result<Vec<Tuple>, TupleSpaceError> {
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                let mut tuples_guard = tuples.write().await;

                tuples_guard.retain(|t| !t.is_expired());
                let (taken, remaining): (Vec<_>, Vec<_>) =
                    tuples_guard.drain(..).partition(|t| t.matches(pattern));

                *tuples_guard = remaining;
                self.counters
                    .takes
                    .fetch_add(taken.len() as u64, Ordering::Relaxed);
                Ok(taken)
            }
            TupleSpaceBackend::External(storage) => {
                let taken = storage.take(pattern.clone(), usize::MAX, None).await?;
                self.counters
                    .takes
                    .fetch_add(taken.len() as u64, Ordering::Relaxed);
                Ok(taken)
            }
        }
    }

    /// Evaluate a function on matching tuples (like eval in Linda)
    pub async fn eval<F, R>(&self, pattern: Pattern, f: F) -> Result<Vec<R>, TupleSpaceError>
    where
        F: Fn(&Tuple) -> R + Send,
        R: Send,
    {
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                let tuples_guard = tuples.read().await;

                let results: Vec<R> = tuples_guard
                    .iter()
                    .filter(|t| !t.is_expired() && t.matches(&pattern))
                    .map(f)
                    .collect();

                Ok(results)
            }
            TupleSpaceBackend::External(storage) => {
                // Read all matching tuples from external storage
                let tuples = storage.read(pattern, None).await?;

                let results: Vec<R> = tuples.iter().map(f).collect();

                Ok(results)
            }
        }
    }

    /// Watch for changes matching a pattern
    pub async fn watch(&self, pattern: Pattern) -> mpsc::Receiver<WatchEvent> {
        self.ensure_watch_forwarding();
        let (tx, rx) = mpsc::channel(100);

        let watcher = Watcher {
            pattern,
            sender: tx,
        };

        let id = ulid::Ulid::new().to_string();
        self.watchers.write().await.insert(id, watcher);

        rx
    }

    /// Writes all `tuples` or none, then notifies watchers.
    ///
    /// All or nothing on in-memory, SQL and Redis; NOT on DynamoDB (see
    /// docs/detailed-design.md, "a batch write is all or nothing").
    pub async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<(), TupleSpaceError> {
        if tuples.is_empty() {
            return Ok(());
        }
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples: stored } => {
                Self::append_unexpired(&mut *stored.write().await, tuples.iter().cloned());
            }
            TupleSpaceBackend::External(storage) => {
                storage.write_batch(tuples.clone()).await?;
            }
        }
        self.counters
            .writes
            .fetch_add(tuples.len() as u64, Ordering::Relaxed);
        for tuple in &tuples {
            self.notify_watchers(tuple, WatchEvent::Added, "Added")
                .await;
        }
        Ok(())
    }

    /// Count tuples matching pattern
    pub async fn count(&self, pattern: Pattern) -> Result<usize, TupleSpaceError> {
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                let tuples_guard = tuples.read().await;
                let count = tuples_guard
                    .iter()
                    .filter(|t| !t.is_expired() && t.matches(&pattern))
                    .count();
                Ok(count)
            }
            TupleSpaceBackend::External(storage) => storage.count(pattern).await,
        }
    }

    /// Check if any tuples match pattern
    pub async fn exists(&self, pattern: Pattern) -> Result<bool, TupleSpaceError> {
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                let tuples_guard = tuples.read().await;
                let exists = tuples_guard
                    .iter()
                    .any(|t| !t.is_expired() && t.matches(&pattern));
                Ok(exists)
            }
            TupleSpaceBackend::External(storage) => storage.exists(pattern).await,
        }
    }

    /// Counters since creation plus the number of live tuples.
    ///
    /// # Errors
    /// Returns an error if an external backend cannot report its size.
    pub async fn stats(&self) -> Result<TupleSpaceStats, TupleSpaceError> {
        let current_size = match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => tuples
                .read()
                .await
                .iter()
                .filter(|t| !t.is_expired())
                .count(),
            TupleSpaceBackend::External(storage) => storage.stats().await?.tuple_count as usize,
        };
        Ok(TupleSpaceStats {
            total_writes: self.counters.writes.load(Ordering::Relaxed),
            total_reads: self.counters.reads.load(Ordering::Relaxed),
            total_takes: self.counters.takes.load(Ordering::Relaxed),
            current_size,
        })
    }

    /// Clear all tuples
    pub async fn clear(&self) -> Result<(), TupleSpaceError> {
        self.clear_internal().await
    }

    /// Shared by the inherent method and the provider trait impl.
    async fn clear_internal(&self) -> Result<(), TupleSpaceError> {
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                tuples.write().await.clear();
            }
            TupleSpaceBackend::External(storage) => {
                storage.clear().await?;
            }
        }
        Ok(())
    }

    /// The one in-memory append: sweeps expired tuples, then adds `new` (one write lock, so a
    /// batch is visible whole).
    fn append_unexpired(stored: &mut Vec<Tuple>, new: impl Iterator<Item = Tuple>) {
        stored.retain(|t| !t.is_expired());
        stored.extend(new);
    }

    /// Shared by the inherent method and the provider trait impl.
    async fn write_to_storage(&self, tuple: &Tuple) -> Result<(), TupleSpaceError> {
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                Self::append_unexpired(&mut *tuples.write().await, std::iter::once(tuple.clone()));
            }
            TupleSpaceBackend::External(storage) => {
                storage.write(tuple.clone()).await?;
            }
        }
        self.counters.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Shared by the inherent method and the provider trait impl.
    async fn take_from_storage(&self, pattern: &Pattern) -> Result<Option<Tuple>, TupleSpaceError> {
        let tuple = match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                let mut tuples_guard = tuples.write().await;
                tuples_guard.retain(|t| !t.is_expired());
                let position = tuples_guard.iter().position(|t| t.matches(pattern));
                position.map(|pos| tuples_guard.remove(pos))
            }
            // Claim exactly one tuple; the storage removes only what it returns
            TupleSpaceBackend::External(storage) => {
                storage.take(pattern.clone(), 1, None).await?.pop()
            }
        };
        if tuple.is_some() {
            self.counters.takes.fetch_add(1, Ordering::Relaxed);
        }
        Ok(tuple)
    }

    /// Tells local watchers about `tuple` and publishes the event to other nodes when the
    /// storage supports it. A failed publish only delays remote watchers, so it is logged.
    async fn notify_watchers(&self, tuple: &Tuple, event: fn(Tuple) -> WatchEvent, kind: &str) {
        deliver_to_watchers(&self.watchers, tuple, event, &self.tenant, &self.namespace).await;
        if let TupleSpaceBackend::External(storage) = &self.storage {
            match storage.publish_watch_event(kind, tuple).await {
                Ok(()) | Err(TupleSpaceError::NotSupported(_)) => {}
                Err(e) => tracing::warn!(
                    tenant_id = %self.tenant, namespace = %self.namespace, error = %e,
                    "failed to publish watch event"
                ),
            }
        }
    }
}

/// Sends `event(tuple)` to every watcher whose pattern matches.
///
/// Senders are collected first so no lock is held while sending. A watcher whose queue is full
/// drops the event (a stalled watcher must not block writers); one whose receiver is gone is
/// removed.
async fn deliver_to_watchers(
    watchers: &RwLock<HashMap<String, Watcher>>,
    tuple: &Tuple,
    event: fn(Tuple) -> WatchEvent,
    tenant: &str,
    namespace: &str,
) {
    let targets: Vec<(String, mpsc::Sender<WatchEvent>)> = watchers
        .read()
        .await
        .iter()
        .filter(|(_, watcher)| tuple.matches(&watcher.pattern))
        .map(|(id, watcher)| (id.clone(), watcher.sender.clone()))
        .collect();

    let mut closed = Vec::new();
    for (id, sender) in targets {
        match sender.try_send(event(tuple.clone())) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => tracing::warn!(
                tenant_id = %tenant, namespace = %namespace,
                "watcher queue full; event dropped"
            ),
            Err(mpsc::error::TrySendError::Closed(_)) => closed.push(id),
        }
    }
    if !closed.is_empty() {
        let mut guard = watchers.write().await;
        for id in closed {
            guard.remove(&id);
        }
    }
}

/// Relays watch events published by other nodes to this space's local watchers.
async fn forward_remote_watch_events(
    storage: Arc<dyn crate::storage::TupleSpaceStorage>,
    watchers: Arc<RwLock<HashMap<String, Watcher>>>,
    tenant: String,
    namespace: String,
) {
    let mut receiver = match storage.subscribe_watch_events().await {
        Ok(receiver) => receiver,
        Err(TupleSpaceError::NotSupported(_)) => return,
        Err(e) => {
            tracing::error!(error = %e, "Failed to subscribe to watch events");
            return;
        }
    };
    while let Some(message) = receiver.recv().await {
        let make_event: fn(Tuple) -> WatchEvent = match message.event_type.as_str() {
            "Added" => WatchEvent::Added,
            "Removed" => WatchEvent::Removed,
            other => {
                tracing::warn!(event_type = %other, "Unknown watch event type");
                continue;
            }
        };
        deliver_to_watchers(&watchers, &message.tuple, make_event, &tenant, &namespace).await;
    }
}

// ============================================================================
// TupleSpaceProvider Trait Implementation
// ============================================================================

use crate::provider::TupleSpaceProvider;
use async_trait::async_trait;

#[async_trait]
impl TupleSpaceProvider for TupleSpace {
    fn capabilities(&self) -> HashMap<String, String> {
        self.capabilities.clone()
    }

    fn tenant(&self) -> &str {
        &self.tenant
    }

    fn namespace(&self) -> &str {
        &self.namespace
    }

    async fn read(&self, pattern: &Pattern) -> Result<Vec<Tuple>, TupleSpaceError> {
        // Call read_all directly - it's a different method name, so no recursion
        self.read_all(pattern.clone()).await
    }

    async fn write(&self, tuple: Tuple) -> Result<(), TupleSpaceError> {
        TupleSpace::write(self, tuple).await
    }

    async fn stats(&self) -> Result<TupleSpaceStats, TupleSpaceError> {
        TupleSpace::stats(self).await
    }

    async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<(), TupleSpaceError> {
        TupleSpace::write_batch(self, tuples).await
    }

    async fn take(&self, pattern: &Pattern) -> Result<Option<Tuple>, TupleSpaceError> {
        TupleSpace::take(self, pattern.clone()).await
    }

    async fn clear(&self) -> Result<(), TupleSpaceError> {
        self.clear_internal().await
    }

    async fn cleanup_expired(&self) -> Result<usize, TupleSpaceError> {
        // Check if leases are supported
        if self.capabilities.get("leases") != Some(&"enabled".to_string()) {
            return Ok(0);
        }

        // Count and remove expired tuples
        match &self.storage {
            TupleSpaceBackend::InMemory { tuples } => {
                let mut write_guard = tuples.write().await;
                let initial_count = write_guard.len();
                write_guard.retain(|t| !t.is_expired());
                let final_count = write_guard.len();
                Ok(initial_count - final_count)
            }
            // External stores drop expired tuples themselves (SQL on stats, Redis key expiry,
            // DynamoDB TTL), and never return them, so there is nothing to count here.
            TupleSpaceBackend::External(_) => Ok(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::Lease;
    use crate::pattern::{FieldType, PatternField};
    use crate::provider::TupleSpaceProvider;
    use crate::tuple::TupleField;
    use chrono::Duration;

    #[cfg(feature = "sql-backend")]
    #[tokio::test]
    async fn external_take_claims_exactly_one_tuple() {
        use crate::provider::TupleSpaceProvider;
        use crate::storage::sql::{SqlStorage, SqliteConfig};

        let root = Arc::new(
            SqlStorage::new_sqlite(SqliteConfig {
                database_path: ":memory:".to_string(),
            })
            .await
            .unwrap(),
        );
        let space = TupleSpace::with_storage(root, "tenant", "ns");
        let any = Pattern::new(vec![PatternField::Wildcard]);
        for v in 1..=3_i64 {
            TupleSpaceProvider::write(&space, Tuple::new(vec![TupleField::Integer(v)]))
                .await
                .unwrap();
        }

        let taken = TupleSpaceProvider::take(&space, &any).await.unwrap();

        assert!(taken.is_some());
        assert_eq!(
            TupleSpaceProvider::stats(&space)
                .await
                .unwrap()
                .current_size(),
            2,
            "the other tuples must stay in storage"
        );
    }

    #[tokio::test]
    async fn write_batch_stores_every_tuple_and_counts_them() {
        let space = TupleSpace::with_tenant_namespace("t", "ns");
        let batch: Vec<Tuple> = (1..=3_i64)
            .map(|v| Tuple::new(vec![TupleField::Integer(v)]))
            .collect();

        space.write_batch(batch).await.unwrap();
        space.write_batch(Vec::new()).await.unwrap();

        let stats = TupleSpaceProvider::stats(&space).await.unwrap();
        assert_eq!(stats.current_size(), 3);
        assert_eq!(stats.total_writes(), 3);
    }

    /// A storage whose batch commit always fails, to prove a failed batch counts and tells no one.
    struct FailingBatchStorage;

    #[async_trait::async_trait]
    impl crate::storage::TupleSpaceStorage for FailingBatchStorage {
        fn scoped(
            &self,
            _tenant: &str,
            _namespace: &str,
        ) -> Arc<dyn crate::storage::TupleSpaceStorage> {
            Arc::new(FailingBatchStorage)
        }
        async fn write(&self, _tuple: Tuple) -> Result<String, TupleSpaceError> {
            Err(TupleSpaceError::BackendError("unused".to_string()))
        }
        async fn write_batch(&self, _tuples: Vec<Tuple>) -> Result<Vec<String>, TupleSpaceError> {
            Err(TupleSpaceError::BackendError("commit failed".to_string()))
        }
        async fn read(
            &self,
            _p: Pattern,
            _t: Option<std::time::Duration>,
        ) -> Result<Vec<Tuple>, TupleSpaceError> {
            Ok(Vec::new())
        }
        async fn take(
            &self,
            _p: Pattern,
            _l: usize,
            _t: Option<std::time::Duration>,
        ) -> Result<Vec<Tuple>, TupleSpaceError> {
            Ok(Vec::new())
        }
        async fn count(&self, _p: Pattern) -> Result<usize, TupleSpaceError> {
            Ok(0)
        }
        async fn exists(&self, _p: Pattern) -> Result<bool, TupleSpaceError> {
            Ok(false)
        }
        async fn renew_lease(
            &self,
            _id: &str,
            _ttl: Option<std::time::Duration>,
        ) -> Result<chrono::DateTime<chrono::Utc>, TupleSpaceError> {
            Err(TupleSpaceError::NotSupported("unused".to_string()))
        }
        async fn clear(&self) -> Result<(), TupleSpaceError> {
            Ok(())
        }
        async fn stats(
            &self,
        ) -> Result<plexspaces_proto::tuplespace::v1::StorageStats, TupleSpaceError> {
            Err(TupleSpaceError::NotSupported("unused".to_string()))
        }
    }

    #[tokio::test]
    async fn a_failed_external_batch_is_not_counted_and_the_error_reaches_the_caller() {
        let space = TupleSpace::with_storage(Arc::new(FailingBatchStorage), "tenant", "ns");
        let batch = vec![
            Tuple::new(vec![TupleField::Integer(1)]),
            Tuple::new(vec![TupleField::Integer(2)]),
        ];

        let result = space.write_batch(batch).await;

        assert!(
            matches!(result, Err(TupleSpaceError::BackendError(ref m)) if m == "commit failed"),
            "{result:?}"
        );
        assert_eq!(
            space.counters.writes.load(Ordering::Relaxed),
            0,
            "nothing was written, nothing is counted"
        );
    }

    #[cfg(feature = "sql-backend")]
    #[tokio::test]
    async fn external_write_batch_goes_through_the_storage_batch() {
        use crate::storage::sql::{SqlStorage, SqliteConfig};

        let root = Arc::new(
            SqlStorage::new_sqlite(SqliteConfig {
                database_path: ":memory:".to_string(),
            })
            .await
            .unwrap(),
        );
        let space = TupleSpace::with_storage(root, "tenant", "ns");
        let batch: Vec<Tuple> = (1..=4_i64)
            .map(|v| Tuple::new(vec![TupleField::Integer(v)]))
            .collect();

        space.write_batch(batch).await.unwrap();

        assert_eq!(
            TupleSpaceProvider::stats(&space)
                .await
                .unwrap()
                .current_size(),
            4
        );
    }

    #[tokio::test]
    async fn test_tuplespace_provider_trait() {
        // Test that TupleSpace implements TupleSpaceProvider correctly
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        // Check capabilities
        let caps = space.capabilities();
        assert_eq!(caps.get("storage"), Some(&"memory".to_string()));
        assert_eq!(caps.get("storage.persistent"), Some(&"false".to_string()));
        assert_eq!(caps.get("leases"), Some(&"enabled".to_string()));

        // Check tenant/namespace
        assert_eq!(space.tenant(), "test-tenant");
        assert_eq!(space.namespace(), "test-namespace");

        // Test basic operations through provider trait
        let tuple = Tuple::new(vec![
            TupleField::String("test".to_string()),
            TupleField::Integer(42),
        ]);

        // Write through provider trait
        TupleSpaceProvider::write(&space, tuple.clone())
            .await
            .unwrap();

        // Read through provider trait
        let pattern = Pattern::new(vec![
            PatternField::Exact(TupleField::String("test".to_string())),
            PatternField::Wildcard,
        ]);
        let results = TupleSpaceProvider::read(&space, &pattern).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], tuple);

        // Take through provider trait
        let taken = TupleSpaceProvider::take(&space, &pattern).await.unwrap();
        assert_eq!(taken, Some(tuple));

        // Verify it was removed
        let results2 = TupleSpaceProvider::read(&space, &pattern).await.unwrap();
        assert_eq!(results2.len(), 0);
    }

    #[tokio::test]
    async fn test_basic_operations() {
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        // Write a tuple
        let tuple = Tuple::new(vec![
            TupleField::String("test".to_string()),
            TupleField::Integer(42),
        ]);
        space.write(tuple.clone()).await.unwrap();

        // Read it back
        let pattern = Pattern::new(vec![
            PatternField::Exact(TupleField::String("test".to_string())),
            PatternField::Wildcard,
        ]);
        let read = space.read(pattern.clone()).await.unwrap();
        assert!(read.is_some());

        // Take it
        let taken = space.take(pattern.clone()).await.unwrap();
        assert!(taken.is_some());

        // Should be gone now
        let read_again = space.read(pattern).await.unwrap();
        assert!(read_again.is_none());
    }

    #[tokio::test]
    async fn test_pattern_matching() {
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        // Write multiple tuples
        space
            .write(Tuple::new(vec![
                TupleField::String("config".to_string()),
                TupleField::String("timeout".to_string()),
                TupleField::Integer(30),
            ]))
            .await
            .unwrap();

        space
            .write(Tuple::new(vec![
                TupleField::String("config".to_string()),
                TupleField::String("retries".to_string()),
                TupleField::Integer(3),
            ]))
            .await
            .unwrap();

        // Pattern with wildcard
        let pattern = Pattern::new(vec![
            PatternField::Exact(TupleField::String("config".to_string())),
            PatternField::Wildcard,
            PatternField::Type(FieldType::Integer),
        ]);

        let all = space.read_all(pattern).await.unwrap();
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn test_lease_expiry() {
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");
        let tuple_with_lease = |name: &str, lease: Lease| {
            Tuple::new(vec![TupleField::String(name.to_string())]).with_lease(lease)
        };
        let pattern = |name: &str| {
            Pattern::new(vec![PatternField::Exact(TupleField::String(
                name.to_string(),
            ))])
        };

        // A tuple whose lease has already lapsed is never visible; a live lease is.
        space
            .write(tuple_with_lease(
                "lapsed",
                Lease::new(Duration::milliseconds(-1)),
            ))
            .await
            .unwrap();
        space
            .write(tuple_with_lease("live", Lease::new(Duration::hours(1))))
            .await
            .unwrap();

        assert!(space.read(pattern("live")).await.unwrap().is_some());
        assert!(space.read(pattern("lapsed")).await.unwrap().is_none());
        assert_eq!(space.stats().await.unwrap().current_size(), 1);
    }

    #[tokio::test]
    async fn test_watch() {
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        // Set up watcher
        let pattern = Pattern::new(vec![
            PatternField::Exact(TupleField::String("event".to_string())),
            PatternField::Wildcard,
        ]);
        let mut watcher = space.watch(pattern).await;

        // Write matching tuple
        let tuple = Tuple::new(vec![
            TupleField::String("event".to_string()),
            TupleField::String("data".to_string()),
        ]);
        space.write(tuple).await.unwrap();

        // Should receive event
        let event = watcher.recv().await.unwrap();
        match event {
            WatchEvent::Added(t) => {
                assert_eq!(t.fields[0], TupleField::String("event".to_string()));
            }
            _ => panic!("Expected Added event"),
        }
    }

    #[tokio::test]
    async fn test_configuration_as_coordination() {
        // Revolutionary idea from Orbit: config as coordination!
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        // Write configuration as tuples
        space
            .write(Tuple::new(vec![
                TupleField::String("config".to_string()),
                TupleField::String("actor.timeout".to_string()),
                TupleField::Integer(30),
            ]))
            .await
            .unwrap();

        // Read configuration
        let pattern = Pattern::new(vec![
            PatternField::Exact(TupleField::String("config".to_string())),
            PatternField::Exact(TupleField::String("actor.timeout".to_string())),
            PatternField::Wildcard,
        ]);

        let config = space.read(pattern).await.unwrap().unwrap();
        if let TupleField::Integer(timeout) = &config.fields[2] {
            assert_eq!(*timeout, 30);
        }
    }

    #[tokio::test]
    async fn test_tuplespace_count() {
        // Test count operation (lines 436-437, 439-440, 442, 447)
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        // Initially empty
        let pattern_all = Pattern::new(vec![PatternField::Wildcard]);
        assert_eq!(space.count(pattern_all.clone()).await.unwrap(), 0);

        // Write some tuples
        space
            .write(Tuple::new(vec![TupleField::Integer(1)]))
            .await
            .unwrap();
        space
            .write(Tuple::new(vec![TupleField::Integer(2)]))
            .await
            .unwrap();
        space
            .write(Tuple::new(vec![TupleField::Integer(3)]))
            .await
            .unwrap();

        // Count all
        assert_eq!(space.count(pattern_all).await.unwrap(), 3);

        // Count specific pattern
        let pattern_one = Pattern::new(vec![PatternField::Exact(TupleField::Integer(1))]);
        assert_eq!(space.count(pattern_one).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_tuplespace_exists() {
        // Test exists operation (lines 489-490, 496)
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        let pattern = Pattern::new(vec![PatternField::Exact(TupleField::String(
            "test".to_string(),
        ))]);

        // Should not exist initially
        assert!(!space.exists(pattern.clone()).await.unwrap());

        // Write tuple
        space
            .write(Tuple::new(vec![TupleField::String("test".to_string())]))
            .await
            .unwrap();

        // Should exist now
        assert!(space.exists(pattern).await.unwrap());
    }

    #[tokio::test]
    async fn test_tuplespace_clear() {
        // Test clear operation (lines 517-519, 522, 524-525, 527-529, 532-535)
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        // Write some tuples
        space
            .write(Tuple::new(vec![TupleField::Integer(1)]))
            .await
            .unwrap();
        space
            .write(Tuple::new(vec![TupleField::Integer(2)]))
            .await
            .unwrap();
        space
            .write(Tuple::new(vec![TupleField::Integer(3)]))
            .await
            .unwrap();

        let pattern_all = Pattern::new(vec![PatternField::Wildcard]);
        assert_eq!(space.count(pattern_all.clone()).await.unwrap(), 3);

        // Clear all
        space.clear().await.unwrap();

        // Should be empty
        assert_eq!(space.count(pattern_all).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_tuplespace_stats() {
        // Test stats operation (lines 539, 543-545, 547, 551, 556, 558, 560-561, 564)
        let space = TupleSpace::with_tenant_namespace("test-tenant", "test-namespace");

        // Write some tuples
        for i in 0..5 {
            space
                .write(Tuple::new(vec![TupleField::Integer(i)]))
                .await
                .unwrap();
        }

        // Get stats
        let stats = space.stats().await.unwrap();
        assert_eq!(stats.current_size, 5);
        assert_eq!(stats.total_writes, 5);
    }

    // NOTE: Transaction methods are only available on TupleSpaceStorage trait,
    // not on the TupleSpace struct itself. Transaction tests are in storage backend tests.
}
