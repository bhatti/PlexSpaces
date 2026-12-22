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

//! Redis tuple storage, scoped by tenant and namespace.
//!
//! ## Purpose
//! Distributed, durable tuple storage for multi-node deployments. Every key belongs to one
//! tenant and namespace, so spaces sharing a Redis never see each other's tuples.
//!
//! ## Layout
//! For a scope with prefix `{prefix}:{tenant}:{namespace}`:
//! - `{scope}:tuple:{id}` holds the tuple as JSON, with `PXAT` expiry when it has a lease.
//! - `{scope}:index` is a sorted set of tuple ids scored by creation time (oldest first).
//! - `{scope}:watch` is the pub/sub channel for watch events.
//!
//! Tenant and namespace are percent-encoded in keys, so a value containing `:` or glob
//! characters can never address another scope.
//!
//! ## Behavior
//! - **Take** claims each tuple with `DEL`; only the caller whose `DEL` removes the key gets it.
//! - **Read/Take** list the scope's index and `MGET` the tuples; patterns match client-side.
//! - **Blocking** operations poll with exponential backoff.

use super::{poll_for_tuples, TupleSpaceStorage, WatchEventMessage};
use crate::{Pattern, Tuple, TupleSpaceError};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use plexspaces_common::key_segment;
use plexspaces_proto::tuplespace::v1::StorageStats;
use redis::{aio::ConnectionManager, Client};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

/// Redis connection settings.
#[derive(Debug, Clone)]
pub struct RedisConfig {
    /// Redis connection string (e.g., redis://localhost:6379)
    pub connection_string: String,
    /// Key prefix shared by all scopes
    pub key_prefix: String,
    /// Publish and relay watch events through pub/sub
    pub enable_pubsub: bool,
}

/// A tuple as stored in Redis.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredTuple {
    id: String,
    tuple: Tuple,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    renewable: bool,
}

impl StoredTuple {
    fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.map_or(true, |at| at > now)
    }
}

/// Operation counters (lock-free).
#[derive(Debug, Default)]
struct RedisOperationStats {
    total_operations: AtomicU64,
    read_operations: AtomicU64,
    write_operations: AtomicU64,
    take_operations: AtomicU64,
    total_latency_us: AtomicU64,
}

/// Redis-backed tuple storage for one tenant and namespace.
///
/// Create a root with [`RedisStorage::new`], then call [`TupleSpaceStorage::scoped`] for each
/// tenant and namespace. Scoped views share the connection.
#[derive(Clone)]
pub struct RedisStorage {
    conn: ConnectionManager,
    /// Separate connections are needed for pub/sub subscriptions.
    client: Client,
    scope_prefix: String,
    key_prefix: String,
    enable_pubsub: bool,
    stats: Arc<RedisOperationStats>,
}

fn redis_err(context: &'static str) -> impl Fn(redis::RedisError) -> TupleSpaceError {
    move |e| TupleSpaceError::BackendError(format!("{context}: {e}"))
}

fn millis(at: DateTime<Utc>) -> i64 {
    at.timestamp_millis()
}

impl RedisStorage {
    /// Connects to Redis.
    pub async fn new(config: RedisConfig) -> Result<Self, TupleSpaceError> {
        let client = Client::open(config.connection_string.as_str()).map_err(|e| {
            TupleSpaceError::ConnectionError(format!("Redis connection failed: {e}"))
        })?;
        let conn = ConnectionManager::new(client.clone())
            .await
            .map_err(|e| TupleSpaceError::ConnectionError(format!("Redis manager failed: {e}")))?;
        let key_prefix = if config.key_prefix.is_empty() {
            "tuplespace".to_string()
        } else {
            config.key_prefix
        };
        Ok(Self {
            conn,
            client,
            scope_prefix: Self::scope_prefix(&key_prefix, "", ""),
            key_prefix,
            enable_pubsub: config.enable_pubsub,
            stats: Arc::new(RedisOperationStats::default()),
        })
    }

    fn scope_prefix(key_prefix: &str, tenant: &str, namespace: &str) -> String {
        format!(
            "{key_prefix}:{}:{}",
            key_segment(tenant),
            key_segment(namespace)
        )
    }

