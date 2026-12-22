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

//! Channels: one queue/pub-sub abstraction over in-process and external backends.
//!
//! Use it for worker queues, event fan-out, actor mailboxes and the outbox. Backends are feature
//! gated: in-memory (always), SQL (SQLite/PostgreSQL), Redis, Kafka, NATS, SQS, UDP and
//! process groups. Backend choice is runtime config (`ChannelConfig`).
//!
//! - [`Channel`]: the trait; its docs hold the queue contract (claim, visibility timeout,
//!   ack/nack, redelivery).
//! - [`ChannelScope`]: tenant + namespace taken from the caller's `RequestContext`. Backend names
//!   use injective encodings, so two scopes never share a Redis key, topic, queue or SQL row.
//! - [`capabilities`]: what each provider supports. [`create_channel`] rejects configurations a
//!   provider cannot honour, and backends return [`ChannelError::NotSupported`] rather than
//!   silently ignoring a call.
//! - `mailbox` (feature `mailbox`) and `outbox` (feature `outbox`): see their module docs.
//!
//! Delivery is at-least-once: a claim not acked within the visibility timeout is redelivered, so
//! consumers must be idempotent. Dead-lettering exists only where
//! [`ChannelCapabilities::dead_letter`] is true. Kafka allows one consumer per topic
//! ([`ChannelCapabilities::competing_consumers`] is false) and redelivers unacked records on
//! restart, not on a timeout. In-memory channels are lost on restart.
//!
//! The contract lives in `proto/plexspaces/v1/channel/channel.proto`.
//!
//! ```rust,no_run
//! use plexspaces_channel::*;
//! use plexspaces_proto::channel::v1::*;
//! use plexspaces_proto::common::v1::Message;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = ChannelConfig {
//!     name: "work-queue".to_string(),
//!     provider: ChannelProvider::ChannelProviderInMemory as i32,
//!     capacity: 100,
//!     delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
//!     ordering: OrderingGuarantee::OrderingGuaranteeFifo as i32,
//!     ..Default::default()
//! };
//! let scope = ChannelScope::new("tenant", "ns");
//! let channel = InMemoryChannel::new(&scope, config).await?;
//!
//! let msg = Message {
//!     id: ulid::Ulid::new().to_string(),
//!     channel: "work-queue".to_string(),
//!     payload: b"task data".to_vec(),
//!     ..Default::default()
//! };
//! channel.send(msg).await?;
//! let received = channel.receive(1).await?;
//! assert_eq!(received.len(), 1);
//! # Ok(())
//! # }
//! ```

#![warn(missing_docs)]
#![warn(clippy::all)]

mod channel;
mod clock;
mod in_memory;
mod observability;
mod scope;

#[cfg(feature = "redis-backend")]
mod redis_backend;

#[cfg(feature = "kafka-backend")]
mod kafka_backend;

#[cfg(feature = "nats-backend")]
mod nats_backend;

#[cfg(feature = "udp-backend")]
mod udp_backend;

#[cfg(feature = "sqs-backend")]
mod sqs_backend;

#[cfg(feature = "process-group-backend")]
mod process_group_backend;

// ChannelServiceImpl: bridges the ChannelService trait to Channel backends.
#[cfg(any(feature = "channel-service", feature = "process-group-backend"))]
pub mod channel_service;

#[cfg(any(feature = "channel-service", feature = "process-group-backend"))]
pub use channel_service::ChannelServiceImpl;

// SQL channel: one implementation over SQLite and PostgreSQL (`sql_exec` binds statement
// arguments; the pool itself is `plexspaces_db::SqlPool`).
#[cfg(feature = "sql-backend")]
mod sql_exec;

#[cfg(feature = "sql-backend")]
pub mod sql;

#[cfg(feature = "sql-backend")]
pub use sql::{SqlChannel, SqlChannelRepository};

// ChannelRepository: tenant-isolated channel cache backed by the shared DB pool.
#[cfg(feature = "sql-backend")]
pub mod repository;

#[cfg(feature = "sql-backend")]
pub use repository::{ChannelRepository, ClaimOptions, PendingChannel};

#[cfg(feature = "sql-backend")]
pub mod repo_config;

#[cfg(feature = "sql-backend")]
pub use repo_config::create_channel_repository_from_shared_db;

// Adaptive idle wait shared by the pollers of a channel (mailbox pump, outbox relay).
#[cfg(any(feature = "mailbox", feature = "outbox"))]
pub mod wake;

// Actor mailboxes (bounded ordered queues, optionally backed by a durable channel).
#[cfg(feature = "mailbox")]
pub mod mailbox;

// Flow-controlled outbox: AIMD concurrency limiter and relays draining a channel.
#[cfg(feature = "outbox")]
pub mod outbox;

// Backend-agnostic conformance suite, shared by every backend's tests.
#[cfg(test)]
mod conformance;

pub use channel::*;
pub use clock::{Clock, ManualClock, SystemClock};
pub use in_memory::*;
pub use observability::*;
pub use scope::ChannelScope;

#[cfg(feature = "redis-backend")]
pub use redis_backend::*;

#[cfg(feature = "kafka-backend")]
pub use kafka_backend::*;

#[cfg(feature = "nats-backend")]
pub use nats_backend::*;

#[cfg(feature = "udp-backend")]
pub use udp_backend::*;

#[cfg(feature = "sqs-backend")]
pub use sqs_backend::*;

#[cfg(feature = "process-group-backend")]
pub use process_group_backend::*;
