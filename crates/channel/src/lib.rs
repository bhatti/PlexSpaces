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

//! # PlexSpaces Channel
//!
//! ## Purpose
//! Provides an extensible channel/queue abstraction for microservices communication,
//! supporting both in-process (Go-like channels) and inter-process (Redis, SQL, SQS, Kafka)
//! messaging patterns.
//!
//! ## Architecture Context
//! This crate is central to the PlexSpaces microservices framework, enabling:
//! - **Worker Queues**: Distribute work across elastic actor pools
//! - **Pub/Sub**: Event notification for GenEvent-style messaging
//! - **Request/Reply**: RPC-style communication patterns
//! - **Streaming**: Data pipelines with backpressure control
//!
//! ### Component Diagram
//! ```text
//! ┌─────────────────────────────────────────────────────┐
//! │              PlexSpaces Microservices                │
//! ├─────────────────────────────────────────────────────┤
//! │                                                       │
//! │  ┌───────────┐     ┌─────────────┐     ┌─────────┐ │
//! │  │  Elastic  │────▶│   Channel   │────▶│ Circuit │ │
//! │  │   Pool    │     │ (This Crate)│     │ Breaker │ │
//! │  └───────────┘     └─────────────┘     └─────────┘ │
//! │        │                   │                  │      │
//! │        ▼                   ▼                  ▼      │
//! │  ┌────────────────────────────────────────────────┐ │
//! │  │           Channel Backends                     │ │
//! │  ├────────────────────────────────────────────────┤ │
//! │  │ InMemory  │  Redis (leases) │  Kafka  │  NATS │ │
//! │  │ (MPSC)    │  (Distributed)  │(Streaming)│(Pub/Sub)│ │
//! │  └────────────────────────────────────────────────┘ │
//! └─────────────────────────────────────────────────────┘
//! ```
//!
//! ## Key Components
//! - [`Channel`]: Core trait for channel operations (send, receive, subscribe); see its
//!   queue contract for claims, visibility timeout, ack/nack and redelivery
//! - [`InMemoryChannel`]: Go-like MPSC channel for same-node communication
//! - `ChannelConfig`: Configuration for channel creation
//! - [`mailbox`] (feature `mailbox`): actor mailboxes, optionally durable on top of a [`Channel`]
//! - [`outbox`] (feature `outbox`): AIMD concurrency limiter and relays that drain a [`Channel`]
//! - `Message`: Message envelope with metadata (from plexspaces_proto::common::v1)
//!
//! ## Dependencies
//! This crate depends on:
//! - [`plexspaces_proto`]: Protocol buffer definitions for channel.proto
//! - [`tokio`]: Async runtime for non-blocking operations
//! - [`futures`]: Stream combinators for channel operations
//!
//! ## Dependents
//! This crate is used by:
//! - `plexspaces-pool`: Elastic actor pools use channels for work distribution
//! - `plexspaces-registry`: Service registry uses pub/sub for events
//! - `plexspaces-circuitbreaker`: Circuit breaker uses channels for metrics
//!
//! ## Examples
//!
//! ### Basic Usage - InMemory Channel
//! ```rust,no_run
//! use plexspaces_channel::*;
//! use plexspaces_proto::channel::v1::*;
//! use plexspaces_proto::common::v1::Message;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Create in-memory channel with FIFO ordering
//! let config = ChannelConfig {
//!     name: "work-queue".to_string(),
//!     provider: ChannelProvider::ChannelProviderInMemory as i32,
//!     capacity: 100,
//!     delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
//!     ordering: OrderingGuarantee::OrderingGuaranteeFifo as i32,
//!     ..Default::default()
//! };
//!
//! let scope = ChannelScope::new("tenant", "ns");
//! let channel = InMemoryChannel::new(&scope, config).await?;
//!
//! // Send message
//! let msg = Message {
//!     id: ulid::Ulid::new().to_string(),
//!     channel: "work-queue".to_string(),
//!     payload: b"task data".to_vec(),
//!     ..Default::default()
//! };
//! channel.send(msg).await?;
//!
//! // Receive message
//! let received = channel.receive(1).await?;
//! assert_eq!(received.len(), 1);
//! # Ok(())
//! # }
//! ```
//!
//! ### Pub/Sub Pattern
//! ```rust,no_run
//! use plexspaces_channel::*;
//! use plexspaces_proto::channel::v1::*;
//! use plexspaces_proto::common::v1::Message;
//! use futures::StreamExt;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = ChannelConfig {
//!     name: "events".to_string(),
//!     provider: ChannelProvider::ChannelProviderInMemory as i32,
//!     capacity: 0, // Unbounded for pub/sub
//!     delivery: DeliveryGuarantee::DeliveryGuaranteeAtMostOnce as i32,
//!     ..Default::default()
//! };
//!
//! let scope = ChannelScope::new("tenant", "ns");
//! let channel = InMemoryChannel::new(&scope, config).await?;
//!
//! // Subscribe to events
//! let mut stream = channel.subscribe(None).await?;
//!
//! // Publish event (in another task)
//! let msg = Message {
//!     id: ulid::Ulid::new().to_string(),
//!     channel: "events".to_string(),
//!     payload: b"event occurred".to_vec(),
//!     ..Default::default()
//! };
//! channel.publish(msg).await?;
//!
//! // Receive from subscription
//! if let Some(event) = stream.next().await {
//!     println!("Received event: {:?}", event);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! ## Design Principles
//!
//! ### Proto-First
//! All channel operations are defined in `proto/plexspaces/v1/channel/channel.proto`.
//! This crate implements the `ChannelService` gRPC service and provides Rust abstractions.
//!
//! ### Extensibility
//! Multiple backend implementations:
//! - **InMemory**: Fast, same-node, Go-like MPSC channels
//! - **SQL** (SQLite, PostgreSQL): Durable competing-consumer queue with visibility timeout,
//!   ack, delayed redelivery and dead-lettering
//! - **Redis**: Distributed queue (sorted sets + Lua leases) with visibility timeout, plus pub/sub
//! - **Kafka**: High-throughput, partitioned, replicated streaming (one consumer per topic)
//! - **SQS**: Managed queue with native visibility timeout and redrive
//! - **NATS**: Lightweight distributed pub/sub with queue groups (core NATS, no ack)
//! - **Custom**: User-provided implementations via `Channel` trait
//!
//! ### Tenant isolation
//! Channels are created for a [`ChannelScope`] (tenant + namespace) taken from the caller's
//! `RequestContext`. Backend names are derived with [`ChannelScope`]'s injective encodings, so
//! scopes never share a Redis key, topic, subject, queue or SQL row.
//!
//! ### Capabilities
//! [`capabilities`] states what each provider supports. [`create_channel`] rejects
//! configurations a provider cannot honour and backends return
//! [`ChannelError::NotSupported`] instead of silently ignoring calls.
//!
//! ### Static vs Dynamic
//! - **Core**: Channel trait and message types (static, always present)
//! - **Backends**: Pluggable implementations (dynamic, feature-gated)
//! - **Configuration**: Runtime-selectable backend via `ChannelConfig`
//!
//! ## Testing
//! ```bash
//! # Run tests
//! cargo test -p plexspaces-channel
//!
//! # Check coverage
//! cargo tarpaulin -p plexspaces-channel
//! ```
//!
//! ## Performance Characteristics
//! - **InMemory**: < 10μs latency, > 1M msgs/sec throughput
//! - **Redis**: < 1ms latency, > 100K msgs/sec throughput
//! - **Kafka**: < 5ms latency, > 1M msgs/sec throughput (batched)
//!
//! ## Known Limitations
//! - Redis backend requires Redis server (feature-gated)
//! - Kafka backend requires Kafka cluster (feature-gated)
//! - NATS backend requires NATS server (feature-gated)
//! - InMemory channel is not persistent (messages lost on restart)
//! - Dead-lettering exists only where [`ChannelCapabilities::dead_letter`] is true
//! - Delivery is at-least-once: a claim that is not acked within the visibility timeout is
//!   redelivered, so consumers must be idempotent
//! - Kafka channels support one consumer per topic ([`ChannelCapabilities::competing_consumers`]
//!   is false) and redeliver unacked records on restart, not on a timeout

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
