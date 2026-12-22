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

//! NATS backend for lightweight distributed fan-out channels
//!
//! Core NATS pub/sub for low-latency, at-most-once messaging between nodes.
//!
//! - Subject: `tenant.namespace.name` ([`ChannelScope::subject`]), so scopes never share a subject.
//! - Live fan-out: a message reaches only subscriptions that exist when it is published
//!   (`capabilities().queued == false`). The channel opens one long-lived subscription when it is
//!   created, so `receive` sees every message published after construction.
//! - No acknowledgement: core NATS has no per-message ack, redelivery or dead-lettering, so `ack`
//!   and `nack` return [`ChannelError::NotSupported`]. JetStream is not implemented;
//!   `jetstream_enabled` is rejected at construction.
//! - Queue groups (`NatsConfig.queue_group`, or the `consumer_group` of `subscribe`) load-balance
//!   a subject across the members of the group.

use crate::observability::{ChannelOperation, ChannelTelemetry};
use crate::scope::ChannelScope;
use crate::{Channel, ChannelError, ChannelResult};
use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use plexspaces_proto::channel::v1::{channel_config, ChannelConfig, ChannelStats, NatsConfig};
use plexspaces_proto::common::v1::Message;
use prost::Message as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// How long `receive` waits for the first message before returning an empty batch.
const RECEIVE_WAIT: Duration = Duration::from_secs(5);

/// Connection timeout used when `NatsConfig.connect_timeout` is unset.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// NATS channel using core NATS subjects.
///
/// ## Invariants
/// - The subject is derived from the creating scope; the bare channel name is never used.
/// - Messages are delivered at most once and only to subscriptions live at publish time.
pub struct NatsChannel {
    config: ChannelConfig,
    client: async_nats::Client,
    subject: String,
    queue_group: Option<String>,
    subscription: Mutex<async_nats::Subscriber>,
    telemetry: Arc<ChannelTelemetry>,
    closed: AtomicBool,
}

/// Extracts and validates the NATS settings of `config`.
fn nats_settings(config: &ChannelConfig) -> ChannelResult<NatsConfig> {
    let Some(channel_config::BackendConfig::Nats(settings)) = &config.backend_config else {
        return Err(ChannelError::InvalidConfiguration(
            "Missing NATS configuration".to_string(),
        ));
    };
    if settings.jetstream_enabled {
        return Err(ChannelError::InvalidConfiguration(
            "JetStream is not implemented".to_string(),
        ));
    }
    Ok(settings.clone())
}

fn proto_duration(d: &prost_types::Duration) -> Duration {
    Duration::from_secs(d.seconds.max(0) as u64) + Duration::from_nanos(d.nanos.max(0) as u64)
}

fn encode(message: &Message) -> Vec<u8> {
    message.encode_to_vec()
}

fn decode(data: &[u8]) -> ChannelResult<Message> {
    Message::decode(data)
        .map_err(|e| ChannelError::SerializationError(format!("Failed to decode message: {e}")))
}

impl NatsChannel {
    /// Create a new NATS channel in `scope` and open its subscription.
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: missing NATS config or `jetstream_enabled`
    /// - [`ChannelError::BackendError`]: connection or subscription failure
    pub async fn new(scope: &ChannelScope, config: ChannelConfig) -> ChannelResult<Self> {
        let settings = nats_settings(&config)?;
        let servers = if settings.servers.is_empty() {
            "nats://localhost:4222"
        } else {
            settings.servers.as_str()
        };
        let connect_timeout = settings
            .connect_timeout
            .as_ref()
            .map_or(DEFAULT_CONNECT_TIMEOUT, proto_duration);
        let max_reconnects = usize::try_from(settings.reconnect_attempts).unwrap_or(usize::MAX);
        let client = async_nats::ConnectOptions::new()
            .connection_timeout(connect_timeout)
            .max_reconnects(max_reconnects)
            .connect(servers)
            .await
            .map_err(|e| ChannelError::BackendError(format!("Failed to connect to NATS: {e}")))?;

        let base = if settings.subject.is_empty() {
            &config.name
        } else {
            &settings.subject
        };
        let subject = scope.subject(base);
        let queue_group = (!settings.queue_group.is_empty()).then(|| settings.queue_group.clone());
        let subscription = subscribe_to(&client, &subject, queue_group.clone()).await?;

        Ok(Self {
            telemetry: Arc::new(ChannelTelemetry::new(
                config.provider(),
                scope,
                &config.name,
            )),
            config,
            client,
            subject,
            queue_group,
            subscription: Mutex::new(subscription),
            closed: AtomicBool::new(false),
        })
    }

