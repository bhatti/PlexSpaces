// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Shared builders for the integration tests.

use plexspaces_channel::mailbox::{
    mailbox_config_default, new_message, BackpressureStrategy, Mailbox, MailboxConfig,
    MailboxReceiver, Message, OrderingStrategy,
};

/// A fresh data message with the given payload.
pub fn msg(payload: &str) -> Message {
    new_message(payload.as_bytes().to_vec())
}

/// A message of an arbitrary `message_type`.
pub fn typed(payload: &str, message_type: &str) -> Message {
    let mut m = msg(payload);
    m.message_type = message_type.to_string();
    m
}

/// A message with an explicit priority value.
pub fn with_priority(payload: &str, priority: i32) -> Message {
    let mut m = msg(payload);
    m.priority = priority;
    m
}

/// A message carrying an idempotency key.
pub fn keyed(payload: &str, key: &str) -> Message {
    let mut m = msg(payload);
    m.idempotency_key = key.to_string();
    m
}

/// A last-write-wins message, optionally versioned by `sequence_number`.
pub fn overwrite(payload: &str, key: &str, sequence: Option<i64>) -> Message {
    let mut m = keyed(payload, key);
    m.conflict_resolution = 1;
    if let Some(sequence) = sequence {
        m.headers
            .insert("sequence_number".to_string(), sequence.to_string());
    }
    m
}

/// Config with the given ordering, backpressure, and capacity.
pub fn config(
    ordering: OrderingStrategy,
    backpressure: BackpressureStrategy,
    capacity: u32,
) -> MailboxConfig {
    MailboxConfig {
        ordering_strategy: ordering as i32,
        backpressure_strategy: backpressure as i32,
        capacity,
        ..mailbox_config_default()
    }
}

/// Create an in-memory mailbox from `config`.
pub async fn open(config: MailboxConfig) -> (Mailbox, MailboxReceiver) {
    Mailbox::new(
        config,
        format!("test-{}", ulid::Ulid::new()),
        "tenant".into(),
        "ns".into(),
        None,
        None,
    )
    .await
    .unwrap()
}

/// In-memory mailbox with default config.
pub async fn open_default() -> (Mailbox, MailboxReceiver) {
    open(mailbox_config_default()).await
}

/// Receive `n` messages and return their payloads as strings.
pub async fn take(receiver: &mut MailboxReceiver, n: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let m = receiver
            .dequeue()
            .await
            .expect("mailbox closed before all messages arrived");
        out.push(String::from_utf8(m.payload).unwrap());
    }
    out
}
