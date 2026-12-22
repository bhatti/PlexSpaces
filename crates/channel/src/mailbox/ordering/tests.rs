// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

use super::*;

fn msg(payload: &str, priority: i32) -> ProtoMessage {
    ProtoMessage {
        payload: payload.as_bytes().to_vec(),
        priority,
        ..Default::default()
    }
}

/// A last-write-wins message for `key`.
fn keyed(payload: &str, key: &str, seq: Option<i64>) -> ProtoMessage {
    let mut m = msg(payload, 25);
    m.idempotency_key = key.to_string();
    m.conflict_resolution = ConflictResolutionPolicy::ConflictResolutionPolicyOverwrite as i32;
    if let Some(s) = seq {
        m.headers.insert(SEQUENCE_HEADER.to_string(), s.to_string());
    }
    m
}

fn drain(q: &mut OrderedQueue) -> Vec<String> {
    std::iter::from_fn(|| q.pop())
        .map(|m| String::from_utf8(m.payload).unwrap())
        .collect()
}

fn filled(strategy: OrderingStrategy, payloads: &[&str]) -> OrderedQueue {
    let mut q = OrderedQueue::new(strategy);
    for p in payloads {
        q.push(msg(p, 25));
    }
    q
}

#[test]
fn fifo_takes_oldest_first() {
    let mut q = filled(OrderingStrategy::OrderingFifo, &["a", "b", "c"]);
    assert_eq!(drain(&mut q), ["a", "b", "c"]);
}

#[test]
fn unspecified_strategy_behaves_as_fifo() {
    let mut q = filled(OrderingStrategy::OrderingStrategyUnspecified, &["a", "b"]);
    assert_eq!(drain(&mut q), ["a", "b"]);
}

#[test]
fn lifo_takes_newest_first() {
    let mut q = filled(OrderingStrategy::OrderingLifo, &["a", "b", "c"]);
    assert_eq!(drain(&mut q), ["c", "b", "a"]);
}

#[test]
fn random_takes_every_message_exactly_once() {
    let payloads: Vec<String> = (0..64).map(|i| format!("m{i}")).collect();
    let refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
    let mut q = filled(OrderingStrategy::OrderingRandom, &refs);
    let mut taken = drain(&mut q);
    assert_eq!(taken.len(), 64);
    taken.sort();
    let mut expected = payloads;
    expected.sort();
    assert_eq!(taken, expected);
    assert!(q.pop().is_none());
}

#[test]
fn priority_takes_highest_first_and_keeps_fifo_among_equals() {
    let mut q = OrderedQueue::new(OrderingStrategy::OrderingPriority);
    q.push(msg("low", priority_to_int(MessagePriority::Low)));
    q.push(msg("n1", priority_to_int(MessagePriority::Normal)));
    q.push(msg("high", priority_to_int(MessagePriority::High)));
    q.push(msg("n2", priority_to_int(MessagePriority::Normal)));
    q.push(msg("n3", priority_to_int(MessagePriority::Normal)));
    q.push(msg("top", priority_to_int(MessagePriority::Highest)));
    assert_eq!(drain(&mut q), ["top", "high", "n1", "n2", "n3", "low"]);
}

#[test]
fn evict_oldest_removes_the_front_of_a_linear_queue() {
    let mut q = filled(OrderingStrategy::OrderingFifo, &["a", "b", "c"]);
    assert_eq!(q.evict_oldest().unwrap().payload, b"a");
    assert_eq!(drain(&mut q), ["b", "c"]);
}

#[test]
fn lifo_evicts_the_oldest_not_the_next_to_take() {
    let mut q = filled(OrderingStrategy::OrderingLifo, &["a", "b", "c"]);
    assert_eq!(q.evict_oldest().unwrap().payload, b"a");
    assert_eq!(drain(&mut q), ["c", "b"]);
}

#[test]
fn priority_evicts_oldest_of_the_lowest_class() {
    let mut q = OrderedQueue::new(OrderingStrategy::OrderingPriority);
    q.push(msg("high", 50));
    q.push(msg("low-old", 10));
    q.push(msg("low-new", 10));
    q.push(msg("mid", 25));
    assert_eq!(q.evict_oldest().unwrap().payload, b"low-old");
    assert_eq!(q.evict_oldest().unwrap().payload, b"low-new");
    assert_eq!(drain(&mut q), ["high", "mid"]);
}

#[test]
fn evict_on_empty_queue_is_none() {
    for strategy in [
        OrderingStrategy::OrderingFifo,
        OrderingStrategy::OrderingPriority,
    ] {
        assert!(OrderedQueue::new(strategy).evict_oldest().is_none());
    }
}

#[test]
fn supersede_without_sequence_replaces_unconditionally() {
    for strategy in [
        OrderingStrategy::OrderingFifo,
        OrderingStrategy::OrderingPriority,
    ] {
        let mut q = OrderedQueue::new(strategy);
        q.push(keyed("old", "k", None));
        q.push(keyed("other", "other-key", None));
        let result = q.supersede("k", None);
        assert_eq!(
            result,
            Superseded {
                removed: 1,
                incoming_is_stale: false
            }
        );
        assert_eq!(q.len(), 1);
    }
}

