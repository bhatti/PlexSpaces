// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

use super::*;
use crate::mailbox::ordering::priority_from_int;

fn with_ttl(mut msg: Message, seconds: i64, nanos: i32) -> Message {
    msg.ttl = Some(prost_types::Duration { seconds, nanos });
    msg
}

/// Backdate the message so its age is deterministic without waiting.
fn aged(mut msg: Message, age_secs: i64) -> Message {
    let now = msg.timestamp.as_ref().unwrap().seconds;
    msg.timestamp = Some(Timestamp {
        seconds: now - age_secs,
        nanos: 0,
    });
    msg
}

#[test]
fn new_message_has_unique_ulid_ids_normal_priority_and_a_timestamp() {
    let a = new_message(b"a".to_vec());
    let b = new_message(b"b".to_vec());
    assert_ne!(a.id, b.id);
    assert_eq!(a.id.len(), 26);
    assert_eq!(priority_from_int(a.priority), MessagePriority::Normal);
    assert!(a.timestamp.is_some());
    assert_eq!(a.payload, b"a");
    assert!(a.ttl.is_none() && a.sender_id.is_empty());
}

#[test]
fn exit_is_recognised_by_message_type_only() {
    let mut by_type = new_message(vec![]);
    by_type.message_type = "__EXIT__".into();
    assert!(is_exit(&by_type));

    // Data that merely spells the signal is not one.
    assert!(!is_exit(&new_message(b"__EXIT__".to_vec())));
    let mut by_header = new_message(vec![]);
    by_header.headers.insert("type".into(), "__EXIT__".into());
    assert!(!is_exit(&by_header));
    assert!(!is_exit(&new_message(b"hello".to_vec())));
}

#[test]
fn try_parse_exit_extracts_sender_and_reason_with_defaults() {
    let mut exit = new_message(vec![]);
    exit.message_type = "__EXIT__".into();
    assert_eq!(
        try_parse_exit(&exit),
        Some(("unknown".into(), "Normal".into()))
    );

    exit.sender_id = "actor-1".into();
    exit.headers.insert("exit_reason".into(), "Killed".into());
    assert_eq!(
        try_parse_exit(&exit),
        Some(("actor-1".into(), "Killed".into()))
    );

    assert_eq!(try_parse_exit(&new_message(b"x".to_vec())), None);
}

#[test]
fn ttl_is_absent_by_default_and_never_expires() {
    let msg = new_message(b"t".to_vec());
    assert_eq!(get_ttl(&msg), None);
    assert!(!is_expired(&aged(msg, 10_000)));
}

#[test]
fn get_ttl_combines_seconds_and_nanos() {
    let msg = with_ttl(new_message(vec![]), 30, 500_000_000);
    assert_eq!(get_ttl(&msg), Some(Duration::new(30, 500_000_000)));
}

#[test]
fn message_is_expired_only_after_its_ttl_has_elapsed() {
    let fresh = with_ttl(new_message(vec![]), 60, 0);
    assert!(!is_expired(&fresh));
    let stale = aged(with_ttl(new_message(vec![]), 5, 0), 30);
    assert!(is_expired(&stale));
}

#[test]
fn ttl_without_timestamp_is_not_expired() {
    let mut msg = with_ttl(new_message(vec![]), 0, 1);
    msg.timestamp = None;
    assert!(!is_expired(&msg));
}

#[test]
fn expiry_counts_the_sub_second_part_of_the_timestamp() {
    // Created 1.5 s ago with a 1.9 s ttl: not expired. Reading the timestamp in whole seconds
    // would add up to a second to the age and expire it.
    let created = std::time::SystemTime::now() - std::time::Duration::from_millis(1500);
    let mut msg = new_message(b"x".to_vec());
    msg.timestamp = Some(Timestamp::from(created));
    msg.ttl = Some(prost_types::Duration { seconds: 1, nanos: 900_000_000 });

    assert!(!is_expired(&msg));
}
