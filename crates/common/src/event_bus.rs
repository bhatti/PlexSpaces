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

//! Typed publish/subscribe over the node's [`ChannelService`] topics.
//!
//! # Purpose
//! Components (the WebSocket registry, SWIM, the outbox relay, background tasks) tell each other
//! that something happened without holding a reference to each other, the way a Spring
//! application event bus does. Events are typed proto messages: a subscriber names the Rust type
//! it wants and receives decoded values.
//!
//! # Architecture Context
//! There is no new transport. The bus publishes the existing `plexspaces.common.v1.Message` with
//! `message_type` = the topic and the encoded event in `payload` (decision D11), over
//! `ChannelService` topics, so the channel provider config decides whether the bus is in-process
//! (default) or cluster-wide. One bus per node, built where the `ChannelService` appears and held
//! on the service locator (decision D9); never a process global.
//!
//! # Delivery contract
//! Exactly what `ChannelService` topics promise and no more: fan-out to the subscribers present
//! at publish time, no replay, no acknowledgement, and a subscriber that falls too far behind has
//! its stream ended. **An event is a hint.** Every consumer must re-read the authoritative state
//! and keep its own periodic fallback; a lost event may only cost latency.
//!
//! # Scopes
//! - **Tenant events** use [`EventBus::publish`]/[`EventBus::subscribe`] in the caller's
//!   `(tenant, namespace)`. A topic starting with [`SYS_TOPIC_PREFIX`] is refused there.
//! - **Framework events** (`sys/...`: a node came back, an outbox row is pending) are node-wide
//!   facts, not a tenant's. They use [`EventBus::publish_system`]/[`EventBus::subscribe_system`],
//!   which address the reserved [`SYSTEM_EVENT_TENANT`] (`RESERVED_TENANT_NAMES` guarantees no
//!   caller can hold it). The empty-tenant system scope cannot be used: `ChannelService` rejects
//!   an empty tenant. Only code that holds an `EventBus` can reach these topics.
//!
//! # Examples
//! ```
//! use plexspaces_common::event_bus::BusEvent;
//! use plexspaces_proto::events::v1::NodeReachableEvent;
//! assert_eq!(NodeReachableEvent::TOPIC, "sys/node-reachable");
//! ```

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use futures::stream::BoxStream;
use futures::StreamExt;
use plexspaces_proto::channel::v1::ChannelErrorCode;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::events::v1::{
    ActorEvent, NodeReachableEvent, NodeUnreachableEvent, OutboxPendingEvent,
};
use plexspaces_proto::tasks::v1::TaskCompletedEvent;

use crate::channel_service::ChannelService;
use crate::{RequestContext, RequestContextExt};

/// Prefix of the topics reserved for the framework.
pub const SYS_TOPIC_PREFIX: &str = "sys/";

/// Tenant under which framework events travel. Reserved: no caller can hold it.
pub const SYSTEM_EVENT_TENANT: &str = "system";

/// Namespace under which framework events travel.
pub const SYSTEM_EVENT_NAMESPACE: &str = "events";

/// An event type addressable on the bus. One topic per type keeps a subscriber from having to
/// decode a payload to find out whether it cares.
pub trait BusEvent: prost::Message + Default + Send + 'static {
    /// Topic name. Framework events use the reserved [`SYS_TOPIC_PREFIX`].
    const TOPIC: &'static str;
}

impl BusEvent for NodeReachableEvent {
    const TOPIC: &'static str = "sys/node-reachable";
}

impl BusEvent for NodeUnreachableEvent {
    const TOPIC: &'static str = "sys/node-unreachable";
}

impl BusEvent for OutboxPendingEvent {
    const TOPIC: &'static str = "sys/outbox-pending";
}

/// A tenant event (no `sys/` prefix): published in the emitting actor's own scope.
impl BusEvent for ActorEvent {
    const TOPIC: &'static str = "actor-events";
}

impl BusEvent for TaskCompletedEvent {
    const TOPIC: &'static str = "sys/task-completed";
}

