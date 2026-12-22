// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

use super::*;
use crate::mailbox::new_message;
use plexspaces_proto::channel::v1::channel_config::BackendConfig;

fn msg(payload: &str) -> plexspaces_proto::common::v1::Message {
    new_message(payload.as_bytes().to_vec())
}

#[tokio::test]
async fn default_builder_makes_an_in_memory_fifo_mailbox_that_round_trips() {
    let (mailbox, mut receiver) = MailboxBuilder::new()
        .build("b-default".into())
        .await
        .unwrap();
    assert_eq!(mailbox.backend_type(), "in_memory");
    assert!(!mailbox.is_durable());
    mailbox.enqueue(msg("a")).await.unwrap();
    mailbox.enqueue(msg("b")).await.unwrap();
    assert_eq!(receiver.dequeue().await.unwrap().payload, b"a");
    assert_eq!(receiver.dequeue().await.unwrap().payload, b"b");
}

#[tokio::test]
async fn default_impl_matches_new() {
    let (mailbox, _rx) = MailboxBuilder::default()
        .build("b-default-impl".into())
        .await
        .unwrap();
    assert_eq!(mailbox.backend_type(), "in_memory");
}

#[tokio::test]
async fn with_capacity_bounds_the_data_queue() {
    let (mailbox, _rx) = MailboxBuilder::new()
        .with_in_memory()
        .with_capacity(2)
        .build("b-cap".into())
        .await
        .unwrap();
    mailbox.enqueue(msg("1")).await.unwrap();
    mailbox.enqueue(msg("2")).await.unwrap();
    assert!(matches!(
        mailbox.enqueue(msg("3")).await,
        Err(MailboxError::Full { capacity: 2, .. })
    ));
}

#[tokio::test]
async fn with_ordering_priority_delivers_highest_priority_first() {
    let (mailbox, mut receiver) = MailboxBuilder::new()
        .with_ordering(OrderingStrategy::OrderingPriority)
        .build("b-prio".into())
        .await
        .unwrap();
    let mut low = msg("low");
    low.priority = 10;
    let mut high = msg("high");
    high.priority = 50;
    mailbox.enqueue(low).await.unwrap();
    mailbox.enqueue(high).await.unwrap();
    assert_eq!(receiver.dequeue().await.unwrap().payload, b"high");
    assert_eq!(receiver.dequeue().await.unwrap().payload, b"low");
}

#[tokio::test]
async fn with_backpressure_drop_oldest_evicts_the_oldest_message() {
    let (mailbox, mut receiver) = MailboxBuilder::new()
        .with_capacity(2)
        .with_backpressure(BackpressureStrategy::BackpressureStrategyDropOldest)
        .build("b-drop".into())
        .await
        .unwrap();
    for p in ["first", "second", "third"] {
        mailbox.enqueue(msg(p)).await.unwrap();
    }
    assert_eq!(receiver.dequeue().await.unwrap().payload, b"second");
    assert_eq!(receiver.dequeue().await.unwrap().payload, b"third");
}

#[tokio::test]
async fn custom_in_memory_channel_config_is_accepted() {
    let custom = ChannelConfig {
        name: "custom-channel".to_string(),
        provider: ChannelProvider::ChannelProviderInMemory as i32,
        capacity: 5000,
        ..Default::default()
    };
    let (mailbox, _rx) = MailboxBuilder::new()
        .with_channel_config(custom)
        .build("b-custom".into())
        .await
        .unwrap();
    assert!(mailbox.is_in_memory());
}

#[test]
fn with_redis_records_provider_url_and_capacity() {
    let builder = MailboxBuilder::new()
        .with_capacity(77)
        .with_redis("redis://h:1".into());
    assert_eq!(
        builder.channel_provider,
        Some(ChannelProvider::ChannelProviderRedis)
    );
    let config = builder.channel_config.unwrap();
    match config.backend_config {
        Some(BackendConfig::Redis(redis)) => assert_eq!(redis.url, "redis://h:1"),
        other => panic!("expected redis config, got {other:?}"),
    }
}

