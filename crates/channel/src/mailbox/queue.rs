// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The bounded, ordered data queue shared by a mailbox and its consumer.
//!
//! # Why one locked queue
//! Capacity, backpressure, ordering, and last-write-wins replacement are all decisions about the
//! *current contents* of the queue. Making them against a channel that cannot be inspected or
//! edited (a bounded `mpsc`) forces racy check-then-send sequences and makes `DropOldest`
//! impossible. Here every decision and its effect happen inside one short critical section on a
//! `std::sync::Mutex` that is never held across an `.await`, so admission is a single atomic
//! step: concurrent enqueuers can never overshoot the capacity.
//!
//! # Consumers
//! - **In-memory mailboxes**: the actor's receiver pops straight from this queue
//!   ([`MessageQueue::recv`]); no background task and no intermediate channel exist.
//! - **Durable mailboxes**: this queue is the *staging* area. A writer task takes messages
//!   ([`MessageQueue::next_for_persistence`]) and persists them to the channel backend.
//!
//! # Depth
//! `depth` counts messages admitted but not yet consumed by the actor that this process holds in
//! memory: the queue itself plus, for durable mailboxes, the messages in persistence and the pump
//! lane (a persisted backlog waiting in the backend is bounded by the backend, not by capacity).
//! It is incremented only under the queue lock, and decremented under the lock (in-memory
//! consume, eviction, replacement) or by the durable writer/receiver once a message leaves the
//! staging area / reaches the actor, so a racing decrement can only make an admission decision
//! conservative, never over-admit.

use crate::mailbox::backpressure::{verdict, Verdict};
use crate::mailbox::config::MailboxSettings;
use crate::mailbox::error::MailboxError;
use crate::mailbox::ordering::{header_sequence, overwrite_key, OrderedQueue};
use plexspaces_proto::common::v1::Message as ProtoMessage;
use plexspaces_proto::v1::common::BackpressureStrategy;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;

/// What [`MessageQueue::offer`] did with an incoming message.
#[derive(Debug, PartialEq)]
pub(crate) enum Offered {
    /// The message was queued.
    Accepted {
        /// The oldest queued message, evicted to make room (`DropOldest`). Boxed so the common
        /// outcomes stay one word wide instead of carrying a whole message.
        evicted: Option<Box<ProtoMessage>>,
        /// Queued messages removed because this one replaced them (last-write-wins).
        superseded: usize,
    },
    /// The queue was full and the incoming message was discarded (`DropNewest`).
    DroppedIncoming,
    /// A queued message with the same key is at least as new; the incoming one was discarded.
    StaleOverwrite,
    /// The actor's receiver is gone, so nobody can ever consume the message; it was discarded.
    ConsumerGone,
}

/// Admitted-but-unconsumed message count. Every decrement goes through [`Depth::release`], so a
/// sender blocked under `Block` backpressure is woken by whichever path frees the slot (in-memory
/// consume, durable pump, persistence finish, eviction).
pub(crate) struct Depth {
    count: AtomicUsize,
    freed: Notify,
    wake_senders: bool,
}

impl Depth {
    fn new(strategy: &BackpressureStrategy) -> Self {
        Self {
            count: AtomicUsize::new(0),
            freed: Notify::new(),
            wake_senders: *strategy == BackpressureStrategy::BackpressureStrategyBlock,
        }
    }