    fn tuple_key(&self, id: &str) -> String {
        format!("{}:tuple:{id}", self.scope_prefix)
    }

    fn index_key(&self) -> String {
        format!("{}:index", self.scope_prefix)
    }

    fn watch_channel(&self) -> String {
        format!("{}:watch", self.scope_prefix)
    }

    fn record_operation(&self, op: &str, started: std::time::Instant) {
        self.stats.total_operations.fetch_add(1, Relaxed);
        self.stats
            .total_latency_us
            .fetch_add(started.elapsed().as_micros() as u64, Relaxed);
        match op {
            "read" => &self.stats.read_operations,
            "write" => &self.stats.write_operations,
            _ => &self.stats.take_operations,
        }
        .fetch_add(1, Relaxed);
    }

    fn new_stored(tuple: Tuple) -> StoredTuple {
        let (expires_at, renewable) = tuple
            .lease()
            .map_or((None, false), |l| (Some(l.expires_at()), l.is_renewable()));
        StoredTuple {
            id: ulid::Ulid::new().to_string(),
            tuple,
            created_at: Utc::now(),
            expires_at,
            renewable,
        }
    }

    /// Adds the commands that store `stored` to `pipe`.
    fn queue_write(
        &self,
        pipe: &mut redis::Pipeline,
        stored: &StoredTuple,
    ) -> Result<(), TupleSpaceError> {
        let json = serde_json::to_string(stored).map_err(|e| {
            TupleSpaceError::SerializationError(format!("Serialization failed: {e}"))
        })?;
        let set = pipe.cmd("SET").arg(self.tuple_key(&stored.id)).arg(json);
        if let Some(at) = stored.expires_at {
            set.arg("PXAT").arg(millis(at).max(1));
        }
        set.ignore()
            .cmd("ZADD")
            .arg(self.index_key())
            .arg(stored.created_at.timestamp_micros())
            .arg(&stored.id)
            .ignore();
        Ok(())
    }

    /// Live tuples of this scope, oldest first. Index entries whose tuple expired are dropped.
    async fn live_tuples(&self) -> Result<Vec<StoredTuple>, TupleSpaceError> {
        let mut conn = self.conn.clone();
        let ids: Vec<String> = redis::cmd("ZRANGE")
            .arg(self.index_key())
            .arg(0)
            .arg(-1)
            .query_async(&mut conn)
            .await
            .map_err(redis_err("ZRANGE failed"))?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut mget = redis::cmd("MGET");
        for id in &ids {
            mget.arg(self.tuple_key(id));
        }
        let values: Vec<Option<String>> = mget
            .query_async(&mut conn)
            .await
            .map_err(redis_err("MGET failed"))?;

        let now = Utc::now();
        let mut live = Vec::with_capacity(ids.len());
        let mut gone = Vec::new();
        for (id, value) in ids.into_iter().zip(values) {
            match value {
                Some(json) => {
                    let stored: StoredTuple = serde_json::from_str(&json).map_err(|e| {
                        TupleSpaceError::SerializationError(format!("Deserialization failed: {e}"))
                    })?;
                    if stored.is_live(now) {
                        live.push(stored);
                    }
                }
                None => gone.push(id),
            }
        }
        if !gone.is_empty() {
            let _: Result<(), _> = redis::cmd("ZREM")
                .arg(self.index_key())
                .arg(gone)
                .query_async(&mut conn)
                .await;
        }
        Ok(live)
    }

    async fn read_now(&self, pattern: &Pattern) -> Result<Vec<Tuple>, TupleSpaceError> {
        Ok(self
            .live_tuples()
            .await?
            .into_iter()
            .filter(|s| s.tuple.matches(pattern))
            .map(|s| s.tuple)
            .collect())
    }

    /// Removes up to `limit` matching tuples; `DEL` returns 1 only for the caller that removed it.
    async fn claim(&self, pattern: &Pattern, limit: usize) -> Result<Vec<Tuple>, TupleSpaceError> {
        let mut conn = self.conn.clone();
        let mut claimed = Vec::new();
        for stored in self.live_tuples().await? {
            if claimed.len() >= limit {
                break;
            }
            if !stored.tuple.matches(pattern) {
                continue;
            }
            let removed: i64 = redis::cmd("DEL")
                .arg(self.tuple_key(&stored.id))
                .query_async(&mut conn)
                .await
                .map_err(redis_err("DEL failed"))?;
            if removed == 1 {
                let _: Result<(), _> = redis::cmd("ZREM")
                    .arg(self.index_key())
                    .arg(&stored.id)
                    .query_async(&mut conn)
                    .await;
                claimed.push(stored.tuple);
            }
        }
        Ok(claimed)
    }
}

