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

//! In-memory channel with queue semantics: claims, visibility timeout, ack/nack, dead-letter
//!
//! Fast same-node queue between actors, pools and services. With
//! `DeliveryGuarantee::AtLeastOnce` it implements the full queue contract documented on
//! [`Channel`]: `receive` claims messages for the visibility timeout, any number of consumers
//! compete for them, `ack` deletes, `nack` requeues or dead-letters, and an unsettled claim is
//! redelivered when the timeout expires. With the default at-most-once delivery `receive`
//! consumes the message and `ack`/`nack` are no-ops.
//!
//! ## Design
//! - One queue under a short `std::sync::Mutex` (never held across an await): `ready` ordered by
//!   send sequence (so a requeued or expired message returns to its original position),
//!   `claimed` ordered by expiry, `delayed` (nacked with a delay) ordered by due time, and a
//!   bounded list of dead letters.
//! - Expiry is lazy: every operation first releases claims whose expiry passed according to the
//!   injected [`Clock`]. A blocked receiver sleeps until the earliest expiry or due time, or a wake-up.
//! - `capacity > 0` bounds unsettled messages (waiting plus claimed) with a semaphore, so a send
//!   blocks (or times out) until a consumer acks or the retry budget is spent.

use crate::observability::{ChannelOperation, ChannelOutcome, ChannelTelemetry};
use crate::scope::ChannelScope;
use crate::{
    max_retries_from_config, visibility_timeout_from_config, Channel, ChannelError, ChannelResult,
    Clock, SystemClock,
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use plexspaces_proto::channel::v1::{
    channel_config, ChannelConfig, ChannelProvider, ChannelStats, DeliveryGuarantee,
};
use plexspaces_proto::common::v1::Message;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify, Semaphore};
use tokio::time::timeout;

/// Dead letters kept for inspection; older ones are discarded (still counted).
const MAX_RETAINED_DEAD_LETTERS: usize = 1000;

/// A message waiting for, or held by, a consumer.
struct Entry {
    /// Send sequence: queue position, and the key under which the entry waits in `ready`.
    seq: u64,
    message: Message,
    /// Earlier deliveries that were nacked or expired.
    delivered: u32,
}

/// A claim's position in `claimed`: expiry in epoch milliseconds, then send sequence.
type ClaimKey = (i64, u64);

/// Where a settled-unsuccessfully message went.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fate {
    Requeued,
    DeadLettered,
    Dropped,
}

/// Messages released by an expiry sweep, by fate.
#[derive(Default)]
struct Expired {
    requeued: u64,
    dead_lettered: u64,
    dropped: u64,
}

impl Expired {
    fn total(&self) -> u64 {
        self.requeued + self.dead_lettered + self.dropped
    }
}

#[derive(Default)]
struct QueueState {
    next_seq: u64,
    ready: BTreeMap<u64, Entry>,
    claimed: BTreeMap<ClaimKey, Entry>,
    /// Nacked messages hidden until their key's epoch millisecond, then moved to `ready`.
    delayed: BTreeMap<ClaimKey, Entry>,
    /// Claim keys by message id, in claim order.
    claims_by_id: HashMap<String, Vec<ClaimKey>>,
    dead_letters: VecDeque<Message>,
    dead_lettered_total: u64,
}

impl QueueState {
    fn unsettled(&self) -> u64 {
        (self.ready.len() + self.claimed.len() + self.delayed.len()) as u64
    }

    /// Routes a message that was not acked: back to `ready` while its retry budget lasts, else
    /// to the dead letters (when `dlq`) or nowhere. A requeue with `visible_at` (epoch ms) stays
    /// hidden until then. Returns the fate and the new delivery count.
    fn fail(
        &mut self,
        mut entry: Entry,
        requeue: bool,
        budget: &Budget,
        visible_at: Option<i64>,
    ) -> (Fate, u32) {
        let delivered = entry.delivered;
        if requeue && delivered < budget.max_retries {
            entry.delivered += 1;
            match visible_at {
                Some(at) => self.delayed.insert((at, entry.seq), entry),
                None => self.ready.insert(entry.seq, entry),
            };
            return (Fate::Requeued, delivered + 1);
        }
        if budget.dlq {
            entry.message.delivery_count = delivered + 1;
            self.dead_lettered_total += 1;
            if self.dead_letters.len() == MAX_RETAINED_DEAD_LETTERS {
                self.dead_letters.pop_front();
            }
            self.dead_letters.push_back(entry.message);
            return (Fate::DeadLettered, delivered + 1);
        }
        (Fate::Dropped, delivered + 1)
    }

    /// Puts a claimed entry back in its queue position without counting an attempt.
    fn restore(&mut self, entry: Entry, visible_at: Option<i64>) {
        match visible_at {
            Some(at) => self.delayed.insert((at, entry.seq), entry),
            None => self.ready.insert(entry.seq, entry),
        };
    }

