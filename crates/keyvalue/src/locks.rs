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

//! # Distributed Locks
//!
//! ## Purpose
//! Lease-based distributed locks, scoped by the `RequestContext` tenant and namespace. Used by the
//! background scheduler (one active scheduler), timer facets, the lock facet and the WASM host.
//!
//! ## Design Decisions
//! - **Atomic operations**: each backend makes acquire, renew and release a single atomic step
//!   (one conditional statement, Lua script, conditional write or critical section), so
//!   concurrent holders cannot both win.
//! - **Leases**: a lock expires `lease_duration_secs` after the last acquire or renew; the
//!   holder renews as a heartbeat. A new holder may take an expired lock.
//! - **Holder-based fencing**: renew needs the holder and a live lock; release also needs the
//!   current `version`. Every acquire or renew issues a new version.
//! - **Waiting**: [`LockManager::try_acquire_lock`] makes one attempt; the provided
//!   [`LockManager::acquire_lock`] retries per `additional_wait_time_ms` / `refresh_period_ms`.
//!
//! ## Backend Support
//!
//! - **In-memory**: [`MemoryLockManager`], single node, not persistent
//! - **SQLite / PostgreSQL**: `sql::SqlLockManager` (feature: `sql-backend`)
//! - **Redis**: `redis::RedisLockManager`, server-side TTL (feature: `redis-backend`)
//! - **DynamoDB**: `ddb::DynamoDBLockManager` (feature: `ddb-backend`)
//!
//! ## Examples
//!
//! ### Basic Usage with SQLite :memory:
//! ```rust,no_run
//! use plexspaces_common::{RequestContext, RequestContextExt};
//! use plexspaces_keyvalue::locks::{LockManager, sql::SqlLockManager, AcquireLockOptions, RenewLockOptions, ReleaseLockOptions};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let ctx = RequestContext::new_without_auth("tenant".to_string(), "namespace".to_string());
//! let manager = SqlLockManager::new_sqlite("sqlite::memory:").await?;
//!
//! // Acquire lock
//! let lock = manager.acquire_lock(&ctx, AcquireLockOptions {
//!     lock_key: "scheduler:background:lease".to_string(),
//!     holder_id: "node-1".to_string(),
//!     lease_duration_secs: 30,
//!     additional_wait_time_ms: 0,
//!     refresh_period_ms: 100,
//!     metadata: Default::default(),
//! }).await?;
//!
//! // Renew lock (heartbeat)
//! let renewed = manager.renew_lock(&ctx, RenewLockOptions {
//!     lock_key: "scheduler:background:lease".to_string(),
//!     holder_id: "node-1".to_string(),
//!     version: lock.version.clone(),
//!     lease_duration_secs: 30,
//!     metadata: Default::default(),
//! }).await?;
//!
//! // Release lock
//! manager.release_lock(&ctx, ReleaseLockOptions {
//!     lock_key: "scheduler:background:lease".to_string(),
//!     holder_id: "node-1".to_string(),
//!     version: renewed.version,
//!     delete_lock: false,
//! }).await?;
//! # Ok(())
//! # }
//! ```

pub mod error;
pub mod factory;
pub mod manager;

#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend"
))]
mod codec;

pub mod memory;

#[cfg(test)]
mod conformance;

#[cfg(feature = "sql-backend")]
pub mod sql;

#[cfg(feature = "redis-backend")]
pub mod redis;

#[cfg(feature = "ddb-backend")]
pub mod ddb;

pub use error::{LockError, LockResult};
pub use factory::create_lock_manager_from_runtime;
pub use manager::LockManager;
pub use memory::MemoryLockManager;

// Option and lock messages are proto types (proto/plexspaces/prv/locks/locks.proto)
pub use plexspaces_proto::locks::prv::{
    AcquireLockOptions, Lock, ReleaseLockOptions, RenewLockOptions,
};
