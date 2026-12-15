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

//! AWS SQS backend for distributed channels.
//!
//! ## Purpose
//! A durable queue on AWS SQS with explicit acknowledgement, delayed redelivery and
//! dead-lettering.
//!
//! ## Design
//! - **Queue names**: `{queue_prefix}{scope.queue_name(channel)}` (the prefix defaults to
//!   `plexspaces-`), so tenants, namespaces and channels never share a queue. SQS names are
//!   limited to 80 characters and bytes outside `[A-Za-z0-9]` expand to three characters
//!   (`_XX`), so a long or unusual tenant, namespace or channel name can exceed the limit: such
//!   a channel is rejected with `InvalidConfiguration` naming the derived length. A name is never
//!   truncated or hashed, because that could make two scopes share a queue.
//! - **Auto-creation**: the main queue (and the DLQ when `dlq_enabled`) is created on
//!   construction; this is idempotent.
//! - **Wire format**: the whole protobuf `Message`, base64 encoded, so headers, idempotency
//!   keys and metadata survive a round trip. `delivery_count` comes from
//!   `ApproximateReceiveCount`.
//! - **Visibility timeout**: `ChannelConfig.visibility_timeout` when set, otherwise
//!   `SqsConfig.visibility_timeout_seconds`. It is applied to the queue at creation and passed
//!   on every receive, so it also holds for a queue that already exists with another default.
//! - **Receive**: long polling (interrupted by `close`; once closed, `receive` drains with a
//!   short poll and then fails with `ChannelClosed`); each message is claimed (invisible to other consumers, so
//!   competing consumers on any number of nodes are native) for the visibility timeout and
//!   reappears with `ApproximateReceiveCount + 1` when it passes. `ack` deletes it. SQS owns
//!   the timer, so the claim cannot be driven by an injected [`crate::Clock`].
//! - **Nack**: `requeue` changes the message's visibility to the `delay` (immediately visible
//!   without one; SQS caps delays at 12 hours). Once the retry budget
//!   ([`crate::max_retries_from_config`]) is spent, or when `requeue` is false, the message is
//!   copied to the DLQ and deleted, or just deleted when dead-lettering is disabled.
//! - **Redrive safety net**: the main queue also carries an SQS redrive policy, so a consumer
//!   that crashes without nacking still ends up in the DLQ after `max_receive_count` receives.
//! - **Ordering**: standard queues order on a best-effort basis only.
//! - **Not supported**: `subscribe` (SQS has no push delivery) returns
//!   [`ChannelError::NotSupported`]; `publish` is `send`.

use crate::observability::{ChannelOperation, ChannelOutcome, ChannelTelemetry};
use crate::scope::ChannelScope;
use crate::{max_retries_from_config, visibility_timeout_from_config, Channel, ChannelError, ChannelResult};
use async_trait::async_trait;
use aws_sdk_sqs::{
    error::ProvideErrorMetadata,
    types::{MessageSystemAttributeName, QueueAttributeName},
    Client as SqsClient,
};
use base64::{engine::general_purpose, Engine as _};
use futures::stream::BoxStream;
use plexspaces_proto::channel::v1::{channel_config, ChannelConfig, ChannelProvider, ChannelStats};
use plexspaces_proto::common::v1::Message as ChannelMessage;
use plexspaces_proto::config::v1::{DlqConfig, SqsConfig};
use prost::Message as _;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tokio::sync::Notify;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// SQS limit on queue name length.
const MAX_QUEUE_NAME_LEN: usize = 80;
/// SQS limit on a visibility timeout (12 hours).
const MAX_VISIBILITY_SECONDS: u64 = 43_200;
/// SQS limit on messages per receive call.
const MAX_BATCH: u32 = 10;
const DEFAULT_PREFIX: &str = "plexspaces-";

