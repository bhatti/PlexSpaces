// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Dequeue ordering policies, the priority scale, and last-write-wins replacement.
//!
//! [`OrderedQueue`] is the storage behind a mailbox queue. Ordering is decided when a message is
//! *taken*, not when it is inserted, so every operation is O(1) or O(log n):
//!
//! | Strategy | Storage | take |
//! |----------|---------|------|
//! | FIFO     | `BTreeMap<arrival, msg>` | first |
//! | LIFO     | `BTreeMap<arrival, msg>` | last |
//! | Random   | `Vec` | uniformly random element (`swap_remove`, O(1)) |
//! | Priority | `BTreeMap<(Reverse(priority), arrival), msg>` | highest priority, oldest first |
//!
//! Priority ties are broken by arrival sequence, so equal-priority messages stay FIFO (a binary
//! heap would not guarantee that).
//!
//! # Last-write-wins without scanning
//! A message with the `Overwrite` conflict policy replaces any queued message carrying the same
//! idempotency key. The queue keeps `overwrite_slots`, a map from each queued overwrite key to
//! the slot (arrival number, priority position, or vector index) holding it, maintained on every
//! insert and removal. Replacement is a hash lookup plus one removal - O(log n), never a scan -
//! so a producer that rewrites the same few keys at a high rate stays cheap however deep the
//! queue is. At most one queued message exists per overwrite key, which is what makes the map
//! sufficient.

use plexspaces_proto::common::v1::Message as ProtoMessage;
use plexspaces_proto::mailbox::v1::{MessagePriority, OrderingStrategy};
use plexspaces_proto::v1::common::ConflictResolutionPolicy;
use rand::Rng;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

/// Header carrying a producer-assigned version for last-write-wins messages.
pub(crate) const SEQUENCE_HEADER: &str = "sequence_number";

/// Sequence assumed for a queued message that carries no `sequence_number` header.
const NO_SEQUENCE: i64 = i64::MIN;

/// Maps a `MessagePriority` to the i32 stored in `Message.priority`.
///
/// Scale: Lowest=0, Low=10, Normal=25, High=50, System=75, Highest=100. Unspecified is Normal.
pub fn priority_to_int(priority: MessagePriority) -> i32 {
    match priority {
        MessagePriority::Lowest => 0,
        MessagePriority::Low => 10,
        MessagePriority::MessagePriorityUnspecified | MessagePriority::Normal => 25,
        MessagePriority::High => 50,
        MessagePriority::System => 75,
        MessagePriority::Highest => 100,
    }
}

/// Maps a stored priority integer back to the `MessagePriority` whose range contains it.
pub fn priority_from_int(value: i32) -> MessagePriority {
    match value {
        v if v >= 100 => MessagePriority::Highest,
        v if v >= 75 => MessagePriority::System,
        v if v >= 50 => MessagePriority::High,
        v if v >= 25 => MessagePriority::Normal,
        v if v >= 10 => MessagePriority::Low,
        _ => MessagePriority::Lowest,
    }
}

/// Where a queued message lives, so it can be found without scanning.
#[derive(Debug, Clone, Copy)]
enum Slot {
    /// Key in the arrival-ordered map.
    Arrival(u64),
    /// Key in the priority-ordered map.
    Priority(Reverse<i32>, u64),
    /// Index in the random-access vector.
    Index(usize),
}

#[derive(Debug)]
enum Layout {
    Arrival {
        items: BTreeMap<u64, ProtoMessage>,
        newest_first: bool,
    },
    Random {
        items: Vec<ProtoMessage>,
    },
    ByPriority {
        items: BTreeMap<(Reverse<i32>, u64), ProtoMessage>,
    },
}

/// Outcome of [`OrderedQueue::supersede`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Superseded {
    /// Queued messages removed because the incoming message replaces them (0 or 1).
    pub removed: usize,
    /// True when the queued message with the same key is at least as new as the incoming one, so
    /// the incoming message must be discarded.
    pub incoming_is_stale: bool,
}

