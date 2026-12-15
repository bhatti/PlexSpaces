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

//! Flow-controlled messaging for PlexSpaces (feature `outbox`).
//!
//! ## Purpose
//! Provides sender-side (outbox relay + AIMD concurrency) and receiver-side
//! (bounded mailbox backpressure) flow control for high-fan-out messaging scenarios.
//!
//! ## Architecture Context
//! Lives in `plexspaces-channel` behind the `outbox` feature. The relays drain a durable
//! [`Channel`](crate::Channel); the WASM runtime uses the limiter for host-side dispatch
//! throttling. Other dependencies:
//! - `plexspaces-proto` (L0) — outbox proto types
//! - `plexspaces-common` (L1) — shared retry utility
//!
//! ## Components
//! - [`ConcurrencyLimiter`] — AIMD concurrency control (pure logic, atomic)
//! - [`OutboxRelay`] — Async drain loop bridging channel to actor delivery
//! - [`PartitionedOutboxRelay`] — N independent partitions with hash routing for scale
//! - [`HashRouter`] — FNV-1a hash routing (target_actor_id to partition)
//! - Dispatch proto helpers — `parse_dispatch_request`, `build_dispatch_response`, etc.

pub mod concurrency_limiter;
pub mod dispatch_proto;
pub mod hash_router;
mod metrics;
pub mod outbox_relay;
pub mod partitioned_relay;
#[cfg(feature = "sql-backend")]
pub mod service;

pub use concurrency_limiter::{ConcurrencyLimiter, Permit};
pub use dispatch_proto::{
    build_dispatch_response, build_dispatcher_status, parse_dispatch_request, validate_config,
};
pub use hash_router::HashRouter;
pub use outbox_relay::{
    DeliveryError, MessageDelivery, OutboxRelay, RelayStats, RESOURCE_EXHAUSTED,
};
pub use partitioned_relay::PartitionedOutboxRelay;
