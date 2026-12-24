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

//! Outbox relay: drain loop that reads from a channel and sends messages
//! to target actors at AIMD-controlled concurrency.
//!
//! Bridges the outbox channel (durable storage) to actual actor delivery.
//! Dequeues batches, acquires concurrency permits, sends via actor messaging,
//! then ack/nack based on outcome. RESOURCE_EXHAUSTED responses trigger
//! multiplicative decrease on the concurrency limiter.
//!
//! Runs as an async task; caller owns the lifecycle via `stop()` + handle await.
//!
//! ## Claims are leases
//! `try_receive` *claims* each message for the channel's visibility timeout; a message not acked
//! or nacked by then is redelivered, and a late settle fails. The relay delivers a claimed batch
//! one message after another, so a batch whose deliveries add up to more than the timeout would
//! deliver its tail twice. Three rules keep the batch inside its lease:
//! - **Sizing**: after the first batch (a single message, to measure) the relay claims at most
//!   as many messages as fit in half the timeout at the observed average delivery time, so a
//!   slow receiver gets small batches instead of expiring claims.
//! - **Batched acks**: delivered messages are acked with one `ack_many`, flushed at least every
//!   quarter of the timeout, so the claims of delivered messages stay live until acked; a crash
//!   in between redelivers only what was not yet flushed.
//! - **Abandoning**: a batch that still outlives half the timeout (the receiver slowed down
//!   mid-batch) stops delivering; the untouched messages are not nacked (a nack burns channel
//!   retry budget and would fail on an expired claim anyway) but left to be redelivered when
//!   their claims expire, and the estimate is corrected so the next batch is smaller.
//!
//! ## Order
//! A destination sees its messages in send order, also across failures. A delivery that fails and
//! is retried ends the batch: the messages behind it are requeued with the same delay and the
//! relay holds (no claim) until that delay passes or [`OutboxRelay::release_hold`] says the
//! destination is back. An enqueue does not end the hold, or a later message would overtake the
//! failed one. One stuck message therefore holds up the ones behind it until it succeeds or is
//! dead-lettered, and the requeue of an unattempted message counts against its retry budget.
//!
//! ## Idle waits
//! When a read finds nothing (or fails) the relay waits for a wake-up ([`OutboxRelay::wake`]:
//! an enqueue, or a destination coming back) and otherwise re-reads after a delay that starts at
//! the configured `relay_interval_ms` (a floor, not a period) and doubles up to the idle
//! ceiling, resetting on work. A lost wake therefore costs latency, never a message. When the
//! limiter has no permits free the wait is the short fixed interval instead: permits come back
//! when deliveries end, not on a wake.
//!
//! ## Permits and retries
//! Permits are taken *before* claiming, one per message to claim, so a claimed message always
//! has a permit and nothing is ever returned to the channel just because the limiter was busy.
//! Permits left unused are released without moving the AIMD limit. A message's attempt number
//! is the channel's `delivery_count + 1`: the channel counts every nack (requeue) and every lease
//! expiry, so there is a single retry budget, and the relay's `RetryPolicy` only decides whether
//! the next nack requeues or dead-letters.

use crate::outbox::concurrency_limiter::{ConcurrencyLimiter, Permit};
use crate::outbox::metrics::{scope_from_context, RelayMetrics};
use crate::wake::{self, AdaptiveIdle};
use crate::{visibility_timeout_from_config, Channel, ChannelError, ChannelResult};
use plexspaces_common::retry::{compute_backoff, default_outbox_retry_policy, should_retry};
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::{Message, RetryPolicy};
use plexspaces_proto::outbox::v1::OutboxConfig;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{watch, Notify};
use tokio::time::{sleep, Duration, Instant};

/// Sentinel matched in the WASM outbox host and mapped to [`DeliveryError::Capacity`]; it is also
/// the prefix of that variant's display text, so string-typed dispatch errors round-trip.
pub const RESOURCE_EXHAUSTED: &str = "RESOURCE_EXHAUSTED";

const DEFAULT_RELAY_INTERVAL_MS: u64 = 50;
const DEFAULT_RELAY_BATCH_SIZE: u64 = 100;

/// Typed delivery error for AIMD feedback.
#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    /// Receiver at capacity (mailbox full). Triggers AIMD multiplicative decrease.
    #[error("RESOURCE_EXHAUSTED: {message} (retry_after_ms={retry_after_ms})")]
    Capacity {
        /// Human-readable reason reported by the receiver.
        message: String,
        /// Receiver's suggested delay before the next attempt, in milliseconds.
        retry_after_ms: u64,
    },
    /// Transient failure. AIMD limit unchanged — not a congestion signal.
    #[error("{0}")]
    Transient(String),
}

/// Callback trait for delivering messages to target actors.
/// Abstracts away the ActorRef/messaging layer for testability.
#[async_trait::async_trait]
pub trait MessageDelivery: Send + Sync {
    /// Deliver a message to its target. Returns `Ok(())` on success,
    /// `Err(DeliveryError::Capacity)` on mailbox-full (drives AIMD decrease),
    /// `Err(DeliveryError::Transient)` for other failures (AIMD unchanged).
    async fn deliver(&self, message: &Message) -> Result<(), DeliveryError>;
}

/// Runtime statistics for the relay.
#[derive(Debug, Default)]
pub struct RelayStats {
    /// Messages successfully delivered.
    pub delivered: AtomicU64,
    /// Messages that failed delivery (after retries).
    pub failed: AtomicU64,
    /// Messages sent to dead-letter queue.
    pub dead_lettered: AtomicU64,
    /// Current number of pending messages in channel.
    pub pending: AtomicU64,
}

/// Outbox relay that drains a channel and delivers messages via AIMD concurrency control.
pub struct OutboxRelay {
    channel: Arc<dyn Channel>,
    limiter: Arc<ConcurrencyLimiter>,
    delivery: Arc<dyn MessageDelivery>,
    retry_policy: RetryPolicy,
    relay_interval: Duration,
    batch_size: u64,
    /// Share of the channel's visibility timeout a claimed batch may spend being delivered.
    lease_budget: Duration,
    /// Longest an idle relay waits before re-reading (see "Idle waits" in the module docs).
    idle_ceiling: Duration,
    /// Rung when work may be available now: an enqueue or a destination that came back.
    wake: Notify,
    /// Rung when a destination came back: ends the hold a failed delivery put the relay in.
    release_hold: Notify,
    /// True while `run` is looping (informational; `stop_signal` is what ends it).
    running: AtomicBool,
    /// Latched by `stop()`: a stop requested before `run` starts still ends it at once, and a
    /// sleeping relay wakes immediately instead of finishing its interval.
    stop_signal: watch::Sender<bool>,
    stats: Arc<RelayStats>,
    // Resolved once at construction so the delivery path does no label work.
    metrics: RelayMetrics,
}

