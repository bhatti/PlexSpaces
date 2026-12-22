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

//! Redis key-value store.
//!
//! ## Purpose
//! A shared, low-latency [`KeyValueStore`] for multi-node deployments. Values are plain Redis
//! strings, so expiry is Redis's own key expiry and a lapsed key simply disappears.
//!
//! ## Layout
//! Key `kv:{key_prefix}:{tenant}:{namespace}:{key}`, each part percent-encoded with
//! [`key_segment`]. Encoding keeps a tenant, namespace or key containing `:` from addressing
//! another scope.
//!
//! | Redis key | Type | Holds |
//! |---|---|---|
//! | `kv:{key_prefix}:{tenant}:{namespace}:{key}` | string | the value |
//! | `kvidx:{key_prefix}:{tenant}:{namespace}` | set | the encoded names of the scope's keys |
//!
//! ## Listing
//! `list_keys` reads only the scope's index set (paged with `SSCAN`), never the whole keyspace.
//! Every write that creates a key adds it to the index in the same `MULTI` block or Lua script,
//! and `delete` removes it in the same block. Keys that lapse through their TTL leave a stale
//! member behind; each `SSCAN` page is therefore pruned by a script that drops the members whose
//! key no longer exists and returns the rest, so the check and the removal cannot race with a
//! concurrent write. A zero TTL deletes the key and never creates an index entry. Members are
//! decoded and matched against the prefix literally (case-sensitive). Keys written before the
//! index existed are not listed until they are written again.
//!
//! ## Atomicity
//! `increment` and `cas` are single Lua scripts, built once per store. Counters are 8-byte
//! big-endian `i64`; because Lua numbers are doubles, the script adds the two 32-bit halves
//! separately to stay exact over the whole `i64` range, and reports overflow as an error.
//!
//! ## TTL
//! Whole seconds, rounded up. A zero TTL deletes the key, so it is already absent. `put` and
//! `multi_put` replace the value and clear any TTL; `cas` and `increment` keep it.

use crate::error::{counter_overflow, decode_counter, require_tenant, storage_error, ttl_secs};
use async_trait::async_trait;
use plexspaces_common::{
    decode_key_segment, key_segment, KeyValueStore, KeyValueStoreError, KeyValueStoreResult,
    RequestContext, RequestContextExt,
};
use redis::{aio::ConnectionManager, AsyncCommands, RedisError, Script};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Index members requested per `SSCAN` round trip (a hint to Redis, not a limit on results).
const SCAN_BATCH: usize = 500;
/// Every this many TTL writes the scope's index is pruned of expired keys.
const SWEEP_EVERY: u64 = 64;
/// Index members examined by one prune.
const SWEEP_SAMPLE: usize = 500;

/// Error codes (the first word of the error reply) that [`INCREMENT`] raises.
const CODE_NOT_A_COUNTER: &str = "NOTCOUNTER";
const CODE_OVERFLOW: &str = "COUNTEROVERFLOW";

/// Replaces the value with `ARGV[2]` when it equals `ARGV[3]` (`ARGV[1] == '1'`) or when the key is
/// absent (`ARGV[1] == '0'`), keeping the key's TTL (a created key has none), and adds the key's
/// name `ARGV[4]` to the index `KEYS[2]`. Reply: 1 on swap, 0 otherwise.
const CAS: &str = r#"
local current = redis.call('GET', KEYS[1])
if ARGV[1] == '0' then
  if current then return 0 end
elseif current ~= ARGV[3] then
  return 0
end
redis.call('SET', KEYS[1], ARGV[2], 'KEEPTTL')
redis.call('SADD', KEYS[2], ARGV[4])
return 1
"#;