    fn forget_claim(&mut self, id: &str, key: ClaimKey) {
        if let Some(keys) = self.claims_by_id.get_mut(id) {
            keys.retain(|k| *k != key);
            if keys.is_empty() {
                self.claims_by_id.remove(id);
            }
        }
    }

    /// Releases every claim whose expiry is at or before `now_ms`.
    fn release_expired(&mut self, now_ms: i64, budget: &Budget) -> Expired {
        let mut expired = Expired::default();
        while let Some(entry) = self.claimed.first_entry().filter(|e| e.key().0 <= now_ms) {
            let (key, entry) = entry.remove_entry();
            self.forget_claim(&entry.message.id, key);
            match self.fail(entry, true, budget, None).0 {
                Fate::Requeued => expired.requeued += 1,
                Fate::DeadLettered => expired.dead_lettered += 1,
                Fate::Dropped => expired.dropped += 1,
            }
        }
        expired
    }

    /// Makes every delayed message whose time has come claimable again, at its send position.
    fn release_due(&mut self, now_ms: i64) {
        while let Some(due) = self.delayed.first_entry().filter(|e| e.key().0 <= now_ms) {
            let entry = due.remove();
            self.ready.insert(entry.seq, entry);
        }
    }

    /// Makes every delayed message claimable now, at its send position; returns how many.
    fn release_all_delayed(&mut self) -> u64 {
        let moved = self.delayed.len() as u64;
        while let Some(entry) = self.delayed.pop_first() {
            self.ready.insert(entry.1.seq, entry.1);
        }
        moved
    }

    /// Milliseconds until the earliest delayed message becomes claimable.
    fn next_due_in(&self, now_ms: i64) -> Option<Duration> {
        self.delayed
            .first_key_value()
            .map(|((at, _), _)| Duration::from_millis((at - now_ms).max(0) as u64))
    }

    /// Takes the claim of `id` (the earliest one) out of the table.
    fn take_claim(&mut self, id: &str) -> Option<Entry> {
        let key = *self.claims_by_id.get(id)?.first()?;
        self.forget_claim(id, key);
        self.claimed.remove(&key)
    }
}

/// Retry settings shared by every failure path.
struct Budget {
    max_retries: u32,
    dlq: bool,
}

/// In-memory channel
///
/// Same-node queue with the queue contract of [`Channel`] (competing consumers, visibility
/// timeout, ack/nack, dead-lettering) for elastic actor pools, GenServer request queues and
/// event buses.
///
/// - **Delivery**: claims only when the config asks for `AtLeastOnce` (see module docs);
///   otherwise `receive` consumes.
/// - **Bounded/Unbounded**: `capacity` bounds unsettled messages (0 = unbounded); senders block
///   (or time out per `InMemoryConfig.send_timeout`) when full.
/// - **Non-Persistent**: messages are lost on restart (use a durable backend for persistence).
/// - **Dead letters**: kept in memory (latest `MAX_RETAINED_DEAD_LETTERS` (1000)) and readable with
///   [`InMemoryChannel::dead_letters`].
/// - **Scope**: each instance is private to its creator and carries the [`ChannelScope`] it was
///   created for; it labels metrics and nothing else can reach its queue.
pub struct InMemoryChannel {
    config: ChannelConfig,
    scope: ChannelScope,
    state: Mutex<QueueState>,
    /// Wakes blocked receivers on a send, a requeue or a release.
    available: Notify,
    /// Permits for unsettled messages; `None` when unbounded.
    capacity: Option<Semaphore>,
    claims: bool,
    visibility: Duration,
    budget: Budget,
    clock: Arc<dyn Clock>,
    /// Lazy broadcast sender — only initialized on the first `subscribe()` call.
    /// Actors that never use pub/sub pay zero allocation here (~100KB saved per mailbox).
    broadcast_tx: OnceLock<broadcast::Sender<Message>>,
    telemetry: ChannelTelemetry,
    closed: AtomicBool,
}

impl InMemoryChannel {
    /// Create a new in-memory channel on the system clock
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: wrong provider or an out-of-range
    ///   `visibility_timeout`
    pub async fn new(scope: &ChannelScope, config: ChannelConfig) -> ChannelResult<Self> {
        Self::with_clock(scope, config, Arc::new(SystemClock)).await
    }

    /// Like [`InMemoryChannel::new`] with an explicit time source for claim expiry; tests inject
    /// a clock they advance instead of sleeping.
    pub async fn with_clock(
        scope: &ChannelScope,
        config: ChannelConfig,
        clock: Arc<dyn Clock>,
    ) -> ChannelResult<Self> {
        if config.provider() != ChannelProvider::ChannelProviderInMemory {
            return Err(ChannelError::InvalidConfiguration(format!(
                "Invalid backend for InMemoryChannel: {:?}",
                config.provider()
            )));
        }
        scope.validate()?;
        Ok(Self {
            visibility: visibility_timeout_from_config(&config)?,
            budget: Budget {
                max_retries: max_retries_from_config(&config),
                dlq: config.dlq_enabled,
            },
            claims: config.delivery() == DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce,
            capacity: (config.capacity > 0).then(|| Semaphore::new(config.capacity as usize)),
            telemetry: ChannelTelemetry::new(config.provider(), scope, &config.name),
            scope: scope.clone(),
            config,
            state: Mutex::new(QueueState::default()),
            available: Notify::new(),
            clock,
            broadcast_tx: OnceLock::new(),
            closed: AtomicBool::new(false),
        })
    }

