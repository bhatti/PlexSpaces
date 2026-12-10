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

//! Streaming capability facet: tenant-scoped topics and queues for native actors.
//!
//! ## Purpose
//! Gives an actor the pub/sub and work-queue messaging a WASM guest gets from the channel host
//! calls: `publish`/`subscribe` on topics (every subscriber receives) and `send`/`receive` on
//! queues (one consumer receives), in the actor's own tenant and namespace.
//!
//! ## Design decisions
//! - A thin layer over the node's [`ChannelService`]: one messaging path and one tenant check.
//!   Config only narrows it: `name_prefix` and `max_payload_bytes`. Rejected: a stream type
//!   owned by the facet (it would duplicate the channel crate's queues, capacity limits and
//!   providers, and add a second set of delivery semantics).
//! - Delivery is what [`ChannelService`] promises, no more: a queue message is consumed when
//!   `receive` returns it (at-most-once), a topic is fan-out, and a subscriber that falls too
//!   far behind has its stream ended instead of buffering without bound. Acknowledgement and
//!   redelivery need a trait extension and are not offered here.
//! - Queues and topics share one name registry in the service, so the facet keeps them apart
//!   (`q/<name>` and `t/<name>` under `name_prefix`) and refuses `/` inside a name, so the
//!   mapping is one to one: a topic and a queue of the same name never meet.
//! - Payloads are bytes, capped by `max_payload_bytes` (default 256 KiB, below the service's
//!   1 MiB message limit) before the service is called. Large objects belong to the blob
//!   facet; chunked streaming of them can reuse this contract later.
//!
//! ## Example
//! ```rust,ignore
//! let stream = container.facet::<StreamingFacet>()?;
//! stream.publish("orders", payload).await?;
//! let mut events = stream.subscribe("orders").await?;
//! while let Some(event) = events.next().await { handle(event.payload); }
//! ```

use crate::capabilities::attach_scope;
use crate::{Facet, FacetError};
use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use plexspaces_common::channel_service::{ChannelService, ChannelServiceError};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Message;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

/// Default priority for the streaming facet.
pub const STREAMING_FACET_DEFAULT_PRIORITY: i32 = 25;

/// Default largest payload of one message: 256 KiB.
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 256 * 1024;

/// Message type the facet stamps on what it sends.
const MESSAGE_TYPE: &str = "stream";

/// Facet configuration; every key has a default, so `{}` is valid. An unknown key is refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StreamingFacetConfig {
    /// Prepended to every topic and queue name (empty: none); it must end in `/`. A naming
    /// partition inside the actor's tenant and namespace, not an access boundary.
    pub name_prefix: String,
    /// Largest payload `publish` and `send` accept, in bytes.
    pub max_payload_bytes: usize,
}

impl Default for StreamingFacetConfig {
    fn default() -> Self {
        Self {
            name_prefix: String::new(),
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
        }
    }
}

/// One message as the actor sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamMessage {
    /// Message id (a ULID unless the sender set another).
    pub id: String,
    /// The payload bytes.
    pub payload: Vec<u8>,
}

impl From<Message> for StreamMessage {
    fn from(message: Message) -> Self {
        Self {
            id: message.id,
            payload: message.payload,
        }
    }
}

/// Why a [`StreamingFacet`] call failed.
#[derive(Debug, thiserror::Error)]
pub enum StreamingError {
    /// The facet was never attached to an actor, so it has no tenant to act for.
    #[error("streaming facet is not attached")]
    NotAttached,

    /// The topic or queue name is empty or contains `/` (which would let two names map to one
    /// channel).
    #[error("name must be non-empty and must not contain '/'")]
    BadName,

    /// The payload is larger than `max_payload_bytes`; nothing was sent.
    #[error("payload of {size} bytes exceeds the limit of {limit} bytes")]
    PayloadTooLarge {
        /// The payload's size in bytes.
        size: usize,
        /// The configured limit.
        limit: usize,
    },

