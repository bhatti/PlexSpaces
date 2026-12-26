// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The sending half of a mailbox: admission, control lane, acknowledgement, and shutdown.
//!
//! # Architecture
//! `Mailbox::new` returns `(Mailbox, MailboxReceiver)`. The `Mailbox` is `Send + Sync` and shared
//! behind an `Arc` by everything that sends to the actor; the receiver is owned by the actor.
//!
//! ```text
//!                     +-- ctrl lane (unbounded mpsc) -------------------------+
//! enqueue(msg) -----> |                                                       | --> receiver
//!   __* types         +-- data lane: MessageQueue (bounded, ordered) ---------+     (ctrl first)
//!   others                 in-memory: receiver pops it directly
//!                          durable:   queue -> writer -> Channel -> pump -> receiver
//! ```
//!
//! # Enqueue pipeline (`enqueue`)
//! 1. **Ctrl routing** - types starting with `__` bypass everything below.
//! 2. **Shutdown guard** - durable mailboxes refuse work once shutdown began.
//! 3. **Idempotency claim** - one atomic claim in the node store (`dedup.rs`); duplicates stop here.
//! 4. **Offer** - the queue decides capacity, backpressure, and last-write-wins atomically
//!    (`queue.rs`). A message the queue refuses, discards, or evicts releases its claim, so the
//!    client's retry is not mistaken for a duplicate.
//! 5. **Accounting** - lifetime counters and bounded metrics.
//!
//! The claim is *completed* later, by [`Mailbox::ack_message`] once the actor finished the
//! message, so enqueue pays one store round trip and none after queueing.
//!
//! # Delivery guarantee
//! In-memory mailboxes deliver at most once (a crash loses the queue). Durable mailboxes deliver
//! **at least once**: the actor loop acks a message after processing succeeded and nacks it after
//! a failure; anything unacknowledged is redelivered by the channel. See `durable.rs` and the
//! backing rules in `persistence.rs`.
//!
//! # Why the ctrl lane is unbounded
//! Ctrl messages are lifecycle signals (EXIT, DOWN, PING) produced one per link, monitor, or
//! probe. Their volume is bounded by the actor graph, not by traffic. A bound would force
//! `enqueue` to either block a dying actor's notifications or drop them, and losing an EXIT or
//! DOWN breaks supervision. Backpressure therefore applies to data messages only.

use crate::mailbox::config::MailboxSettings;
use crate::mailbox::dedup::{Admission, Deduplicator};
use crate::mailbox::durable::{self, DurableLink};
use crate::mailbox::error::MailboxError;
use crate::mailbox::metrics::{Delivery, MailboxMetrics, Outcome};
use crate::mailbox::persistence::{self, Backing};
use crate::mailbox::queue::{MessageQueue, Offered};
use crate::mailbox::receiver::{is_ctrl_message, CtrlLane, DataLane, DataSource, MailboxReceiver};
use crate::mailbox::stats::{Counters, MailboxObservabilityStats};
use crate::mailbox::tracked::tracked_key;
use crate::Channel;
use plexspaces_proto::common::v1::Message as ProtoMessage;
use plexspaces_proto::mailbox::v1::MailboxConfig;
use plexspaces_service_traits::IdempotencyStore;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

/// Shutdown budget when the caller passes no timeout.
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// The channel a durable mailbox persists into, and the link to its pump.
struct DurableState {
    channel: Arc<dyn Channel>,
    link: Arc<DurableLink>,
    /// Whether this mailbox created the channel and so may close it (see `persistence.rs`).
    owns_channel: bool,
}

/// Gives an idempotency claim back when the enqueue is dropped before it settled the claim
/// itself, so a retry of a cancelled enqueue is not mistaken for a duplicate. The release runs
/// on a spawned task (outside a runtime it is skipped), so a retry racing the drop can still
/// see the key for a moment.
struct ClaimGuard {
    dedup: Arc<Deduplicator>,
    key: String,
    armed: bool,
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (dedup, key) = (self.dedup.clone(), std::mem::take(&mut self.key));
            runtime.spawn(async move { dedup.abort(&key).await });
        }
    }
}

fn disarm(guard: &mut Option<ClaimGuard>) {
    if let Some(guard) = guard {
        guard.armed = false;
    }
}

