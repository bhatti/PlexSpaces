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

//! Redis distributed lock manager.
//!
//! ## Purpose
//! Cross-node locks with native key expiry. Each lock is a Redis hash; one Lua script per
//! operation makes every state change atomic.
//!
//! ## Layout
//! Key `lock:{tenant}:{namespace}:{lock_key}`, each part percent-encoded so a tenant, namespace
//! or key containing `:` can never address another tenant's lock. The hash holds `holder_id`,
//! `version`, `expires_at`, `lease_duration_secs`, `last_heartbeat` and `metadata` (JSON). The key
//! expires with the lease, so an expired lock simply disappears.
//!
//! ## Differences from the SQL managers
//! - Once the key's TTL passes, an expired lock is indistinguishable from one that never
//!   existed, so renewing it then reports `LockNotFound` where SQL reports `LockExpired`.
//! - Releasing always deletes the key (there is no row to keep with `locked = false`).

use crate::locks::error::require_tenant;
use crate::locks::codec::{decode_metadata, encode_metadata, timestamp};
use crate::locks::{
    AcquireLockOptions, Lock, LockError, LockManager, LockResult, ReleaseLockOptions,
    RenewLockOptions,
};
use async_trait::async_trait;
use chrono::Utc;
use plexspaces_common::{key_segment, RequestContext, RequestContextExt};
use redis::{aio::ConnectionManager, Script};
use ulid::Ulid;

/// Hash fields returned by every script, in this order.
const FIELDS: [&str; 6] = [
    "holder_id",
    "version",
    "expires_at",
    "lease_duration_secs",
    "last_heartbeat",
    "metadata",
];

/// Takes the lock when it is absent or its lease has lapsed; a live lock of the same holder is
/// returned unchanged. Reply: `{'OK', fields…}` or `{'HELD', holder}`.
const ACQUIRE: &str = r#"
local holder = redis.call('HGET', KEYS[1], 'holder_id')
if holder and tonumber(redis.call('HGET', KEYS[1], 'expires_at')) > tonumber(ARGV[5]) then
  if holder ~= ARGV[1] then return {'HELD', holder} end
else
  redis.call('HSET', KEYS[1], 'holder_id', ARGV[1], 'version', ARGV[2], 'expires_at', ARGV[3],
             'lease_duration_secs', ARGV[4], 'last_heartbeat', ARGV[5], 'metadata', ARGV[6])
  redis.call('PEXPIRE', KEYS[1], ARGV[7])
end
return {'OK', unpack(redis.call('HMGET', KEYS[1], unpack(ARGV, 8)))}
"#;

/// Extends a live lock for its holder. Reply: `{'OK', fields…}`, `{'NOTFOUND'}`,
/// `{'EXPIRED'}` or `{'HOLDER', holder}`.
const RENEW: &str = r#"
local holder = redis.call('HGET', KEYS[1], 'holder_id')
if not holder then return {'NOTFOUND'} end
if holder ~= ARGV[1] then return {'HOLDER', holder} end
if tonumber(redis.call('HGET', KEYS[1], 'expires_at')) <= tonumber(ARGV[5]) then return {'EXPIRED'} end
redis.call('HSET', KEYS[1], 'version', ARGV[2], 'expires_at', ARGV[3],
           'lease_duration_secs', ARGV[4], 'last_heartbeat', ARGV[5])
if ARGV[6] ~= '' then redis.call('HSET', KEYS[1], 'metadata', ARGV[6]) end
redis.call('PEXPIRE', KEYS[1], ARGV[7])
return {'OK', unpack(redis.call('HMGET', KEYS[1], unpack(ARGV, 8)))}
"#;

/// Deletes the lock for its holder at the expected version. Reply: `{'OK'}`, `{'NOTFOUND'}`,
/// `{'HOLDER', holder}` or `{'VERSION', current}`.
const RELEASE: &str = r#"
local holder = redis.call('HGET', KEYS[1], 'holder_id')
if not holder then return {'NOTFOUND'} end
if holder ~= ARGV[1] then return {'HOLDER', holder} end
local version = redis.call('HGET', KEYS[1], 'version')
if version ~= ARGV[2] then return {'VERSION', version} end
redis.call('DEL', KEYS[1])
return {'OK'}
"#;

