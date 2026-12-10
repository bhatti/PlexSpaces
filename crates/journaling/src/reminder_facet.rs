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

//! Reminder Facet (Durable Reminders)
//!
//! ## Purpose
//! Lets an actor register, list and cancel durable reminders. Reminders survive actor
//! deactivation and crashes, which suits billing, SLA enforcement and scheduled work.
//!
//! ## Architecture Context
//! The facet is a thin, tenant-scoped front end to `JournalStorage`. It does not deliver
//! anything: the node-level [`ReminderService`](crate::ReminderService) polls storage for due
//! reminders of every tenant and delivers `ReminderFired` to the owning actor, activating it
//! first when it is a deactivated virtual actor. A reminder therefore fires whether or not
//! the registering actor (or this facet) is currently alive, and detaching the facet or
//! exiting the actor never pauses it; cancel it with `unregister_reminder`.
//!
//! ## How It Works
//! ```text
//! 1. Actor attaches ReminderFacet (tenant and namespace come from the attach config)
//! 2. register_reminder -> validated, persisted in the actor's tenant/namespace, dispatcher woken
//! 3. ReminderService claims the due reminder (lease) and sends ReminderFired to the actor
//! 4. One-shot or exhausted reminders are deleted; recurring ones get their next fire time
//! ```
//!
//! ## Example
//! ```rust,no_run
//! use plexspaces_journaling::*;
//! use std::sync::Arc;
//! use tokio::sync::Notify;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let storage: Arc<dyn JournalStorage> = Arc::new(
//!     SqliteJournalStorage::new(":memory:").await?
//! );
//! // In a node the wake handle comes from `ReminderService::wake_handle()`.
//! let wake = Arc::new(Notify::new());
//! let facet = ReminderFacet::new(storage, serde_json::json!({}), 50, wake);
//! # Ok(())
//! # }
//! ```

use crate::fire_time::validate_fire_time;
use crate::proto_time::{duration_from_proto, system_time_from_proto};
use crate::tenant_scope::TenantScope;
use async_trait::async_trait;
use plexspaces_facet::{priority_from_config, Facet, FacetError, FacetFactory, FacetMetadata};
use plexspaces_proto::prost_types;
use plexspaces_proto::timer::v1::{ReminderRegistration, ReminderState};
use plexspaces_service_traits::JournalStorage;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::Notify;

/// Default priority for ReminderFacet
pub const REMINDER_FACET_DEFAULT_PRIORITY: i32 = 50;

/// Largest accepted interval: the maximum of `google.protobuf.Duration` (10,000 years).
const MAX_INTERVAL: Duration = Duration::from_secs(315_576_000_000);

/// Reminder errors
#[derive(Debug, thiserror::Error)]
pub enum ReminderError {
    /// Facet not attached to an actor
    #[error("Reminder facet not attached to actor")]
    NotAttached,

    /// Reminder with this name already exists
    #[error("Reminder already exists: {0}")]
    ReminderExists(String),

    /// Reminder not found
    #[error("Reminder not found: {0}")]
    ReminderNotFound(String),

    /// Invalid registration parameters
    #[error("Invalid registration: {0}")]
    InvalidRegistration(String),

    /// Storage backend error
    #[error("Storage error: {0}")]
    Storage(String),
}

/// Reminder Facet for durable, persistent reminders
///
/// ## Purpose
/// Implements Orleans-inspired durable reminders. Reminders are persisted to
/// storage and survive actor deactivation and crashes; delivery belongs to the node's
/// [`ReminderService`](crate::ReminderService), not to this facet.
pub struct ReminderFacet {
    config: Value,
    priority: i32,
    actor_id: Option<String>,
    scope: TenantScope,
    storage: Arc<dyn JournalStorage>,
    wake: Arc<Notify>,
}

impl ReminderFacet {
    /// Create a new reminder facet
    ///
    /// ## Arguments
    /// * `storage` - Journal storage backend as trait object
    /// * `config` - Facet configuration (can be empty object `{}` for defaults)
    /// * `priority` - Facet priority (default: 50)
    /// * `wake` - Handle of the node's `ReminderService`, notified after each registration so
    ///   a near-term reminder is not delayed until the next poll
    pub fn new(
        storage: Arc<dyn JournalStorage>,
        config: Value,
        priority: i32,
        wake: Arc<Notify>,
    ) -> Self {
        ReminderFacet {
            scope: TenantScope::default(),
            config,
            priority,
            actor_id: None,
            storage,
            wake,
        }
    }

    fn attached_actor(&self) -> Result<&str, ReminderError> {
        self.actor_id.as_deref().ok_or(ReminderError::NotAttached)
    }

    /// Load this actor's active reminders.
    async fn stored(&self, actor_id: &str) -> Result<Vec<ReminderState>, ReminderError> {
        self.storage
            .load_reminders(&self.scope.request_context(), actor_id)
            .await
            .map_err(|e| ReminderError::Storage(e.to_string()))
    }

