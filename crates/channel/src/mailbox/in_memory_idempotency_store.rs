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

//! In-memory idempotency store with per-(tenant, namespace) bounded buckets.
//!
//! # Purpose
//! Default zero-setup backend. Each `(tenant_id, namespace)` pair gets its own bucket, so one
//! noisy tenant cannot evict another tenant's entries. Entries are lost on restart.
//!
//! # Atomicity
//! A bucket is one `Mutex<Bucket>` held only for a short in-memory state transition, never across
//! an `.await`, so `claim` has exactly one winner per key.
//!
//! # Bounded growth
//! A bucket holds at most `capacity_per_bucket` entries: inserting into a full bucket evicts the
//! oldest entry. Entries also expire `ttl` after they were last written (claimed or completed).
//! Entries are kept in write order in a `BTreeMap<sequence, key>`, so an expired entry is found at
//! the front, evicted in O(log n), and a key is repositioned in O(log n) when it completes. No
//! operation scans the bucket.

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use plexspaces_service_traits::{
    IdempotencyClaim, IdempotencyResult, IdempotencyStatus, IdempotencyStore,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Lifecycle state of one entry.
enum State {
    InFlight,
    Completed(Option<Bytes>),
}

struct Entry {
    /// Position in `Bucket::order`; changes whenever the entry is rewritten.
    seq: u64,
    written_at: Instant,
    state: State,
}

/// One bounded bucket for a `(tenant_id, namespace)` pair.
struct Bucket {
    entries: HashMap<String, Entry>,
    /// Keys by write sequence, oldest first. Always the same keys as `entries`.
    order: BTreeMap<u64, String>,
    next_seq: u64,
    capacity: usize,
    ttl: Duration,
}

impl Bucket {
    fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            next_seq: 0,
            capacity: capacity.max(1),
            ttl,
        }
    }

    fn is_expired(&self, entry: &Entry) -> bool {
        entry.written_at.elapsed() > self.ttl
    }

    fn remove(&mut self, key: &str) -> Option<Entry> {
        let entry = self.entries.remove(key)?;
        self.order.remove(&entry.seq);
        Some(entry)
    }

    /// Insert `key` as the newest entry, evicting the oldest ones while the bucket is full.
    fn insert(&mut self, key: &str, state: State) {
        while self.entries.len() >= self.capacity {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.order.insert(seq, key.to_string());
        self.entries.insert(
            key.to_string(),
            Entry {
                seq,
                written_at: Instant::now(),
                state,
            },
        );
    }

    fn claim(&mut self, key: &str) -> IdempotencyClaim {
        match self.entries.get(key) {
            Some(entry) if !self.is_expired(entry) => {
                return match &entry.state {
                    State::InFlight => IdempotencyClaim::InFlight,
                    State::Completed(response) => IdempotencyClaim::Completed(response.clone()),
                };
            }
            Some(_) => {
                self.remove(key);
            }
            None => {}
        }
        self.insert(key, State::InFlight);
        IdempotencyClaim::NewClaim
    }

    /// State of the live entry; an expired one is reported as absent but left for the next write
    /// or cleanup to evict, so a read never mutates the bucket.
    fn peek(&self, key: &str) -> Option<IdempotencyStatus> {
        let entry = self.entries.get(key).filter(|e| !self.is_expired(e))?;
        Some(match &entry.state {
            State::InFlight => IdempotencyStatus::InFlight,
            State::Completed(response) => IdempotencyStatus::Completed(response.clone()),
        })
    }

    fn complete(&mut self, key: &str, response: Option<Bytes>) {
        if self.remove(key).is_some() {
            self.insert(key, State::Completed(response));
        }
    }

    fn abort(&mut self, key: &str) {
        if self
            .entries
            .get(key)
            .is_some_and(|e| matches!(e.state, State::InFlight))
        {
            self.remove(key);
        }
    }

    /// Evict expired entries from the front of the write order; returns how many.
    fn evict_expired(&mut self) -> usize {
        let mut evicted = 0;
        while let Some((&seq, key)) = self.order.first_key_value() {
            let expired = self.entries.get(key).is_some_and(|e| self.is_expired(e));
            if !expired {
                break;
            }
            let key = key.clone();
            self.order.remove(&seq);
            self.entries.remove(&key);
            evicted += 1;
        }
        evicted
    }
}

/// In-memory idempotency store.
///
/// ## Construction
///
/// ```rust,no_run
/// use plexspaces_channel::mailbox::InMemoryIdempotencyStore;
///
/// let store = InMemoryIdempotencyStore::new(10_000, std::time::Duration::from_secs(300));
/// ```
pub struct InMemoryIdempotencyStore {
    /// Buckets keyed by `(tenant_id, namespace)`. A tuple, not a joined string, so names
    /// containing any separator character can never alias another scope.
    buckets: DashMap<(String, String), Arc<Mutex<Bucket>>>,
    capacity_per_bucket: usize,
    ttl: Duration,
}

impl InMemoryIdempotencyStore {
    /// Create a store.
    ///
    /// - `capacity_per_bucket`: max entries per (tenant, namespace) bucket; the oldest entry is
    ///   evicted when a new one does not fit.
    /// - `ttl`: how long an entry is remembered after it was last written.
    pub fn new(capacity_per_bucket: usize, ttl: Duration) -> Self {
        Self {
            buckets: DashMap::new(),
            capacity_per_bucket,
            ttl,
        }
    }

