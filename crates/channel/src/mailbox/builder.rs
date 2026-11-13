// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! MailboxBuilder for fluent mailbox configuration
//!
//! Provides a builder pattern for creating mailboxes with different channel backends.
//! Simplifies selection of InMemory, Redis, Kafka, SQLite, or other backends.

use crate::mailbox::{
    mailbox_config_default, BackpressureStrategy, Mailbox, MailboxConfig, MailboxError,
    MailboxReceiver, OrderingStrategy,
};
use plexspaces_proto::channel::v1::{
    ChannelConfig, ChannelProvider, KafkaConfig, RedisConfig, SqliteConfig,
};

/// Builder for creating mailboxes with fluent API
///
/// ## Purpose
/// Simplifies mailbox creation with different channel backends.
/// Provides convenience methods for common configurations.
///
/// ## Examples
/// ```rust,no_run
/// # use plexspaces_channel::mailbox::MailboxBuilder;
/// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
/// // In-memory mailbox (default)
/// let (mailbox, receiver) = MailboxBuilder::new()
///     .with_in_memory()
///     .with_capacity(1000)
///     .build("actor-123".to_string())
///     .await?;
///
/// // SQLite mailbox (durable; ":memory:" for tests, a file path for persistence); a durable
/// // backend needs the tenant and namespace it is stored under
/// let (mailbox, receiver) = MailboxBuilder::new()
///     .with_scope("tenant-1", "default")
///     .with_sqlite("/tmp/mailbox.db".to_string())
///     .build("actor-123".to_string())
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct MailboxBuilder {
    config: MailboxConfig,
    channel_provider: Option<ChannelProvider>,
    channel_config: Option<ChannelConfig>,
    injected_channel: Option<std::sync::Arc<dyn crate::Channel>>,
    tenant_id: String,
    namespace: String,
}

impl MailboxBuilder {
    /// Create a new mailbox builder with default configuration
    ///
    /// ## Defaults
    /// - Channel backend: InMemory
    /// - Capacity: 10000
    /// - Ordering: FIFO
    /// - Backpressure: Error (reject with `MailboxError::Full`)
    pub fn new() -> Self {
        MailboxBuilder {
            config: mailbox_config_default(),
            channel_provider: None, // Will default to InMemory
            channel_config: None,
            injected_channel: None,
            tenant_id: String::new(),
            namespace: String::new(),
        }
    }

    /// Set the tenant and namespace the mailbox belongs to.
    ///
    /// They scope the mailbox's metrics and idempotency keys and, for a durable backend the
    /// builder creates, the channel's storage. A durable backend refuses an empty tenant, so a
    /// builder without this call can only build in-memory mailboxes.
    pub fn with_scope(mut self, tenant_id: impl Into<String>, namespace: impl Into<String>) -> Self {
        self.tenant_id = tenant_id.into();
        self.namespace = namespace.into();
        self
    }

    /// Inject a pre-created channel (e.g., from ChannelRepository) as the mailbox backend.
    ///
    /// When set, the mailbox skips channel creation and uses this channel directly,
    /// enabling durable mailboxes backed by the node's shared DB pool. Injecting a channel asks
    /// for durability: `build` fails with `MailboxError::PersistenceUnavailable` if the channel
    /// cannot persist and redeliver (for example an in-memory channel).
    pub fn with_channel(mut self, channel: std::sync::Arc<dyn crate::Channel>) -> Self {
        self.injected_channel = Some(channel);
        self
    }

    /// Use in-memory channel backend (default)
    ///
    /// Fast, non-persistent mailbox. Messages lost on restart.
    pub fn with_in_memory(mut self) -> Self {
        self.channel_provider = Some(ChannelProvider::ChannelProviderInMemory);
        self
    }

    /// Use Redis channel backend (durable, distributed)
    ///
    /// ## Arguments
    /// * `url` - Redis connection URL (e.g., "redis://localhost:6379")
    pub fn with_redis(mut self, url: String) -> Self {
        self.channel_provider = Some(ChannelProvider::ChannelProviderRedis);

        let redis_config = RedisConfig {
            url,
            stream_key: String::new(), // Will be set from mailbox name
            max_length: 10000,
            claim_timeout: None,
            pool_size: 10,
        };

        let channel_config = ChannelConfig {
            name: String::new(), // Will be set from mailbox_id
            provider: ChannelProvider::ChannelProviderRedis as i32,
            capacity: self.config.capacity as u64,
            dlq_enabled: true,
            backend_config: Some(
                plexspaces_proto::channel::v1::channel_config::BackendConfig::Redis(redis_config),
            ),
            ..Default::default()
        };

        self.channel_config = Some(channel_config);
        self
    }