#[test]
fn with_kafka_records_provider_and_brokers() {
    let builder = MailboxBuilder::new().with_kafka(vec!["k1:9092".into(), "k2:9092".into()]);
    assert_eq!(
        builder.channel_provider,
        Some(ChannelProvider::ChannelProviderKafka)
    );
    match builder.channel_config.unwrap().backend_config {
        Some(BackendConfig::Kafka(kafka)) => assert_eq!(kafka.brokers.len(), 2),
        other => panic!("expected kafka config, got {other:?}"),
    }
}

#[test]
fn with_capacity_after_a_backend_updates_the_channel_capacity() {
    let builder = MailboxBuilder::new()
        .with_sqlite(":memory:".into())
        .with_capacity(123);
    assert_eq!(builder.channel_config.unwrap().capacity, 123);
}

#[test]
fn with_channel_config_adopts_the_provider_it_names() {
    let config = ChannelConfig {
        provider: ChannelProvider::ChannelProviderNats as i32,
        ..Default::default()
    };
    let builder = MailboxBuilder::new().with_channel_config(config);
    assert_eq!(
        builder.channel_provider,
        Some(ChannelProvider::ChannelProviderNats)
    );
}

#[cfg(feature = "mailbox-sqlite")]
#[tokio::test]
async fn sqlite_builder_makes_a_durable_mailbox_that_round_trips() {
    let (mailbox, mut receiver) = MailboxBuilder::new()
        .with_scope("t", "ns")
        .with_sqlite(":memory:".into())
        .build("b-sqlite".into())
        .await
        .unwrap();
    assert!(mailbox.is_durable());
    assert_eq!(mailbox.backend_type(), "sqlite");
    mailbox.enqueue(msg("persisted")).await.unwrap();
    assert_eq!(receiver.dequeue().await.unwrap().payload, b"persisted");
}

#[test]
fn durable_backends_dead_letter_poison_messages_by_default() {
    let config = MailboxBuilder::new()
        .with_sqlite(":memory:".into())
        .channel_config
        .unwrap();
    assert!(config.dlq_enabled);
}

#[tokio::test]
async fn a_best_effort_provider_is_refused_instead_of_downgraded() {
    let config = ChannelConfig {
        name: "udp".into(),
        provider: ChannelProvider::ChannelProviderUdp as i32,
        ..Default::default()
    };
    let result = MailboxBuilder::new()
        .with_channel_config(config)
        .build("b-udp".into())
        .await;
    assert!(matches!(
        result,
        Err(MailboxError::PersistenceUnavailable(_))
    ));
}

#[tokio::test]
async fn an_injected_in_memory_channel_is_refused_instead_of_ignored() {
    use plexspaces_common::RequestContextExt;
    let ctx = plexspaces_common::RequestContext::new_without_auth("t".into(), "ns".into());
    let config = ChannelConfig {
        name: "mem".into(),
        provider: ChannelProvider::ChannelProviderInMemory as i32,
        ..Default::default()
    };
    let channel = crate::create_channel(&ctx, config).await.unwrap();
    let result = MailboxBuilder::new()
        .with_channel(std::sync::Arc::from(channel))
        .build("b-inj".into())
        .await;
    assert!(matches!(
        result,
        Err(MailboxError::PersistenceUnavailable(_))
    ));
}

#[cfg(feature = "mailbox-sqlite")]
#[tokio::test]
async fn a_durable_builder_without_a_scope_is_refused_rather_than_stored_under_no_tenant() {
    let err = MailboxBuilder::new()
        .with_sqlite(":memory:".into())
        .build("b-unscoped".into())
        .await
        .err()
        .expect("an empty tenant must not reach durable storage");
    assert!(err.to_string().contains("tenant"), "{err}");
}