/// Load SQS config from environment variables with defaults.
fn sqs_config_from_env() -> SqsConfig {
    let var = |name: &str| std::env::var(name).ok();
    let number = |name: &str, default: u32| var(name).and_then(|s| s.parse().ok()).unwrap_or(default);
    SqsConfig {
        region: var("AWS_REGION")
            .or_else(|| var("PLEXSPACES_AWS_REGION"))
            .unwrap_or_else(|| "us-east-1".to_string()),
        queue_prefix: var("PLEXSPACES_SQS_QUEUE_PREFIX").unwrap_or_else(|| DEFAULT_PREFIX.to_string()),
        endpoint_url: var("SQS_ENDPOINT_URL")
            .or_else(|| var("PLEXSPACES_SQS_ENDPOINT_URL"))
            .unwrap_or_default(),
        visibility_timeout_seconds: number("PLEXSPACES_SQS_VISIBILITY_TIMEOUT", 30),
        message_retention_seconds: number("PLEXSPACES_SQS_MESSAGE_RETENTION", 345_600),
        dlq: Some(DlqConfig {
            enabled: true,
            max_receive_count: number("PLEXSPACES_SQS_DLQ_MAX_RECEIVE_COUNT", 3),
        }),
        receive_message_wait_time_seconds: number("PLEXSPACES_SQS_RECEIVE_WAIT_TIME", 20),
    }
}

/// A received message that has not been acked or nacked yet.
#[derive(Clone)]
struct InFlight {
    receipt_handle: String,
    /// The wire body, so a dead-lettered message is copied verbatim.
    body: String,
    /// Deliveries before this one (`ApproximateReceiveCount - 1`).
    delivered: u32,
    /// When the claim lapses and SQS makes the message visible again. The receipt handle is
    /// useless after that, so the entry is too.
    expires: Instant,
}

/// Messages received and not yet settled, by message id.
///
/// ## Why entries expire
/// SQS owns the visibility timer: a consumer that never acks or nacks simply lets the message
/// reappear. Without expiry such entries would stay here forever (one per crashed or slow
/// handler), so an entry is dropped once its visibility window ends, and `ack`/`nack` on it fail
/// with `MessageNotFound` as the queue contract requires. Entries are purged on every receive,
/// so the table is bounded by the messages received within one visibility window.
#[derive(Default)]
struct InFlightTable {
    by_id: HashMap<String, InFlight>,
}

impl InFlightTable {
    fn insert(&mut self, id: String, flight: InFlight, now: Instant) {
        self.purge(now);
        self.by_id.insert(id, flight);
    }

    /// The live entry of `id`; an entry past its expiry is removed and reported absent.
    fn get(&mut self, id: &str, now: Instant) -> Option<InFlight> {
        let flight = self.by_id.get(id)?;
        if flight.expires <= now {
            self.by_id.remove(id);
            return None;
        }
        Some(flight.clone())
    }

    fn remove(&mut self, id: &str) {
        self.by_id.remove(id);
    }

    fn purge(&mut self, now: Instant) {
        self.by_id.retain(|_, flight| flight.expires > now);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_id.len()
    }
}

/// SQS channel implementation with DLQ support.
///
/// ## Example
/// ```rust,no_run
/// use plexspaces_channel::{Channel, ChannelScope, SQSChannel};
/// use plexspaces_proto::channel::v1::{channel_config, ChannelConfig, ChannelProvider};
/// use plexspaces_proto::config::v1::{DlqConfig, SqsConfig};
/// use plexspaces_proto::common::v1::Message;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let config = ChannelConfig {
///     name: "my-channel".to_string(),
///     provider: ChannelProvider::ChannelProviderSqs as i32,
///     backend_config: Some(channel_config::BackendConfig::Sqs(
///         SqsConfig {
///             region: "us-east-1".to_string(),
///             queue_prefix: "plexspaces-".to_string(),
///             endpoint_url: "".to_string(),
///             visibility_timeout_seconds: 30,
///             message_retention_seconds: 345600,
///             dlq: Some(DlqConfig { enabled: true, max_receive_count: 3 }),
///             receive_message_wait_time_seconds: 20,
///         },
///     )),
///     ..Default::default()
/// };
/// let channel = SQSChannel::new(&ChannelScope::new("tenant", "ns"), config).await?;
/// let msg = Message {
///     id: ulid::Ulid::new().to_string(),
///     payload: b"test".to_vec(),
///     ..Default::default()
/// };
/// channel.send(msg).await?;
/// # Ok(())
/// # }
/// ```
pub struct SQSChannel {
    config: ChannelConfig,
    sqs_config: SqsConfig,
    client: SqsClient,
    queue_url: String,
    dlq_url: Option<String>,
    /// Seconds a received message stays invisible.
    visibility_seconds: i32,
    telemetry: ChannelTelemetry,
    /// Wakes a blocked long poll when the channel closes.
    close_signal: Notify,
    closed: AtomicBool,
    in_flight: Mutex<InFlightTable>,
}

