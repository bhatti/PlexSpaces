// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Receiver semantics: waiting, timeouts, wake-ups, cancel safety, and closure.

use super::common::*;
use plexspaces_channel::mailbox::{BackpressureStrategy, OrderingStrategy};
use std::time::Duration;
use tokio::time::Instant;
use tokio_test::{assert_pending, assert_ready, task};

#[tokio::test]
async fn enqueue_then_dequeue_round_trips_and_updates_depth() {
    let (mailbox, mut rx) = open_default().await;
    mailbox.enqueue(msg("hello")).await.unwrap();
    assert_eq!(mailbox.size(), 1);
    assert_eq!(rx.dequeue().await.unwrap().payload, b"hello");
    assert_eq!(mailbox.size(), 0);
}

#[tokio::test]
async fn send_is_an_alias_for_enqueue() {
    let (mailbox, mut rx) = open_default().await;
    mailbox.send(msg("via-send")).await.unwrap();
    assert_eq!(rx.dequeue().await.unwrap().payload, b"via-send");
}

#[tokio::test(start_paused = true)]
async fn dequeue_with_timeout_on_an_empty_mailbox_returns_none_after_exactly_the_timeout() {
    let (_mailbox, mut rx) = open_default().await;
    let started = Instant::now();
    assert!(rx
        .dequeue_with_timeout(Some(Duration::from_millis(50)))
        .await
        .is_none());
    assert_eq!(started.elapsed(), Duration::from_millis(50));
}

#[tokio::test(start_paused = true)]
async fn dequeue_with_timeout_returns_a_message_that_arrives_before_the_deadline() {
    let (mailbox, mut rx) = open_default().await;
    let mut pending = task::spawn(rx.dequeue_with_timeout(Some(Duration::from_secs(5))));
    assert_pending!(pending.poll());
    tokio::time::advance(Duration::from_millis(10)).await;
    assert_pending!(pending.poll());
    mailbox.enqueue(msg("in-time")).await.unwrap();
    assert!(pending.is_woken());
    assert_eq!(assert_ready!(pending.poll()).unwrap().payload, b"in-time");
}

#[tokio::test]
async fn a_pending_dequeue_is_woken_by_enqueue() {
    let (mailbox, mut rx) = open_default().await;
    let mut pending = task::spawn(rx.dequeue());
    assert_pending!(pending.poll());
    mailbox.enqueue(msg("wake")).await.unwrap();
    assert!(pending.is_woken());
    assert_eq!(assert_ready!(pending.poll()).unwrap().payload, b"wake");
}

#[tokio::test]
async fn a_cancelled_dequeue_loses_no_message() {
    let (mailbox, mut rx) = open_default().await;
    {
        let mut abandoned = task::spawn(rx.dequeue());
        assert_pending!(abandoned.poll());
    }
    mailbox.enqueue(msg("kept")).await.unwrap();
    assert_eq!(rx.dequeue().await.unwrap().payload, b"kept");
}

#[tokio::test]
async fn dropping_the_mailbox_closes_the_receiver() {
    let (mailbox, mut rx) = open_default().await;
    drop(mailbox);
    assert!(rx.dequeue().await.is_none());
}

#[tokio::test]
async fn enqueue_after_the_receiver_is_dropped_succeeds_without_filling_the_mailbox() {
    let (mailbox, rx) = open(config(
        OrderingStrategy::OrderingFifo,
        BackpressureStrategy::BackpressureStrategyError,
        2,
    ))
    .await;
    mailbox
        .enqueue(msg("queued-before-the-actor-died"))
        .await
        .unwrap();
    drop(rx);
    assert_eq!(mailbox.size(), 0, "messages nobody can read are discarded");
    for i in 0..10 {
        mailbox
            .enqueue(msg(&format!("nobody-listening-{i}")))
            .await
            .unwrap();
    }
    assert_eq!(mailbox.size(), 0);
    assert_eq!(mailbox.get_stats().total_enqueued, 1);
    mailbox.enqueue(typed("signal", "__DOWN__")).await.unwrap();
    assert_eq!(
        mailbox.ctrl_size(),
        0,
        "a signal nobody can read must not stay counted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_producers_and_one_consumer_lose_nothing() {
    const PRODUCERS: usize = 8;
    const PER_PRODUCER: usize = 250;
    let (mailbox, mut rx) = open_default().await;
    let mailbox = std::sync::Arc::new(mailbox);
    for p in 0..PRODUCERS {
        let mailbox = mailbox.clone();
        tokio::spawn(async move {
            for i in 0..PER_PRODUCER {
                mailbox.enqueue(msg(&format!("{p}-{i}"))).await.unwrap();
            }
        });
    }
    let mut seen = std::collections::HashSet::new();
    for _ in 0..PRODUCERS * PER_PRODUCER {
        let m = rx.dequeue().await.unwrap();
        assert!(seen.insert(m.payload), "duplicate delivery");
    }
    assert_eq!(mailbox.size(), 0);
}

#[tokio::test]
async fn try_dequeue_never_waits_and_returns_none_on_an_empty_mailbox() {
    let (_mailbox, mut rx) = open_default().await;
    assert!(rx.try_dequeue().is_none());
}

#[tokio::test]
async fn try_dequeue_takes_control_before_data_and_data_in_order() {
    let (mailbox, mut rx) = open_default().await;
    mailbox.enqueue(typed("d1", "call")).await.unwrap();
    mailbox.enqueue(typed("d2", "call")).await.unwrap();
    mailbox.enqueue(typed("c", "__PING__")).await.unwrap();
    let order: Vec<_> = std::iter::from_fn(|| rx.try_dequeue())
        .map(|m| String::from_utf8(m.payload).unwrap())
        .collect();
    assert_eq!(order, ["c", "d1", "d2"]);
    assert_eq!((mailbox.size(), mailbox.ctrl_size()), (0, 0));
}

#[tokio::test]
async fn try_dequeue_frees_the_slot_a_blocked_sender_waits_for() {
    let (mailbox, mut rx) = open(config(
        OrderingStrategy::OrderingFifo,
        BackpressureStrategy::BackpressureStrategyBlock,
        1,
    ))
    .await;
    mailbox.enqueue(msg("first")).await.unwrap();
    let mut blocked = task::spawn(mailbox.enqueue(msg("second")));
    assert_pending!(blocked.poll());
    assert_eq!(rx.try_dequeue().unwrap().payload, b"first");
    assert!(blocked.is_woken());
    assert_ready!(blocked.poll()).unwrap();
    assert_eq!(rx.try_dequeue().unwrap().payload, b"second");
}
