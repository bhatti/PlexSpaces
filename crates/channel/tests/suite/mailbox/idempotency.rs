// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Exactly-once admission through an `IdempotencyStore`.

use super::common::*;
use plexspaces_channel::mailbox::{
    idempotency_store_key, mailbox_config_default, BackpressureStrategy, InMemoryIdempotencyStore,
    Mailbox, MailboxError, OrderingStrategy,
};
use plexspaces_service_traits::{IdempotencyClaim, IdempotencyStore};
use std::sync::Arc;
use std::time::Duration;

fn store(capacity: usize, ttl: Duration) -> Arc<dyn IdempotencyStore> {
    Arc::new(InMemoryIdempotencyStore::new(capacity, ttl))
}

async fn with_store(
    store: Arc<dyn IdempotencyStore>,
    tenant: &str,
) -> (Mailbox, plexspaces_channel::mailbox::MailboxReceiver) {
    with_store_as(store, tenant, &format!("m-{}", ulid::Ulid::new())).await
}

async fn with_store_as(
    store: Arc<dyn IdempotencyStore>,
    tenant: &str,
    mailbox_id: &str,
) -> (Mailbox, plexspaces_channel::mailbox::MailboxReceiver) {
    Mailbox::new(
        mailbox_config_default(),
        mailbox_id.to_string(),
        tenant.into(),
        "ns".into(),
        Some(store),
        None,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_repeated_idempotency_key_is_delivered_once() {
    let (mailbox, mut rx) = with_store(store(100, Duration::from_secs(60)), "t").await;
    mailbox.enqueue(keyed("first", "k")).await.unwrap();
    mailbox.enqueue(keyed("second", "k")).await.unwrap();
    assert_eq!(mailbox.size(), 1);
    assert_eq!(take(&mut rx, 1).await, ["first"]);
    // A duplicate after the original was consumed is still a duplicate.
    mailbox.enqueue(keyed("third", "k")).await.unwrap();
    assert_eq!(mailbox.size(), 0);
}

#[tokio::test]
async fn different_keys_and_keyless_messages_are_never_deduplicated() {
    let (mailbox, mut rx) = with_store(store(100, Duration::from_secs(60)), "t").await;
    mailbox.enqueue(keyed("a", "k1")).await.unwrap();
    mailbox.enqueue(keyed("b", "k2")).await.unwrap();
    mailbox.enqueue(msg("c")).await.unwrap();
    mailbox.enqueue(msg("d")).await.unwrap();
    assert_eq!(take(&mut rx, 4).await, ["a", "b", "c", "d"]);
}

#[tokio::test]
async fn without_a_store_keys_are_not_deduplicated() {
    let (mailbox, mut rx) = open_default().await;
    mailbox.enqueue(keyed("a", "k")).await.unwrap();
    mailbox.enqueue(keyed("b", "k")).await.unwrap();
    assert_eq!(take(&mut rx, 2).await, ["a", "b"]);
}

#[tokio::test]
async fn one_key_sent_to_two_actors_is_delivered_to_both_but_not_across_tenants_or_twice_to_one() {
    let shared = store(100, Duration::from_secs(60));
    let (a, mut rx_a) = with_store_as(shared.clone(), "tenant-a", "actor-a").await;
    let (a2, mut rx_a2) = with_store_as(shared.clone(), "tenant-a", "actor-a2").await;
    let (b, mut rx_b) = with_store_as(shared.clone(), "tenant-b", "actor-a").await;
    // The same actor id after a restart shares its predecessor's keys.
    let (a_again, _rx_a_again) = with_store_as(shared, "tenant-a", "actor-a").await;

    a.enqueue(keyed("from-a", "k")).await.unwrap();
    a2.enqueue(keyed("to-a2", "k")).await.unwrap();
    b.enqueue(keyed("from-b", "k")).await.unwrap();
    a_again.enqueue(keyed("retry-to-a", "k")).await.unwrap();

    assert_eq!(take(&mut rx_a, 1).await, ["from-a"]);
    assert_eq!(
        take(&mut rx_a2, 1).await,
        ["to-a2"],
        "another actor's copy of the key is not a duplicate"
    );
    assert_eq!(
        take(&mut rx_b, 1).await,
        ["from-b"],
        "another tenant's neither"
    );
    assert_eq!(
        a_again.size(),
        0,
        "the same actor still sees its own key as a duplicate"
    );
}

#[tokio::test]
async fn an_evicted_key_can_be_delivered_again() {
    let (mailbox, mut rx) = with_store(store(2, Duration::from_secs(60)), "t").await;
    for (payload, key) in [("one", "k1"), ("two", "k2"), ("three", "k3")] {
        mailbox.enqueue(keyed(payload, key)).await.unwrap();
        assert_eq!(take(&mut rx, 1).await, [payload]);
    }
    mailbox.enqueue(keyed("one-again", "k1")).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["one-again"]);
}

#[tokio::test(start_paused = true)]
async fn a_key_can_be_delivered_again_after_its_ttl() {
    let (mailbox, mut rx) = with_store(store(100, Duration::from_millis(100)), "t").await;
    mailbox.enqueue(keyed("first", "k")).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["first"]);
    tokio::time::advance(Duration::from_millis(200)).await;
    mailbox.enqueue(keyed("second", "k")).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["second"]);
}

