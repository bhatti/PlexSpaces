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

//! Core service traits for PlexSpaces.
//!
//! # Purpose
//! This crate contains the foundational service traits and types that are shared
//! between `plexspaces-actor`, `plexspaces-journaling`, and other crates that would
//! otherwise create circular dependencies through `plexspaces-actor`.
//!
//! # What lives here
//! - `ActorId` — structured actor identity
//! - `ActorIdError` — validation errors for ActorId
//! - `JournalStorage`, `JournalError`, `JournalResult` — journal storage abstraction
//! - `ActorService` — spawn/send/monitor/shard-group operations on actors (local or remote)
//! - `ActorFactory` — spawn, activate and stop actors on the local node
//! - `ActorStateChecker` — thin trait for checking actor liveness (avoids dependency on ActorRegistry)
//! - `NodeShutdown` — start the node's shutdown from a service without depending on the node
//! - `MessageSender` — trait for sending messages to actors
//! - `ActorStateHandle` — runtime handle for a running actor
//! - `SideEffectRecorder` — durable `ctx.run` side-effect capability

pub mod actor_id;
pub mod actor_service;
pub mod actor_ref;
pub mod actor_state_checker;
pub mod actor_state_handle;
pub mod blob_service;
pub mod channel_service;
pub mod elastic_pool;
pub mod health;
pub mod idempotency_store;
pub mod journal_storage;
pub mod message_sender;
pub mod metrics;
pub mod node_connectivity;
pub mod node_shutdown;
pub mod discover_cursor;
pub mod discover_page;
pub mod object_registry;
pub mod outbound_http;
pub mod process_group_error;
pub mod service_link_access;
pub mod side_effect;
pub mod transport_client;
pub mod wasm_runtime;

pub use actor_id::{
    wasm_root_supervisor_actor_type_from_application_name,
    wasm_worker_actor_type_from_application_name, ActorId, ActorIdError,
};
pub use actor_ref::SpawnedActorRef;
pub use actor_service::{ActorFactory, ActorFactoryError, ActorSendError, ActorService};
pub use actor_state_checker::ActorStateChecker;
pub use actor_state_handle::ActorStateHandle;
pub use blob_service::{BlobServiceError, BlobServiceTrait};
pub use channel_service::{ProcessGroupService, PublishOutcome};
pub use plexspaces_common::channel_service::{ChannelService, ChannelServiceError, MessageStream};
pub use elastic_pool::{ElasticPoolService, PoolServiceError};
pub use health::{
    run_health_check, HealthCheckContext, HealthCheckError, HealthCheckResult, HealthChecker,
    HealthReporter,
};
pub use idempotency_store::{
    IdempotencyClaim, IdempotencyError, IdempotencyResult, IdempotencyStatus, IdempotencyStore,
};
pub use journal_storage::{
    CheckpointStore, EventStore, JournalEntryStore, JournalError, JournalResult, JournalStorage,
    ReminderStore, ScopedPurge,
};
pub use message_sender::MessageSender;
pub use metrics::{MetricScopeAdmission, MetricsServiceAccess, NoMetricScopes};
pub use node_connectivity::{ConnectNodesResult, NodeConnectivity};
pub use node_shutdown::NodeShutdown;
pub use discover_cursor::{DiscoverCursor, ObjectKey, MAX_KEY_FIELD_LEN, MAX_TOKEN_LEN};
pub use discover_page::{DiscoverPage, DiscoverQuery, InvalidDiscoverRequest};
pub use object_registry::{
    HeartbeatFailureOutcome, ObjectRegistration, ObjectRegistry, RegisterResult,
    StaleObservation,
};
pub use outbound_http::{
    HttpHeader, OutboundHttpClient, OutboundHttpClientError, OutboundHttpRequest,
    OutboundHttpResponse,
};
pub use process_group_error::ProcessGroupError;
pub use service_link_access::ServiceLinkAccess;
pub use side_effect::{
    SideEffectClaim, SideEffectError, SideEffectOp, SideEffectOpError, SideEffectRecorder,
    SideEffectStep,
};
pub use transport_client::{ActorTransportClient, NodeTransportClient};
pub use plexspaces_tuplespace::{TupleSpaceFactory, TupleSpaceProvider};
pub use wasm_runtime::WasmRuntimeTrait;

/// Temporary sender ID prefix for ask() pattern.
/// Format: "{TEMP_SENDER_PREFIX}_{correlation_id}" in ActorId.name().
pub const TEMP_SENDER_PREFIX: &str = "ask";

/// Internal actor type for temporary senders used by ask/reply routing.
pub const TEMP_SENDER_ACTOR_TYPE: &str = "temporary_sender";