#[async_trait]
impl TupleSpaceStorage for RedisStorage {
    fn scoped(&self, tenant: &str, namespace: &str) -> Arc<dyn TupleSpaceStorage> {
        Arc::new(Self {
            scope_prefix: Self::scope_prefix(&self.key_prefix, tenant, namespace),
            stats: Arc::new(RedisOperationStats::default()),
            ..self.clone()
        })
    }

    async fn write(&self, tuple: Tuple) -> Result<String, TupleSpaceError> {
        let started = std::time::Instant::now();
        let stored = Self::new_stored(tuple);
        let mut pipe = redis::pipe();
        pipe.atomic();
        self.queue_write(&mut pipe, &stored)?;
        let mut conn = self.conn.clone();
        pipe.query_async::<_, ()>(&mut conn)
            .await
            .map_err(redis_err("Write failed"))?;
        self.record_operation("write", started);
        Ok(stored.id)
    }

    async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<Vec<String>, TupleSpaceError> {
        if tuples.is_empty() {
            return Ok(Vec::new());
        }
        let stored: Vec<_> = tuples.into_iter().map(Self::new_stored).collect();
        let mut pipe = redis::pipe();
        pipe.atomic();
        for s in &stored {
            self.queue_write(&mut pipe, s)?;
        }
        let mut conn = self.conn.clone();
        pipe.query_async::<_, ()>(&mut conn)
            .await
            .map_err(redis_err("Batch write failed"))?;
        Ok(stored.into_iter().map(|s| s.id).collect())
    }

