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

//! Channel trait (with the queue contract), capabilities and error types

use crate::scope::ChannelScope;
use async_trait::async_trait;
use futures::stream::BoxStream;
use plexspaces_common::RequestContext;
use plexspaces_proto::channel::v1::{
    ChannelConfig, ChannelErrorCode, ChannelProvider, ChannelStats, DeliveryGuarantee,
};
use plexspaces_proto::common::v1::Message;
use std::time::Duration;
use thiserror::Error;

/// Errors that can occur during channel operations
#[derive(Error, Debug)]
pub enum ChannelError {
    /// Channel is full (bounded channels only)
    #[error("Channel full: {0}")]
    ChannelFull(String),

    /// Channel is closed
    #[error("Channel closed: {0}")]
    ChannelClosed(String),

    /// Timeout waiting for operation
    #[error("Operation timeout: {0}")]
    Timeout(String),

    /// Message not found
    #[error("Message not found: {0}")]
    MessageNotFound(String),

    /// Invalid configuration
    #[error("Invalid configuration: {0}")]
    InvalidConfiguration(String),

    /// Backend-specific error
    #[error("Backend error: {0}")]
    BackendError(String),

    /// Serialization/deserialization error
    #[error("Serialization error: {0}")]
    SerializationError(String),

    /// Internal error
    #[error("Internal error: {0}")]
    InternalError(String),

    /// The backend does not implement the requested capability (see [`ChannelCapabilities`])
    #[error("Not supported: {0}")]
    NotSupported(String),
}

impl ChannelError {
    /// Returns the proto error code for this error variant.
    pub fn code(&self) -> ChannelErrorCode {
        match self {
            ChannelError::ChannelFull(_) => ChannelErrorCode::ChannelErrorFull,
            ChannelError::ChannelClosed(_) => ChannelErrorCode::ChannelErrorClosed,
            ChannelError::Timeout(_) => ChannelErrorCode::ChannelErrorTimeout,
            ChannelError::MessageNotFound(_) => ChannelErrorCode::ChannelErrorMessageNotFound,
            ChannelError::InvalidConfiguration(_) => {
                ChannelErrorCode::ChannelErrorInvalidConfiguration
            }
            ChannelError::NotSupported(_) => ChannelErrorCode::ChannelErrorNotSupported,
            ChannelError::BackendError(_)
            | ChannelError::SerializationError(_)
            | ChannelError::InternalError(_) => ChannelErrorCode::ChannelErrorInternal,
        }
    }

    /// The message a caller may see: backend text can carry hosts, paths or credentials, so
    /// an internal failure is just "Internal error".
    pub fn caller_message(&self) -> String {
        match self.code() {
            ChannelErrorCode::ChannelErrorInternal => "Internal error".to_string(),
            _ => self.to_string(),
        }
    }
}

impl From<ChannelError> for plexspaces_common::channel_service::ChannelServiceError {
    fn from(error: ChannelError) -> Self {
        // The one place a backend failure is turned into a caller-safe error, so the detail
        // is logged exactly once.
        if error.code() == ChannelErrorCode::ChannelErrorInternal {
            tracing::error!(error = %error, "channel backend failure");
        }
        Self::new(error.code(), error.caller_message())
    }
}

/// Result type for channel operations
pub type ChannelResult<T> = Result<T, ChannelError>;

const DEFAULT_MAX_RETRIES: u32 = 3;

/// Visibility timeout used when `ChannelConfig.visibility_timeout` is unset.
pub const DEFAULT_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(30);

/// Smallest accepted visibility timeout.
pub const MIN_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(1);

/// Largest accepted visibility timeout (the SQS limit of 12 hours).
pub const MAX_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);

