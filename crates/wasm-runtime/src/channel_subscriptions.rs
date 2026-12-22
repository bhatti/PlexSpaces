// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Topic subscriptions of one WASM actor, shared by the native-actor and `actor-world` hosts.
//!
//! The guest ABI cannot be called back, so a topic message reaches a subscriber the way every
//! other message does: it is sent to the actor's own mailbox and handled by its `handle-message`
//! with the publisher's message type. Each subscription is a pump task from the channel
//! service's stream to the node's message sender.
//!
//! ## Decisions
//! * Delivery is at-most-once, like the topic itself: a full mailbox drops the message
//!   (counted in `plexspaces_wasm_channel_subscription_dropped_total`) instead of blocking
//!   the topic's other subscribers. Rejected: buffering in the host, which hides a slow actor.
//! * A subscriber that falls too far behind has its stream ended by the channel service; its
//!   pump ends with it and the guest resubscribes. The id stays valid until unsubscribed.
//! * The table lives in the host of the instance, so dropping the instance (stop, restart,
//!   eviction) aborts every pump; nothing outlives the actor.
//! * At most [`MAX_SUBSCRIPTIONS_PER_ACTOR`] per actor, since each is a task and a stream.
//! * `filter` is a message-type filter: empty (all), an exact type, or a prefix ending in `*`
//!   (`order.*`). A `*` anywhere else is refused rather than guessed at.

use crate::HostFunctions;
use futures::StreamExt;
use plexspaces_actor::ActorId;
use plexspaces_common::channel_service::ChannelServiceError;
use plexspaces_proto::channel::v1::ChannelErrorCode;
use std::collections::HashMap;
use tokio::task::JoinHandle;

/// Topic subscriptions one actor may hold at once.
pub(crate) const MAX_SUBSCRIPTIONS_PER_ACTOR: usize = 32;

/// Longest message-type filter a guest may register (it is matched on every message).
const MAX_FILTER_LEN: usize = 256;

/// A message-type filter of a subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TypeFilter {
    All,
    Exact(String),
    Prefix(String),
}

impl TypeFilter {
    fn parse(filter: &str) -> Result<Self, ChannelServiceError> {
        if filter.len() > MAX_FILTER_LEN {
            return Err(ChannelServiceError::new(
                ChannelErrorCode::ChannelErrorInvalidConfiguration,
                format!("filter longer than {MAX_FILTER_LEN} bytes"),
            ));
        }
        match filter.find('*') {
            _ if filter.is_empty() => Ok(Self::All),
            None => Ok(Self::Exact(filter.to_string())),
            Some(at) if at == filter.len() - 1 => Ok(Self::Prefix(filter[..at].to_string())),
            Some(_) => Err(ChannelServiceError::new(
                ChannelErrorCode::ChannelErrorInvalidConfiguration,
                format!("invalid filter '{filter}': '*' is allowed only as the last character"),
            )),
        }
    }

    fn matches(&self, message_type: &str) -> bool {
        match self {
            Self::All => true,
            Self::Exact(exact) => message_type == exact,
            Self::Prefix(prefix) => message_type.starts_with(prefix.as_str()),
        }
    }
}

/// The pump tasks of one actor's subscriptions, keyed by subscription id.
pub(crate) struct ChannelSubscriptions {
    actor_id: ActorId,
    pumps: HashMap<String, JoinHandle<()>>,
}

impl ChannelSubscriptions {
    pub(crate) fn new(actor_id: ActorId) -> Self {
        Self {
            actor_id,
            pumps: HashMap::new(),
        }
    }

