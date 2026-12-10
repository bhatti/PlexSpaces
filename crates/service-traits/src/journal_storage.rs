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

//! Journal storage trait for backend abstraction.
//!
//! # Purpose
//! Provides a unified interface for journal persistence across different storage backends.
//! All backends must implement this trait to be usable with DurabilityFacet.
//!
//! # Architecture Context
//! Moved to `plexspaces-service-traits` so that `plexspaces-journaling` can depend on it
//! without creating a cycle through `plexspaces-actor`.

use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::{PageRequest, PageResponse};
use std::time::SystemTime;

// Re-export reminder types from proto (used by trait methods)
pub use plexspaces_proto::timer::v1::{ReminderRegistration, ReminderState};

// Re-export types needed by the trait (from journaling proto)
pub use plexspaces_proto::v1::journaling::{
    ActorEvent, ActorHistory, Checkpoint, JournalEntry, JournalStats,
};

/// Result type for journal operations.
pub type JournalResult<T> = Result<T, JournalError>;

/// Error type for journal operations.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    /// Storage backend error.
    #[error("Storage error: {0}")]
    Storage(String),

    /// Entry not found.
    #[error("Journal entry not found: actor_id={actor_id}, sequence={sequence}")]
    EntryNotFound {
        /// Actor ID
        actor_id: String,
        /// Sequence number
        sequence: u64,
    },

    /// Checkpoint not found.
    #[error("Checkpoint not found: actor_id={0}")]
    CheckpointNotFound(String),

    /// An append collided with an existing record (same actor and sequence, or same id).
    ///
    /// `sequence` is the explicit sequence the caller supplied, or 0 when the storage
    /// assigned it and kept losing races.
    #[error("Journal append conflict: actor_id={actor_id}, sequence={sequence}")]
    SequenceConflict {
        /// Actor ID
        actor_id: String,
        /// Sequence number that collided
        sequence: u64,
    },

    /// The backend cannot serve this request (for example global statistics on DynamoDB).
    #[error("Unsupported by this journal backend: {0}")]
    Unsupported(String),

    /// Compression error.
    #[error("Compression error: {0}")]
    Compression(String),

    /// Decompression error.
    #[error("Decompression error: {0}")]
    Decompression(String),

    /// Serialization error.
    #[error("Serialization error: {0}")]
    Serialization(String),

    /// Configuration error.
    #[error("Configuration error: {0}")]
    Configuration(String),

    /// Invalid configuration error (alias for Configuration).
    #[error("Invalid configuration: {0}")]
    InvalidConfiguration(String),

    /// Replay error.
    #[error("Replay error: {0}")]
    Replay(String),

    /// The operation conflicts with existing state (for example creating a promise that
    /// already exists, or resolving one that is not pending).
    #[error("Conflict: {0}")]
    Conflict(String),

    /// The journaling facet is not attached to an actor.
    #[error("Journaling facet is not attached to an actor")]
    NotAttached,

    /// Incompatible checkpoint schema version.
    ///
    /// Prevents loading checkpoints from newer actor versions that may have
    /// incompatible state format.
    #[error("Incompatible checkpoint schema version: checkpoint={checkpoint_version}, current={current_version}, actor_id={actor_id}")]
    IncompatibleSchemaVersion {
        /// Checkpoint schema version
        checkpoint_version: u32,
        /// Current actor schema version
        current_version: u32,
        /// Actor ID
        actor_id: String,
    },
}

impl JournalError {
    /// Returns the proto error code for this error variant.
    pub fn code(&self) -> plexspaces_proto::journaling::v1::JournalErrorCode {
        use plexspaces_proto::journaling::v1::JournalErrorCode;
        match self {
            JournalError::Storage(_) => JournalErrorCode::JournalErrorStorage,
            JournalError::EntryNotFound { .. } => JournalErrorCode::JournalErrorEntryNotFound,
            JournalError::CheckpointNotFound(_) => JournalErrorCode::JournalErrorCheckpointNotFound,
            JournalError::SequenceConflict { .. } => JournalErrorCode::JournalErrorConflict,
            JournalError::Unsupported(_) => JournalErrorCode::JournalErrorStorage,
            JournalError::Compression(_) | JournalError::Decompression(_) => {
                JournalErrorCode::JournalErrorCompression
            }
            JournalError::Serialization(_) => JournalErrorCode::JournalErrorSerialization,
            JournalError::Configuration(_) | JournalError::InvalidConfiguration(_) => {
                JournalErrorCode::JournalErrorStorage
            }
            JournalError::Replay(_) | JournalError::NotAttached => {
                JournalErrorCode::JournalErrorStorage
            }
            JournalError::Conflict(_) => JournalErrorCode::JournalErrorConflict,
            JournalError::IncompatibleSchemaVersion { .. } => {
                JournalErrorCode::JournalErrorConflict
            }
        }
    }
}