/// How long a received message stays claimed, from `ChannelConfig.visibility_timeout`.
///
/// Unset (or zero) selects [`DEFAULT_VISIBILITY_TIMEOUT`].
///
/// ## Errors
/// - [`ChannelError::InvalidConfiguration`]: negative, below [`MIN_VISIBILITY_TIMEOUT`] or above
///   [`MAX_VISIBILITY_TIMEOUT`]
pub fn visibility_timeout_from_config(config: &ChannelConfig) -> ChannelResult<Duration> {
    let Some(proto) = config.visibility_timeout.as_ref() else {
        return Ok(DEFAULT_VISIBILITY_TIMEOUT);
    };
    if proto.seconds == 0 && proto.nanos == 0 {
        return Ok(DEFAULT_VISIBILITY_TIMEOUT);
    }
    let timeout = u64::try_from(proto.seconds)
        .ok()
        .zip(u32::try_from(proto.nanos).ok())
        .map(|(seconds, nanos)| Duration::new(seconds, nanos))
        .filter(|t| (MIN_VISIBILITY_TIMEOUT..=MAX_VISIBILITY_TIMEOUT).contains(t));
    timeout.ok_or_else(|| {
        ChannelError::InvalidConfiguration(format!(
            "visibility_timeout must be between {MIN_VISIBILITY_TIMEOUT:?} and \
             {MAX_VISIBILITY_TIMEOUT:?}"
        ))
    })
}

/// Extract max retry attempts from a ChannelConfig's retry_policy.
pub fn max_retries_from_config(config: &ChannelConfig) -> u32 {
    config
        .retry_policy
        .as_ref()
        .map(|p| p.max_attempts)
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_RETRIES)
}

/// Core channel trait for extensible messaging
///
/// ## Purpose
/// Defines the common interface for all channel implementations, enabling
/// pluggable backends (InMemory, Redis, Kafka) with consistent API.
///
/// ## Design Decisions
/// - **Async**: All operations are async for non-blocking I/O
/// - **Generic Backend**: Implementations can use any transport (memory, network, disk)
/// - **Proto-Based**: All types come from channel.proto for RPC compatibility
///
/// ## Queue contract
/// Every provider with [`ChannelCapabilities::explicit_ack`] implements the same
/// claim/ack/nack protocol (SQS and RabbitMQ style), so consumers behave identically on
/// in-memory, SQL, Redis, SQS and (with the limits in its docs) Kafka channels:
///
/// | Step | Effect |
/// |------|--------|
/// | `receive` / `try_receive` | **Claims** each returned message for the channel's visibility timeout ([`visibility_timeout_from_config`]). A claimed message is invisible to every other consumer, so any number of competing consumers may read one channel (where [`ChannelCapabilities::competing_consumers`]). |
/// | `ack` | Deletes the message. |
/// | `nack(requeue = true)` | The message is visible again at once (after `delay` where supported) with `delivery_count + 1`. |
/// | `nack(requeue = false)` | Dead-letters the message when `dlq_enabled`, otherwise drops it (counted in the `dropped` outcome). |
/// | claim not settled in time | When the visibility timeout expires the message becomes visible again with `delivery_count + 1`. |
/// | retry budget | A nack or expiry of a message already delivered `max_retries_from_config` times dead-letters (or drops) it instead of redelivering. |
/// | `ack` / `nack` without a live claim | [`ChannelError::MessageNotFound`]: the id is unknown, was already settled, or its claim expired. Acting on an expired claim fails even if nobody re-claimed the message, so the outcome never depends on timing luck. |
///
/// `delivery_count` of a received message is the number of earlier deliveries that were nacked
/// or expired (0 on the first delivery). Ordering is best-effort FIFO: messages are claimed in
/// send order and a redelivered message returns to its original position where the provider
/// allows it.
///
/// ### At-least-once means idempotent consumers
/// A consumer that finishes its work but crashes (or is slower than the visibility timeout)
/// before `ack` sees the message again, and a late `ack` or `nack` from a consumer whose claim
/// was re-claimed by another acts on the new claim. No message is lost, but any message may be
/// delivered more than once: handlers must be idempotent (key side effects on the message id
/// or `idempotency_key`).
///
/// ### In-memory channels and `delivery`
/// An in-memory channel claims only when its config asks for
/// `DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce`; with the default (at-most-once) `receive` consumes the
/// message and `ack`/`nack` are no-ops.
///
/// ## Invariants
/// - Channel name must be unique within a node
/// - Messages are delivered according to configured guarantees
/// - Closed channels reject new messages but can drain existing ones
#[async_trait]
pub trait Channel: Send + Sync {
    /// Send a message to the channel
    ///
    /// ## Arguments
    /// * `message` - Message to send with payload and metadata
    ///
    /// ## Returns
    /// `Ok(message_id)` on success
    ///
    /// ## Errors
    /// - [`ChannelError::ChannelFull`]: Bounded channel at capacity
    /// - [`ChannelError::ChannelClosed`]: Channel has been closed
    /// - [`ChannelError::Timeout`]: Send timeout exceeded
    /// - [`ChannelError::BackendError`]: Backend-specific failure
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_channel::*;
    /// # use plexspaces_proto::channel::v1::*;
    /// # use plexspaces_proto::common::v1::Message;
    /// # async fn example(channel: &dyn Channel) -> ChannelResult<()> {
    /// let msg = Message {
    ///     id: ulid::Ulid::new().to_string(),
    ///     channel: "work-queue".to_string(),
    ///     payload: b"task data".to_vec(),
    ///     ..Default::default()
    /// };
    /// let msg_id = channel.send(msg).await?;
    /// # Ok(())
    /// # }
    /// ```
    async fn send(&self, message: Message) -> ChannelResult<String>;

