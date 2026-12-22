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

//! Transaction capability facet: optimistic multi-key transactions over the node's key-value
//! store.
//!
//! ## Purpose
//! Lets an actor read and write several keys as one unit, in its own tenant and namespace,
//! without holding a lock: reads are remembered, writes are buffered, and `commit` applies
//! them only if nothing the transaction read or wrote changed meanwhile.
//!
//! ## Guarantee (read this before relying on it)
//! Atomic and isolated against concurrent writers that use transactions of this facet: a
//! commit whose reads or writes were changed by another commit applies nothing and returns
//! [`TransactionError::Conflict`] (a write counts as read: `put` and `delete` read the key
//! first). Of two commits that read what the other writes, at least one aborts. It is NOT
//! atomic against a crash in the middle of `commit`: the key-value store has per-key
//! compare-and-set but no multi-key atomic write, so a node that dies between two key writes
//! leaves a partial result. Work that must survive that (money, inventory) belongs in a
//! workflow with compensation (saga), whose journal records every step.
//!
//! ## Design decisions
//! - The facet owns its keyspace (`<key_prefix>txn/<key>`) and stores each value in an
//!   envelope: a tag (present or tombstone), a per-commit ULID token and the value. The store's
//!   compare-and-set can write but not delete, hence the tombstone (the next write replaces it;
//!   absent and tombstone read the same). The token makes every commit's bytes unique, so a
//!   rollback only undoes its own write, never an equal value another commit wrote since.
//! - Commit is write-then-validate (the standard optimistic order): written keys are
//!   compare-and-set in sorted order against the value the transaction read, then the keys
//!   that were only read are re-checked; any failure restores what was written. Validating
//!   after the writes land is what stops two commits from each validating before the other
//!   writes (write skew) and from basing a commit on a write that is rolled back.
//! - A value that is not an envelope (foreign bytes under `txn/`) is an error, never "absent".
//! - Bounds: `max_keys` per transaction and `max_value_bytes` per value, so one actor cannot
//!   hold unbounded memory.
//! - Rejected: two-phase commit across actors (needs a durable coordinator and recovery) and a
//!   new multi-key atomic method on `KeyValueStore` (every backend would change); either can
//!   replace the commit step later without changing this API.
//!
//! ## Example
//! ```rust,ignore
//! let txn_facet = container.facet::<TransactionFacet>()?;
//! let mut txn = txn_facet.begin()?;
//! let balance = txn.get("balance").await?;
//! txn.put("balance", new_balance)?;
//! txn.commit().await?; // Err(Conflict) when someone else changed "balance"
//! ```

use crate::capabilities::attach_scope;
use crate::{Facet, FacetError};
use async_trait::async_trait;
use plexspaces_common::{KeyValueStore, KeyValueStoreError, RequestContext, RequestContextExt};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Default priority for the transaction facet.
pub const TRANSACTION_FACET_DEFAULT_PRIORITY: i32 = 30;

/// Default most keys one transaction reads or writes.
pub const DEFAULT_MAX_KEYS: usize = 128;

/// Default largest value of one key: 1 MiB.
pub const DEFAULT_MAX_VALUE_BYTES: usize = 1024 * 1024;

/// Envelope tag of a stored value.
const PRESENT: u8 = 1;
/// Envelope tag of a deleted key.
const TOMBSTONE: u8 = 0;
/// Bytes of the per-commit token that follows the tag.
const TOKEN_BYTES: usize = 16;

/// Default longest key, in bytes.
pub const DEFAULT_MAX_KEY_BYTES: usize = 512;

/// Facet configuration; every key has a default, so `{}` is valid. An unknown key is refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransactionFacetConfig {
    /// Prepended to the facet's keyspace (empty: none); it must end in `/`.
    pub key_prefix: String,
    /// Most distinct keys one transaction may read or write.
    pub max_keys: usize,
    /// Largest value of one key, in bytes.
    pub max_value_bytes: usize,
    /// Longest key, in bytes.
    pub max_key_bytes: usize,
}

impl Default for TransactionFacetConfig {
    fn default() -> Self {
        Self {
            key_prefix: String::new(),
            max_keys: DEFAULT_MAX_KEYS,
            max_value_bytes: DEFAULT_MAX_VALUE_BYTES,
            max_key_bytes: DEFAULT_MAX_KEY_BYTES,
        }
    }
}