/// Outcome of the idempotency gate at enqueue.
enum Gate {
    /// A duplicate: skip the message.
    Duplicate,
    /// Proceed; carries the key this call claimed (to release if the queue refuses the message).
    Proceed(Option<String>),
}

/// Sender half of a mailbox. See the module docs for the architecture.
pub struct Mailbox {
    mailbox_id: String,
    settings: MailboxSettings,
    queue: Arc<MessageQueue>,
    ctrl_tx: mpsc::UnboundedSender<Box<ProtoMessage>>,
    ctrl_size: Arc<AtomicUsize>,
    /// Present for durable mailboxes only; in-memory mailboxes never touch a channel.
    durable: Option<DurableState>,
    dedup: Option<Arc<Deduplicator>>,
    counters: Counters,
    metrics: Arc<MailboxMetrics>,
    /// Set when shutdown begins on a durable mailbox; new messages are then refused.
    shutting_down: AtomicBool,
    in_progress: AtomicUsize,
    /// Notified (to all waiters) when `in_progress` returns to zero.
    idle: Notify,
}

impl Mailbox {
    /// Create a mailbox and its receiver.
    ///
    /// `idempotency_store` is the node-wide dedup store (`None` for temporary senders);
    /// `tenant_id`/`namespace` scope its keys and label the metrics, and `mailbox_id` is part of
    /// every key it stores (see [`idempotency_store_key`](crate::mailbox::idempotency_store_key))
    /// so one client key sent to two actors is two independent entries. `channel` injects a
    /// pre-built backend (for example from the node's `ChannelRepository`) and makes the mailbox
    /// durable; without it, a non-in-memory `channel_provider` creates one from
    /// `config.channel_config`, and otherwise the mailbox is plain memory. The full table of
    /// provider x channel outcomes is in `persistence.rs`.
    ///
    /// # Errors
    /// - [`MailboxError::InvalidConfig`] for an unknown `channel_provider`.
    /// - [`MailboxError::PersistenceUnavailable`] when durability is requested (an injected
    ///   channel or a non-in-memory provider) from a backend that cannot persist and redeliver.
    /// - [`MailboxError::StorageError`] if the backend cannot be created.
    pub async fn new(
        config: MailboxConfig,
        mailbox_id: String,
        tenant_id: String,
        namespace: String,
        idempotency_store: Option<Arc<dyn IdempotencyStore>>,
        channel: Option<Arc<dyn Channel>>,
    ) -> Result<(Self, MailboxReceiver), MailboxError> {
        let mut settings = MailboxSettings::resolve(&config)?;
        let backing = persistence::open(
            &settings,
            &config,
            &mailbox_id,
            (&tenant_id, &namespace),
            channel,
        )
        .await?;
        settings.provider = backing.provider();
        let queue = Arc::new(MessageQueue::new(&settings));
        let metrics = Arc::new(MailboxMetrics::new(
            tenant_id.clone(),
            namespace.clone(),
            settings.backend_type(),
        ));
        let dedup = idempotency_store.map(|s| {
            Arc::new(Deduplicator::new(
                s,
                tenant_id,
                namespace,
                mailbox_id.clone(),
            ))
        });
        let (source, durable) = data_source(backing, &queue, &dedup, &metrics);
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let ctrl_size = Arc::new(AtomicUsize::new(0));
        let receiver = MailboxReceiver::new(
            CtrlLane::new(ctrl_rx, Arc::clone(&ctrl_size)),
            DataLane::new(source),
            Arc::clone(&metrics),
        );
        let mailbox = Mailbox {
            mailbox_id,
            settings,
            queue,
            ctrl_tx,
            ctrl_size,
            durable,
            dedup,
            counters: Counters::default(),
            metrics,
            shutting_down: AtomicBool::new(false),
            in_progress: AtomicUsize::new(0),
            idle: Notify::new(),
        };
        Ok((mailbox, receiver))
    }