    /// Receive messages from the channel (blocking until available)
    ///
    /// On channels with [`ChannelCapabilities::explicit_ack`] every returned message is
    /// **claimed**: invisible to other consumers until it is acked, nacked, or the visibility
    /// timeout expires and it is redelivered (see the queue contract on [`Channel`]).
    ///
    /// ## Arguments
    /// * `max_messages` - Maximum number of messages to receive (1 for single message)
    ///
    /// ## Returns
    /// Vector of claimed messages (may be empty if timeout)
    ///
    /// ## Errors
    /// - [`ChannelError::ChannelClosed`]: Channel has been closed
    /// - [`ChannelError::Timeout`]: Receive timeout exceeded
    /// - [`ChannelError::BackendError`]: Backend-specific failure
    ///
    /// ## Performance
    /// Blocks until at least one message available or timeout. Use `try_receive`
    /// for non-blocking operation.
    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>>;

    /// Try to receive messages without blocking
    ///
    /// Claims the returned messages exactly like [`Channel::receive`].
    ///
    /// ## Arguments
    /// * `max_messages` - Maximum number of messages to receive
    ///
    /// ## Returns
    /// Vector of messages (empty if none available)
    ///
    /// ## Performance
    /// Non-blocking, returns immediately with available messages.
    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>>;

    /// Subscribe to channel messages (streaming, for pub/sub pattern)
    ///
    /// ## Arguments
    /// * `consumer_group` - Optional consumer group for load-balanced consumption
    ///
    /// ## Returns
    /// Stream of messages that can be consumed asynchronously
    ///
    /// ## Examples
    /// ```rust
    /// # use plexspaces_channel::*;
    /// # use futures::StreamExt;
    /// # async fn example(channel: &dyn Channel) -> ChannelResult<()> {
    /// let mut stream = channel.subscribe(None).await?;
    /// while let Some(msg) = stream.next().await {
    ///     println!("Received: {:?}", msg);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    async fn subscribe(
        &self,
        consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, Message>>;

    /// Publish a message to all subscribers (pub/sub pattern)
    ///
    /// ## Arguments
    /// * `message` - Message to publish
    ///
    /// ## Returns
    /// Number of subscribers that received the message
    ///
    /// ## Design Notes
    /// Unlike `send`, publish delivers to ALL subscribers, not just one consumer.
    async fn publish(&self, message: Message) -> ChannelResult<u32>;

