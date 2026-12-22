// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Graceful shutdown: draining in-progress work, timeouts, and post-shutdown admission.

use super::common::*;
use std::time::Duration;
use tokio::time::Instant;
use tokio_test::{assert_pending, assert_ready, task};

#[tokio::test]
async fn in_memory_mailboxes_keep_accepting_messages_after_shutdown() {
    let (mailbox, mut rx) = open_default().await;
    assert!(mailbox.is_in_memory() && !mailbox.is_durable());
    mailbox
        .graceful_shutdown(Some(Duration::from_secs(1)))
        .await
        .unwrap();
    mailbox.enqueue(msg("still-open")).await.unwrap();
    assert_eq!(rx.dequeue().await.unwrap().payload, b"still-open");
}

#[tokio::test]
async fn a_closed_intake_hands_new_messages_back_but_still_delivers_the_backlog_and_control_traffic(
) {
    let (mailbox, mut rx) = open_default().await;
    mailbox.enqueue(msg("backlog")).await.unwrap();
    mailbox.close_intake();

    match mailbox.enqueue(msg("late")).await {
        Err(plexspaces_channel::mailbox::MailboxError::Closed(returned)) => {
            assert_eq!(returned.payload, b"late");
        }
        other => panic!("expected Closed, got {other:?}"),
    }
    mailbox.enqueue(typed("ping", "__PING__")).await.unwrap();

    assert_eq!(rx.dequeue().await.unwrap().message_type, "__PING__");
    assert_eq!(rx.dequeue().await.unwrap().payload, b"backlog");
    assert_eq!(mailbox.size(), 0);
}

#[tokio::test]
async fn shutdown_with_nothing_in_progress_completes_immediately() {
    let (mailbox, _rx) = open_default().await;
    mailbox.graceful_shutdown(None).await.unwrap();
    mailbox.graceful_shutdown(None).await.unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_in_progress_messages_to_finish() {
    let (mailbox, _rx) = open_default().await;
    mailbox.begin_processing();
    let mut shutdown = task::spawn(mailbox.graceful_shutdown(Some(Duration::from_secs(60))));
    assert_pending!(shutdown.poll());
    mailbox.end_processing();
    assert!(shutdown.is_woken());
    assert_ready!(shutdown.poll()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn shutdown_gives_up_after_its_timeout_when_work_never_finishes() {
    let (mailbox, _rx) = open_default().await;
    mailbox.begin_processing();
    let started = Instant::now();
    mailbox
        .graceful_shutdown(Some(Duration::from_millis(100)))
        .await
        .unwrap();
    assert_eq!(started.elapsed(), Duration::from_millis(100));
}

#[tokio::test]
async fn nested_begin_and_end_processing_only_release_shutdown_at_zero() {
    let (mailbox, _rx) = open_default().await;
    mailbox.begin_processing();
    mailbox.begin_processing();
    let mut shutdown = task::spawn(mailbox.graceful_shutdown(Some(Duration::from_secs(60))));
    assert_pending!(shutdown.poll());
    mailbox.end_processing();
    assert_pending!(shutdown.poll());
    mailbox.end_processing();
    assert_ready!(shutdown.poll()).unwrap();
}

#[tokio::test]
async fn ack_and_nack_without_a_backend_only_update_counters() {
    let (mailbox, _rx) = open_default().await;
    let m = msg("x");
    mailbox.ack_message(&m).await.unwrap();
    mailbox.nack_message(&m, Some("boom")).await.unwrap();
    let stats = mailbox.get_stats();
    assert_eq!((stats.total_dequeued, stats.total_dropped), (1, 1));
}
