// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Decides what backs a mailbox and enforces the persistence rule.
//!
//! # The rule
//! A mailbox is **durable** when it is given a channel to persist into: either an injected
//! channel (for example the node `ChannelRepository`'s channel for an actor with
//! `enable_persistence`) or a `channel_provider` other than in-memory. A durable mailbox promises
//! at-least-once delivery that survives a restart, so its backend must be able to keep that
//! promise: [`ChannelCapabilities`] must say `durable`, `explicit_ack` and `redelivery`.
//! Asking for durability from a backend that cannot provide it is a configuration error
//! ([`MailboxError::PersistenceUnavailable`]) returned when the mailbox is created. A mailbox is
//! never silently downgraded to memory.
//!
//! # Outcome table
//! | `channel_provider` | injected channel | outcome |
//! |--------------------|------------------|---------|
//! | unspecified / in-memory | none | plain in-memory mailbox, no channel at all |
//! | unspecified / in-memory | durable channel | durable mailbox on the injected channel |
//! | unspecified / in-memory | in-memory or best-effort channel | `PersistenceUnavailable` |
//! | durable (SQLite, Postgres, Redis, Kafka, SQS) | none | durable mailbox on a channel created from the config |
//! | durable | durable channel | durable mailbox on the injected channel (it wins over the provider) |
//! | durable | non-durable channel | `PersistenceUnavailable` |
//! | best-effort (UDP, NATS, process group, custom) | any | `PersistenceUnavailable` |
//!
//! A non-durable mailbox never touches a channel: acknowledgements only update its counters (and
//! idempotency records), because there is nothing to redeliver.
//!
//! # Channel ownership
//! A channel the mailbox creates is *owned*: graceful shutdown closes it. An injected channel is
//! *borrowed* and is left open, because the repository that supplied it may hand the same
//! channel to the actor's next incarnation.
//!
//! Channels the mailbox creates itself enable dead-lettering (`<name>:dlq`) where the provider
//! supports it, so a poison message ends in a dead-letter queue instead of being dropped.

use crate::mailbox::config::MailboxSettings;
use crate::mailbox::error::MailboxError;
use crate::{capabilities, create_channel, Channel, ChannelCapabilities};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::channel::v1::{ChannelConfig, ChannelProvider};
use plexspaces_proto::mailbox::v1::MailboxConfig;
use std::sync::Arc;

/// A durable mailbox's channel and the name stamped on persisted messages.
pub(crate) struct DurableBackend {
    pub channel: Arc<dyn Channel>,
    pub name: String,
    pub provider: ChannelProvider,
    /// True when the mailbox created the channel itself. An injected channel belongs to whoever
    /// handed it in (typically the node's `ChannelRepository`, which caches one channel per
    /// actor and gives the same one to the actor's next incarnation), so the mailbox must never
    /// close it: shutting one mailbox down would break every later user of that channel.
    pub owned: bool,
}

/// What stores the mailbox's data messages.
pub(crate) enum Backing {
    /// Process memory only.
    Memory,
    /// A channel that persists and redelivers.
    Durable(DurableBackend),
}

impl Backing {
    /// The provider that effectively backs the mailbox.
    pub(crate) fn provider(&self) -> ChannelProvider {
        match self {
            Backing::Memory => ChannelProvider::ChannelProviderInMemory,
            Backing::Durable(backend) => backend.provider.clone(),
        }
    }
}

/// Resolve the backing per the outcome table in the module docs.
pub(crate) async fn open(
    settings: &MailboxSettings,
    config: &MailboxConfig,
    mailbox_id: &str,
    scope: (&str, &str),
    injected: Option<Arc<dyn Channel>>,
) -> Result<Backing, MailboxError> {
    let default_name = format!("mailbox:{mailbox_id}");
    if let Some(channel) = injected {
        let provider = channel.get_config().provider();
        require_durable(&provider)?;
        let name = Some(channel.get_config().name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or(default_name);
        return Ok(Backing::Durable(DurableBackend {
            channel,
            name,
            provider,
            owned: false,
        }));
    }
    if settings.is_in_memory() {
        return Ok(Backing::Memory);
    }
    require_durable(&settings.provider)?;
    let channel_config = channel_config_for(settings, config, default_name);
    let name = channel_config.name.clone();
    // tenant-source: the mailbox's own tenant and namespace (`scope`), fixed at construction.
    let ctx = RequestContext::new_without_auth(scope.0.to_string(), scope.1.to_string());
    let channel = create_channel(&ctx, channel_config).await.map_err(|e| {
        MailboxError::StorageError(format!("Failed to create channel backend: {e}"))
    })?;
    Ok(Backing::Durable(DurableBackend {
        channel: Arc::from(channel),
        name,
        provider: settings.provider.clone(),
        owned: true,
    }))
}

/// The configured channel, or a default one named after the mailbox.
fn channel_config_for(
    settings: &MailboxSettings,
    config: &MailboxConfig,
    default_name: String,
) -> ChannelConfig {
    let mut channel_config = config.channel_config.clone().unwrap_or_else(|| {
        let dlq = capabilities(settings.provider.clone()).dead_letter;
        ChannelConfig {
            dead_letter_queue: if dlq {
                format!("{default_name}:dlq")
            } else {
                String::new()
            },
            dlq_enabled: dlq,
            name: default_name.clone(),
            provider: settings.provider.clone() as i32,
            capacity: u64::from(config.capacity),
            ..Default::default()
        }
    });
    if channel_config.name.is_empty() {
        channel_config.name = default_name;
    }
    channel_config
}

/// Fail unless `provider` can back at-least-once delivery that survives a restart.
fn require_durable(provider: &ChannelProvider) -> Result<(), MailboxError> {
    let caps = capabilities(provider.clone());
    let missing = missing_capabilities(caps);
    if missing.is_empty() {
        return Ok(());
    }
    Err(MailboxError::PersistenceUnavailable(format!(
        "{provider:?} cannot back a durable mailbox (missing: {}); use a persistent provider such as SQLite, Postgres, Redis, Kafka or SQS",
        missing.join(", ")
    )))
}

fn missing_capabilities(caps: ChannelCapabilities) -> Vec<&'static str> {
    [
        (caps.durable, "durable storage"),
        (caps.explicit_ack, "explicit acknowledgement"),
        (caps.redelivery, "redelivery"),
    ]
    .into_iter()
    .filter_map(|(present, name)| (!present).then_some(name))
    .collect()
}

#[cfg(test)]
mod tests;
