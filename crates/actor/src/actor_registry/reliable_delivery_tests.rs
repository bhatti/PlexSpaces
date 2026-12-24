// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reliable send: a local target is delivered directly only, a remote one goes through a
//! per-node circuit breaker and spills to the outbox in order. No sleeps: the clock is paused
//! and the transport and outbox are counting doubles.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_channel::Channel as _;
use plexspaces_common::outbox_service::{OutboxService, OutboxServiceError};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::outbox::v1::{DeliveryPolicy, OutboxStatus, SpillMode};

use super::{ActorRegistrationParams, ActorRegistry, ActorRegistryError};
use crate::actor_ref::ActorRefError;
use crate::actor_context::ActorSendError;
use crate::{ActorId, ActorService, MessageSender, RequestContext, RequestContextExt};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const TENANT: &str = "t1";
const NS: &str = "ns";

/// A transport to the remote node: counts attempts, fails with `Unavailable` while `down`, and
/// records the payload of every delivered message.
#[derive(Default)]
struct Peer {
    attempts: AtomicUsize,
    down: AtomicBool,
    /// 1: answers NotFound, 2: answers Failed (the node is up but refuses).
    refuse: std::sync::atomic::AtomicU8,
    delivered: Mutex<Vec<Vec<u8>>>,
}

#[async_trait]
impl ActorService for Peer {
    async fn send(
        &self,
        _: &RequestContext,
        _: &str,
        message: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            return Err(plexspaces_service_traits::ActorSendError::Unavailable(
                "peer down".into(),
            ));
        }
        match self.refuse.load(Ordering::SeqCst) {
            1 => return Err(ActorSendError::NotFound("no such actor".into())),
            2 => return Err(ActorSendError::Failed("refused".into())),
            _ => {}
        }
        self.delivered.lock().unwrap().push(message.payload);
        Ok(String::new())
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<crate::SpawnedActorRef, BoxError> {
        Err("spawn is not used by these tests".into())
    }
}

/// An outbox that keeps each tenant's messages in order, each tagged with its destination node;
/// `pending_count` is the caller's queue and `backlog` the part of it for one node.
#[derive(Default)]
struct QueueOutbox {
    queues: Mutex<std::collections::HashMap<String, VecDeque<(String, Message)>>>,
    enqueues: AtomicUsize,
    status_fails: AtomicBool,
}

impl QueueOutbox {
    fn len(&self, tenant: &str) -> usize {
        self.queues.lock().unwrap().get(tenant).map_or(0, VecDeque::len)
    }

    fn front(&self, tenant: &str) -> Option<Message> {
        self.queues.lock().unwrap().get(tenant)?.front().map(|(_, m)| m.clone())
    }

    fn len_for(&self, tenant: &str, node: &str) -> usize {
        self.queues
            .lock()
            .unwrap()
            .get(tenant)
            .map_or(0, |q| q.iter().filter(|(to, _)| to == node).count())
    }

    fn pop_front(&self, tenant: &str) {
        if let Some(queue) = self.queues.lock().unwrap().get_mut(tenant) {
            queue.pop_front();
        }
    }
}

#[async_trait]
impl OutboxService for QueueOutbox {
    async fn enqueue(
        &self,
        ctx: &RequestContext,
        destination: &str,
        message: Message,
    ) -> Result<String, OutboxServiceError> {
        self.enqueues.fetch_add(1, Ordering::SeqCst);
        self.queues
            .lock()
            .unwrap()
            .entry(ctx.tenant_id().to_string())
            .or_default()
            .push_back((destination.to_string(), message));
        Ok(String::new())
    }

    async fn expedite(&self, _: &str) -> Result<u64, OutboxServiceError> {
        Ok(0)
    }

    async fn expedite_all(&self) -> Result<u64, OutboxServiceError> {
        Ok(0)
    }

    async fn backlog(&self, ctx: &RequestContext, destination: &str) -> Result<u64, OutboxServiceError> {
        if self.status_fails.load(Ordering::SeqCst) {
            return Err(OutboxServiceError::Backend("status unavailable".into()));
        }
        Ok(self.len_for(ctx.tenant_id(), destination) as u64)
    }

    async fn status(&self, ctx: &RequestContext) -> Result<OutboxStatus, OutboxServiceError> {
        if self.status_fails.load(Ordering::SeqCst) {
            return Err(OutboxServiceError::Backend("status unavailable".into()));
        }
        Ok(OutboxStatus {
            pending_count: self.len(ctx.tenant_id()) as u64,
            ..Default::default()
        })
    }

