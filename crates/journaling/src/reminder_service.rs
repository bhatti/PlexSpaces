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

//! Node-level reminder dispatcher.
//!
//! Reminders are durable and outlive the actors (and facets) that registered them, so exactly
//! one component per node owns delivery: this service. It polls `JournalStorage` for due
//! reminders across every tenant, delivers `ReminderFired` through the `ActorService`
//! (activating deactivated virtual actors first) under each reminder's own tenant and
//! namespace, then reschedules or retires it.
//!
//! ## Delivery contract: at least once, one claimant at a time
//! Several nodes may run this service against the same storage. Before sending, a node leases
//! the reminder with `claim_due_reminder` (a compare-and-set that moves its fire time to
//! `now + CLAIM_LEASE`); only the winner delivers. After a successful send the reminder is
//! advanced with a compare-and-set on the lease value, so a node whose lease expired cannot
//! clobber the one that took over. A failed send leaves the lease in place and the reminder
//! becomes due again when it expires. A handler that runs longer than the lease, or a crash
//! between send and advance, can deliver twice: handlers must be idempotent.
//!
//! ## Bounded retry
//! The claim also adds one to the reminder's `delivery_attempts` in the same atomic write, and
//! a successful delivery stores 0 when it advances the reminder, so the happy path costs no
//! extra write and concurrent claimers count one attempt (only the winner writes). The lease
//! of attempt `n` (0-based, `n` = attempts already counted) is
//! `min(CLAIM_LEASE * 2^n, MAX_BACKOFF)`, so a failing target is retried at 30 s, 60 s,
//! 120 s, ... up to one hour instead of every 30 s. After `MAX_DELIVERY_ATTEMPTS` consecutive
//! failed attempts the reminder is deleted (compare-and-set on its lease) and counted with
//! outcome `retired`; the warn log names tenant, namespace, actor and reminder, never the
//! payload. A crash mid-attempt leaves the attempt counted, so a reminder that keeps killing
//! its dispatcher is retired too. Failures that can never succeed (a malformed actor ID) retire
//! the reminder at once.
//!
//! ## Clock requirement
//! Fire times, leases and expiry are Unix-millisecond values read from each node's own wall
//! clock and compared across nodes through storage. Nodes must run NTP (or equivalent) with
//! skew far below `CLAIM_LEASE` (30 s; aim for under a second). A node whose clock runs ahead
//! by `d` fires reminders up to `d` early and sees another node's lease expire `d` early, so a
//! handler still running on the lease holder can be delivered to a second time once
//! `d + handler time > CLAIM_LEASE`; a clock running behind only delays delivery. The clock is
//! read when a delivery starts (after it won a concurrency permit), never at the start of the
//! pass, so waiting for a permit cannot shorten the lease it grants.
//!
//! ## Bounded work
//! A hung target cannot hold a permit: activation and the send are each cut off after
//! `ATTEMPT_TIMEOUT` and counted as failed (the lease keeps the reminder for a retry). One
//! tenant gets at most `MAX_TENANT_DELIVERIES_PER_PASS` deliveries per pass, so a backlog of
//! one tenant cannot monopolize the permits; the rest of its backlog follows in the next pass,
//! started at once. Each pass starts at a random offset into the due batch, so nodes polling
//! the same backlog attempt different reminders first instead of all racing for the same one.
//!
//! ## Cadence
//! A timer tick (`POLL_INTERVAL`) plus a [`Notify`] wake-up that `ReminderFacet` raises on
//! registration, so a new near-term reminder does not wait for the next tick. Deliveries of one
//! pass run concurrently, bounded by `MAX_CONCURRENT_DELIVERIES`, so one slow target does not
//! stall the rest; a panic in one delivery is contained to that delivery.