/// Names of the main queue and (when dead-lettering) the DLQ for a channel.
fn queue_names(
    scope: &ChannelScope,
    config: &ChannelConfig,
    sqs: &SqsConfig,
) -> ChannelResult<(String, Option<String>)> {
    let prefix = if sqs.queue_prefix.is_empty() {
        DEFAULT_PREFIX
    } else {
        &sqs.queue_prefix
    };
    let name = |channel: &str| -> ChannelResult<String> {
        let full = format!("{prefix}{}", scope.queue_name(channel));
        let legal = full.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !legal {
            return Err(ChannelError::InvalidConfiguration(format!(
                "SQS queue name `{full}` has illegal characters (queue_prefix must use [A-Za-z0-9_-])"
            )));
        }
        if full.len() > MAX_QUEUE_NAME_LEN {
            return Err(ChannelError::InvalidConfiguration(format!(
                "SQS queue name `{full}` is {} characters; the limit is {MAX_QUEUE_NAME_LEN} \
                 (special characters in the tenant, namespace or channel name count three each): \
                 shorten the queue_prefix or the names",
                full.len()
            )));
        }
        Ok(full)
    };
    let dlq = if config.dlq_enabled {
        let dlq_channel = if config.dead_letter_queue.is_empty() {
            format!("{}-dlq", config.name)
        } else {
            config.dead_letter_queue.clone()
        };
        Some(name(&dlq_channel)?)
    } else {
        None
    };
    Ok((name(&config.name)?, dlq))
}

/// Visibility timeout in whole seconds: the channel's, else the SQS config's.
fn visibility_seconds(config: &ChannelConfig, sqs: &SqsConfig) -> ChannelResult<i32> {
    let seconds = if config.visibility_timeout.is_some() {
        visibility_timeout_from_config(config)?.as_secs().max(1)
    } else {
        u64::from(sqs.visibility_timeout_seconds)
    };
    if seconds > MAX_VISIBILITY_SECONDS {
        return Err(ChannelError::InvalidConfiguration(format!(
            "SQS visibility timeout {seconds}s exceeds the {MAX_VISIBILITY_SECONDS}s limit"
        )));
    }
    Ok(seconds as i32)
}

fn encode_body(message: &ChannelMessage) -> String {
    general_purpose::STANDARD.encode(message.encode_to_vec())
}

fn decode_body(body: &str) -> ChannelResult<ChannelMessage> {
    let bytes = general_purpose::STANDARD
        .decode(body)
        .map_err(|e| ChannelError::SerializationError(format!("Invalid SQS message body: {e}")))?;
    ChannelMessage::decode(bytes.as_slice())
        .map_err(|e| ChannelError::SerializationError(format!("Invalid SQS message: {e}")))
}

fn backend_error(what: &str, e: impl std::fmt::Display) -> ChannelError {
    ChannelError::BackendError(format!("{what}: {e}"))
}

