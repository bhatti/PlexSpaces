// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Dequeue order for each `OrderingStrategy`, observed through the public mailbox API.

use super::common::*;
use plexspaces_channel::mailbox::{
    priority_to_int, BackpressureStrategy, MessagePriority, OrderingStrategy,
};

const ERROR: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyError;

#[tokio::test]
async fn fifo_delivers_in_arrival_order() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingFifo, ERROR, 100)).await;
    for p in ["first", "second", "third"] {
        mailbox.enqueue(msg(p)).await.unwrap();
    }
    assert_eq!(take(&mut rx, 3).await, ["first", "second", "third"]);
}

#[tokio::test]
async fn lifo_delivers_newest_first() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingLifo, ERROR, 100)).await;
    for p in ["first", "second", "third"] {
        mailbox.enqueue(msg(p)).await.unwrap();
    }
    assert_eq!(take(&mut rx, 3).await, ["third", "second", "first"]);
}

#[tokio::test]
async fn priority_delivers_highest_first_regardless_of_arrival_order() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingPriority, ERROR, 100)).await;
    mailbox
        .enqueue(with_priority("low", priority_to_int(MessagePriority::Low)))
        .await
        .unwrap();
    mailbox
        .enqueue(with_priority(
            "high",
            priority_to_int(MessagePriority::High),
        ))
        .await
        .unwrap();
    mailbox
        .enqueue(with_priority(
            "normal",
            priority_to_int(MessagePriority::Normal),
        ))
        .await
        .unwrap();
    mailbox
        .enqueue(with_priority(
            "signal",
            priority_to_int(MessagePriority::Highest),
        ))
        .await
        .unwrap();
    assert_eq!(take(&mut rx, 4).await, ["signal", "high", "normal", "low"]);
}

#[tokio::test]
async fn priority_keeps_arrival_order_among_equal_priorities() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingPriority, ERROR, 100)).await;
    for i in 0..20 {
        mailbox
            .enqueue(with_priority(&format!("m{i:02}"), 25))
            .await
            .unwrap();
    }
    let expected: Vec<String> = (0..20).map(|i| format!("m{i:02}")).collect();
    assert_eq!(take(&mut rx, 20).await, expected);
}

#[tokio::test]
async fn priority_applies_to_messages_that_arrive_while_others_are_queued() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingPriority, ERROR, 100)).await;
    mailbox.enqueue(with_priority("old-low", 10)).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["old-low"]);
    mailbox.enqueue(with_priority("low", 10)).await.unwrap();
    mailbox.enqueue(with_priority("top", 100)).await.unwrap();
    assert_eq!(take(&mut rx, 2).await, ["top", "low"]);
}

#[tokio::test]
async fn random_ordering_delivers_every_message_exactly_once() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingRandom, ERROR, 100)).await;
    for i in 0..30 {
        mailbox.enqueue(msg(&format!("msg-{i}"))).await.unwrap();
    }
    assert_eq!(mailbox.size(), 30);
    let mut got = take(&mut rx, 30).await;
    got.sort();
    let mut expected: Vec<String> = (0..30).map(|i| format!("msg-{i}")).collect();
    expected.sort();
    assert_eq!(got, expected);
    assert_eq!(mailbox.size(), 0);
}

#[tokio::test]
async fn unspecified_ordering_behaves_as_fifo() {
    let (mailbox, mut rx) = open(config(
        OrderingStrategy::OrderingStrategyUnspecified,
        ERROR,
        100,
    ))
    .await;
    mailbox.enqueue(msg("a")).await.unwrap();
    mailbox.enqueue(msg("b")).await.unwrap();
    assert_eq!(take(&mut rx, 2).await, ["a", "b"]);
}
