// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Mailbox configuration: the public proto defaults and the validated runtime settings.
//!
//! [`mailbox_config_default`] returns the proto `MailboxConfig` callers start from.
//! [`MailboxSettings`] is what a mailbox actually runs with: enum fields decoded once,
//! environment overrides applied, and the channel provider validated. Resolving once at
//! construction keeps proto decoding and environment lookups off the enqueue path.
//!
//! ## Capacity resolution (first non-zero wins)
//! 1. `PLEXSPACES_MAILBOX_MAX_CAPACITY`
//! 2. `config.max_capacity`
//! 3. `PLEXSPACES_MAILBOX_CAPACITY`
//! 4. `config.capacity`
//! 5. 10,000

use crate::mailbox::error::MailboxError;
use plexspaces_proto::channel::v1::ChannelProvider;
use plexspaces_proto::mailbox::v1::{MailboxConfig, OrderingStrategy};
use plexspaces_proto::v1::common::BackpressureStrategy;

const DEFAULT_CAPACITY: usize = 10_000;
/// Wait of a `Block` send when the config sets none: long enough to ride out a burst, short
/// enough that a stuck consumer surfaces as `MailboxFull` instead of a hung caller.
const DEFAULT_BLOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const DEFAULT_RETRY_AFTER_MS: u64 = 100;
const ENV_MAX_CAPACITY: &str = "PLEXSPACES_MAILBOX_MAX_CAPACITY";
const ENV_CAPACITY: &str = "PLEXSPACES_MAILBOX_CAPACITY";
const ENV_RETRY_AFTER_MS: &str = "PLEXSPACES_MAILBOX_RETRY_AFTER_MS";

/// Returns a `MailboxConfig` populated with production defaults: FIFO ordering, in-memory
/// backend, capacity 10,000, and `Error` backpressure.
pub fn mailbox_config_default() -> MailboxConfig {
    MailboxConfig {
        mailbox_type: 0,
        capacity: DEFAULT_CAPACITY as u32,
        backpressure_strategy: BackpressureStrategy::BackpressureStrategyError as i32,
        message_timeout: None,
        enable_priority: false,
        enable_deduplication: false,
        deduplication_window: None,
        ordering_strategy: OrderingStrategy::OrderingFifo as i32,
        channel_provider: 0,
        channel_config: None,
        metadata: std::collections::HashMap::new(),
        max_capacity: 0,
        retry_after_ms: 0,
        idempotency: None,
        block_timeout: None,
    }
}

/// Validated, decoded settings a mailbox runs with.
#[derive(Debug, Clone)]
pub(crate) struct MailboxSettings {
    /// Dequeue order. Never `OrderingStrategyUnspecified` (normalised to FIFO).
    pub ordering: OrderingStrategy,
    /// Full-queue policy. Never `BackpressureStrategyUnspecified` (normalised to `Error`).
    pub backpressure: BackpressureStrategy,
    /// Maximum number of admitted-but-unconsumed data messages. Always at least 1.
    pub capacity: usize,
    /// Back-off hint returned in [`MailboxError::Full`].
    pub retry_after_ms: u64,
    /// Longest a send waits for space under `Block` backpressure.
    pub block_timeout: std::time::Duration,
    /// Channel backend; `InMemory` when the config leaves it unspecified. Replaced by the
    /// provider of an injected channel once the mailbox's backing is resolved.
    pub provider: ChannelProvider,
}

impl MailboxSettings {
    /// Resolve settings from `config`, applying process environment overrides.
    pub(crate) fn resolve(config: &MailboxConfig) -> Result<Self, MailboxError> {
        Self::resolve_with(config, &|name| std::env::var(name).ok())
    }

    /// Resolve with an explicit environment lookup so tests never mutate the process env.
    pub(crate) fn resolve_with(
        config: &MailboxConfig,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, MailboxError> {
        let provider = match config.channel_provider {
            0 => ChannelProvider::ChannelProviderInMemory,
            raw => ChannelProvider::try_from(raw).map_err(|_| {
                MailboxError::InvalidConfig(format!("Invalid channel_provider: {raw}"))
            })?,
        };
        let ordering = match OrderingStrategy::try_from(config.ordering_strategy) {
            Ok(OrderingStrategy::OrderingStrategyUnspecified) | Err(_) => {
                OrderingStrategy::OrderingFifo
            }
            Ok(other) => other,
        };
        let backpressure = match BackpressureStrategy::try_from(config.backpressure_strategy) {
            Ok(BackpressureStrategy::BackpressureStrategyUnspecified) | Err(_) => {
                BackpressureStrategy::BackpressureStrategyError
            }
            Ok(other) => other,
        };
        Ok(Self {
            ordering,
            backpressure,
            capacity: resolve_capacity(config, env),
            retry_after_ms: positive_env(env, ENV_RETRY_AFTER_MS)
                .or((config.retry_after_ms > 0).then_some(config.retry_after_ms))
                .unwrap_or(DEFAULT_RETRY_AFTER_MS),
            block_timeout: config
                .block_timeout
                .as_ref()
                .and_then(|d| std::time::Duration::try_from(d.clone()).ok())
                .filter(|d| !d.is_zero())
                .unwrap_or(DEFAULT_BLOCK_TIMEOUT),
            provider,
        })
    }

    /// True when messages live only in process memory.
    pub(crate) fn is_in_memory(&self) -> bool {
        self.provider == ChannelProvider::ChannelProviderInMemory
    }

    /// True when messages are persisted and redelivered. Every non-in-memory backing is durable:
    /// `persistence::open` refuses providers that cannot persist.
    pub(crate) fn is_durable(&self) -> bool {
        !self.is_in_memory()
    }

    /// Stable backend name used as the bounded `backend` metric label and in stats.
    pub(crate) fn backend_type(&self) -> &'static str {
        match self.provider {
            ChannelProvider::ChannelProviderInMemory => "in_memory",
            ChannelProvider::ChannelProviderRedis => "redis",
            ChannelProvider::ChannelProviderKafka => "kafka",
            ChannelProvider::ChannelProviderSqlite => "sqlite",
            ChannelProvider::ChannelProviderNats => "nats",
            ChannelProvider::ChannelProviderUdp => "udp",
            ChannelProvider::ChannelProviderSqs => "sqs",
            ChannelProvider::ChannelProviderProcessGroup => "process_group",
            ChannelProvider::ChannelProviderPostgres => "postgres",
            ChannelProvider::ChannelProviderCustom => "custom",
        }
    }
}