    /// Use Kafka channel backend (durable, high-throughput)
    ///
    /// ## Arguments
    /// * `brokers` - Kafka broker addresses (e.g., vec!["localhost:9092"])
    pub fn with_kafka(mut self, brokers: Vec<String>) -> Self {
        self.channel_provider = Some(ChannelProvider::ChannelProviderKafka);

        let kafka_config = KafkaConfig {
            brokers,
            topic: String::new(), // Will be set from mailbox name
            consumer_group: String::new(),
            partitions: 1,
            replication_factor: 1,
            compression: 0, // COMPRESSION_TYPE_NONE
            acks: 1,        // PRODUCER_ACKS_LEADER
            batch_size: 16384,
            linger_ms: None,
        };

        let channel_config = ChannelConfig {
            name: String::new(), // Will be set from mailbox_id
            provider: ChannelProvider::ChannelProviderKafka as i32,
            capacity: self.config.capacity as u64,
            dlq_enabled: true,
            backend_config: Some(
                plexspaces_proto::channel::v1::channel_config::BackendConfig::Kafka(kafka_config),
            ),
            ..Default::default()
        };

        self.channel_config = Some(channel_config);
        self
    }

    /// Use SQLite channel backend (durable, for testing)
    ///
    /// ## Arguments
    /// * `database_path` - SQLite database path (":memory:" for in-memory, file path for persistent)
    pub fn with_sqlite(mut self, database_path: String) -> Self {
        self.channel_provider = Some(ChannelProvider::ChannelProviderSqlite);

        let sqlite_config = SqliteConfig {
            database_path,
            table_name: "channel_messages".to_string(),
            wal_mode: true,
        };

        let channel_config = ChannelConfig {
            name: String::new(), // Will be set from mailbox_id
            provider: ChannelProvider::ChannelProviderSqlite as i32,
            capacity: self.config.capacity as u64,
            dlq_enabled: true,
            backend_config: Some(
                plexspaces_proto::channel::v1::channel_config::BackendConfig::Sqlite(sqlite_config),
            ),
            ..Default::default()
        };

        self.channel_config = Some(channel_config);
        self
    }

    /// Set mailbox capacity
    ///
    /// ## Arguments
    /// * `capacity` - Maximum number of queued data messages (0 = use the default, 10,000)
    pub fn with_capacity(mut self, capacity: u32) -> Self {
        self.config.capacity = capacity;
        // Update channel_config capacity if it exists
        if let Some(ref mut ch_config) = self.channel_config {
            ch_config.capacity = capacity as u64;
        }
        self
    }

    /// Set ordering strategy
    ///
    /// ## Arguments
    /// * `strategy` - OrderingStrategy enum value
    pub fn with_ordering(mut self, strategy: OrderingStrategy) -> Self {
        self.config.ordering_strategy = strategy as i32;
        self
    }

    /// Set backpressure strategy
    ///
    /// ## Arguments
    /// * `strategy` - BackpressureStrategy enum value
    pub fn with_backpressure(mut self, strategy: BackpressureStrategy) -> Self {
        self.config.backpressure_strategy = strategy as i32;
        self
    }

    /// Set custom channel configuration
    ///
    /// ## Arguments
    /// * `config` - ChannelConfig for advanced configuration
    pub fn with_channel_config(mut self, config: ChannelConfig) -> Self {
        self.channel_config = Some(config);
        // Update backend from channel config
        if let Ok(backend) =
            ChannelProvider::try_from(self.channel_config.as_ref().unwrap().provider)
        {
            self.channel_provider = Some(backend);
        }
        self
    }

    /// Build the mailbox
    ///
    /// ## Arguments
    /// * `mailbox_id` - Unique identifier for this mailbox (used as channel name)
    ///
    /// ## Returns
    /// `Ok(Mailbox)` on success, `Err(MailboxError)` if channel backend is unavailable
    ///
    /// ## Errors
    /// - `MailboxError::InvalidConfig`: Invalid channel backend or configuration
    /// - `MailboxError::PersistenceUnavailable`: durability requested from a backend that cannot
    ///   provide it
    /// - `MailboxError::StorageError`: Channel backend initialization failed
    pub async fn build(self, mailbox_id: String) -> Result<(Mailbox, MailboxReceiver), MailboxError> {
        // Set channel backend in config if specified
        let mut config = self.config;
        if let Some(backend) = self.channel_provider {
            config.channel_provider = backend as i32;
        }

        // Update channel config name if provided
        if let Some(mut ch_config) = self.channel_config {
            if ch_config.name.is_empty() {
                ch_config.name = format!("mailbox:{}", mailbox_id);
            }
            if ch_config.dlq_enabled && ch_config.dead_letter_queue.is_empty() {
                ch_config.dead_letter_queue = format!("{}:dlq", ch_config.name);
            }
            // Update Redis/Kafka stream/topic name if empty
            match &mut ch_config.backend_config {
                Some(plexspaces_proto::channel::v1::channel_config::BackendConfig::Redis(
                    redis_cfg,
                )) => {
                    if redis_cfg.stream_key.is_empty() {
                        redis_cfg.stream_key = format!("mailbox:{}", mailbox_id);
                    }
                }
                Some(plexspaces_proto::channel::v1::channel_config::BackendConfig::Kafka(
                    kafka_cfg,
                )) => {
                    if kafka_cfg.topic.is_empty() {
                        kafka_cfg.topic = format!("mailbox:{}", mailbox_id);
                    }
                }
                _ => {}
            }
            config.channel_config = Some(ch_config);
        }

        // Create mailbox (injected_channel overrides DB-backed channel creation when set)
        Mailbox::new(config, mailbox_id, self.tenant_id, self.namespace, None, self.injected_channel).await
    }
}

impl Default for MailboxBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
