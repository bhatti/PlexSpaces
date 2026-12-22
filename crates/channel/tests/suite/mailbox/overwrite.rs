// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Last-write-wins (`ConflictResolutionPolicy::Overwrite`) for transient messages.

use super::common::*;
use plexspaces_channel::mailbox::{BackpressureStrategy, OrderingStrategy};

const ERROR: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyError;
const ALL_ORDERINGS: [OrderingStrategy; 4] = [
    OrderingStrategy::OrderingFifo,
    OrderingStrategy::OrderingLifo,
    OrderingStrategy::OrderingPriority,
    OrderingStrategy::OrderingRandom,
];

#[tokio::test]
async fn a_newer_message_replaces_the_queued_one_with_the_same_key_in_every_ordering() {
    for ordering in ALL_ORDERINGS {
        let (mailbox, mut rx) = open(config(ordering.clone(), ERROR, 100)).await;
        mailbox
            .enqueue(overwrite("heartbeat-v1", "hb", None))
            .await
            .unwrap();
        mailbox
            .enqueue(overwrite("heartbeat-v2", "hb", None))
            .await
            .unwrap();
        assert_eq!(mailbox.size(), 1, "{ordering:?}");
        assert_eq!(take(&mut rx, 1).await, ["heartbeat-v2"], "{ordering:?}");
    }
}

#[tokio::test]
async fn overwrite_only_replaces_messages_that_share_its_key() {
    let (mailbox, mut rx) = open_default().await;
    mailbox.enqueue(overwrite("a-v1", "a", None)).await.unwrap();
    mailbox.enqueue(overwrite("b-v1", "b", None)).await.unwrap();
    mailbox.enqueue(msg("plain")).await.unwrap();
    mailbox.enqueue(overwrite("a-v2", "a", None)).await.unwrap();
    assert_eq!(take(&mut rx, 3).await, ["b-v1", "plain", "a-v2"]);
}

#[tokio::test]
async fn a_higher_sequence_number_wins() {
    let (mailbox, mut rx) = open_default().await;
    mailbox
        .enqueue(overwrite("seq-1", "hb", Some(1)))
        .await
        .unwrap();
    mailbox
        .enqueue(overwrite("seq-5", "hb", Some(5)))
        .await
        .unwrap();
    assert_eq!(mailbox.size(), 1);
    assert_eq!(take(&mut rx, 1).await, ["seq-5"]);
}

#[tokio::test]
async fn a_stale_sequence_number_is_discarded() {
    let (mailbox, mut rx) = open_default().await;
    mailbox
        .enqueue(overwrite("seq-10", "hb", Some(10)))
        .await
        .unwrap();
    mailbox
        .enqueue(overwrite("seq-3", "hb", Some(3)))
        .await
        .unwrap();
    assert_eq!(mailbox.size(), 1);
    assert_eq!(take(&mut rx, 1).await, ["seq-10"]);
}

#[tokio::test]
async fn overwrite_into_a_full_mailbox_reuses_its_own_slot() {
    let (mailbox, mut rx) = open(config(OrderingStrategy::OrderingFifo, ERROR, 1)).await;
    mailbox.enqueue(overwrite("v1", "hb", None)).await.unwrap();
    mailbox.enqueue(overwrite("v2", "hb", None)).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["v2"]);
}

#[tokio::test]
async fn messages_without_the_overwrite_policy_keep_every_copy() {
    let (mailbox, mut rx) = open_default().await;
    mailbox.enqueue(keyed("v1", "k")).await.unwrap();
    mailbox.enqueue(keyed("v2", "k")).await.unwrap();
    assert_eq!(take(&mut rx, 2).await, ["v1", "v2"]);
}

#[tokio::test]
async fn overwrite_is_not_counted_as_a_drop() {
    let (mailbox, _rx) = open_default().await;
    mailbox.enqueue(overwrite("v1", "hb", None)).await.unwrap();
    mailbox.enqueue(overwrite("v2", "hb", None)).await.unwrap();
    assert_eq!(mailbox.get_stats().total_dropped, 0);
}

#[tokio::test]
async fn twenty_thousand_rewrites_of_a_hundred_keys_leave_one_message_per_key() {
    const WRITES: usize = 20_000;
    const KEYS: usize = 100;
    for ordering in ALL_ORDERINGS {
        let (mailbox, mut rx) = open(config(ordering.clone(), ERROR, KEYS as u32)).await;
        for i in 0..WRITES {
            mailbox
                .enqueue(overwrite(&format!("v{i}"), &format!("k{}", i % KEYS), None))
                .await
                .unwrap();
        }
        // The mailbox is bounded at KEYS: only per-key replacement can have admitted 20,000 writes.
        assert_eq!(mailbox.size(), KEYS, "{ordering:?}");
        let mut latest = take(&mut rx, KEYS).await;
        latest.sort();
        let mut expected: Vec<String> = (WRITES - KEYS..WRITES).map(|i| format!("v{i}")).collect();
        expected.sort();
        assert_eq!(latest, expected, "{ordering:?}");
    }
}
