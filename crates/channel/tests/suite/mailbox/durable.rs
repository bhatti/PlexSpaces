// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Durable (SQLite-backed) mailboxes: delivery, shutdown flushing, and recovery.

use super::common::*;
use plexspaces_channel::mailbox::{
    mailbox_config_default, Mailbox, MailboxBuilder, MailboxConfig, MailboxError,
};
use plexspaces_proto::channel::v1::channel_config::BackendConfig;
use plexspaces_proto::channel::v1::{ChannelConfig, ChannelProvider, SqliteConfig};
use std::time::Duration;

/// The SQL backend orders rows by millisecond timestamps, so messages enqueued within one
/// millisecond have no defined relative order; compare as sets.
async fn take_sorted(
    rx: &mut plexspaces_channel::mailbox::MailboxReceiver,
    n: usize,
) -> Vec<String> {
    sorted(take(rx, n).await)
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

async fn memory_sqlite(id: &str) -> (Mailbox, plexspaces_channel::mailbox::MailboxReceiver) {
    MailboxBuilder::new()
        .with_scope("t", "ns")
        .with_sqlite(":memory:".into())
        .build(id.into())
        .await
        .unwrap()
}

/// Config pointing at a file database so a second mailbox can reopen the same messages.
fn file_backed(path: &str) -> MailboxConfig {
    MailboxConfig {
        channel_provider: ChannelProvider::ChannelProviderSqlite as i32,
        channel_config: Some(ChannelConfig {
            name: "recovery".into(),
            provider: ChannelProvider::ChannelProviderSqlite as i32,
            capacity: 1000,
            backend_config: Some(BackendConfig::Sqlite(SqliteConfig {
                database_path: path.into(),
                table_name: "channel_messages".into(),
                wal_mode: true,
            })),
            ..Default::default()
        }),
        ..mailbox_config_default()
    }
}

#[tokio::test]
async fn sqlite_mailbox_reports_a_durable_backend() {
    let (mailbox, _rx) = memory_sqlite("d-flags").await;
    assert!(mailbox.is_durable() && !mailbox.is_in_memory());
    assert_eq!(mailbox.backend_type(), "sqlite");
    let stats = mailbox.get_stats();
    assert!(stats.is_durable);
    assert_eq!(stats.backend_type, "sqlite");
}

#[tokio::test]
async fn messages_round_trip_through_the_backend() {
    let (mailbox, mut rx) = memory_sqlite("d-roundtrip").await;
    for i in 0..10 {
        mailbox.enqueue(msg(&format!("m{i}"))).await.unwrap();
    }
    let expected: Vec<String> = (0..10).map(|i| format!("m{i}")).collect();
    assert_eq!(take_sorted(&mut rx, 10).await, sorted(expected));
    assert_eq!(mailbox.size(), 0);
    assert_eq!(mailbox.get_stats().total_enqueued, 10);
}

#[tokio::test]
async fn control_messages_bypass_the_backend() {
    let (mailbox, mut rx) = memory_sqlite("d-ctrl").await;
    mailbox.enqueue(msg("data")).await.unwrap();
    mailbox.enqueue(typed("sig", "__DOWN__")).await.unwrap();
    assert_eq!(rx.dequeue().await.unwrap().message_type, "__DOWN__");
}

#[tokio::test]
async fn shutdown_rejects_new_messages_and_names_the_reason() {
    let (mailbox, _rx) = memory_sqlite("d-reject").await;
    mailbox
        .graceful_shutdown(Some(Duration::from_secs(5)))
        .await
        .unwrap();
    let err = mailbox.enqueue(msg("late")).await.unwrap_err();
    assert!(err.to_string().contains("shutting down"), "{err}");
    // Repeated shutdowns are harmless and the mailbox stays closed.
    mailbox.graceful_shutdown(None).await.unwrap();
    assert!(matches!(
        mailbox.enqueue(msg("later")).await,
        Err(MailboxError::StorageError(m)) if m.contains("shutting down")
    ));
}

#[tokio::test]
async fn shutdown_persists_everything_staged_so_a_reopened_mailbox_recovers_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mailbox.db").to_string_lossy().into_owned();

    {
        let (mailbox, receiver) = Mailbox::new(
            file_backed(&db),
            "a".into(),
            "t".into(),
            "ns".into(),
            None,
            None,
        )
        .await
        .unwrap();
        // The receiver is gone, so the pump can read the rows but never acks them: they stay
        // in the backend exactly as after a crash of the consuming actor.
        drop(receiver);
        for i in 0..5 {
            mailbox.enqueue(msg(&format!("m{i}"))).await.unwrap();
        }
        mailbox
            .graceful_shutdown(Some(Duration::from_secs(10)))
            .await
            .unwrap();
    }

    let (_mailbox, mut rx) = Mailbox::new(
        file_backed(&db),
        "a".into(),
        "t".into(),
        "ns".into(),
        None,
        None,
    )
    .await
    .unwrap();
    let expected: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
    assert_eq!(take_sorted(&mut rx, 5).await, sorted(expected));
}

