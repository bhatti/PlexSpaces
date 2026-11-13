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

//! Idempotency store trait for message deduplication with a claim lifecycle.
//!
//! # Purpose
//! A shared, node-wide store that deduplicates messages by their client-assigned idempotency
//! key. One atomic [`IdempotencyStore::claim`] decides who owns a key; the owner later
//! [`complete`](IdempotencyStore::complete_record)s it after the work is done, or
//! [`abort`](IdempotencyStore::abort_record)s it when the work never started.
//!
//! # Architecture Context
//! Lives in `plexspaces-service-traits` so that the mailbox module of `plexspaces-channel` can depend on it without
//! pulling in heavier crates. The node creates one store at startup and injects it into every
//! real `Mailbox`. Temporary-sender mailboxes (used for `ask()` internals) receive `None`.
//!
//! # Key lifecycle
//! ```text
//!            claim                      complete_record
//!  (absent) -------> InFlight ------------------------------> Completed
//!                      |                                         |
//!                      | abort_record (work never ran)           | TTL expiry
//!                      v                                         v
//!                   (absent) <-----------------------------  (absent)
//! ```
//! - `claim` on an absent or expired key records it as in flight and returns
//!   [`IdempotencyClaim::NewClaim`]; the caller now owns the key.
//! - `claim` on a live key never changes it and reports its state.
//! - `peek` reports a live key's state and never creates or changes an entry.
//! - `abort_record` removes only an in-flight key, so a client retry is accepted as new. It never
//!   un-completes a key.
//! - Every entry carries a TTL; an expired entry is indistinguishable from an absent one.
//!
//! # Design
//! - **One atomic claim**: a single call settles ownership, so concurrent retries cannot race
//!   between a check and a write.
//! - **Scoped by (tenant, namespace)**: one noisy tenant cannot evict another tenant's entries.
//!   The store knows nothing about actors: a mailbox puts its own id into the key it passes
//!   (`plexspaces_channel::mailbox::idempotency_store_key`), so one client key sent to two actors
//!   is two independent entries.
//! - **Bounded growth**: backends expire entries by TTL and bound each bucket (see the backend
//!   docs).
//! - **Two backends** in `plexspaces_channel::mailbox`: in-memory (default) and SQLite.

use async_trait::async_trait;
use bytes::Bytes;

/// Result type for idempotency store operations.
pub type IdempotencyResult<T> = Result<T, IdempotencyError>;

/// Errors returned by `IdempotencyStore` operations.
#[derive(Debug, thiserror::Error)]
pub enum IdempotencyError {
    /// Underlying storage backend error.
    #[error("Idempotency storage error: {0}")]
    Storage(String),

    /// Serialization / deserialization error.
    #[error("Idempotency serialization error: {0}")]
    Serialization(String),

    /// Configuration error (bad capacity, bad DSN, etc.).
    #[error("Idempotency configuration error: {0}")]
    Configuration(String),
}

/// State of a key after [`IdempotencyStore::claim`].
#[derive(Debug)]
pub enum IdempotencyClaim {
    /// The key was absent (or expired) and is now recorded as in flight, owned by the caller.
    /// The caller must eventually call `complete_record` or `abort_record`.
    NewClaim,

    /// Another claimant owns the key and has not completed it yet.
    InFlight,

    /// The key was already completed; carries the response stored by `complete_record`.
    Completed(Option<Bytes>),
}

/// Live state of a key as reported by [`IdempotencyStore::peek`].
///
/// Unlike [`IdempotencyClaim`] there is no "new" variant: looking never creates a record.
#[derive(Debug)]
pub enum IdempotencyStatus {
    /// A claimant owns the key and has not completed it yet.
    InFlight,

    /// The key was completed; carries the response stored by `complete_record`.
    Completed(Option<Bytes>),
}

/// Shared idempotency deduplication store.
///
/// # Concurrency Contract
/// Under concurrent `claim`s of one live-or-absent key, exactly one caller receives
/// [`IdempotencyClaim::NewClaim`]; the others receive `InFlight` or `Completed`.
///
/// # Scope
/// All operations are scoped to `(tenant_id, namespace)`.
#[async_trait]
pub trait IdempotencyStore: Send + Sync {
    /// Atomically claim `key`, recording it as in flight when it is absent or expired.
    async fn claim(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<IdempotencyClaim>;

    /// Read the live state of `key` without changing anything: `None` for an absent or expired
    /// key.
    ///
    /// Use this to ask "did this finish?" (for example before re-running redelivered work);
    /// [`claim`](IdempotencyStore::claim) would record an in-flight entry for an unknown key,
    /// which then lingers until its TTL and makes a client retry look like a duplicate.
    async fn peek(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<Option<IdempotencyStatus>>;

    /// Finalize a key the caller claimed: in flight becomes completed and `response` is stored
    /// for later duplicates. The entry's TTL restarts. Completing an unknown key is a no-op.
    async fn complete_record(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
        response: Option<Bytes>,
    ) -> IdempotencyResult<()>;

    /// Release a key the caller claimed but never acted on, so a retry is treated as new.
    ///
    /// Removes the entry only while it is in flight; a completed or unknown key is left
    /// untouched (a no-op).
    async fn abort_record(
        &self,
        tenant_id: &str,
        namespace: &str,
        key: &str,
    ) -> IdempotencyResult<()>;

    /// Remove expired entries across all buckets and return how many were removed.
    ///
    /// Backends that also expire entries on their own (lazily or amortized) make calling this
    /// optional; it is available for operators and maintenance tasks.
    async fn cleanup_expired(&self) -> IdempotencyResult<usize>;
}