/// Why a transaction call failed.
#[derive(Debug, thiserror::Error)]
pub enum TransactionError {
    /// The facet was never attached to an actor, so it has no tenant to act for.
    #[error("transaction facet is not attached")]
    NotAttached,

    /// A key read or written by the transaction changed before commit; nothing was applied.
    /// Begin a new transaction and redo the work.
    #[error("conflict on key {0:?}")]
    Conflict(String),

    /// The transaction touches more keys than `max_keys`.
    #[error("a transaction may touch at most {0} keys")]
    TooManyKeys(usize),

    /// A value is larger than `max_value_bytes`.
    #[error("value of {size} bytes exceeds the limit of {limit} bytes")]
    ValueTooLarge {
        /// The value's size in bytes.
        size: usize,
        /// The configured limit.
        limit: usize,
    },

    /// A key is empty or longer than `max_key_bytes`.
    #[error("key must be 1..={0} bytes")]
    BadKey(usize),

    /// The commit failed and these keys could not be put back: the store holds a partial
    /// result for them.
    #[error("commit failed and could not restore keys {0:?}")]
    RollbackFailed(Vec<String>),

    /// The store failed.
    #[error(transparent)]
    Store(#[from] KeyValueStoreError),
}

/// Facet that starts transactions; see the module documentation.
pub struct TransactionFacet {
    store: Arc<dyn KeyValueStore>,
    config: serde_json::Value,
    settings: TransactionFacetConfig,
    priority: i32,
    /// The actor's scope, set on attach.
    ctx: Option<RequestContext>,
}

impl TransactionFacet {
    /// Creates the facet over the node's key-value store.
    ///
    /// # Errors
    /// [`FacetError::InvalidConfig`] for an unknown key, a key of the wrong type, a zero limit
    /// or a `key_prefix` that does not end in `/`.
    pub fn new(
        store: Arc<dyn KeyValueStore>,
        config: serde_json::Value,
        priority: i32,
    ) -> Result<Self, FacetError> {
        let settings =
            crate::capabilities::parse_settings::<TransactionFacetConfig>("transaction", &config)?;
        if !settings.key_prefix.is_empty() && !settings.key_prefix.ends_with('/') {
            return Err(FacetError::InvalidConfig(
                "transaction config: key_prefix must end in '/'".into(),
            ));
        }
        if settings.max_keys == 0 || settings.max_value_bytes == 0 || settings.max_key_bytes == 0 {
            return Err(FacetError::InvalidConfig(
                "transaction config: max_keys, max_value_bytes and max_key_bytes must be positive"
                    .into(),
            ));
        }
        Ok(Self {
            store,
            config,
            settings,
            priority,
            ctx: None,
        })
    }

    /// Starts a transaction.
    ///
    /// # Errors
    /// [`TransactionError::NotAttached`] before attach or after detach.
    pub fn begin(&self) -> Result<Transaction, TransactionError> {
        let ctx = self.ctx.clone().ok_or(TransactionError::NotAttached)?;
        Ok(Transaction {
            store: self.store.clone(),
            ctx,
            keyspace: format!("{}txn/", self.settings.key_prefix),
            max_keys: self.settings.max_keys,
            max_value_bytes: self.settings.max_value_bytes,
            max_key_bytes: self.settings.max_key_bytes,
            reads: BTreeMap::new(),
            writes: BTreeMap::new(),
        })
    }
}

/// One open transaction. Dropping it without `commit` abandons it; nothing was written.
pub struct Transaction {
    store: Arc<dyn KeyValueStore>,
    ctx: RequestContext,
    keyspace: String,
    max_keys: usize,
    max_value_bytes: usize,
    max_key_bytes: usize,
    /// First stored bytes seen for each key read (`None`: absent).
    reads: BTreeMap<String, Option<Vec<u8>>>,
    /// Buffered writes (`None`: delete).
    writes: BTreeMap<String, Option<Vec<u8>>>,
}

/// The stored bytes of a value or a delete, led by this commit's token.
fn envelope(token: &[u8; TOKEN_BYTES], value: Option<&[u8]>) -> Vec<u8> {
    let mut bytes = vec![if value.is_some() { PRESENT } else { TOMBSTONE }];
    bytes.extend_from_slice(token);
    bytes.extend_from_slice(value.unwrap_or_default());
    bytes
}

/// The value inside stored bytes: absent and tombstone are `None`.
fn open_envelope(stored: Option<&Vec<u8>>) -> Result<Option<Vec<u8>>, KeyValueStoreError> {
    let Some(bytes) = stored else {
        return Ok(None);
    };
    match bytes.split_first() {
        Some((&PRESENT, rest)) if rest.len() >= TOKEN_BYTES => {
            Ok(Some(rest[TOKEN_BYTES..].to_vec()))
        }
        Some((&TOMBSTONE, rest)) if rest.len() == TOKEN_BYTES => Ok(None),
        _ => Err(KeyValueStoreError::SerializationError(
            "stored value is not a transaction envelope".into(),
        )),
    }
}

impl Transaction {
    fn stored_key(&self, key: &str) -> Result<String, TransactionError> {
        if key.is_empty() || key.len() > self.max_key_bytes {
            return Err(TransactionError::BadKey(self.max_key_bytes));
        }
        Ok(format!("{}{key}", self.keyspace))
    }

