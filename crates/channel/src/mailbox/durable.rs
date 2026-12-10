// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Background tasks that make a mailbox durable (SQLite, Postgres, Redis, Kafka, SQS).
//!
//! # Pipeline
//! ```text
//! enqueue -> MessageQueue (staging: ordering, backpressure, overwrite)
//!         -> writer task -> Channel::send          (persist)
//!         -> pump task   -> Channel::try_receive   (claim; also recovers earlier runs)
//!                        -> bounded lane -> actor -> Mailbox::ack_message / nack_message
//! ```
//! In-memory mailboxes do not run any of this; their receiver pops the queue directly.
//!
//! # At-least-once delivery
//! The pump never acknowledges a message. `Channel::try_receive` *claims* it for the channel's
//! visibility timeout; the actor loop acks it after processing succeeded
//! ([`Mailbox::ack_message`](crate::mailbox::Mailbox::ack_message)) or nacks it after a failure, and the
//! channel then requeues it or dead-letters it per its retry policy. A message whose processing
//! never finished - the node crashed, the actor was aborted - stays claimed until the visibility
//! timeout and is then delivered again. Handlers therefore see a message at least once and must
//! be idempotent; with an idempotency store a redelivered message whose key already completed is
//! acked and skipped here without running the handler.
//!
//! # Wake-ups, not polling
//! The writer waits on the queue's `available` notification. The pump waits on [`DurableLink`]'s
//! wake-up, which the writer fires after each persisted message and `nack_message` fires when a
//! message is returned to the channel; they must not share the queue's `Notify`, because
//! `notify_one` wakes a single waiter and would starve the other. Tokio stores one permit, so a
//! wake-up between "channel empty" and "start waiting" is not lost.
//!
//! Two situations have no event to wait on, so the pump uses a bounded timer instead: a claim
//! that expires (a crashed consumer's messages become visible again silently) and a backend
//! *error*. While idle the pump re-reads after a delay that backs off from [`IDLE_MIN`] to a
//! ceiling of half the channel's visibility timeout (between [`IDLE_FLOOR`] and
//! [`IDLE_CEILING`]), and any wake-up resets it.
//!
//! # Idle load
//! An idle durable actor costs one backend read per idle delay, so thousands of idle actors would
//! turn into a steady stream of statements. Three things keep that small: the delay grows to the
//! ceiling (about 15 s with the default 30 s timeout, so an idle actor reads about four times a
//! minute), every delay is jittered by +-25 % so actors spawned together drift apart instead of
//! reading in lock-step, and a stopped mailbox ([`DurableLink::stop`]) reads no more. The
//! ceiling is also the worst-case extra latency before an *expired* claim is redelivered, which
//! is already a slow path (it only happens after a crash or a handler that outlived the timeout).
//! Backends whose `receive` blocks server-side (Redis, SQS long polling) could avoid the timer
//! entirely, but `Channel` does not say which do; see the tracker item on a blocking-receive
//! capability.
//!
//! # Back-pressure to the backend
//! The lane to the actor is bounded ([`PUMP_LANE_CAPACITY`]) and the pump claims only as many
//! messages as the lane has room for, so it never holds a claim it cannot hand over and a slow
//! actor leaves the backlog in the backend, unclaimed, instead of in memory.
//!
//! # Persist failures
//! `enqueue` returns once a message is staged, so a failure to persist it cannot be reported to
//! that caller. The writer therefore retries a failed `send` with bounded exponential backoff
//! ([`PERSIST_ATTEMPTS`] tries, [`BACKOFF_START`] up to [`BACKOFF_MAX`]), which rides out lock
//! contention and short outages. If the retries run out the message is dropped loudly (error log
//! and the `persist_failed` counter). A channel that reports *closed* can never succeed again, so
//! the writer records the failure on the [`DurableLink`], `enqueue` starts returning an error
//! instead of `Ok`, and anything still staged is discarded and counted.
//!
//! # Lifetime
//! Both tasks end on their own: the writer when the queue is closed and drained (the sending
//! `Mailbox` was dropped); the pump when the channel closed, the actor dropped its receiver, the
//! mailbox was shut down ([`DurableLink::stop`]), or the queue is closed, drained, and the
//! backend has nothing visible. Shutting a mailbox down stops its pump so that the actor's next
//! incarnation, which reads the same channel, does not compete with a pump feeding a lane nobody
//! reads. At most [`PUMP_LANE_CAPACITY`] claimed messages can sit in the old lane; like any
//! unsettled claim they are redelivered when the visibility timeout expires.