use crate::fire_time::validate_fire_time;
use crate::proto_time::duration_from_proto;
use plexspaces_common::{Clock, RequestContext, RequestContextExt, SystemClock};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::prost_types;
use plexspaces_proto::timer::v1::{ReminderFired, ReminderRegistration, ReminderState};
use plexspaces_service_traits::{
    ActorFactory, ActorId, ActorSendError, ActorService, ActorStateChecker, JournalStorage,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::MissedTickBehavior;

/// Time between storage polls when nothing wakes the service earlier.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Most reminders fetched per poll; a full batch is followed by an immediate re-poll.
const DUE_BATCH_LIMIT: usize = 1000;

/// Deliveries of one pass that may be in flight at once.
const MAX_CONCURRENT_DELIVERIES: usize = 64;

/// Longest a single activation or send may take. Well below `CLAIM_LEASE`, so a hung target
/// frees its permit long before another node may take the reminder over.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

/// Most deliveries one tenant gets in one pass.
const MAX_TENANT_DELIVERIES_PER_PASS: usize = MAX_CONCURRENT_DELIVERIES;

/// How long a claimed reminder stays invisible to other dispatchers while it is delivered.
/// A failed delivery is retried when it expires.
const CLAIM_LEASE: Duration = Duration::from_secs(30);

/// Longest lease after repeated failures; the lease doubles per failed attempt up to this.
const MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// Consecutive failed delivery attempts after which a reminder is retired.
const MAX_DELIVERY_ATTEMPTS: u32 = 10;

/// Attempts that must all answer "target actor not found" before the reminder is retired. A
/// registry reports an actor it does not hold in memory as not found, which also describes a
/// virtual actor whose application is still being deployed after a restart, so one answer is not
/// proof; three spaced by the backoff (about 3.5 minutes) are.
const GONE_RETIRE_AFTER_ATTEMPTS: u32 = 3;

/// Lease for the next attempt of a reminder that already failed `attempts` times:
/// `CLAIM_LEASE * 2^attempts`, at most `MAX_BACKOFF`.
fn lease_for(attempts: u32) -> Duration {
    // The shift is capped well before overflow; `saturating_mul` and the cap bound the rest.
    CLAIM_LEASE
        .saturating_mul(1u32 << attempts.min(16))
        .min(MAX_BACKOFF)
}

/// Outcome label of `plexspaces_journaling_reminders_total`; a closed set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The message was sent and the reminder advanced or retired.
    Delivered,
    /// The send (or the claim itself) failed; the lease keeps the reminder for a later retry.
    Failed,
    /// Another dispatcher claimed or rescheduled the reminder first.
    ClaimLost,
    /// The reminder was deleted: it can never be delivered, or it failed
    /// `MAX_DELIVERY_ATTEMPTS` times in a row.
    Retired,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Delivered => "delivered",
            Outcome::Failed => "failed",
            Outcome::ClaimLost => "claim_lost",
            Outcome::Retired => "retired",
        }
    }
}

/// Result of trying to take the lease on a due reminder.
enum ClaimOutcome {
    /// This dispatcher holds the lease.
    Won,
    /// Another dispatcher claimed or rescheduled the reminder first.
    Lost,
    /// The storage call failed; the reminder stays due.
    Failed,
}

/// Result of sending the fired message.
enum SendOutcome {
    /// The actor accepted the message.
    Sent,
    /// The target actor does not exist, so no retry can succeed.
    ActorGone,
    /// The send failed or timed out; a later attempt can succeed.
    Failed,
}

fn record(registration: &ReminderRegistration, outcome: Outcome) {
    metrics::counter!(
        "plexspaces_journaling_reminders_total",
        "tenant_id" => registration.tenant_id.clone(),
        "namespace" => registration.namespace.clone(),
        "outcome" => outcome.label()
    )
    .increment(1);
}

/// When the reminder fires next after being delivered at `now` as its `fire_count`th firing;
/// `None` when it is one-shot, reached `max_occurrences`, or the next time overflows the clock
/// (logged once, here).
fn next_fire_after(
    now: SystemTime,
    registration: &ReminderRegistration,
    fire_count: i32,
) -> Option<SystemTime> {
    let exhausted = registration.max_occurrences > 0 && fire_count >= registration.max_occurrences;
    let interval = duration_from_proto(&registration.interval).filter(|d| !d.is_zero());
    match (exhausted, interval) {
        (false, Some(interval)) => {
            let next = now.checked_add(interval);
            if next.is_none() {
                tracing::error!(
                    tenant_id = %registration.tenant_id,
                    namespace = %registration.namespace,
                    "Reminder interval overflows the clock, retiring it"
                );
            }
            next
        }
        _ => None,
    }
}