    /// The tenant and namespace this channel belongs to.
    pub fn scope(&self) -> &ChannelScope {
        &self.scope
    }

    /// The most recent dead-lettered messages (at most `MAX_RETAINED_DEAD_LETTERS` (1000)), oldest
    /// first, each with the `delivery_count` it died with.
    pub fn dead_letters(&self) -> Vec<Message> {
        self.lock().dead_letters.iter().cloned().collect()
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().expect("in-memory channel state lock")
    }

    fn in_memory_timeout(
        &self,
        pick: fn(&plexspaces_proto::channel::v1::InMemoryConfig) -> &Option<prost_types::Duration>,
    ) -> Option<Duration> {
        match self.config.backend_config.as_ref()? {
            channel_config::BackendConfig::InMemory(cfg) => pick(cfg).as_ref().map(|d| {
                Duration::from_secs(d.seconds as u64) + Duration::from_nanos(d.nanos as u64)
            }),
            _ => None,
        }
    }

    fn get_send_timeout(&self) -> Option<Duration> {
        self.in_memory_timeout(|cfg| &cfg.send_timeout)
    }

    fn get_receive_timeout(&self) -> Option<Duration> {
        self.in_memory_timeout(|cfg| &cfg.receive_timeout)
    }

    /// Gives back `count` capacity permits.
    fn release_capacity(&self, count: u64) {
        if let Some(permits) = &self.capacity {
            permits.add_permits(count as usize);
        }
    }

    /// Reports an expiry sweep: telemetry, freed capacity and receiver wake-ups.
    fn settle_expired(&self, expired: &Expired) {
        if expired.total() == 0 {
            return;
        }
        self.telemetry
            .expired(expired.requeued, expired.dead_lettered, expired.dropped);
        self.release_capacity(expired.dead_lettered + expired.dropped);
        if expired.requeued > 0 {
            self.available.notify_waiters();
        }
    }

    /// Releases expired claims, then claims up to `max` waiting messages. Also returns how long
    /// until the next claim expires (for a blocked receiver to sleep on).
    fn claim_now(&self, max: u32) -> (Vec<Message>, Option<Duration>) {
        let now = self.clock.now_ms();
        let mut state = self.lock();
        let expired = state.release_expired(now, &self.budget);
        state.release_due(now);
        let mut batch = Vec::new();
        while batch.len() < max as usize {
            let Some((_, mut entry)) = state.ready.pop_first() else {
                break;
            };
            entry.message.delivery_count = entry.delivered;
            if self.claims {
                // The queue must keep the original for redelivery (expiry, nack), so the
                // consumer's copy is inherent to at-least-once; at-most-once moves it instead.
                batch.push(entry.message.clone());
                let key = (now + self.visibility.as_millis() as i64, entry.seq);
                state
                    .claims_by_id
                    .entry(entry.message.id.clone())
                    .or_default()
                    .push(key);
                state.claimed.insert(key, entry);
            } else {
                batch.push(entry.message);
            }
        }
        let next_expiry = state
            .claimed
            .first_key_value()
            .map(|((expires, _), _)| Duration::from_millis((expires - now).max(0) as u64))
            .into_iter()
            .chain(state.next_due_in(now))
            .min();
        drop(state);
        self.settle_expired(&expired);
        if !self.claims {
            self.release_capacity(batch.len() as u64);
        }
        (batch, next_expiry)
    }

    fn record_claimed(&self, batch: &[Message]) {
        self.telemetry.received(batch.len());
        self.telemetry
            .redelivered(batch.iter().filter(|m| m.delivery_count > 0).count());
    }