/// Journal entries of an actor: append, replay, truncate and statistics.
///
/// Every method is scoped by the caller's [`RequestContext`] as described on
/// [`JournalStorage`] (except where a method says otherwise).
#[async_trait]
pub trait JournalEntryStore: Send + Sync {
    /// Append a single journal entry and return its sequence.
    ///
    /// A `sequence` of 0 asks the storage to assign the next one for the actor, atomically
    /// across every writer of the database. A non-zero `sequence` is stored as given.
    /// Appends never overwrite: a duplicate `(actor_id, sequence)` or id within the scope is
    /// [`JournalError::SequenceConflict`].
    async fn append_entry(&self, ctx: &RequestContext, entry: &JournalEntry) -> JournalResult<u64>;

    /// Append a batch of journal entries atomically (all or none), with the same sequence
    /// rules as [`append_entry`](JournalEntryStore::append_entry). Returns `(first, last, count)`.
    ///
    /// DynamoDB rejects batches above 100 entries (its transaction limit).
    async fn append_batch(
        &self,
        ctx: &RequestContext,
        entries: &[JournalEntry],
    ) -> JournalResult<(u64, u64, usize)>;

    /// Replay journal entries from a specific sequence.
    async fn replay_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
    ) -> JournalResult<Vec<JournalEntry>>;

    /// Truncate journal entries up to a sequence number.
    async fn truncate_to(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        sequence: u64,
    ) -> JournalResult<u64>;

    /// Get journal statistics of one actor, or (`None`) of the whole `ctx` scope.
    ///
    /// `entries_by_actor` of a scope-wide request lists at most the 1000 actors with the most
    /// entries. DynamoDB serves only per-actor requests and returns
    /// [`JournalError::Unsupported`] for `None`.
    async fn get_stats(
        &self,
        ctx: &RequestContext,
        actor_id: Option<&str>,
    ) -> JournalResult<JournalStats>;

    /// Flush any buffered entries to durable storage. Storage-wide, not scoped.
    async fn flush(&self) -> JournalResult<()>;
}

/// Checkpoints of an actor: save, load the latest and prune.
///
/// Every method is scoped by the caller's [`RequestContext`] as described on
/// [`JournalStorage`] (except where a method says otherwise).
#[async_trait]
pub trait CheckpointStore: Send + Sync {
    /// Get the latest checkpoint for an actor.
    async fn get_latest_checkpoint(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Checkpoint>;

    /// Save a checkpoint.
    async fn save_checkpoint(
        &self,
        ctx: &RequestContext,
        checkpoint: &Checkpoint,
    ) -> JournalResult<()>;

    /// Delete all but the newest `retain` checkpoints of an actor, returning how many were
    /// deleted (`retain` of 0 deletes every checkpoint). Backends that keep a single checkpoint per actor delete nothing.
    async fn prune_checkpoints(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        retain: u32,
    ) -> JournalResult<u64>;
}

/// Removal of all persisted journal state of one actor or of a whole scope.
///
/// Every method is scoped by the caller's [`RequestContext`] as described on
/// [`JournalStorage`] (except where a method says otherwise).
#[async_trait]
pub trait ScopedPurge: Send + Sync {
    /// Purge all persisted state for a single actor of the `ctx` scope.
    async fn purge_actor(&self, _ctx: &RequestContext, actor_id: &str) -> JournalResult<u64> {
        Err(JournalError::Configuration(format!(
            "purge_actor is not implemented for actor_id={}",
            actor_id
        )))
    }

    /// Purge all persisted state of exactly the `ctx` tenant and namespace (matched by
    /// equality: namespace `b` never touches `a::b`, other tenants or other namespaces).
    async fn purge_namespace(&self, _ctx: &RequestContext) -> JournalResult<u64> {
        Err(JournalError::Configuration(
            "purge_namespace is not implemented".to_string(),
        ))
    }
}

/// Event log and actor history (event sourcing).
///
/// Every method is scoped by the caller's [`RequestContext`] as described on
/// [`JournalStorage`] (except where a method says otherwise).
#[async_trait]
pub trait EventStore: Send + Sync {
    /// Append a single event to the event log; sequence rules are those of
    /// [`append_entry`](JournalEntryStore::append_entry).
    async fn append_event(&self, ctx: &RequestContext, event: &ActorEvent) -> JournalResult<u64>;

    /// Append a batch of events atomically; sequence rules are those of
    /// [`append_batch`](JournalEntryStore::append_batch).
    async fn append_events_batch(
        &self,
        ctx: &RequestContext,
        events: &[ActorEvent],
    ) -> JournalResult<(u64, u64, usize)>;

    /// Replay events from a specific sequence.
    async fn replay_events_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
    ) -> JournalResult<Vec<ActorEvent>>;

    /// Replay events from a specific sequence (paginated, offset-based).
    async fn replay_events_from_paginated(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
        page_request: &PageRequest,
    ) -> JournalResult<(Vec<ActorEvent>, PageResponse)>;

    /// Delete one actor's events with a sequence up to and including `sequence`, returning how
    /// many were deleted; journal entries and checkpoints are untouched. The next append
    /// continues after the newest remaining event, so a caller that truncates through the newest
    /// event lets its sequence be assigned again and must keep at least that one.
    async fn truncate_events_to(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        sequence: u64,
    ) -> JournalResult<u64>;