    fn ensure_open(&self) -> ChannelResult<()> {
        if self.is_closed() {
            return Err(ChannelError::ChannelClosed(self.config.name.clone()));
        }
        Ok(())
    }

    /// Decodes a delivered NATS message, counting and skipping undecodable payloads.
    fn admit(&self, delivered: &async_nats::Message, out: &mut Vec<Message>) {
        match decode(&delivered.payload) {
            Ok(message) => out.push(message),
            Err(e) => {
                tracing::warn!(channel = %self.config.name, error = %e, "dropping undecodable NATS message");
                self.telemetry.failed(ChannelOperation::Receive);
            }
        }
    }

    /// Takes up to `max` messages from the subscription, waiting up to `first_wait` for the first.
    async fn drain(&self, max: u32, first_wait: Option<Duration>) -> ChannelResult<Vec<Message>> {
        self.ensure_open()?;
        let mut out = Vec::new();
        let mut sub = self.subscription.lock().await;
        if let Some(wait) = first_wait {
            match tokio::time::timeout(wait, sub.next()).await {
                Ok(Some(delivered)) => self.admit(&delivered, &mut out),
                Ok(None) | Err(_) => return Ok(out),
            }
        }
        while out.len() < max as usize {
            match sub.next().now_or_never() {
                Some(Some(delivered)) => self.admit(&delivered, &mut out),
                _ => break,
            }
        }
        out.truncate(max as usize);
        self.telemetry.received(out.len());
        Ok(out)
    }
}

async fn subscribe_to(
    client: &async_nats::Client,
    subject: &str,
    queue_group: Option<String>,
) -> ChannelResult<async_nats::Subscriber> {
    let subscriber = match queue_group {
        Some(group) => client.queue_subscribe(subject.to_string(), group).await,
        None => client.subscribe(subject.to_string()).await,
    };
    subscriber.map_err(|e| ChannelError::BackendError(format!("Failed to subscribe: {e}")))
}

#[async_trait]
impl Channel for NatsChannel {
    async fn send(&self, message: Message) -> ChannelResult<String> {
        self.ensure_open()?;
        let start = Instant::now();
        let published = async {
            self.client
                .publish(self.subject.clone(), encode(&message).into())
                .await
                .map_err(|e| e.to_string())?;
            self.client.flush().await.map_err(|e| e.to_string())
        };
        if let Err(e) = published.await {
            self.telemetry.failed(ChannelOperation::Send);
            return Err(ChannelError::BackendError(format!(
                "Failed to publish message: {e}"
            )));
        }
        self.telemetry.sent(ChannelOperation::Send, start);
        Ok(message.id)
    }