/// Ordered storage for queued data messages.
#[derive(Debug)]
pub(crate) struct OrderedQueue {
    layout: Layout,
    next_arrival: u64,
    /// Slot of the queued message for each overwrite key.
    overwrite_slots: HashMap<String, Slot>,
}

/// The key a message replaces others by: set only for the `Overwrite` policy with a key.
pub(crate) fn overwrite_key(message: &ProtoMessage) -> Option<&str> {
    (message.conflict_resolution
        == ConflictResolutionPolicy::ConflictResolutionPolicyOverwrite as i32
        && !message.idempotency_key.is_empty())
    .then_some(message.idempotency_key.as_str())
}

impl OrderedQueue {
    /// Create an empty queue for `strategy` (`Unspecified` behaves as FIFO).
    pub(crate) fn new(strategy: OrderingStrategy) -> Self {
        let arrival = |newest_first| Layout::Arrival {
            items: BTreeMap::new(),
            newest_first,
        };
        let layout = match strategy {
            OrderingStrategy::OrderingPriority => Layout::ByPriority {
                items: BTreeMap::new(),
            },
            OrderingStrategy::OrderingLifo => arrival(true),
            OrderingStrategy::OrderingRandom => Layout::Random { items: Vec::new() },
            OrderingStrategy::OrderingFifo | OrderingStrategy::OrderingStrategyUnspecified => {
                arrival(false)
            }
        };
        Self {
            layout,
            next_arrival: 0,
            overwrite_slots: HashMap::new(),
        }
    }

    /// Number of queued messages.
    pub(crate) fn len(&self) -> usize {
        match &self.layout {
            Layout::Arrival { items, .. } => items.len(),
            Layout::Random { items } => items.len(),
            Layout::ByPriority { items } => items.len(),
        }
    }

    /// Insert a message.
    pub(crate) fn push(&mut self, message: ProtoMessage) {
        let arrival = self.next_arrival;
        self.next_arrival += 1;
        let key = overwrite_key(&message).map(str::to_owned);
        let slot = match &mut self.layout {
            Layout::Arrival { items, .. } => {
                items.insert(arrival, message);
                Slot::Arrival(arrival)
            }
            Layout::Random { items } => {
                items.push(message);
                Slot::Index(items.len() - 1)
            }
            Layout::ByPriority { items } => {
                let priority = Reverse(message.priority);
                items.insert((priority, arrival), message);
                Slot::Priority(priority, arrival)
            }
        };
        if let Some(key) = key {
            self.overwrite_slots.insert(key, slot);
        }
    }

    /// Remove and return the next message according to the ordering strategy.
    pub(crate) fn pop(&mut self) -> Option<ProtoMessage> {
        let message = match &mut self.layout {
            Layout::Arrival {
                items,
                newest_first: false,
            } => items.pop_first().map(|(_, m)| m),
            Layout::Arrival {
                items,
                newest_first: true,
            } => items.pop_last().map(|(_, m)| m),
            Layout::ByPriority { items } => items.pop_first().map(|(_, m)| m),
            Layout::Random { items } => {
                if items.is_empty() {
                    return None;
                }
                let index = rand::thread_rng().gen_range(0..items.len());
                Some(self.take_index(index))
            }
        }?;
        self.forget(&message);
        Some(message)
    }

    /// Remove the message `DropOldest` backpressure sacrifices.
    ///
    /// Linear queues give up their oldest arrival. A priority queue gives up the oldest message of
    /// its *lowest* priority class, so high-priority work is never displaced by low-priority
    /// traffic.
    pub(crate) fn evict_oldest(&mut self) -> Option<ProtoMessage> {
        let message = match &mut self.layout {
            Layout::Arrival { items, .. } => items.pop_first().map(|(_, m)| m),
            Layout::Random { items } if items.is_empty() => None,
            Layout::Random { .. } => Some(self.take_index(0)),
            Layout::ByPriority { items } => {
                let (&(lowest, _), _) = items.last_key_value()?;
                let key = *items.range((lowest, 0)..).next()?.0;
                items.remove(&key)
            }
        }?;
        self.forget(&message);
        Some(message)
    }