impl OutboxRelay {
    /// Create a relay for the tenant scope of `ctx` from config and dependencies.
    ///
    /// Only the tenant and namespace are copied out of `ctx`; the context is not retained.
    /// `limiter` must belong to the same scope: a relay pacing itself with another tenant's
    /// limiter would let that tenant's rejections throttle this one.
    ///
    /// # Errors
    /// `ChannelError::InvalidConfiguration` when `ctx` has an empty tenant or `limiter` was
    /// built for a different scope.
    pub fn new(
        ctx: &RequestContext,
        config: &OutboxConfig,
        channel: Arc<dyn Channel>,
        limiter: Arc<ConcurrencyLimiter>,
        delivery: Arc<dyn MessageDelivery>,
    ) -> ChannelResult<Self> {
        let scope = scope_from_context(ctx)?;
        if limiter.scope() != &scope {
            return Err(ChannelError::InvalidConfiguration(format!(
                "outbox relay scope {}/{} does not match its limiter's scope {}/{}",
                scope.tenant_id,
                scope.namespace,
                limiter.scope().tenant_id,
                limiter.scope().namespace
            )));
        }
        let retry_policy = config
            .retry_policy
            .clone()
            .unwrap_or_else(default_outbox_retry_policy);
        let interval_ms = if config.relay_interval_ms == 0 {
            DEFAULT_RELAY_INTERVAL_MS
        } else {
            config.relay_interval_ms
        };
        let batch = if config.relay_batch_size == 0 {
            DEFAULT_RELAY_BATCH_SIZE
        } else {
            config.relay_batch_size
        };
        let lease_budget = visibility_timeout_from_config(channel.get_config())? / 2;
        let idle_ceiling = AdaptiveIdle::for_visibility(lease_budget * 2).ceiling();
        Ok(Self {
            channel,
            limiter,
            delivery,
            retry_policy,
            relay_interval: Duration::from_millis(interval_ms),
            batch_size: batch,
            lease_budget,
            idle_ceiling,
            wake: Notify::new(),
            release_hold: Notify::new(),
            running: AtomicBool::new(false),
            stop_signal: watch::Sender::new(false),
            stats: Arc::new(RelayStats::default()),
            metrics: RelayMetrics::new(&scope),
        })
    }

    /// Get a reference to the relay stats.
    pub fn stats(&self) -> &Arc<RelayStats> {
        &self.stats
    }

    /// Get a reference to the limiter.
    pub fn limiter(&self) -> &Arc<ConcurrencyLimiter> {
        &self.limiter
    }

    /// Caps the idle wait (default: half the visibility timeout, between 1 s and 30 s). A ceiling
    /// below the relay interval is raised to it.
    pub fn with_idle_ceiling(mut self, ceiling: Duration) -> Self {
        self.idle_ceiling = ceiling;
        self
    }

    /// Wake an idle relay now. Safe from any task; a wake before the relay waits is kept, so one
    /// that races the "channel empty" read is not lost.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// End the hold after a failed delivery now: the destination is reachable again, so the
    /// retry delay no longer applies. A call while no hold is on is kept for the next one.
    pub fn release_hold(&self) {
        self.release_hold.notify_one();
    }

    /// True while [`OutboxRelay::run`] is looping.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Stop the relay loop. Safe to call before `run` starts (the loop then ends immediately) and
    /// from any task; the batch being delivered finishes first. A stopped relay stays stopped.
    pub fn stop(&self) {
        self.stop_signal.send_replace(true);
    }

    /// Run the relay loop. Call this from a spawned tokio task.
    /// Returns when `stop()` is called.
    pub async fn run(&self) {
        let mut stop = self.stop_signal.subscribe();
        if *stop.borrow() {
            return;
        }
        self.running.store(true, Ordering::Release);
        tracing::info!(
            batch_size = self.batch_size,
            interval_ms = self.relay_interval.as_millis() as u64,
            lease_budget_ms = self.lease_budget.as_millis() as u64,
            "OutboxRelay started"
        );

        let mut latency = DeliveryLatency::default();
        let mut idle = AdaptiveIdle::new(self.relay_interval, self.idle_ceiling);
        while !*stop.borrow() {
            let mut permits = self.reserve_permits(latency.batch_for(self.lease_budget));
            if permits.is_empty() {
                self.pause(&mut stop).await;
                continue;
            }
            match self.channel.try_receive(permits.len() as u32).await {
                Ok(messages) if messages.is_empty() => {
                    self.stats.pending.store(0, Ordering::Release);
                    self.metrics.pending.set(0.0);
                    drop(permits);
                    wake::wait_for_wake(&mut idle, &self.wake, &mut stop).await;
                }
                Ok(messages) => {
                    let count = messages.len() as u64;
                    self.stats.pending.store(count, Ordering::Release);
                    self.metrics.pending.set(count as f64);
                    let hold = self
                        .deliver_batch(messages, &mut permits, &mut latency)
                        .await;
                    idle.reset();
                    if let Some(delay) = hold {
                        self.hold(delay, &mut stop).await;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "OutboxRelay channel receive error");
                    drop(permits);
                    wake::wait_for_wake(&mut idle, &self.wake, &mut stop).await;
                }
            }
        }

        self.running.store(false, Ordering::Release);
        tracing::info!("OutboxRelay stopped");
    }

    /// Wait out the retry delay of a failed delivery before claiming again, or less if the relay
    /// is stopped or the destination came back. An enqueue does not end it: a later message must
    /// not overtake the one that failed.
    ///
    /// A release ends the hold early and makes everything due here, in the relay that owns the
    /// order: the release may have come before the failed message's own retry delay was written
    /// (it arrives while that delivery is in flight), and a head still deferred would let the
    /// messages behind it, which are due, overtake it.
    async fn hold(&self, delay: Duration, stop: &mut watch::Receiver<bool>) {
        let released = tokio::select! {
            () = sleep(delay) => false,
            () = self.release_hold.notified() => true,
            _ = stop.wait_for(|stopped| *stopped) => false,
        };
        if released {
            match self.channel.expedite().await {
                Ok(_) | Err(ChannelError::NotSupported(_)) => {}
                Err(e) => tracing::warn!(error = %e, "OutboxRelay cannot make the held messages due"),
            }
        }
    }

    /// Sleep one relay interval, or less if the relay is stopped meanwhile. Used only while the
    /// limiter has no free permit.
    async fn pause(&self, stop: &mut watch::Receiver<bool>) {
        tokio::select! {
            () = sleep(self.relay_interval) => {}
            _ = stop.wait_for(|stopped| *stopped) => {}
        }
    }

