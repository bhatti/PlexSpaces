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

//! Auto-scaling pool of worker actors with checkout/checkin, plus durable background tasks.
//!
//! [`ElasticPool`] spawns workers as real actors through the node's `ActorFactory`, in the
//! pool's tenant and namespace, and keeps its own FIFO checkout queue. It uses no supervisor
//! or channel, so a crashed worker is not noticed until its next use fails and the holder
//! checks it in as unhealthy. [`PoolRegistry`] holds named pools and implements
//! `ElasticPoolService`, which the WASM host and the Rust SDK call.
//!
//! ## Scaling rules
//! - `load = min(1.0, (busy + waiting) / total)`, a `0.0..=1.0` ratio (not a percentage), the
//!   same unit as both thresholds.
//! - Load above `scaling_threshold` (default 0.8, strict) adds workers up to `max_size`; load
//!   below `scale_down_threshold` (default 0.3, strict) removes idle workers down to `min_size`.
//! - `ScalingPolicy.cooldown` (default 30s) blocks a repeat in the same direction, which stops
//!   oscillation. `scaling_check_interval` (default 10s) is clamped to at least
//!   [`MIN_SCALING_INTERVAL`]. Durations are seconds plus nanos; negatives are `InvalidConfig`.
//!   A `max_scale_step` of 0 means the default of 10.
//! - [`ElasticPool`] is a cheap clonable handle; the auto-scaler stops when the last handle is
//!   dropped or [`ElasticPool::delete`] is awaited.
//!
//! ## Example
//! ```rust,no_run
//! # use plexspaces_elastic_pool::*;
//! # use plexspaces_proto::pool::v1::PoolConfig;
//! # async fn example(host: WorkerHost) -> Result<(), PoolServiceError> {
//! let config = PoolConfig {
//!     name: "db-pool".to_string(),
//!     min_size: 2,
//!     max_size: 10,
//!     initial_size: 5,
//!     ..Default::default()
//! };
//! let pool = ElasticPool::new(config, host).await?;
//! let handle = pool.checkout(std::time::Duration::from_secs(5)).await?;
//! // ... use the worker ...
//! pool.checkin(handle, true).await?;
//! pool.drain(std::time::Duration::from_secs(30)).await?;
//! pool.delete(false).await?;
//! # Ok(())
//! # }
//! ```
//!
//! Limits: scaling strategies are the built-in ones only, and workers are handed out
//! round-robin with no affinity. `StreamMetrics` is served by `PoolService` in
//! `plexspaces-services`. See `docs/detailed-design.md`.

#![warn(missing_docs)]
#![warn(clippy::all)]

mod elastic_pool;
mod pool_registry;
mod tasks;
#[cfg(test)]
mod test_support;

pub use elastic_pool::*;
pub use plexspaces_service_traits::PoolServiceError;
pub use pool_registry::{PoolQuota, PoolRegistry, DEFAULT_MAX_POOLS, DEFAULT_MAX_WORKERS};
pub use tasks::{TaskService, TaskServiceDeps, TASK_CHANNEL_PREFIX};