fn resolve_capacity(config: &MailboxConfig, env: &dyn Fn(&str) -> Option<String>) -> usize {
    positive_env(env, ENV_MAX_CAPACITY)
        .or((config.max_capacity > 0).then_some(config.max_capacity as usize))
        .or_else(|| positive_env(env, ENV_CAPACITY))
        .or((config.capacity > 0).then_some(config.capacity as usize))
        .unwrap_or(DEFAULT_CAPACITY)
}

/// Parse `name` as a strictly positive number; absent, unparsable, or zero yields `None`.
fn positive_env<T>(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<T>
where
    T: std::str::FromStr + PartialOrd + Default,
{
    env(name)?
        .trim()
        .parse::<T>()
        .ok()
        .filter(|n| *n > T::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn defaults_resolve_to_fifo_error_in_memory_10k() {
        let s = MailboxSettings::resolve_with(&mailbox_config_default(), &no_env).unwrap();
        assert_eq!(s.ordering, OrderingStrategy::OrderingFifo);
        assert_eq!(
            s.backpressure,
            BackpressureStrategy::BackpressureStrategyError
        );
        assert_eq!((s.capacity, s.retry_after_ms), (10_000, 100));
        assert!(s.is_in_memory() && !s.is_durable());
        assert_eq!(s.backend_type(), "in_memory");
    }

    #[test]
    fn unspecified_enums_normalise_to_fifo_and_error() {
        let mut c = mailbox_config_default();
        c.ordering_strategy = 0;
        c.backpressure_strategy = 0;
        let s = MailboxSettings::resolve_with(&c, &no_env).unwrap();
        assert_eq!(s.ordering, OrderingStrategy::OrderingFifo);
        assert_eq!(
            s.backpressure,
            BackpressureStrategy::BackpressureStrategyError
        );
    }

    #[test]
    fn invalid_provider_is_rejected() {
        let mut c = mailbox_config_default();
        c.channel_provider = 999;
        assert!(matches!(
            MailboxSettings::resolve_with(&c, &no_env),
            Err(MailboxError::InvalidConfig(_))
        ));
    }

    #[test]
    fn capacity_resolution_order_is_env_max_then_proto_max_then_env_then_proto() {
        let mut c = mailbox_config_default();
        c.capacity = 40;
        assert_eq!(resolve_capacity(&c, &no_env), 40);
        let env_cap = env_of(&[(ENV_CAPACITY, "30")]);
        assert_eq!(resolve_capacity(&c, &env_cap), 30);
        c.max_capacity = 20;
        assert_eq!(resolve_capacity(&c, &env_cap), 20);
        let env_max = env_of(&[(ENV_MAX_CAPACITY, " 10 "), (ENV_CAPACITY, "30")]);
        assert_eq!(resolve_capacity(&c, &env_max), 10);
    }

    #[test]
    fn zero_or_garbage_env_values_are_ignored() {
        let c = mailbox_config_default();
        let env = env_of(&[(ENV_MAX_CAPACITY, "0"), (ENV_CAPACITY, "many")]);
        assert_eq!(resolve_capacity(&c, &env), 10_000);
    }

    #[test]
    fn retry_after_prefers_env_then_proto_then_default() {
        let mut c = mailbox_config_default();
        assert_eq!(
            MailboxSettings::resolve_with(&c, &no_env)
                .unwrap()
                .retry_after_ms,
            100
        );
        c.retry_after_ms = 250;
        assert_eq!(
            MailboxSettings::resolve_with(&c, &no_env)
                .unwrap()
                .retry_after_ms,
            250
        );
        let env = env_of(&[(ENV_RETRY_AFTER_MS, "75")]);
        assert_eq!(
            MailboxSettings::resolve_with(&c, &env)
                .unwrap()
                .retry_after_ms,
            75
        );
    }

    #[test]
    fn durability_classification_follows_provider() {
        let mut c = mailbox_config_default();
        for (provider, durable, name) in [
            (ChannelProvider::ChannelProviderSqlite, true, "sqlite"),
            (ChannelProvider::ChannelProviderRedis, true, "redis"),
            (ChannelProvider::ChannelProviderInMemory, false, "in_memory"),
        ] {
            c.channel_provider = provider as i32;
            let s = MailboxSettings::resolve_with(&c, &no_env).unwrap();
            assert_eq!((s.is_durable(), s.backend_type()), (durable, name));
            assert_eq!(s.is_in_memory(), !durable);
        }
    }
}