    /// Subscribes the actor to `topic`; returns the subscription id (a ULID).
    pub(crate) async fn subscribe(
        &mut self,
        host: &HostFunctions,
        topic: &str,
        filter: &str,
    ) -> Result<String, ChannelServiceError> {
        // A pump ends by itself when the channel closes its stream; free its slot.
        self.pumps.retain(|_, pump| !pump.is_finished());
        if self.pumps.len() >= MAX_SUBSCRIPTIONS_PER_ACTOR {
            return Err(ChannelServiceError::new(
                ChannelErrorCode::ChannelErrorFull,
                format!("at most {MAX_SUBSCRIPTIONS_PER_ACTOR} subscriptions per actor"),
            ));
        }
        let filter = TypeFilter::parse(filter)?;
        let sender = host.message_sender().cloned().ok_or_else(|| {
            ChannelServiceError::new(
                ChannelErrorCode::ChannelErrorNotSupported,
                "channel-subscribe needs the node's message sender, which is not configured",
            )
        })?;
        let mut stream = host.subscribe_to_topic(topic).await?;

        let actor = self.actor_id.to_string();
        let pump = tokio::spawn(async move {
            while let Some(message) = stream.next().await {
                if !filter.matches(&message.message_type) {
                    continue;
                }
                if let Err(error) = sender
                    .send_message(&actor, &actor, &message.message_type, &message.payload)
                    .await
                {
                    metrics::counter!("plexspaces_wasm_channel_subscription_dropped_total")
                        .increment(1);
                    tracing::debug!(actor_id = %actor, error = %error, "topic message not delivered");
                }
            }
        });
        let id = ulid::Ulid::new().to_string();
        self.pumps.insert(id.clone(), pump);
        Ok(id)
    }

    /// Ends a subscription; false when the id is unknown (never issued or already ended).
    pub(crate) fn unsubscribe(&mut self, subscription_id: &str) -> bool {
        match self.pumps.remove(subscription_id) {
            Some(pump) => {
                pump.abort();
                true
            }
            None => false,
        }
    }
}

impl Drop for ChannelSubscriptions {
    fn drop(&mut self) {
        for pump in self.pumps.values() {
            pump.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GuestMessageSender, GuestSendError, SendErrorKind};
    use plexspaces_actor::RequestContext;
    use plexspaces_channel::ChannelServiceImpl;
    use plexspaces_common::channel_service::ChannelService;
    use plexspaces_common::RequestContextExt as _;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    const TENANT: &str = "acme";
    const NAMESPACE: &str = "orders";
    const UNUSED: &str = "a subscription only sends messages";

    /// What a delivered message looked like to the node's sender: `(from, to, type, payload)`.
    type Delivered = (String, String, String, Vec<u8>);

    struct ChannelSender(mpsc::UnboundedSender<Delivered>);

    #[async_trait::async_trait]
    impl GuestMessageSender for ChannelSender {
        async fn send_message(
            &self,
            from: &str,
            to: &str,
            message_type: &str,
            message: &[u8],
        ) -> Result<(), GuestSendError> {
            let _ = self.0.send((
                from.into(),
                to.into(),
                message_type.into(),
                message.to_vec(),
            ));
            Ok(())
        }

        async fn ask(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Vec<u8>,
            _: u64,
        ) -> Result<Vec<u8>, GuestSendError> {
            Err(UNUSED.into())
        }

        async fn spawn_actor(
            &self,
            _: &str,
            _: &str,
            _: String,
            _: Vec<(String, String)>,
            _: Option<String>,
        ) -> Result<String, String> {
            Err(UNUSED.into())
        }

        async fn stop_actor(&self, _: &str, _: &str, _: u64) -> Result<(), String> {
            Err(UNUSED.into())
        }

        async fn link_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err(UNUSED.into())
        }

        async fn unlink_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err(UNUSED.into())
        }

        async fn monitor_actor(&self, _: &str, _: &str) -> Result<u64, String> {
            Err(UNUSED.into())
        }