    /// Waits up to five seconds for the first message; an empty batch means none arrived.
    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.drain(max_messages, Some(RECEIVE_WAIT)).await
    }

    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.drain(max_messages, None).await
    }

    async fn subscribe(
        &self,
        consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, Message>> {
        self.ensure_open()?;
        let group = consumer_group.or_else(|| self.queue_group.clone());
        let mut subscriber = subscribe_to(&self.client, &self.subject, group).await?;
        let telemetry = self.telemetry.clone();
        let stream = async_stream::stream! {
            while let Some(delivered) = subscriber.next().await {
                match decode(&delivered.payload) {
                    Ok(message) => {
                        telemetry.received(1);
                        yield message;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "dropping undecodable NATS message");
                        telemetry.failed(ChannelOperation::Receive);
                    }
                }
            }
        };
        Ok(Box::pin(stream))
    }

    /// Publishes to every live subscription. Core NATS does not report how many received the
    /// message, so the count is always zero.
    async fn publish(&self, message: Message) -> ChannelResult<u32> {
        self.send(message).await?;
        Ok(0)
    }

    async fn ack(&self, _message_id: &str) -> ChannelResult<()> {
        Err(ChannelError::NotSupported(
            "core NATS has no message acknowledgement".to_string(),
        ))
    }

    async fn nack(
        &self,
        _message_id: &str,
        _requeue: bool,
        _delay: Option<Duration>,
    ) -> ChannelResult<()> {
        Err(ChannelError::NotSupported(
            "core NATS has no redelivery or dead-lettering".to_string(),
        ))
    }

    /// This backend has no deferral to clear.
    async fn expedite(&self) -> ChannelResult<u64> {
        Err(ChannelError::NotSupported("expedite".to_string()))
    }

    async fn get_stats(&self) -> ChannelResult<ChannelStats> {
        Ok(self.telemetry.snapshot(0))
    }

    async fn close(&self) -> ChannelResult<()> {
        self.closed.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    fn get_config(&self) -> &ChannelConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::{self, Fixture, Options};
    use plexspaces_proto::channel::v1::{ChannelProvider, DeliveryGuarantee};

    fn config(settings: NatsConfig) -> ChannelConfig {
        ChannelConfig {
            name: "orders".to_string(),
            provider: ChannelProvider::ChannelProviderNats as i32,
            delivery: DeliveryGuarantee::DeliveryGuaranteeAtMostOnce as i32,
            backend_config: Some(channel_config::BackendConfig::Nats(settings)),
            ..Default::default()
        }
    }

    #[test]
    fn jetstream_is_rejected() {
        let err = nats_settings(&config(NatsConfig {
            jetstream_enabled: true,
            ..Default::default()
        }))
        .unwrap_err();
        assert!(matches!(err, ChannelError::InvalidConfiguration(m) if m.contains("JetStream")));
    }

    #[test]
    fn missing_nats_config_is_rejected() {
        let mut cfg = config(NatsConfig::default());
        cfg.backend_config = None;
        assert!(matches!(
            nats_settings(&cfg),
            Err(ChannelError::InvalidConfiguration(_))
        ));
    }

    #[test]
    fn message_round_trips_every_field() {
        let message = Message {
            id: "id".into(),
            payload: b"body".to_vec(),
            idempotency_key: "k".into(),
            delivery_count: 2,
            headers: [("h".to_string(), "v".to_string())].into(),
            ..Default::default()
        };
        assert_eq!(decode(&encode(&message)).unwrap(), message);
        assert!(matches!(
            decode(&[0xff, 0xff]),
            Err(ChannelError::SerializationError(_))
        ));
    }

    #[test]
    fn subjects_are_scoped_and_never_use_the_bare_name() {
        let a = ChannelScope::new("tenant-a", "ns").subject("orders");
        let b = ChannelScope::new("tenant-b", "ns").subject("orders");
        assert_ne!(a, b);
        assert_eq!(a, "tenant-a.ns.orders");
    }

    struct NatsFixture;

    #[async_trait]
    impl Fixture for NatsFixture {
        fn provider(&self) -> ChannelProvider {
            ChannelProvider::ChannelProviderNats
        }

        async fn open(
            &self,
            scope: &ChannelScope,
            name: &str,
            _options: &Options,
        ) -> Arc<dyn Channel> {
            let servers = std::env::var("PLEXSPACES_TEST_NATS_URL")
                .unwrap_or_else(|_| "nats://127.0.0.1:54223".to_string());
            let mut cfg = config(NatsConfig {
                servers,
                ..Default::default()
            });
            cfg.name = name.to_string();
            Arc::new(NatsChannel::new(scope, cfg).await.expect("connect to NATS"))
        }

        async fn dead_lettered(&self, _: &ChannelScope, _: &str, _: &dyn Channel) -> usize {
            unreachable!("core NATS cannot dead-letter")
        }
    }

    #[tokio::test]
    #[ignore = "needs a NATS server (PLEXSPACES_TEST_NATS_URL, default nats://127.0.0.1:54223)"]
    async fn nats_conforms_to_the_channel_contract() {
        conformance::run_all(&NatsFixture).await;
    }

    #[tokio::test]
    #[ignore = "needs a NATS server (PLEXSPACES_TEST_NATS_URL, default nats://127.0.0.1:54223)"]
    async fn receive_sees_messages_published_after_construction() {
        let scope = ChannelScope::new("t", "ns");
        let channel = NatsFixture
            .open(&scope, "buffered", &Options::default())
            .await;
        let sender = NatsFixture
            .open(&scope, "buffered", &Options::default())
            .await;
        sender
            .send(Message {
                id: "1".into(),
                payload: b"x".to_vec(),
                ..Default::default()
            })
            .await
            .unwrap();
        let got = channel.receive(5).await.unwrap();
        assert_eq!(got.len(), 1);
    }
}