#[tokio::test]
async fn a_rejected_message_can_be_retried_with_the_same_key() {
    // Capacity 1: the second message is refused with Full. Its idempotency key must NOT stay
    // recorded, or the client's retry would be mistaken for a duplicate and silently lost.
    let cfg = config(
        OrderingStrategy::OrderingFifo,
        BackpressureStrategy::BackpressureStrategyError,
        1,
    );
    let (mailbox, mut rx) = Mailbox::new(
        cfg,
        "m-retry".into(),
        "t".into(),
        "ns".into(),
        Some(store(100, Duration::from_secs(60))),
        None,
    )
    .await
    .unwrap();

    mailbox.enqueue(keyed("a", "ka")).await.unwrap();
    assert!(matches!(
        mailbox.enqueue(keyed("b", "kb")).await,
        Err(MailboxError::Full { .. })
    ));
    assert_eq!(take(&mut rx, 1).await, ["a"]);

    mailbox.enqueue(keyed("b-retry", "kb")).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["b-retry"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicates_of_one_key_deliver_exactly_once() {
    const SENDERS: usize = 16;
    let (mailbox, mut rx) = with_store(store(100, Duration::from_secs(60)), "t").await;
    let mailbox = Arc::new(mailbox);
    let tasks: Vec<_> = (0..SENDERS)
        .map(|i| {
            let mailbox = mailbox.clone();
            tokio::spawn(async move { mailbox.enqueue(keyed(&format!("dup-{i}"), "same")).await })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert_eq!(mailbox.size(), 1);
    assert!(rx.dequeue().await.is_some());
    assert_eq!(mailbox.size(), 0);
}

const DROP_NEWEST: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyDropNewest;
const DROP_OLDEST: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyDropOldest;

async fn bounded(
    capacity: u32,
    backpressure: BackpressureStrategy,
    store: Arc<dyn IdempotencyStore>,
) -> (Mailbox, plexspaces_channel::mailbox::MailboxReceiver) {
    let cfg = config(OrderingStrategy::OrderingFifo, backpressure, capacity);
    Mailbox::new(
        cfg,
        "m-bounded".into(),
        "t".into(),
        "ns".into(),
        Some(store),
        None,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn the_key_completes_when_the_actor_acks_not_when_the_message_is_queued() {
    let shared = store(100, Duration::from_secs(60));
    let (mailbox, mut rx) = with_store_as(shared.clone(), "t", "actor-x").await;
    let stored = idempotency_store_key("actor-x", "k");
    mailbox.enqueue(keyed("job", "k")).await.unwrap();
    assert!(matches!(
        shared.claim("t", "ns", &stored).await.unwrap(),
        IdempotencyClaim::InFlight
    ));

    let delivered = rx.dequeue().await.unwrap();
    assert!(matches!(
        shared.claim("t", "ns", &stored).await.unwrap(),
        IdempotencyClaim::InFlight
    ));
    mailbox.ack_message(&delivered).await.unwrap();
    assert!(matches!(
        shared.claim("t", "ns", &stored).await.unwrap(),
        IdempotencyClaim::Completed(None)
    ));
}

#[tokio::test]
async fn a_failed_in_memory_message_releases_its_key_so_the_client_can_retry() {
    let (mailbox, mut rx) = with_store(store(100, Duration::from_secs(60)), "t").await;
    mailbox.enqueue(keyed("attempt-1", "k")).await.unwrap();
    let failed = rx.dequeue().await.unwrap();
    mailbox.nack_message(&failed, Some("boom")).await.unwrap();

    mailbox.enqueue(keyed("attempt-2", "k")).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["attempt-2"]);
}

#[tokio::test]
async fn a_message_discarded_by_drop_newest_releases_its_key() {
    let (mailbox, mut rx) = bounded(1, DROP_NEWEST, store(100, Duration::from_secs(60))).await;
    mailbox.enqueue(keyed("a", "ka")).await.unwrap();
    mailbox.enqueue(keyed("b", "kb")).await.unwrap(); // discarded: the queue is full
    assert_eq!(take(&mut rx, 1).await, ["a"]);

    mailbox.enqueue(keyed("b-retry", "kb")).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["b-retry"]);
}

#[tokio::test]
async fn a_message_evicted_by_drop_oldest_releases_its_key() {
    let (mailbox, mut rx) = bounded(1, DROP_OLDEST, store(100, Duration::from_secs(60))).await;
    mailbox.enqueue(keyed("a", "ka")).await.unwrap();
    mailbox.enqueue(keyed("b", "kb")).await.unwrap(); // evicts a
    mailbox.enqueue(keyed("a-retry", "ka")).await.unwrap(); // accepted, evicts b
    assert_eq!(take(&mut rx, 1).await, ["a-retry"]);
}

#[tokio::test]
async fn last_write_wins_messages_ignore_the_store() {
    let (mailbox, mut rx) = with_store(store(100, Duration::from_secs(60)), "t").await;
    mailbox
        .enqueue(overwrite("v1", "slot", None))
        .await
        .unwrap();
    mailbox
        .enqueue(overwrite("v2", "slot", None))
        .await
        .unwrap();
    assert_eq!(take(&mut rx, 1).await, ["v2"]);
    mailbox
        .enqueue(overwrite("v3", "slot", None))
        .await
        .unwrap();
    assert_eq!(take(&mut rx, 1).await, ["v3"]);
}

#[tokio::test]
async fn a_cancelled_blocked_enqueue_gives_its_key_back() {
    let cfg = config(
        OrderingStrategy::OrderingFifo,
        BackpressureStrategy::BackpressureStrategyBlock,
        1,
    );
    let (mailbox, mut rx) = Mailbox::new(
        cfg,
        "m-cancel".into(),
        "t".into(),
        "ns".into(),
        Some(store(100, Duration::from_secs(60))),
        None,
    )
    .await
    .unwrap();
    mailbox.enqueue(msg("first")).await.unwrap();
    // The keyed enqueue claims its key, parks for room, and is dropped at the first yield.
    tokio::select! {
        biased;
        _ = mailbox.enqueue(keyed("cancelled", "k")) => unreachable!("the queue is full"),
        () = tokio::task::yield_now() => {}
    }
    // Lets the guard's release run on this single-threaded runtime.
    tokio::task::yield_now().await;
    assert_eq!(take(&mut rx, 1).await, ["first"]);

    mailbox.enqueue(keyed("retry", "k")).await.unwrap();

    assert_eq!(take(&mut rx, 1).await, ["retry"], "the retry is not a duplicate");
}
