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

//! Timer Facet (Non-Durable Timers)
//!
//! ## Purpose
//! Provides non-durable, in-memory timers for actors. Timers are lost on actor
//! deactivation, making them suitable for transient, high-frequency operations.
//!
//! ## Architecture Context
//! Implements Orleans-style timers as an opt-in facet (not default):
//! - Regular actors: No timers (simple, predictable)
//! - Actors with TimerFacet: Can register timers (for heartbeats, polling)
//!
//! Each registered timer is one tokio task owned by the facet. The task delivers a
//! `TimerFired` message through the injected `ActorService` (which routes locally or
//! remotely), in the tenant and namespace the facet was attached with. A one-shot task
//! removes its own entry once it has fired, so its name can be registered again.
//!
//! ## How It Works
//! ```text
//! 1. Actor attaches TimerFacet
//! 2. Actor registers timer via facet
//! 3. Timer fires -> TimerFired message sent to actor
//! 4. Actor deactivates -> All timers lost (not persisted)
//! ```

use crate::proto_time::{duration_from_proto, duration_to_proto};
use crate::tenant_scope::TenantScope;
use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_facet::{
    priority_from_config, ExitReason, Facet, FacetError, FacetFactory, FacetMetadata,
};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::prost_types;
use plexspaces_proto::timer::v1::{TimerFired, TimerRegistration};
use plexspaces_service_traits::ActorService;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};
use tokio::task::JoinHandle;

/// Default priority for TimerFacet
pub const TIMER_FACET_DEFAULT_PRIORITY: i32 = 50;

/// Timer errors
#[derive(Debug, thiserror::Error)]
pub enum TimerError {
    /// Timer facet is not yet attached to an actor.
    #[error("Timer facet not attached to actor")]
    NotAttached,

    /// A timer with the given name already exists.
    #[error("Timer already exists: {0}")]
    TimerExists(String),

    /// No timer with the given name was found.
    #[error("Timer not found: {0}")]
    TimerNotFound(String),

    /// The timer registration is invalid.
    #[error("Invalid registration: {0}")]
    InvalidRegistration(String),
}

/// A registered timer; dropping it cancels the task.
struct TimerHandle {
    registration: TimerRegistration,
    /// Distinguishes this registration from a later one under the same name, so a finishing
    /// task never removes its successor.
    generation: u64,
    handle: JoinHandle<()>,
}

type TimerTable = Arc<Mutex<HashMap<String, TimerHandle>>>;

fn lock_table(table: &Mutex<HashMap<String, TimerHandle>>) -> MutexGuard<'_, HashMap<String, TimerHandle>> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drop for TimerHandle {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Counters resolved once per attach, so notification handlers never build labels.
struct Counters {
    exit_cancelled: metrics::Counter,
    down: metrics::Counter,
}

impl Counters {
    fn new(scope: &TenantScope) -> Self {
        Self {
            exit_cancelled: scope.counter("plexspaces_journaling_timer_exit_cancelled_total"),
            down: scope.counter("plexspaces_journaling_timer_down_total"),
        }
    }
}

/// Validated timing of one registration.
struct Schedule {
    due_time: Duration,
    interval: Duration,
    periodic: bool,
}

impl Schedule {
    fn from_registration(registration: &TimerRegistration) -> Result<Self, TimerError> {
        if registration.timer_name.is_empty() {
            return Err(TimerError::InvalidRegistration(
                "timer_name cannot be empty".to_string(),
            ));
        }
        let due_time = duration_from_proto(&registration.due_time)
            .ok_or_else(|| TimerError::InvalidRegistration("invalid due_time".to_string()))?;
        let interval = duration_from_proto(&registration.interval)
            .ok_or_else(|| TimerError::InvalidRegistration("invalid interval".to_string()))?;
        if interval.is_zero() && registration.periodic {
            return Err(TimerError::InvalidRegistration(
                "periodic timer must have interval > 0".to_string(),
            ));
        }
        Ok(Self {
            due_time,
            interval,
            periodic: registration.periodic,
        })
    }
}

/// The task behind one timer: waits, fires, and repeats while the timer is periodic.
struct TimerTask {
    actor_id: String,
    timer_name: String,
    callback_data: Vec<u8>,
    schedule: Schedule,
    actor_service: Arc<dyn ActorService>,
    ctx: RequestContext,
    table: TimerTable,
    generation: u64,
}

