// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

use super::*;
use crate::mailbox::config::mailbox_config_default;
use plexspaces_proto::mailbox::v1::OrderingStrategy;
use plexspaces_proto::v1::common::ConflictResolutionPolicy;

/// `offer` outside `Block` backpressure never hands the message back.
fn offered(q: &MessageQueue, m: ProtoMessage) -> Result<Offered, MailboxError> {
    q.offer(m).map(|r| r.expect("only Block hands a message back"))
}

fn queue(
    capacity: u32,
    backpressure: BackpressureStrategy,
    ordering: OrderingStrategy,
) -> MessageQueue {
    let mut config = mailbox_config_default();
    config.capacity = capacity;
    config.backpressure_strategy = backpressure as i32;
    config.ordering_strategy = ordering as i32;
    MessageQueue::new(&MailboxSettings::resolve(&config).unwrap())
}

fn fifo(capacity: u32, backpressure: BackpressureStrategy) -> MessageQueue {
    queue(capacity, backpressure, OrderingStrategy::OrderingFifo)
}

fn msg(payload: &str) -> ProtoMessage {
    ProtoMessage {
        payload: payload.as_bytes().to_vec(),
        ..Default::default()
    }
}

fn overwrite_msg(payload: &str, key: &str, seq: Option<i64>) -> ProtoMessage {
    let mut m = msg(payload);
    m.idempotency_key = key.to_string();
    m.conflict_resolution = ConflictResolutionPolicy::ConflictResolutionPolicyOverwrite as i32;
    if let Some(seq) = seq {
        m.headers
            .insert("sequence_number".to_string(), seq.to_string());
    }
    m
}

/// Take the next message for the actor without waiting, updating depth like `recv` does.
fn try_pop_consume(q: &MessageQueue) -> Option<ProtoMessage> {
    let message = q.lock().items.pop()?;
    q.depth.release(1);
    Some(message)
}

fn drain(q: &MessageQueue) -> Vec<String> {
    std::iter::from_fn(|| try_pop_consume(q))
        .map(|m| String::from_utf8(m.payload).unwrap())
        .collect()
}

const ERROR: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyError;
const DROP_OLDEST: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyDropOldest;
const DROP_NEWEST: BackpressureStrategy = BackpressureStrategy::BackpressureStrategyDropNewest;

#[test]
fn accepted_messages_are_counted_and_consumed_in_order() {
    let q = fifo(10, ERROR);
    for p in ["a", "b", "c"] {
        assert_eq!(
            offered(&q, msg(p)).unwrap(),
            Offered::Accepted {
                evicted: None,
                superseded: 0
            }
        );
    }
    assert_eq!(q.depth(), 3);
    assert_eq!(drain(&q), ["a", "b", "c"]);
    assert_eq!(q.depth(), 0);
}

#[test]
fn error_policy_rejects_at_capacity_with_depth_capacity_and_retry_hint() {
    let q = fifo(2, ERROR);
    offered(&q, msg("a")).unwrap();
    offered(&q, msg("b")).unwrap();
    match offered(&q, msg("c")) {
        Err(MailboxError::Full {
            depth,
            capacity,
            retry_after_ms,
        }) => {
            assert_eq!((depth, capacity, retry_after_ms), (2, 2, 100));
        }
        other => panic!("expected Full, got {other:?}"),
    }
    assert_eq!(drain(&q), ["a", "b"]);
}

#[test]
fn drop_newest_keeps_the_queued_messages_and_discards_the_incoming_one() {
    let q = fifo(2, DROP_NEWEST);
    offered(&q, msg("a")).unwrap();
    offered(&q, msg("b")).unwrap();
    assert_eq!(offered(&q, msg("c")).unwrap(), Offered::DroppedIncoming);
    assert_eq!(q.depth(), 2);
    assert_eq!(drain(&q), ["a", "b"]);
}

#[test]
fn drop_oldest_evicts_the_oldest_queued_message_and_accepts_the_incoming_one() {
    let q = fifo(2, DROP_OLDEST);
    offered(&q, msg("a")).unwrap();
    offered(&q, msg("b")).unwrap();
    assert_eq!(
        offered(&q, msg("c")).unwrap(),
        Offered::Accepted {
            evicted: Some(Box::new(msg("a"))),
            superseded: 0
        }
    );
    assert_eq!(q.depth(), 2);
    assert_eq!(drain(&q), ["b", "c"]);
}