    async fn shutdown(&self, _: Duration) {}
}

/// A local actor whose mailbox is always full.
struct FullMailbox;

#[async_trait]
impl MessageSender for FullMailbox {
    async fn tell(&self, _: &RequestContext, _: Message) -> Result<(), BoxError> {
        Err(Box::new(ActorRefError::MailboxFull {
            depth: 8,
            capacity: 8,
            retry_after_ms: 10,
        }))
    }

    fn tenant_id(&self) -> Option<&str> {
        Some(TENANT)
    }

    fn local_state_handle(&self) -> Option<Arc<dyn crate::ActorStateHandle>> {
        None
    }

    async fn set_local_state_handle(&self, _: Option<Arc<dyn crate::ActorStateHandle>>) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn ctx() -> RequestContext {
    RequestContext::new_without_auth(TENANT.to_string(), NS.to_string())
}

fn msg(payload: &str) -> Message {
    Message {
        id: ulid::Ulid::new().to_string(),
        message_type: "cast".to_string(),
        payload: payload.as_bytes().to_vec(),
        ..Default::default()
    }
}

fn remote() -> ActorId {
    ActorId::new("worker", "worker", NS, "node-b").unwrap()
}

async fn registry_with(policy: DeliveryPolicy, peer: Arc<Peer>) -> ActorRegistry {
    let registry = ActorRegistry::new(
        "node-a".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    )
    .with_delivery_policy(policy);
    registry.set_actor_service(peer).await;
    registry
}

#[tokio::test]
async fn a_full_local_mailbox_is_returned_and_nothing_is_stored() {
    let registry = registry_with(DeliveryPolicy::default(), Arc::default()).await;
    let id = ActorId::new("local", "worker", NS, "node-a").unwrap();
    registry
        .register_actor(
            &ctx(),
            ActorRegistrationParams {
                actor_id: id.clone(),
                sender: Arc::new(FullMailbox),
                actor_type: "worker".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    let outbox = QueueOutbox::default();

    let err = registry
        .tell_reliable_via_service(&ctx(), &id, msg("a"), &outbox)
        .await
        .unwrap_err();

    assert!(matches!(err, ActorRegistryError::MailboxFull { .. }), "{err}");
    assert_eq!(outbox.enqueues.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_circuit_opens_after_the_threshold_and_fails_fast() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let registry = registry_with(DeliveryPolicy::default(), peer.clone()).await;

    for _ in 0..5 {
        registry.tell(&ctx(), &remote(), msg("x")).await.unwrap_err();
    }
    assert_eq!(peer.attempts.load(Ordering::SeqCst), 5);

    for _ in 0..100 {
        let err = registry.tell(&ctx(), &remote(), msg("x")).await.unwrap_err();
        assert!(matches!(err, ActorRegistryError::RemoteNodeUnavailable));
    }
    assert_eq!(
        peer.attempts.load(Ordering::SeqCst),
        5,
        "an open circuit makes no connection attempt"
    );
}

#[tokio::test]
async fn recovery_delivers_the_backlog_in_order_and_new_sends_queue_behind_it() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let registry = registry_with(DeliveryPolicy::default(), peer.clone()).await;
    // After the registry: pausing earlier would time out the SQLite pool of its object registry.
    tokio::time::pause();
    let outbox = QueueOutbox::default();
    for payload in ["1", "2", "3"] {
        registry
            .tell_reliable_via_service(&ctx(), &remote(), msg(payload), &outbox)
            .await
            .unwrap();
    }

    // The node returns; the open timeout (30 s) passes.
    peer.down.store(false, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(31)).await;

    // A send during the drain queues behind the backlog instead of overtaking it.
    let direct = registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("4"), &outbox)
        .await
        .unwrap();
    assert!(!direct);

    // The relay drains in order; its first delivery is the half-open probe.
    while let Some(next) = outbox.front(TENANT) {
        registry.tell(&ctx(), &remote(), next).await.unwrap();
        outbox.pop_front(TENANT);
    }
    let direct = registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("5"), &outbox)
        .await
        .unwrap();

    assert!(direct, "no backlog left: direct again");
    let order: Vec<_> = peer
        .delivered
        .lock()
        .unwrap()
        .iter()
        .map(|p| String::from_utf8(p.clone()).unwrap())
        .collect();
    assert_eq!(order, ["1", "2", "3", "4", "5"]);
}

#[tokio::test]
async fn a_healthy_remote_never_touches_the_outbox() {
    let peer = Arc::new(Peer::default());
    let registry = registry_with(DeliveryPolicy::default(), peer.clone()).await;
    let outbox = QueueOutbox::default();

    for _ in 0..10_000 {
        assert!(registry
            .tell_reliable_via_service(&ctx(), &remote(), msg("x"), &outbox)
            .await
            .unwrap());
    }

    assert_eq!(outbox.enqueues.load(Ordering::SeqCst), 0);
    assert_eq!(peer.attempts.load(Ordering::SeqCst), 10_000);
}

#[tokio::test]
async fn permanent_errors_are_returned_in_both_variants() {
    let registry = registry_with(DeliveryPolicy::default(), Arc::default()).await;
    let ghost = ActorId::new("ghost", "worker", NS, "node-a").unwrap();
    let outbox = QueueOutbox::default();
    let channel = plexspaces_channel::InMemoryChannel::new(
        &plexspaces_channel::ChannelScope::new(TENANT, NS),
        plexspaces_proto::channel::v1::ChannelConfig {
            name: "outbox".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let via_service = registry
        .tell_reliable_via_service(&ctx(), &ghost, msg("a"), &outbox)
        .await
        .unwrap_err();
    let via_channel = registry
        .tell_reliable(&ctx(), &ghost, msg("a"), &channel)
        .await
        .unwrap_err();

    assert!(matches!(via_service, ActorRegistryError::ActorNotFound(_)));
    assert!(matches!(via_channel, ActorRegistryError::ActorNotFound(_)));
    assert_eq!(outbox.enqueues.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn spill_never_returns_the_error_instead_of_storing() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let policy = DeliveryPolicy {
        spill: SpillMode::SpillModeNever as i32,
        ..Default::default()
    };
    let registry = registry_with(policy, peer).await;
    let outbox = QueueOutbox::default();

    let err = registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("a"), &outbox)
        .await
        .unwrap_err();

    assert!(matches!(err, ActorRegistryError::RemoteNodeUnavailable));
    assert_eq!(outbox.enqueues.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_spill_cap_refuses_when_the_outbox_is_full() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let policy = DeliveryPolicy {
        max_spill_messages: 2,
        ..Default::default()
    };
    let registry = registry_with(policy, peer).await;
    let outbox = QueueOutbox::default();
    for payload in ["1", "2"] {
        registry
            .tell_reliable_via_service(&ctx(), &remote(), msg(payload), &outbox)
            .await
            .unwrap();
    }

    let err = registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("3"), &outbox)
        .await
        .unwrap_err();

    assert!(matches!(err, ActorRegistryError::LimitReached(_)), "{err}");
    assert_eq!(outbox.len(TENANT), 2);
}

#[tokio::test]
async fn a_node_refusal_is_returned_and_never_stored() {
    let channel = plexspaces_channel::InMemoryChannel::new(
        &plexspaces_channel::ChannelScope::new(TENANT, NS),
        plexspaces_proto::channel::v1::ChannelConfig {
            name: "outbox".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for (refuse, check) in [
        (1u8, (|e: &ActorRegistryError| matches!(e, ActorRegistryError::ActorNotFound(_))) as fn(&_) -> bool),
        (2, |e| matches!(e, ActorRegistryError::SendFailed(_))),
    ] {
        let peer = Arc::new(Peer::default());
        peer.refuse.store(refuse, Ordering::SeqCst);
        let registry = registry_with(DeliveryPolicy::default(), peer.clone()).await;
        let outbox = QueueOutbox::default();

        let via_service = registry
            .tell_reliable_via_service(&ctx(), &remote(), msg("a"), &outbox)
            .await
            .unwrap_err();
        let via_channel = registry
            .tell_reliable(&ctx(), &remote(), msg("a"), &channel)
            .await
            .unwrap_err();

        assert!(check(&via_service) && check(&via_channel), "{via_service} / {via_channel}");
        assert_eq!(outbox.enqueues.load(Ordering::SeqCst), 0);
        assert_eq!(channel.get_stats().await.unwrap().messages_sent, 0);
    }
}

#[tokio::test]
async fn another_tenants_empty_outbox_does_not_release_a_backlog() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let registry = registry_with(DeliveryPolicy::default(), peer.clone()).await;
    // After the registry: pausing earlier would time out the SQLite pool of its object registry.
    tokio::time::pause();
    let outbox = QueueOutbox::default();
    registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("a1"), &outbox)
        .await
        .unwrap();

    peer.down.store(false, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(31)).await;
    let other = RequestContext::new_without_auth("t2".to_string(), NS.to_string());
    assert!(registry
        .tell_reliable_via_service(&other, &remote(), msg("b1"), &outbox)
        .await
        .unwrap());
    let direct = registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("a2"), &outbox)
        .await
        .unwrap();

    assert!(!direct, "t1 still has a backlog, whatever t2's outbox holds");
    assert_eq!(outbox.len(TENANT), 2);
}

#[tokio::test]
async fn an_unreadable_outbox_status_keeps_order_by_storing() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let registry = registry_with(DeliveryPolicy::default(), peer.clone()).await;
    // After the registry: pausing earlier would time out the SQLite pool of its object registry.
    tokio::time::pause();
    let outbox = QueueOutbox::default();
    registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("1"), &outbox)
        .await
        .unwrap();