/// Why a bus call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventBusError {
    /// The channel service is closed or the topic could not be opened.
    #[error("event bus unavailable: {0}")]
    Unavailable(String),
    /// The encoded event is larger than the channel service allows.
    #[error("event payload too large")]
    PayloadTooLarge,
    /// A tenant call addressed a `sys/` topic.
    #[error("topic {0} is reserved for the framework")]
    ReservedTopic(&'static str),
    /// A framework call addressed a topic without the `sys/` prefix.
    #[error("topic {0} is not a framework topic")]
    NotSystemTopic(&'static str),
    /// The backend failed (detail is logged where it happened).
    #[error("event bus backend error: {0}")]
    Backend(String),
}

impl EventBusError {
    fn from_channel(error: crate::channel_service::ChannelServiceError) -> Self {
        match error.code {
            ChannelErrorCode::ChannelErrorPayloadTooLarge => Self::PayloadTooLarge,
            ChannelErrorCode::ChannelErrorClosed | ChannelErrorCode::ChannelErrorNotFound => {
                Self::Unavailable(error.message)
            }
            _ => Self::Backend(error.message),
        }
    }
}

/// Typed publish/subscribe over the node's [`ChannelService`].
pub struct EventBus {
    channel: Arc<dyn ChannelService>,
    undecodable: Arc<AtomicU64>,
}

impl EventBus {
    /// A bus over `channel`.
    pub fn new(channel: Arc<dyn ChannelService>) -> Self {
        Self {
            channel,
            undecodable: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Payloads received by this bus's subscriptions that failed to decode (and were skipped).
    pub fn undecodable_count(&self) -> u64 {
        self.undecodable.load(Ordering::Relaxed)
    }

    /// Publish a tenant event in `ctx`'s `(tenant, namespace)`. Succeeds with no subscribers.
    pub async fn publish<E: BusEvent>(
        &self,
        ctx: &RequestContext,
        event: &E,
    ) -> Result<(), EventBusError> {
        if E::TOPIC.starts_with(SYS_TOPIC_PREFIX) {
            return Err(EventBusError::ReservedTopic(E::TOPIC));
        }
        self.send(ctx, event).await
    }

    /// Subscribe to a tenant event type in `ctx`'s `(tenant, namespace)`. A payload that fails to
    /// decode is skipped and counted, so one bad publisher cannot end the stream.
    pub async fn subscribe<E: BusEvent>(
        &self,
        ctx: &RequestContext,
    ) -> Result<BoxStream<'static, E>, EventBusError> {
        if E::TOPIC.starts_with(SYS_TOPIC_PREFIX) {
            return Err(EventBusError::ReservedTopic(E::TOPIC));
        }
        self.receive(ctx).await
    }

    /// Publish a framework event (a `sys/` topic) node-wide.
    pub async fn publish_system<E: BusEvent>(&self, event: &E) -> Result<(), EventBusError> {
        if !E::TOPIC.starts_with(SYS_TOPIC_PREFIX) {
            return Err(EventBusError::NotSystemTopic(E::TOPIC));
        }
        self.send(&system_context(), event).await
    }

    /// Subscribe to a framework event type (a `sys/` topic).
    pub async fn subscribe_system<E: BusEvent>(
        &self,
    ) -> Result<BoxStream<'static, E>, EventBusError> {
        if !E::TOPIC.starts_with(SYS_TOPIC_PREFIX) {
            return Err(EventBusError::NotSystemTopic(E::TOPIC));
        }
        self.receive(&system_context()).await
    }

    async fn send<E: BusEvent>(
        &self,
        ctx: &RequestContext,
        event: &E,
    ) -> Result<(), EventBusError> {
        let message = Message {
            id: ulid::Ulid::new().to_string(),
            message_type: E::TOPIC.to_string(),
            payload: event.encode_to_vec(),
            timestamp: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
            ..Default::default()
        };
        self.channel
            .publish_to_topic(ctx, E::TOPIC, message)
            .await
            .map(|_| ())
            .map_err(EventBusError::from_channel)
    }

    async fn receive<E: BusEvent>(
        &self,
        ctx: &RequestContext,
    ) -> Result<BoxStream<'static, E>, EventBusError> {
        let stream = self
            .channel
            .subscribe_to_topic(ctx, E::TOPIC)
            .await
            .map_err(EventBusError::from_channel)?;
        let undecodable = Arc::clone(&self.undecodable);
        Ok(stream
            .filter_map(move |message| {
                let decoded = E::decode(message.payload.as_slice());
                if decoded.is_err() {
                    undecodable.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(topic = E::TOPIC, "event bus skipped an undecodable payload");
                }
                futures::future::ready(decoded.ok())
            })
            .boxed())
    }
}