    /// Apply last-write-wins for `key`: drop the queued message the incoming one replaces.
    ///
    /// Without an incoming sequence the replacement is unconditional. With one, the queued message
    /// survives (and the incoming one is stale) when its own sequence is greater or equal.
    /// O(log n): the key index locates the queued message directly.
    pub(crate) fn supersede(&mut self, key: &str, incoming_seq: Option<i64>) -> Superseded {
        let Some(slot) = self.overwrite_slots.get(key).copied() else {
            return Superseded {
                removed: 0,
                incoming_is_stale: false,
            };
        };
        let queued_seq = self.get(slot).map_or(NO_SEQUENCE, sequence_of);
        if incoming_seq.is_some_and(|incoming| queued_seq >= incoming) {
            return Superseded {
                removed: 0,
                incoming_is_stale: true,
            };
        }
        let removed = self.remove_slot(slot);
        self.forget(&removed);
        Superseded {
            removed: 1,
            incoming_is_stale: false,
        }
    }

    fn get(&self, slot: Slot) -> Option<&ProtoMessage> {
        match (&self.layout, slot) {
            (Layout::Arrival { items, .. }, Slot::Arrival(arrival)) => items.get(&arrival),
            (Layout::ByPriority { items }, Slot::Priority(priority, arrival)) => {
                items.get(&(priority, arrival))
            }
            (Layout::Random { items }, Slot::Index(index)) => items.get(index),
            _ => None,
        }
    }

    fn remove_slot(&mut self, slot: Slot) -> ProtoMessage {
        match (&mut self.layout, slot) {
            (Layout::Arrival { items, .. }, Slot::Arrival(arrival)) => items.remove(&arrival),
            (Layout::ByPriority { items }, Slot::Priority(priority, arrival)) => {
                items.remove(&(priority, arrival))
            }
            (Layout::Random { .. }, Slot::Index(index)) => Some(self.take_index(index)),
            _ => None,
        }
        .expect("overwrite slot index always points at a queued message")
    }

    /// `swap_remove` from the random layout, re-pointing the index of the message that moved.
    fn take_index(&mut self, index: usize) -> ProtoMessage {
        let Layout::Random { items } = &mut self.layout else {
            unreachable!("take_index is only called on the random layout");
        };
        let removed = items.swap_remove(index);
        if let Some(moved) = items.get(index).and_then(overwrite_key) {
            self.overwrite_slots
                .insert(moved.to_owned(), Slot::Index(index));
        }
        removed
    }

    /// Drop the index entry of a message that just left the queue.
    fn forget(&mut self, message: &ProtoMessage) {
        if let Some(key) = overwrite_key(message) {
            self.overwrite_slots.remove(key);
        }
    }

    /// Number of indexed overwrite keys; equals the queued overwrite messages.
    #[cfg(test)]
    pub(crate) fn indexed_keys(&self) -> usize {
        self.overwrite_slots.len()
    }

    /// Check that every index entry points at a queued message carrying its key.
    #[cfg(test)]
    pub(crate) fn assert_index_consistent(&self) {
        for (key, slot) in &self.overwrite_slots {
            let queued = self
                .get(*slot)
                .expect("index entry points at a queued message");
            assert_eq!(overwrite_key(queued), Some(key.as_str()));
        }
    }
}

/// Sequence number carried in the message headers, if any.
pub(crate) fn header_sequence(message: &ProtoMessage) -> Option<i64> {
    message
        .headers
        .get(SEQUENCE_HEADER)
        .and_then(|s| s.parse().ok())
}

fn sequence_of(message: &ProtoMessage) -> i64 {
    header_sequence(message).unwrap_or(NO_SEQUENCE)
}

#[cfg(test)]
mod tests;