use crate::mailbox::dedup::Deduplicator;
use crate::mailbox::metrics::{Delivery, MailboxMetrics};
use crate::mailbox::queue::MessageQueue;
use crate::mailbox::tracked::tracked_key;
use crate::{Channel, ChannelError};
use plexspaces_proto::common::v1::Message as ProtoMessage;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};

/// Messages the pump may hold between the backend and the actor.
const PUMP_LANE_CAPACITY: usize = 16;
/// Most messages requested from the backend per read.
const PUMP_BATCH: usize = 32;
/// How long a failed message stays hidden before its next delivery: the shared retry backoff
/// (100 ms doubling to 30 s, jittered) by delivery count, so a message that keeps failing does
/// not spin the actor. Backends that cannot delay a redelivery ignore it.
pub(super) fn redelivery_backoff(delivery_count: u32) -> Duration {
    plexspaces_common::retry::compute_backoff(
        &plexspaces_common::retry::default_retry_policy(),
        delivery_count.saturating_add(1),
        &mut rand::thread_rng(),
    )
}

/// First idle re-read delay (before jitter).
const IDLE_MIN: Duration = Duration::from_millis(500);
/// Smallest idle ceiling, for channels with a very short visibility timeout.
const IDLE_FLOOR: Duration = Duration::from_secs(1);
/// Largest idle re-read delay, whatever the visibility timeout.
const IDLE_CEILING: Duration = Duration::from_secs(30);
/// Idle delays are scaled by a factor in `1 - IDLE_JITTER ..= 1 + IDLE_JITTER`.
const IDLE_JITTER: f64 = 0.25;
/// Visibility timeout assumed when the channel config leaves it unset (matches the channel).
const DEFAULT_VISIBILITY: Duration = Duration::from_secs(30);
/// First delay after a failed backend call; doubles up to [`BACKOFF_MAX`].
const BACKOFF_START: Duration = Duration::from_millis(5);
const BACKOFF_MAX: Duration = Duration::from_secs(1);
/// Tries the writer makes to persist one message before it gives up on it.
const PERSIST_ATTEMPTS: u32 = 8;

/// State the pump shares with the mailbox's `ack_message` / `nack_message`.
pub(crate) struct DurableLink {
    /// Ids claimed by the pump and not yet acked or nacked. A copy the backend hands out again
    /// while one is still held (the handler outlived the visibility timeout) is dropped, so the
    /// actor never processes two copies of one message.
    in_flight: Mutex<HashSet<String>>,
    wake: Notify,
    /// Why the channel can no longer persist (it was closed); set once by the writer. `enqueue`
    /// refuses new work while this is set instead of accepting messages that cannot be saved.
    failure: Mutex<Option<String>>,
    /// Set to true by [`DurableLink::stop`]; the pump then reads no more.
    stopped: watch::Sender<bool>,
}

impl DurableLink {
    fn new() -> Self {
        Self {
            in_flight: Mutex::new(HashSet::new()),
            wake: Notify::new(),
            failure: Mutex::new(None),
            stopped: watch::Sender::new(false),
        }
    }

    /// Record `id` as held; false when a copy is already held.
    fn begin(&self, id: &str) -> bool {
        self.in_flight.lock().unwrap_or_else(PoisonError::into_inner).insert(id.to_string())
    }

    /// Release `id` after it was acked, nacked, or discarded; true when the pump had claimed it.
    ///
    /// False means the message never came from the channel (a control message, or one already
    /// settled), so there is no channel claim to ack or nack.
    pub(crate) fn finish(&self, id: &str) -> bool {
        self.in_flight.lock().unwrap_or_else(PoisonError::into_inner).remove(id)
    }

    /// Why the channel cannot persist any more, if it cannot.
    pub(crate) fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn fail(&self, reason: String) {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
    }

    /// Stop the pump (the mailbox is shut down); messages it already holds stay claimed until
    /// settled or their visibility timeout passes.
    pub(crate) fn stop(&self) {
        self.stopped.send_replace(true);
    }

    /// Make the pump read the backend now (a message was persisted or returned to it).
    pub(crate) fn wake_pump(&self) {
        self.wake.notify_one();
    }
}