#[tokio::test]
async fn acked_messages_are_not_redelivered_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mailbox.db").to_string_lossy().into_owned();

    {
        let (mailbox, mut rx) = Mailbox::new(
            file_backed(&db),
            "a".into(),
            "t".into(),
            "ns".into(),
            None,
            None,
        )
        .await
        .unwrap();
        mailbox.enqueue(msg("done")).await.unwrap();
        let delivered = rx.dequeue().await.unwrap();
        mailbox.ack_message(&delivered).await.unwrap();
        mailbox
            .graceful_shutdown(Some(Duration::from_secs(10)))
            .await
            .unwrap();
    }

    let (mailbox, mut rx) = Mailbox::new(
        file_backed(&db),
        "a".into(),
        "t".into(),
        "ns".into(),
        None,
        None,
    )
    .await
    .unwrap();
    mailbox.enqueue(msg("fresh")).await.unwrap();
    assert_eq!(take(&mut rx, 1).await, ["fresh"]);
}

#[tokio::test]
async fn an_actor_respawned_through_the_repository_gets_a_working_channel_each_time() {
    use plexspaces_channel::{ChannelRepository, SqlChannelRepository};
    use plexspaces_common::{RequestContext, RequestContextExt};

    // One connection so the in-memory database is shared by everything the repository opens.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let repository = SqlChannelRepository::from_sqlite_pool(pool).await.unwrap();
    let ctx = RequestContext::new_without_auth("t".into(), "ns".into());

    for incarnation in 0..3 {
        // The repository caches the channel by name, so every incarnation is handed the same one.
        let channel = repository.get_or_create(&ctx, "actor-a").await.unwrap();
        let (mailbox, mut rx) = Mailbox::new(
            mailbox_config_default(),
            "actor-a".into(),
            "t".into(),
            "ns".into(),
            None,
            Some(channel),
        )
        .await
        .unwrap();
        let payload = format!("incarnation-{incarnation}");
        mailbox.enqueue(msg(&payload)).await.unwrap();
        let delivered = rx.dequeue().await.unwrap();
        assert_eq!(delivered.payload, payload.as_bytes());
        mailbox.ack_message(&delivered).await.unwrap();
        mailbox
            .graceful_shutdown(Some(Duration::from_secs(10)))
            .await
            .unwrap();
    }
}

mod at_least_once {
    //! Crash recovery and the ack/nack contract, driven by an injected channel clock: a claim
    //! "expires" when the test advances the clock, never by waiting. A test that advances the
    //! clock does so before it opens the mailbox that must observe the expiry, because a running
    //! pump polls on its own schedule and a poll that began before the advance would still see
    //! the old time.