    /// Acknowledge message processing (for at-least-once delivery)
    ///
    /// ## Arguments
    /// * `message_id` - ID of the received message to acknowledge
    ///
    /// ## Returns
    /// `Ok(())` if the message was deleted
    ///
    /// ## Design Notes
    /// Deletes the message. Messages not acknowledged within the visibility timeout are
    /// redelivered, so consumers must be idempotent.
    ///
    /// ## Errors
    /// - [`ChannelError::MessageNotFound`]: no live claim for `message_id` (unknown, already
    ///   settled, or the claim expired)
    /// - [`ChannelError::NotSupported`]: the backend has no per-message acknowledgement
    ///   (`ChannelCapabilities::explicit_ack` is false) and cannot make `ack` meaningful.
    ///   In-memory channels configured for at-most-once delivery accept `ack` as a no-op.
    async fn ack(&self, message_id: &str) -> ChannelResult<()>;

    /// Negative acknowledge (requeue message for retry)
    ///
    /// ## Arguments
    /// * `message_id` - ID of message to nack
    /// * `requeue` - Whether to requeue message (true) or dead-letter it (false; dropped when
    ///   `dlq_enabled` is off). A requeue past the retry budget dead-letters as well.
    /// * `delay` - Optional delay before the message becomes eligible for re-delivery.
    ///   When set, the backend stores `visible_at = now + delay` and the dequeue query
    ///   skips the message until that timestamp is reached. Backends whose
    ///   [`ChannelCapabilities::delayed_redelivery`] is false ignore this parameter.
    ///
    /// ## Errors
    /// - [`ChannelError::MessageNotFound`]: no live claim for `message_id`
    /// - [`ChannelError::NotSupported`]: `requeue` is false (dead-letter) or true on a backend
    ///   that cannot redeliver or dead-letter (see [`capabilities`]).
    async fn nack(&self, message_id: &str, requeue: bool, delay: Option<Duration>) -> ChannelResult<()>;

    /// Make every deferred, unclaimed message visible now and return how many were moved.
    ///
    /// Used when a retry's backoff no longer applies (a destination node became reachable). A
    /// claimed (in-flight) message is never touched, so a delivery in progress is not disturbed.
    ///
    /// ## Errors
    /// - [`ChannelError::NotSupported`]: the backend has no deferral to clear
    ///   ([`ChannelCapabilities::expedite`] is false). Required, not defaulted: a default
    ///   `Ok(0)` would be indistinguishable from "nothing was deferred".
    async fn expedite(&self) -> ChannelResult<u64>;

    /// Get channel statistics
    ///
    /// ## Returns
    /// Channel metrics (message counts, throughput, latency)
    async fn get_stats(&self) -> ChannelResult<ChannelStats>;

    /// Close the channel (stop accepting new messages)
    ///
    /// ## Returns
    /// `Ok(())` if closed successfully
    ///
    /// ## Design Notes
    /// After closing, `send` will fail but `receive` can still drain existing messages.
    async fn close(&self) -> ChannelResult<()>;

    /// Check if channel is closed
    fn is_closed(&self) -> bool;

    /// Get channel configuration
    fn get_config(&self) -> &ChannelConfig;
}

/// What a backend can do beyond send and receive.
///
/// ## Purpose
/// Makes backend limits explicit. [`create_channel`] rejects configurations that request a
/// capability the provider lacks, and backends return [`ChannelError::NotSupported`] when a
/// caller uses one anyway, so nothing is silently ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelCapabilities {
    /// A message sent before any consumer exists is retained for the first consumer (queue
    /// semantics). When false the channel is live fan-out: only consumers subscribed at send
    /// time see a message.
    pub queued: bool,
    /// Received messages stay in flight until [`Channel::ack`]ed and are redelivered otherwise.
    pub explicit_ack: bool,
    /// Any number of consumers may read one channel concurrently; a claimed message goes to
    /// exactly one of them at a time.
    pub competing_consumers: bool,
    /// A claim that is neither acked nor nacked expires after the visibility timeout and the
    /// message is redelivered. When false, only a restart of the consumer redelivers.
    pub claim_expiry: bool,
    /// [`Channel::nack`] can redeliver the message (`requeue = true`).
    pub redelivery: bool,
    /// [`Channel::nack`] can move the message to a dead-letter queue (`requeue = false`).
    pub dead_letter: bool,
    /// [`Channel::nack`] honours the redelivery `delay`.
    pub delayed_redelivery: bool,
    /// [`Channel::expedite`] can make deferred messages visible at once. Implies
    /// `delayed_redelivery`; the outbox relay requires it.
    pub expedite: bool,
    /// [`Channel::subscribe`] and [`Channel::publish`] are implemented.
    pub publish_subscribe: bool,
    /// Messages survive a restart of the process that sent them.
    pub durable: bool,
}

