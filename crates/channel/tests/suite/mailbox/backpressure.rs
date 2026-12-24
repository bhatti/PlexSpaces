// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Full-queue behavior of every `BackpressureStrategy`, in every ordering, plus concurrency.

use super::common::*;
use plexspaces_channel::mailbox::{BackpressureStrategy, MailboxError, OrderingStrategy};
use std::sync::Arc;
use tokio::sync::Barrier;

const ERROR: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyError;
const DROP_OLDEST: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyDropOldest;
const DROP_NEWEST: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyDropNewest;
const FIFO: OrderingStrategy = OrderingStrategy::OrderingFifo;

#[tokio::test]
async fn error_policy_rejects_with_full_and_keeps_the_queued_messages() {
    let (mailbox, mut rx) = open(config(FIFO, ERROR, 2)).await;
    mailbox.enqueue(msg("first")).await.unwrap();
    mailbox.enqueue(msg("second")).await.unwrap();
    match mailbox.enqueue(msg("third")).await {
        Err(MailboxError::Full {
            depth,
            capacity,
            retry_after_ms,
        }) => {
            assert_eq!((depth, capacity, retry_after_ms), (2, 2, 100));
        }
        other => panic!("expected Full, got {other:?}"),
    }
    assert_eq!(mailbox.size(), 2);
    assert_eq!(mailbox.get_stats().total_dropped, 0);
    assert_eq!(take(&mut rx, 2).await, ["first", "second"]);
}

#[tokio::test]
async fn unspecified_policy_behaves_as_error() {
    let unspecified = BackpressureStrategy::BackpressureStrategyUnspecified;
    let (mailbox, _rx) = open(config(FIFO, unspecified, 1)).await;
    mailbox.enqueue(msg("a")).await.unwrap();
    assert!(matches!(
        mailbox.enqueue(msg("b")).await,
        Err(MailboxError::Full { .. })
    ));
}

#[tokio::test]
async fn drop_newest_discards_the_incoming_message_and_counts_it() {
    let (mailbox, mut rx) = open(config(FIFO, DROP_NEWEST, 2)).await;
    for p in ["first", "second", "third"] {
        mailbox.enqueue(msg(p)).await.unwrap();
    }
    assert_eq!(mailbox.size(), 2);
    let stats = mailbox.get_stats();
    assert_eq!((stats.total_enqueued, stats.total_dropped), (2, 1));
    assert_eq!(take(&mut rx, 2).await, ["first", "second"]);
}

#[tokio::test]
async fn drop_oldest_evicts_the_oldest_queued_message_and_accepts_the_new_one() {
    let (mailbox, mut rx) = open(config(FIFO, DROP_OLDEST, 2)).await;
    for p in ["first", "second", "third"] {
        mailbox.enqueue(msg(p)).await.unwrap();
    }
    assert_eq!(mailbox.size(), 2);
    let stats = mailbox.get_stats();
    assert_eq!((stats.total_enqueued, stats.total_dropped), (3, 1));
    assert_eq!(take(&mut rx, 2).await, ["second", "third"]);
}

#[tokio::test]
async fn drop_oldest_keeps_the_newest_capacity_messages_under_sustained_overflow() {
    let (mailbox, mut rx) = open(config(FIFO, DROP_OLDEST, 5)).await;
    for i in 0..50 {
        mailbox.enqueue(msg(&format!("m{i:02}"))).await.unwrap();
        assert!(mailbox.size() <= 5);
    }
    assert_eq!(take(&mut rx, 5).await, ["m45", "m46", "m47", "m48", "m49"]);
    assert_eq!(mailbox.get_stats().total_dropped, 45);
}

#[tokio::test]
async fn drop_oldest_with_lifo_evicts_the_oldest_not_the_next_to_deliver() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingLifo, DROP_OLDEST, 2)).await;
    for p in ["a", "b", "c"] {
        mailbox.enqueue(msg(p)).await.unwrap();
    }
    assert_eq!(take(&mut rx, 2).await, ["c", "b"]);
}

#[tokio::test]
async fn drop_oldest_with_priority_never_displaces_higher_priority_work() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingPriority, DROP_OLDEST, 2)).await;
    mailbox.enqueue(with_priority("high", 50)).await.unwrap();
    mailbox.enqueue(with_priority("low", 10)).await.unwrap();
    mailbox.enqueue(with_priority("mid", 25)).await.unwrap();
    assert_eq!(take(&mut rx, 2).await, ["high", "mid"]);
}

#[tokio::test]
async fn consuming_a_message_frees_capacity_for_the_next_enqueue() {
    let (mailbox, mut rx) = open(config(FIFO, ERROR, 1)).await;
    mailbox.enqueue(msg("a")).await.unwrap();
    assert!(matches!(
        mailbox.enqueue(msg("b")).await,
        Err(MailboxError::Full { .. })
    ));
    assert_eq!(take(&mut rx, 1).await, ["a"]);
    mailbox.enqueue(msg("b")).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["b"]);
}

