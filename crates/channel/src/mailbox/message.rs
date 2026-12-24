// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Constructors and predicates for the proto `Message` the mailbox carries.
//!
//! The mailbox itself only inspects a message's `message_type` (control lane routing), its
//! idempotency fields, and its priority. These helpers are the small, shared vocabulary around
//! that: creating a well-formed message, recognising EXIT signals, and evaluating the TTL a
//! sender attached.

use crate::mailbox::ordering::priority_to_int;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::mailbox::v1::MessagePriority;
use prost_types::Timestamp;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use ulid::Ulid;

/// Message type of the EXIT signal sent to linked actors.
const EXIT_TYPE: &str = "__EXIT__";

/// Create a message with a fresh ULID id, the current timestamp, and Normal priority.
pub fn new_message(payload: Vec<u8>) -> Message {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Message {
        id: Ulid::new().to_string(),
        payload,
        timestamp: Some(Timestamp {
            seconds: since_epoch.as_secs() as i64,
            nanos: since_epoch.subsec_nanos() as i32,
        }),
        priority: priority_to_int(MessagePriority::Normal),
        ..Default::default()
    }
}

/// True if `msg` is an EXIT signal. Only `message_type` counts, the field the mailbox also uses to
/// pick the control lane; a payload or header that spells `__EXIT__` is ordinary data.
pub fn is_exit(msg: &Message) -> bool {
    msg.message_type == EXIT_TYPE
}

/// Extract `(from_actor_id, exit_reason)` from an EXIT message; `None` for any other message.
///
/// A missing sender reads as `"unknown"` and a missing reason as `"Normal"`.
pub fn try_parse_exit(msg: &Message) -> Option<(String, String)> {
    if !is_exit(msg) {
        return None;
    }
    let from = if msg.sender_id.is_empty() {
        "unknown".to_string()
    } else {
        msg.sender_id.clone()
    };
    let reason = msg
        .headers
        .get("exit_reason")
        .cloned()
        .unwrap_or_else(|| "Normal".to_string());
    Some((from, reason))
}

/// The TTL attached to `msg`, if any.
pub fn get_ttl(msg: &Message) -> Option<Duration> {
    msg.ttl.as_ref().map(|d| {
        Duration::from_secs(d.seconds.max(0) as u64) + Duration::from_nanos(d.nanos.max(0) as u64)
    })
}

/// True if `msg` has both a TTL and a timestamp and the TTL has elapsed since that timestamp.
pub fn is_expired(msg: &Message) -> bool {
    let (Some(ttl), Some(timestamp)) = (get_ttl(msg), msg.timestamp.as_ref()) else {
        return false;
    };
    let created = UNIX_EPOCH
        + Duration::new(timestamp.seconds.max(0) as u64, timestamp.nanos.clamp(0, 999_999_999) as u32);
    SystemTime::now()
        .duration_since(created)
        .is_ok_and(|elapsed| elapsed >= ttl)
}

#[cfg(test)]
mod tests;
