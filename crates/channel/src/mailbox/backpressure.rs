// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Full-queue policy.
//!
//! Backpressure is a pure decision: given the strategy, the current depth, and the capacity,
//! what should happen to the incoming message? Keeping it free of queue state lets the queue
//! make the decision and apply it under one lock, which is what makes the capacity check
//! race-free. Control messages never reach this module; they bypass backpressure entirely.

use plexspaces_proto::v1::common::BackpressureStrategy;

/// What to do with an incoming data message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// There is room: queue the message.
    Admit,
    /// The queue is full: evict the oldest queued message, then queue the incoming one.
    EvictOldest,
    /// The queue is full: silently discard the incoming message.
    DropIncoming,
    /// The queue is full: fail the enqueue with `MailboxError::Full`.
    Reject,
    /// The queue is full: hand the message back so the sender can wait for space.
    Wait,
}

/// Decide the fate of an incoming message at `depth` against `capacity`.
///
/// `Unspecified` and any unknown strategy reject, matching the proto default (`Error`).
pub(crate) fn verdict(strategy: &BackpressureStrategy, depth: usize, capacity: usize) -> Verdict {
    if depth < capacity {
        return Verdict::Admit;
    }
    match strategy {
        BackpressureStrategy::BackpressureStrategyDropOldest => Verdict::EvictOldest,
        BackpressureStrategy::BackpressureStrategyDropNewest => Verdict::DropIncoming,
        BackpressureStrategy::BackpressureStrategyBlock => Verdict::Wait,
        BackpressureStrategy::BackpressureStrategyError
        | BackpressureStrategy::BackpressureStrategyUnspecified => Verdict::Reject,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [BackpressureStrategy; 5] = [
        BackpressureStrategy::BackpressureStrategyUnspecified,
        BackpressureStrategy::BackpressureStrategyError,
        BackpressureStrategy::BackpressureStrategyDropOldest,
        BackpressureStrategy::BackpressureStrategyDropNewest,
        BackpressureStrategy::BackpressureStrategyBlock,
    ];

    #[test]
    fn below_capacity_always_admits() {
        for strategy in ALL {
            assert_eq!(verdict(&strategy, 0, 2), Verdict::Admit);
            assert_eq!(verdict(&strategy, 1, 2), Verdict::Admit);
        }
    }

    #[test]
    fn at_or_over_capacity_follows_the_strategy() {
        for depth in [2, 3] {
            assert_eq!(
                verdict(&BackpressureStrategy::BackpressureStrategyError, depth, 2),
                Verdict::Reject
            );
            assert_eq!(
                verdict(
                    &BackpressureStrategy::BackpressureStrategyUnspecified,
                    depth,
                    2
                ),
                Verdict::Reject
            );
            assert_eq!(
                verdict(
                    &BackpressureStrategy::BackpressureStrategyDropOldest,
                    depth,
                    2
                ),
                Verdict::EvictOldest
            );
            assert_eq!(
                verdict(
                    &BackpressureStrategy::BackpressureStrategyDropNewest,
                    depth,
                    2
                ),
                Verdict::DropIncoming
            );
        }
    }
}