    /// Take up to `wanted` permits (at most the batch size) so each message to claim has one.
    fn reserve_permits(&self, wanted: u64) -> Vec<Permit<'_>> {
        let wanted = wanted.min(self.batch_size);
        let mut permits = Vec::new();
        while (permits.len() as u64) < wanted {
            let Some(permit) = self.limiter.try_acquire() else {
                break;
            };
            permits.push(permit);
        }
        permits
    }

    /// Deliver a claimed batch in order while it is inside its lease, then record how long a
    /// delivery took so the next claim is sized to it.
    ///
    /// A delivery that fails and is retried ends the batch: the messages behind it are requeued
    /// with the same delay and the delay is returned, so the caller holds the relay until the
    /// failed message is due again. That keeps the destination's order across a failure, at the
    /// price that one stuck message holds up the ones behind it until it succeeds or is
    /// dead-lettered.
    async fn deliver_batch(
        &self,
        messages: Vec<Message>,
        permits: &mut Vec<Permit<'_>>,
        latency: &mut DeliveryLatency,
    ) -> Option<Duration> {
        // A release for a destination that was healthy then is stale now: it must not cut the
        // hold of a failure that has not happened yet.
        let _ = tokio::time::timeout(Duration::ZERO, self.release_hold.notified()).await;
        let claimed_at = Instant::now();
        let total = messages.len();
        let mut delivered = 0usize;
        // Delivered ids are acked together: one database write per batch instead of per message.
        // They are flushed at least every half lease budget so a slow receiver cannot let the
        // claims of already delivered messages expire; a crash before a flush redelivers them,
        // like any other at-least-once failure window.
        let mut to_ack = Vec::with_capacity(total);
        let mut last_flush = claimed_at;
        let mut hold = None;
        let mut messages = messages.into_iter();
        // Anything claimed but not tried goes back untouched (same place in the queue, no
        // attempt counted), so the order survives and the retry budget is not spent.
        while let Some(msg) = messages.next() {
            if last_flush.elapsed() >= self.lease_budget / 2 {
                self.ack_delivered(&mut to_ack).await;
                last_flush = Instant::now();
            }
            if claimed_at.elapsed() >= self.lease_budget {
                // The claims of the rest are about to expire; see the module docs.
                let abandoned = (total - delivered) as u64;
                self.metrics.lease_abandoned.increment(abandoned);
                tracing::warn!(
                    abandoned,
                    "outbox batch outlived its lease; giving the rest back"
                );
                self.release(&msg.id, None).await;
                for behind in messages.by_ref() {
                    self.release(&behind.id, None).await;
                }
                break;
            }
            let permit = permits
                .pop()
                .expect("one permit was reserved per claimed message");
            match self.process_message(msg, permit).await {
                Settled::Delivered(id) => to_ack.push(id),
                Settled::DeadLettered => {}
                Settled::Retry(delay) => {
                    for behind in messages.by_ref() {
                        self.release(&behind.id, Some(delay)).await;
                    }
                    self.metrics.holds.increment(1);
                    hold = Some(delay);
                    break;
                }
            }
            delivered += 1;
        }
        self.ack_delivered(&mut to_ack).await;
        latency.observe(claimed_at.elapsed(), delivered);
        hold
    }

    /// Gives a claim back untouched, hidden for `delay` (the same delay as the failed message
    /// ahead of it, so a restarted relay cannot claim it first).
    async fn release(&self, msg_id: &str, delay: Option<Duration>) {
        self.metrics.released.increment(1);
        if let Err(e) = self.channel.release(msg_id, delay).await {
            tracing::warn!(msg_id = %msg_id, error = %e, "release failed; the claim expires instead");
        }
    }

    async fn requeue(&self, msg_id: &str, delay: Duration) {
        if let Err(e) = self.channel.nack(msg_id, true, Some(delay)).await {
            tracing::warn!(msg_id = %msg_id, error = %e, "nack/requeue failed");
        }
    }

    async fn ack_delivered(&self, delivered: &mut Vec<String>) {
        if delivered.is_empty() {
            return;
        }
        if let Err(e) = self.channel.ack_many(delivered).await {
            tracing::warn!(count = delivered.len(), error = %e, "ack failed after delivery");
        }
        delivered.clear();
    }

    /// Deliver one message under its permit, then requeue with backoff or dead-letter it on
    /// failure.
    async fn process_message(&self, msg: Message, permit: Permit<'_>) -> Settled {
        let msg_id = msg.id.clone();

        match self.delivery.deliver(&msg).await {
            Ok(()) => {
                self.metrics.delivered.increment(1);
                self.limiter.on_success(permit);
                self.stats.delivered.fetch_add(1, Ordering::Relaxed);
                return Settled::Delivered(msg_id);
            }
            Err(err) => {
                match &err {
                    DeliveryError::Capacity { .. } => {
                        self.metrics.backpressure.increment(1);
                        self.limiter.on_rejection(permit);
                    }
                    DeliveryError::Transient(_) => {
                        self.metrics.errors.increment(1);
                        self.limiter.on_success(permit);
                    }
                }

                let err_str = err.to_string();
                let attempt = msg.delivery_count + 1;
                tracing::debug!(msg_id = %msg_id, attempt, error = %err_str, "outbox delivery failed");
                if should_retry(&self.retry_policy, attempt, &err_str) {
                    let backoff = {
                        let mut rng = rand::thread_rng();
                        compute_backoff(&self.retry_policy, attempt, &mut rng)
                    };
                    self.metrics.retries.increment(1);
                    tracing::debug!(
                        msg_id = %msg_id,
                        attempt = attempt,
                        backoff_ms = backoff.as_millis() as u64,
                        "nack with send_at delay"
                    );
                    self.requeue(&msg_id, backoff).await;
                    return Settled::Retry(backoff);
                } else {
                    self.metrics.dead_lettered.increment(1);
                    self.stats.failed.fetch_add(1, Ordering::Relaxed);
                    self.stats.dead_lettered.fetch_add(1, Ordering::Relaxed);
                    if let Err(e) = self.channel.nack(&msg_id, false, None).await {
                        tracing::warn!(msg_id = %msg_id, error = %e, "nack/dlq failed");
                    }
                }
            }
        }
        Settled::DeadLettered
    }
}

/// How one delivery attempt ended.
enum Settled {
    /// Delivered; the batch acks this id.
    Delivered(String),
    /// Failed and requeued with this delay.
    Retry(Duration),
    /// Failed for good and dead-lettered.
    DeadLettered,
}

/// Running estimate of how long one delivery takes, used to size claims to the lease.
#[derive(Default)]
struct DeliveryLatency {
    average: Option<Duration>,
}

impl DeliveryLatency {
    /// Messages that fit in `budget` at the average delivery time; a single message until a
    /// delivery has been measured.
    fn batch_for(&self, budget: Duration) -> u64 {
        match self.average {
            None => 1,
            Some(avg) if avg.is_zero() => u64::MAX,
            Some(avg) => ((budget.as_nanos() / avg.as_nanos()) as u64).max(1),
        }
    }