impl SQSChannel {
    /// Create a new SQS channel.
    ///
    /// ## Arguments
    /// * `scope` - Tenant and namespace the channel belongs to
    /// * `config` - Channel configuration with SQS backend config (environment variables are
    ///   used when it has none)
    ///
    /// ## Behavior
    /// - Creates the main queue if it doesn't exist (idempotent)
    /// - Creates the DLQ when `dlq_enabled` and points the main queue's redrive policy at it
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: wrong provider or an invalid queue name
    /// - [`ChannelError::BackendError`]: SQS rejected queue creation
    pub async fn new(scope: &ChannelScope, config: ChannelConfig) -> ChannelResult<Self> {
        scope.validate()?;
        if config.provider() != ChannelProvider::ChannelProviderSqs {
            return Err(ChannelError::InvalidConfiguration(format!(
                "Invalid backend for SQSChannel: {:?}",
                config.provider()
            )));
        }
        let sqs_config = match &config.backend_config {
            Some(channel_config::BackendConfig::Sqs(c)) => c.clone(),
            _ => sqs_config_from_env(),
        };
        let (queue_name, dlq_name) = queue_names(scope, &config, &sqs_config)?;
        let visibility_seconds = visibility_seconds(&config, &sqs_config)?;
        let sqs_config = SqsConfig { visibility_timeout_seconds: visibility_seconds as u32, ..sqs_config };
        let client = build_client(&sqs_config).await;
        let dlq_url = match &dlq_name {
            Some(name) => Some(ensure_queue(&client, name, &sqs_config, None).await?),
            None => None,
        };
        let redrive = match &dlq_url {
            Some(url) => Some(redrive_policy(&client, url, &sqs_config, &config).await?),
            None => None,
        };
        let queue_url = ensure_queue(&client, &queue_name, &sqs_config, redrive.as_deref()).await?;
        debug!(queue = %queue_name, dead_letter = dlq_name.is_some(), "SQS channel initialized");
        Ok(Self {
            telemetry: ChannelTelemetry::new(config.provider(), scope, &config.name),
            config,
            sqs_config,
            client,
            queue_url,
            dlq_url,
            visibility_seconds,
            close_signal: Notify::new(),
            closed: AtomicBool::new(false),
            in_flight: Mutex::new(InFlightTable::default()),
        })
    }

    fn ensure_open(&self) -> ChannelResult<()> {
        if self.is_closed() {
            return Err(ChannelError::ChannelClosed(self.config.name.clone()));
        }
        Ok(())
    }

    /// Short-polls once on a closed channel: what is visible is still delivered, nothing left
    /// means `ChannelClosed`.
    async fn drain(&self, max: u32) -> ChannelResult<Vec<ChannelMessage>> {
        let batch = self.fetch(max, 0).await?;
        if batch.is_empty() {
            return Err(ChannelError::ChannelClosed(self.config.name.clone()));
        }
        Ok(batch)
    }