    /// Reads `stored` from the store once per transaction and remembers what was seen.
    async fn read(&mut self, stored: &str) -> Result<Option<Vec<u8>>, TransactionError> {
        if let Some(seen) = self.reads.get(stored) {
            return Ok(open_envelope(seen.as_ref())?);
        }
        // Every written key was read first, so the reads are the distinct keys touched.
        if self.reads.len() >= self.max_keys {
            return Err(TransactionError::TooManyKeys(self.max_keys));
        }
        let current = self.store.get(&self.ctx, stored).await?;
        let value = open_envelope(current.as_ref())?;
        self.reads.insert(stored.to_string(), current);
        Ok(value)
    }

    /// The value of `key`: the transaction's own buffered write if there is one, else the
    /// store's value, which the commit re-checks.
    pub async fn get(&mut self, key: &str) -> Result<Option<Vec<u8>>, TransactionError> {
        let stored = self.stored_key(key)?;
        if let Some(write) = self.writes.get(&stored) {
            return Ok(write.clone());
        }
        self.read(&stored).await
    }

    /// Buffers a write of `value` to `key`. The key is read first (once), so a change made by
    /// another commit since is a conflict, not a silent overwrite.
    pub async fn put(&mut self, key: &str, value: Vec<u8>) -> Result<(), TransactionError> {
        let stored = self.stored_key(key)?;
        if value.len() > self.max_value_bytes {
            return Err(TransactionError::ValueTooLarge {
                size: value.len(),
                limit: self.max_value_bytes,
            });
        }
        self.read(&stored).await?;
        self.writes.insert(stored, Some(value));
        Ok(())
    }

    /// Buffers a delete of `key`, read first like [`put`](Self::put).
    pub async fn delete(&mut self, key: &str) -> Result<(), TransactionError> {
        let stored = self.stored_key(key)?;
        self.read(&stored).await?;
        self.writes.insert(stored, None);
        Ok(())
    }

