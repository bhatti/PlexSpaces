// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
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

//! Lock manager trait for distributed lock/lease coordination.

use crate::locks::{
    AcquireLockOptions, Lock, LockError, LockResult, ReleaseLockOptions, RenewLockOptions,
};
use async_trait::async_trait;
use plexspaces_common::RequestContext;
use std::time::Duration;

/// Trait for distributed lock/lease management.
///
/// ## Purpose
/// Atomic acquire, renew and release of leased locks, scoped by the context's tenant and
/// namespace. Backends live next to this trait (`memory`, `sql`, `redis`, `ddb`) and share one
/// conformance suite, so they behave the same.
///
/// ## Example
/// ```rust,no_run
/// use plexspaces_common::{RequestContext, RequestContextExt};
/// use plexspaces_keyvalue::locks::{AcquireLockOptions, LockManager, MemoryLockManager};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
/// let manager = MemoryLockManager::new();
/// let lock = manager
///     .try_acquire_lock(&ctx, AcquireLockOptions {
///         lock_key: "leader".into(),
///         holder_id: "node-1".into(),
///         lease_duration_secs: 30,
///         ..Default::default()
///     })
///     .await?;
/// assert!(lock.locked);
/// # Ok(())
/// # }
/// ```
#[async_trait]
pub trait LockManager: Send + Sync {
    /// Make one atomic attempt to acquire a lock, without waiting.
    ///
    /// ## Behavior
    /// - If lock doesn't exist: Create lock with new version
    /// - If lock exists and expired: Acquire lock with new version
    /// - If lock exists and not expired: Return error if held by different holder
    /// - If lock exists and held by same holder: Return existing lock
    ///
    /// ## Returns
    /// - `Ok(Lock)`: Lock acquired successfully
    /// - `Err(LockError::LockAlreadyHeld(holder))`: Lock held by a different holder
    /// - `Err(LockError::BackendError)`: Backend error
    async fn try_acquire_lock(
        &self,
        ctx: &RequestContext,
        options: AcquireLockOptions,
    ) -> LockResult<Lock>;

    /// Acquire a lock, waiting while another holder has it.
    ///
    /// Retries [`try_acquire_lock`](Self::try_acquire_lock) every `refresh_period_ms` (100 ms when
    /// zero) for up to `additional_wait_time_ms`. With no wait time this is a single attempt.
    /// Only `LockAlreadyHeld` is retried; every other outcome is returned immediately.
    async fn acquire_lock(
        &self,
        ctx: &RequestContext,
        options: AcquireLockOptions,
    ) -> LockResult<Lock> {
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(u64::from(options.additional_wait_time_ms));
        let interval = Duration::from_millis(match options.refresh_period_ms {
            0 => 100,
            ms => u64::from(ms),
        });
        loop {
            match self.try_acquire_lock(ctx, options.clone()).await {
                Err(LockError::LockAlreadyHeld(_)) if tokio::time::Instant::now() < deadline => {
                    let remaining = deadline - tokio::time::Instant::now();
                    tokio::time::sleep(interval.min(remaining)).await;
                }
                outcome => return outcome,
            }
        }
    }

    /// Renew a lock (heartbeat mechanism).
    ///
    /// ## Behavior
    /// - The holder must own a live lock; `options.version` is not checked, so a stale
    ///   version from another task of the same holder still extends the lease
    /// - Updates expiration and last_heartbeat, and issues a new version
    /// - Replaces metadata only when `options.metadata` is non-empty
    ///
    /// ## Returns
    /// - `Ok(Lock)`: Lock renewed successfully
    /// - `Err(LockError::LockNotFound)`: Lock doesn't exist
    /// - `Err(LockError::InvalidHolderId)`: Another holder owns the lock
    /// - `Err(LockError::LockExpired)`: Lock expired or was released
    async fn renew_lock(&self, ctx: &RequestContext, options: RenewLockOptions)
        -> LockResult<Lock>;

    /// Release a lock (atomic operation).
    ///
    /// ## Behavior
    /// - Validates version matches current lock version
    /// - If `delete_lock = true`: Removes lock entry completely
    /// - If `delete_lock = false`: Sets `locked = false` but keeps entry (for audit)
    ///
    /// ## Returns
    /// - `Ok(())`: Lock released successfully
    /// - `Err(LockError::VersionMismatch)`: Version doesn't match (optimistic locking failure)
    /// - `Err(LockError::LockNotFound)`: Lock doesn't exist
    async fn release_lock(
        &self,
        ctx: &RequestContext,
        options: ReleaseLockOptions,
    ) -> LockResult<()>;

    /// Get current lock state (non-blocking).
    ///
    /// ## Returns
    /// - `Ok(Some(Lock))`: Lock exists
    /// - `Ok(None)`: Lock doesn't exist
    /// - `Err(LockError::BackendError)`: Backend error
    async fn get_lock(&self, ctx: &RequestContext, lock_key: &str) -> LockResult<Option<Lock>>;
}