    peer.down.store(false, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(31)).await;
    outbox.status_fails.store(true, Ordering::SeqCst);
    let direct = registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("2"), &outbox)
        .await
        .unwrap();

    assert!(!direct);
    assert_eq!(outbox.len(TENANT), 2);
}

#[tokio::test]
async fn a_spilled_message_expires_after_max_spill_age_unless_its_own_ttl_is_shorter() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let policy = DeliveryPolicy {
        max_spill_age: Some(prost_types::Duration { seconds: 60, nanos: 0 }),
        ..Default::default()
    };
    let registry = registry_with(policy, peer).await;
    let outbox = QueueOutbox::default();
    let mut shorter = msg("short");
    shorter.ttl = Some(prost_types::Duration { seconds: 5, nanos: 0 });
    for message in [msg("plain"), shorter] {
        registry
            .tell_reliable_via_service(&ctx(), &remote(), message, &outbox)
            .await
            .unwrap();
    }

    let plain = outbox.front(TENANT).unwrap();
    assert_eq!(plain.ttl.unwrap().seconds, 60);
    assert!(plain.timestamp.is_some());
    outbox.pop_front(TENANT);
    assert_eq!(outbox.front(TENANT).unwrap().ttl.unwrap().seconds, 5);
}

#[tokio::test]
async fn a_spilled_message_keeps_what_is_left_of_its_own_ttl() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let policy = DeliveryPolicy {
        max_spill_age: Some(prost_types::Duration { seconds: 600, nanos: 0 }),
        ..Default::default()
    };
    let registry = registry_with(policy, peer).await;
    let outbox = QueueOutbox::default();
    let mut aged = msg("aged");
    aged.ttl = Some(prost_types::Duration { seconds: 100, nanos: 0 });
    aged.timestamp = Some(prost_types::Timestamp::from(
        std::time::SystemTime::now() - Duration::from_secs(90),
    ));

    registry
        .tell_reliable_via_service(&ctx(), &remote(), aged, &outbox)
        .await
        .unwrap();

    let ttl = outbox.front(TENANT).unwrap().ttl.unwrap().seconds;
    assert!((9..=10).contains(&ttl), "about 10 s were left, got {ttl}");
}