/// Adds the 8-byte big-endian delta `ARGV[1]` to the counter, creating it at the delta, keeping
/// any TTL, and adds the key's name `ARGV[2]` to the index `KEYS[2]`. Works on the two 32-bit
/// halves because Lua numbers cannot hold an `i64` exactly. Reply: the new 8-byte counter; errors
/// on a non-counter value or on overflow.
const INCREMENT: &str = r#"
local TWO32 = 4294967296
local function halves(s)
  local b1, b2, b3, b4, b5, b6, b7, b8 = s:byte(1, 8)
  local hi = ((b1 * 256 + b2) * 256 + b3) * 256 + b4
  local lo = ((b5 * 256 + b6) * 256 + b7) * 256 + b8
  if hi >= 2147483648 then hi = hi - TWO32 end
  return hi, lo
end
local function pack(n)
  local bytes = {}
  for i = 4, 1, -1 do bytes[i] = n % 256; n = math.floor(n / 256) end
  return string.char(unpack(bytes))
end
local current = redis.call('GET', KEYS[1])
if not current then
  redis.call('SET', KEYS[1], ARGV[1])
  redis.call('SADD', KEYS[2], ARGV[2])
  return ARGV[1]
end
if #current ~= 8 then return redis.error_reply('NOTCOUNTER value is not an 8-byte counter') end
local chi, clo = halves(current)
local dhi, dlo = halves(ARGV[1])
local lo = clo + dlo
local carry = 0
if lo >= TWO32 then lo = lo - TWO32; carry = 1 end
local hi = chi + dhi + carry
if hi > 2147483647 or hi < -2147483648 then return redis.error_reply('COUNTEROVERFLOW counter overflow') end
if hi < 0 then hi = hi + TWO32 end
local result = pack(hi) .. pack(lo)
redis.call('SET', KEYS[1], result, 'KEEPTTL')
redis.call('SADD', KEYS[2], ARGV[2])
return result
"#;