/// Logs the outcome of the compare-and-set write that advanced or retired a reminder.
fn log_advance_result(
    registration: &ReminderRegistration,
    result: Result<bool, impl std::fmt::Display>,
) {
    match result {
        Ok(true) => {}
        Ok(false) => tracing::debug!(
            tenant_id = %registration.tenant_id,
            namespace = %registration.namespace,
            "Reminder lease was lost before it could advance"
        ),
        Err(error) => tracing::warn!(
            tenant_id = %registration.tenant_id,
            namespace = %registration.namespace,
            %error,
            "Failed to advance reminder, it will be redelivered after the lease expires"
        ),
    }
}

/// Unix milliseconds of `time`, `None` before the epoch or beyond `u64`.
fn unix_ms(time: SystemTime) -> Option<u64> {
    let elapsed = time.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

/// Fire time of a stored reminder in Unix milliseconds.
fn next_fire_ms(state: &ReminderState) -> Option<u64> {
    validate_fire_time(state.next_fire_time.as_ref()?).ok()
}

/// What one poll pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PassReport {
    /// Reminders the query returned.
    pub due: usize,
    /// Of those, how many this pass won the claim for.
    pub claimed: usize,
    /// Due reminders left for a later pass because their tenant reached its per-pass cap.
    pub deferred: usize,
}

impl PassReport {
    /// Whether more work is waiting that this pass made progress on, so the caller should poll
    /// again at once: a full batch, or reminders deferred by the tenant cap. Progress guards
    /// against spinning on reminders that cannot be claimed.
    pub(crate) fn has_backlog(&self) -> bool {
        self.claimed > 0 && (self.due == DUE_BATCH_LIMIT || self.deferred > 0)
    }
}

/// Polls storage for due reminders and delivers them; driven by [`ReminderService`], or by
/// tests with a manual clock.
pub(crate) struct ReminderDispatcher {
    storage: Arc<dyn JournalStorage>,
    actor_service: Arc<dyn ActorService>,
    actor_state_checker: Arc<dyn ActorStateChecker>,
    actor_factory: Arc<dyn ActorFactory>,
    clock: Arc<dyn Clock>,
    permits: Arc<Semaphore>,
    attempt_timeout: Duration,
}

impl ReminderDispatcher {
    pub(crate) fn new(
        storage: Arc<dyn JournalStorage>,
        actor_service: Arc<dyn ActorService>,
        actor_state_checker: Arc<dyn ActorStateChecker>,
        actor_factory: Arc<dyn ActorFactory>,
    ) -> Arc<Self> {
        Self::with_clock(
            storage,
            actor_service,
            actor_state_checker,
            actor_factory,
            Arc::new(SystemClock),
            ATTEMPT_TIMEOUT,
        )
    }