// Capability table, one const per provider family. Each row is spelled out in full (no
// builder or shared base beyond `NONE`) because the differences between rows are the
// semantics; deduplicating them would hide which provider lacks which guarantee.
const NONE: ChannelCapabilities = ChannelCapabilities {
    queued: false,
    explicit_ack: false,
    competing_consumers: false,
    claim_expiry: false,
    redelivery: false,
    dead_letter: false,
    delayed_redelivery: false,
    expedite: false,
    publish_subscribe: false,
    durable: false,
};

const IN_MEMORY: ChannelCapabilities = ChannelCapabilities {
    queued: true,
    explicit_ack: true,
    competing_consumers: true,
    claim_expiry: true,
    redelivery: true,
    dead_letter: true,
    delayed_redelivery: true,
    expedite: true,
    publish_subscribe: true,
    ..NONE
};

/// Live fan-out transports: only publish/subscribe.
const FAN_OUT: ChannelCapabilities = ChannelCapabilities {
    publish_subscribe: true,
    ..NONE
};

const SQL: ChannelCapabilities = ChannelCapabilities {
    queued: true,
    explicit_ack: true,
    competing_consumers: true,
    claim_expiry: true,
    redelivery: true,
    dead_letter: true,
    delayed_redelivery: true,
    expedite: true,
    durable: true,
    ..NONE
};

const REDIS: ChannelCapabilities = ChannelCapabilities {
    queued: true,
    explicit_ack: true,
    competing_consumers: true,
    claim_expiry: true,
    redelivery: true,
    dead_letter: true,
    publish_subscribe: true,
    durable: true,
    ..NONE
};

/// One consumer per topic: partitions are assigned manually and unacked records are
/// redelivered when the consumer restarts, not on a timeout.
const KAFKA: ChannelCapabilities = ChannelCapabilities {
    queued: true,
    explicit_ack: true,
    redelivery: true,
    dead_letter: true,
    publish_subscribe: true,
    durable: true,
    ..NONE
};

const SQS: ChannelCapabilities = ChannelCapabilities {
    queued: true,
    explicit_ack: true,
    competing_consumers: true,
    claim_expiry: true,
    redelivery: true,
    dead_letter: true,
    delayed_redelivery: true,
    durable: true,
    ..NONE
};

/// Capabilities of `provider`.
pub fn capabilities(provider: ChannelProvider) -> ChannelCapabilities {
    use ChannelProvider::*;
    match provider {
        ChannelProviderInMemory => IN_MEMORY,
        ChannelProviderUdp | ChannelProviderNats | ChannelProviderProcessGroup
        | ChannelProviderCustom => FAN_OUT,
        ChannelProviderSqlite | ChannelProviderPostgres => SQL,
        ChannelProviderRedis => REDIS,
        ChannelProviderKafka => KAFKA,
        ChannelProviderSqs => SQS,
    }
}

/// Rejects configurations the provider cannot honour.
fn validate_config(config: &ChannelConfig) -> ChannelResult<()> {
    if config.name.is_empty() {
        return Err(ChannelError::InvalidConfiguration(
            "channel name must not be empty".to_string(),
        ));
    }
    let caps = capabilities(config.provider());
    if config.dlq_enabled && !caps.dead_letter {
        return Err(ChannelError::InvalidConfiguration(format!(
            "{:?} channels cannot dead-letter messages; unset dlq_enabled",
            config.provider()
        )));
    }
    if config.dlq_enabled && config.dead_letter_queue.is_empty() {
        return Err(ChannelError::InvalidConfiguration(
            "dlq_enabled requires dead_letter_queue to name the dead-letter queue".to_string(),
        ));
    }
    visibility_timeout_from_config(config)?;
    if config.delivery() == DeliveryGuarantee::DeliveryGuaranteeExactlyOnce {
        return Err(ChannelError::InvalidConfiguration(
            "exactly-once delivery is not implemented by any channel backend".to_string(),
        ));
    }
    Ok(())
}