/// The scope under which framework events travel.
fn system_context() -> RequestContext {
    // Not `system_admin()`: that scope has an empty tenant, which ChannelService rejects. The
    // tenant name is reserved, so no request can ever address these topics.
    RequestContext::new_without_auth(
        SYSTEM_EVENT_TENANT.to_string(),
        SYSTEM_EVENT_NAMESPACE.to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_service::{ChannelServiceError, MessageStream};
    use async_trait::async_trait;
    use plexspaces_proto::events::v1::NodeReachableSource;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::sync::broadcast;

    /// A topic-only `ChannelService` double keyed like the real one: `(tenant, namespace, name)`.
    #[derive(Default)]
    struct Topics(Mutex<HashMap<(String, String, String), broadcast::Sender<Message>>>);

    impl Topics {
        fn sender(&self, ctx: &RequestContext, name: &str) -> broadcast::Sender<Message> {
            let key = (
                ctx.tenant_id().to_string(),
                ctx.namespace().to_string(),
                name.to_string(),
            );
            self.0
                .lock()
                .unwrap()
                .entry(key)
                .or_insert_with(|| broadcast::channel(16).0)
                .clone()
        }
    }

    #[async_trait]
    impl ChannelService for Topics {
        async fn send_to_queue(
            &self,
            _: &RequestContext,
            _: &str,
            _: Message,
        ) -> Result<String, ChannelServiceError> {
            unreachable!("the bus only uses topics")
        }
        async fn publish_to_topic(
            &self,
            ctx: &RequestContext,
            topic: &str,
            message: Message,
        ) -> Result<String, ChannelServiceError> {
            Ok(self
                .sender(ctx, topic)
                .send(message)
                .unwrap_or(0)
                .to_string())
        }
        async fn subscribe_to_topic(
            &self,
            ctx: &RequestContext,
            topic: &str,
        ) -> Result<MessageStream, ChannelServiceError> {
            let rx = self.sender(ctx, topic).subscribe();
            Ok(tokio_stream_from(rx))
        }
        async fn receive_from_queue(
            &self,
            _: &RequestContext,
            _: &str,
            _: Option<std::time::Duration>,
        ) -> Result<Option<Message>, ChannelServiceError> {
            unreachable!("the bus only uses topics")
        }
        async fn shutdown(&self) {}
    }

    fn tokio_stream_from(rx: broadcast::Receiver<Message>) -> MessageStream {
        futures::stream::unfold(rx, |mut rx| async move {
            loop {
                match rx.recv().await {
                    Ok(message) => return Some((message, rx)),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
        .boxed()
    }

    fn bus() -> (EventBus, Arc<Topics>) {
        let topics = Arc::new(Topics::default());
        (EventBus::new(topics.clone()), topics)
    }

    fn reachable(node: &str) -> NodeReachableEvent {
        NodeReachableEvent {
            node_id: node.to_string(),
            source: NodeReachableSource::NodeReachableSourceSwimProbe as i32,
            observed_at: None,
        }
    }

    #[tokio::test]
    async fn a_system_event_round_trips_to_a_subscriber() {
        let (bus, _) = bus();
        let mut stream = bus.subscribe_system::<NodeReachableEvent>().await.unwrap();
        bus.publish_system(&reachable("n1")).await.unwrap();
        assert_eq!(stream.next().await.unwrap().node_id, "n1");
    }

    #[tokio::test]
    async fn a_subscriber_of_one_type_never_sees_another() {
        let (bus, _) = bus();
        let mut reach = bus.subscribe_system::<NodeReachableEvent>().await.unwrap();
        let mut unreach = bus
            .subscribe_system::<NodeUnreachableEvent>()
            .await
            .unwrap();
        bus.publish_system(&NodeUnreachableEvent {
            node_id: "gone".into(),
            observed_at: None,
        })
        .await
        .unwrap();
        bus.publish_system(&reachable("back")).await.unwrap();
        assert_eq!(unreach.next().await.unwrap().node_id, "gone");
        assert_eq!(reach.next().await.unwrap().node_id, "back");
    }

    #[tokio::test]
    async fn a_tenant_context_cannot_address_a_sys_topic() {
        let (bus, _) = bus();
        let ctx = RequestContext::new_without_auth("acme".into(), "ns".into());
        assert_eq!(
            bus.publish(&ctx, &reachable("n1")).await,
            Err(EventBusError::ReservedTopic("sys/node-reachable"))
        );
        assert!(matches!(
            bus.subscribe::<NodeReachableEvent>(&ctx).await,
            Err(EventBusError::ReservedTopic(_))
        ));
    }

    #[tokio::test]
    async fn framework_calls_are_refused_for_a_non_sys_topic() {
        #[derive(Clone, PartialEq, prost::Message)]
        struct TenantEvent {
            #[prost(string, tag = "1")]
            note: String,
        }
        impl BusEvent for TenantEvent {
            const TOPIC: &'static str = "orders/created";
        }
        let (bus, _) = bus();
        assert_eq!(
            bus.publish_system(&TenantEvent::default()).await,
            Err(EventBusError::NotSystemTopic("orders/created"))
        );
        // And a tenant event works in a tenant scope, isolated from another tenant.
        let a = RequestContext::new_without_auth("a".into(), "ns".into());
        let b = RequestContext::new_without_auth("b".into(), "ns".into());
        let mut seen_by_b = bus.subscribe::<TenantEvent>(&b).await.unwrap();
        let mut seen_by_a = bus.subscribe::<TenantEvent>(&a).await.unwrap();
        bus.publish(&a, &TenantEvent { note: "x".into() })
            .await
            .unwrap();
        assert_eq!(seen_by_a.next().await.unwrap().note, "x");
        // b's first event is its own: a's event was never delivered to it.
        bus.publish(&b, &TenantEvent { note: "y".into() })
            .await
            .unwrap();
        assert_eq!(
            seen_by_b.next().await.unwrap().note,
            "y",
            "tenant b must not see tenant a's event"
        );
    }

    #[tokio::test]
    async fn an_undecodable_payload_is_skipped_counted_and_the_stream_survives() {
        let (bus, topics) = bus();
        let mut stream = bus.subscribe_system::<NodeReachableEvent>().await.unwrap();
        let garbage = Message {
            payload: vec![0xff, 0xff, 0xff],
            ..Default::default()
        };
        topics
            .sender(&system_context(), NodeReachableEvent::TOPIC)
            .send(garbage)
            .unwrap();
        bus.publish_system(&reachable("after")).await.unwrap();
        assert_eq!(stream.next().await.unwrap().node_id, "after");
        assert_eq!(bus.undecodable_count(), 1);
    }

    #[tokio::test]
    async fn publishing_with_no_subscribers_is_ok() {
        let (bus, _) = bus();
        bus.publish_system(&reachable("n")).await.unwrap();
    }

    #[test]
    fn framework_topics_are_distinct_and_reserved() {
        let topics = [
            NodeReachableEvent::TOPIC,
            NodeUnreachableEvent::TOPIC,
            OutboxPendingEvent::TOPIC,
            TaskCompletedEvent::TOPIC,
        ];
        let unique: std::collections::HashSet<_> = topics.iter().collect();
        assert_eq!(unique.len(), topics.len());
        assert!(topics.iter().all(|t| t.starts_with(SYS_TOPIC_PREFIX)));
        assert!(crate::scope_names::RESERVED_TENANT_NAMES.contains(&SYSTEM_EVENT_TENANT));
    }
}