/// Everything the durable tasks share with the mailbox.
pub(crate) struct Wiring {
    pub queue: Arc<MessageQueue>,
    pub channel: Arc<dyn Channel>,
    pub channel_name: String,
    pub dedup: Option<Arc<Deduplicator>>,
    pub metrics: Arc<MailboxMetrics>,
}

/// Start the writer and pump tasks; returns the lane the actor reads and the shared link.
pub(crate) fn spawn(wiring: Wiring) -> (mpsc::Receiver<ProtoMessage>, Arc<DurableLink>) {
    let link = Arc::new(DurableLink::new());
    let (lane_tx, lane_rx) = mpsc::channel(PUMP_LANE_CAPACITY);
    tokio::spawn(run_writer(
        Arc::clone(&wiring.queue),
        Arc::clone(&wiring.channel),
        wiring.channel_name.clone(),
        Arc::clone(&link),
        Arc::clone(&wiring.metrics),
    ));
    let pump = Pump {
        depth: wiring.queue.depth_counter(),
        queue: wiring.queue,
        channel: wiring.channel,
        lane: lane_tx,
        link: Arc::clone(&link),
        dedup: wiring.dedup,
        metrics: wiring.metrics,
    };
    tokio::spawn(pump.run());
    (lane_rx, link)
}

async fn run_writer(
    queue: Arc<MessageQueue>,
    channel: Arc<dyn Channel>,
    channel_name: String,
    link: Arc<DurableLink>,
    metrics: Arc<MailboxMetrics>,
) {
    while let Some(mut message) = queue.next_for_persistence().await {
        if link.failure().is_some() {
            // The channel is gone for good; `enqueue` already refuses new work, this drains
            // what was staged before the failure so shutdown does not wait on it.
            metrics.persist_failed();
            queue.finish_persistence();
            continue;
        }
        message.channel.clone_from(&channel_name);
        if message.id.is_empty() {
            // Acknowledgement is by id, so a persisted message must have one.
            message.id = ulid::Ulid::new().to_string();
        }
        if persist(channel.as_ref(), message, &link, &metrics).await {
            link.wake_pump();
        }
        queue.finish_persistence();
    }
    // Wake the pump so it can observe the closed queue and finish.
    link.wake_pump();
}