    use super::*;
    use plexspaces_channel::mailbox::{
        idempotency_store_key, InMemoryIdempotencyStore, MailboxReceiver, Message,
    };
    use plexspaces_channel::{Channel, ChannelScope, SqlChannel};
    use plexspaces_common::ManualClock;
    use plexspaces_proto::common::v1::RetryPolicy;
    use plexspaces_service_traits::{IdempotencyClaim, IdempotencyStore};
    use std::sync::Arc;

    const VISIBILITY: Duration = Duration::from_secs(30);
    /// The longest a failed message stays hidden before its redelivery.
    const REDELIVERY_BACKOFF_CAP: Duration = Duration::from_secs(30);

    /// A SQLite channel on `db` that treats `clock` as the time, retries `max_attempts` times and
    /// then dead-letters.
    async fn channel_on(db: &str, clock: &Arc<ManualClock>, max_attempts: u32) -> Arc<SqlChannel> {
        let config = ChannelConfig {
            name: "mailbox:recovery".into(),
            provider: ChannelProvider::ChannelProviderSqlite as i32,
            dlq_enabled: true,
            dead_letter_queue: "mailbox:recovery:dlq".into(),
            retry_policy: Some(RetryPolicy {
                max_attempts,
                ..Default::default()
            }),
            visibility_timeout: Some(prost_types::Duration {
                seconds: VISIBILITY.as_secs() as i64,
                nanos: 0,
            }),
            backend_config: Some(BackendConfig::Sqlite(SqliteConfig {
                database_path: db.into(),
                table_name: "channel_messages".into(),
                wal_mode: true,
            })),
            ..Default::default()
        };
        let channel = SqlChannel::open_sqlite(&ChannelScope::new("t", "ns"), config)
            .await
            .unwrap();
        Arc::new(channel.with_clock(clock.clone()))
    }

    async fn mailbox_on(
        channel: &Arc<SqlChannel>,
        store: Option<Arc<dyn IdempotencyStore>>,
    ) -> (Mailbox, MailboxReceiver) {
        let injected: Arc<dyn Channel> = channel.clone();
        Mailbox::new(
            mailbox_config_default(),
            "a".into(),
            "t".into(),
            "ns".into(),
            store,
            Some(injected),
        )
        .await
        .unwrap()
    }

    fn db_path(dir: &tempfile::TempDir) -> String {
        dir.path().join("mailbox.db").to_string_lossy().into_owned()
    }

    async fn pending(channel: &SqlChannel) -> u64 {
        channel.get_stats().await.unwrap().messages_pending
    }

    async fn dead_lettered(channel: &SqlChannel) -> String {
        channel.get_stats().await.unwrap().backend_stats["dead_lettered"].clone()
    }

    /// Process `delivered` as the actor loop would: succeed and ack.
    async fn finish(mailbox: &Mailbox, delivered: &Message) {
        mailbox.ack_message(delivered).await.unwrap();
    }

    #[tokio::test]
    async fn a_message_is_not_lost_when_the_node_crashes_between_hand_off_and_processing() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let db = db_path(&dir);
        {
            let channel = channel_on(&db, &clock, 5).await;
            let (mailbox, mut rx) = mailbox_on(&channel, None).await;
            mailbox.enqueue(msg("important")).await.unwrap();
            let delivered = rx.dequeue().await.unwrap();
            assert_eq!(delivered.delivery_count, 0);
            // The process dies here: no ack, no nack, no graceful shutdown.
        }

        clock.advance(VISIBILITY + Duration::from_secs(1));
        let channel = channel_on(&db, &clock, 5).await;
        let (mailbox, mut rx) = mailbox_on(&channel, None).await;
        // New traffic wakes the pump, which reads back the expired claim first.
        mailbox.enqueue(msg("fresh")).await.unwrap();