    /// Run `f` on the bucket for the scope, creating it on first use.
    fn with_bucket<R>(
        &self,
        tenant_id: &str,
        namespace: &str,
        f: impl FnOnce(&mut Bucket) -> R,
    ) -> R {
        let scope = (tenant_id.to_string(), namespace.to_string());
        let bucket = match self.buckets.get(&scope) {
            Some(existing) => Arc::clone(&existing),
            None => {
                let created = self.buckets.entry(scope).or_insert_with(|| {
                    Arc::new(Mutex::new(Bucket::new(self.capacity_per_bucket, self.ttl)))
                });
                Arc::clone(&created)
            }
        };
        let mut guard = lock(&bucket);
        f(&mut guard)
    }
}

fn lock(bucket: &Mutex<Bucket>) -> MutexGuard<'_, Bucket> {
    // The critical sections only touch plain collections; a poisoned lock holds consistent data.
    bucket.lock().unwrap_or_else(PoisonError::into_inner)
}

#[async_trait]
impl IdempotencyStore for InMemoryIdempotencyStore {
    async fn claim(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<IdempotencyClaim> {
        Ok(self.with_bucket(tenant_id, namespace, |b| b.claim(key)))
    }

    async fn peek(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<Option<IdempotencyStatus>> {
        Ok(self.with_bucket(tenant_id, namespace, |b| b.peek(key)))
    }

    async fn complete_record(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
        response: Option<Bytes>,
    ) -> IdempotencyResult<()> {
        self.with_bucket(tenant_id, namespace, |b| b.complete(key, response));
        Ok(())
    }

    async fn abort_record(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<()> {
        self.with_bucket(tenant_id, namespace, |b| b.abort(key));
        Ok(())
    }

    async fn cleanup_expired(&self) -> IdempotencyResult<usize> {
        let buckets: Vec<_> = self.buckets.iter().map(|b| Arc::clone(b.value())).collect();
        Ok(buckets.iter().map(|b| lock(b).evict_expired()).sum())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> InMemoryIdempotencyStore {
        InMemoryIdempotencyStore::new(100, Duration::from_secs(60))
    }

    fn is_new(claim: IdempotencyClaim) -> bool {
        matches!(claim, IdempotencyClaim::NewClaim)
    }

    #[tokio::test]
    async fn satisfies_the_idempotency_store_conformance_suite() {
        crate::mailbox::idempotency_conformance::all(Arc::new(store())).await;
    }

    #[tokio::test]
    async fn the_oldest_entry_is_evicted_when_the_bucket_is_full() {
        let s = InMemoryIdempotencyStore::new(3, Duration::from_secs(60));
        for i in 0..3 {
            let key = format!("key{i}");
            s.claim("t", "ns", &key).await.unwrap();
            s.complete_record("t", "ns", &key, None).await.unwrap();
        }
        s.claim("t", "ns", "key_new").await.unwrap();
        assert!(
            is_new(s.claim("t", "ns", "key0").await.unwrap()),
            "evicted key is new again"
        );
    }

    #[tokio::test]
    async fn bucket_never_exceeds_its_capacity_and_indexes_stay_in_step() {
        let s = InMemoryIdempotencyStore::new(8, Duration::from_secs(60));
        for i in 0..100 {
            let key = format!("k{i}");
            s.claim("t", "ns", &key).await.unwrap();
            if i % 2 == 0 {
                s.complete_record("t", "ns", &key, None).await.unwrap();
            } else {
                s.abort_record("t", "ns", &key).await.unwrap();
            }
        }
        s.with_bucket("t", "ns", |b| {
            assert!(b.entries.len() <= 8);
            assert_eq!(b.entries.len(), b.order.len());
            assert!(b.order.iter().all(|(seq, key)| b.entries[key].seq == *seq));
        });
    }

    #[tokio::test(start_paused = true)]
    async fn expired_entries_are_evicted_by_cleanup_and_counted() {
        let s = InMemoryIdempotencyStore::new(100, Duration::from_millis(50));
        for i in 0..5 {
            s.claim("t", "ns", &format!("k{i}")).await.unwrap();
        }
        tokio::time::advance(Duration::from_millis(100)).await;
        assert_eq!(s.cleanup_expired().await.unwrap(), 5);
        assert!(is_new(s.claim("t", "ns", "k0").await.unwrap()));
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_key_is_claimable_again_without_cleanup() {
        let s = InMemoryIdempotencyStore::new(100, Duration::from_secs(10));
        s.claim("t", "ns", "k").await.unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(is_new(s.claim("t", "ns", "k").await.unwrap()));
    }

    #[tokio::test(start_paused = true)]
    async fn completing_restarts_the_ttl_and_keeps_expiry_order() {
        let s = InMemoryIdempotencyStore::new(100, Duration::from_secs(10));
        s.claim("t", "ns", "early").await.unwrap();
        s.claim("t", "ns", "late").await.unwrap();
        tokio::time::advance(Duration::from_secs(6)).await;
        s.complete_record("t", "ns", "early", None).await.unwrap();
        tokio::time::advance(Duration::from_secs(6)).await;
        // `late` (written at 0) is expired; `early` (rewritten at 6) is still live.
        assert_eq!(s.cleanup_expired().await.unwrap(), 1);
        assert!(matches!(
            s.claim("t", "ns", "early").await.unwrap(),
            IdempotencyClaim::Completed(None)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn peek_ignores_an_expired_entry_without_evicting_it() {
        let s = InMemoryIdempotencyStore::new(100, Duration::from_secs(10));
        s.claim("t", "ns", "k").await.unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(s.peek("t", "ns", "k").await.unwrap().is_none());
        s.with_bucket("t", "ns", |b| assert_eq!(b.entries.len(), 1));
    }
}