    /// The channel service refused or failed the call.
    #[error(transparent)]
    Service(#[from] ChannelServiceError),
}

/// Facet that publishes, subscribes, sends and receives through the node's channel service.
pub struct StreamingFacet {
    service: Arc<dyn ChannelService>,
    config: serde_json::Value,
    settings: StreamingFacetConfig,
    priority: i32,
    /// The actor's scope, set on attach.
    ctx: Option<RequestContext>,
}

impl StreamingFacet {
    /// Creates the facet over the node's channel service.
    ///
    /// # Errors
    /// [`FacetError::InvalidConfig`] for an unknown key, a key of the wrong type, a zero limit
    /// or a `name_prefix` that does not end in `/`.
    pub fn new(
        service: Arc<dyn ChannelService>,
        config: serde_json::Value,
        priority: i32,
    ) -> Result<Self, FacetError> {
        let settings =
            crate::capabilities::parse_settings::<StreamingFacetConfig>("streaming", &config)?;
        if !settings.name_prefix.is_empty() && !settings.name_prefix.ends_with('/') {
            return Err(FacetError::InvalidConfig(
                "streaming config: name_prefix must end in '/'".into(),
            ));
        }
        if settings.max_payload_bytes == 0 {
            return Err(FacetError::InvalidConfig(
                "streaming config: max_payload_bytes must be positive".into(),
            ));
        }
        Ok(Self {
            service,
            config,
            settings,
            priority,
            ctx: None,
        })
    }

    fn scope(&self) -> Result<&RequestContext, StreamingError> {
        self.ctx.as_ref().ok_or(StreamingError::NotAttached)
    }

    fn channel_name(&self, kind: char, name: &str) -> Result<String, StreamingError> {
        if name.is_empty() || name.contains('/') {
            return Err(StreamingError::BadName);
        }
        Ok(format!("{}{kind}/{name}", self.settings.name_prefix))
    }

    fn message(&self, payload: Vec<u8>) -> Result<Message, StreamingError> {
        let limit = self.settings.max_payload_bytes;
        if payload.len() > limit {
            return Err(StreamingError::PayloadTooLarge {
                size: payload.len(),
                limit,
            });
        }
        Ok(Message {
            id: ulid::Ulid::new().to_string(),
            message_type: MESSAGE_TYPE.to_string(),
            payload,
            ..Default::default()
        })
    }

    /// Publishes `payload` to every current subscriber of `topic`; returns the message id.
    ///
    /// # Errors
    /// `NotAttached`, `BadName`, `PayloadTooLarge` (nothing is sent), `Service`.
    pub async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<String, StreamingError> {
        let ctx = self.scope()?;
        let name = self.channel_name('t', topic)?;
        let message = self.message(payload)?;
        let id = message.id.clone();
        self.service.publish_to_topic(ctx, &name, message).await?;
        Ok(id)
    }

    /// The messages published to `topic` from now on. The stream ends when the subscriber falls
    /// too far behind or the node shuts down; dropping it unsubscribes.
    ///
    /// # Errors
    /// `NotAttached`, `BadName`, `Service`.
    pub async fn subscribe(
        &self,
        topic: &str,
    ) -> Result<BoxStream<'static, StreamMessage>, StreamingError> {
        let ctx = self.scope()?;
        let name = self.channel_name('t', topic)?;
        let stream = self.service.subscribe_to_topic(ctx, &name).await?;
        Ok(stream.map(StreamMessage::from).boxed())
    }

    /// Appends `payload` to `queue`; one consumer receives it. Returns the message id.
    ///
    /// # Errors
    /// `NotAttached`, `BadName`, `PayloadTooLarge` (nothing is sent), `Service` (a full queue
    /// is `ChannelErrorTimeout`/`ChannelErrorFull` after the service's own send wait).
    pub async fn send(&self, queue: &str, payload: Vec<u8>) -> Result<String, StreamingError> {
        let ctx = self.scope()?;
        let name = self.channel_name('q', queue)?;
        let message = self.message(payload)?;
        let id = message.id.clone();
        self.service.send_to_queue(ctx, &name, message).await?;
        Ok(id)
    }

    /// Takes one message from `queue`: `timeout` `None` waits, `Some(ZERO)` polls, `Some(d)`
    /// waits at most `d`; `Ok(None)` when nothing arrived. The message is consumed.
    ///
    /// # Errors
    /// `NotAttached`, `BadName`, `Service`.
    pub async fn receive(
        &self,
        queue: &str,
        timeout: Option<Duration>,
    ) -> Result<Option<StreamMessage>, StreamingError> {
        let ctx = self.scope()?;
        let name = self.channel_name('q', queue)?;
        let received = self.service.receive_from_queue(ctx, &name, timeout).await?;
        Ok(received.map(StreamMessage::from))
    }
}

#[async_trait]
impl Facet for StreamingFacet {
    fn facet_type(&self) -> &str {
        "streaming"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        config: serde_json::Value,
    ) -> Result<(), FacetError> {
        let (tenant_id, namespace) = attach_scope("StreamingFacet", &config)?;
        self.ctx = Some(RequestContext::new_without_auth(tenant_id, namespace));
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.ctx = None;
        Ok(())
    }

    fn get_config(&self) -> serde_json::Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::channel_service::MessageStream;
    use plexspaces_proto::channel::v1::ChannelErrorCode;
    use serde_json::json;
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;
    use tokio::sync::broadcast;