    /// Receives up to `max` messages, waiting up to `wait_seconds` for the first.
    async fn fetch(&self, max: u32, wait_seconds: i32) -> ChannelResult<Vec<ChannelMessage>> {
        let result = self
            .client
            .receive_message()
            .queue_url(&self.queue_url)
            .max_number_of_messages(max.clamp(1, MAX_BATCH) as i32)
            .wait_time_seconds(wait_seconds)
            .visibility_timeout(self.visibility_seconds)
            .message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount)
            .send()
            .await
            .map_err(|e| {
                self.telemetry.failed(ChannelOperation::Receive);
                backend_error("SQS receive_message failed", e)
            })?;
        let mut messages = Vec::new();
        for raw in result.messages() {
            match self.track(raw).await {
                Ok(Some(message)) => messages.push(message),
                Ok(None) => {}
                Err(e) => warn!(channel = %self.config.name, error = %e, "dropping undecodable SQS message"),
            }
        }
        self.telemetry.received(messages.len());
        Ok(messages)
    }

    /// Decodes a received SQS message and remembers how to ack it. Undecodable messages are
    /// deleted so they cannot block the queue.
    async fn track(&self, raw: &aws_sdk_sqs::types::Message) -> ChannelResult<Option<ChannelMessage>> {
        let (Some(handle), Some(body)) = (raw.receipt_handle(), raw.body()) else {
            return Ok(None);
        };
        let mut message = match decode_body(body) {
            Ok(message) => message,
            Err(e) => {
                self.delete(handle).await?;
                return Err(e);
            }
        };
        let received = raw
            .attributes()
            .and_then(|a| a.get(&MessageSystemAttributeName::ApproximateReceiveCount))
            .and_then(|c| c.parse::<u32>().ok())
            .unwrap_or(1);
        let delivered = received.saturating_sub(1);
        message.delivery_count = delivered;
        let now = Instant::now();
        let flight = InFlight {
            receipt_handle: handle.to_string(),
            body: body.to_string(),
            delivered,
            expires: now + Duration::from_secs(self.visibility_seconds as u64),
        };
        self.in_flight.lock().expect("in_flight lock").insert(message.id.clone(), flight, now);
        Ok(Some(message))
    }

    async fn delete(&self, receipt_handle: &str) -> ChannelResult<()> {
        self.client
            .delete_message()
            .queue_url(&self.queue_url)
            .receipt_handle(receipt_handle)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| backend_error("SQS delete_message failed", e))
    }

    fn in_flight(&self, message_id: &str) -> ChannelResult<InFlight> {
        self.in_flight
            .lock()
            .expect("in_flight lock")
            .get(message_id, Instant::now())
            .ok_or_else(|| ChannelError::MessageNotFound(message_id.to_string()))
    }

    fn forget(&self, message_id: &str) {
        self.in_flight.lock().expect("in_flight lock").remove(message_id);
    }

    async fn change_visibility(&self, flight: &InFlight, delay: Option<Duration>) -> ChannelResult<()> {
        let seconds = delay.map_or(0, |d| d.as_secs().min(MAX_VISIBILITY_SECONDS)) as i32;
        self.client
            .change_message_visibility()
            .queue_url(&self.queue_url)
            .receipt_handle(&flight.receipt_handle)
            .visibility_timeout(seconds)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| backend_error("SQS change_message_visibility failed", e))
    }

    /// Copies the message to the DLQ, then deletes it from the main queue.
    async fn move_to_dlq(&self, dlq_url: &str, flight: &InFlight) -> ChannelResult<()> {
        self.client
            .send_message()
            .queue_url(dlq_url)
            .message_body(&flight.body)
            .send()
            .await
            .map_err(|e| backend_error("SQS dead-letter send failed", e))?;
        self.delete(&flight.receipt_handle).await
    }

    /// Approximate number of messages (visible plus in flight) in `queue_url`.
    async fn depth(&self, queue_url: &str) -> ChannelResult<u64> {
        let attributes = self
            .client
            .get_queue_attributes()
            .queue_url(queue_url)
            .attribute_names(QueueAttributeName::ApproximateNumberOfMessages)
            .attribute_names(QueueAttributeName::ApproximateNumberOfMessagesNotVisible)
            .send()
            .await
            .map_err(|e| backend_error("SQS get_queue_attributes failed", e))?;
        let count = |name: QueueAttributeName| {
            attributes
                .attributes()
                .and_then(|a| a.get(&name))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
        };
        Ok(count(QueueAttributeName::ApproximateNumberOfMessages)
            + count(QueueAttributeName::ApproximateNumberOfMessagesNotVisible))
    }
}

async fn build_client(sqs: &SqsConfig) -> SqsClient {
    let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(sqs.region.clone()));
    if !sqs.endpoint_url.is_empty() {
        loader = loader.endpoint_url(&sqs.endpoint_url);
    }
    SqsClient::new(&loader.load().await)
}

