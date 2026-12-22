// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

use super::*;
use crate::mailbox::config::mailbox_config_default;

fn settings(config: &MailboxConfig) -> MailboxSettings {
    MailboxSettings::resolve(config).unwrap()
}

fn config_with(provider: ChannelProvider) -> MailboxConfig {
    MailboxConfig {
        channel_provider: provider as i32,
        ..mailbox_config_default()
    }
}

async fn in_memory_channel() -> Arc<dyn Channel> {
    let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
    let config = ChannelConfig {
        name: "c".into(),
        provider: ChannelProvider::ChannelProviderInMemory as i32,
        ..Default::default()
    };
    Arc::from(create_channel(&ctx, config).await.unwrap())
}

async fn open_with(
    config: &MailboxConfig,
    injected: Option<Arc<dyn Channel>>,
) -> Result<Backing, MailboxError> {
    open(&settings(config), config, "m1", ("t", "ns"), injected).await
}

#[tokio::test]
async fn unspecified_provider_without_a_channel_is_a_plain_memory_mailbox() {
    let backing = open_with(&mailbox_config_default(), None).await.unwrap();
    assert!(matches!(backing, Backing::Memory));
    assert_eq!(backing.provider(), ChannelProvider::ChannelProviderInMemory);
}

#[tokio::test]
async fn an_injected_non_durable_channel_is_a_configuration_error_not_a_silent_downgrade() {
    let channel = in_memory_channel().await;
    let err = open_with(&mailbox_config_default(), Some(channel))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(err, MailboxError::PersistenceUnavailable(_)),
        "{err}"
    );
    assert!(err.to_string().contains("durable storage"), "{err}");
}

#[tokio::test]
async fn best_effort_providers_cannot_back_a_durable_mailbox() {
    use ChannelProvider::*;
    for provider in [
        ChannelProviderUdp,
        ChannelProviderNats,
        ChannelProviderProcessGroup,
        ChannelProviderCustom,
    ] {
        let err = open_with(&config_with(provider.clone()), None)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(err, MailboxError::PersistenceUnavailable(_)),
            "{provider:?}: {err}"
        );
    }
}

#[tokio::test]
async fn an_in_memory_channel_conflicting_with_a_durable_provider_is_an_error() {
    let channel = in_memory_channel().await;
    let err = open_with(
        &config_with(ChannelProvider::ChannelProviderSqlite),
        Some(channel),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(err, MailboxError::PersistenceUnavailable(_)),
        "{err}"
    );
}

#[test]
fn every_persistent_provider_has_the_required_capabilities_and_no_other_does() {
    use ChannelProvider::*;
    for provider in [
        ChannelProviderSqlite,
        ChannelProviderPostgres,
        ChannelProviderRedis,
        ChannelProviderKafka,
        ChannelProviderSqs,
    ] {
        assert!(require_durable(&provider).is_ok(), "{provider:?}");
    }
    for provider in [
        ChannelProvider::ChannelProviderInMemory,
        ChannelProviderUdp,
        ChannelProviderNats,
        ChannelProviderProcessGroup,
        ChannelProviderCustom,
    ] {
        let err = require_durable(&provider).unwrap_err();
        assert!(
            matches!(err, MailboxError::PersistenceUnavailable(_)),
            "{provider:?}: {err}"
        );
    }
}

#[test]
fn default_channels_enable_dead_lettering_only_where_the_provider_supports_it() {
    let sqlite = config_with(ChannelProvider::ChannelProviderSqlite);
    let made = channel_config_for(&settings(&sqlite), &sqlite, "mailbox:a".into());
    assert!(made.dlq_enabled);
    assert_eq!(
        (made.name.as_str(), made.dead_letter_queue.as_str()),
        ("mailbox:a", "mailbox:a:dlq")
    );

    let nats = config_with(ChannelProvider::ChannelProviderNats);
    assert!(!channel_config_for(&settings(&nats), &nats, "mailbox:a".into()).dlq_enabled);
}

#[test]
fn a_supplied_channel_config_keeps_its_settings_and_gains_a_name() {
    let mut config = config_with(ChannelProvider::ChannelProviderSqlite);
    config.channel_config = Some(ChannelConfig {
        dlq_enabled: false,
        ..Default::default()
    });
    let made = channel_config_for(&settings(&config), &config, "mailbox:b".into());
    assert!(!made.dlq_enabled);
    assert_eq!(made.name, "mailbox:b");
}

#[cfg(feature = "mailbox-sqlite")]
mod ownership {
    use super::*;
    use plexspaces_proto::channel::v1::channel_config::BackendConfig;
    use plexspaces_proto::channel::v1::SqliteConfig;

    fn sqlite_channel_config() -> ChannelConfig {
        ChannelConfig {
            name: "owned".into(),
            provider: ChannelProvider::ChannelProviderSqlite as i32,
            backend_config: Some(BackendConfig::Sqlite(SqliteConfig {
                database_path: ":memory:".into(),
                table_name: "channel_messages".into(),
                wal_mode: true,
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_channel_the_mailbox_creates_is_owned_and_one_it_is_lent_is_not() {
        let mut config = config_with(ChannelProvider::ChannelProviderSqlite);
        config.channel_config = Some(sqlite_channel_config());
        let Backing::Durable(created) = open_with(&config, None).await.unwrap() else {
            panic!("durable")
        };
        assert!(
            created.owned,
            "the mailbox made it, so shutdown may close it"
        );

        let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
        let lent: Arc<dyn Channel> =
            Arc::from(create_channel(&ctx, sqlite_channel_config()).await.unwrap());
        let Backing::Durable(borrowed) = open_with(&mailbox_config_default(), Some(lent))
            .await
            .unwrap()
        else {
            panic!("durable")
        };
        assert!(
            !borrowed.owned,
            "its supplier may hand it to the next incarnation"
        );
    }
}