    type Key = (String, String, String);

    /// Channel service double: FIFO queues and broadcast topics per (tenant, namespace, name).
    #[derive(Default)]
    struct Channels {
        queues: Mutex<HashMap<Key, VecDeque<Message>>>,
        topics: Mutex<HashMap<Key, broadcast::Sender<Message>>>,
    }

    impl Channels {
        fn key(ctx: &RequestContext, name: &str) -> Key {
            (
                ctx.tenant_id().to_string(),
                ctx.namespace().to_string(),
                name.to_string(),
            )
        }

        fn topic(&self, key: Key) -> broadcast::Sender<Message> {
            self.topics
                .lock()
                .unwrap()
                .entry(key)
                .or_insert_with(|| broadcast::channel(16).0)
                .clone()
        }

        fn names(&self) -> Vec<String> {
            let queues = self.queues.lock().unwrap();
            let topics = self.topics.lock().unwrap();
            queues
                .keys()
                .chain(topics.keys())
                .map(|(_, _, name)| name.clone())
                .collect()
        }
    }

    #[async_trait]
    impl ChannelService for Channels {
        async fn send_to_queue(
            &self,
            ctx: &RequestContext,
            queue_name: &str,
            message: Message,
        ) -> Result<String, ChannelServiceError> {
            let id = message.id.clone();
            let mut queues = self.queues.lock().unwrap();
            queues
                .entry(Self::key(ctx, queue_name))
                .or_default()
                .push_back(message);
            Ok(id)
        }
        async fn publish_to_topic(
            &self,
            ctx: &RequestContext,
            topic_name: &str,
            message: Message,
        ) -> Result<String, ChannelServiceError> {
            let count = self
                .topic(Self::key(ctx, topic_name))
                .send(message)
                .unwrap_or(0);
            Ok(count.to_string())
        }
        async fn subscribe_to_topic(
            &self,
            ctx: &RequestContext,
            topic_name: &str,
        ) -> Result<MessageStream, ChannelServiceError> {
            let receiver = self.topic(Self::key(ctx, topic_name)).subscribe();
            Ok(
                futures::stream::unfold(receiver, |mut receiver| async move {
                    let message = receiver.recv().await.ok()?;
                    Some((message, receiver))
                })
                .boxed(),
            )
        }
        async fn receive_from_queue(
            &self,
            ctx: &RequestContext,
            queue_name: &str,
            _: Option<Duration>,
        ) -> Result<Option<Message>, ChannelServiceError> {
            let mut queues = self.queues.lock().unwrap();
            Ok(queues
                .get_mut(&Self::key(ctx, queue_name))
                .and_then(VecDeque::pop_front))
        }
        async fn shutdown(&self) {}
    }

    async fn attached(
        channels: &Arc<Channels>,
        tenant: &str,
        config: serde_json::Value,
    ) -> StreamingFacet {
        let mut facet = StreamingFacet::new(channels.clone(), config, 25).unwrap();
        facet
            .on_attach("a@n", json!({"_tenant_id": tenant, "_namespace": "ns"}))
            .await
            .unwrap();
        facet
    }

    #[tokio::test]
    async fn a_published_message_reaches_every_subscriber_of_the_topic() {
        let channels = Arc::new(Channels::default());
        let facet = attached(&channels, "acme", json!({})).await;
        let (mut one, mut two) = (
            facet.subscribe("orders").await.unwrap(),
            facet.subscribe("orders").await.unwrap(),
        );
        let id = facet.publish("orders", b"o1".to_vec()).await.unwrap();
        for stream in [&mut one, &mut two] {
            let got = stream.next().await.unwrap();
            assert_eq!(
                got,
                StreamMessage {
                    id: id.clone(),
                    payload: b"o1".to_vec()
                }
            );
        }
    }

    #[tokio::test]
    async fn a_queue_message_goes_to_one_consumer_in_order() {
        let channels = Arc::new(Channels::default());
        let facet = attached(&channels, "acme", json!({})).await;
        assert_eq!(
            facet.receive("jobs", Some(Duration::ZERO)).await.unwrap(),
            None
        );
        facet.send("jobs", b"1".to_vec()).await.unwrap();
        facet.send("jobs", b"2".to_vec()).await.unwrap();
        assert_eq!(
            facet.receive("jobs", None).await.unwrap().unwrap().payload,
            b"1"
        );
        assert_eq!(
            facet.receive("jobs", None).await.unwrap().unwrap().payload,
            b"2"
        );
        assert_eq!(
            facet.receive("jobs", None).await.unwrap(),
            None,
            "a message is consumed once"
        );
    }