    /// Applies the writes if nothing the transaction read or wrote changed.
    ///
    /// # Errors
    /// [`TransactionError::Conflict`] (nothing applied), `Store` for a store failure and
    /// `RollbackFailed` when keys could not be put back; the keys written are restored first
    /// (see the module documentation for crashes).
    pub async fn commit(self) -> Result<(), TransactionError> {
        let token = ulid::Ulid::new().to_bytes();
        // Written keys, in key order. `done` remembers (key, bytes written, bytes before).
        let mut done: Vec<(&String, Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        for (key, value) in &self.writes {
            match self.apply(key, value.as_deref(), &token).await {
                Ok(step) => done.push((key, step.0, step.1)),
                Err(error) => return Err(self.fail(done, error).await),
            }
        }
        // Only now check the keys that were just read: a write another commit made before
        // ours landed is seen here, and one it makes later conflicts with ours at its own
        // validation.
        for (key, seen) in self
            .reads
            .iter()
            .filter(|(k, _)| !self.writes.contains_key(*k))
        {
            let still = match self.store.get(&self.ctx, key).await {
                Ok(now) => {
                    open_envelope(now.as_ref()).and_then(|n| Ok(n == open_envelope(seen.as_ref())?))
                }
                Err(error) => Err(error),
            };
            match still {
                Ok(true) => {}
                Ok(false) => {
                    let error = TransactionError::Conflict(self.visible(key));
                    return Err(self.fail(done, error).await);
                }
                Err(error) => return Err(self.fail(done, error.into()).await),
            }
        }
        Ok(())
    }

    /// Compare-and-sets one key; returns (bytes written, bytes replaced).
    async fn apply(
        &self,
        key: &String,
        value: Option<&[u8]>,
        token: &[u8; TOKEN_BYTES],
    ) -> Result<(Vec<u8>, Option<Vec<u8>>), TransactionError> {
        let seen = &self.reads[key];
        // Same value as when it was read (absent and tombstone are the same) is no conflict,
        // even if the bytes differ; the compare-and-set below still needs the current bytes.
        let current = self.store.get(&self.ctx, key).await?;
        if open_envelope(current.as_ref())? != open_envelope(seen.as_ref())? {
            return Err(TransactionError::Conflict(self.visible(key)));
        }
        let new = envelope(token, value);
        if self
            .store
            .cas(&self.ctx, key, current.clone(), new.clone())
            .await?
        {
            Ok((new, current))
        } else {
            Err(TransactionError::Conflict(self.visible(key)))
        }
    }

    /// Puts back what a failed commit already wrote, newest first, and returns `error`, or
    /// `RollbackFailed` when a key could not be restored. A key whose bytes are no longer the
    /// ones this commit wrote is someone else's now and is left alone.
    async fn fail(
        &self,
        done: Vec<(&String, Vec<u8>, Option<Vec<u8>>)>,
        error: TransactionError,
    ) -> TransactionError {
        let mut stuck = Vec::new();
        for (key, written, previous) in done.into_iter().rev() {
            let back = previous.unwrap_or_else(|| envelope(&[0; TOKEN_BYTES], None));
            if let Err(cause) = self.store.cas(&self.ctx, key, Some(written), back).await {
                tracing::warn!(%cause, "transaction rollback could not restore a key");
                stuck.push(self.visible(key));
            }
        }
        if stuck.is_empty() {
            error
        } else {
            TransactionError::RollbackFailed(stuck)
        }
    }

    /// The key as the actor named it.
    fn visible(&self, stored: &str) -> String {
        stored
            .strip_prefix(&self.keyspace)
            .unwrap_or(stored)
            .to_string()
    }
}

#[async_trait]
impl Facet for TransactionFacet {
    fn facet_type(&self) -> &str {
        "transaction"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        config: serde_json::Value,
    ) -> Result<(), FacetError> {
        let (tenant_id, namespace) = attach_scope("TransactionFacet", &config)?;
        self.ctx = Some(RequestContext::new_without_auth(tenant_id, namespace));
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.ctx = None;
        Ok(())
    }

    fn get_config(&self) -> serde_json::Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::KeyValueStoreResult;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Tenant-scoped in-memory store with real compare-and-set.
    #[derive(Default)]
    struct Store {
        data: Mutex<HashMap<(String, String, String), Vec<u8>>>,
        /// Runs just before each compare-and-set (simulates another commit landing).
        before_cas: Mutex<Option<Box<dyn Fn(&Store, &str) + Send + Sync>>>,
    }

    impl Store {
        fn key(ctx: &RequestContext, key: &str) -> (String, String, String) {
            (
                ctx.tenant_id().to_string(),
                ctx.namespace().to_string(),
                key.to_string(),
            )
        }
    }