    /// Fold in a batch that took `elapsed` for `delivered` messages (half old, half new, so a
    /// slowdown shrinks the next claim quickly and a recovery grows it back within a few batches).
    fn observe(&mut self, elapsed: Duration, delivered: usize) {
        if delivered == 0 {
            return;
        }
        let sample = elapsed / u32::try_from(delivered).unwrap_or(u32::MAX);
        self.average = Some(self.average.map_or(sample, |avg| (avg + sample) / 2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::PausedClock;
    use crate::{ChannelScope, InMemoryChannel};
    use futures::StreamExt;
    use plexspaces_common::retry::default_retry_policy;
    use plexspaces_common::RequestContextExt;
    use plexspaces_proto::channel::v1::{ChannelConfig, ChannelProvider, DeliveryGuarantee};
    use plexspaces_proto::outbox::v1::ConcurrencyConfig;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// The real in-memory queue (claims, visibility timeout, retry budget, dead letters) behind a
    /// recorder. The in-memory channel ignores the redelivery delay of a nack, so the recorder is
    /// the only way to see which delay the relay asked for; it changes no behavior.
    struct RecordingChannel {
        inner: InMemoryChannel,
        acked: Mutex<Vec<String>>,
        /// (message id, requeue, delay) in call order.
        nacked: Mutex<Vec<(String, bool, Option<Duration>)>>,
        /// (message id, delay) of every release, in call order.
        released: Mutex<Vec<(String, Option<Duration>)>>,
        /// Size of every non-empty claim, in order.
        claims: Mutex<Vec<usize>>,
    }

    impl RecordingChannel {
        /// A queue with the default 30 s visibility timeout and a retry budget the relay's own
        /// policy never reaches first.
        async fn new(messages: &[&str]) -> Arc<Self> {
            Self::with_visibility(messages, None).await
        }

        async fn with_visibility(messages: &[&str], visibility_secs: Option<i64>) -> Arc<Self> {
            let config = ChannelConfig {
                name: "outbox-test".into(),
                provider: ChannelProvider::ChannelProviderInMemory as i32,
                delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
                dlq_enabled: true,
                dead_letter_queue: "outbox-test:dlq".into(),
                retry_policy: Some(RetryPolicy {
                    max_attempts: 10,
                    ..Default::default()
                }),
                visibility_timeout: visibility_secs
                    .map(|seconds| prost_types::Duration { seconds, nanos: 0 }),
                ..Default::default()
            };
            let clock = Arc::new(PausedClock::start());
            let inner =
                InMemoryChannel::with_clock(&ChannelScope::new("tenant", "ns"), config, clock)
                    .await
                    .unwrap();
            for id in messages {
                inner.send(test_message(id)).await.unwrap();
            }
            Arc::new(Self {
                inner,
                acked: Mutex::new(vec![]),
                nacked: Mutex::new(vec![]),
                released: Mutex::new(vec![]),
                claims: Mutex::new(vec![]),
            })
        }

        fn delays(&self) -> Vec<Option<Duration>> {
            self.nacked.lock().unwrap().iter().map(|n| n.2).collect()
        }

        fn acked(&self) -> Vec<String> {
            self.acked.lock().unwrap().clone()
        }

        fn claims(&self) -> Vec<usize> {
            self.claims.lock().unwrap().clone()
        }

        fn claimed_total(&self) -> usize {
            self.claims().iter().sum()
        }

        async fn unsettled(&self) -> u64 {
            self.inner.get_stats().await.unwrap().messages_pending
        }
    }

    #[async_trait::async_trait]
    impl Channel for RecordingChannel {
        async fn send(&self, msg: Message) -> ChannelResult<String> {
            self.inner.send(msg).await
        }
        async fn receive(&self, max: u32) -> ChannelResult<Vec<Message>> {
            self.inner.receive(max).await
        }
        async fn try_receive(&self, max: u32) -> ChannelResult<Vec<Message>> {
            let batch = self.inner.try_receive(max).await?;
            if !batch.is_empty() {
                self.claims.lock().unwrap().push(batch.len());
            }
            Ok(batch)
        }
        async fn subscribe(
            &self,
            group: Option<String>,
        ) -> ChannelResult<futures::stream::BoxStream<'static, Message>> {
            self.inner.subscribe(group).await.map(StreamExt::boxed)
        }
        async fn publish(&self, msg: Message) -> ChannelResult<u32> {
            self.inner.publish(msg).await
        }
        async fn ack(&self, msg_id: &str) -> ChannelResult<()> {
            let result = self.inner.ack(msg_id).await;
            if result.is_ok() {
                self.acked.lock().unwrap().push(msg_id.to_string());
            }
            result
        }
        async fn nack(
            &self,
            msg_id: &str,
            requeue: bool,
            delay: Option<Duration>,
        ) -> ChannelResult<()> {
            self.nacked
                .lock()
                .unwrap()
                .push((msg_id.to_string(), requeue, delay));
            self.inner.nack(msg_id, requeue, delay).await
        }
        async fn release(&self, msg_id: &str, delay: Option<Duration>) -> ChannelResult<()> {
            self.released
                .lock()
                .unwrap()
                .push((msg_id.to_string(), delay));
            self.inner.release(msg_id, delay).await
        }
        async fn close(&self) -> ChannelResult<()> {
            self.inner.close().await
        }
        async fn expedite(&self) -> ChannelResult<u64> {
            self.inner.expedite().await
        }

        async fn get_stats(&self) -> ChannelResult<plexspaces_proto::channel::v1::ChannelStats> {
            self.inner.get_stats().await
        }
        fn is_closed(&self) -> bool {
            self.inner.is_closed()
        }
        fn get_config(&self) -> &ChannelConfig {
            self.inner.get_config()
        }
    }

    /// The injected delivery seam: the relay's receiver is the actor layer, which this crate does
    /// not own, so tests script it. Counts calls, signals each call, fails with a fixed error,
    /// and can make chosen messages take virtual time.
    struct ScriptedDelivery {
        failure: Option<DeliveryError>,
        calls: AtomicU64,
        target: u64,
        /// Stopped when the `target`-th delivery happens, so a test ends the relay at an exact
        /// point instead of racing it (the relay keeps claiming until it is told to stop).
        relay: Mutex<Option<std::sync::Weak<OutboxRelay>>>,
        /// Message ids in delivery order.
        delivered: Mutex<Vec<String>>,
        /// Virtual time a delivery of the message takes; absent means instant.
        takes: HashMap<String, Duration>,
    }

    impl ScriptedDelivery {
        fn new(failure: Option<DeliveryError>, target: u64) -> Self {
            Self {
                failure,
                calls: AtomicU64::new(0),
                target,
                relay: Mutex::new(None),
                delivered: Mutex::new(vec![]),
                takes: HashMap::new(),
            }
        }
        fn ok(target: u64) -> Arc<Self> {
            Arc::new(Self::new(None, target))
        }
        fn slow(target: u64, takes: &[(&str, Duration)]) -> Arc<Self> {
            let takes = takes.iter().map(|(id, d)| (id.to_string(), *d)).collect();
            Arc::new(Self {
                takes,
                ..Self::new(None, target)
            })
        }
        fn capacity() -> Arc<Self> {
            let failure = DeliveryError::Capacity {
                message: "mailbox full".into(),
                retry_after_ms: 100,
            };
            Arc::new(Self::new(Some(failure), 1))
        }
        fn transient() -> Arc<Self> {
            Self::new_failing_transient(1)
        }
        fn new_failing_transient(target: u64) -> Arc<Self> {
            Arc::new(Self::new(
                Some(DeliveryError::Transient("INTERNAL_ERROR".into())),
                target,
            ))
        }
        fn calls(&self) -> u64 {
            self.calls.load(Ordering::SeqCst)
        }
        fn delivered(&self) -> Vec<String> {
            self.delivered.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl MessageDelivery for ScriptedDelivery {
        async fn deliver(&self, msg: &Message) -> Result<(), DeliveryError> {
            if let Some(took) = self.takes.get(&msg.id) {
                sleep(*took).await;
            }
            self.delivered.lock().unwrap().push(msg.id.clone());
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= self.target {
                if let Some(relay) = self
                    .relay
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                {
                    relay.stop();
                }
            }
            match &self.failure {
                None => Ok(()),
                Some(DeliveryError::Capacity {
                    message,
                    retry_after_ms,
                }) => Err(DeliveryError::Capacity {
                    message: message.clone(),
                    retry_after_ms: *retry_after_ms,
                }),
                Some(DeliveryError::Transient(m)) => Err(DeliveryError::Transient(m.clone())),
            }
        }
    }

    fn test_message(id: &str) -> Message {
        Message {
            id: id.to_string(),
            ..Default::default()
        }
    }

    fn concurrency(initial: u32, strategy: i32) -> ConcurrencyConfig {
        ConcurrencyConfig {
            initial_limit: initial,
            min_limit: 1,
            max_limit: 100,
            strategy,
        }
    }

    /// Deterministic policy: the default 100ms initial delay doubling per attempt, no jitter.
    fn policy(max_attempts: u32) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            jitter_ratio: 0.0,
            ..default_retry_policy()
        }
    }

    fn config(initial_limit: u32, max_attempts: u32) -> OutboxConfig {
        OutboxConfig {
            concurrency: Some(concurrency(initial_limit, 0)),
            retry_policy: Some(policy(max_attempts)),
            relay_interval_ms: 10,
            relay_batch_size: 10,
            storage_channel: None,
        }
    }

    fn ctx() -> RequestContext {
        RequestContext::new_without_auth("tenant".to_string(), "ns".to_string())
    }

    fn build(
        cfg: &OutboxConfig,
        channel: &Arc<RecordingChannel>,
        delivery: Arc<ScriptedDelivery>,
    ) -> (Arc<OutboxRelay>, Arc<ConcurrencyLimiter>) {
        let limiter =
            Arc::new(ConcurrencyLimiter::new(&ctx(), cfg.concurrency.as_ref().unwrap()).unwrap());
        let relay = Arc::new(
            OutboxRelay::new(
                &ctx(),
                cfg,
                channel.clone(),
                limiter.clone(),
                delivery.clone(),
            )
            .unwrap(),
        );
        *delivery.relay.lock().unwrap() = Some(Arc::downgrade(&relay));
        (relay, limiter)
    }

    /// Run the relay until the delivery has made its `target`-th call and stopped it, and the
    /// batch in hand is settled. A test whose target is never reached fails on the virtual-time
    /// bound instead of hanging.
    async fn run_to_target(relay: &Arc<OutboxRelay>) {
        let r = relay.clone();
        let handle = tokio::spawn(async move { r.run().await });
        tokio::time::timeout(Duration::from_secs(3600), handle)
            .await
            .expect("the delivery never reached its target")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn test_relay_delivers_messages() {
        let channel = RecordingChannel::new(&["m1", "m2", "m3"]).await;
        let delivery = ScriptedDelivery::ok(3);
        let (relay, _) = build(&config(10, 3), &channel, delivery.clone());

        run_to_target(&relay).await;

        assert_eq!(delivery.calls(), 3);
        assert_eq!(relay.stats().delivered.load(Ordering::SeqCst), 3);
        assert_eq!(channel.acked(), ["m1", "m2", "m3"]);
        assert_eq!(channel.unsettled().await, 0);
        assert_eq!(
            channel.claims(),
            [1, 2],
            "one message to measure, then the rest in one batch"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_starts_an_idle_relay_without_waiting_out_its_idle_delay() {
        let channel = RecordingChannel::new(&[]).await;
        let delivery = ScriptedDelivery::ok(1);
        let hour = Duration::from_secs(3600);
        let cfg = OutboxConfig {
            relay_interval_ms: 3_600_000,
            ..config(10, 3)
        };
        let limiter =
            Arc::new(ConcurrencyLimiter::new(&ctx(), cfg.concurrency.as_ref().unwrap()).unwrap());
        let relay = Arc::new(
            OutboxRelay::new(&ctx(), &cfg, channel.clone(), limiter, delivery.clone())
                .unwrap()
                .with_idle_ceiling(hour),
        );
        *delivery.relay.lock().unwrap() = Some(Arc::downgrade(&relay));
        let running = relay.clone();
        let handle = tokio::spawn(async move { running.run().await });
        tokio::task::yield_now().await; // the relay reads the empty channel and goes idle

        channel.send(test_message("late")).await.unwrap();
        relay.wake();

        // Virtual time: without the wake the relay sleeps ~1 h and this bound fires first.
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("the wake did not start the idle relay")
            .unwrap();
        assert_eq!(channel.acked(), ["late"]);
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_wake_an_idle_relay_still_finds_work_after_its_delay() {
        let channel = RecordingChannel::new(&[]).await;
        let delivery = ScriptedDelivery::ok(1);
        let (relay, _) = build(&config(10, 3), &channel, delivery.clone());
        let running = relay.clone();
        let handle = tokio::spawn(async move { running.run().await });
        tokio::task::yield_now().await;

        channel.send(test_message("sweep")).await.unwrap(); // no wake: the periodic read is the guarantee

        tokio::time::timeout(Duration::from_secs(3600), handle)
            .await
            .expect("the periodic read never found the message")
            .unwrap();
        assert_eq!(channel.acked(), ["sweep"]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_success_grows_limit() {
        let channel = RecordingChannel::new(&["g1"]).await;
        let delivery = ScriptedDelivery::ok(1);
        let (relay, limiter) = build(&config(10, 3), &channel, delivery.clone());

        run_to_target(&relay).await;

        assert_eq!(limiter.current_limit(), 11);
        assert_eq!(limiter.in_flight(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_capacity_error_halves_limit_and_requeues() {
        let channel = RecordingChannel::new(&["c1"]).await;
        let delivery = ScriptedDelivery::capacity();
        let (relay, limiter) = build(&config(10, 3), &channel, delivery.clone());

        run_to_target(&relay).await;

        assert_eq!(
            limiter.current_limit(),
            5,
            "RESOURCE_EXHAUSTED must halve the limit"
        );
        assert_eq!(limiter.in_flight(), 0, "permit released after rejection");
        assert_eq!(channel.delays()[0], Some(Duration::from_millis(100)));
    }

    #[tokio::test(start_paused = true)]
    async fn test_transient_error_does_not_decrease_limit() {
        let channel = RecordingChannel::new(&["t1"]).await;
        let delivery = ScriptedDelivery::transient();
        let (relay, limiter) = build(&config(10, 3), &channel, delivery.clone());

        run_to_target(&relay).await;

        assert!(
            limiter.current_limit() >= 10,
            "transient errors are not a congestion signal"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_uses_exponential_backoff_then_dead_letters() {
        let channel = RecordingChannel::new(&["r1"]).await;
        let delivery = ScriptedDelivery::new_failing_transient(3);
        let (relay, _) = build(&config(10, 3), &channel, delivery.clone());

        run_to_target(&relay).await;

        assert_eq!(
            channel.delays(),
            vec![
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(200)),
                None
            ],
            "two backoff requeues (100ms, 200ms) then a terminal nack"
        );
        assert_eq!(delivery.calls(), 3);
        let stats = relay.stats();
        assert_eq!(stats.failed.load(Ordering::SeqCst), 1);
        assert_eq!(stats.dead_lettered.load(Ordering::SeqCst), 1);
        assert_eq!(stats.delivered.load(Ordering::SeqCst), 0);
        assert!(
            !channel.nacked.lock().unwrap().last().unwrap().1,
            "last nack must not requeue"
        );
        let dead = channel.inner.dead_letters();
        assert_eq!(dead.len(), 1, "the channel really dead-lettered it");
        assert_eq!((dead[0].id.as_str(), dead[0].delivery_count), ("r1", 3));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unset_retry_policy_keeps_retrying_instead_of_dead_lettering() {
        let channel = RecordingChannel::new(&["u1"]).await;
        let delivery = ScriptedDelivery::new_failing_transient(3);
        let cfg = OutboxConfig {
            retry_policy: None,
            ..config(10, 1)
        };
        let (relay, _) = build(&cfg, &channel, delivery.clone());

        run_to_target(&relay).await;

        assert_eq!(delivery.calls(), 3);
        let delays = channel.delays();
        assert!(
            delays.iter().all(Option::is_some),
            "every failure requeued: {delays:?}"
        );
        assert!(channel.inner.dead_letters().is_empty());
        assert_eq!(relay.stats().dead_lettered.load(Ordering::SeqCst), 0);
    }

    /// Fails its first `failures` calls, then delivers; records the order of the deliveries that
    /// succeed and stops the relay after `target` of them.
    struct FailsThenDelivers {
        /// Deliveries that succeed before the failures start (the relay's first claim is one
        /// message, to measure; later claims are batches).
        succeed_first: u64,
        failures: u64,
        target: usize,
        calls: AtomicU64,
        delivered: Mutex<Vec<String>>,
        relay: Mutex<Option<std::sync::Weak<OutboxRelay>>>,
    }

    #[async_trait::async_trait]
    impl MessageDelivery for FailsThenDelivers {
        async fn deliver(&self, msg: &Message) -> Result<(), DeliveryError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call >= self.succeed_first && call < self.succeed_first + self.failures {
                return Err(DeliveryError::Transient("unreachable".into()));
            }
            let mut delivered = self.delivered.lock().unwrap();
            delivered.push(msg.id.clone());
            if delivered.len() >= self.target {
                if let Some(relay) = self.relay.lock().unwrap().as_ref().and_then(|r| r.upgrade()) {
                    relay.stop();
                }
            }
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_delivery_holds_back_the_messages_behind_it_so_order_survives_the_retry() {
        let channel = RecordingChannel::new(&["m1", "m2", "m3"]).await;
        let delivery = Arc::new(FailsThenDelivers {
            succeed_first: 0,
            failures: 1,
            target: 3,
            calls: AtomicU64::new(0),
            delivered: Mutex::new(vec![]),
            relay: Mutex::new(None),
        });
        let cfg = config(10, 10);
        let limiter =
            Arc::new(ConcurrencyLimiter::new(&ctx(), cfg.concurrency.as_ref().unwrap()).unwrap());
        let relay = Arc::new(
            OutboxRelay::new(&ctx(), &cfg, channel.clone(), limiter, delivery.clone()).unwrap(),
        );
        *delivery.relay.lock().unwrap() = Some(Arc::downgrade(&relay));

        run_to_target(&relay).await;

        assert_eq!(*delivery.delivered.lock().unwrap(), ["m1", "m2", "m3"]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_messages_behind_a_failed_one_are_released_untried_and_keep_their_attempt_count() {
        let channel = RecordingChannel::new(&["m0", "m1", "m2", "m3"]).await;
        let delivery = Arc::new(FailsThenDelivers {
            succeed_first: 1,
            failures: 1,
            target: 4,
            calls: AtomicU64::new(0),
            delivered: Mutex::new(vec![]),
            relay: Mutex::new(None),
        });
        let cfg = config(10, 10);
        let limiter =
            Arc::new(ConcurrencyLimiter::new(&ctx(), cfg.concurrency.as_ref().unwrap()).unwrap());
        let relay = Arc::new(
            OutboxRelay::new(&ctx(), &cfg, channel.clone(), limiter, delivery.clone()).unwrap(),
        );
        *delivery.relay.lock().unwrap() = Some(Arc::downgrade(&relay));

        run_to_target(&relay).await;

        let nacked: Vec<String> = channel.nacked.lock().unwrap().iter().map(|n| n.0.clone()).collect();
        assert_eq!(nacked, ["m1"], "only the failed message is nacked (counted)");
        let released: Vec<String> = channel.released.lock().unwrap().iter().map(|r| r.0.clone()).collect();
        assert_eq!(released, ["m2", "m3"], "the tail was claimed together once and given back");
        assert!(channel.released.lock().unwrap().iter().all(|r| r.1.is_some()));
        assert_eq!(channel.inner.dead_letters().len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_from_before_a_batch_does_not_cut_the_hold_of_its_failure() {
        let channel = RecordingChannel::new(&["m1"]).await;
        let delivery = Arc::new(FailsThenDelivers {
            succeed_first: 0,
            failures: 1,
            target: 1,
            calls: AtomicU64::new(0),
            delivered: Mutex::new(vec![]),
            relay: Mutex::new(None),
        });
        let cfg = config(10, 10);
        let limiter =
            Arc::new(ConcurrencyLimiter::new(&ctx(), cfg.concurrency.as_ref().unwrap()).unwrap());
        let relay = Arc::new(
            OutboxRelay::new(&ctx(), &cfg, channel.clone(), limiter, delivery.clone()).unwrap(),
        );
        *delivery.relay.lock().unwrap() = Some(Arc::downgrade(&relay));
        relay.release_hold(); // the destination was reachable earlier
        let started = Instant::now();

        run_to_target(&relay).await;

        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "the hold waited out the retry delay"
        );
    }

    /// Delivers everything, failing every third call, and records what arrived per producer.
    struct FlakyRecorder {
        calls: AtomicU64,
        target: usize,
        /// "producer-sequence" ids in delivery order.
        delivered: Mutex<Vec<String>>,
        relay: Mutex<Option<std::sync::Weak<OutboxRelay>>>,
    }

    #[async_trait::async_trait]
    impl MessageDelivery for FlakyRecorder {
        async fn deliver(&self, msg: &Message) -> Result<(), DeliveryError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) % 3 == 2 {
                return Err(DeliveryError::Transient("flaky".into()));
            }
            let mut delivered = self.delivered.lock().unwrap();
            delivered.push(msg.id.clone());
            if delivered.len() >= self.target {
                if let Some(relay) = self.relay.lock().unwrap().as_ref().and_then(|r| r.upgrade()) {
                    relay.stop();
                }
            }
            Ok(())
        }
    }

    /// Several producers enqueue to one destination at once while a third of the deliveries
    /// fail: every message arrives, and each producer's own messages arrive in the order it
    /// sent them (the order across producers is whatever the enqueues interleaved to).
    #[tokio::test(start_paused = true, flavor = "current_thread")]
    async fn concurrent_producers_keep_their_own_order_through_failing_deliveries() {
        const PRODUCERS: usize = 6;
        const PER_PRODUCER: usize = 40;
        let channel = RecordingChannel::new(&[]).await;
        let delivery = Arc::new(FlakyRecorder {
            calls: AtomicU64::new(0),
            target: PRODUCERS * PER_PRODUCER,
            delivered: Mutex::new(vec![]),
            relay: Mutex::new(None),
        });
        let cfg = config(10, 1000);
        let limiter =
            Arc::new(ConcurrencyLimiter::new(&ctx(), cfg.concurrency.as_ref().unwrap()).unwrap());
        let relay = Arc::new(
            OutboxRelay::new(&ctx(), &cfg, channel.clone(), limiter, delivery.clone()).unwrap(),
        );
        *delivery.relay.lock().unwrap() = Some(Arc::downgrade(&relay));
        let producers: Vec<_> = (0..PRODUCERS)
            .map(|p| {
                let channel = channel.clone();
                tokio::spawn(async move {
                    for i in 0..PER_PRODUCER {
                        channel.send(test_message(&format!("{p}-{i:03}"))).await.unwrap();
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();

        run_to_target(&relay).await;
        for producer in producers {
            producer.await.unwrap();
        }

        let delivered = delivery.delivered.lock().unwrap().clone();
        assert_eq!(delivered.len(), PRODUCERS * PER_PRODUCER, "every message arrived once");
        for p in 0..PRODUCERS {
            let own: Vec<&String> = delivered.iter().filter(|id| id.starts_with(&format!("{p}-"))).collect();
            let mut sorted = own.clone();
            sorted.sort();
            assert_eq!(own, sorted, "producer {p} arrived out of order");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_destination_coming_back_ends_the_hold_before_the_retry_delay() {
        let channel = RecordingChannel::new(&[]).await;
        let (relay, _) = build(&config(10, 3), &channel, ScriptedDelivery::ok(1));
        let (_stop_tx, mut stop) = watch::channel(false);
        let hour = Duration::from_secs(3600);
        let started = Instant::now();

        relay.release_hold();
        relay.hold(hour, &mut stop).await;

        assert_eq!(started.elapsed(), Duration::ZERO, "returned without waiting");
    }

    #[tokio::test(start_paused = true)]
    async fn an_enqueue_does_not_end_the_hold() {
        let channel = RecordingChannel::new(&[]).await;
        let (relay, _) = build(&config(10, 3), &channel, ScriptedDelivery::ok(1));
        let (_stop_tx, mut stop) = watch::channel(false);
        let hour = Duration::from_secs(3600);
        let started = Instant::now();

        relay.wake();
        relay.hold(hour, &mut stop).await;

        assert_eq!(started.elapsed(), hour, "a later message must not overtake the failed one");
    }

    #[tokio::test(start_paused = true)]
    async fn test_single_attempt_policy_dead_letters_immediately() {
        let channel = RecordingChannel::new(&["d1"]).await;
        let delivery = ScriptedDelivery::transient();
        let (relay, _) = build(&config(10, 1), &channel, delivery.clone());

        run_to_target(&relay).await;

        assert_eq!(delivery.calls(), 1);
        assert_eq!(relay.stats().failed.load(Ordering::SeqCst), 1);
        assert_eq!(channel.inner.dead_letters().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_relay_does_not_poll_while_limiter_exhausted() {
        let channel = RecordingChannel::new(&["l1", "l2"]).await;
        let delivery = ScriptedDelivery::ok(2);
        let (relay, limiter) = build(&config(2, 3), &channel, delivery.clone());
        let held = (
            limiter.try_acquire().unwrap(),
            limiter.try_acquire().unwrap(),
        );

        let r = relay.clone();
        let handle = tokio::spawn(async move { r.run().await });
        // Many poll intervals pass on the virtual clock; nothing may be claimed.
        for _ in 0..20 {
            tokio::time::advance(Duration::from_millis(10)).await;
        }
        assert_eq!(delivery.calls(), 0);
        assert_eq!(channel.claimed_total(), 0);

        drop(held);
        tokio::time::timeout(Duration::from_secs(3600), handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivery.calls(), 2);
        assert_eq!(limiter.in_flight(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_busy_limiter_shrinks_the_claim_and_never_returns_messages() {
        let channel = RecordingChannel::new(&["p1", "p2", "p3"]).await;
        let delivery = ScriptedDelivery::ok(3);
        let (relay, limiter) = build(&config(3, 3), &channel, delivery.clone());
        let _busy = (
            limiter.try_acquire().unwrap(),
            limiter.try_acquire().unwrap(),
        );

        run_to_target(&relay).await;

        assert_eq!(channel.acked(), ["p1", "p2", "p3"]);
        assert!(
            channel.nacked.lock().unwrap().is_empty(),
            "no message burned a retry because permits were scarce"
        );
        assert!(
            channel.claims().iter().all(|&n| n <= 2),
            "never claimed more than the free permits: {:?}",
            channel.claims()
        );
        assert_eq!(
            limiter.in_flight(),
            2,
            "only the two permits the test still holds"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_unused_reserved_permits_are_released_without_moving_the_limit() {
        let channel = RecordingChannel::new(&[]).await;
        let (relay, limiter) = build(&config(10, 3), &channel, ScriptedDelivery::ok(1));

        let permits = relay.reserve_permits(4);
        assert_eq!((permits.len(), limiter.in_flight()), (4, 4));
        drop(permits);
        assert_eq!((limiter.in_flight(), limiter.current_limit()), (0, 10));
        assert_eq!(
            relay.reserve_permits(1_000).len() as u64,
            relay.batch_size,
            "capped by the batch size"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_slow_receiver_gets_small_batches_and_no_message_is_delivered_twice() {
        let ids = ["m1", "m2", "m3", "m4", "m5", "m6"];
        let takes: Vec<_> = ids
            .iter()
            .map(|id| (*id, Duration::from_secs(10)))
            .collect();
        let channel = RecordingChannel::new(&ids).await;
        let delivery = ScriptedDelivery::slow(6, &takes);
        let (relay, _) = build(&config(10, 3), &channel, delivery.clone());

        run_to_target(&relay).await;

        // 30 s lease, 15 s budget, 10 s per delivery: one message fits per claim. A claim of all
        // six would have expired three deliveries in and delivered the tail twice.
        assert_eq!(channel.claims(), [1; 6]);
        assert_eq!(delivery.delivered(), ids);
        assert_eq!(channel.acked(), ids);
        assert_eq!(channel.unsettled().await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_batch_that_outlives_its_lease_is_cut_short_and_its_tail_redelivered_once() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        // `fast` teaches the relay that deliveries are instant, so it claims the other four at
        // once; then the receiver slows down to 10 s per message.
        let takes = [("s1", 10), ("s2", 10), ("s3", 10), ("s4", 10)]
            .map(|(id, s)| (id, Duration::from_secs(s)));
        let channel = RecordingChannel::new(&["fast", "s1", "s2", "s3", "s4"]).await;
        let delivery = ScriptedDelivery::slow(5, &takes);
        let (relay, _) = build(&config(10, 3), &channel, delivery.clone());

        run_to_target(&relay).await;

        // The first claim is the single message to measure. The second takes four; after s1 and
        // s2 (20 s, past the 15 s budget) s3 and s4 are left alone and come back, once, when their
        // 30 s claims expire.
        assert_eq!(channel.claims(), [1, 4, 2]);
        assert_eq!(
            delivery.delivered(),
            ["fast", "s1", "s2", "s3", "s4"],
            "each message delivered exactly once"
        );
        assert_eq!(channel.acked(), ["fast", "s1", "s2", "s3", "s4"]);
        assert!(
            channel.nacked.lock().unwrap().is_empty(),
            "abandoned messages are not nacked"
        );
        assert_eq!(channel.unsettled().await, 0);

        let abandoned: u64 = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "plexspaces_outbox_relay_lease_abandoned_total")
            .map(|(_, _, _, value)| match value {
                DebugValue::Counter(n) => n,
                _ => panic!("not a counter"),
            })
            .sum();
        assert_eq!(abandoned, 2);
    }

    #[test]
    fn test_delivery_latency_sizes_claims_to_the_lease() {
        let budget = Duration::from_secs(15);
        let mut latency = DeliveryLatency::default();
        assert_eq!(
            latency.batch_for(budget),
            1,
            "unmeasured: claim one message"
        );

        latency.observe(Duration::ZERO, 0);
        assert_eq!(
            latency.batch_for(budget),
            1,
            "an empty batch measures nothing"
        );

        latency.observe(Duration::from_secs(20), 2); // 10 s each
        assert_eq!(latency.batch_for(budget), 1);

        latency.observe(Duration::ZERO, 4); // recovery halves the estimate: 5 s
        assert_eq!(latency.batch_for(budget), 3);

        latency.observe(Duration::ZERO, 4); // 2.5 s
        latency.observe(Duration::ZERO, 4); // 1.25 s
        assert_eq!(latency.batch_for(budget), 12);

        let instant = DeliveryLatency {
            average: Some(Duration::ZERO),
        };
        assert_eq!(
            instant.batch_for(budget),
            u64::MAX,
            "instant deliveries are bounded by the batch size alone"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_stop_before_run_is_not_lost() {
        let channel = RecordingChannel::new(&["s1"]).await;
        let delivery = ScriptedDelivery::ok(1);
        let (relay, _) = build(&config(10, 3), &channel, delivery.clone());

        relay.stop();
        tokio::time::timeout(Duration::from_secs(60), relay.run())
            .await
            .expect("a relay stopped before it started must not run");

        assert!(!relay.is_running());
        assert_eq!((delivery.calls(), channel.claimed_total()), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn test_stop_wakes_a_sleeping_relay_at_once() {
        let channel = RecordingChannel::new(&[]).await;
        let cfg = OutboxConfig {
            relay_interval_ms: 3_600_000,
            ..config(10, 3)
        };
        let (relay, _) = build(&cfg, &channel, ScriptedDelivery::ok(1));

        let started = Instant::now();
        let r = relay.clone();
        let handle = tokio::spawn(async move { r.run().await });
        tokio::task::yield_now().await; // the relay claims nothing and starts its hour-long sleep
        assert!(relay.is_running());
        relay.stop();
        handle.await.unwrap();

        assert!(!relay.is_running());
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "stop must not wait out the relay interval"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_stop_ends_run_and_clears_running_flag() {
        let channel = RecordingChannel::new(&[]).await;
        let delivery = ScriptedDelivery::ok(1);
        let (relay, _) = build(&config(10, 3), &channel, delivery);

        assert!(!relay.is_running());
        let r = relay.clone();
        let handle = tokio::spawn(async move { r.run().await });
        tokio::task::yield_now().await;
        assert!(relay.is_running());
        assert_eq!(relay.stats().delivered.load(Ordering::SeqCst), 0);

        relay.stop();
        handle.await.unwrap();
        assert!(!relay.is_running());
    }

    #[tokio::test]
    async fn test_defaults_applied_for_zero_interval_and_batch() {
        let channel: Arc<dyn Channel> = RecordingChannel::new(&[]).await;
        let limiter =
            Arc::new(ConcurrencyLimiter::new(&ctx(), &ConcurrencyConfig::default()).unwrap());
        let relay = OutboxRelay::new(
            &ctx(),
            &OutboxConfig::default(),
            channel,
            limiter,
            ScriptedDelivery::ok(1),
        )
        .unwrap();
        assert_eq!(
            relay.relay_interval,
            Duration::from_millis(DEFAULT_RELAY_INTERVAL_MS)
        );
        assert_eq!(relay.batch_size, DEFAULT_RELAY_BATCH_SIZE);
    }

    #[test]
    fn test_capacity_error_carries_resource_exhausted_sentinel() {
        let err = DeliveryError::Capacity {
            message: "full".into(),
            retry_after_ms: 7,
        };
        let text = err.to_string();
        assert!(text.starts_with(RESOURCE_EXHAUSTED), "got {text}");
        assert!(text.contains("retry_after_ms=7"));
        assert!(!DeliveryError::Transient("x".into())
            .to_string()
            .contains(RESOURCE_EXHAUSTED));
    }

    async fn relay_for(tenant: &str, limiter_tenant: &str) -> ChannelResult<OutboxRelay> {
        let limiter = Arc::new(
            ConcurrencyLimiter::new(
                &RequestContext::new_without_auth(limiter_tenant.to_string(), "ns".to_string()),
                &ConcurrencyConfig::default(),
            )
            .unwrap(),
        );
        OutboxRelay::new(
            &RequestContext::new_without_auth(tenant.to_string(), "ns".to_string()),
            &OutboxConfig::default(),
            RecordingChannel::new(&[]).await,
            limiter,
            ScriptedDelivery::ok(1),
        )
    }

    #[tokio::test]
    async fn test_empty_tenant_is_rejected() {
        let err = relay_for("", "valid")
            .await
            .err()
            .expect("empty tenant must be rejected");
        assert!(matches!(err, ChannelError::InvalidConfiguration(m) if m.contains("tenant_id")));
    }

    #[tokio::test]
    async fn test_limiter_of_another_scope_is_rejected() {
        let err = relay_for("a", "b")
            .await
            .err()
            .expect("scope mismatch must be rejected");
        assert!(
            matches!(err, ChannelError::InvalidConfiguration(m) if m.contains("does not match"))
        );
        assert!(relay_for("a", "a").await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_relay_counters_are_per_scope() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let scoped =
            |tenant: &str| RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
        let mut relays = Vec::new();
        for (tenant, id) in [("a", "a1"), ("b", "b1")] {
            let channel = RecordingChannel::new(&[id]).await;
            let delivery = ScriptedDelivery::ok(1);
            let limiter =
                Arc::new(ConcurrencyLimiter::new(&scoped(tenant), &concurrency(10, 0)).unwrap());
            let relay = Arc::new(
                OutboxRelay::new(
                    &scoped(tenant),
                    &config(10, 3),
                    channel,
                    limiter,
                    delivery.clone(),
                )
                .unwrap(),
            );
            *delivery.relay.lock().unwrap() = Some(Arc::downgrade(&relay));
            if tenant == "a" {
                run_to_target(&relay).await;
            }
            relays.push(relay);
        }

        let delivered: std::collections::BTreeMap<String, u64> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "plexspaces_outbox_relay_delivered_total")
            .map(|(key, _, _, value)| {
                let tenant = key
                    .key()
                    .labels()
                    .find(|l| l.key() == "tenant_id")
                    .map(|l| l.value().to_string())
                    .unwrap();
                let DebugValue::Counter(n) = value else {
                    panic!("not a counter")
                };
                (tenant, n)
            })
            .collect();
        assert_eq!(delivered.get("a"), Some(&1));
        assert_eq!(
            delivered.get("b"),
            Some(&0),
            "scope b ran nothing and must not see a's count"
        );
    }
}
