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

//! Creating mailboxes and channels through the locator.

use std::sync::Arc;

use super::ServiceLocatorImpl;

impl ServiceLocatorImpl {
    /// Create a channel with specified configuration
    ///
    /// ## Purpose
    /// Creates a channel using the specified configuration. If backend is 0 (undefined),
    /// uses priority-based backend selection.
    ///
    /// ## Backend Priority (when backend = 0/undefined)
    /// 1. Kafka (if config available)
    /// 2. NATS (if config available)
    /// 3. SQS (if config available)
    /// 4. PostgreSQL (if config available)
    /// 5. Process Group (if ProcessGroupService available) - DEFAULT
    /// 6. In-Memory (explicit only, not default)
    /// 7. Multicast (explicit only)
    ///
    /// ## Arguments
    /// * `config` - Channel configuration
    /// * `ctx` - Request context for tenant isolation
    ///
    /// ## Returns
    /// Created Channel instance with appropriate backend
    ///
    /// ## Errors
    /// Returns error if backend is specified but required config is missing
    pub async fn create_channel(
        &self,
        config: plexspaces_proto::channel::v1::ChannelConfig,
        ctx: &plexspaces_actor::RequestContext,
    ) -> Result<Arc<dyn plexspaces_channel::Channel>, Box<dyn std::error::Error + Send + Sync>>
    {
        self.validate_channel_config(&config)?;

        let channel = plexspaces_channel::create_channel(ctx, config)
            .await
            .map_err(|e| format!("Failed to create channel: {}", e))?;
        Ok(Arc::from(channel))
    }

    /// Validate channel configuration for the specified provider
    fn validate_channel_config(
        &self,
        config: &plexspaces_proto::channel::v1::ChannelConfig,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use plexspaces_proto::channel::v1::ChannelProvider;

        let provider = ChannelProvider::try_from(config.provider)
            .unwrap_or(ChannelProvider::ChannelProviderInMemory);

        match provider {
            ChannelProvider::ChannelProviderKafka => match &config.backend_config {
                Some(plexspaces_proto::channel::v1::channel_config::BackendConfig::Kafka(
                    kafka,
                )) => {
                    if kafka.brokers.is_empty() {
                        return Err("Kafka provider requires brokers configuration".into());
                    }
                }
                _ => return Err("Kafka provider requires kafka config".into()),
            },
            ChannelProvider::ChannelProviderNats => match &config.backend_config {
                Some(plexspaces_proto::channel::v1::channel_config::BackendConfig::Nats(nats)) => {
                    if nats.servers.is_empty() {
                        return Err("NATS provider requires servers configuration".into());
                    }
                }
                _ => return Err("NATS provider requires nats config".into()),
            },
            ChannelProvider::ChannelProviderSqs => match &config.backend_config {
                Some(plexspaces_proto::channel::v1::channel_config::BackendConfig::Sqs(sqs)) => {
                    if sqs.region.is_empty() {
                        return Err("SQS provider requires region configuration".into());
                    }
                }
                _ => return Err("SQS provider requires sqs config".into()),
            },
            ChannelProvider::ChannelProviderRedis => match &config.backend_config {
                Some(plexspaces_proto::channel::v1::channel_config::BackendConfig::Redis(
                    redis,
                )) => {
                    if redis.url.is_empty() {
                        return Err("Redis provider requires url configuration".into());
                    }
                }
                _ => return Err("Redis provider requires redis config".into()),
            },
            // InMemory, ProcessGroup, SQLite, UDP, Postgres don't require config validation
            _ => {}
        }

        Ok(())
    }
}