#[tokio::test]
async fn control_messages_ignore_a_full_data_queue() {
    let (mailbox, _rx) = open(config(FIFO, ERROR, 1)).await;
    mailbox.enqueue(msg("fills")).await.unwrap();
    for ctrl in ["__DOWN__", "__EXIT__", "__PING__"] {
        mailbox.enqueue(typed("sig", ctrl)).await.unwrap();
    }
    assert_eq!(mailbox.ctrl_size(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_enqueuers_admit_exactly_capacity_messages() {
    const TASKS: usize = 8;
    const PER_TASK: usize = 100;
    const CAPACITY: u32 = 25;
    let (mailbox, _rx) = open(config(FIFO, ERROR, CAPACITY)).await;
    let mailbox = Arc::new(mailbox);
    let start = Arc::new(Barrier::new(TASKS));
    let tasks: Vec<_> = (0..TASKS)
        .map(|_| {
            let (mailbox, start) = (mailbox.clone(), start.clone());
            tokio::spawn(async move {
                start.wait().await;
                let mut accepted = 0;
                for _ in 0..PER_TASK {
                    accepted += usize::from(mailbox.enqueue(msg("x")).await.is_ok());
                }
                accepted
            })
        })
        .collect();
    let mut accepted = 0;
    for task in tasks {
        accepted += task.await.unwrap();
    }
    assert_eq!(accepted, CAPACITY as usize);
    assert_eq!(mailbox.size(), CAPACITY as usize);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_drop_oldest_never_exceeds_capacity_and_accounts_for_every_message() {
    const TASKS: usize = 8;
    const PER_TASK: usize = 100;
    const CAPACITY: u32 = 10;
    let (mailbox, _rx) = open(config(FIFO, DROP_OLDEST, CAPACITY)).await;
    let mailbox = Arc::new(mailbox);
    let start = Arc::new(Barrier::new(TASKS));
    let tasks: Vec<_> = (0..TASKS)
        .map(|_| {
            let (mailbox, start) = (mailbox.clone(), start.clone());
            tokio::spawn(async move {
                start.wait().await;
                for _ in 0..PER_TASK {
                    mailbox.enqueue(msg("x")).await.unwrap();
                    assert!(mailbox.size() <= CAPACITY as usize);
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    let stats = mailbox.get_stats();
    assert_eq!(stats.data_queue_size, CAPACITY as usize);
    assert_eq!(stats.total_enqueued, TASKS * PER_TASK);
    assert_eq!(stats.total_dropped, TASKS * PER_TASK - CAPACITY as usize);
}

const BLOCK: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyBlock;

#[tokio::test]
async fn block_policy_waits_for_space_and_keeps_every_message_in_order() {
    let (mailbox, mut rx) = open(config(FIFO, BLOCK, 1)).await;
    let mailbox = Arc::new(mailbox);
    mailbox.enqueue(msg("first")).await.unwrap();
    let sender = {
        let mailbox = Arc::clone(&mailbox);
        tokio::spawn(async move { mailbox.enqueue(msg("second")).await })
    };
    // Receiving frees the slot; the waiting sender is admitted without any retry by the caller.
    assert_eq!(take(&mut rx, 1).await, ["first"]);
    sender.await.unwrap().unwrap();
    assert_eq!(take(&mut rx, 1).await, ["second"]);
}

#[tokio::test]
async fn block_policy_fails_with_full_after_the_block_timeout() {
    let mut cfg = config(FIFO, BLOCK, 1);
    cfg.block_timeout = Some(prost_types::Duration { seconds: 1, nanos: 0 });
    let (mailbox, _rx) = open(cfg).await;
    mailbox.enqueue(msg("first")).await.unwrap();
    tokio::time::pause();
    let sender = {
        let mailbox = Arc::new(mailbox);
        tokio::spawn(async move { mailbox.enqueue(msg("second")).await })
    };
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    assert!(matches!(
        sender.await.unwrap(),
        Err(MailboxError::Full { .. })
    ));
}

#[tokio::test]
async fn closing_intake_releases_a_blocked_sender() {
    let (mailbox, _rx) = open(config(FIFO, BLOCK, 1)).await;
    let mailbox = Arc::new(mailbox);
    mailbox.enqueue(msg("first")).await.unwrap();
    let sender = {
        let mailbox = Arc::clone(&mailbox);
        tokio::spawn(async move { mailbox.enqueue(msg("second")).await })
    };
    // Retry until the sender is parked: close_intake only wakes registered waiters.
    while !sender.is_finished() {
        mailbox.close_intake();
        tokio::task::yield_now().await;
    }
    assert!(matches!(sender.await.unwrap(), Err(MailboxError::Closed(_))));
}
