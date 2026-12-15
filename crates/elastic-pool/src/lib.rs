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

//! # PlexSpaces Elastic Pool
//!
//! ## Purpose
//! Provides auto-scaling worker pools for microservices, inspired by Erlang poolboy
//! and database connection pools. Combines actors with dynamic scaling based on load.
//!
//! ## Architecture Context
//! ElasticPool spawns its workers as real actors through the node's `ActorFactory` (in the
//! pool's tenant and namespace) and keeps its own checkout queue; it does not use a supervisor
//! or a channel, and a worker that crashes is not detected (it fails on its next use and the
//! holder checks it in as unhealthy).
//! - **Auto-scaler**: Monitors load and adjusts pool size dynamically
//!
//! ### Components
//! - **Auto-scaler** (background task): scales up above `scaling_threshold` (default 0.8),
//!   down below `scale_down_threshold` (default 0.3), within `min_size..=max_size` and the
//!   cooldown.
//! - **Workers**: actors spawned and stopped through the node's `ActorFactory`; each is
//!   either available or checked out under a checkout id.
//! - **Checkout queue**: waiters queue FIFO when every worker is busy, bounded, each with its
//!   own timeout.
//!
//! ## Key Components
//! - [`ElasticPool`]: Main pool structure managing workers and auto-scaling
//! - [`PoolMetrics`]: Real-time metrics for monitoring and scaling decisions
//! - [`PoolConfig`]: Configuration for pool behavior and scaling policies
//! - [`ActorHandle`]: Handle for checked-out workers (returned to caller)
//!
//! ## Dependencies
//! - [`plexspaces_proto`]: `PoolConfig`, `PoolMetrics` and related messages
//! - [`plexspaces_service_traits`]: the `ElasticPoolService` trait that `PoolRegistry` implements
//! - [`tokio`]: async runtime for the auto-scaler task
//!
//! ## Dependents
//! `PoolRegistry` implements `ElasticPoolService`, the interface the WASM host's pool functions
//! and the Rust SDK use. The node builds one from `runtime.pools` and registers it on the
//! service locator.
//!
//! ## Examples
//!
//! ### Basic Usage (Database Connection Pool)
//! ```rust,no_run
//! # use plexspaces_elastic_pool::*;
//! # use plexspaces_proto::pool::v1::{PoolConfig, ScalingPolicy};
//! # async fn example(host: WorkerHost) -> Result<(), PoolServiceError> {
//! // Configure pool for database connections
//! let config = PoolConfig {
//!     name: "db-pool".to_string(),
//!     min_size: 2,           // Always keep 2 connections
//!     max_size: 10,          // Never exceed 10 connections
//!     initial_size: 5,       // Start with 5 connections
//!     scaling_threshold: 0.8, // Scale up when 80% busy
//!     scale_down_threshold: 0.3, // Scale down when < 30% busy
//!     ..Default::default()
//! };
//!
//! // Create pool
//! let pool = ElasticPool::new(config, host).await?;
//!
//! // Checkout a worker (blocks if all busy, respects timeout)
//! let handle = pool.checkout(std::time::Duration::from_secs(5)).await?;
//!
//! // Use the worker
//! // ... perform database operations ...
//!
//! // Checkin when done
//! pool.checkin(handle, true).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ### Auto-Scaling Behavior
//! ```rust,no_run
//! # use plexspaces_elastic_pool::*;
//! # use plexspaces_proto::pool::v1::{PoolConfig, ScalingPolicy};
//! # use plexspaces_proto::pool::v1::scaling_policy::Strategy;
//! # async fn example(host: WorkerHost) -> Result<(), PoolServiceError> {
//! // Configure aggressive scaling
//! let config = PoolConfig {
//!     name: "auto-scale-pool".to_string(),
//!     min_size: 5,
//!     max_size: 50,
//!     initial_size: 10,
//!     scaling_policy: Some(ScalingPolicy {
//!         strategy: Strategy::StrategyPercentage as i32, // Scale by percentage
//!         scale_factor: 0.5,          // Add/remove 50% of current size
//!         cooldown: Some(prost_types::Duration { seconds: 30, nanos: 0 }),
//!         min_scale_step: 2,          // Add/remove at least 2 workers
//!         max_scale_step: 10,         // Add/remove at most 10 workers
//!     }),
//!     scaling_check_interval: Some(prost_types::Duration { seconds: 10, nanos: 0 }),
//!     ..Default::default()
//! };
//!
//! let pool = ElasticPool::new(config, host).await?;
//!
//! // Pool auto-scales based on load:
//! // - High load (> 80%): Adds 50% more workers (up to max_scale_step=10)
//! // - Low load (< 30%): Removes 50% of workers (down to min_size)
//! // - Cooldown prevents thrashing (waits 30s after scaling)
//! # Ok(())
//! # }
//! ```
//!
//! ### Monitoring Pool Metrics
//! ```rust,no_run
//! # use plexspaces_elastic_pool::*;
//! # async fn example(host: WorkerHost) -> Result<(), PoolServiceError> {
//! # let pool = ElasticPool::new(Default::default(), host).await?;
//! // Get current pool statistics
//! let metrics = pool.get_metrics().await?;
//!
//! println!("Total workers: {}", metrics.total_actors);
//! println!("Busy workers: {}", metrics.busy_actors);
//! println!("Available workers: {}", metrics.available_actors);
//! println!("Current load: {:.2}%", metrics.current_load * 100.0);
//! println!("Avg checkout latency: {}μs", metrics.avg_checkout_latency);
//! println!("Waiting requests: {}", metrics.waiting_requests);
//! # Ok(())
//! # }
//! ```
//!
//! ### Manual Scaling (Override Auto-Scaler)
//! ```rust,no_run
//! # use plexspaces_elastic_pool::*;
//! # async fn example(host: WorkerHost) -> Result<(), PoolServiceError> {
//! # let pool = ElasticPool::new(Default::default(), host).await?;
//! // Pause auto-scaling
//! pool.pause_scaling().await?;
//!
//! // Manually scale to exact size
//! pool.scale_to(20).await?;
//!
//! // Or scale relatively (add/remove workers)
//! pool.scale_by(5).await?;  // Add 5 workers
//! pool.scale_by(-3).await?; // Remove 3 workers
//!
//! // Resume auto-scaling
//! pool.resume_scaling().await?;
//! # Ok(())
//! # }
//! ```
//!
//! ### Graceful Shutdown
//! ```rust,no_run
//! # use plexspaces_elastic_pool::*;
//! # async fn example(host: WorkerHost) -> Result<(), PoolServiceError> {
//! # let pool = ElasticPool::new(Default::default(), host).await?;
//! // Drain pool (stop accepting new checkouts, wait for in-flight to finish)
//! pool.drain(std::time::Duration::from_secs(30)).await?;
//!
//! // Delete pool (stop all workers)
//! pool.delete(false).await?; // Wait for workers to finish
//! # Ok(())
//! # }
//! ```
//!
//! ## Design Principles
//!
//! ### Proto-First
//! All types come from `pool.proto` (PoolConfig, PoolMetrics, ScalingPolicy).
//! This ensures type safety, versioning, and language-agnostic interoperability.
//!
//! ### Inspired by Erlang poolboy
//! - Min/max pool sizes
//! - Overflow workers (temporary above min_size)
//! - Checkout timeout with fair queueing
//! - Health checks and worker replacement
//!
//! ### Auto-Scaling Strategies
//! - **Incremental**: Add/remove 1 worker at a time (conservative)
//! - **Percentage**: Add/remove X% of current size (balanced)
//! - **Exponential**: Double/halve pool size (aggressive)
//! - **Custom**: User-defined scaling function (advanced)
//!
//! ### Load Calculation
//! ```text
//! load = min(1.0, (busy_workers + waiting_requests) / total_workers)
//! ```
//! `PoolMetrics.current_load` and both thresholds use this unitless `0.0..=1.0` ratio
//! (not a percentage).
//! - load > `scaling_threshold` (default 0.8, strict) → Scale up, never above `max_size`
//! - load < `scale_down_threshold` (default 0.3, strict) → Scale down, never below `min_size`
//!
//! ### Cooldown Mechanism
//! After a scaling event, no further event in the same direction happens until
//! `ScalingPolicy.cooldown` (default 30s) has elapsed. This prevents rapid oscillation.
//! `scaling_check_interval` (default 10s) and `cooldown` are protobuf durations converted
//! with seconds and nanos; negative values are rejected with `InvalidConfig` and the
//! interval is clamped to at least [`MIN_SCALING_INTERVAL`]. A `max_scale_step` of 0 means
//! the default step limit of 10.
//!
//! ### Lifecycle
//! [`ElasticPool`] is a cheap clonable handle. The auto-scaler task stops when the last
//! handle is dropped or when [`ElasticPool::delete`] is awaited, never earlier.
//!
//! ## Testing
//! ```bash
//! # Run tests
//! cargo test -p plexspaces-elastic-pool
//!
//! # Check coverage
//! cargo tarpaulin -p plexspaces-elastic-pool
//! ```
//!
//! ## Performance Characteristics
//! - **Checkout latency**: < 1ms when workers available, up to timeout when exhausted
//! - **Scaling latency**: < 100ms to spawn new workers
//! - **Throughput**: > 10K checkouts/sec (with available workers)
//! - **Memory**: ~1KB per idle worker, ~10KB per active worker
//! - **Scaling decisions**: Every 10s (configurable via scaling_check_interval)
//!
//! ## Known Limitations
//! - **Streaming**: `StreamMetrics` is served by `PoolService` in `plexspaces-services` (a polling stream)
//! - **No Circuit Breaker Integration**: Planned for worker failure tracking
//! - **No Custom Scaling Functions**: Only built-in strategies supported
//! - **No Worker Affinity**: Round-robin distribution only (no sticky workers)

#![warn(missing_docs)]
#![warn(clippy::all)]

mod elastic_pool;
mod pool_registry;
mod tasks;
#[cfg(test)]
mod test_support;

pub use elastic_pool::*;
pub use plexspaces_service_traits::PoolServiceError;
pub use tasks::{TaskService, TaskServiceDeps, TASK_CHANNEL_PREFIX};
pub use pool_registry::{PoolQuota, PoolRegistry, DEFAULT_MAX_POOLS, DEFAULT_MAX_WORKERS};