    /// The sequence of the actor's newest event, 0 when it has none: one indexed lookup, never a
    /// scan of the log (unlike [`get_actor_history_paginated`](EventStore::get_actor_history_paginated),
    /// which also computes timestamps).
    async fn last_event_sequence(&self, ctx: &RequestContext, actor_id: &str)
        -> JournalResult<u64>;

    /// Get complete actor history (all events).
    async fn get_actor_history(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<ActorHistory>;

    /// Get actor history (paginated, offset-based).
    async fn get_actor_history_paginated(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        page_request: &PageRequest,
    ) -> JournalResult<ActorHistory>;
}

/// Persisted reminders and their due-time claims.
///
/// Every method is scoped by the caller's [`RequestContext`] as described on
/// [`JournalStorage`] (except where a method says otherwise).
#[async_trait]
pub trait ReminderStore: Send + Sync {
    /// Register a reminder (persist to storage) in the `ctx` scope.
    async fn register_reminder(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
    ) -> JournalResult<()>;

    /// Unregister a reminder (remove from storage).
    async fn unregister_reminder(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
    ) -> JournalResult<()>;

    /// CAS-style alarm delete: removes the reminder only if its next_fire_time matches
    /// expected_next_fire_ms (Unix milliseconds). Returns Ok(true) if deleted, Ok(false) if
    /// the reminder was not found or the timestamp did not match.
    async fn unregister_reminder_if_matches(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool>;

    /// Load all reminders for an actor.
    async fn load_reminders(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Vec<ReminderState>>;

    /// Update reminder state (e.g., after firing).
    async fn update_reminder(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
    ) -> JournalResult<()>;

    /// Lease a due reminder for exclusive delivery: moves its next fire time from
    /// `expected_next_fire_ms` to `new_next_fire_ms` (both Unix milliseconds) only if it is
    /// still active and scheduled at exactly `expected_next_fire_ms`, and changes nothing
    /// else. Returns `Ok(true)` for the one caller that won, `Ok(false)` if the reminder is
    /// gone, inactive or already moved (another dispatcher claimed or rescheduled it).
    ///
    /// Of any number of concurrent claimers with the same expectation exactly one wins, on
    /// every backend, so several nodes can poll the same storage without double delivery.
    /// Fire times have millisecond resolution.
    ///
    /// A won claim also adds one to the reminder's `delivery_attempts`, in the same atomic
    /// write, so every claimed attempt is counted exactly once and the happy path needs no
    /// extra write: advancing the reminder after a successful delivery stores the counter as 0.
    async fn claim_due_reminder(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
        new_next_fire_ms: u64,
    ) -> JournalResult<bool>;

    /// Compare-and-set [`update_reminder`](Self::update_reminder): writes `reminder_state` only
    /// if the stored reminder is active and scheduled at exactly `expected_next_fire_ms`
    /// (Unix milliseconds). Returns `Ok(true)` if written, `Ok(false)` if the reminder is
    /// gone, inactive or its fire time differs (the lease it was written under was lost).
    async fn update_reminder_if_matches(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool>;

    /// Query up to `limit` active reminders whose next fire time is at or before
    /// `before_time`, earliest first. A reminder without a next fire time is never due.
    ///
    /// Deliberately not scoped: the single node-level dispatcher scans every tenant's due
    /// reminders in one ordered pass (a per-scope scan would need one query per tenant).
    /// Each returned registration carries its `tenant_id` and `namespace`, from which the
    /// dispatcher builds the per-reminder context for every follow-up call.
    async fn query_due_reminders(
        &self,
        before_time: SystemTime,
        limit: usize,
    ) -> JournalResult<Vec<ReminderState>>;
}

/// The journal storage of a node: every part of the journal in one object.
///
/// # Purpose
/// Provides a unified interface for journal persistence across different storage backends.
/// A backend implements [`JournalEntryStore`], [`CheckpointStore`], [`ScopedPurge`],
/// [`EventStore`] and [`ReminderStore`]; this trait is their combination and is implemented
/// for every type that has all five, so a consumer that needs everything (the
/// `DurabilityFacet`, the service locator) holds an `Arc<dyn JournalStorage>`, and code or a
/// test that needs one part depends on that trait alone.
///
/// # Tenant isolation
/// Every method that reads, writes or deletes journal data takes the caller's
/// [`RequestContext`] first. Its tenant and namespace scope all data: two scopes that use the
/// same actor id never see each other's entries, checkpoints, events, reminders or statistics,
/// and an empty tenant is rejected with [`JournalError::Configuration`]. The records themselves
/// (`JournalEntry.actor_id`, ...) carry only the actor id; the scope comes from the context.
///
/// The one exception is [`ReminderStore::query_due_reminders`], the node-wide scan used by the
/// single reminder dispatcher.
pub trait JournalStorage:
    JournalEntryStore + CheckpointStore + ScopedPurge + EventStore + ReminderStore
{
}

impl<T> JournalStorage for T where
    T: JournalEntryStore + CheckpointStore + ScopedPurge + EventStore + ReminderStore + ?Sized
{
}