impl TimerTask {
    async fn run(self) {
        if !self.schedule.due_time.is_zero() {
            tokio::time::sleep(self.schedule.due_time).await;
        }
        self.fire().await;
        while self.schedule.periodic {
            tokio::time::sleep(self.schedule.interval).await;
            self.fire().await;
        }
        self.remove_own_entry();
    }

    /// Drops this task's table entry once it has fired for the last time.
    fn remove_own_entry(&self) {
        let mut timers = lock_table(&self.table);
        if timers
            .get(&self.timer_name)
            .is_some_and(|timer| timer.generation == self.generation)
        {
            timers.remove(&self.timer_name);
        }
    }

    async fn fire(&self) {
        let message = self.fired_message();
        if let Err(error) = self
            .actor_service
            .send(&self.ctx, &self.actor_id, message)
            .await
        {
            tracing::warn!(
                actor_id = %self.actor_id,
                timer_name = %self.timer_name,
                %error,
                "Failed to send timer message"
            );
        }
    }

    fn fired_message(&self) -> Message {
        let fired = TimerFired {
            actor_id: self.actor_id.clone(),
            timer_name: self.timer_name.clone(),
            fired_at: Some(prost_types::Timestamp::from(SystemTime::now())),
            callback_data: self.callback_data.clone(),
        };
        let headers = HashMap::from([
            ("type".to_string(), "TimerFired".to_string()),
            ("timer_name".to_string(), self.timer_name.clone()),
        ]);
        Message {
            id: ulid::Ulid::new().to_string(),
            payload: prost::Message::encode_to_vec(&fired),
            message_type: "TimerFired".to_string(),
            headers,
            receiver_id: self.actor_id.clone(),
            sender_id: String::new(),
            ..Default::default()
        }
    }
}

/// Timer Facet for non-durable, in-memory timers
///
/// ## Purpose
/// Implements Orleans-inspired non-durable timers. Timers are in-memory only
/// and lost on actor deactivation.
///
/// ## Thread Safety
/// The timer table sits behind a `std::sync::Mutex` that is never held across an `.await`.
pub struct TimerFacet {
    config: Value,
    priority: i32,
    actor_id: Option<String>,
    scope: TenantScope,
    actor_service: Arc<dyn ActorService>,
    timers: TimerTable,
    next_generation: AtomicU64,
    counters: Counters,
}

impl TimerFacet {
    /// Create a new timer facet
    ///
    /// ## Arguments
    /// * `config` - Facet configuration (can be empty object `{}` for defaults)
    /// * `priority` - Facet priority (default: 50)
    /// * `actor_service` - ActorService used to deliver TimerFired messages
    ///
    /// ## Returns
    /// New TimerFacet ready to attach to an actor
    pub fn new(config: Value, priority: i32, actor_service: Arc<dyn ActorService>) -> Self {
        let scope = TenantScope::default();
        TimerFacet {
            counters: Counters::new(&scope),
            scope,
            config,
            priority,
            actor_id: None,
            actor_service,
            timers: Arc::new(Mutex::new(HashMap::new())),
            next_generation: AtomicU64::new(0),
        }
    }

