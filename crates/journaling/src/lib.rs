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

//! # PlexSpaces Journaling
//!
//! ## Purpose
//! Provides durable execution and event sourcing for PlexSpaces actors, enabling exactly-once
//! semantics, deterministic replay, and time-travel debugging through RESTATE-inspired journaling.
//!
//! ## Architecture Context
//! Durability is optional per actor: actors without a `DurabilityFacet` pay no journaling
//! cost. Facets journal through the [`JournalStorage`] trait (defined in
//! `plexspaces-service-traits`), implemented by feature-gated backends.
//!
//! ```text
//! Actor ── DurabilityFacet / ReminderFacet / TimerFacet ...
//!                  │
//!                  v
//!          JournalStorage trait
//!            ├─ SqliteJournalStorage     (sqlite-backend, default; ":memory:" for tests)
//!            ├─ PostgresJournalStorage   (postgres-backend)
//!            └─ DynamoDBJournalStorage   (ddb-backend)
//! ```
//!
//! ## Key Components
//! - [`JournalStorage`]: pluggable backend for entries, checkpoints, events and reminders
//! - `ctx.run` side effects: journaled per step and served from the journal on replay (see
//!   [`DurabilityFacet::side_effect_recorder`])
//! - [`CheckpointManager`]: periodic snapshots for fast recovery
//! - [`DurabilityFacet`]: actor capability for durable execution
//! - [`ReminderFacet`], [`TimerFacet`], [`VirtualActorFacet`], [`SchemaValidationFacet`],
//!   [`ExecutionTraceFacet`]
//!
//! ## Cargo features
//! `sqlite-backend` (default), `postgres-backend`, `ddb-backend`, `all-backends`,
//! `compression-zstd`, `compression-snappy`, `all-compression`, `full`.
//!
//! ## Examples
//!
//! ### Basic Usage (SQLite :memory: Backend)
//! ```rust,no_run
//! use plexspaces_journaling::*;
//! use plexspaces_journaling::journal_entry;
//! use plexspaces_proto::prost_types;
//! use plexspaces_common::{RequestContext, RequestContextExt};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Create in-memory SQLite journal (for testing)
//! let storage = SqliteJournalStorage::new(":memory:").await?;
//!
//! // Every journal call is scoped to the tenant and namespace of its request context
//! let ctx = RequestContext::new_without_auth("tenant".to_string(), "namespace".to_string());
//!
//! // Create journal entry with MessageReceived
//! let entry = JournalEntry {
//!     id: ulid::Ulid::new().to_string(),
//!     actor_id: "actor-123".to_string(),
//!     sequence: 1,
//!     timestamp: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
//!     correlation_id: "corr-1".to_string(),
//!     entry: Some(journal_entry::Entry::MessageReceived(MessageReceived {
//!         message_id: "msg-1".to_string(),
//!         sender_id: "sender-123".to_string(),
//!         message_type: "test".to_string(),
//!         payload: vec![1, 2, 3],
//!         metadata: Default::default(),
//!     })),
//! };
//! storage.append_entry(&ctx, &entry).await?;
//!
//! // Replay from sequence
//! let entries = storage.replay_from(&ctx, "actor-123", 0).await?;
//! for entry in entries {
//!     // Process entry for deterministic replay
//! }
//! # Ok(())
//! # }
//! ```
//!
//! ### Attaching Durability to an Actor
//! ```rust,no_run
//! use plexspaces_journaling::*;
//! use plexspaces_facet::Facet;
//! use std::sync::Arc;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let storage: Arc<dyn JournalStorage> =
//!     Arc::new(SqliteJournalStorage::new("/var/lib/plexspaces/journal.db").await?);
//!
//! let config = serde_json::json!({
//!     "checkpoint_interval": 1000,
//!     "replay_on_activation": true,
//! });
//! let mut facet = DurabilityFacet::new(storage, config, 50);
//! facet.on_attach("actor-123", serde_json::json!({})).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Design Principles
//!
//! ### Proto-First
//! Journal entry, checkpoint and event types live in
//! `proto/plexspaces/v1/journaling/journaling.proto`.
//!
//! ## Testing
//! ```bash
//! cargo test -p plexspaces-journaling --lib
//! cargo test -p plexspaces-journaling --test integration_tests
//! # PostgreSQL / DynamoDB tests are #[ignore]d and need a live service; see the README.
//! ```
//!
//! ## Known Limitations
//! - DynamoDB keeps one (latest) checkpoint per actor, has no global stats, caps items at 400 KB
//!   and batches at 100 rows (see the README).
//! - Side effect caching requires deterministic external APIs.

#![warn(missing_docs)]
#![warn(clippy::all)]

// Re-export proto types for convenience

