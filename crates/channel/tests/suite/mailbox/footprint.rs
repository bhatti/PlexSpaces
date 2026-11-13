// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Per-actor memory regression guards.
//!
//! An in-memory mailbox allocates one queue, one control channel, and a few `Arc`s. It owns no
//! background task, which is what lets a node host tens of thousands of actors.

use super::common::*;
use plexspaces_channel::mailbox::{Mailbox, MailboxObservabilityStats};

#[test]
fn mailbox_struct_stays_under_one_kilobyte() {
    let size = std::mem::size_of::<Mailbox>();
    assert!(size <= 1024, "Mailbox is {size} bytes");
}

#[test]
fn observability_stats_is_a_small_snapshot() {
    let size = std::mem::size_of::<MailboxObservabilityStats>();
    assert!(size <= 128, "MailboxObservabilityStats is {size} bytes");
}

#[tokio::test]
async fn ten_thousand_idle_in_memory_mailboxes_can_coexist_and_all_work() {
    let mut mailboxes = Vec::with_capacity(10_000);
    for _ in 0..10_000 {
        mailboxes.push(open_default().await);
    }
    let (first, first_rx) = &mut mailboxes[0];
    first.enqueue(msg("alive")).await.unwrap();
    assert_eq!(first_rx.dequeue().await.unwrap().payload, b"alive");
    let (last, last_rx) = mailboxes.last_mut().unwrap();
    last.enqueue(msg("alive")).await.unwrap();
    assert_eq!(last_rx.dequeue().await.unwrap().payload, b"alive");
}