#[test]
fn drop_oldest_keeps_depth_exact_across_many_overflows() {
    let q = fifo(3, DROP_OLDEST);
    for i in 0..20 {
        offered(&q, msg(&format!("m{i}"))).unwrap();
        assert!(q.depth() <= 3);
    }
    assert_eq!(drain(&q), ["m17", "m18", "m19"]);
    assert_eq!(q.depth(), 0);
}

#[test]
fn drop_oldest_on_a_priority_queue_sacrifices_the_lowest_priority() {
    let q = queue(2, DROP_OLDEST, OrderingStrategy::OrderingPriority);
    let mut high = msg("high");
    high.priority = 50;
    let mut low = msg("low");
    low.priority = 10;
    let mut mid = msg("mid");
    mid.priority = 25;
    offered(&q, high).unwrap();
    offered(&q, low).unwrap();
    offered(&q, mid).unwrap();
    assert_eq!(drain(&q), ["high", "mid"]);
}

#[test]
fn overwrite_replaces_the_queued_message_with_the_same_key() {
    let q = fifo(10, ERROR);
    offered(&q, overwrite_msg("v1", "hb", None)).unwrap();
    let outcome = offered(&q, overwrite_msg("v2", "hb", None)).unwrap();
    assert_eq!(
        outcome,
        Offered::Accepted {
            evicted: None,
            superseded: 1
        }
    );
    assert_eq!(q.depth(), 1);
    assert_eq!(drain(&q), ["v2"]);
}

#[test]
fn overwrite_with_a_stale_sequence_is_discarded() {
    let q = fifo(10, ERROR);
    offered(&q, overwrite_msg("v10", "hb", Some(10))).unwrap();
    assert_eq!(
        offered(&q, overwrite_msg("v3", "hb", Some(3))).unwrap(),
        Offered::StaleOverwrite
    );
    assert_eq!(drain(&q), ["v10"]);
}

#[test]
fn overwrite_with_a_newer_sequence_replaces() {
    let q = fifo(10, ERROR);
    offered(&q, overwrite_msg("v1", "hb", Some(1))).unwrap();
    offered(&q, overwrite_msg("v5", "hb", Some(5))).unwrap();
    assert_eq!(drain(&q), ["v5"]);
}

#[test]
fn overwrite_into_a_full_queue_succeeds_because_it_frees_its_own_slot() {
    let q = fifo(1, ERROR);
    offered(&q, overwrite_msg("v1", "hb", None)).unwrap();
    assert!(offered(&q, overwrite_msg("v2", "hb", None)).is_ok());
    assert_eq!(drain(&q), ["v2"]);
}

#[test]
fn overwrite_leaves_other_keys_alone() {
    let q = fifo(10, ERROR);
    offered(&q, overwrite_msg("a", "k1", None)).unwrap();
    offered(&q, overwrite_msg("b", "k2", None)).unwrap();
    offered(&q, overwrite_msg("a2", "k1", None)).unwrap();
    assert_eq!(drain(&q), ["b", "a2"]);
}

#[test]
fn concurrent_enqueuers_never_exceed_capacity_under_error_policy() {
    const THREADS: usize = 8;
    const PER_THREAD: usize = 200;
    const CAPACITY: u32 = 37;
    let q = Arc::new(fifo(CAPACITY, ERROR));
    let accepted: usize = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let q = Arc::clone(&q);
                scope.spawn(move || {
                    (0..PER_THREAD)
                        .filter(|_| offered(&q, msg("x")).is_ok())
                        .count()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).sum()
    });
    assert_eq!(
        accepted, CAPACITY as usize,
        "exactly capacity admissions, no overshoot"
    );
    assert_eq!(q.depth(), CAPACITY as usize);
}

#[test]
fn concurrent_enqueuers_keep_depth_at_capacity_under_drop_oldest() {
    const THREADS: usize = 8;
    const PER_THREAD: usize = 200;
    const CAPACITY: u32 = 16;
    let q = Arc::new(fifo(CAPACITY, DROP_OLDEST));
    let evictions: usize = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let q = Arc::clone(&q);
                scope.spawn(move || {
                    (0..PER_THREAD)
                        .filter(|_| {
                            let outcome = offered(&q, msg("x")).unwrap();
                            assert!(q.depth() <= CAPACITY as usize);
                            matches!(
                                outcome,
                                Offered::Accepted {
                                    evicted: Some(_),
                                    ..
                                }
                            )
                        })
                        .count()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).sum()
    });
    assert_eq!(q.depth(), CAPACITY as usize);
    assert_eq!(evictions, THREADS * PER_THREAD - CAPACITY as usize);
}

