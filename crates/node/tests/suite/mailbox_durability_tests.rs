// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Mailbox + `DurabilityFacet` coordination.
//!
//! Lives in the node suite because it needs the journaling and facet crates, which depend on the
//! mailbox crate; a mailbox dev-dependency on them would be a cycle. Covers:
//! - durability detection and observability for a SQLite-backed mailbox
//! - graceful shutdown ordering: the mailbox flushes before the facet detaches
//! - recovery: messages staged before a restart are delivered by the reopened mailbox

use plexspaces_channel::mailbox::{
    mailbox_config_default, new_message, Mailbox, MailboxBuilder, MailboxConfig, MailboxReceiver,
};
use plexspaces_facet::Facet;
use plexspaces_journaling::{
    CompressionType, DurabilityFacet, JournalStorage, SqliteJournalStorage,
};
use plexspaces_proto::channel::v1::channel_config::BackendConfig;
use plexspaces_proto::channel::v1::{ChannelConfig, ChannelProvider, SqliteConfig};
use std::sync::Arc;
use std::time::Duration;

const SHUTDOWN_BUDGET: Duration = Duration::from_secs(10);

async fn durable_mailbox(id: &str) -> (Mailbox, MailboxReceiver) {
    MailboxBuilder::new()
        .with_scope("tenant", "ns")
        .with_sqlite(":memory:".to_string())
        .build(id.to_string())
        .await
        .unwrap()
}

async fn durability_facet(journal_path: &str) -> DurabilityFacet {
    let storage: Arc<dyn JournalStorage> =
        Arc::new(SqliteJournalStorage::new(journal_path).await.unwrap());
    let config = serde_json::json!({
        "checkpoint_interval": 100,
        "replay_on_activation": true,
        "cache_side_effects": true,
        "compression": CompressionType::CompressionTypeNone as i32,
        "state_schema_version": 1,
    });
    DurabilityFacet::new(storage, config, 50)
}

fn file_backed_config(mailbox_db: &str) -> MailboxConfig {
    MailboxConfig {
        channel_provider: ChannelProvider::ChannelProviderSqlite as i32,
        channel_config: Some(ChannelConfig {
            name: "recovery-mailbox".to_string(),
            provider: ChannelProvider::ChannelProviderSqlite as i32,
            capacity: 1000,
            backend_config: Some(BackendConfig::Sqlite(SqliteConfig {
                database_path: mailbox_db.to_string(),
                table_name: "channel_messages".to_string(),
                wal_mode: true,
            })),
            ..Default::default()
        }),
        ..mailbox_config_default()
    }
}

#[tokio::test]
async fn mailbox_durability_is_detected_from_the_backend() {
    let (in_memory, _rx) = MailboxBuilder::new()
        .with_in_memory()
        .build("durability-in-memory".to_string())
        .await
        .unwrap();
    assert!(!in_memory.is_durable());
    assert_eq!(in_memory.backend_type(), "in_memory");

    let (durable, _rx) = durable_mailbox("durability-sqlite").await;
    assert!(durable.is_durable());
    assert_eq!(durable.backend_type(), "sqlite");
}

#[tokio::test]
async fn graceful_shutdown_flushes_staged_messages_and_keeps_stats_readable() {
    let (mailbox, _rx) = durable_mailbox("durability-shutdown").await;
    mailbox
        .enqueue(new_message(b"msg1".to_vec()))
        .await
        .unwrap();
    mailbox
        .enqueue(new_message(b"msg2".to_vec()))
        .await
        .unwrap();

    mailbox
        .graceful_shutdown(Some(SHUTDOWN_BUDGET))
        .await
        .unwrap();

    let stats = mailbox.get_stats();
    assert!(stats.is_durable);
    assert_eq!(stats.backend_type, "sqlite");
    assert_eq!(stats.total_enqueued, 2);
}

#[tokio::test]
async fn facet_attaches_to_a_durable_mailbox_and_detaches_after_mailbox_shutdown() {
    let (mailbox, _rx) = durable_mailbox("durability-actor-123").await;
    let mut facet = durability_facet(":memory:").await;
    assert!(
        mailbox.get_stats().is_durable,
        "facet attach requires a durable mailbox"
    );

    facet
        .on_attach(
            "durability-actor-123",
            serde_json::json!({"_tenant_id": "tenant", "_namespace": "ns"}),
        )
        .await
        .unwrap();
    mailbox
        .graceful_shutdown(Some(SHUTDOWN_BUDGET))
        .await
        .unwrap();
    facet.on_detach("durability-actor-123").await.unwrap();
}

#[tokio::test]
async fn reopened_durable_mailbox_delivers_messages_staged_before_the_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox_db = dir.path().join("mailbox.db").to_string_lossy().into_owned();
    let journal_db = dir.path().join("journal.db").to_string_lossy().into_owned();

    {
        let (mailbox, receiver) = Mailbox::new(
            file_backed_config(&mailbox_db),
            "recovery-actor".to_string(),
            "tenant".to_string(),
            "ns".to_string(),
            None,
            None,
        )
        .await
        .unwrap();
        // With no consumer the pump never acks, so rows survive exactly as they do when the
        // consuming actor dies mid-flight.
        drop(receiver);
        let mut facet = durability_facet(&journal_db).await;
        facet
            .on_attach(
                "recovery-actor",
                serde_json::json!({"_tenant_id": "tenant", "_namespace": "ns"}),
            )
            .await
            .unwrap();

        mailbox
            .enqueue(new_message(b"recovery-msg1".to_vec()))
            .await
            .unwrap();
        mailbox
            .enqueue(new_message(b"recovery-msg2".to_vec()))
            .await
            .unwrap();
        mailbox
            .graceful_shutdown(Some(SHUTDOWN_BUDGET))
            .await
            .unwrap();
        facet.on_detach("recovery-actor").await.unwrap();
    }

    let (mailbox, mut receiver) = Mailbox::new(
        file_backed_config(&mailbox_db),
        "recovery-actor".to_string(),
        "tenant".to_string(),
        "ns".to_string(),
        None,
        None,
    )
    .await
    .unwrap();
    let mut facet = durability_facet(&journal_db).await;
    facet
        .on_attach(
            "recovery-actor",
            serde_json::json!({"_tenant_id": "tenant", "_namespace": "ns"}),
        )
        .await
        .unwrap();
    assert!(mailbox.get_stats().is_durable);

    // The SQL backend orders by millisecond timestamps, so compare as a set.
    let mut payloads = vec![
        receiver.dequeue().await.unwrap().payload,
        receiver.dequeue().await.unwrap().payload,
    ];
    payloads.sort();
    assert_eq!(
        payloads,
        vec![b"recovery-msg1".to_vec(), b"recovery-msg2".to_vec()]
    );
}
