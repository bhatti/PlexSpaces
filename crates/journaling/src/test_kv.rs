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

//! In-memory `KeyValueStore` shared by facet unit tests, so cache and trace facets are tested
//! against the real trait without a backing service.

use async_trait::async_trait;
use plexspaces_common::{KeyValueStore, KeyValueStoreError, RequestContext};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Mutex-guarded map implementing every `KeyValueStore` operation. TTLs are recorded, not
/// enforced; failures and `cas` conflicts can be injected.
pub(crate) struct MemKv {
    data: Mutex<HashMap<String, Vec<u8>>>,
    ttls: Mutex<HashMap<String, Duration>>,
    fail_gets: AtomicBool,
    cas_conflicts: AtomicUsize,
}

impl MemKv {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(HashMap::new()),
            ttls: Mutex::new(HashMap::new()),
            fail_gets: AtomicBool::new(false),
            cas_conflicts: AtomicUsize::new(0),
        })
    }

    /// Decodes the JSON value stored at `key`.
    pub(crate) fn get_json<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let data = self.data.lock().unwrap();
        data.get(key)
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
    }

    /// Stores raw bytes at `key`, bypassing the trait.
    pub(crate) fn set_raw(&self, key: &str, value: &[u8]) {
        self.data
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_vec());
    }

    /// The TTL passed to `put_with_ttl` for `key`, if any.
    pub(crate) fn ttl_of(&self, key: &str) -> Option<Duration> {
        self.ttls.lock().unwrap().get(key).copied()
    }

    /// Makes every `get` fail until called again with `false`.
    pub(crate) fn fail_gets(&self, fail: bool) {
        self.fail_gets.store(fail, Ordering::SeqCst);
    }

    /// Makes the next `n` `cas` calls lose to a concurrent writer (return `false`).
    pub(crate) fn conflict_next_cas(&self, n: usize) {
        self.cas_conflicts.store(n, Ordering::SeqCst);
    }
}

#[async_trait]
impl KeyValueStore for MemKv {
    async fn get(
        &self,
        _ctx: &RequestContext,
        key: &str,
    ) -> Result<Option<Vec<u8>>, KeyValueStoreError> {
        if self.fail_gets.load(Ordering::SeqCst) {
            return Err(KeyValueStoreError::StorageError(
                "injected get failure".to_string(),
            ));
        }
        Ok(self.data.lock().unwrap().get(key).cloned())
    }

    async fn put(
        &self,
        _ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
    ) -> Result<(), KeyValueStoreError> {
        self.data.lock().unwrap().insert(key.to_string(), value);
        Ok(())
    }

    async fn put_with_ttl(
        &self,
        _ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> Result<(), KeyValueStoreError> {
        self.ttls.lock().unwrap().insert(key.to_string(), ttl);
        self.data.lock().unwrap().insert(key.to_string(), value);
        Ok(())
    }

    async fn delete(&self, _ctx: &RequestContext, key: &str) -> Result<(), KeyValueStoreError> {
        self.data.lock().unwrap().remove(key);
        Ok(())
    }

    async fn exists(&self, _ctx: &RequestContext, key: &str) -> Result<bool, KeyValueStoreError> {
        Ok(self.data.lock().unwrap().contains_key(key))
    }

    async fn list_keys(
        &self,
        _ctx: &RequestContext,
        prefix: &str,
    ) -> Result<Vec<String>, KeyValueStoreError> {
        let keys: Vec<String> = self
            .data
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        Ok(keys)
    }

    async fn cas(
        &self,
        _ctx: &RequestContext,
        key: &str,
        expected: Option<Vec<u8>>,
        new_value: Vec<u8>,
    ) -> Result<bool, KeyValueStoreError> {
        let conflicted = self
            .cas_conflicts
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if conflicted {
            return Ok(false);
        }
        let mut data = self.data.lock().unwrap();
        let current = data.get(key).cloned();
        if current == expected {
            data.insert(key.to_string(), new_value);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn increment(
        &self,
        _ctx: &RequestContext,
        key: &str,
        delta: i64,
    ) -> Result<i64, KeyValueStoreError> {
        let mut data = self.data.lock().unwrap();
        let current: i64 = data
            .get(key)
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let new_val = current + delta;
        data.insert(key.to_string(), new_val.to_string().into_bytes());
        Ok(new_val)
    }
    async fn get_ttl(
        &self,
        _ctx: &RequestContext,
        _key: &str,
    ) -> Result<Option<std::time::Duration>, KeyValueStoreError> {
        Ok(None)
    }
    async fn multi_get(
        &self,
        ctx: &RequestContext,
        keys: &[&str],
    ) -> Result<Vec<Option<Vec<u8>>>, KeyValueStoreError> {
        let mut results = Vec::with_capacity(keys.len());
        for k in keys {
            results.push(self.get(ctx, k).await?);
        }
        Ok(results)
    }
    async fn multi_put(
        &self,
        ctx: &RequestContext,
        pairs: &[(&str, Vec<u8>)],
    ) -> Result<(), KeyValueStoreError> {
        for (k, v) in pairs {
            self.put(ctx, k, v.clone()).await?;
        }
        Ok(())
    }
}