    pub(crate) fn with_clock(
        storage: Arc<dyn JournalStorage>,
        actor_service: Arc<dyn ActorService>,
        actor_state_checker: Arc<dyn ActorStateChecker>,
        actor_factory: Arc<dyn ActorFactory>,
        clock: Arc<dyn Clock>,
        attempt_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            storage,
            actor_service,
            actor_state_checker,
            actor_factory,
            clock,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DELIVERIES)),
            attempt_timeout,
        })
    }

    /// The injected clock's reading as a `SystemTime`; a reading before the epoch maps to the
    /// epoch.
    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(u64::try_from(self.clock.now_ms()).unwrap_or(0))
    }

    /// Delivers the reminders due now (up to each tenant's per-pass cap) and reports what the
    /// pass did, so the caller can tell whether to poll again at once.
    pub(crate) async fn poll_once(self: &Arc<Self>) -> PassReport {
        let mut due = match self
            .storage
            .query_due_reminders(self.now(), DUE_BATCH_LIMIT)
            .await
        {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "Failed to query due reminders");
                return PassReport::default();
            }
        };
        let mut report = PassReport {
            due: due.len(),
            ..PassReport::default()
        };
        if !due.is_empty() {
            // Nodes polling one backlog start at different reminders, so they do not all race
            // to claim the same one first.
            let offset = (ulid::Ulid::new().random() % due.len() as u128) as usize;
            due.rotate_left(offset);
        }
        let mut per_tenant: HashMap<String, usize> = HashMap::new();
        let mut deliveries = JoinSet::new();
        for reminder in due {
            let tenant = reminder
                .registration
                .as_ref()
                .map(|r| r.tenant_id.clone())
                .unwrap_or_default();
            let started = per_tenant.entry(tenant).or_default();
            if *started >= MAX_TENANT_DELIVERIES_PER_PASS {
                report.deferred += 1;
                continue;
            }
            *started += 1;
            // The semaphore is never closed, so acquiring fails only if it were.
            let Ok(permit) = self.permits.clone().acquire_owned().await else {
                break;
            };
            let this = Arc::clone(self);
            deliveries.spawn(async move {
                let _permit = permit;
                this.deliver(reminder).await
            });
            while let Some(done) = deliveries.try_join_next() {
                report.claimed += usize::from(Self::reap(done));
            }
        }
        while let Some(done) = deliveries.join_next().await {
            report.claimed += usize::from(Self::reap(done));
        }
        tracing::trace!(
            due = report.due,
            claimed = report.claimed,
            "Reminder poll finished"
        );
        report
    }

    /// Whether the delivery task claimed its reminder; a panicked task is logged and counts
    /// as not claimed, so one bad reminder cannot take the service down.
    fn reap(done: Result<bool, tokio::task::JoinError>) -> bool {
        match done {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!(%error, "Reminder delivery task failed");
                false
            }
        }
    }

    /// Claims, delivers and advances one reminder; returns whether the claim was won.
    ///
    /// The clock is read here, after the caller won a concurrency permit, so a delivery that
    /// queued behind others still leases for the full `CLAIM_LEASE` from when it starts.
    async fn deliver(&self, reminder: ReminderState) -> bool {
        let now = self.now();
        let Some(registration) = reminder.registration.as_ref() else {
            tracing::warn!("Due reminder has no registration, skipping");
            return false;
        };
        let (Some(expected_ms), Some(now_ms)) = (next_fire_ms(&reminder), unix_ms(now)) else {
            tracing::warn!(
                tenant_id = %registration.tenant_id,
                namespace = %registration.namespace,
                "Due reminder has an unusable fire time, skipping"
            );
            return false;
        };
        let ctx = RequestContext::new_without_auth(
            registration.tenant_id.clone(),
            registration.namespace.clone(),
        );
        let attempts = reminder.delivery_attempts;
        let Some(actor_id) = self
            .deliverable_actor(&ctx, registration, expected_ms, attempts)
            .await
        else {
            return false;
        };
        let Some(lease_ms) = now_ms.checked_add(duration_ms(lease_for(attempts))) else {
            return false;
        };
        match self.claim(&ctx, registration, expected_ms, lease_ms).await {
            ClaimOutcome::Won => {}
            ClaimOutcome::Lost => {
                record(registration, Outcome::ClaimLost);
                return false;
            }
            ClaimOutcome::Failed => {
                record(registration, Outcome::Failed);
                return false;
            }
        }

        // Past this point the claim is won, so every exit returns true.
        if !self
            .ensure_actor_active(&ctx, registration, &actor_id)
            .await
        {
            self.fail(&ctx, registration, attempts, lease_ms).await;
            return true;
        }
        match self.send_fired(&ctx, registration, now).await {
            SendOutcome::Sent => {}
            SendOutcome::ActorGone if attempts.saturating_add(1) >= GONE_RETIRE_AFTER_ATTEMPTS => {
                // The claim is held, so the retire is a compare-and-set against a concurrent
                // re-registration; retrying would only repeat the same answer for hours.
                self.retire(
                    &ctx,
                    registration,
                    lease_ms,
                    "target actor not found".to_string(),
                )
                .await;
                return true;
            }
            SendOutcome::ActorGone => {
                self.fail(&ctx, registration, attempts, lease_ms).await;
                return true;
            }
            SendOutcome::Failed => {
                self.fail(&ctx, registration, attempts, lease_ms).await;
                return true;
            }
        }
        record(registration, Outcome::Delivered);
        self.advance(&ctx, reminder, now, lease_ms).await;
        true
    }

    /// The target actor, or `None` after retiring a reminder that can never be delivered: an
    /// invalid actor ID, or `MAX_DELIVERY_ATTEMPTS` failed attempts already recorded.
    async fn deliverable_actor(
        &self,
        ctx: &RequestContext,
        registration: &ReminderRegistration,
        expected_ms: u64,
        attempts: u32,
    ) -> Option<ActorId> {
        let actor_id = match ActorId::from_canonical(&registration.actor_id) {
            Ok(actor_id) => actor_id,
            Err(error) => {
                // Undeliverable forever and always due, so it would crowd every later poll.
                self.retire(
                    ctx,
                    registration,
                    expected_ms,
                    format!("invalid canonical actor ID: {error}"),
                )
                .await;
                return None;
            }
        };
        if attempts >= MAX_DELIVERY_ATTEMPTS {
            // The final attempt's own retirement failed (or the limit was lowered); finish it.
            self.retire(
                ctx,
                registration,
                expected_ms,
                format!("{attempts} failed delivery attempts"),
            )
            .await;
            return None;
        }
        Some(actor_id)
    }

    /// Takes the lease on the reminder if it is still due at `expected_ms`.
    async fn claim(
        &self,
        ctx: &RequestContext,
        registration: &ReminderRegistration,
        expected_ms: u64,
        lease_ms: u64,
    ) -> ClaimOutcome {
        match self
            .storage
            .claim_due_reminder(
                ctx,
                &registration.actor_id,
                &registration.reminder_name,
                expected_ms,
                lease_ms,
            )
            .await
        {
            Ok(true) => ClaimOutcome::Won,
            Ok(false) => ClaimOutcome::Lost,
            Err(error) => {
                tracing::warn!(
                    tenant_id = %registration.tenant_id,
                    namespace = %registration.namespace,
                    %error,
                    "Failed to claim due reminder"
                );
                ClaimOutcome::Failed
            }
        }
    }

    /// Activates the target actor when it is not active. `false` only when activation timed
    /// out; any other activation failure is logged and the send is still attempted.
    async fn ensure_actor_active(
        &self,
        ctx: &RequestContext,
        registration: &ReminderRegistration,
        actor_id: &ActorId,
    ) -> bool {
        if self
            .actor_state_checker
            .is_actor_state_active(ctx, actor_id)
            .await
        {
            return true;
        }
        match tokio::time::timeout(
            self.attempt_timeout,
            self.actor_factory.activate_virtual_actor(ctx, actor_id),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(
                tenant_id = %registration.tenant_id,
                namespace = %registration.namespace,
                %error,
                "Failed to activate virtual actor for reminder"
            ),
            Err(_) => {
                tracing::warn!(
                    tenant_id = %registration.tenant_id,
                    namespace = %registration.namespace,
                    "Timed out activating virtual actor for reminder"
                );
                return false;
            }
        }
        true
    }

    /// Sends the fired message. On a failure or a timeout the lease stays, so the reminder
    /// reappears when it expires; a target that does not exist is reported apart, because it
    /// never will succeed.
    async fn send_fired(
        &self,
        ctx: &RequestContext,
        registration: &ReminderRegistration,
        now: SystemTime,
    ) -> SendOutcome {
        let sent = tokio::time::timeout(
            self.attempt_timeout,
            self.actor_service.send(
                ctx,
                &registration.actor_id,
                fired_message(registration, now),
            ),
        )
        .await;
        match sent {
            Ok(Ok(_)) => SendOutcome::Sent,
            Ok(Err(ActorSendError::NotFound(error))) => {
                tracing::warn!(
                    tenant_id = %registration.tenant_id,
                    namespace = %registration.namespace,
                    %error,
                    "Reminder target actor not found"
                );
                SendOutcome::ActorGone
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    tenant_id = %registration.tenant_id,
                    namespace = %registration.namespace,
                    code = ?error.code(),
                    %error,
                    "Failed to send reminder message"
                );
                SendOutcome::Failed
            }
            Err(_) => {
                tracing::warn!(
                    tenant_id = %registration.tenant_id,
                    namespace = %registration.namespace,
                    "Timed out sending reminder message"
                );
                SendOutcome::Failed
            }
        }
    }

    /// Records the delivery and then reschedules the reminder, or retires it when it was
    /// one-shot, reached `max_occurrences` or has no representable next fire time. Both writes
    /// are compare-and-set on the lease, so a lost lease leaves the new owner's state intact.
    async fn advance(
        &self,
        ctx: &RequestContext,
        mut reminder: ReminderState,
        now: SystemTime,
        lease_ms: u64,
    ) {
        let Some(registration) = reminder.registration.clone() else {
            return;
        };
        reminder.fire_count = reminder.fire_count.saturating_add(1);
        // The claim counted this attempt; success clears the streak in the same write.
        reminder.delivery_attempts = 0;
        reminder.last_fired = Some(prost_types::Timestamp::from(now));

        let next_fire = next_fire_after(now, &registration, reminder.fire_count);
        // Both writes are compare-and-set on `lease_ms`: a lost lease leaves the new owner's
        // state intact.
        let result = match next_fire {
            Some(next_fire) => {
                reminder.next_fire_time = Some(prost_types::Timestamp::from(next_fire));
                self.storage
                    .update_reminder_if_matches(ctx, &reminder, lease_ms)
                    .await
            }
            None => {
                self.storage
                    .unregister_reminder_if_matches(
                        ctx,
                        &registration.actor_id,
                        &registration.reminder_name,
                        lease_ms,
                    )
                    .await
            }
        };
        log_advance_result(&registration, result);
    }

    /// Counts a failed attempt and retires the reminder once it was the last allowed one. The
    /// claim already counted the attempt (`attempts` is the count before it), and its lease is
    /// still in place, so otherwise the reminder reappears when the lease expires.
    async fn fail(
        &self,
        ctx: &RequestContext,
        registration: &ReminderRegistration,
        attempts: u32,
        lease_ms: u64,
    ) {
        record(registration, Outcome::Failed);
        let failed = attempts.saturating_add(1);
        if failed >= MAX_DELIVERY_ATTEMPTS {
            self.retire(
                ctx,
                registration,
                lease_ms,
                format!("{failed} failed delivery attempts"),
            )
            .await;
        } else {
            tracing::debug!(
                tenant_id = %registration.tenant_id,
                namespace = %registration.namespace,
                failed,
                retry_in_secs = lease_for(failed).as_secs(),
                "Reminder delivery failed, retrying after the lease expires"
            );
        }
    }

    /// Deletes a reminder that will not be delivered again, if it is still at `expected_ms`,
    /// and counts it as retired.
    async fn retire(
        &self,
        ctx: &RequestContext,
        registration: &ReminderRegistration,
        expected_ms: u64,
        reason: String,
    ) {
        match self
            .storage
            .unregister_reminder_if_matches(
                ctx,
                &registration.actor_id,
                &registration.reminder_name,
                expected_ms,
            )
            .await
        {
            Ok(true) => {
                // Never the callback payload: it is caller data.
                tracing::warn!(
                    tenant_id = %registration.tenant_id,
                    namespace = %registration.namespace,
                    actor_id = %registration.actor_id,
                    reminder_name = %registration.reminder_name,
                    %reason,
                    "Retired undeliverable reminder"
                );
                record(registration, Outcome::Retired);
            }
            Ok(false) => tracing::debug!(
                tenant_id = %registration.tenant_id,
                namespace = %registration.namespace,
                "Reminder changed before it could be retired"
            ),
            Err(error) => tracing::warn!(
                tenant_id = %registration.tenant_id,
                namespace = %registration.namespace,
                %error,
                "Failed to retire undeliverable reminder"
            ),
        }
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn fired_message(registration: &ReminderRegistration, now: SystemTime) -> Message {
    let fired = ReminderFired {
        actor_id: registration.actor_id.clone(),
        reminder_name: registration.reminder_name.clone(),
        fired_at: Some(prost_types::Timestamp::from(now)),
        callback_data: registration.callback_data.clone(),
    };
    let headers = HashMap::from([
        ("type".to_string(), "ReminderFired".to_string()),
        (
            "reminder_name".to_string(),
            registration.reminder_name.clone(),
        ),
    ]);
    Message {
        id: ulid::Ulid::new().to_string(),
        payload: prost::Message::encode_to_vec(&fired),
        message_type: "ReminderFired".to_string(),
        headers,
        receiver_id: registration.actor_id.clone(),
        sender_id: String::new(),
        ..Default::default()
    }
}

/// The one reminder dispatcher of a node: owns the polling task and its shutdown.
///
/// Created once, after the services it delivers through exist, and held by the service
/// locator. Dropping it signals the task to stop; [`shutdown`](Self::shutdown) additionally
/// waits for it.
///
/// The `wake` handle is created by the caller and shared with `ReminderFacetFactory`, so the
/// facets can be built before the service starts: a wake raised earlier is stored and makes
/// the first poll run at once.
///
/// # Examples
/// ```no_run
/// # use plexspaces_journaling::ReminderService;
/// # use plexspaces_service_traits::{ActorFactory, ActorService, ActorStateChecker, JournalStorage};
/// # use std::sync::Arc;
/// # use tokio::sync::Notify;
/// # async fn example(
/// #     storage: Arc<dyn JournalStorage>,
/// #     actor_service: Arc<dyn ActorService>,
/// #     state_checker: Arc<dyn ActorStateChecker>,
/// #     actor_factory: Arc<dyn ActorFactory>,
/// # ) {
/// let wake = Arc::new(Notify::new()); // also handed to `ReminderFacetFactory`
/// let service = ReminderService::start(storage, actor_service, state_checker, actor_factory, wake);
/// service.shutdown().await;
/// # }
/// ```
pub struct ReminderService {
    wake: Arc<Notify>,
    stop: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ReminderService {
    /// Starts the polling task on the current Tokio runtime. `wake` makes the service poll
    /// now instead of at the next tick; wakes coalesce.
    pub fn start(
        storage: Arc<dyn JournalStorage>,
        actor_service: Arc<dyn ActorService>,
        actor_state_checker: Arc<dyn ActorStateChecker>,
        actor_factory: Arc<dyn ActorFactory>,
        wake: Arc<Notify>,
    ) -> Arc<Self> {
        Self::start_with_interval(
            storage,
            actor_service,
            actor_state_checker,
            actor_factory,
            wake,
            POLL_INTERVAL,
        )
    }

    /// [`start`](Self::start) with an explicit tick, so tests can make the wake-up the only
    /// thing that can trigger a poll.
    pub(crate) fn start_with_interval(
        storage: Arc<dyn JournalStorage>,
        actor_service: Arc<dyn ActorService>,
        actor_state_checker: Arc<dyn ActorStateChecker>,
        actor_factory: Arc<dyn ActorFactory>,
        wake: Arc<Notify>,
        poll_interval: Duration,
    ) -> Arc<Self> {
        let dispatcher =
            ReminderDispatcher::new(storage, actor_service, actor_state_checker, actor_factory);
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(run(dispatcher, wake.clone(), stopped, poll_interval));
        Arc::new(Self {
            wake,
            stop,
            task: Mutex::new(Some(task)),
        })
    }

    /// The handle this service was started with: notifying it makes the service poll now.
    pub fn wake_handle(&self) -> Arc<Notify> {
        self.wake.clone()
    }

    /// Stops the polling task, abandoning deliveries in flight (their leases expire and the
    /// reminders are retried), and waits for it to end.
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            if let Err(error) = task.await {
                tracing::error!(%error, "Reminder service task failed");
            }
        }
    }
}

impl Drop for ReminderService {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// Polls until `stopped` turns true or its sender is dropped.
async fn run(
    dispatcher: Arc<ReminderDispatcher>,
    wake: Arc<Notify>,
    mut stopped: watch::Receiver<bool>,
    poll_interval: Duration,
) {
    let mut ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + poll_interval, poll_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        // Dropping the pass on shutdown aborts the deliveries it spawned.
        let report = tokio::select! {
            _ = stopped.wait_for(|stop| *stop) => return,
            report = dispatcher.poll_once() => report,
        };
        if report.has_backlog() {
            continue;
        }
        tokio::select! {
            _ = stopped.wait_for(|stop| *stop) => return,
            _ = ticker.tick() => {}
            _ = wake.notified() => {}
        }
    }
}

#[cfg(all(test, feature = "sqlite-backend"))]
#[path = "reminder_service_tests.rs"]
mod tests;