        let redelivered = rx.dequeue().await.unwrap();
        assert_eq!(redelivered.payload, b"important");
        assert_eq!(
            redelivered.delivery_count, 1,
            "redelivery counts the lost attempt"
        );
        finish(&mailbox, &redelivered).await;
        let fresh = rx.dequeue().await.unwrap();
        finish(&mailbox, &fresh).await;
        assert_eq!(pending(&channel).await, 0);
    }

    #[tokio::test]
    async fn an_acked_message_is_gone_even_after_its_claim_would_have_expired() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 5).await;
        let (mailbox, mut rx) = mailbox_on(&channel, None).await;
        mailbox.enqueue(msg("done")).await.unwrap();
        let delivered = rx.dequeue().await.unwrap();
        finish(&mailbox, &delivered).await;

        clock.advance(VISIBILITY * 2);
        mailbox.enqueue(msg("next")).await.unwrap();
        assert_eq!(take(&mut rx, 1).await, ["next"]);
    }

    #[tokio::test]
    async fn a_nacked_message_is_redelivered_with_an_incremented_delivery_count() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 5).await;
        let (mailbox, mut rx) = mailbox_on(&channel, None).await;
        mailbox.enqueue(msg("flaky")).await.unwrap();

        for expected_count in 0..3 {
            let delivered = rx.dequeue().await.unwrap();
            assert_eq!(delivered.delivery_count, expected_count);
            mailbox
                .nack_message(&delivered, Some("transient failure"))
                .await
                .unwrap();
            // The failed message is hidden for its redelivery backoff (at most 30 s).
            clock.advance(REDELIVERY_BACKOFF_CAP);
        }
        let last = rx.dequeue().await.unwrap();
        assert_eq!(
            (last.payload.as_slice(), last.delivery_count),
            (&b"flaky"[..], 3)
        );
        finish(&mailbox, &last).await;
        assert_eq!(pending(&channel).await, 0);
    }

    #[tokio::test]
    async fn a_poison_message_is_dead_lettered_after_max_retries_and_stops_blocking_the_queue() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 2).await;
        let (mailbox, mut rx) = mailbox_on(&channel, None).await;
        mailbox.enqueue(msg("poison")).await.unwrap();

        for _ in 0..2 {
            let delivered = rx.dequeue().await.unwrap();
            assert_eq!(delivered.payload, b"poison");
            mailbox
                .nack_message(&delivered, Some("always fails"))
                .await
                .unwrap();
            clock.advance(REDELIVERY_BACKOFF_CAP);
        }
        // The retry budget is spent: the third nack dead-letters instead of requeueing.
        let last_try = rx.dequeue().await.unwrap();
        mailbox
            .nack_message(&last_try, Some("always fails"))
            .await
            .unwrap();
        assert_eq!(dead_lettered(&channel).await, "1");
        assert_eq!(pending(&channel).await, 0);

        mailbox.enqueue(msg("healthy")).await.unwrap();
        assert_eq!(take(&mut rx, 1).await, ["healthy"]);
    }

    #[tokio::test]
    async fn a_redelivered_message_whose_key_already_completed_is_acked_and_skipped() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let db = db_path(&dir);
        let store: Arc<dyn IdempotencyStore> = Arc::new(InMemoryIdempotencyStore::new(
            100,
            Duration::from_secs(3600),
        ));
        {
            let channel = channel_on(&db, &clock, 5).await;
            let (mailbox, mut rx) = mailbox_on(&channel, Some(store.clone())).await;
            mailbox
                .enqueue(keyed("charge-card", "order-1"))
                .await
                .unwrap();
            rx.dequeue().await.unwrap();
            // The handler finished and the key completed, but the node died before the channel ack.
            store
                .complete_record("t", "ns", &idempotency_store_key("a", "order-1"), None)
                .await
                .unwrap();
        }

        clock.advance(VISIBILITY + Duration::from_secs(1));
        let channel = channel_on(&db, &clock, 5).await;
        let (mailbox, mut rx) = mailbox_on(&channel, Some(store.clone())).await;
        mailbox.enqueue(msg("fresh")).await.unwrap();

        assert_eq!(
            take(&mut rx, 1).await,
            ["fresh"],
            "the handler must not run again for the completed key"
        );
        assert_eq!(
            pending(&channel).await,
            1,
            "only the fresh message is left; the skipped one was acked"
        );
    }

    #[tokio::test]
    async fn a_redelivered_message_whose_key_never_completed_is_processed_again() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let db = db_path(&dir);
        let store: Arc<dyn IdempotencyStore> = Arc::new(InMemoryIdempotencyStore::new(
            100,
            Duration::from_secs(3600),
        ));
        {
            let channel = channel_on(&db, &clock, 5).await;
            let (mailbox, mut rx) = mailbox_on(&channel, Some(store.clone())).await;
            mailbox
                .enqueue(keyed("charge-card", "order-2"))
                .await
                .unwrap();
            rx.dequeue().await.unwrap(); // crash before the handler finished
        }

        clock.advance(VISIBILITY + Duration::from_secs(1));
        let channel = channel_on(&db, &clock, 5).await;
        let (mailbox, mut rx) = mailbox_on(&channel, Some(store.clone())).await;
        mailbox.enqueue(msg("fresh")).await.unwrap();

        let again = rx.dequeue().await.unwrap();
        assert_eq!(
            (again.payload.as_slice(), again.delivery_count),
            (&b"charge-card"[..], 1)
        );
        mailbox.ack_message(&again).await.unwrap();
        assert!(matches!(
            store
                .claim("t", "ns", &idempotency_store_key("a", "order-2"))
                .await
                .unwrap(),
            IdempotencyClaim::Completed(None)
        ));
    }

    #[tokio::test]
    async fn settling_a_message_whose_claim_expired_is_an_error_and_it_is_redelivered() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 5).await;
        let (mailbox, mut rx) = mailbox_on(&channel, None).await;
        mailbox.enqueue(msg("slow")).await.unwrap();
        let delivered = rx.dequeue().await.unwrap();

        // The handler outlived the visibility timeout, so the channel no longer holds the claim.
        clock.advance(VISIBILITY + Duration::from_secs(1));
        let ack = mailbox.ack_message(&delivered).await.unwrap_err();
        assert!(ack.to_string().contains("Failed to ack"), "{ack}");
        assert_eq!(
            pending(&channel).await,
            1,
            "the message is still in the channel"
        );
    }

    #[tokio::test]
    async fn settling_a_message_twice_is_harmless() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 5).await;
        let (mailbox, mut rx) = mailbox_on(&channel, None).await;
        mailbox.enqueue(msg("once")).await.unwrap();
        let delivered = rx.dequeue().await.unwrap();
        finish(&mailbox, &delivered).await;

        mailbox.ack_message(&delivered).await.unwrap();
        mailbox.nack_message(&delivered, None).await.unwrap();
        assert_eq!(
            pending(&channel).await,
            0,
            "the message was acked once and not resurrected"
        );
    }

    #[tokio::test]
    async fn control_messages_have_no_channel_claim_to_settle() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 5).await;
        let (mailbox, mut rx) = mailbox_on(&channel, None).await;
        for kind in ["__DOWN__", "__EXIT__"] {
            mailbox.enqueue(typed("signal", kind)).await.unwrap();
            let signal = rx.dequeue().await.unwrap();
            assert_eq!(signal.message_type, kind);
            mailbox
                .ack_message(&signal)
                .await
                .expect("acking a control message must not touch the channel");
            mailbox
                .nack_message(&signal, Some("failed"))
                .await
                .expect("nor must nacking one");
        }
        // A data message alongside is still settled through the channel.
        mailbox.enqueue(msg("data")).await.unwrap();
        let data = rx.dequeue().await.unwrap();
        finish(&mailbox, &data).await;
        assert_eq!(pending(&channel).await, 0);
    }

    #[tokio::test]
    async fn a_respawned_mailbox_on_the_same_cached_channel_receives_messages() {
        // The node's repository caches one channel per actor, so the actor's next incarnation
        // gets the very channel the previous mailbox used.
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 5).await;
        {
            let (mailbox, mut rx) = mailbox_on(&channel, None).await;
            mailbox.enqueue(msg("before")).await.unwrap();
            let delivered = rx.dequeue().await.unwrap();
            finish(&mailbox, &delivered).await;
            mailbox
                .graceful_shutdown(Some(Duration::from_secs(10)))
                .await
                .unwrap();
        }
        assert!(
            !channel.is_closed(),
            "shutting a mailbox down must not close a channel it was lent"
        );

        let (mailbox, mut rx) = mailbox_on(&channel, None).await;
        mailbox.enqueue(msg("after")).await.unwrap();
        assert_eq!(
            take(&mut rx, 1).await,
            ["after"],
            "the new incarnation receives what it is sent"
        );
    }

    #[tokio::test]
    async fn a_shut_down_mailbox_stops_reading_so_its_successor_is_not_starved() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 5).await;
        // The old incarnation keeps its receiver alive (as a stopping actor task would for a
        // moment) and shuts down; its pump must not claim what the successor is sent.
        let (old, _old_rx) = mailbox_on(&channel, None).await;
        old.graceful_shutdown(Some(Duration::from_secs(10)))
            .await
            .unwrap();

        let (new, mut rx) = mailbox_on(&channel, None).await;
        for i in 0..5 {
            new.enqueue(msg(&format!("m{i}"))).await.unwrap();
        }
        let expected: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
        assert_eq!(take_sorted(&mut rx, 5).await, sorted(expected));
    }

    #[tokio::test]
    async fn a_channel_closed_by_someone_else_makes_enqueue_fail_instead_of_losing_messages() {
        let (dir, clock) = (tempfile::tempdir().unwrap(), Arc::new(ManualClock::new()));
        let channel = channel_on(&db_path(&dir), &clock, 5).await;
        let (mailbox, _rx) = mailbox_on(&channel, None).await;
        channel.close().await.unwrap();

        // Accepted into staging; the writer then finds the channel closed.
        mailbox.enqueue(msg("doomed")).await.unwrap();
        mailbox
            .graceful_shutdown(Some(Duration::from_secs(10)))
            .await
            .unwrap();

        let err = mailbox.enqueue(msg("next")).await.unwrap_err();
        assert!(err.to_string().contains("cannot persist"), "{err}");
    }
}