    async fn read(
        &self,
        pattern: Pattern,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError> {
        let started = std::time::Instant::now();
        let found = match timeout {
            None => self.read_now(&pattern).await?,
            Some(t) => poll_for_tuples(t, || self.read_now(&pattern)).await?,
        };
        self.record_operation("read", started);
        Ok(found)
    }

    async fn take(
        &self,
        pattern: Pattern,
        limit: usize,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError> {
        let started = std::time::Instant::now();
        let taken = match timeout {
            None => self.claim(&pattern, limit).await?,
            Some(t) => poll_for_tuples(t, || self.claim(&pattern, limit)).await?,
        };
        self.record_operation("take", started);
        Ok(taken)
    }

    async fn count(&self, pattern: Pattern) -> Result<usize, TupleSpaceError> {
        Ok(self.read_now(&pattern).await?.len())
    }

    async fn exists(&self, pattern: Pattern) -> Result<bool, TupleSpaceError> {
        Ok(!self.read_now(&pattern).await?.is_empty())
    }

    async fn renew_lease(
        &self,
        tuple_id: &str,
        new_ttl: Option<Duration>,
    ) -> Result<DateTime<Utc>, TupleSpaceError> {
        let mut conn = self.conn.clone();
        let key = self.tuple_key(tuple_id);
        let json: Option<String> = redis::cmd("GET")
            .arg(&key)
            .query_async(&mut conn)
            .await
            .map_err(redis_err("GET failed"))?;
        let mut stored: StoredTuple = serde_json::from_str(&json.ok_or(TupleSpaceError::NotFound)?)
            .map_err(|e| {
                TupleSpaceError::SerializationError(format!("Deserialization failed: {e}"))
            })?;
        if !stored.is_live(Utc::now()) {
            return Err(TupleSpaceError::NotFound);
        }
        if !stored.renewable {
            return Err(TupleSpaceError::LeaseError(
                "Lease is not renewable".to_string(),
            ));
        }
        let extension = match (new_ttl, stored.tuple.lease()) {
            (Some(ttl), _) => chrono::Duration::milliseconds(ttl.as_millis() as i64),
            (None, Some(lease)) => chrono::Duration::seconds(lease.ttl_seconds() as i64),
            (None, None) => {
                return Err(TupleSpaceError::LeaseError(
                    "No lease associated with tuple".to_string(),
                ))
            }
        };
        let new_expiry = Utc::now() + extension;
        stored.expires_at = Some(new_expiry);
        let serialized = serde_json::to_string(&stored).map_err(|e| {
            TupleSpaceError::SerializationError(format!("Serialization failed: {e}"))
        })?;
        // XX: only replace a tuple that still exists, so a concurrent take is not resurrected
        let replaced: Option<String> = redis::cmd("SET")
            .arg(&key)
            .arg(serialized)
            .arg("XX")
            .arg("PXAT")
            .arg(millis(new_expiry))
            .query_async(&mut conn)
            .await
            .map_err(redis_err("SET failed"))?;
        replaced.ok_or(TupleSpaceError::NotFound)?;
        Ok(new_expiry)
    }

    async fn clear(&self) -> Result<(), TupleSpaceError> {
        let mut conn = self.conn.clone();
        let ids: Vec<String> = redis::cmd("ZRANGE")
            .arg(self.index_key())
            .arg(0)
            .arg(-1)
            .query_async(&mut conn)
            .await
            .map_err(redis_err("ZRANGE failed"))?;
        let mut pipe = redis::pipe();
        pipe.atomic();
        for id in &ids {
            pipe.cmd("DEL").arg(self.tuple_key(id)).ignore();
        }
        pipe.cmd("DEL").arg(self.index_key()).ignore();
        pipe.query_async::<_, ()>(&mut conn)
            .await
            .map_err(redis_err("Clear failed"))
    }

    async fn stats(&self) -> Result<StorageStats, TupleSpaceError> {
        let tuple_count = self.live_tuples().await?.len() as u64;
        let total_ops = self.stats.total_operations.load(Relaxed);
        let avg_latency_ms = if total_ops > 0 {
            ((self.stats.total_latency_us.load(Relaxed) as f64 / total_ops as f64) / 1000.0) as f32
        } else {
            0.0
        };
        Ok(StorageStats {
            tuple_count,
            memory_bytes: 0,
            total_operations: total_ops,
            read_operations: self.stats.read_operations.load(Relaxed),
            write_operations: self.stats.write_operations.load(Relaxed),
            take_operations: self.stats.take_operations.load(Relaxed),
            avg_latency_ms,
        })
    }

    async fn publish_watch_event(
        &self,
        event_type: &str,
        tuple: &Tuple,
    ) -> Result<(), TupleSpaceError> {
        if !self.enable_pubsub {
            return Ok(());
        }
        let message = serde_json::to_string(&WatchEventMessage {
            event_type: event_type.to_string(),
            tuple: tuple.clone(),
            pattern_json: None,
        })
        .map_err(|e| {
            TupleSpaceError::SerializationError(format!("Failed to serialize watch event: {e}"))
        })?;
        let mut conn = self.conn.clone();
        redis::cmd("PUBLISH")
            .arg(self.watch_channel())
            .arg(message)
            .query_async::<_, ()>(&mut conn)
            .await
            .map_err(redis_err("PUBLISH failed"))
    }

    async fn subscribe_watch_events(
        &self,
    ) -> Result<tokio::sync::mpsc::Receiver<WatchEventMessage>, TupleSpaceError> {
        if !self.enable_pubsub {
            return Err(TupleSpaceError::NotSupported(
                "Pub/sub is disabled for this storage backend".to_string(),
            ));
        }
        let mut pubsub = self
            .client
            .get_async_connection()
            .await
            .map_err(redis_err("Pub/sub connection failed"))?
            .into_pubsub();
        pubsub
            .subscribe(self.watch_channel())
            .await
            .map_err(redis_err("SUBSCRIBE failed"))?;

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        tokio::spawn(async move {
            let mut messages = pubsub.on_message();
            while let Some(message) = messages.next().await {
                let event = match serde_json::from_slice::<WatchEventMessage>(
                    message.get_payload_bytes(),
                ) {
                    Ok(event) => event,
                    Err(e) => {
                        tracing::warn!(error = %e, "Failed to deserialize watch event");
                        continue;
                    }
                };
                if tx.send(event).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::super::conformance;
    use super::*;
    use crate::{PatternField, TupleField};

    #[test]
    fn segments_cannot_address_other_scopes() {
        assert_eq!(key_segment("a:b"), "a%3Ab");
        assert_eq!(key_segment("t*[x]"), "t%2A%5Bx%5D");
        assert_ne!(
            RedisStorage::scope_prefix("p", "a:b", "c"),
            RedisStorage::scope_prefix("p", "a", "b:c")
        );
    }

    /// Redis tests need a server, e.g.
    /// `PLEXSPACES_TEST_REDIS_URL=redis://localhost:6379 cargo test -- --ignored`.
    async fn redis_root() -> Arc<dyn TupleSpaceStorage> {
        let url = std::env::var("PLEXSPACES_TEST_REDIS_URL")
            .expect("PLEXSPACES_TEST_REDIS_URL must be set");
        Arc::new(
            RedisStorage::new(RedisConfig {
                connection_string: url,
                key_prefix: format!("test-{}", ulid::Ulid::new()),
                enable_pubsub: true,
            })
            .await
            .unwrap(),
        )
    }

    fn wildcard() -> Pattern {
        Pattern::new(vec![PatternField::Wildcard])
    }

    #[tokio::test]
    #[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
    async fn redis_conforms() {
        let root = redis_root().await;
        conformance::scopes_are_isolated(Arc::clone(&root)).await;
        conformance::clear_is_scoped(Arc::clone(&root)).await;
        conformance::take_honors_limit(Arc::clone(&root)).await;
        conformance::concurrent_takers_claim_distinct_tuples(Arc::clone(&root)).await;
        conformance::basic_operations(Arc::clone(&root)).await;
        conformance::blocking_take_waits_for_a_tuple(root).await;
    }

    #[tokio::test]
    #[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
    async fn redis_lists_every_tuple_beyond_one_scan_page() {
        let space = redis_root().await.scoped("t", "n");
        let tuples: Vec<_> = (0..2500)
            .map(|i| Tuple::new(vec![TupleField::Integer(i)]))
            .collect();
        space.write_batch(tuples).await.unwrap();

        assert_eq!(space.count(wildcard()).await.unwrap(), 2500);
    }

    #[tokio::test]
    #[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
    async fn redis_expired_tuples_disappear_and_leases_renew() {
        let space = redis_root().await.scoped("t", "n");
        space
            .write(
                Tuple::new(vec![TupleField::Integer(1)])
                    .with_lease(crate::Lease::new(chrono::Duration::milliseconds(-1))),
            )
            .await
            .unwrap();
        assert_eq!(space.count(wildcard()).await.unwrap(), 0);

        let id = space
            .write(
                Tuple::new(vec![TupleField::Integer(2)])
                    .with_lease(crate::Lease::new(chrono::Duration::seconds(60)).renewable()),
            )
            .await
            .unwrap();
        let renewed = space
            .renew_lease(&id, Some(Duration::from_secs(3600)))
            .await
            .unwrap();
        assert!(renewed > Utc::now() + chrono::Duration::seconds(3000));
        assert!(matches!(
            space.renew_lease("missing", None).await,
            Err(TupleSpaceError::NotFound)
        ));
    }

    #[tokio::test]
    #[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
    async fn redis_watch_events_reach_only_the_same_scope() {
        let root = redis_root().await;
        let a = root.scoped("tenant-a", "ns");
        let b = root.scoped("tenant-b", "ns");
        let mut a_events = a.subscribe_watch_events().await.unwrap();
        let mut b_events = b.subscribe_watch_events().await.unwrap();
        // SUBSCRIBE completes before subscribe_watch_events returns, so publishing now is safe.
        let marker = |v: i64| Tuple::new(vec![TupleField::Integer(v)]);
        a.publish_watch_event("Added", &marker(1)).await.unwrap();
        b.publish_watch_event("Added", &marker(2)).await.unwrap();

        let first_for_a = tokio::time::timeout(Duration::from_secs(5), a_events.recv())
            .await
            .unwrap()
            .unwrap();
        let first_for_b = tokio::time::timeout(Duration::from_secs(5), b_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_for_a.tuple.fields(), marker(1).fields());
        assert_eq!(first_for_b.tuple.fields(), marker(2).fields());
        assert_eq!(
            a_events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert_eq!(
            b_events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }
}