/// Drops the index `KEYS[1]` members whose data key (`KEYS[2..]`, same order as the members
/// `ARGV`) no longer exists, e.g. lapsed through a TTL. Reply: the members that still exist.
const PRUNE: &str = r#"
local live = {}
for i = 1, #ARGV do
  if redis.call('EXISTS', KEYS[i + 1]) == 1 then
    live[#live + 1] = ARGV[i]
  else
    redis.call('SREM', KEYS[1], ARGV[i])
  end
end
return live
"#;

/// Redis-backed [`KeyValueStore`].
#[derive(Clone)]
pub struct RedisKVStore {
    conn: ConnectionManager,
    /// `kv:{key_prefix}:`, shared by every key this store owns.
    base: String,
    /// `kvidx:{key_prefix}:`, shared by every scope index this store owns.
    index_base: String,
    cas: Script,
    increment: Script,
    prune: Script,
    /// TTL writes so far, shared by clones; every [`SWEEP_EVERY`]th one prunes the scope index.
    ttl_writes: Arc<AtomicU64>,
}

/// Storage-key prefix of one `(tenant, namespace)` scope.
fn scope_prefix(base: &str, ctx: &RequestContext) -> String {
    format!(
        "{base}{}:{}:",
        key_segment(ctx.tenant_id()),
        key_segment(ctx.namespace())
    )
}

/// Maps a script error: overflow and non-counter values are precondition failures, not storage
/// faults.
fn increment_error(error: RedisError) -> KeyValueStoreError {
    match error.code() {
        Some(CODE_OVERFLOW) => counter_overflow(),
        Some(CODE_NOT_A_COUNTER) => {
            KeyValueStoreError::SerializationError("value is not an 8-byte counter".to_string())
        }
        _ => storage_error("redis increment script")(error),
    }
}

/// The `(key, member)` pairs among the index `members` whose decoded key starts with `prefix`.
/// Members that are not valid encodings are ignored.
fn members_with_prefix(members: Vec<String>, prefix: &str) -> Vec<(String, String)> {
    members
        .into_iter()
        .filter_map(|member| Some((decode_key_segment(&member)?, member)))
        .filter(|(key, _)| key.starts_with(prefix))
        .collect()
}

impl RedisKVStore {
    /// Connects to Redis at `url` (e.g. `redis://127.0.0.1/`) and namespaces every key under
    /// `key_prefix`, so several applications can share one server.
    pub async fn new(url: &str, key_prefix: &str) -> KeyValueStoreResult<Self> {
        let client = redis::Client::open(url).map_err(storage_error("redis client"))?;
        let conn = client
            .get_connection_manager()
            .await
            .map_err(storage_error("redis connect"))?;
        tracing::info!(
            backend = "Redis",
            key_prefix,
            "KeyValue storage initialized"
        );
        Ok(Self {
            conn,
            base: format!("kv:{}:", key_segment(key_prefix)),
            index_base: format!("kvidx:{}:", key_segment(key_prefix)),
            cas: Script::new(CAS),
            increment: Script::new(INCREMENT),
            prune: Script::new(PRUNE),
            ttl_writes: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Storage key of `key` in the context's scope.
    fn data_key(&self, ctx: &RequestContext, key: &str) -> String {
        format!("{}{}", scope_prefix(&self.base, ctx), key_segment(key))
    }

    /// Storage key of the set indexing the context's scope.
    fn index_key(&self, ctx: &RequestContext) -> String {
        format!(
            "{}{}:{}",
            self.index_base,
            key_segment(ctx.tenant_id()),
            key_segment(ctx.namespace())
        )
    }

    /// Removes index members of keys that expired, from a random sample of the scope's index.
    ///
    /// Expired keys leave their index entry behind; listing prunes what it visits, but a scope
    /// that only writes short-lived keys is never listed, so TTL writes call this now and then.
    async fn prune_sample(&self, ctx: &RequestContext) -> KeyValueStoreResult<()> {
        let mut conn = self.conn.clone();
        let sample: Vec<String> = redis::cmd("SRANDMEMBER")
            .arg(self.index_key(ctx))
            .arg(SWEEP_SAMPLE)
            .query_async(&mut conn)
            .await
            .map_err(storage_error("redis SRANDMEMBER"))?;
        self.live_members(ctx, members_with_prefix(sample, ""))
            .await
            .map(|_| ())
    }

    /// The members of `candidates` (decoded key, index member) whose key still exists; stale
    /// members are removed from the index by the same script.
    async fn live_members(
        &self,
        ctx: &RequestContext,
        candidates: Vec<(String, String)>,
    ) -> KeyValueStoreResult<Vec<String>> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let mut call = self.prune.key(self.index_key(ctx));
        for (key, _) in &candidates {
            call.key(self.data_key(ctx, key));
        }
        for (_, member) in &candidates {
            call.arg(member.as_str());
        }
        let mut conn = self.conn.clone();
        let live: Vec<String> = call
            .invoke_async(&mut conn)
            .await
            .map_err(storage_error("redis index prune script"))?;
        Ok(live
            .iter()
            .filter_map(|member| decode_key_segment(member))
            .collect())
    }
}

#[async_trait]
impl KeyValueStore for RedisKVStore {
    #[tracing::instrument(skip(self, ctx), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn get(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<Option<Vec<u8>>> {
        require_tenant(ctx)?;
        let mut conn = self.conn.clone();
        conn.get(self.data_key(ctx, key))
            .await
            .map_err(storage_error("redis GET"))
    }

    #[tracing::instrument(skip(self, ctx, value), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn put(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let mut pipe = redis::pipe();
        pipe.atomic()
            .set(self.data_key(ctx, key), value)
            .ignore()
            .sadd(self.index_key(ctx), key_segment(key))
            .ignore();
        let mut conn = self.conn.clone();
        pipe.query_async(&mut conn)
            .await
            .map_err(storage_error("redis SET"))
    }

    #[tracing::instrument(skip(self, ctx, value), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn put_with_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let secs = ttl_secs(ttl);
        if secs == 0 {
            // SET … EX 0 is an error; a zero TTL means the value is already expired.
            return self.delete(ctx, key).await;
        }
        let mut pipe = redis::pipe();
        pipe.atomic()
            .set_ex(self.data_key(ctx, key), value, secs)
            .ignore()
            .sadd(self.index_key(ctx), key_segment(key))
            .ignore();
        let mut conn = self.conn.clone();
        pipe.query_async::<()>(&mut conn)
            .await
            .map_err(storage_error("redis SET EX"))?;
        if (self.ttl_writes.fetch_add(1, Ordering::Relaxed) + 1) % SWEEP_EVERY == 0 {
            if let Err(e) = self.prune_sample(ctx).await {
                tracing::warn!(error = %e, "failed to prune the key index of an expiring scope");
            }
        }
        Ok(())
    }

    #[tracing::instrument(skip(self, ctx), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn delete(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let mut pipe = redis::pipe();
        pipe.atomic()
            .del(self.data_key(ctx, key))
            .ignore()
            .srem(self.index_key(ctx), key_segment(key))
            .ignore();
        let mut conn = self.conn.clone();
        pipe.query_async(&mut conn)
            .await
            .map_err(storage_error("redis DEL"))
    }

    #[tracing::instrument(skip(self, ctx), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn exists(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<bool> {
        require_tenant(ctx)?;
        let mut conn = self.conn.clone();
        conn.exists(self.data_key(ctx, key))
            .await
            .map_err(storage_error("redis EXISTS"))
    }

    #[tracing::instrument(skip(self, ctx), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn list_keys(
        &self,
        ctx: &RequestContext,
        prefix: &str,
    ) -> KeyValueStoreResult<Vec<String>> {
        require_tenant(ctx)?;
        let index = self.index_key(ctx);
        let mut conn = self.conn.clone();
        let mut keys = HashSet::new();
        let mut cursor = 0u64;
        loop {
            let (next, page): (u64, Vec<String>) = redis::cmd("SSCAN")
                .arg(&index)
                .arg(cursor)
                .arg("COUNT")
                .arg(SCAN_BATCH)
                .query_async(&mut conn)
                .await
                .map_err(storage_error("redis SSCAN"))?;
            keys.extend(
                self.live_members(ctx, members_with_prefix(page, prefix))
                    .await?,
            );
            if next == 0 {
                return Ok(keys.into_iter().collect());
            }
            cursor = next;
        }
    }

    #[tracing::instrument(skip(self, ctx, expected, new_value), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn cas(
        &self,
        ctx: &RequestContext,
        key: &str,
        expected: Option<Vec<u8>>,
        new_value: Vec<u8>,
    ) -> KeyValueStoreResult<bool> {
        require_tenant(ctx)?;
        let mut call = self.cas.key(self.data_key(ctx, key));
        call.key(self.index_key(ctx));
        match &expected {
            Some(bytes) => call.arg("1").arg(new_value).arg(bytes.as_slice()),
            None => call.arg("0").arg(new_value).arg(""),
        };
        call.arg(key_segment(key));
        let mut conn = self.conn.clone();
        let swapped: i64 = call
            .invoke_async(&mut conn)
            .await
            .map_err(storage_error("redis cas script"))?;
        Ok(swapped == 1)
    }

    #[tracing::instrument(skip(self, ctx), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn increment(
        &self,
        ctx: &RequestContext,
        key: &str,
        delta: i64,
    ) -> KeyValueStoreResult<i64> {
        require_tenant(ctx)?;
        let mut conn = self.conn.clone();
        let counter: Vec<u8> = self
            .increment
            .key(self.data_key(ctx, key))
            .key(self.index_key(ctx))
            .arg(delta.to_be_bytes().as_slice())
            .arg(key_segment(key))
            .invoke_async(&mut conn)
            .await
            .map_err(increment_error)?;
        decode_counter(&counter)
    }

    #[tracing::instrument(skip(self, ctx), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn get_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
    ) -> KeyValueStoreResult<Option<Duration>> {
        require_tenant(ctx)?;
        let mut conn = self.conn.clone();
        // PTTL: -2 when the key is missing, -1 when it has no expiry.
        let millis: i64 = conn
            .pttl(self.data_key(ctx, key))
            .await
            .map_err(storage_error("redis PTTL"))?;
        Ok(u64::try_from(millis).ok().map(Duration::from_millis))
    }

    #[tracing::instrument(skip(self, ctx, keys), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn multi_get(
        &self,
        ctx: &RequestContext,
        keys: &[&str],
    ) -> KeyValueStoreResult<Vec<Option<Vec<u8>>>> {
        require_tenant(ctx)?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let stored: Vec<String> = keys.iter().map(|key| self.data_key(ctx, key)).collect();
        let mut conn = self.conn.clone();
        conn.mget(stored).await.map_err(storage_error("redis MGET"))
    }

    #[tracing::instrument(skip(self, ctx, pairs), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
    ))]
    async fn multi_put(
        &self,
        ctx: &RequestContext,
        pairs: &[(&str, Vec<u8>)],
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        if pairs.is_empty() {
            return Ok(());
        }
        let mut pipe = redis::pipe();
        pipe.atomic();
        let index = self.index_key(ctx);
        for (key, value) in pairs {
            pipe.set(self.data_key(ctx, key), value.as_slice())
                .ignore()
                .sadd(&index, key_segment(key))
                .ignore();
        }
        let mut conn = self.conn.clone();
        pipe.query_async(&mut conn)
            .await
            .map_err(storage_error("redis multi_put"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.into(), namespace.into())
    }

    /// Needs a server, e.g. `PLEXSPACES_TEST_REDIS_URL=redis://localhost:6379`.
    #[tokio::test]
    #[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
    async fn redis_conforms() {
        let url = std::env::var("PLEXSPACES_TEST_REDIS_URL")
            .expect("PLEXSPACES_TEST_REDIS_URL must be set");
        let store = RedisKVStore::new(&url, "conformance").await.unwrap();
        crate::conformance::all(std::sync::Arc::new(store)).await;
    }

    /// Needs a server, e.g. `PLEXSPACES_TEST_REDIS_URL=redis://localhost:6379`.
    #[tokio::test]
    #[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
    async fn index_follows_writes_and_prunes_lapsed_keys() {
        let url = std::env::var("PLEXSPACES_TEST_REDIS_URL")
            .expect("PLEXSPACES_TEST_REDIS_URL must be set");
        let store = RedisKVStore::new(&url, &ulid::Ulid::new().to_string())
            .await
            .unwrap();
        let ctx = ctx("t", "ns");
        let mut conn = store.conn.clone();
        let index_size = |mut conn: ConnectionManager, index: String| async move {
            conn.scard::<_, usize>(index).await.unwrap()
        };
        let index = store.index_key(&ctx);

        store.put(&ctx, "a", b"1".to_vec()).await.unwrap();
        store
            .put_with_ttl(&ctx, "b", b"1".to_vec(), Duration::from_secs(60))
            .await
            .unwrap();
        store
            .put_with_ttl(&ctx, "zero", b"1".to_vec(), Duration::ZERO)
            .await
            .unwrap();
        store.cas(&ctx, "c", None, b"1".to_vec()).await.unwrap();
        store.increment(&ctx, "d", 1).await.unwrap();
        store
            .multi_put(&ctx, &[("e", b"1".to_vec())])
            .await
            .unwrap();
        assert_eq!(
            index_size(conn.clone(), index.clone()).await,
            5,
            "zero ttl leaves no member"
        );

        store.delete(&ctx, "a").await.unwrap();
        assert_eq!(index_size(conn.clone(), index.clone()).await, 4);

        // A key lapsing through its TTL leaves a stale member; listing filters and prunes it.
        conn.del::<_, ()>(store.data_key(&ctx, "b")).await.unwrap();
        let mut keys = store.list_keys(&ctx, "").await.unwrap();
        keys.sort();
        assert_eq!(keys, ["c", "d", "e"]);
        assert_eq!(
            index_size(conn.clone(), index.clone()).await,
            3,
            "stale member pruned"
        );

        // More members than one SSCAN page.
        let pairs: Vec<(String, Vec<u8>)> =
            (0..1200).map(|i| (format!("bulk{i}"), vec![0])).collect();
        let refs: Vec<(&str, Vec<u8>)> =
            pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        store.multi_put(&ctx, &refs).await.unwrap();
        assert_eq!(store.list_keys(&ctx, "bulk").await.unwrap().len(), 1200);
    }

    /// Needs a server, e.g. `PLEXSPACES_TEST_REDIS_URL=redis://localhost:6379`.
    #[tokio::test]
    #[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
    async fn ttl_writes_prune_the_index_of_lapsed_keys_without_listing() {
        let url = std::env::var("PLEXSPACES_TEST_REDIS_URL")
            .expect("PLEXSPACES_TEST_REDIS_URL must be set");
        let store = RedisKVStore::new(&url, &ulid::Ulid::new().to_string())
            .await
            .unwrap();
        let ctx = ctx("t", "ns");
        let mut conn = store.conn.clone();

        // 40 keys lapse (simulated by deleting their data keys); 23 more TTL writes later the
        // 64th triggers the prune, which samples the whole (small) index.
        for i in 0..40 {
            store
                .put_with_ttl(&ctx, &format!("old{i}"), vec![0], Duration::from_secs(60))
                .await
                .unwrap();
            conn.del::<_, ()>(store.data_key(&ctx, &format!("old{i}")))
                .await
                .unwrap();
        }
        for i in 0..24 {
            store
                .put_with_ttl(&ctx, &format!("new{i}"), vec![0], Duration::from_secs(60))
                .await
                .unwrap();
        }
        let members: usize = conn.scard(store.index_key(&ctx)).await.unwrap();
        assert_eq!(
            members, 24,
            "lapsed members were pruned by TTL writes alone"
        );
    }

    #[test]
    fn scopes_cannot_address_each_other() {
        let base = "kv:app:";
        let pairs = [
            (ctx("a:b", "c"), ctx("a", "b:c")),
            (ctx("a#b", "c"), ctx("a", "b#c")),
            (ctx("a*", "c"), ctx("a", "*c")),
        ];
        for (first, second) in pairs {
            assert_ne!(scope_prefix(base, &first), scope_prefix(base, &second));
        }
    }

    #[test]
    fn index_members_decode_and_filter_to_the_literal_prefix() {
        let members: Vec<String> = ["a%25b", "a%2Ab", "Ab", "b", "a%zz"]
            .iter()
            .map(|member| member.to_string())
            .collect();
        let keys = |prefix: &str| -> Vec<String> {
            let mut keys: Vec<String> = members_with_prefix(members.clone(), prefix)
                .into_iter()
                .map(|(key, _)| key)
                .collect();
            keys.sort();
            keys
        };
        assert_eq!(keys("a"), ["a%b", "a*b"]);
        assert_eq!(keys("A"), ["Ab"]);
        assert_eq!(keys("").len(), 4, "the malformed member is ignored");
    }

    /// The mapping itself runs against a server in `redis_conforms` (overflow and non-counter
    /// values must be `SerializationError`); this pins the codes the script raises.
    #[test]
    fn increment_script_raises_the_codes_the_mapping_expects() {
        assert!(INCREMENT.contains(&format!("'{CODE_NOT_A_COUNTER} ")));
        assert!(INCREMENT.contains(&format!("'{CODE_OVERFLOW} ")));
    }
}