#[tokio::test]
async fn block_policy_wakes_a_waiting_sender_when_the_durable_pump_frees_a_slot() {
    use plexspaces_channel::mailbox::BackpressureStrategy;
    let path = std::env::temp_dir().join(format!("block-{}.db", ulid::Ulid::new()));
    let mut cfg = file_backed(path.to_str().unwrap());
    cfg.capacity = 1;
    cfg.backpressure_strategy = BackpressureStrategy::BackpressureStrategyBlock as i32;
    // Far above the assertion below: only a wake from the release can finish in time.
    cfg.block_timeout = Some(prost_types::Duration { seconds: 60, nanos: 0 });
    let (mailbox, mut rx) = open(cfg).await;
    let mailbox = std::sync::Arc::new(mailbox);
    mailbox.enqueue(msg("first")).await.unwrap();
    let sender = {
        let mailbox = std::sync::Arc::clone(&mailbox);
        tokio::spawn(async move { mailbox.enqueue(msg("second")).await })
    };
    assert_eq!(take(&mut rx, 1).await, ["first"]);
    tokio::time::timeout(Duration::from_secs(10), sender)
        .await
        .expect("a freed durable slot wakes the blocked sender")
        .unwrap()
        .unwrap();
    assert_eq!(take(&mut rx, 1).await, ["second"]);
    let _ = std::fs::remove_file(path);
}