#[test]
fn concurrent_enqueuers_and_a_consumer_conserve_every_message() {
    const THREADS: usize = 4;
    const PER_THREAD: usize = 250;
    let q = Arc::new(fifo(10_000, ERROR));
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            let q = Arc::clone(&q);
            scope.spawn(move || {
                for _ in 0..PER_THREAD {
                    offered(&q, msg("x")).unwrap();
                }
            });
        }
    });
    assert_eq!(drain(&q).len(), THREADS * PER_THREAD);
    assert_eq!(q.depth(), 0);
}

#[test]
fn abandoning_discards_queued_messages_and_quietly_refuses_new_ones() {
    let q = fifo(2, ERROR);
    offered(&q, msg("a")).unwrap();
    q.abandon();
    assert_eq!(q.depth(), 0);
    for _ in 0..5 {
        assert_eq!(offered(&q, msg("b")).unwrap(), Offered::ConsumerGone);
    }
    assert_eq!(q.depth(), 0);
}

#[test]
fn a_closed_intake_refuses_new_messages_but_keeps_the_queued_ones_deliverable() {
    let q = fifo(4, ERROR);
    offered(&q, msg("queued")).unwrap();
    q.close_intake();

    match offered(&q, msg("late")) {
        Err(MailboxError::Closed(returned)) => assert_eq!(returned.payload, b"late".as_slice()),
        other => panic!("expected Closed, got {other:?}"),
    }
    assert_eq!(q.depth(), 1, "the refused message was not admitted");
    assert_eq!(try_pop_consume(&q).unwrap().payload, b"queued".as_slice());
}

#[tokio::test]
async fn recv_waits_for_a_message_and_wakes_on_offer() {
    let q = Arc::new(fifo(10, ERROR));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let consumer = {
        let q = Arc::clone(&q);
        tokio::spawn(async move {
            started_tx.send(()).unwrap();
            q.recv().await
        })
    };
    started_rx.await.unwrap();
    offered(&q, msg("late")).unwrap();
    let received = consumer.await.unwrap().unwrap();
    assert_eq!(received.payload, b"late");
    assert_eq!(q.depth(), 0);
}

#[tokio::test]
async fn recv_returns_none_once_closed_and_empty_but_delivers_pending_first() {
    let q = fifo(10, ERROR);
    offered(&q, msg("pending")).unwrap();
    q.close();
    assert_eq!(q.recv().await.unwrap().payload, b"pending");
    assert!(q.recv().await.is_none());
}

#[tokio::test]
async fn persistence_handoff_tracks_in_flight_messages_until_finished() {
    let q = Arc::new(fifo(10, ERROR));
    offered(&q, msg("a")).unwrap();
    let taken = q.next_for_persistence().await.unwrap();
    assert_eq!(taken.payload, b"a");
    assert_eq!(
        q.depth(),
        1,
        "a message being persisted keeps its depth slot"
    );
    assert!(!q.is_closed_and_drained());

    let mut drained = tokio_test::task::spawn({
        let q = Arc::clone(&q);
        async move { q.wait_drained().await }
    });
    tokio_test::assert_pending!(drained.poll());
    q.finish_persistence();
    assert!(drained.is_woken());
    tokio_test::assert_ready!(drained.poll());
    assert_eq!(
        q.depth(),
        0,
        "a persisted message leaves memory, so it releases its depth slot"
    );
}

#[tokio::test]
async fn writer_sees_none_after_close_and_drain() {
    let q = fifo(10, ERROR);
    q.close();
    assert!(q.next_for_persistence().await.is_none());
    assert!(q.is_closed_and_drained());
}

// Each operand of these predicates is pinned by its own test.

#[test]
fn intake_is_open_until_closed() {
    let q = fifo(10, ERROR);
    assert!(!q.is_intake_closed());
    q.close_intake();
    assert!(q.is_intake_closed());
}

#[test]
fn an_open_empty_queue_is_not_closed_and_drained() {
    assert!(!fifo(10, ERROR).is_closed_and_drained());
}

#[tokio::test]
async fn drain_waits_for_every_in_flight_message_not_just_an_empty_queue() {
    let q = Arc::new(fifo(10, ERROR));
    offered(&q, msg("a")).unwrap();
    offered(&q, msg("b")).unwrap();
    q.next_for_persistence().await.unwrap();
    q.next_for_persistence().await.unwrap();

    let mut drained = tokio_test::task::spawn({
        let q = Arc::clone(&q);
        async move { q.wait_drained().await }
    });
    tokio_test::assert_pending!(drained.poll());
    q.finish_persistence();
    assert!(!drained.is_woken(), "one message is still mid-persistence");
    q.finish_persistence();
    assert!(drained.is_woken());
    tokio_test::assert_ready!(drained.poll());
}