#[tokio::test]
async fn a_backlog_for_one_node_does_not_queue_sends_to_another_node() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let registry = registry_with(DeliveryPolicy::default(), peer.clone()).await;
    let outbox = QueueOutbox::default();
    let down = remote();
    registry
        .tell_reliable_via_service(&ctx(), &down, msg("for-b"), &outbox)
        .await
        .unwrap();
    let healthy = ActorId::new("worker", "worker", NS, "node-c").unwrap();
    peer.down.store(false, Ordering::SeqCst);

    registry
        .tell_reliable_via_service(&ctx(), &healthy, msg("for-c"), &outbox)
        .await
        .unwrap();
    registry
        .tell_reliable_via_service(&ctx(), &down, msg("for-b-2"), &outbox)
        .await
        .unwrap();

    assert_eq!(outbox.len_for(TENANT, "node-c"), 0, "node-c went direct");
    assert_eq!(outbox.len_for(TENANT, down.node_id()), 2, "node-b stays ordered");
}

#[tokio::test]
async fn the_spill_cap_counts_only_the_target_nodes_messages() {
    let peer = Arc::new(Peer::default());
    peer.down.store(true, Ordering::SeqCst);
    let policy = DeliveryPolicy { max_spill_messages: 1, ..Default::default() };
    let registry = registry_with(policy, peer).await;
    let outbox = QueueOutbox::default();
    let other = ActorId::new("worker", "worker", NS, "node-c").unwrap();
    registry.tell_reliable_via_service(&ctx(), &other, msg("c"), &outbox).await.unwrap();

    registry
        .tell_reliable_via_service(&ctx(), &remote(), msg("b"), &outbox)
        .await
        .unwrap();

    assert_eq!(outbox.len(TENANT), 2);
}