#[test]
fn supersede_keeps_newer_queued_message_and_flags_incoming_stale() {
    let mut q = OrderedQueue::new(OrderingStrategy::OrderingFifo);
    q.push(keyed("v10", "k", Some(10)));
    let result = q.supersede("k", Some(3));
    assert_eq!(
        result,
        Superseded {
            removed: 0,
            incoming_is_stale: true
        }
    );
    assert_eq!(q.len(), 1);
}

#[test]
fn supersede_replaces_older_queued_message_when_incoming_is_newer() {
    let mut q = OrderedQueue::new(OrderingStrategy::OrderingPriority);
    q.push(keyed("v1", "k", Some(1)));
    let result = q.supersede("k", Some(5));
    assert_eq!(
        result,
        Superseded {
            removed: 1,
            incoming_is_stale: false
        }
    );
    assert_eq!(q.len(), 0);
}

#[test]
fn queued_message_without_sequence_loses_to_any_sequenced_incoming() {
    let mut q = OrderedQueue::new(OrderingStrategy::OrderingFifo);
    q.push(keyed("unversioned", "k", None));
    let result = q.supersede("k", Some(0));
    assert_eq!(
        result,
        Superseded {
            removed: 1,
            incoming_is_stale: false
        }
    );
}

const ALL_STRATEGIES: [OrderingStrategy; 4] = [
    OrderingStrategy::OrderingFifo,
    OrderingStrategy::OrderingLifo,
    OrderingStrategy::OrderingRandom,
    OrderingStrategy::OrderingPriority,
];

/// Offer an overwrite message the way the mailbox queue does: supersede, then insert unless stale.
fn offer_overwrite(q: &mut OrderedQueue, message: ProtoMessage) -> Superseded {
    let result = q.supersede(&message.idempotency_key, header_sequence(&message));
    if !result.incoming_is_stale {
        q.push(message);
    }
    result
}

#[test]
fn only_overwrite_messages_replace_each_other() {
    for strategy in ALL_STRATEGIES {
        let mut q = OrderedQueue::new(strategy.clone());
        let mut plain = msg("plain", 25);
        plain.idempotency_key = "k".into();
        q.push(plain);
        assert_eq!(
            q.supersede("k", None).removed,
            0,
            "{strategy:?}: a keyed non-overwrite message stays"
        );
        assert_eq!(q.indexed_keys(), 0);
    }
}

#[test]
fn twenty_thousand_overwrites_keep_one_message_per_key_and_a_consistent_index() {
    const WRITES: usize = 20_000;
    const KEYS: usize = 50;
    for strategy in ALL_STRATEGIES {
        let mut q = OrderedQueue::new(strategy.clone());
        for i in 0..WRITES {
            let result = offer_overwrite(
                &mut q,
                keyed(&format!("v{i}"), &format!("k{}", i % KEYS), None),
            );
            assert_eq!(
                result.removed,
                usize::from(i >= KEYS),
                "{strategy:?} write {i}"
            );
        }
        assert_eq!((q.len(), q.indexed_keys()), (KEYS, KEYS), "{strategy:?}");
        q.assert_index_consistent();
        let mut payloads = drain(&mut q);
        payloads.sort();
        let mut newest: Vec<String> = (WRITES - KEYS..WRITES).map(|i| format!("v{i}")).collect();
        newest.sort();
        assert_eq!(
            payloads, newest,
            "{strategy:?}: only the latest write of each key survives"
        );
        assert_eq!(q.indexed_keys(), 0);
    }
}

#[test]
fn the_index_stays_consistent_through_mixed_pops_evictions_and_replacements() {
    for strategy in ALL_STRATEGIES {
        let mut q = OrderedQueue::new(strategy.clone());
        for round in 0..200usize {
            offer_overwrite(
                &mut q,
                keyed(&format!("a{round}"), &format!("k{}", round % 7), None),
            );
            q.push(msg("plain", 25));
            match round % 3 {
                0 => drop(q.pop()),
                1 => drop(q.evict_oldest()),
                _ => {}
            }
            q.assert_index_consistent();
        }
        while q.pop().is_some() {
            q.assert_index_consistent();
        }
        assert_eq!(q.indexed_keys(), 0, "{strategy:?}");
    }
}

#[test]
fn priority_scale_round_trips_and_is_monotonic() {
    let ladder = [
        MessagePriority::Lowest,
        MessagePriority::Low,
        MessagePriority::Normal,
        MessagePriority::High,
        MessagePriority::System,
        MessagePriority::Highest,
    ];
    for pair in ladder.windows(2) {
        let (lower, higher) = (
            priority_to_int(pair[0].clone()),
            priority_to_int(pair[1].clone()),
        );
        assert!(lower < higher, "{pair:?}");
    }
    for p in ladder {
        assert_eq!(priority_from_int(priority_to_int(p.clone())), p);
    }
    assert_eq!(
        priority_to_int(MessagePriority::MessagePriorityUnspecified),
        priority_to_int(MessagePriority::Normal)
    );
    assert_eq!(priority_from_int(-5), MessagePriority::Lowest);
    assert_eq!(priority_from_int(1000), MessagePriority::Highest);
}