    /// Register a reminder for the attached actor.
    ///
    /// The reminder always belongs to this actor in this facet's tenant and namespace: an empty
    /// `actor_id`, `tenant_id` or `namespace` in `registration` is filled in, and a different
    /// one is rejected rather than silently overridden. The name must be unused; checking and
    /// persisting are two storage calls, which is safe because one actor processes one message
    /// at a time.
    ///
    /// ## Arguments
    /// * `registration` - Reminder registration details; `interval` is required, positive and
    ///   at most 315,576,000,000 s
    ///
    /// ## Returns
    /// Reminder name (for unregistration) or error
    pub async fn register_reminder(
        &self,
        mut registration: ReminderRegistration,
    ) -> Result<String, ReminderError> {
        let actor_id = self.attached_actor()?.to_string();
        adopt_owner(&mut registration.actor_id, &actor_id, "actor_id")?;
        adopt_owner(&mut registration.tenant_id, self.scope.tenant_id(), "tenant_id")?;
        adopt_owner(&mut registration.namespace, self.scope.namespace(), "namespace")?;
        let state = initial_state(&registration, SystemTime::now())?;
        let name = registration.reminder_name;

        if self
            .stored(&actor_id)
            .await?
            .iter()
            .any(|r| r.registration.as_ref().is_some_and(|reg| reg.reminder_name == name))
        {
            return Err(ReminderError::ReminderExists(name));
        }
        self.storage
            .register_reminder(&self.scope.request_context(), &state)
            .await
            .map_err(|e| ReminderError::Storage(e.to_string()))?;
        self.wake.notify_one();
        Ok(name)
    }

    /// Unregister a reminder
    ///
    /// ## Arguments
    /// * `reminder_name` - Name of reminder to unregister
    pub async fn unregister_reminder(&self, reminder_name: &str) -> Result<(), ReminderError> {
        let actor_id = self.attached_actor()?;
        if !self.stored(actor_id).await?.iter().any(|r| {
            r.registration.as_ref().is_some_and(|reg| reg.reminder_name == reminder_name)
        }) {
            return Err(ReminderError::ReminderNotFound(reminder_name.to_string()));
        }
        self.storage
            .unregister_reminder(&self.scope.request_context(), actor_id, reminder_name)
            .await
            .map_err(|e| ReminderError::Storage(e.to_string()))
    }

    /// List the attached actor's active reminders from storage.
    pub async fn list_reminders(&self) -> Result<Vec<ReminderState>, ReminderError> {
        let actor_id = self.attached_actor()?;
        self.stored(actor_id).await
    }
}

/// Fills an empty owner field from the facet's own value; a different value is a caller
/// trying to register a reminder for someone else.
fn adopt_owner(field: &mut String, own: &str, name: &str) -> Result<(), ReminderError> {
    if field.is_empty() {
        *field = own.to_string();
    } else if field != own {
        return Err(ReminderError::InvalidRegistration(format!(
            "{name} '{field}' differs from the attached actor's '{own}'"
        )));
    }
    Ok(())
}

/// Validates a registration and builds its initial state; a first fire time in the past
/// fires immediately.
fn initial_state(
    registration: &ReminderRegistration,
    now: SystemTime,
) -> Result<ReminderState, ReminderError> {
    let invalid = |reason: &str| ReminderError::InvalidRegistration(reason.to_string());
    if registration.reminder_name.is_empty() {
        return Err(invalid("reminder_name cannot be empty"));
    }
    if registration.max_occurrences < 0 {
        return Err(invalid("max_occurrences cannot be negative"));
    }
    let interval = duration_from_proto(&registration.interval)
        .ok_or_else(|| invalid("interval is required and must not be negative"))?;
    if interval.is_zero() {
        return Err(invalid("interval must be > 0"));
    }
    if interval > MAX_INTERVAL {
        return Err(invalid("interval exceeds 315576000000 seconds"));
    }
    if let Some(first) = registration.first_fire_time.as_ref() {
        validate_fire_time(first).map_err(|e| invalid(&e.to_string()))?;
    }
    let next_fire_time = registration
        .first_fire_time
        .as_ref()
        .map(system_time_from_proto)
        .map_or(now, |first| first.max(now));
    Ok(ReminderState {
        registration: Some(registration.clone()),
        last_fired: None,
        next_fire_time: Some(prost_types::Timestamp::from(next_fire_time)),
        fire_count: 0,
        delivery_attempts: 0,
        is_active: true,
    })
}

#[async_trait]
impl Facet for ReminderFacet {
    fn facet_type(&self) -> &str {
        "reminder"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        self.actor_id = Some(actor_id.to_string());
        self.scope = TenantScope::required("reminder", &config)?;
        Ok(())
    }

    /// Reminders outlive the facet: they stay stored and keep firing after detach.
    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.actor_id = None;
        Ok(())
    }

    fn get_config(&self) -> Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

/// Factory for creating ReminderFacet instances
///
/// ## Purpose
/// Creates ReminderFacet instances from the injected JournalStorage (persistence) and the
/// wake handle of the node's `ReminderService`.
pub struct ReminderFacetFactory {
    journal_storage: Arc<dyn JournalStorage>,
    wake: Arc<Notify>,
}

impl ReminderFacetFactory {
    /// Create a new ReminderFacetFactory
    ///
    /// ## Arguments
    /// * `journal_storage` - Persistence for reminder registrations
    /// * `wake` - `ReminderService::wake_handle()` of the node
    pub fn new(journal_storage: Arc<dyn JournalStorage>, wake: Arc<Notify>) -> Self {
        Self {
            journal_storage,
            wake,
        }
    }
}

#[async_trait]
impl FacetFactory for ReminderFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let priority = priority_from_config(&config, REMINDER_FACET_DEFAULT_PRIORITY)?;

        Ok(Box::new(ReminderFacet::new(
            self.journal_storage.clone(),
            config,
            priority,
            self.wake.clone(),
        )))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "reminder".to_string(),
            attached_at: std::time::Instant::now(),
            config: Value::Null,
            priority: REMINDER_FACET_DEFAULT_PRIORITY,
        }
    }
}

#[cfg(all(test, feature = "sqlite-backend"))]
#[path = "reminder_facet_tests.rs"]
mod tests;