fn redis_key(ctx: &RequestContext, lock_key: &str) -> String {
    format!(
        "lock:{}:{}:{}",
        key_segment(ctx.tenant_id()),
        key_segment(ctx.namespace()),
        key_segment(lock_key)
    )
}

/// Redis lock manager.
#[derive(Clone)]
pub struct RedisLockManager {
    conn: ConnectionManager,
    acquire: Script,
    renew: Script,
    release: Script,
}

impl RedisLockManager {
    /// Connects to Redis at `redis_url`, e.g. `redis://127.0.0.1/` or `redis+tls://host:6379/`.
    pub async fn new(redis_url: &str) -> LockResult<Self> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| LockError::BackendError(format!("failed to create redis client: {e}")))?;
        let conn = client
            .get_connection_manager()
            .await
            .map_err(|e| LockError::BackendError(format!("failed to connect redis: {e}")))?;
        tracing::info!(backend = "Redis", "Locks storage initialized");
        Ok(Self {
            conn,
            acquire: Script::new(ACQUIRE),
            renew: Script::new(RENEW),
            release: Script::new(RELEASE),
        })
    }

    /// Runs `script` against `key`, passing `args`, and returns its reply.
    async fn run(
        &self,
        script: &Script,
        key: &str,
        args: &[String],
    ) -> LockResult<Vec<Option<String>>> {
        let mut call = script.prepare_invoke();
        call.key(key);
        for arg in args {
            call.arg(arg);
        }
        for field in FIELDS {
            call.arg(field);
        }
        let mut conn = self.conn.clone();
        call.invoke_async(&mut conn)
            .await
            .map_err(|e| LockError::BackendError(format!("redis script: {e}")))
    }
}

/// A script reply decoded into a lock or the error it signals.
fn lock_from_reply(reply: Vec<Option<String>>, lock_key: &str) -> LockResult<Lock> {
    let status = reply.first().cloned().flatten().unwrap_or_default();
    let text = |i: usize| reply.get(i).cloned().flatten().unwrap_or_default();
    match status.as_str() {
        "OK" if reply.len() == 1 + FIELDS.len() => {
            let secs = |s: String| s.parse::<i64>().unwrap_or_default();
            let metadata = decode_metadata(Some(&text(6)))?;
            Ok(Lock {
                lock_key: lock_key.to_string(),
                holder_id: text(1),
                version: text(2),
                expires_at: Some(timestamp(secs(text(3)))),
                lease_duration_secs: u32::try_from(secs(text(4))).unwrap_or_default(),
                last_heartbeat: Some(timestamp(secs(text(5)))),
                metadata,
                locked: true,
            })
        }
        "HELD" => Err(LockError::LockAlreadyHeld(text(1))),
        "HOLDER" => Err(LockError::InvalidHolderId(text(1))),
        "NOTFOUND" => Err(LockError::LockNotFound(lock_key.to_string())),
        "EXPIRED" => Err(LockError::LockExpired(lock_key.to_string())),
        other => Err(LockError::BackendError(format!(
            "unexpected lock script reply: {other}"
        ))),
    }
}

/// Script arguments shared by acquire and renew:
/// `holder, version, expires_at, lease_secs, now, metadata, ttl_ms`.
fn lease_args(holder: &str, lease_secs: u32, metadata: String) -> Vec<String> {
    let now = Utc::now().timestamp();
    vec![
        holder.to_string(),
        Ulid::new().to_string(),
        (now + i64::from(lease_secs)).to_string(),
        lease_secs.to_string(),
        now.to_string(),
        metadata,
        // A zero lease must still leave the key long enough to return it: PEXPIRE 0 deletes.
        (u64::from(lease_secs) * 1000).max(1).to_string(),
    ]
}