pub use plexspaces_proto::journaling::v1::{
    journal_entry,
    journal_entry::Entry,
    ActorEvent,
    ActorHistory,
    AppendBatchRequest,
    AppendBatchResponse,
    AppendRequest,
    AppendResponse,
    Checkpoint,
    CheckpointConfig,
    // Checkpoint Manager
    CheckpointManagerStats,
    CompressionType,
    DurabilityConfig,
    GetLatestCheckpointRequest,
    GetStatsRequest,
    JournalEntry,
    JournalStats,
    MessageProcessed,
    MessageReceived,
    ProcessingResult,
    PromiseCreated,
    PromiseResolved,
    ReplayFromRequest,
    SaveCheckpointRequest,
    SaveCheckpointResponse,
    SideEffectExecuted,
    SideEffectType,
    StateChanged,
    TimerFired,
    TimerScheduled,
    TruncateToRequest,
    TruncateToResponse,
};

// Re-export timer types
pub use plexspaces_proto::timer::v1::{ReminderRegistration, ReminderState, TimerRegistration};

// Core modules
mod storage;
pub use storage::create_journal_storage_from_shared_db;
#[cfg(any(feature = "sqlite-backend", feature = "postgres-backend"))]
pub use storage::sql;
#[cfg(feature = "ddb-backend")]
pub use storage::DynamoDBJournalStorage;
#[cfg(feature = "postgres-backend")]
pub use storage::PostgresJournalStorage;
#[cfg(feature = "sqlite-backend")]
pub use storage::SqliteJournalStorage;
// Re-export JournalStorage trait from service-traits
pub use plexspaces_service_traits::{
    CheckpointStore, EventStore, JournalEntryStore, JournalError, JournalResult, JournalStorage,
    ReminderStore, ScopedPurge,
};

// Journal writer and `ctx.run` side-effect recorder used by the durability facet
mod execution_context;

// Checkpoint manager for periodic snapshots
mod checkpoint_manager;
pub use checkpoint_manager::CheckpointManager;

// Durability facet for optional actor durability
mod durability_facet;
pub use durability_facet::DurabilityFacet;
mod durability_facet_factory;
pub use durability_facet_factory::DurabilityFacetFactory;

// Replay handler for deterministic replay
mod replay_handler;
pub use replay_handler::ReplayHandler;

// State loader for automatic checkpoint loading
mod state_loader;
pub use state_loader::{CheckpointStateAdapter, StateLoader};

// Virtual Actor facet for Orleans-style lifecycle
mod virtual_actor_facet;
pub use plexspaces_common::{to_config_str, ActivationStrategy};
pub use virtual_actor_facet::{
    virtual_actor_facet_to_lifecycle_facet, VirtualActorFacet, VirtualActorFacetFactory,
    VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY,
};

// Timer facet for Orleans-style non-durable timers
mod timer_facet;
pub use timer_facet::{TimerError, TimerFacet, TimerFacetFactory, TIMER_FACET_DEFAULT_PRIORITY};
mod proto_time;

// Fire-time validation shared by the reminder facet, storage backends and alarm callers
mod fire_time;
pub use fire_time::{validate_fire_time, MAX_FIRE_TIME_SECONDS};
// TimerRegistration is re-exported from proto (above in timer module re-exports)

// Reminder facet for Orleans-style durable reminders
mod reminder_facet;
mod reminder_service;
pub use reminder_facet::{
    ReminderError, ReminderFacet, ReminderFacetFactory, REMINDER_FACET_DEFAULT_PRIORITY,
};
pub use reminder_service::ReminderService;

// SchemaValidationFacet — method-keyed JSON Schema validation (full draft-7 via jsonschema crate)
mod schema_validation_facet;
pub use schema_validation_facet::{
    SchemaValidationFacet, SchemaValidationFacetFactory, ValidationMode,
    SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY,
};

// TraceExporter trait + KvTraceExporter + ExecutionTrace/TraceStep types
mod trace_exporter;
pub use plexspaces_proto::v1::{ExecutionTrace, TraceStep};
pub use trace_exporter::{
    error_count, step_duration_ms, success_count, trace_duration_ms, KvTraceExporter,
    TraceExporter,
};

// ExecutionTraceFacet — ordered method-call trace capture for any actor lifecycle
mod execution_trace_facet;
pub use execution_trace_facet::{
    ExecutionTraceFacet, ExecutionTraceFacetFactory, EXECUTION_TRACE_FACET_DEFAULT_PRIORITY,
};

// Tenant/namespace scope read from the facet attach config
mod tenant_scope;

// Channel-backed ActorService double for delivery tests
#[cfg(test)]
mod channel_actor_service;

// Shared unit-test doubles for narrow-injected service traits
#[cfg(test)]
mod test_mocks;

// In-memory KeyValueStore shared by facet unit tests
#[cfg(test)]
mod test_kv;