    fn timers(&self) -> MutexGuard<'_, HashMap<String, TimerHandle>> {
        lock_table(&self.timers)
    }

    /// Register a timer
    ///
    /// ## Arguments
    /// * `registration` - Timer registration details
    ///
    /// ## Returns
    /// Timer name (for unregistration) or error. A name whose task has already ended
    /// without cleaning up (for example after a panic) is replaced rather than rejected.
    pub async fn register_timer(
        &self,
        registration: TimerRegistration,
    ) -> Result<String, TimerError> {
        let actor_id = self.actor_id.clone().ok_or(TimerError::NotAttached)?;
        let schedule = Schedule::from_registration(&registration)?;

        let mut timers = self.timers();
        match timers.get(&registration.timer_name) {
            Some(existing) if !existing.handle.is_finished() => {
                return Err(TimerError::TimerExists(registration.timer_name));
            }
            Some(_) => tracing::warn!(
                actor_id = %actor_id,
                timer_name = %registration.timer_name,
                "Replacing timer whose task ended without removing itself"
            ),
            None => {}
        }

        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let task = TimerTask {
            actor_id,
            timer_name: registration.timer_name.clone(),
            callback_data: registration.callback_data.clone(),
            schedule,
            actor_service: self.actor_service.clone(),
            ctx: self.scope.request_context(),
            table: self.timers.clone(),
            generation,
        };
        let handle = tokio::spawn(task.run());

        let name = registration.timer_name.clone();
        timers.insert(
            name.clone(),
            TimerHandle {
                registration,
                generation,
                handle,
            },
        );
        Ok(name)
    }

    /// Unregister a timer
    ///
    /// ## Arguments
    /// * `timer_name` - Name of timer to unregister
    pub async fn unregister_timer(&self, timer_name: &str) -> Result<(), TimerError> {
        self.timers()
            .remove(timer_name)
            .map(drop)
            .ok_or_else(|| TimerError::TimerNotFound(timer_name.to_string()))
    }

    /// List all timers for this actor
    ///
    /// ## Returns
    /// Vector of timer registrations
    pub async fn list_timers(&self) -> Vec<TimerRegistration> {
        self.timers()
            .values()
            .map(|timer| timer.registration.clone())
            .collect()
    }

    /// Register a one-time timer that fires once, `delay` after registration.
    pub async fn register_once(&self, name: &str, delay: Duration) -> Result<String, TimerError> {
        self.register_convenience(name, delay, Duration::ZERO, false)
            .await
    }

    /// Register a periodic timer whose first firing is one `interval` after registration.
    pub async fn register_periodic(
        &self,
        name: &str,
        interval: Duration,
    ) -> Result<String, TimerError> {
        self.register_convenience(name, interval, interval, true)
            .await
    }

    async fn register_convenience(
        &self,
        name: &str,
        due_time: Duration,
        interval: Duration,
        periodic: bool,
    ) -> Result<String, TimerError> {
        let actor_id = self.actor_id.clone().ok_or(TimerError::NotAttached)?;
        self.register_timer(TimerRegistration {
            actor_id,
            timer_name: name.to_string(),
            interval: Some(duration_to_proto(interval)),
            due_time: Some(duration_to_proto(due_time)),
            callback_data: vec![],
            periodic,
        })
        .await
    }
}

#[async_trait]
impl Facet for TimerFacet {
    fn facet_type(&self) -> &str {
        "timer"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        self.actor_id = Some(actor_id.to_string());
        self.scope = TenantScope::from_attach_config(&config);
        self.counters = Counters::new(&self.scope);
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.timers().clear();
        self.actor_id = None;
        Ok(())
    }

    /// Cancels all timers when the actor receives an EXIT signal from a linked actor,
    /// so none fires while the actor terminates. Only called when
    /// `ActorContext.trap_exit = true`.
    async fn on_exit(
        &mut self,
        actor_id: &str,
        _from: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        let cancelled = {
            let mut timers = self.timers();
            let cancelled = timers.len();
            timers.clear();
            cancelled
        };
        if cancelled > 0 {
            self.counters.exit_cancelled.increment(cancelled as u64);
            tracing::info!(actor_id = %actor_id, cancelled, "Cancelled all timers on EXIT signal");
        }
        Ok(())
    }

    /// DOWN notifications are informational; timers are actor-specific, so only a
    /// counter is recorded.
    async fn on_down(
        &mut self,
        _actor_id: &str,
        _monitored_id: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        self.counters.down.increment(1);
        Ok(())
    }

    fn get_config(&self) -> Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

/// Factory for creating TimerFacet instances
///
/// ## Purpose
/// Creates TimerFacet instances that send TimerFired messages through the injected
/// ActorService.
pub struct TimerFacetFactory {
    actor_service: Arc<dyn ActorService>,
}

impl TimerFacetFactory {
    /// Create a new TimerFacetFactory
    ///
    /// ## Arguments
    /// * `actor_service` - ActorService used by timers to deliver TimerFired messages
    pub fn new(actor_service: Arc<dyn ActorService>) -> Self {
        Self { actor_service }
    }
}

#[async_trait]
impl FacetFactory for TimerFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let priority = priority_from_config(&config, TIMER_FACET_DEFAULT_PRIORITY)?;
        Ok(Box::new(TimerFacet::new(
            config,
            priority,
            self.actor_service.clone(),
        )))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "timer".to_string(),
            attached_at: std::time::Instant::now(),
            config: Value::Null,
            priority: TIMER_FACET_DEFAULT_PRIORITY,
        }
    }
}

#[cfg(test)]
#[path = "timer_facet_tests.rs"]
mod tests;
