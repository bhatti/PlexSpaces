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

//! In-memory lock manager for single-node deployments and tests.
//!
//! ## Design
//! - One `Mutex<HashMap>` keyed by `(tenant_id, namespace, lock_key)`; every operation
//!   checks and updates inside a single critical section, so each is atomic.
//! - No persistence: locks are lost on restart. Entries stay until deleted with
//!   `release_lock(delete_lock = true)`.

use crate::locks::error::require_tenant;
use crate::locks::{
    AcquireLockOptions, Lock, LockError, LockManager, LockResult, ReleaseLockOptions,
    RenewLockOptions,
};
use async_trait::async_trait;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::prost_types::Timestamp;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::Mutex;
use tracing::instrument;
use ulid::Ulid;

type LockKey = (String, String, String);

/// In-memory lock entry
#[derive(Clone)]
struct LockEntry {
    holder_id: String,
    version: String,
    expires_at: SystemTime,
    lease_duration_secs: u32,
    last_heartbeat: SystemTime,
    locked: bool,
    metadata: HashMap<String, String>,
}

impl LockEntry {
    fn is_live(&self, now: SystemTime) -> bool {
        self.locked && self.expires_at > now
    }

    fn to_proto(&self, lock_key: &str) -> Lock {
        Lock {
            lock_key: lock_key.to_string(),
            holder_id: self.holder_id.clone(),
            version: self.version.clone(),
            expires_at: Some(Timestamp::from(self.expires_at)),
            lease_duration_secs: self.lease_duration_secs,
            last_heartbeat: Some(Timestamp::from(self.last_heartbeat)),
            metadata: self.metadata.clone(),
            locked: self.locked,
        }
    }
}

/// In-memory lock manager: fast, single-node lock coordination without database overhead.
#[derive(Clone)]
pub struct MemoryLockManager {
    locks: Arc<Mutex<HashMap<LockKey, LockEntry>>>,
}

impl MemoryLockManager {
    /// Create a new in-memory lock manager.
    pub fn new() -> Self {
        Self {
            locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn key(ctx: &RequestContext, lock_key: &str) -> LockKey {
        (
            ctx.tenant_id().to_string(),
            ctx.namespace().to_string(),
            lock_key.to_string(),
        )
    }
}

#[async_trait]
impl LockManager for MemoryLockManager {
    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn try_acquire_lock(
        &self,
        ctx: &RequestContext,
        options: AcquireLockOptions,
    ) -> LockResult<Lock> {
        require_tenant(ctx)?;
        let key = Self::key(ctx, &options.lock_key);
        let now = SystemTime::now();
        let mut locks = self.locks.lock().await;

        if let Some(entry) = locks.get(&key).filter(|e| e.is_live(now)) {
            return if entry.holder_id == options.holder_id {
                Ok(entry.to_proto(&options.lock_key))
            } else {
                Err(LockError::LockAlreadyHeld(entry.holder_id.clone()))
            };
        }

        let entry = LockEntry {
            holder_id: options.holder_id,
            version: Ulid::new().to_string(),
            expires_at: now + Duration::from_secs(u64::from(options.lease_duration_secs)),
            lease_duration_secs: options.lease_duration_secs,
            last_heartbeat: now,
            locked: true,
            metadata: options.metadata,
        };
        let lock = entry.to_proto(&options.lock_key);
        locks.insert(key, entry);
        Ok(lock)
    }

    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn renew_lock(
        &self,
        ctx: &RequestContext,
        options: RenewLockOptions,
    ) -> LockResult<Lock> {
        require_tenant(ctx)?;
        let now = SystemTime::now();
        let mut locks = self.locks.lock().await;
        let entry = locks
            .get_mut(&Self::key(ctx, &options.lock_key))
            .ok_or_else(|| LockError::LockNotFound(options.lock_key.clone()))?;

        if entry.holder_id != options.holder_id {
            return Err(LockError::InvalidHolderId(entry.holder_id.clone()));
        }
        if !entry.is_live(now) {
            return Err(LockError::LockExpired(options.lock_key));
        }

        entry.version = Ulid::new().to_string();
        entry.expires_at = now + Duration::from_secs(u64::from(options.lease_duration_secs));
        entry.lease_duration_secs = options.lease_duration_secs;
        entry.last_heartbeat = now;
        if !options.metadata.is_empty() {
            entry.metadata = options.metadata;
        }
        Ok(entry.to_proto(&options.lock_key))
    }

    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, version = %options.version, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn release_lock(
        &self,
        ctx: &RequestContext,
        options: ReleaseLockOptions,
    ) -> LockResult<()> {
        require_tenant(ctx)?;
        let key = Self::key(ctx, &options.lock_key);
        let mut locks = self.locks.lock().await;
        let entry = locks
            .get_mut(&key)
            .ok_or_else(|| LockError::LockNotFound(options.lock_key.clone()))?;

        if entry.holder_id != options.holder_id {
            return Err(LockError::InvalidHolderId(entry.holder_id.clone()));
        }
        if entry.version != options.version {
            return Err(LockError::VersionMismatch {
                expected: entry.version.clone(),
                actual: options.version,
            });
        }

        if options.delete_lock {
            locks.remove(&key);
        } else {
            entry.locked = false;
        }
        Ok(())
    }

    #[instrument(skip(self, ctx), fields(lock_key = %lock_key, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn get_lock(&self, ctx: &RequestContext, lock_key: &str) -> LockResult<Option<Lock>> {
        require_tenant(ctx)?;
        let locks = self.locks.lock().await;
        Ok(locks
            .get(&Self::key(ctx, lock_key))
            .map(|entry| entry.to_proto(lock_key)))
    }
}

impl Default for MemoryLockManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::*;

    #[tokio::test]
    async fn memory_conforms() {
        crate::locks::conformance::all(Arc::new(MemoryLockManager::new())).await;
    }
}