#[async_trait]
impl LockManager for RedisLockManager {
    #[tracing::instrument(skip(self, ctx, options), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
        lock_key = %options.lock_key,
        holder_id = %options.holder_id,
    ))]
    async fn try_acquire_lock(
        &self,
        ctx: &RequestContext,
        options: AcquireLockOptions,
    ) -> LockResult<Lock> {
        require_tenant(ctx)?;
        let args = lease_args(
            &options.holder_id,
            options.lease_duration_secs,
            encode_metadata(&options.metadata)?.unwrap_or_default(),
        );
        let reply = self
            .run(&self.acquire, &redis_key(ctx, &options.lock_key), &args)
            .await?;
        lock_from_reply(reply, &options.lock_key)
    }

    #[tracing::instrument(skip(self, ctx, options), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
        lock_key = %options.lock_key,
        holder_id = %options.holder_id,
    ))]
    async fn renew_lock(
        &self,
        ctx: &RequestContext,
        options: RenewLockOptions,
    ) -> LockResult<Lock> {
        require_tenant(ctx)?;
        let args = lease_args(
            &options.holder_id,
            options.lease_duration_secs,
            encode_metadata(&options.metadata)?.unwrap_or_default(),
        );
        let reply = self
            .run(&self.renew, &redis_key(ctx, &options.lock_key), &args)
            .await?;
        lock_from_reply(reply, &options.lock_key)
    }

    #[tracing::instrument(skip(self, ctx, options), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
        lock_key = %options.lock_key,
        holder_id = %options.holder_id,
    ))]
    async fn release_lock(
        &self,
        ctx: &RequestContext,
        options: ReleaseLockOptions,
    ) -> LockResult<()> {
        require_tenant(ctx)?;
        let args = [options.holder_id.clone(), options.version.clone()];
        let reply = self
            .run(&self.release, &redis_key(ctx, &options.lock_key), &args)
            .await?;
        match reply.first().cloned().flatten().as_deref() {
            Some("OK") => Ok(()),
            Some("VERSION") => Err(LockError::VersionMismatch {
                expected: reply.get(1).cloned().flatten().unwrap_or_default(),
                actual: options.version,
            }),
            _ => lock_from_reply(reply, &options.lock_key).map(|_| ()),
        }
    }

    #[tracing::instrument(skip(self, ctx), fields(
        tenant_id = %ctx.tenant_id(),
        namespace = %ctx.namespace(),
        lock_key = %lock_key,
    ))]
    async fn get_lock(&self, ctx: &RequestContext, lock_key: &str) -> LockResult<Option<Lock>> {
        require_tenant(ctx)?;
        let mut hmget = redis::cmd("HMGET");
        hmget.arg(redis_key(ctx, lock_key));
        for field in FIELDS {
            hmget.arg(field);
        }
        let mut conn = self.conn.clone();
        let values: Vec<Option<String>> = hmget
            .query_async(&mut conn)
            .await
            .map_err(|e| LockError::BackendError(format!("redis HMGET: {e}")))?;
        if values.first().cloned().flatten().is_none() {
            return Ok(None);
        }
        let mut reply = vec![Some("OK".to_string())];
        reply.extend(values);
        lock_from_reply(reply, lock_key).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a server, e.g. `PLEXSPACES_TEST_REDIS_URL=redis://localhost:6379`.
    #[tokio::test]
    #[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
    async fn redis_conforms() {
        let url = std::env::var("PLEXSPACES_TEST_REDIS_URL")
            .expect("PLEXSPACES_TEST_REDIS_URL must be set");
        let manager = RedisLockManager::new(&url).await.unwrap();
        crate::locks::conformance::all(std::sync::Arc::new(manager)).await;
    }

    #[test]
    fn keys_cannot_address_another_tenants_lock() {
        let a = RequestContext::new_without_auth("a#b".into(), "c".into());
        let b = RequestContext::new_without_auth("a".into(), "b#c".into());
        let c = RequestContext::new_without_auth("a:b".into(), "c".into());
        let d = RequestContext::new_without_auth("a".into(), "b:c".into());
        assert_ne!(redis_key(&a, "k"), redis_key(&b, "k"));
        assert_ne!(redis_key(&c, "k"), redis_key(&d, "k"));
    }
}
