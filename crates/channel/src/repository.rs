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

//! `ChannelRepository` trait — tenant-isolated durable channel lifecycle.
//!
//! Abstracts over how durable `Channel` instances are obtained. The actor
//! factory calls `get_or_create()` with a `RequestContext`; the repository
//! returns an `Arc<dyn Channel>` without the factory needing to know anything
//! about SQL, pools, or connection strings.
//!
//! ## Implementations
//! `SqlChannelRepository` (SQLite and PostgreSQL, one implementation) lives in
//! `sql.rs`, following the convention in `plexspaces-keyvalue` (`sql.rs`) and
//! `plexspaces-actor` (`object_registry/repository/sql/`).
//!
//! ## Tenant Isolation
//! The cache key is `(tenant_id, namespace, name)` — mirroring the kv_store
//! PRIMARY KEY `(tenant_id, namespace, key)`. SQL queries inside each backend
//! further scope every read/write to `tenant_id` and `namespace`.

use crate::ChannelResult;
use async_trait::async_trait;
use plexspaces_common::RequestContext;
use std::sync::Arc;

/// Where a channel with deliverable messages lives: the address a sweep needs to open it.
///
/// Carries no message data. The scope is explicit because the sweep that produces it is the one
/// cross-tenant read of the channel store.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PendingChannel {
    /// Owning tenant.
    pub tenant_id: String,
    /// Owning namespace.
    pub namespace: String,
    /// Channel name within the scope.
    pub channel_name: String,
}

/// How a channel claims and redelivers messages, for owners that run their own retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimOptions {
    /// How long a claimed message stays invisible before it is redelivered.
    pub lease: std::time::Duration,
    /// Deliveries after which a requeue dead-letters the message instead (the channel's own
    /// guard against a message that never settles).
    pub max_deliveries: u32,
    /// Whether a message that is rejected or out of deliveries is kept (flagged, off the live
    /// queue) for inspection, or dropped. Owners that record failures themselves drop.
    pub keep_dead_letters: bool,
}

/// Obtain (or create) a durable channel scoped to a `RequestContext`.
///
/// Implementations cache channels by `(tenant_id, namespace, name)` so that
/// repeated calls for the same actor return the same `Arc<dyn Channel>`.
#[async_trait]
pub trait ChannelRepository: Send + Sync {
    /// Return an existing channel or create one backed by the shared DB pool.
    ///
    /// * `ctx`  — supplies `tenant_id` and `namespace` for tenant isolation.
    /// * `name` — logical channel name (typically the actor's string ID).
    async fn get_or_create(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> ChannelResult<Arc<dyn crate::Channel>>;

    /// Like [`get_or_create`](Self::get_or_create), for a channel with its own claim lease and
    /// delivery budget instead of the defaults.
    ///
    /// # Errors
    /// `ChannelError::InvalidConfiguration` for a lease outside the channel limits, or when the
    /// channel is already open with different options (a name keeps one set of options).
    async fn get_or_create_with_claim(
        &self,
        ctx: &RequestContext,
        name: &str,
        options: ClaimOptions,
    ) -> ChannelResult<Arc<dyn crate::Channel>>;

    /// Channels, across **all** tenants, whose names start with `prefix` and that hold at least
    /// one message deliverable now: an unclaimed message whose deferral has passed, or a claim
    /// whose lease expired. At most `limit`, ordered by `(tenant, namespace, name)`.
    ///
    /// This is a sweep's seed (decision D13): the database, not process memory, is the source of
    /// truth for what is pending, so a restart loses nothing. It is the only cross-tenant read of
    /// the store and returns addresses only, never message bodies; callers are node services
    /// running in the system scope.
    ///
    /// No cursor is needed: a channel leaves the result once its due messages are claimed (a claim
    /// moves `visible_at` to the lease expiry) or deferred (a nack sets a future `visible_at`), so
    /// repeated sweeps drain the set. A result of `limit` rows means "more may be due".
    async fn pending_channels(
        &self,
        prefix: &str,
        limit: u32,
    ) -> ChannelResult<Vec<PendingChannel>>;
}