/// Redrive policy that sends messages received more than `max_receive_count` times to the DLQ.
async fn redrive_policy(
    client: &SqsClient,
    dlq_url: &str,
    sqs: &SqsConfig,
    config: &ChannelConfig,
) -> ChannelResult<String> {
    let attributes = client
        .get_queue_attributes()
        .queue_url(dlq_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .map_err(|e| backend_error("Failed to get DLQ ARN", e))?;
    let arn = attributes
        .attributes()
        .and_then(|a| a.get(&QueueAttributeName::QueueArn))
        .ok_or_else(|| ChannelError::BackendError("DLQ ARN not found in attributes".to_string()))?;
    let max_receive_count = sqs
        .dlq
        .as_ref()
        .map(|d| d.max_receive_count)
        .filter(|&c| c > 0)
        .unwrap_or_else(|| max_retries_from_config(config) + 1);
    Ok(serde_json::json!({
        "deadLetterTargetArn": arn,
        "maxReceiveCount": max_receive_count,
    })
    .to_string())
}

/// Returns the URL of `queue_name`, creating the queue when it does not exist.
async fn ensure_queue(
    client: &SqsClient,
    queue_name: &str,
    sqs: &SqsConfig,
    redrive: Option<&str>,
) -> ChannelResult<String> {
    match client.get_queue_url().queue_name(queue_name).send().await {
        Ok(found) => {
            return found
                .queue_url()
                .map(str::to_string)
                .ok_or_else(|| ChannelError::BackendError("Queue URL not returned".to_string()));
        }
        Err(e) if e.code() == Some("AWS.SimpleQueueService.NonExistentQueue") => {}
        Err(e) => return Err(backend_error("Failed to check queue existence", e)),
    }
    let mut create = client
        .create_queue()
        .queue_name(queue_name)
        .attributes(QueueAttributeName::VisibilityTimeout, sqs.visibility_timeout_seconds.to_string())
        .attributes(QueueAttributeName::MessageRetentionPeriod, sqs.message_retention_seconds.to_string())
        .attributes(QueueAttributeName::ReceiveMessageWaitTimeSeconds, sqs.receive_message_wait_time_seconds.to_string());
    if let Some(policy) = redrive {
        create = create.attributes(QueueAttributeName::RedrivePolicy, policy);
    }
    let created = create
        .send()
        .await
        .map_err(|e| backend_error("Failed to create SQS queue", e))?;
    created
        .queue_url()
        .map(str::to_string)
        .ok_or_else(|| ChannelError::BackendError("Queue URL not returned from create".to_string()))
}

#[async_trait]
impl Channel for SQSChannel {
    async fn send(&self, mut message: ChannelMessage) -> ChannelResult<String> {
        self.ensure_open()?;
        if message.id.is_empty() {
            message.id = ulid::Ulid::new().to_string();
        }
        let start = Instant::now();
        let result = self
            .client
            .send_message()
            .queue_url(&self.queue_url)
            .message_body(encode_body(&message))
            .send()
            .await;
        match result {
            Ok(_) => {
                self.telemetry.sent(ChannelOperation::Send, start);
                Ok(message.id)
            }
            Err(e) => {
                self.telemetry.failed(ChannelOperation::Send);
                Err(backend_error("SQS send_message failed", e))
            }
        }
    }

    /// Long-polls for up to `receive_message_wait_time_seconds`; returns at most ten messages.
    /// `close` interrupts the poll; a closed channel drains what is visible, then fails with
    /// `ChannelClosed`.
    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<ChannelMessage>> {
        // Registered before the closed check so a `close` racing with it is not missed.
        let closed = self.close_signal.notified();
        tokio::pin!(closed);
        closed.as_mut().enable();
        if self.is_closed() {
            return self.drain(max_messages).await;
        }
        let wait = self.sqs_config.receive_message_wait_time_seconds as i32;
        tokio::select! {
            batch = self.fetch(max_messages, wait) => batch,
            // A poll cut short may have claimed messages in transit; they become visible again
            // when the visibility timeout passes, which at-least-once delivery allows.
            _ = &mut closed => self.drain(max_messages).await,
        }
    }

    /// Short-polls once. SQS short polling samples a subset of servers, so a message that was
    /// just sent may not be returned by the first call.
    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<ChannelMessage>> {
        self.fetch(max_messages, 0).await
    }

    async fn subscribe(
        &self,
        _consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, ChannelMessage>> {
        Err(ChannelError::NotSupported(
            "SQS has no push delivery; poll with receive".to_string(),
        ))
    }

    /// Enqueues `message`; a queue has no subscribers, so the count is always zero.
    async fn publish(&self, message: ChannelMessage) -> ChannelResult<u32> {
        self.send(message).await?;
        Ok(0)
    }

    async fn ack(&self, message_id: &str) -> ChannelResult<()> {
        let flight = self.in_flight(message_id)?;
        self.delete(&flight.receipt_handle)
            .await
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Ack))?;
        self.forget(message_id);
        self.telemetry.acked(message_id);
        Ok(())
    }

    async fn nack(&self, message_id: &str, requeue: bool, delay: Option<Duration>) -> ChannelResult<()> {
        let flight = self.in_flight(message_id)?;
        let attempt = flight.delivered + 1;
        if requeue && flight.delivered < max_retries_from_config(&self.config) {
            self.change_visibility(&flight, delay).await?;
            self.telemetry.nacked(message_id, ChannelOutcome::Requeued, attempt);
        } else if let Some(dlq_url) = &self.dlq_url {
            self.move_to_dlq(dlq_url, &flight).await?;
            let reason = if requeue { "max_retries_exceeded" } else { "rejected" };
            self.telemetry.dead_lettered(message_id, attempt, reason);
        } else {
            self.delete(&flight.receipt_handle).await?;
            self.telemetry.nacked(message_id, ChannelOutcome::Dropped, attempt);
        }
        self.forget(message_id);
        Ok(())
    }

    /// Queue depths come from SQS attributes and are approximate.
    /// This backend has no deferral to clear.
    async fn expedite(&self) -> ChannelResult<u64> {
        Err(ChannelError::NotSupported("expedite".to_string()))
    }

    async fn get_stats(&self) -> ChannelResult<ChannelStats> {
        let mut stats = self.telemetry.snapshot(self.depth(&self.queue_url).await?);
        if let Some(dlq_url) = &self.dlq_url {
            stats
                .backend_stats
                .insert("dead_lettered".to_string(), self.depth(dlq_url).await?.to_string());
        }
        Ok(stats)
    }

    async fn close(&self) -> ChannelResult<()> {
        self.closed.store(true, Ordering::Release);
        self.close_signal.notify_waiters();
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn get_config(&self) -> &ChannelConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::{run_all, Fixture, Options};
    use plexspaces_test_utils::env::setup_aws_local_env;
    use plexspaces_test_utils::service_guards::{get_sqs_endpoint, sqs_simulator_available};
    use std::sync::Arc;

    fn sqs(prefix: &str) -> SqsConfig {
        SqsConfig {
            queue_prefix: prefix.to_string(),
            ..sqs_config_from_env()
        }
    }

    fn config(name: &str) -> ChannelConfig {
        ChannelConfig {
            name: name.to_string(),
            provider: ChannelProvider::ChannelProviderSqs as i32,
            ..Default::default()
        }
    }

    #[test]
    fn queue_names_are_scoped_and_legal() {
        let (a, _) = queue_names(&ChannelScope::new("t1", "ns"), &config("q"), &sqs("p-")).unwrap();
        let (b, _) = queue_names(&ChannelScope::new("t2", "ns"), &config("q"), &sqs("p-")).unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with("p-"));
        let (tricky, _) = queue_names(&ChannelScope::new("a.b", "c:d"), &config("e f"), &sqs("")).unwrap();
        assert!(tricky.starts_with(DEFAULT_PREFIX));
        assert!(tricky.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    }

    #[test]
    fn dead_letter_queue_name_follows_config() {
        let dlq = |name: &str| ChannelConfig {
            dlq_enabled: true,
            dead_letter_queue: name.to_string(),
            ..config("q")
        };
        let scope = ChannelScope::new("t", "n");
        let (_, derived) = queue_names(&scope, &dlq(""), &sqs("p-")).unwrap();
        let (_, named) = queue_names(&scope, &dlq("failed"), &sqs("p-")).unwrap();
        assert_ne!(derived, named);
        assert!(queue_names(&scope, &config("q"), &sqs("p-")).unwrap().1.is_none());
    }

    #[test]
    fn visibility_comes_from_the_channel_config_before_the_sqs_config() {
        let sqs = SqsConfig { visibility_timeout_seconds: 45, ..sqs("p-") };
        assert_eq!(visibility_seconds(&config("q"), &sqs).unwrap(), 45);
        let channel = ChannelConfig {
            visibility_timeout: Some(prost_types::Duration { seconds: 7, nanos: 0 }),
            ..config("q")
        };
        assert_eq!(visibility_seconds(&channel, &sqs).unwrap(), 7);
        let too_long = SqsConfig { visibility_timeout_seconds: 50_000, ..sqs };
        assert!(matches!(
            visibility_seconds(&config("q"), &too_long),
            Err(ChannelError::InvalidConfiguration(m))
                if m == "SQS visibility timeout 50000s exceeds the 43200s limit"
        ));
    }

    #[test]
    fn overlong_names_are_rejected() {
        let err = queue_names(&ChannelScope::new("t", "n"), &config(&"x".repeat(80)), &sqs("p-")).unwrap_err();
        assert!(matches!(err, ChannelError::InvalidConfiguration(_)));
    }

    #[test]
    fn overlong_and_illegal_names_get_distinct_typed_errors() {
        // 30 special bytes expand to 90 characters.
        let scope = ChannelScope::new("t", "n");
        let long = queue_names(&scope, &config(&".".repeat(30)), &sqs("p-")).unwrap_err();
        assert!(matches!(&long, ChannelError::InvalidConfiguration(m) if m.contains("limit is 80")), "{long:?}");
        let illegal = queue_names(&scope, &config("q"), &sqs("bad prefix ")).unwrap_err();
        assert!(matches!(&illegal, ChannelError::InvalidConfiguration(m) if m.contains("illegal")), "{illegal:?}");
        let exactly_80 = "x".repeat(80 - "p-t-n-".len());
        assert_eq!(queue_names(&scope, &config(&exactly_80), &sqs("p-")).unwrap().0.len(), 80);
    }

    fn flight(expires: Instant) -> InFlight {
        InFlight { receipt_handle: "h".into(), body: "b".into(), delivered: 0, expires }
    }

    #[test]
    fn in_flight_entries_lapse_with_their_visibility_window() {
        let t0 = Instant::now();
        let window = Duration::from_secs(30);
        let mut table = InFlightTable::default();
        table.insert("a".into(), flight(t0 + window), t0);
        assert!(table.get("a", t0 + window - Duration::from_millis(1)).is_some());
        assert!(table.get("a", t0 + window).is_none(), "an expired claim cannot be settled");
        assert_eq!(table.len(), 0, "and the lookup dropped it");
    }

    #[test]
    fn unsettled_entries_that_are_never_looked_up_are_purged_by_later_receives() {
        let t0 = Instant::now();
        let mut table = InFlightTable::default();
        for i in 0..100 {
            table.insert(format!("crashed-{i}"), flight(t0 + Duration::from_secs(30)), t0);
        }
        assert_eq!(table.len(), 100);
        table.insert("fresh".into(), flight(t0 + Duration::from_secs(90)), t0 + Duration::from_secs(60));
        assert_eq!(table.len(), 1, "the leaked entries are gone");
        table.remove("fresh");
        assert_eq!(table.len(), 0);
    }

    #[test]
    fn wire_body_round_trips_every_field() {
        let message = ChannelMessage {
            id: "m".to_string(),
            payload: vec![0, 255, 7],
            headers: HashMap::from([("k".to_string(), "v".to_string())]),
            idempotency_key: "key".to_string(),
            ..Default::default()
        };
        assert_eq!(decode_body(&encode_body(&message)).unwrap(), message);
        assert!(matches!(decode_body("not base64 !"), Err(ChannelError::SerializationError(_))));
    }

    struct SqsFixture;

    #[async_trait]
    impl Fixture for SqsFixture {
        fn provider(&self) -> ChannelProvider {
            ChannelProvider::ChannelProviderSqs
        }

        async fn open(&self, scope: &ChannelScope, name: &str, options: &Options) -> Arc<dyn Channel> {
            let mut cfg = config(name);
            cfg.backend_config = Some(channel_config::BackendConfig::Sqs(SqsConfig {
                endpoint_url: get_sqs_endpoint(),
                receive_message_wait_time_seconds: 1,
                ..sqs("plexspaces-conformance-")
            }));
            if let Some(dlq) = &options.dead_letter_queue {
                cfg.dlq_enabled = true;
                cfg.dead_letter_queue = dlq.clone();
            }
            cfg.visibility_timeout = options
                .visibility_timeout
                .map(|t| prost_types::Duration { seconds: t.as_secs() as i64, nanos: 0 });
            cfg.retry_policy = options.max_retries.map(|max_attempts| plexspaces_proto::common::v1::RetryPolicy {
                max_attempts,
                ..Default::default()
            });
            Arc::new(SQSChannel::new(scope, cfg).await.expect("sqs channel"))
        }

        async fn dead_lettered(&self, _: &ChannelScope, _: &str, channel: &dyn Channel) -> usize {
            let stats = channel.get_stats().await.expect("stats");
            stats.backend_stats["dead_lettered"].parse().expect("count")
        }
    }

    /// Needs LocalStack (or SQS) at `SQS_ENDPOINT_URL`, default `http://localhost:4566`.
    #[tokio::test]
    #[ignore = "requires LocalStack SQS"]
    async fn conformance() {
        setup_aws_local_env();
        assert!(sqs_simulator_available().await, "LocalStack is not reachable");
        run_all(&SqsFixture).await;
    }
}
