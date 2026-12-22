// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The control lane: `__`-prefixed messages overtake data and are never back-pressured.

use super::common::*;
use tokio_test::{assert_pending, assert_ready, task};

#[tokio::test]
async fn control_message_is_delivered_before_earlier_data_messages() {
    let (mailbox, mut rx) = open_default().await;
    for i in 0..5 {
        mailbox
            .enqueue(typed(&format!("d{i}"), "call"))
            .await
            .unwrap();
    }
    mailbox.enqueue(typed("ctrl", "__DOWN__")).await.unwrap();
    assert_eq!(rx.dequeue().await.unwrap().message_type, "__DOWN__");
    assert_eq!(rx.dequeue().await.unwrap().payload, b"d0");
}

#[tokio::test]
async fn interleaved_ctrl_and_data_deliver_all_ctrl_first_then_data_in_order() {
    let (mailbox, mut rx) = open_default().await;
    mailbox.enqueue(typed("1", "call")).await.unwrap();
    mailbox.enqueue(typed("2", "__DOWN__")).await.unwrap();
    mailbox.enqueue(typed("3", "call")).await.unwrap();
    mailbox.enqueue(typed("4", "__EXIT__")).await.unwrap();
    mailbox.enqueue(typed("5", "call")).await.unwrap();
    assert_eq!(take(&mut rx, 5).await, ["2", "4", "1", "3", "5"]);
}

#[tokio::test]
async fn ctrl_size_tracks_pending_signals() {
    let (mailbox, mut rx) = open_default().await;
    assert_eq!(mailbox.ctrl_size(), 0);
    mailbox.enqueue(typed("a", "__EXIT__")).await.unwrap();
    mailbox.enqueue(typed("b", "__DOWN__")).await.unwrap();
    assert_eq!(mailbox.ctrl_size(), 2);
    rx.dequeue().await.unwrap();
    assert_eq!(mailbox.ctrl_size(), 1);
    rx.dequeue().await.unwrap();
    assert_eq!(mailbox.ctrl_size(), 0);
}

#[tokio::test]
async fn ctrl_messages_do_not_count_toward_data_depth_or_enqueued_totals() {
    let (mailbox, _rx) = open_default().await;
    mailbox.enqueue(typed("data", "call")).await.unwrap();
    mailbox.enqueue(typed("sig", "__DOWN__")).await.unwrap();
    let stats = mailbox.get_stats();
    assert_eq!(
        (
            stats.data_queue_size,
            stats.ctrl_queue_size,
            stats.total_enqueued
        ),
        (1, 1, 1)
    );
    assert_eq!(stats.total_size(), 2);
}

#[tokio::test]
async fn ping_and_unknown_double_underscore_types_use_the_ctrl_lane() {
    let (mailbox, mut rx) = open_default().await;
    mailbox.enqueue(typed("p", "call")).await.unwrap();
    mailbox.enqueue(typed("ping", "__PING__")).await.unwrap();
    mailbox.enqueue(typed("x", "__custom__")).await.unwrap();
    assert_eq!(mailbox.ctrl_size(), 2);
    assert_eq!(take(&mut rx, 3).await, ["ping", "x", "p"]);
}

#[tokio::test]
async fn a_signal_arriving_while_blocked_on_data_is_returned_by_that_same_call() {
    let (mailbox, mut rx) = open_default().await;
    let mut pending = task::spawn(rx.dequeue());
    assert_pending!(pending.poll());
    mailbox.enqueue(typed("sig", "__DOWN__")).await.unwrap();
    assert!(pending.is_woken());
    assert_eq!(
        assert_ready!(pending.poll()).unwrap().message_type,
        "__DOWN__"
    );
}