    /// Blocks until at least one message can be claimed, waking on sends, requeues, the
    /// earliest claim expiry and `close`. A closed channel still drains what is waiting; once
    /// nothing is claimable it fails with `ChannelClosed` instead of waiting for a message that
    /// can no longer be sent.
    async fn claim_blocking(&self, max: u32) -> ChannelResult<Vec<Message>> {
        loop {
            // Registered before the claim attempt and before the closed check: a `close` (store,
            // then notify) between them still wakes this iteration, so no wake-up is lost.
            let woken = self.available.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let (batch, next_expiry) = self.claim_now(max);
            if !batch.is_empty() {
                return Ok(batch);
            }
            if self.is_closed() {
                return Err(ChannelError::ChannelClosed(self.config.name.clone()));
            }
            match next_expiry {
                Some(wait) => {
                    tokio::select! {
                        _ = &mut woken => {}
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                None => woken.await,
            }
        }
    }

    async fn reserve_capacity(&self) -> ChannelResult<()> {
        let Some(permits) = &self.capacity else {
            return Ok(());
        };
        let closed = || ChannelError::ChannelClosed(self.config.name.clone());
        let permit = match self.get_send_timeout() {
            Some(limit) => timeout(limit, permits.acquire())
                .await
                .map_err(|_| ChannelError::Timeout(format!("Send timeout after {limit:?}")))?,
            None => permits.acquire().await,
        };
        permit.map_err(|_| closed())?.forget();
        Ok(())
    }

    /// The claim of `id`, after releasing expired claims.
    fn take_live_claim(&self, id: &str) -> ChannelResult<Entry> {
        let now = self.clock.now_ms();
        let mut state = self.lock();
        let expired = state.release_expired(now, &self.budget);
        let claim = state.take_claim(id);
        drop(state);
        self.settle_expired(&expired);
        claim.ok_or_else(|| ChannelError::MessageNotFound(id.to_string()))
    }
}

#[async_trait]
impl Channel for InMemoryChannel {
    async fn send(&self, message: Message) -> ChannelResult<String> {
        if self.is_closed() {
            return Err(ChannelError::ChannelClosed(self.config.name.clone()));
        }
        let start = Instant::now();
        if let Err(e) = self.reserve_capacity().await {
            self.telemetry.failed(ChannelOperation::Send);
            return Err(e);
        }
        let id = message.id.clone();
        {
            let mut state = self.lock();
            let seq = state.next_seq;
            state.next_seq += 1;
            state.ready.insert(
                seq,
                Entry {
                    seq,
                    message,
                    delivered: 0,
                },
            );
        }
        self.available.notify_waiters();
        self.telemetry.sent(ChannelOperation::Send, start);
        Ok(id)
    }

    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        if max_messages == 0 {
            return Ok(Vec::new());
        }
        let batch = match self.get_receive_timeout() {
            Some(limit) => timeout(limit, self.claim_blocking(max_messages))
                .await
                .map_err(|_| ChannelError::Timeout(format!("Receive timeout after {limit:?}")))??,
            None => self.claim_blocking(max_messages).await?,
        };
        self.record_claimed(&batch);
        Ok(batch)
    }

    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        let (batch, _) = self.claim_now(max_messages);
        self.record_claimed(&batch);
        Ok(batch)
    }