    pub(crate) fn load(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    pub(crate) fn add(&self, n: usize) {
        self.count.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn release(&self, n: usize) {
        self.count.fetch_sub(n, Ordering::Relaxed);
        if self.wake_senders && n > 0 {
            // Keeps one permit when no sender waits yet, so a sender registering between its
            // offer and its wait does not miss the release.
            self.freed.notify_one();
        }
    }

    /// Wakes every blocked sender so it re-offers and sees a closed or abandoned queue.
    fn wake_all(&self) {
        self.freed.notify_waiters();
    }
}

struct State {
    items: OrderedQueue,
    closed: bool,
    /// The in-memory consumer was dropped; nothing queued or offered can be delivered.
    consumer_gone: bool,
    /// The actor is draining for a graceful stop: what is queued stays deliverable, new data
    /// messages are refused. Checked under the same lock as admission, so a message is either
    /// queued before the drain sees an empty queue or refused, never lost in between.
    intake_closed: bool,
    /// Messages handed to the durable writer whose persistence has not finished.
    persisting: usize,
}

/// Bounded ordered queue with atomic admission. See the module docs.
pub(crate) struct MessageQueue {
    state: Mutex<State>,
    /// Wakes the single consumer (actor receiver or durable writer) when a message arrives.
    available: Notify,
    /// Wakes shutdown waiters when staging and in-flight persistence are both empty.
    drained: Notify,
    depth: Arc<Depth>,
    capacity: usize,
    backpressure: BackpressureStrategy,
    retry_after_ms: u64,
}

impl MessageQueue {
    /// Create an empty queue sized and ordered per `settings`.
    pub(crate) fn new(settings: &MailboxSettings) -> Self {
        Self {
            state: Mutex::new(State {
                items: OrderedQueue::new(settings.ordering.clone()),
                closed: false,
                consumer_gone: false,
                intake_closed: false,
                persisting: 0,
            }),
            available: Notify::new(),
            drained: Notify::new(),
            depth: Arc::new(Depth::new(&settings.backpressure)),
            capacity: settings.capacity,
            backpressure: settings.backpressure.clone(),
            retry_after_ms: settings.retry_after_ms,
        }
    }

    /// Shared depth counter (admitted, not yet consumed by the actor).
    pub(crate) fn depth_counter(&self) -> Arc<Depth> {
        Arc::clone(&self.depth)
    }

    /// Current depth.
    pub(crate) fn depth(&self) -> usize {
        self.depth.load()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // The critical sections only touch plain collections; a poisoned lock holds a
        // consistent queue, so recover rather than cascade the panic.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn space(&self) -> &Notify {
        &self.depth.freed
    }

    pub(crate) fn full_error(&self) -> MailboxError {
        self.full(self.depth())
    }

    fn full(&self, depth: usize) -> MailboxError {
        MailboxError::Full {
            depth,
            capacity: self.capacity,
            retry_after_ms: self.retry_after_ms,
        }
    }

    /// Admit `message` according to capacity, backpressure, and (for an `Overwrite` message)
    /// last-write-wins.
    ///
    /// An overwrite message first replaces the queued message sharing its idempotency key (or is
    /// discarded if the queued one is newer), and the capacity decision then sees the
    /// post-replacement depth. The whole sequence is one critical section.
    pub(crate) fn offer(
        &self,
        message: ProtoMessage,
    ) -> Result<Result<Offered, Box<ProtoMessage>>, MailboxError> {
        let mut state = self.lock();
        if state.consumer_gone {
            return Ok(Ok(Offered::ConsumerGone));
        }
        if state.intake_closed {
            return Err(MailboxError::Closed(Box::new(message)));
        }
        let mut superseded = 0;
        if overwrite_key(&message).is_some() {
            let result = state
                .items
                .supersede(&message.idempotency_key, header_sequence(&message));
            superseded = result.removed;
            self.depth.release(superseded);
            if result.incoming_is_stale {
                return Ok(Ok(Offered::StaleOverwrite));
            }
        }
        let depth = self.depth.load();
        let mut evicted = None;
        match verdict(&self.backpressure, depth, self.capacity) {
            Verdict::Admit => {}
            Verdict::EvictOldest => {
                // Nothing to evict means every admitted message already left the queue for a
                // durable backend; failing the enqueue is safer than silently dropping the
                // incoming message under a policy that promised to drop an older one.
                evicted = Some(Box::new(
                    state.items.evict_oldest().ok_or_else(|| self.full(depth))?,
                ));
                self.depth.release(1);
            }
            Verdict::DropIncoming => return Ok(Ok(Offered::DroppedIncoming)),
            Verdict::Reject => return Err(self.full(depth)),
            Verdict::Wait => return Ok(Err(Box::new(message))),
        }
        state.items.push(message);
        self.depth.add(1);
        drop(state);
        self.available.notify_one();
        Ok(Ok(Offered::Accepted {
            evicted,
            superseded,
        }))
    }

    /// Await the next message for the actor. `None` once the queue is closed and empty.
    ///
    /// Cancel-safe: the message is removed only at the moment of return.
    pub(crate) async fn recv(&self) -> Option<ProtoMessage> {
        loop {
            {
                let mut state = self.lock();
                if let Some(message) = state.items.pop() {
                    self.depth.release(1);
                    return Some(message);
                }
                if state.closed {
                    return None;
                }
            }
            self.available.notified().await;
        }
    }

    /// The next message if one is queued right now; never waits. `None` means empty or closed:
    /// [`MessageQueue::recv`] tells the two apart.
    pub(crate) fn try_recv(&self) -> Option<ProtoMessage> {
        let message = self.lock().items.pop()?;
        self.depth.release(1);
        Some(message)
    }

    /// Await the next staged message for the durable writer. `None` once closed and drained.
    ///
    /// The message counts as in-flight (and keeps its depth slot) until
    /// [`MessageQueue::finish_persistence`].
    pub(crate) async fn next_for_persistence(&self) -> Option<ProtoMessage> {
        loop {
            {
                let mut state = self.lock();
                if let Some(message) = state.items.pop() {
                    state.persisting += 1;
                    return Some(message);
                }
                if state.closed {
                    return None;
                }
            }
            self.available.notified().await;
        }
    }

    /// Mark one message handed out by [`MessageQueue::next_for_persistence`] as persisted or lost,
    /// releasing its depth slot: it now lives in the backend (the pump counts it again when it
    /// places it on the actor's lane) or, if lost, nowhere.
    pub(crate) fn finish_persistence(&self) {
        self.depth.release(1);
        let mut state = self.lock();
        state.persisting -= 1;
        if state.persisting == 0 && state.items.len() == 0 {
            self.drained.notify_waiters();
        }
    }

    /// Wait until nothing is staged and nothing is mid-persistence.
    pub(crate) async fn wait_drained(&self) {
        loop {
            // Created before the check: `notify_waiters` reaches it even if unpolled.
            let notified = self.drained.notified();
            {
                let state = self.lock();
                if state.persisting == 0 && state.items.len() == 0 {
                    return;
                }
            }
            notified.await;
        }
    }

    /// True once [`MessageQueue::close`] ran and the writer has nothing left to persist.
    pub(crate) fn is_closed_and_drained(&self) -> bool {
        let state = self.lock();
        state.closed && state.persisting == 0 && state.items.len() == 0
    }

    /// Record that the in-memory consumer was dropped: discard what is queued and refuse further
    /// messages quietly (the actor is gone, so a full mailbox would only mislead its senders).
    pub(crate) fn abandon(&self) {
        let mut state = self.lock();
        state.consumer_gone = true;
        let discarded = state.items.len();
        while state.items.pop().is_some() {}
        self.depth.release(discarded);
        drop(state);
        // Blocked senders re-offer at once and learn the consumer is gone.
        self.depth.wake_all();
    }

    /// Refuse further data messages (with [`MailboxError::Closed`]); queued ones stay deliverable.
    pub(crate) fn close_intake(&self) {
        self.lock().intake_closed = true;
        self.depth.wake_all();
    }

    /// Whether [`MessageQueue::close_intake`] ran.
    pub(crate) fn is_intake_closed(&self) -> bool {
        self.lock().intake_closed
    }

    /// Mark the sending half gone: pending messages stay deliverable, then `recv` yields `None`.
    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.available.notify_one();
    }
}

#[cfg(test)]
mod tests;