    #[tokio::test]
    async fn tenants_and_kinds_never_share_a_channel() {
        let channels = Arc::new(Channels::default());
        let acme = attached(&channels, "acme", json!({})).await;
        let globex = attached(&channels, "globex", json!({})).await;
        acme.send("work", b"acme".to_vec()).await.unwrap();
        assert_eq!(globex.receive("work", None).await.unwrap(), None);
        // A topic and a queue of the same name are different channels.
        let mut events = acme.subscribe("work").await.unwrap();
        acme.publish("work", b"event".to_vec()).await.unwrap();
        assert_eq!(events.next().await.unwrap().payload, b"event");
        assert_eq!(
            acme.receive("work", None).await.unwrap().unwrap().payload,
            b"acme"
        );
    }

    #[tokio::test]
    async fn names_carry_the_prefix_and_kind_and_oversized_payloads_are_refused_unsent() {
        let channels = Arc::new(Channels::default());
        let facet = attached(
            &channels,
            "acme",
            json!({"name_prefix": "app1/", "max_payload_bytes": 4}),
        )
        .await;
        facet.send("jobs", b"ok".to_vec()).await.unwrap();
        facet.publish("news", b"ok".to_vec()).await.unwrap();
        let mut names = channels.names();
        names.sort();
        assert_eq!(names, ["app1/q/jobs", "app1/t/news"]);
        let error = facet.send("jobs", vec![0; 5]).await.unwrap_err();
        assert!(
            matches!(error, StreamingError::PayloadTooLarge { size: 5, limit: 4 }),
            "{error:?}"
        );
        assert!(matches!(
            facet.publish("", vec![]).await,
            Err(StreamingError::BadName)
        ));
        // A slash would make `t/q/jobs` reachable as topic `q/jobs` and as queue `jobs` under
        // prefix `t/`.
        assert!(matches!(
            facet.publish("q/jobs", vec![]).await,
            Err(StreamingError::BadName)
        ));
    }

    #[tokio::test]
    async fn calls_outside_attach_are_refused_and_the_config_is_checked() {
        let channels = Arc::new(Channels::default());
        let mut facet = StreamingFacet::new(channels.clone(), json!({}), 25).unwrap();
        assert!(matches!(
            facet.publish("t", vec![]).await,
            Err(StreamingError::NotAttached)
        ));
        assert!(matches!(
            facet.receive("q", None).await,
            Err(StreamingError::NotAttached)
        ));
        facet
            .on_attach("a@n", json!({"_tenant_id": "t", "_namespace": ""}))
            .await
            .unwrap();
        assert!(facet.publish("t", vec![]).await.is_ok());
        facet.on_detach("a@n").await.unwrap();
        assert!(matches!(
            facet.publish("t", vec![]).await,
            Err(StreamingError::NotAttached)
        ));
        for bad in [
            json!({"name_prefx": "a/"}),
            json!({"name_prefix": "a"}),
            json!({"max_payload_bytes": 0}),
        ] {
            let error = StreamingFacet::new(channels.clone(), bad, 25)
                .err()
                .unwrap();
            assert!(matches!(error, FacetError::InvalidConfig(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn a_service_failure_reaches_the_caller_typed() {
        struct Failing;
        #[async_trait]
        impl ChannelService for Failing {
            async fn send_to_queue(
                &self,
                _: &RequestContext,
                _: &str,
                _: Message,
            ) -> Result<String, ChannelServiceError> {
                Err(ChannelServiceError::new(
                    ChannelErrorCode::ChannelErrorFull,
                    "full",
                ))
            }
            async fn publish_to_topic(
                &self,
                _: &RequestContext,
                _: &str,
                _: Message,
            ) -> Result<String, ChannelServiceError> {
                unreachable!()
            }
            async fn subscribe_to_topic(
                &self,
                _: &RequestContext,
                _: &str,
            ) -> Result<MessageStream, ChannelServiceError> {
                unreachable!()
            }
            async fn receive_from_queue(
                &self,
                _: &RequestContext,
                _: &str,
                _: Option<Duration>,
            ) -> Result<Option<Message>, ChannelServiceError> {
                unreachable!()
            }
            async fn shutdown(&self) {}
        }
        let mut facet = StreamingFacet::new(Arc::new(Failing), json!({}), 25).unwrap();
        facet
            .on_attach("a@n", json!({"_tenant_id": "t", "_namespace": "n"}))
            .await
            .unwrap();
        let error = facet.send("q", vec![]).await.unwrap_err();
        assert!(
            matches!(&error, StreamingError::Service(e) if e.code == ChannelErrorCode::ChannelErrorFull),
            "{error:?}"
        );
    }
}