    async fn subscribe(
        &self,
        _consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, Message>> {
        let tx = self.broadcast_tx.get_or_init(|| broadcast::channel(1024).0);
        let mut rx = tx.subscribe();

        let stream = async_stream::stream! {
            while let Ok(msg) = rx.recv().await {
                yield msg;
            }
        };

        Ok(Box::pin(stream))
    }

    async fn publish(&self, message: Message) -> ChannelResult<u32> {
        if self.is_closed() {
            return Err(ChannelError::ChannelClosed(self.config.name.clone()));
        }
        let start = Instant::now();

        // If no subscriber has ever called subscribe(), there is nothing to broadcast to.
        let subscriber_count = match self.broadcast_tx.get() {
            None => 0,
            Some(tx) => {
                let count = tx.receiver_count();
                let _ = tx.send(message); // no active subscribers is not an error
                count
            }
        };

        self.telemetry.sent(ChannelOperation::Publish, start);
        Ok(subscriber_count as u32)
    }

    async fn ack(&self, message_id: &str) -> ChannelResult<()> {
        if !self.claims {
            return Ok(());
        }
        self.take_live_claim(message_id)
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Ack))?;
        self.release_capacity(1);
        self.telemetry.acked(message_id);
        Ok(())
    }

    /// Puts the claim back at its original position; the delivery count is unchanged.
    async fn release(&self, message_id: &str, delay: Option<Duration>) -> ChannelResult<()> {
        if !self.claims {
            return Ok(());
        }
        let entry = self
            .take_live_claim(message_id)
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Release))?;
        let visible_at = delay.filter(|d| !d.is_zero()).map(|d| {
            self.clock
                .now_ms()
                .saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        });
        self.lock().restore(entry, visible_at);
        self.available.notify_waiters();
        self.telemetry
            .record(ChannelOperation::Release, ChannelOutcome::Ok);
        Ok(())
    }

    /// Makes every delayed message claimable now; claimed messages are untouched.
    async fn expedite(&self) -> ChannelResult<u64> {
        let moved = self.lock().release_all_delayed();
        if moved > 0 {
            self.available.notify_waiters();
        }
        Ok(moved)
    }

    /// Requeues or dead-letters; a requeue with a `delay` stays hidden for that long.
    async fn nack(
        &self,
        message_id: &str,
        requeue: bool,
        delay: Option<Duration>,
    ) -> ChannelResult<()> {
        if !self.claims {
            return Ok(());
        }
        let entry = self
            .take_live_claim(message_id)
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Nack))?;
        let visible_at = delay.filter(|d| !d.is_zero()).map(|d| {
            self.clock
                .now_ms()
                .saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        });
        let (fate, delivered) = self.lock().fail(entry, requeue, &self.budget, visible_at);
        match fate {
            Fate::Requeued => {
                self.available.notify_waiters();
                self.telemetry
                    .nacked(message_id, ChannelOutcome::Requeued, delivered);
            }
            Fate::DeadLettered => {
                self.release_capacity(1);
                let reason = if requeue {
                    "max_retries_exceeded"
                } else {
                    "rejected"
                };
                self.telemetry.dead_lettered(message_id, delivered, reason);
            }
            Fate::Dropped => {
                self.release_capacity(1);
                self.telemetry
                    .nacked(message_id, ChannelOutcome::Dropped, delivered);
            }
        }
        Ok(())
    }

    async fn get_stats(&self) -> ChannelResult<ChannelStats> {
        let (pending, dead) = {
            let state = self.lock();
            (state.unsettled(), state.dead_lettered_total)
        };
        let mut stats = self.telemetry.snapshot(pending);
        stats.backend_stats = HashMap::from([("dead_lettered".to_string(), dead.to_string())]);
        Ok(stats)
    }

    /// Rejects new messages and wakes everything blocked on the channel: receivers fail with
    /// `ChannelClosed` once the queue is drained, senders waiting for capacity fail at once.
    async fn close(&self) -> ChannelResult<()> {
        self.closed.store(true, Ordering::Release);
        if let Some(permits) = &self.capacity {
            permits.close();
        }
        self.available.notify_waiters();
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn get_config(&self) -> &ChannelConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{ManualClock, PausedClock};
    use crate::conformance::{self, Fixture, Options};
    use futures::StreamExt;
    use plexspaces_proto::channel::v1::InMemoryConfig;
    use plexspaces_proto::common::v1::RetryPolicy;
    use prost_types::Duration as ProtoDuration;

    fn proto_secs(seconds: i64) -> Option<ProtoDuration> {
        Some(ProtoDuration { seconds, nanos: 0 })
    }

    fn queue_config(name: &str, options: &Options) -> ChannelConfig {
        ChannelConfig {
            name: name.to_string(),
            provider: ChannelProvider::ChannelProviderInMemory as i32,
            delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
            dlq_enabled: options.dead_letter_queue.is_some(),
            dead_letter_queue: options.dead_letter_queue.clone().unwrap_or_default(),
            retry_policy: options.max_retries.map(|max_attempts| RetryPolicy {
                max_attempts,
                ..Default::default()
            }),
            visibility_timeout: options.visibility_timeout.map(|t| ProtoDuration {
                seconds: t.as_secs() as i64,
                nanos: 0,
            }),
            ..Default::default()
        }
    }

    #[derive(Default)]
    struct InMemoryFixture {
        clock: Arc<ManualClock>,
        channels: Mutex<HashMap<(ChannelScope, String), Arc<InMemoryChannel>>>,
    }

    #[async_trait]
    impl Fixture for InMemoryFixture {
        fn provider(&self) -> ChannelProvider {
            ChannelProvider::ChannelProviderInMemory
        }

        async fn open(
            &self,
            scope: &ChannelScope,
            name: &str,
            options: &Options,
        ) -> Arc<dyn Channel> {
            let key = (scope.clone(), name.to_string());
            if let Some(open) = self.channels.lock().unwrap().get(&key) {
                return open.clone();
            }
            let channel =
                InMemoryChannel::with_clock(scope, queue_config(name, options), self.clock.clone())
                    .await
                    .unwrap();
            self.channels
                .lock()
                .unwrap()
                .entry(key)
                .or_insert(Arc::new(channel))
                .clone()
        }

        async fn dead_lettered(&self, _: &ChannelScope, _: &str, channel: &dyn Channel) -> usize {
            let stats = channel.get_stats().await.unwrap();
            stats.backend_stats["dead_lettered"].parse().unwrap()
        }

        async fn advance(&self, by: Duration) -> bool {
            self.clock.advance(by);
            true
        }
    }

    #[tokio::test]
    async fn in_memory_conforms_to_the_channel_contract() {
        conformance::run_all(&InMemoryFixture::default()).await;
    }

    fn scope() -> ChannelScope {
        ChannelScope::new("tenant", "ns")
    }

    /// At-most-once (the default delivery) channel with optional send/receive timeouts.
    fn config(capacity: u64, timeout: Option<i64>) -> ChannelConfig {
        let limit = timeout.and_then(proto_secs);
        ChannelConfig {
            name: "test-channel".to_string(),
            provider: ChannelProvider::ChannelProviderInMemory as i32,
            capacity,
            backend_config: Some(channel_config::BackendConfig::InMemory(InMemoryConfig {
                send_timeout: limit,
                receive_timeout: limit,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn message(id: &str) -> Message {
        Message {
            id: id.to_string(),
            payload: id.as_bytes().to_vec(),
            ..Default::default()
        }
    }

    async fn claiming(capacity: u64, clock: Arc<dyn Clock>) -> InMemoryChannel {
        let config = ChannelConfig {
            delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
            visibility_timeout: proto_secs(10),
            ..config(capacity, None)
        };
        InMemoryChannel::with_clock(&scope(), config, clock)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn creates_bounded_and_unbounded_channels_in_a_scope() {
        for capacity in [0, 10] {
            let channel = InMemoryChannel::new(&scope(), config(capacity, None))
                .await
                .unwrap();
            assert_eq!(channel.get_config().capacity, capacity);
            assert_eq!(channel.scope(), &scope());
            assert!(!channel.is_closed());
        }
    }

    #[tokio::test]
    async fn rejects_a_config_for_another_provider_or_a_bad_visibility_timeout() {
        let mut other = config(1, None);
        other.provider = ChannelProvider::ChannelProviderRedis as i32;
        let bad_timeout = ChannelConfig {
            visibility_timeout: proto_secs(-1),
            ..config(1, None)
        };
        for bad in [other, bad_timeout] {
            assert!(matches!(
                InMemoryChannel::new(&scope(), bad).await,
                Err(ChannelError::InvalidConfiguration(_))
            ));
        }
    }

    #[tokio::test]
    async fn at_most_once_receive_consumes_and_ack_nack_are_no_ops() {
        let channel = InMemoryChannel::new(&scope(), config(0, None))
            .await
            .unwrap();
        channel.send(message("a")).await.unwrap();
        let received = channel.receive(10).await.unwrap();
        assert_eq!(received[0].id, "a");
        channel.ack("a").await.unwrap();
        channel.nack("a", true, None).await.unwrap();
        assert!(channel.try_receive(10).await.unwrap().is_empty());
        assert_eq!(channel.get_stats().await.unwrap().messages_pending, 0);
    }

    #[tokio::test]
    async fn receive_returns_what_is_queued_without_waiting_for_max() {
        let channel = InMemoryChannel::new(&scope(), config(0, None))
            .await
            .unwrap();
        for id in ["a", "b", "c"] {
            channel.send(message(id)).await.unwrap();
        }
        let received = channel.receive(10).await.unwrap();
        let ids: Vec<_> = received.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert!(channel.receive(0).await.unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn receive_times_out_on_an_empty_channel() {
        let channel = InMemoryChannel::new(&scope(), config(0, Some(1)))
            .await
            .unwrap();
        assert!(matches!(
            channel.receive(1).await,
            Err(ChannelError::Timeout(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn send_times_out_on_a_full_bounded_channel() {
        let channel = InMemoryChannel::new(&scope(), config(1, Some(1)))
            .await
            .unwrap();
        channel.send(message("fits")).await.unwrap();
        assert!(matches!(
            channel.send(message("blocked")).await,
            Err(ChannelError::Timeout(_))
        ));
        assert_eq!(channel.get_stats().await.unwrap().messages_failed, 1);
    }

    #[tokio::test]
    async fn closed_channel_rejects_send_and_publish() {
        let channel = InMemoryChannel::new(&scope(), config(0, None))
            .await
            .unwrap();
        channel.close().await.unwrap();
        assert!(channel.is_closed());
        assert!(matches!(
            channel.send(message("x")).await,
            Err(ChannelError::ChannelClosed(_))
        ));
        assert!(matches!(
            channel.publish(message("x")).await,
            Err(ChannelError::ChannelClosed(_))
        ));
    }

    #[tokio::test]
    async fn close_wakes_a_blocked_receiver_with_channel_closed() {
        let channel = Arc::new(
            InMemoryChannel::new(&scope(), config(0, None))
                .await
                .unwrap(),
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let waiting = {
            let channel = channel.clone();
            tokio::spawn(async move {
                let receive = channel.receive(1);
                tokio::pin!(receive);
                // Poll once so the receiver is registered as a waiter before `close` runs.
                assert!(futures::poll!(&mut receive).is_pending());
                started_tx.send(()).unwrap();
                receive.await
            })
        };
        started_rx.await.unwrap();
        channel.close().await.unwrap();
        assert!(matches!(
            waiting.await.unwrap(),
            Err(ChannelError::ChannelClosed(_))
        ));
    }

    #[tokio::test]
    async fn a_closed_channel_drains_before_receive_reports_closed() {
        let channel = InMemoryChannel::new(&scope(), config(0, None))
            .await
            .unwrap();
        channel.send(message("last")).await.unwrap();
        channel.close().await.unwrap();
        assert_eq!(channel.receive(10).await.unwrap()[0].id, "last");
        assert!(matches!(
            channel.receive(1).await,
            Err(ChannelError::ChannelClosed(_))
        ));
        assert!(channel.try_receive(1).await.unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn close_wakes_a_receiver_waiting_on_a_claim_expiry() {
        let channel = Arc::new(claiming(0, Arc::new(PausedClock::start())).await);
        channel.send(message("m")).await.unwrap();
        channel.receive(1).await.unwrap();
        let waiting = {
            let channel = channel.clone();
            tokio::spawn(async move { channel.receive(1).await })
        };
        tokio::task::yield_now().await;
        channel.close().await.unwrap();
        assert!(matches!(
            waiting.await.unwrap(),
            Err(ChannelError::ChannelClosed(_))
        ));
    }

    #[tokio::test]
    async fn close_fails_a_sender_blocked_on_capacity() {
        let channel = Arc::new(
            InMemoryChannel::new(&scope(), config(1, None))
                .await
                .unwrap(),
        );
        channel.send(message("fits")).await.unwrap();
        let mut blocked = Box::pin(channel.send(message("blocked")));
        assert!(futures::poll!(&mut blocked).is_pending());
        channel.close().await.unwrap();
        assert!(matches!(blocked.await, Err(ChannelError::ChannelClosed(_))));
    }

    #[tokio::test]
    async fn an_empty_tenant_cannot_own_a_channel() {
        let err = InMemoryChannel::new(&ChannelScope::new("", "ns"), config(0, None))
            .await
            .err();
        assert!(matches!(err, Some(ChannelError::InvalidConfiguration(_))));
    }

    #[tokio::test]
    async fn publish_reaches_every_subscriber() {
        let channel = InMemoryChannel::new(&scope(), config(0, None))
            .await
            .unwrap();
        let mut first = channel.subscribe(None).await.unwrap();
        let mut second = channel.subscribe(None).await.unwrap();
        assert_eq!(channel.publish(message("event")).await.unwrap(), 2);
        assert_eq!(first.next().await.unwrap().id, "event");
        assert_eq!(second.next().await.unwrap().id, "event");
    }

    #[tokio::test]
    async fn publish_before_any_subscribe_does_not_allocate_the_broadcast_channel() {
        let channel = InMemoryChannel::new(&scope(), config(0, None))
            .await
            .unwrap();
        assert_eq!(channel.publish(message("m")).await.unwrap(), 0);
        assert!(channel.broadcast_tx.get().is_none());
    }

    #[tokio::test]
    async fn stats_track_sent_received_and_pending() {
        let channel = InMemoryChannel::new(&scope(), config(10, None))
            .await
            .unwrap();
        for id in ["a", "b", "c"] {
            channel.send(message(id)).await.unwrap();
        }
        channel.try_receive(2).await.unwrap();
        let stats = channel.get_stats().await.unwrap();
        assert_eq!(
            (
                stats.messages_sent,
                stats.messages_received,
                stats.messages_pending
            ),
            (3, 2, 1)
        );
    }

    #[tokio::test]
    async fn full_bounded_channel_blocks_the_sender_until_a_receive_makes_room() {
        let channel = InMemoryChannel::new(&scope(), config(2, None))
            .await
            .unwrap();
        channel.send(message("a")).await.unwrap();
        channel.send(message("b")).await.unwrap();

        let mut blocked = Box::pin(channel.send(message("c")));
        assert!(
            futures::poll!(&mut blocked).is_pending(),
            "send must block at capacity"
        );

        assert_eq!(channel.receive(1).await.unwrap()[0].id, "a");
        assert_eq!(blocked.await.unwrap(), "c");
        let ids: Vec<_> = channel
            .receive(10)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["b", "c"]);
    }

    #[tokio::test]
    async fn claiming_channel_frees_capacity_only_when_a_message_is_settled() {
        let channel = claiming(1, Arc::new(ManualClock::new())).await;
        channel.send(message("a")).await.unwrap();
        let claimed = channel.receive(1).await.unwrap();

        let mut blocked = Box::pin(channel.send(message("b")));
        assert!(
            futures::poll!(&mut blocked).is_pending(),
            "a claimed message still counts"
        );

        channel.ack(&claimed[0].id).await.unwrap();
        assert_eq!(blocked.await.unwrap(), "b");
    }

    #[tokio::test]
    async fn concurrent_senders_beyond_capacity_all_complete_as_the_consumer_drains() {
        let channel = Arc::new(
            InMemoryChannel::new(&scope(), config(3, None))
                .await
                .unwrap(),
        );
        let senders: Vec<_> = (0..10)
            .map(|i| {
                let channel = channel.clone();
                tokio::spawn(async move { channel.send(message(&format!("m{i}"))).await })
            })
            .collect();
        let mut received = 0;
        while received < 10 {
            received += channel.receive(10).await.unwrap().len();
        }
        for sender in senders {
            sender.await.unwrap().unwrap();
        }
        assert_eq!(channel.get_stats().await.unwrap().messages_sent, 10);
    }

    #[tokio::test]
    async fn unbounded_channel_never_blocks_the_sender() {
        let channel = InMemoryChannel::new(&scope(), config(0, None))
            .await
            .unwrap();
        for i in 0..5_000 {
            channel.send(message(&i.to_string())).await.unwrap();
        }
        assert_eq!(channel.get_stats().await.unwrap().messages_pending, 5_000);
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_receiver_wakes_when_a_delayed_nack_comes_due() {
        let channel = Arc::new(claiming(0, Arc::new(PausedClock::start())).await);
        channel.send(message("m")).await.unwrap();
        let first = channel.receive(1).await.unwrap();
        channel
            .nack(&first[0].id, true, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        // Nothing is claimable until the delay ends; paused time jumps there once idle.
        let again = channel.receive(1).await.unwrap();
        assert_eq!((again[0].id.as_str(), again[0].delivery_count), ("m", 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_receiver_wakes_when_a_claim_expires() {
        let channel = Arc::new(claiming(0, Arc::new(PausedClock::start())).await);
        channel.send(message("m")).await.unwrap();
        let first = channel.receive(1).await.unwrap();
        assert_eq!(first[0].delivery_count, 0);
        // The queue is empty (the message is claimed): this receive blocks until the ten second
        // claim expires; paused time jumps there as soon as every task is idle.
        let redelivered = channel.receive(1).await.unwrap();
        assert_eq!(
            (redelivered[0].id.as_str(), redelivered[0].delivery_count),
            ("m", 1)
        );
    }

    #[tokio::test]
    async fn a_blocked_receiver_wakes_on_a_send_from_another_task() {
        let channel = Arc::new(
            InMemoryChannel::new(&scope(), config(0, None))
                .await
                .unwrap(),
        );
        let waiting = {
            let channel = channel.clone();
            tokio::spawn(async move { channel.receive(1).await })
        };
        channel.send(message("late")).await.unwrap();
        assert_eq!(waiting.await.unwrap().unwrap()[0].id, "late");
    }

    #[tokio::test]
    async fn requeued_and_expired_messages_return_to_their_original_position() {
        let clock = Arc::new(ManualClock::new());
        let channel = claiming(0, clock.clone()).await;
        for id in ["a", "b", "c"] {
            channel.send(message(id)).await.unwrap();
        }
        let first = channel.try_receive(1).await.unwrap();
        channel.nack(&first[0].id, true, None).await.unwrap();
        let second = channel.try_receive(2).await.unwrap();
        let ids: Vec<_> = second.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            ["a", "b"],
            "the requeued message keeps the head of the queue"
        );
        clock.advance(Duration::from_secs(11));
        let ids: Vec<_> = channel
            .try_receive(3)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn dead_letters_are_kept_with_their_delivery_count_and_dropped_without_a_dlq() {
        let options = Options {
            dead_letter_queue: Some("dlq".into()),
            ..Options::default()
        };
        let with_dlq = InMemoryChannel::new(&scope(), queue_config("q", &options))
            .await
            .unwrap();
        with_dlq.send(message("bad")).await.unwrap();
        let bad = with_dlq.try_receive(1).await.unwrap();
        with_dlq.nack(&bad[0].id, false, None).await.unwrap();
        let dead = with_dlq.dead_letters();
        assert_eq!((dead[0].id.as_str(), dead[0].delivery_count), ("bad", 1));
        assert_eq!(with_dlq.get_stats().await.unwrap().messages_pending, 0);

        let no_dlq = InMemoryChannel::new(&scope(), queue_config("q", &Options::default()))
            .await
            .unwrap();
        no_dlq.send(message("bad")).await.unwrap();
        let bad = no_dlq.try_receive(1).await.unwrap();
        no_dlq.nack(&bad[0].id, false, None).await.unwrap();
        assert!(no_dlq.dead_letters().is_empty());
        assert_eq!(
            no_dlq.get_stats().await.unwrap().backend_stats["dead_lettered"],
            "0"
        );
    }

    #[tokio::test]
    async fn the_dead_letter_list_keeps_only_the_latest_messages() {
        let options = Options {
            dead_letter_queue: Some("dlq".into()),
            ..Options::default()
        };
        let channel = InMemoryChannel::new(&scope(), queue_config("q", &options))
            .await
            .unwrap();
        for i in 0..MAX_RETAINED_DEAD_LETTERS + 5 {
            channel.send(message(&i.to_string())).await.unwrap();
        }
        let all = channel.try_receive(u32::MAX).await.unwrap();
        for m in &all {
            channel.nack(&m.id, false, None).await.unwrap();
        }
        let kept = channel.dead_letters();
        assert_eq!(kept.len(), MAX_RETAINED_DEAD_LETTERS);
        assert_eq!(kept[0].id, "5");
        let total =
            channel.get_stats().await.unwrap().backend_stats["dead_lettered"].parse::<usize>();
        assert_eq!(total.unwrap(), MAX_RETAINED_DEAD_LETTERS + 5);
    }

    #[tokio::test]
    async fn messages_with_the_same_id_are_claimed_and_acked_independently() {
        let channel = claiming(0, Arc::new(ManualClock::new())).await;
        channel.send(message("dup")).await.unwrap();
        channel.send(message("dup")).await.unwrap();
        assert_eq!(channel.try_receive(5).await.unwrap().len(), 2);
        channel.ack("dup").await.unwrap();
        channel.ack("dup").await.unwrap();
        assert!(matches!(
            channel.ack("dup").await,
            Err(ChannelError::MessageNotFound(_))
        ));
        assert_eq!(channel.get_stats().await.unwrap().messages_pending, 0);
    }
}