/// Builds the backend for `$feature` or reports that the feature is disabled.
macro_rules! feature_backend {
    ($feature:literal, $name:literal, $build:expr) => {{
        #[cfg(feature = $feature)]
        {
            Ok(Box::new($build.await?) as Box<dyn Channel>)
        }
        #[cfg(not(feature = $feature))]
        {
            Err(ChannelError::InvalidConfiguration(format!(
                "{} backend not enabled. Enable the '{}' feature.",
                $name, $feature
            )))
        }
    }};
}

/// Creates a channel for the tenant and namespace of `ctx`.
///
/// ## Purpose
/// Factory function for creating channel instances based on configuration. Backend names
/// (Redis keys, topics, subjects, queues, SQL rows) are derived from the scope of `ctx`
/// and the channel name, so channels of different tenants or namespaces never share state.
///
/// ## Arguments
/// * `ctx` - Request context supplying tenant and namespace
/// * `config` - Channel configuration specifying backend and parameters
///
/// ## Returns
/// Boxed channel implementation
///
/// ## Errors
/// - [`ChannelError::InvalidConfiguration`]: Invalid backend or parameters, or a requested
///   capability (dead-lettering, exactly-once) the provider does not have
/// - [`ChannelError::BackendError`]: Backend initialization failed
///
/// ## Examples
/// ```rust,no_run
/// # use plexspaces_channel::*;
/// # use plexspaces_common::{RequestContext, RequestContextExt};
/// # use plexspaces_proto::channel::v1::*;
/// # async fn example() -> ChannelResult<()> {
/// let ctx = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
/// let config = ChannelConfig {
///     name: "my-channel".to_string(),
///     provider: ChannelProvider::ChannelProviderInMemory as i32,
///     capacity: 100,
///     ..Default::default()
/// };
/// let channel = create_channel(&ctx, config).await?;
/// # Ok(())
/// # }
/// ```
pub async fn create_channel(
    ctx: &RequestContext,
    config: ChannelConfig,
) -> ChannelResult<Box<dyn Channel>> {
    validate_config(&config)?;
    let scope = ChannelScope::from_context(ctx)?;
    match config.provider() {
        ChannelProvider::ChannelProviderInMemory => {
            Ok(Box::new(crate::InMemoryChannel::new(&scope, config).await?))
        }
        ChannelProvider::ChannelProviderRedis => {
            feature_backend!("redis-backend", "Redis", crate::RedisChannel::new(&scope, config))
        }
        ChannelProvider::ChannelProviderKafka => {
            feature_backend!("kafka-backend", "Kafka", crate::KafkaChannel::new(&scope, config))
        }
        ChannelProvider::ChannelProviderNats => {
            feature_backend!("nats-backend", "NATS", crate::NatsChannel::new(&scope, config))
        }
        ChannelProvider::ChannelProviderSqlite => {
            feature_backend!("sqlite-backend", "SQLite", crate::SqlChannel::open_sqlite(&scope, config))
        }
        ChannelProvider::ChannelProviderSqs => {
            feature_backend!("sqs-backend", "SQS", crate::SQSChannel::new(&scope, config))
        }
        ChannelProvider::ChannelProviderUdp => {
            feature_backend!("udp-backend", "UDP", crate::UdpChannel::new(&scope, config))
        }
        ChannelProvider::ChannelProviderProcessGroup => Err(ChannelError::InvalidConfiguration(
            "ProcessGroup channels need a ProcessGroupService; use ProcessGroupChannel::new()"
                .to_string(),
        )),
        ChannelProvider::ChannelProviderPostgres => Err(ChannelError::InvalidConfiguration(
            "PostgreSQL channels share the node's pool; obtain them from the SQL ChannelRepository"
                .to_string(),
        )),
        ChannelProvider::ChannelProviderCustom => Err(ChannelError::InvalidConfiguration(
            "Custom backend requires manual instantiation".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::RequestContextExt;
    use plexspaces_proto::channel::v1::OrderingGuarantee;

    fn ctx() -> RequestContext {
        RequestContext::new_without_auth("tenant".to_string(), "ns".to_string())
    }

    fn in_memory(name: &str) -> ChannelConfig {
        ChannelConfig {
            name: name.to_string(),
            provider: ChannelProvider::ChannelProviderInMemory as i32,
            capacity: 10,
            delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
            ordering: OrderingGuarantee::OrderingGuaranteeFifo as i32,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn creates_in_memory_channel() {
        let channel = create_channel(&ctx(), in_memory("test-channel")).await.unwrap();
        assert!(!channel.is_closed());
    }

    #[tokio::test]
    async fn rejects_dead_lettering_on_a_provider_without_it() {
        let config = ChannelConfig {
            provider: ChannelProvider::ChannelProviderUdp as i32,
            dlq_enabled: true,
            dead_letter_queue: "dlq".to_string(),
            ..in_memory("q")
        };
        let err = create_channel(&ctx(), config).await.err().unwrap();
        assert!(matches!(err, ChannelError::InvalidConfiguration(m) if m.contains("dead-letter")));
    }

    #[tokio::test]
    async fn rejects_dlq_without_a_queue_name_exactly_once_and_empty_names() {
        let sqlite = ChannelConfig {
            provider: ChannelProvider::ChannelProviderSqlite as i32,
            dlq_enabled: true,
            ..in_memory("q")
        };
        assert!(matches!(
            validate_config(&sqlite),
            Err(ChannelError::InvalidConfiguration(m)) if m.contains("dead_letter_queue")
        ));
        let exactly_once = ChannelConfig {
            delivery: DeliveryGuarantee::DeliveryGuaranteeExactlyOnce as i32,
            ..in_memory("q")
        };
        assert!(matches!(
            validate_config(&exactly_once),
            Err(ChannelError::InvalidConfiguration(m)) if m.contains("exactly-once")
        ));
        assert!(matches!(
            validate_config(&in_memory("")),
            Err(ChannelError::InvalidConfiguration(m)) if m.contains("name must not be empty")
        ));
    }

    #[tokio::test]
    async fn providers_needing_external_wiring_are_rejected_with_guidance() {
        for provider in [
            ChannelProvider::ChannelProviderProcessGroup,
            ChannelProvider::ChannelProviderPostgres,
            ChannelProvider::ChannelProviderCustom,
        ] {
            let config = ChannelConfig {
                provider: provider.clone() as i32,
                ..in_memory("q")
            };
            let err = create_channel(&ctx(), config).await.err().unwrap();
            assert!(matches!(err, ChannelError::InvalidConfiguration(_)), "{provider:?}");
        }
    }

    #[test]
    fn not_supported_maps_to_its_proto_code() {
        assert_eq!(
            ChannelError::NotSupported("x".into()).code(),
            ChannelErrorCode::ChannelErrorNotSupported
        );
    }

    #[test]
    fn every_error_has_a_code_and_backend_text_never_reaches_a_caller() {
        use plexspaces_common::channel_service::ChannelServiceError;
        let cases = [
            (ChannelError::ChannelFull("f".into()), ChannelErrorCode::ChannelErrorFull),
            (ChannelError::ChannelClosed("c".into()), ChannelErrorCode::ChannelErrorClosed),
            (ChannelError::Timeout("t".into()), ChannelErrorCode::ChannelErrorTimeout),
            (ChannelError::MessageNotFound("m".into()), ChannelErrorCode::ChannelErrorMessageNotFound),
            (
                ChannelError::InvalidConfiguration("i".into()),
                ChannelErrorCode::ChannelErrorInvalidConfiguration,
            ),
            (ChannelError::NotSupported("n".into()), ChannelErrorCode::ChannelErrorNotSupported),
        ];
        for (error, code) in cases {
            let text = error.to_string();
            assert_eq!(ChannelServiceError::from(error), ChannelServiceError::new(code, text));
        }
        for error in [
            ChannelError::BackendError("redis://user:secret@host".into()),
            ChannelError::SerializationError("secret".into()),
            ChannelError::InternalError("secret".into()),
        ] {
            let converted = ChannelServiceError::from(error);
            assert_eq!(converted.code, ChannelErrorCode::ChannelErrorInternal);
            assert_eq!(converted.message, "Internal error");
        }
    }

    #[test]
    fn only_backends_with_ack_can_dead_letter_or_share_a_channel() {
        assert!(capabilities(ChannelProvider::ChannelProviderSqlite).dead_letter);
        assert!(capabilities(ChannelProvider::ChannelProviderInMemory).competing_consumers);
        assert!(!capabilities(ChannelProvider::ChannelProviderNats).explicit_ack);
        let kafka = capabilities(ChannelProvider::ChannelProviderKafka);
        assert!(kafka.explicit_ack && !kafka.competing_consumers && !kafka.claim_expiry);
    }

    #[test]
    fn capability_table_covers_every_provider() {
        use ChannelProvider::*;
        // Columns: queued, explicit_ack, competing_consumers, claim_expiry, redelivery,
        // dead_letter, delayed_redelivery, expedite, publish_subscribe, durable.
        let table = [
            (ChannelProviderInMemory, [1, 1, 1, 1, 1, 1, 1, 1, 1, 0]),
            (ChannelProviderUdp, [0, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
            (ChannelProviderNats, [0, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
            (ChannelProviderProcessGroup, [0, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
            (ChannelProviderCustom, [0, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
            (ChannelProviderSqlite, [1, 1, 1, 1, 1, 1, 1, 1, 0, 1]),
            (ChannelProviderPostgres, [1, 1, 1, 1, 1, 1, 1, 1, 0, 1]),
            (ChannelProviderRedis, [1, 1, 1, 1, 1, 1, 0, 0, 1, 1]),
            (ChannelProviderKafka, [1, 1, 0, 0, 1, 1, 0, 0, 1, 1]),
            (ChannelProviderSqs, [1, 1, 1, 1, 1, 1, 1, 0, 0, 1]),
        ];
        for (provider, expected) in table {
            let c = capabilities(provider.clone());
            let actual = [
                c.queued,
                c.explicit_ack,
                c.competing_consumers,
                c.claim_expiry,
                c.redelivery,
                c.dead_letter,
                c.delayed_redelivery,
                c.expedite,
                c.publish_subscribe,
                c.durable,
            ]
            .map(u8::from);
            assert_eq!(actual, expected, "{provider:?}");
        }
    }

    fn with_visibility(seconds: i64, nanos: i32) -> ChannelConfig {
        ChannelConfig {
            visibility_timeout: Some(prost_types::Duration { seconds, nanos }),
            ..in_memory("q")
        }
    }

    #[test]
    fn visibility_timeout_defaults_and_is_range_checked() {
        assert_eq!(
            visibility_timeout_from_config(&in_memory("q")).unwrap(),
            DEFAULT_VISIBILITY_TIMEOUT
        );
        assert_eq!(
            visibility_timeout_from_config(&with_visibility(0, 0)).unwrap(),
            DEFAULT_VISIBILITY_TIMEOUT
        );
        assert_eq!(
            visibility_timeout_from_config(&with_visibility(5, 500_000_000)).unwrap(),
            Duration::from_millis(5500)
        );
        for (seconds, nanos) in [(0, 500_000_000), (43_201, 0), (-5, 0), (5, -1)] {
            let err = visibility_timeout_from_config(&with_visibility(seconds, nanos)).unwrap_err();
            assert!(matches!(err, ChannelError::InvalidConfiguration(_)), "{seconds}.{nanos}");
        }
    }

    #[tokio::test]
    async fn create_channel_rejects_an_out_of_range_visibility_timeout() {
        let err = create_channel(&ctx(), with_visibility(100_000, 0)).await.err().unwrap();
        assert!(matches!(err, ChannelError::InvalidConfiguration(m) if m.contains("visibility_timeout")));
    }
}