        async fn demonitor_actor(&self, _: &str, _: u64) -> Result<(), String> {
            Err(UNUSED.into())
        }
    }

    struct FullMailbox;

    #[async_trait::async_trait]
    impl GuestMessageSender for FullMailbox {
        async fn send_message(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &[u8],
        ) -> Result<(), GuestSendError> {
            Err(GuestSendError::new(
                SendErrorKind::ResourceExhausted,
                "RESOURCE_EXHAUSTED: mailbox full (retry_after_ms=10)",
            ))
        }

        async fn ask(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Vec<u8>,
            _: u64,
        ) -> Result<Vec<u8>, GuestSendError> {
            Err(UNUSED.into())
        }

        async fn spawn_actor(
            &self,
            _: &str,
            _: &str,
            _: String,
            _: Vec<(String, String)>,
            _: Option<String>,
        ) -> Result<String, String> {
            Err(UNUSED.into())
        }

        async fn stop_actor(&self, _: &str, _: &str, _: u64) -> Result<(), String> {
            Err(UNUSED.into())
        }

        async fn link_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err(UNUSED.into())
        }

        async fn unlink_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err(UNUSED.into())
        }

        async fn monitor_actor(&self, _: &str, _: &str) -> Result<u64, String> {
            Err(UNUSED.into())
        }

        async fn demonitor_actor(&self, _: &str, _: u64) -> Result<(), String> {
            Err(UNUSED.into())
        }
    }

    fn actor() -> ActorId {
        ActorId::new("worker", "test", NAMESPACE, "node-a").unwrap()
    }

    fn host(
        service: &Arc<ChannelServiceImpl>,
        sender: Arc<dyn GuestMessageSender>,
    ) -> HostFunctions {
        HostFunctions::with_services(
            Some(sender),
            Some(service.clone() as Arc<dyn ChannelService>),
        )
        .with_tenant(TENANT.to_string(), NAMESPACE.to_string())
    }

    fn scope() -> RequestContext {
        RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string())
    }

    #[test]
    fn a_filter_is_empty_exact_or_a_trailing_prefix() {
        let all = TypeFilter::parse("").unwrap();
        let exact = TypeFilter::parse("order.created").unwrap();
        let prefix = TypeFilter::parse("order.*").unwrap();

        assert!(all.matches("anything"));
        assert!(exact.matches("order.created") && !exact.matches("order.created.v2"));
        assert!(prefix.matches("order.created") && !prefix.matches("invoice.created"));
        assert_eq!(
            TypeFilter::parse("order.*.created").unwrap_err().code,
            ChannelErrorCode::ChannelErrorInvalidConfiguration
        );
    }

    #[tokio::test]
    async fn a_published_message_reaches_the_actors_own_mailbox_with_its_type() {
        let service = Arc::new(ChannelServiceImpl::new());
        let (tx, mut delivered) = mpsc::unbounded_channel();
        let host = host(&service, Arc::new(ChannelSender(tx)));
        let mut subscriptions = ChannelSubscriptions::new(actor());

        subscriptions
            .subscribe(&host, "events", "order.*")
            .await
            .unwrap();
        host.publish_to_topic("events", "invoice.paid", b"skipped".to_vec())
            .await
            .unwrap();
        host.publish_to_topic("events", "order.created", b"kept".to_vec())
            .await
            .unwrap();

        let (from, to, message_type, payload) = delivered.recv().await.unwrap();
        let own = actor().to_string();
        assert_eq!((from, to), (own.clone(), own));
        assert_eq!(
            (message_type.as_str(), payload.as_slice()),
            ("order.created", &b"kept"[..])
        );
        assert_eq!(
            delivered.try_recv().unwrap_err(),
            mpsc::error::TryRecvError::Empty,
            "the filtered message is not delivered"
        );
    }

    #[tokio::test]
    async fn an_unsubscribed_actor_receives_nothing_more() {
        let service = Arc::new(ChannelServiceImpl::new());
        let (tx, mut delivered) = mpsc::unbounded_channel();
        let host = host(&service, Arc::new(ChannelSender(tx)));
        let mut subscriptions = ChannelSubscriptions::new(actor());
        let id = subscriptions.subscribe(&host, "events", "").await.unwrap();

        assert!(subscriptions.unsubscribe(&id));
        assert!(
            !subscriptions.unsubscribe(&id),
            "a second unsubscribe is a miss"
        );
        host.publish_to_topic("events", "late", vec![])
            .await
            .unwrap();
        drop(host);

        // The pump is aborted, so the sender (held by it) is dropped and the channel closes.
        assert!(delivered.recv().await.is_none());
    }

    #[tokio::test]
    async fn dropping_the_table_ends_every_pump() {
        let service = Arc::new(ChannelServiceImpl::new());
        let (tx, mut delivered) = mpsc::unbounded_channel();
        let host = host(&service, Arc::new(ChannelSender(tx)));
        let mut subscriptions = ChannelSubscriptions::new(actor());
        subscriptions.subscribe(&host, "a", "").await.unwrap();
        subscriptions.subscribe(&host, "b", "").await.unwrap();

        drop(subscriptions);
        drop(host);

        assert!(delivered.recv().await.is_none());
    }

    #[tokio::test]
    async fn the_number_of_subscriptions_per_actor_is_capped() {
        let service = Arc::new(ChannelServiceImpl::new());
        let (tx, _delivered) = mpsc::unbounded_channel();
        let host = host(&service, Arc::new(ChannelSender(tx)));
        let mut subscriptions = ChannelSubscriptions::new(actor());
        for _ in 0..MAX_SUBSCRIPTIONS_PER_ACTOR {
            subscriptions.subscribe(&host, "events", "").await.unwrap();
        }

        let refused = subscriptions
            .subscribe(&host, "events", "")
            .await
            .unwrap_err();

        assert_eq!(refused.code, ChannelErrorCode::ChannelErrorFull);
    }

    #[tokio::test]
    async fn subscribing_needs_a_message_sender_and_a_valid_filter() {
        let service = Arc::new(ChannelServiceImpl::new());
        let no_sender = HostFunctions::with_channel_service(service.clone())
            .with_tenant(TENANT.to_string(), NAMESPACE.to_string());
        let mut subscriptions = ChannelSubscriptions::new(actor());

        let refused = subscriptions
            .subscribe(&no_sender, "events", "")
            .await
            .unwrap_err();
        assert_eq!(refused.code, ChannelErrorCode::ChannelErrorNotSupported);

        let (tx, _delivered) = mpsc::unbounded_channel();
        let host = host(&service, Arc::new(ChannelSender(tx)));
        let invalid = subscriptions
            .subscribe(&host, "events", "a*b")
            .await
            .unwrap_err();
        assert_eq!(
            invalid.code,
            ChannelErrorCode::ChannelErrorInvalidConfiguration
        );
        assert_eq!(
            service.channel_count(),
            0,
            "a refused subscription opens nothing"
        );
    }

    #[tokio::test]
    async fn a_topic_message_a_full_mailbox_refuses_is_dropped_and_the_pump_goes_on() {
        let service = Arc::new(ChannelServiceImpl::new());
        let host = host(&service, Arc::new(FullMailbox));
        let mut subscriptions = ChannelSubscriptions::new(actor());
        let mut probe = service
            .subscribe_to_topic(&scope(), "events")
            .await
            .unwrap();
        subscriptions.subscribe(&host, "events", "").await.unwrap();

        host.publish_to_topic("events", "one", vec![])
            .await
            .unwrap();
        host.publish_to_topic("events", "two", vec![])
            .await
            .unwrap();

        // The other subscriber of the topic still sees both: the full mailbox blocked no one.
        assert_eq!(probe.next().await.unwrap().message_type, "one");
        assert_eq!(probe.next().await.unwrap().message_type, "two");
    }
}

#[cfg(test)]
mod filter_limit_tests {
    use super::*;

    #[test]
    fn a_filter_longer_than_the_cap_is_refused() {
        assert!(TypeFilter::parse(&"a".repeat(MAX_FILTER_LEN)).is_ok());
        assert_eq!(
            TypeFilter::parse(&"a".repeat(MAX_FILTER_LEN + 1))
                .unwrap_err()
                .code,
            ChannelErrorCode::ChannelErrorInvalidConfiguration
        );
    }
}