    /// Enqueue a message.
    ///
    /// Control messages (`message_type` starting with `__`) always succeed. Data messages are
    /// subject to idempotency, capacity, and backpressure; a duplicate or a `DropNewest` discard
    /// still returns `Ok`.
    ///
    /// # Errors
    /// - [`MailboxError::Full`] when the queue is full under the `Error` policy.
    /// - [`MailboxError::Closed`] (carrying the message back) after [`Mailbox::close_intake`].
    /// - [`MailboxError::StorageError`] when a durable mailbox is shutting down or its channel
    ///   failed permanently (closed). A transient persistence failure happens after `enqueue`
    ///   returned; the writer retries it and, if that fails too, reports it through the
    ///   `persist_failed` counter and an error log (see `durable.rs`).
    pub async fn enqueue(&self, message: ProtoMessage) -> Result<(), MailboxError> {
        if is_ctrl_message(&message.message_type) {
            self.enqueue_ctrl(message);
            return Ok(());
        }
        self.guard_not_shutting_down()?;
        if self.dedup.is_some() {
            // Boxed: claiming and releasing keys is the opt-in path, and inline it would size
            // every enqueue (which an actor's `tell` boxes and copies per delivery) after it.
            return Box::pin(self.enqueue_deduplicated(message)).await;
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                mailbox_id = %self.mailbox_id,
                message_id = %message.id,
                message_type = %message.message_type,
                "mailbox enqueue"
            );
        }
        // Offered first without registering for space: a queue with room, the usual case, never
        // waits. Only a full `Block` queue enters the (boxed) wait, which registers before it
        // offers again, so a dequeue in between is not missed.
        let offered = match self.queue.offer(message) {
            Ok(Ok(offered)) => Ok(offered),
            Ok(Err(returned)) => Box::pin(self.offer_waiting(*returned)).await,
            Err(e) => Err(e),
        };
        self.settle_offer(offered)
    }

    /// [`enqueue`](Self::enqueue) for a mailbox with an idempotency store: the message's key is
    /// claimed first and released again on every path that does not queue it.
    async fn enqueue_deduplicated(&self, message: ProtoMessage) -> Result<(), MailboxError> {
        let claimed = match self.claim_idempotency(&message).await {
            Gate::Duplicate => return Ok(()),
            Gate::Proceed(claimed) => claimed,
        };
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                mailbox_id = %self.mailbox_id,
                message_id = %message.id,
                message_type = %message.message_type,
                "mailbox enqueue"
            );
        }
        // Waiting for room is an await point: a cancelled caller must not keep the claim.
        let mut guard = claimed
            .as_deref()
            .zip(self.dedup.as_ref())
            .map(|(key, dedup)| ClaimGuard { dedup: dedup.clone(), key: key.to_string(), armed: true });
        let offered = self.offer_waiting(message).await;
        // An accepted message keeps its claim; every other path releases it below, and the guard
        // stays armed until that release finished so a cancel in between cannot leak the key.
        if matches!(offered, Ok(Offered::Accepted { .. })) {
            disarm(&mut guard);
        }
        match offered {
            Ok(offered) => {
                self.release_unqueued(claimed.as_deref(), &offered).await;
                disarm(&mut guard);
                self.account(&offered);
                Ok(())
            }
            Err(e) => {
                self.record_rejection(&e);
                // Released so the retry of a refused message is not mistaken for a duplicate.
                self.release(claimed.as_deref()).await;
                disarm(&mut guard);
                Err(e)
            }
        }
    }

    /// Accounts the outcome of an offer made without an idempotency store.
    fn settle_offer(&self, offered: Result<Offered, MailboxError>) -> Result<(), MailboxError> {
        match offered {
            Ok(offered) => {
                self.account(&offered);
                Ok(())
            }
            Err(e) => {
                self.record_rejection(&e);
                Err(e)
            }
        }
    }

    fn record_rejection(&self, error: &MailboxError) {
        self.metrics.enqueue(match error {
            MailboxError::Closed(_) => Outcome::RejectedClosed,
            _ => Outcome::RejectedFull,
        });
    }

    /// Offers `message`; under `Block` backpressure a full queue makes the sender wait for a
    /// dequeue, up to `block_timeout`, then fail with `Full` like the `Error` policy.
    async fn offer_waiting(&self, mut message: ProtoMessage) -> Result<Offered, MailboxError> {
        let deadline = tokio::time::Instant::now() + self.settings.block_timeout;
        loop {
            // Registered before the offer, so a dequeue between the two is not missed.
            let mut space = std::pin::pin!(self.queue.space().notified());
            space.as_mut().enable();
            match self.queue.offer(message)? {
                Ok(offered) => return Ok(offered),
                // Full under `Block`: the queue handed the message back to retry.
                Err(returned) => message = *returned,
            }
            if tokio::time::timeout_at(deadline, space).await.is_err() {
                return Err(self.queue.full_error());
            }
        }
    }

    fn enqueue_ctrl(&self, message: ProtoMessage) {
        // Count before sending so the receiver's decrement can never run first and underflow.
        self.ctrl_size.fetch_add(1, Ordering::Release);
        if self.ctrl_tx.send(Box::new(message)).is_err() {
            // The actor is gone; nobody will ever read this signal.
            self.ctrl_size.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        self.metrics.ctrl_enqueued();
    }

    /// Refuse work a durable mailbox cannot keep: it is shutting down, or its channel failed
    /// permanently (the writer recorded why), so accepting a message would only lose it later.
    fn guard_not_shutting_down(&self) -> Result<(), MailboxError> {
        // The permanent failure goes first: it is the more useful reason once both apply.
        if let Some(reason) = self.durable.as_ref().and_then(|d| d.link.failure()) {
            return Err(MailboxError::StorageError(format!(
                "Mailbox cannot persist messages: {reason}"
            )));
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(MailboxError::StorageError(
                "Mailbox is shutting down, not accepting new messages".to_string(),
            ));
        }
        Ok(())
    }

    /// Claim the message's idempotency key (one atomic store call), if it has a tracked one.
    async fn claim_idempotency(&self, message: &ProtoMessage) -> Gate {
        let (Some(dedup), Some(key)) = (&self.dedup, tracked_key(message)) else {
            return Gate::Proceed(None);
        };
        match dedup.claim(key).await {
            Admission::Duplicate => {
                self.metrics.enqueue(Outcome::Duplicate);
                Gate::Duplicate
            }
            Admission::Claimed => Gate::Proceed(Some(key.to_string())),
            Admission::Untracked => Gate::Proceed(None),
        }
    }

    /// Release keys whose message did not (or no longer will) reach the actor, so a client retry
    /// is accepted instead of being mistaken for a duplicate.
    async fn release_unqueued(&self, claimed: Option<&str>, offered: &Offered) {
        match offered {
            Offered::Accepted { evicted, .. } => {
                if let Some(old) = evicted {
                    self.release(tracked_key(old)).await;
                }
            }
            _ => self.release(claimed).await,
        }
    }

    async fn release(&self, key: Option<&str>) {
        if let (Some(dedup), Some(key)) = (&self.dedup, key) {
            dedup.abort(key).await;
        }
    }

    fn account(&self, offered: &Offered) {
        let outcome = match offered {
            Offered::Accepted { evicted, .. } => {
                self.counters.record_enqueued();
                if evicted.is_some() {
                    self.counters.record_dropped();
                    Outcome::AcceptedEvictedOldest
                } else {
                    Outcome::Accepted
                }
            }
            Offered::DroppedIncoming => {
                self.counters.record_dropped();
                Outcome::DroppedNewest
            }
            Offered::StaleOverwrite => Outcome::StaleOverwrite,
            Offered::ConsumerGone => Outcome::ConsumerGone,
        };
        self.metrics.enqueue(outcome);
    }

    /// Send a message (alias for [`Mailbox::enqueue`]).
    ///
    /// Not an `async fn`: returning the enqueue future itself saves a nested future that would
    /// hold another copy of the 400-byte message.
    pub fn send(
        &self,
        message: ProtoMessage,
    ) -> impl std::future::Future<Output = Result<(), MailboxError>> + '_ {
        self.enqueue(message)
    }

    /// Acknowledge that the actor finished processing `message` successfully.
    ///
    /// Completes the message's idempotency key (so duplicates and post-crash redeliveries are
    /// recognised) and, for a durable mailbox, acks the channel, which deletes the message. The
    /// key is completed first: a crash between the two redelivers a message whose key is already
    /// completed, which the pump acks and skips, whereas the reverse order would lose the record.
    ///
    /// Only a message the pump claimed from the channel is acked there. A control message never
    /// went through the channel, so it has no claim to settle; settling a message twice is
    /// likewise a no-op the second time.
    ///
    /// # Errors
    /// [`MailboxError::StorageError`] if the channel rejects the ack, for example because the
    /// claim expired while the handler ran; the message is then redelivered (and, when it has an
    /// idempotency key, skipped because that key completed).
    pub async fn ack_message(&self, message: &ProtoMessage) -> Result<(), MailboxError> {
        if let (Some(dedup), Some(key)) = (&self.dedup, tracked_key(message)) {
            dedup.complete(key).await;
        }
        if let Some(durable) = &self.durable {
            // Released even if the ack fails: the redelivered copy must not be treated as held.
            if durable.link.finish(&message.id) {
                if let Err(e) = durable.channel.ack(&message.id).await {
                    self.metrics.delivery(Delivery::AckFailed);
                    return Err(MailboxError::StorageError(format!(
                        "Failed to ack message: {e}"
                    )));
                }
            }
        }
        self.metrics.delivery(Delivery::Acked);
        self.counters.record_dequeued();
        tracing::trace!(mailbox_id = %self.mailbox_id, message_id = %message.id, "Message acked");
        Ok(())
    }

    /// Report that processing `message` failed.
    ///
    /// A durable mailbox returns a message it claimed from the channel to the channel (`nack`
    /// with requeue), which makes it visible again with its delivery count incremented, or
    /// dead-letters it once the channel's retry policy is exhausted. The idempotency key stays
    /// claimed while the channel may still redeliver. Anything without a channel claim (an
    /// in-memory mailbox's message, or a control message) has no redelivery, so it is dropped and
    /// its key released: a client retry is accepted as new.
    ///
    /// # Errors
    /// [`MailboxError::StorageError`] if the channel rejects the nack; the message is then
    /// redelivered after its visibility timeout.
    pub async fn nack_message(
        &self,
        message: &ProtoMessage,
        error: Option<&str>,
    ) -> Result<(), MailboxError> {
        match &self.durable {
            Some(durable) if durable.link.finish(&message.id) => {
                self.nack_durable(durable, message).await?
            }
            _ => {
                self.release(tracked_key(message)).await;
                self.counters.record_dropped();
                self.metrics.delivery(Delivery::Nacked);
            }
        }
        tracing::trace!(
            mailbox_id = %self.mailbox_id, message_id = %message.id, error = ?error, "Message nacked"
        );
        Ok(())
    }

    async fn nack_durable(
        &self,
        durable: &DurableState,
        message: &ProtoMessage,
    ) -> Result<(), MailboxError> {
        let delay = durable::redelivery_backoff(message.delivery_count);
        if let Err(e) = durable.channel.nack(&message.id, true, Some(delay)).await {
            self.metrics.delivery(Delivery::NackFailed);
            return Err(MailboxError::StorageError(format!(
                "Failed to nack message: {e}"
            )));
        }
        self.metrics.delivery(Delivery::Nacked);
        // The requeued copy is visible now; read it back without waiting for the idle timer.
        durable.link.wake_pump();
        Ok(())
    }

    /// Data messages admitted but not yet handed to the actor and held in this process's memory
    /// (excludes ctrl messages).
    ///
    /// In-memory mailbox: the queued messages, bounded by the configured capacity. Durable
    /// mailbox: the messages staged for persistence plus those already on the pump's lane to
    /// the actor; a backlog waiting in the backend is **not** counted (it is bounded by the
    /// backend, and `ChannelStats::messages_pending` reports it), and a message the actor has
    /// dequeued but not yet acked is not counted either.
    pub fn size(&self) -> usize {
        self.queue.depth()
    }

    /// Number of pending control messages.
    pub fn ctrl_size(&self) -> usize {
        self.ctrl_size.load(Ordering::Relaxed)
    }

    /// True if the backend persists messages across restarts (SQLite, Redis, Kafka, NATS, ...).
    pub fn is_durable(&self) -> bool {
        self.settings.is_durable()
    }

    /// True if messages live only in process memory.
    pub fn is_in_memory(&self) -> bool {
        self.settings.is_in_memory()
    }

    /// Backend name for logs and metrics (`in_memory`, `sqlite`, `redis`, ...).
    pub fn backend_type(&self) -> &'static str {
        self.settings.backend_type()
    }

    /// Snapshot of depth, lifetime counters, and backend for observability.
    pub fn get_stats(&self) -> MailboxObservabilityStats {
        MailboxObservabilityStats {
            data_queue_size: self.size(),
            ctrl_queue_size: self.ctrl_size(),
            total_enqueued: self.counters.enqueued(),
            total_dequeued: self.counters.dequeued(),
            total_dropped: self.counters.dropped(),
            backend_type: self.backend_type().to_string(),
            is_durable: self.is_durable(),
        }
    }

    /// Refuse further data messages with [`MailboxError::Closed`] while everything already queued
    /// stays deliverable, so the actor can drain its backlog before it stops. Control messages
    /// are still accepted. Irreversible: a mailbox belongs to one incarnation of its actor.
    pub fn close_intake(&self) {
        self.queue.close_intake();
    }

    /// Whether [`Mailbox::close_intake`] was called.
    pub fn is_intake_closed(&self) -> bool {
        self.queue.is_intake_closed()
    }

    /// Stop accepting messages, wait for staged messages to be persisted and in-progress ones to
    /// finish (bounded by `timeout`, default 30 s), then stop reading from the durable backend.
    ///
    /// The channel is closed only if this mailbox created it. A channel handed in through
    /// [`Mailbox::new`] belongs to its supplier (the node's repository caches it per actor and
    /// gives it to the actor's next incarnation), so it is left open for that incarnation;
    /// closing it here would make every message the next incarnation receives fail to persist.
    ///
    /// In-memory mailboxes keep accepting messages; only draining applies to them.
    pub async fn graceful_shutdown(&self, timeout: Option<Duration>) -> Result<(), MailboxError> {
        tracing::info!(mailbox_id = %self.mailbox_id, backend = self.backend_type(), "Starting graceful shutdown");
        if !self.is_in_memory() {
            self.shutting_down.store(true, Ordering::Release);
        }
        let limit = timeout.unwrap_or(DEFAULT_SHUTDOWN_TIMEOUT);
        if tokio::time::timeout(limit, self.drain()).await.is_err() {
            tracing::warn!(mailbox_id = %self.mailbox_id, "Timed out draining mailbox during shutdown");
        }
        if let Some(durable) = &self.durable {
            // Always stop reading: a successor mailbox on the same channel must not compete with
            // a pump that feeds a lane nobody will read.
            durable.link.stop();
            if durable.owns_channel {
                if let Err(e) = durable.channel.close().await {
                    tracing::warn!(mailbox_id = %self.mailbox_id, error = %e, "Failed to close channel");
                }
            }
        }
        tracing::info!(mailbox_id = %self.mailbox_id, "Graceful shutdown completed");
        Ok(())
    }

    async fn drain(&self) {
        if !self.is_in_memory() {
            self.queue.wait_drained().await;
        }
        loop {
            // Created before the check so a concurrent `end_processing` cannot be missed.
            let idle = self.idle.notified();
            if self.in_progress.load(Ordering::Acquire) == 0 {
                return;
            }
            idle.await;
        }
    }

    /// Messages whose processing has begun and not ended (what a graceful shutdown waits for).
    pub fn in_flight(&self) -> usize {
        self.in_progress.load(Ordering::Acquire)
    }

    /// Mark the start of message processing (for graceful-shutdown draining).
    pub fn begin_processing(&self) {
        self.in_progress.fetch_add(1, Ordering::Relaxed);
    }

    /// Mark the end of message processing.
    pub fn end_processing(&self) {
        if self.in_progress.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle.notify_waiters();
        }
    }
}

impl Drop for Mailbox {
    /// Closing the queue lets the receiver finish and the durable writer flush then exit.
    fn drop(&mut self) {
        self.queue.close();
    }
}

/// Choose how the receiver reads data and start the durable tasks when the backing needs them.
fn data_source(
    backing: Backing,
    queue: &Arc<MessageQueue>,
    dedup: &Option<Arc<Deduplicator>>,
    metrics: &Arc<MailboxMetrics>,
) -> (DataSource, Option<DurableState>) {
    let Backing::Durable(backend) = backing else {
        return (DataSource::Queue(Arc::clone(queue)), None);
    };
    let (rx, link) = durable::spawn(durable::Wiring {
        queue: Arc::clone(queue),
        channel: Arc::clone(&backend.channel),
        channel_name: backend.name,
        dedup: dedup.clone(),
        metrics: Arc::clone(metrics),
    });
    let source = DataSource::Pumped {
        rx,
        depth: queue.depth_counter(),
    };
    (
        source,
        Some(DurableState {
            channel: backend.channel,
            link,
            owns_channel: backend.owned,
        }),
    )
}