    #[async_trait]
    impl KeyValueStore for Store {
        async fn get(
            &self,
            ctx: &RequestContext,
            key: &str,
        ) -> KeyValueStoreResult<Option<Vec<u8>>> {
            // A real store is asynchronous: let other tasks run between calls.
            tokio::task::yield_now().await;
            Ok(self.data.lock().unwrap().get(&Self::key(ctx, key)).cloned())
        }
        async fn put(
            &self,
            ctx: &RequestContext,
            key: &str,
            value: Vec<u8>,
        ) -> KeyValueStoreResult<()> {
            self.data.lock().unwrap().insert(Self::key(ctx, key), value);
            Ok(())
        }
        async fn put_with_ttl(
            &self,
            ctx: &RequestContext,
            key: &str,
            value: Vec<u8>,
            _: Duration,
        ) -> KeyValueStoreResult<()> {
            self.put(ctx, key, value).await
        }
        async fn delete(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<()> {
            self.data.lock().unwrap().remove(&Self::key(ctx, key));
            Ok(())
        }
        async fn exists(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<bool> {
            Ok(self.data.lock().unwrap().contains_key(&Self::key(ctx, key)))
        }
        async fn list_keys(
            &self,
            ctx: &RequestContext,
            prefix: &str,
        ) -> KeyValueStoreResult<Vec<String>> {
            let data = self.data.lock().unwrap();
            Ok(data
                .keys()
                .filter(|(t, n, k)| {
                    t == ctx.tenant_id() && n == ctx.namespace() && k.starts_with(prefix)
                })
                .map(|(_, _, k)| k.clone())
                .collect())
        }
        async fn cas(
            &self,
            ctx: &RequestContext,
            key: &str,
            expected: Option<Vec<u8>>,
            new_value: Vec<u8>,
        ) -> KeyValueStoreResult<bool> {
            tokio::task::yield_now().await;
            if let Some(hook) = self.before_cas.lock().unwrap().as_ref() {
                hook(self, key);
            }
            let mut data = self.data.lock().unwrap();
            let slot = Self::key(ctx, key);
            if data.get(&slot) != expected.as_ref() {
                return Ok(false);
            }
            data.insert(slot, new_value);
            Ok(true)
        }
        async fn increment(&self, _: &RequestContext, _: &str, _: i64) -> KeyValueStoreResult<i64> {
            Ok(0)
        }
        async fn get_ttl(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> KeyValueStoreResult<Option<Duration>> {
            Ok(None)
        }
        async fn multi_get(
            &self,
            ctx: &RequestContext,
            keys: &[&str],
        ) -> KeyValueStoreResult<Vec<Option<Vec<u8>>>> {
            let data = self.data.lock().unwrap();
            Ok(keys
                .iter()
                .map(|k| data.get(&Self::key(ctx, k)).cloned())
                .collect())
        }
        async fn multi_put(
            &self,
            ctx: &RequestContext,
            pairs: &[(&str, Vec<u8>)],
        ) -> KeyValueStoreResult<()> {
            let mut data = self.data.lock().unwrap();
            pairs.iter().for_each(|(k, v)| {
                data.insert(Self::key(ctx, k), v.clone());
            });
            Ok(())
        }
    }

    async fn attached(
        store: &Arc<Store>,
        tenant: &str,
        config: serde_json::Value,
    ) -> TransactionFacet {
        let mut facet = TransactionFacet::new(store.clone(), config, 30).unwrap();
        facet
            .on_attach("a@n", json!({"_tenant_id": tenant, "_namespace": "ns"}))
            .await
            .unwrap();
        facet
    }

    async fn committed(facet: &TransactionFacet, key: &str, value: &[u8]) {
        let mut txn = facet.begin().unwrap();
        txn.put(key, value.to_vec()).await.unwrap();
        txn.commit().await.unwrap();
    }

    async fn read(facet: &TransactionFacet, key: &str) -> Option<Vec<u8>> {
        facet.begin().unwrap().get(key).await.unwrap()
    }

    #[tokio::test]
    async fn a_transaction_applies_all_its_writes_and_reads_its_own() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({})).await;
        committed(&facet, "gone", b"x").await;
        let mut txn = facet.begin().unwrap();
        txn.put("a", b"1".to_vec()).await.unwrap();
        txn.put("b", b"2".to_vec()).await.unwrap();
        txn.delete("gone").await.unwrap();
        assert_eq!(
            txn.get("a").await.unwrap().unwrap(),
            b"1",
            "read your own write"
        );
        assert_eq!(txn.get("gone").await.unwrap(), None);
        assert_eq!(
            read(&facet, "a").await,
            None,
            "nothing is visible before commit"
        );
        txn.commit().await.unwrap();
        assert_eq!(read(&facet, "a").await.unwrap(), b"1");
        assert_eq!(read(&facet, "b").await.unwrap(), b"2");
        assert_eq!(read(&facet, "gone").await, None);
    }