/// Persist `message`, retrying transient failures; true when it is in the backend.
async fn persist(channel: &dyn Channel, message: ProtoMessage, link: &DurableLink, metrics: &MailboxMetrics) -> bool {
    let id = message.id.clone();
    let mut pending = Some(message);
    let mut backoff = BACKOFF_START;
    for attempt in 1..=PERSIST_ATTEMPTS {
        let last = attempt == PERSIST_ATTEMPTS;
        // `send` consumes the message, so every try but the last sends a copy.
        let try_message = if last { pending.take() } else { pending.clone() };
        match channel.send(try_message.expect("the message is kept until the last attempt")).await {
            Ok(_) => return true,
            Err(ChannelError::ChannelClosed(name)) => {
                let reason = format!("channel '{name}' is closed");
                tracing::error!(message_id = %id, %reason, "mailbox writer cannot persist; refusing further messages");
                link.fail(reason);
                break;
            }
            Err(e) if last => {
                tracing::error!(message_id = %id, error = %e, attempts = PERSIST_ATTEMPTS, "mailbox writer gave up persisting a message; it is lost");
            }
            Err(e) => {
                tracing::warn!(message_id = %id, error = %e, attempt, "mailbox writer could not persist message; retrying");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
    }
    metrics.persist_failed();
    false
}

/// Doubling idle delay between [`IDLE_MIN`] and a ceiling.
struct IdleDelay {
    next: Duration,
    ceiling: Duration,
}

impl IdleDelay {
    fn for_channel(channel: &dyn Channel) -> Self {
        let visibility = channel
            .get_config()
            .visibility_timeout
            .as_ref()
            .and_then(|d| Duration::try_from(*d).ok())
            .filter(|d| !d.is_zero())
            .unwrap_or(DEFAULT_VISIBILITY);
        let ceiling = (visibility / 2).clamp(IDLE_FLOOR, IDLE_CEILING);
        Self { next: IDLE_MIN.min(ceiling), ceiling }
    }

    /// The next base delay (doubling, capped at the ceiling).
    fn take(&mut self) -> Duration {
        let current = self.next;
        self.next = (self.next * 2).min(self.ceiling);
        current
    }

    fn reset(&mut self) {
        self.next = IDLE_MIN.min(self.ceiling);
    }
}

/// `base` scaled by a factor in `1 - IDLE_JITTER ..= 1 + IDLE_JITTER`; `unit` is uniform in
/// `0.0..1.0`. Takes the random draw as an argument so the arithmetic is testable.
fn jittered(base: Duration, unit: f64) -> Duration {
    base.mul_f64(1.0 - IDLE_JITTER + 2.0 * IDLE_JITTER * unit)
}

struct Pump {
    queue: Arc<MessageQueue>,
    channel: Arc<dyn Channel>,
    lane: mpsc::Sender<ProtoMessage>,
    /// Queue depth counter: incremented for each message placed on the lane.
    depth: Arc<AtomicUsize>,
    link: Arc<DurableLink>,
    dedup: Option<Arc<Deduplicator>>,
    metrics: Arc<MailboxMetrics>,
}

impl Pump {
    async fn run(self) {
        let mut idle = IdleDelay::for_channel(self.channel.as_ref());
        let mut backoff = BACKOFF_START;
        let mut stop = self.link.stopped.subscribe();
        loop {
            if *stop.borrow() {
                return;
            }
            // Claim only what the lane can take: wait for room, then size the read to it.
            let permit = tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => return,
                permit = self.lane.reserve() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            let room = self.lane.capacity() + 1;
            drop(permit);
            match self.channel.try_receive(room.min(PUMP_BATCH) as u32).await {
                Ok(batch) if !batch.is_empty() => {
                    backoff = BACKOFF_START;
                    match self.forward(batch).await {
                        None => return,
                        Some(true) => idle.reset(),
                        Some(false) => self.wait_for_wake(&mut idle, &mut stop).await,
                    }
                }
                Ok(_) => {
                    backoff = BACKOFF_START;
                    if self.queue.is_closed_and_drained() {
                        return;
                    }
                    self.wait_for_wake(&mut idle, &mut stop).await;
                }
                Err(ChannelError::ChannelClosed(_)) => return,
                Err(e) => {
                    tracing::warn!(error = %e, "mailbox pump could not read from backend; retrying");
                    tokio::select! {
                        _ = stop.wait_for(|stopped| *stopped) => return,
                        () = tokio::time::sleep(jittered(backoff, rand::random())) => {}
                    }
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }
    }

    /// Sleep until woken, stopped, or the (jittered) idle delay - a visibility timeout may have
    /// expired by then - passes.
    async fn wait_for_wake(&self, idle: &mut IdleDelay, stop: &mut watch::Receiver<bool>) {
        tokio::select! {
            () = self.link.wake.notified() => idle.reset(),
            _ = stop.wait_for(|stopped| *stopped) => {}
            () = tokio::time::sleep(jittered(idle.take(), rand::random())) => {}
        }
    }

    /// Put claimed messages on the lane. `None` when the actor dropped its receiver; otherwise
    /// whether at least one message reached the actor.
    async fn forward(&self, batch: Vec<ProtoMessage>) -> Option<bool> {
        let mut delivered = false;
        for message in batch {
            if !self.admit(&message).await {
                continue;
            }
            let outcome = if message.delivery_count > 0 { Delivery::Redelivered } else { Delivery::Delivered };
            let id = message.id.clone();
            self.depth.fetch_add(1, Ordering::Relaxed);
            if self.lane.send(message).await.is_err() {
                self.depth.fetch_sub(1, Ordering::Relaxed);
                self.link.finish(&id);
                return None;
            }
            self.metrics.delivery(outcome);
            delivered = true;
        }
        Some(delivered)
    }

    /// Decide whether a claimed message goes to the actor.
    async fn admit(&self, message: &ProtoMessage) -> bool {
        if !self.link.begin(&message.id) {
            self.metrics.delivery(Delivery::SkippedInFlight);
            return false;
        }
        let completed = match (&self.dedup, tracked_key(message)) {
            (Some(dedup), Some(key)) => dedup.is_completed(key).await,
            _ => false,
        };
        if completed {
            // Processed before the crash that caused this redelivery: acknowledge, do not rerun.
            if let Err(e) = self.channel.ack(&message.id).await {
                tracing::warn!(error = %e, message_id = %message.id, "could not ack an already-completed message");
            }
            self.link.finish(&message.id);
            self.metrics.delivery(Delivery::SkippedCompleted);
        }
        !completed
    }
}

#[cfg(test)]
mod tests;