    #[tokio::test]
    async fn a_key_changed_after_it_was_read_is_a_conflict_and_nothing_is_applied() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({})).await;
        committed(&facet, "balance", b"10").await;
        let mut slow = facet.begin().unwrap();
        slow.get("balance").await.unwrap();
        slow.put("balance", b"15".to_vec()).await.unwrap();
        slow.put("other", b"x".to_vec()).await.unwrap();
        committed(&facet, "balance", b"99").await;
        let error = slow.commit().await.unwrap_err();
        assert!(
            matches!(error, TransactionError::Conflict(ref k) if k == "balance"),
            "{error:?}"
        );
        assert_eq!(read(&facet, "balance").await.unwrap(), b"99");
        assert_eq!(read(&facet, "other").await, None);
    }

    #[tokio::test]
    async fn a_read_only_key_that_changed_is_a_conflict() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({})).await;
        committed(&facet, "limit", b"5").await;
        let mut txn = facet.begin().unwrap();
        txn.get("limit").await.unwrap();
        txn.put("used", b"1".to_vec()).await.unwrap();
        committed(&facet, "limit", b"0").await;
        let error = txn.commit().await.unwrap_err();
        assert!(
            matches!(error, TransactionError::Conflict(ref k) if k == "limit"),
            "{error:?}"
        );
        assert_eq!(read(&facet, "used").await, None);
    }

    #[tokio::test]
    async fn a_conflict_midway_restores_the_keys_already_written() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({})).await;
        committed(&facet, "a", b"old").await;
        committed(&facet, "b", b"old").await;
        let mut txn = facet.begin().unwrap();
        txn.get("b").await.unwrap();
        txn.put("a", b"new".to_vec()).await.unwrap();
        txn.put("b", b"new".to_vec()).await.unwrap();
        committed(&facet, "b", b"theirs").await;
        // `a` sorts first and is written, then `b` conflicts: `a` must go back.
        assert!(matches!(
            txn.commit().await.unwrap_err(),
            TransactionError::Conflict(_)
        ));
        assert_eq!(read(&facet, "a").await.unwrap(), b"old");
        assert_eq!(read(&facet, "b").await.unwrap(), b"theirs");
    }

    #[tokio::test]
    async fn tenants_have_separate_keyspaces_and_the_facet_keeps_to_its_own_keys() {
        let store = Arc::new(Store::default());
        let acme = attached(&store, "acme", json!({})).await;
        let globex = attached(&store, "globex", json!({})).await;
        committed(&acme, "k", b"acme").await;
        assert_eq!(read(&globex, "k").await, None);
        let raw = store
            .data
            .lock()
            .unwrap()
            .keys()
            .map(|(_, _, k)| k.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            raw,
            ["txn/k"],
            "transactional keys live under their own prefix"
        );
    }

    #[tokio::test]
    async fn limits_and_bad_input_are_refused() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({"max_keys": 2, "max_value_bytes": 4})).await;
        let mut txn = facet.begin().unwrap();
        txn.put("a", b"1".to_vec()).await.unwrap();
        txn.get("b").await.unwrap();
        assert!(matches!(
            txn.put("c", vec![]).await,
            Err(TransactionError::TooManyKeys(2))
        ));
        assert!(matches!(
            txn.put("a", vec![0; 5]).await,
            Err(TransactionError::ValueTooLarge { .. })
        ));
        assert!(matches!(
            txn.put("", vec![]).await,
            Err(TransactionError::BadKey(_))
        ));
        let long = "k".repeat(513);
        assert!(matches!(
            txn.get(&long).await,
            Err(TransactionError::BadKey(512))
        ));
        txn.put("a", b"2".to_vec()).await.unwrap();
    }

    #[tokio::test]
    async fn begin_needs_attach_and_the_config_is_checked() {
        let store = Arc::new(Store::default());
        let mut facet = TransactionFacet::new(store.clone(), json!({}), 30).unwrap();
        assert!(matches!(facet.begin(), Err(TransactionError::NotAttached)));
        facet
            .on_attach("a@n", json!({"_tenant_id": "t", "_namespace": ""}))
            .await
            .unwrap();
        assert!(facet.begin().is_ok());
        facet.on_detach("a@n").await.unwrap();
        assert!(matches!(facet.begin(), Err(TransactionError::NotAttached)));
        for bad in [
            json!({"key_prefx": "a/"}),
            json!({"key_prefix": "a"}),
            json!({"max_keys": 0}),
            json!({"max_key_bytes": 0}),
        ] {
            let error = TransactionFacet::new(store.clone(), bad, 30).err().unwrap();
            assert!(matches!(error, FacetError::InvalidConfig(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn two_commits_that_each_read_what_the_other_writes_do_not_both_succeed() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({})).await;
        committed(&facet, "x", b"0").await;
        committed(&facet, "y", b"0").await;
        let mut first = facet.begin().unwrap();
        first.get("x").await.unwrap();
        first.put("y", b"1".to_vec()).await.unwrap();
        let mut second = facet.begin().unwrap();
        second.get("y").await.unwrap();
        second.put("x", b"1".to_vec()).await.unwrap();
        let (one, two) = tokio::join!(first.commit(), second.commit());
        let conflicts = [&one, &two]
            .iter()
            .filter(|r| matches!(r, Err(TransactionError::Conflict(_))))
            .count();
        assert!(
            conflicts >= 1,
            "write skew: both committed ({one:?}, {two:?})"
        );
    }

    #[tokio::test]
    async fn a_rollback_never_undoes_an_equal_value_another_commit_wrote_since() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({})).await;
        let mut txn = facet.begin().unwrap();
        txn.put("a", b"same".to_vec()).await.unwrap();
        txn.put("b", b"new".to_vec()).await.unwrap();
        // While `b` is being written, another commit writes the same bytes to `a` and a
        // different value to `b`, so this commit conflicts on `b` and rolls `a` back.
        let theirs = envelope(&[7; TOKEN_BYTES], Some(b"same"));
        let their_a = theirs.clone();
        *store.before_cas.lock().unwrap() = Some(Box::new(move |store, key| {
            if key == "txn/b" {
                let mut data = store.data.lock().unwrap();
                data.insert(
                    ("acme".into(), "ns".into(), "txn/a".into()),
                    their_a.clone(),
                );
                data.insert(
                    ("acme".into(), "ns".into(), "txn/b".into()),
                    envelope(&[7; TOKEN_BYTES], Some(b"x")),
                );
            }
        }));
        assert!(matches!(
            txn.commit().await.unwrap_err(),
            TransactionError::Conflict(_)
        ));
        let data = store.data.lock().unwrap();
        let a = data
            .get(&("acme".into(), "ns".into(), "txn/a".into()))
            .unwrap();
        assert_eq!(
            a, &theirs,
            "their committed write to `a` must survive our rollback"
        );
    }

    #[tokio::test]
    async fn a_blind_write_conflicts_and_absent_equals_a_tombstone() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({})).await;
        let mut blind = facet.begin().unwrap();
        blind.put("k", b"mine".to_vec()).await.unwrap();
        committed(&facet, "k", b"theirs").await;
        assert!(matches!(
            blind.commit().await.unwrap_err(),
            TransactionError::Conflict(_)
        ));

        // A key that was deleted reads as absent, and a transaction that saw it absent before
        // the delete is not in conflict with the tombstone.
        let mut saw_absent = facet.begin().unwrap();
        assert_eq!(saw_absent.get("gone").await.unwrap(), None);
        let mut delete = facet.begin().unwrap();
        delete.delete("gone").await.unwrap();
        delete.commit().await.unwrap();
        saw_absent.put("gone", b"back".to_vec()).await.unwrap();
        saw_absent.commit().await.unwrap();
        assert_eq!(read(&facet, "gone").await.unwrap(), b"back");
    }

    #[tokio::test]
    async fn bytes_that_are_not_an_envelope_are_an_error_not_an_absent_key() {
        let store = Arc::new(Store::default());
        let facet = attached(&store, "acme", json!({})).await;
        let slot = (
            "acme".to_string(),
            "ns".to_string(),
            "txn/foreign".to_string(),
        );
        store.data.lock().unwrap().insert(slot, b"hello".to_vec());
        let error = facet.begin().unwrap().get("foreign").await.unwrap_err();
        assert!(matches!(error, TransactionError::Store(_)), "{error:?}");
    }
}
