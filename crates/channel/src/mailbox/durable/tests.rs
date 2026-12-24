// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Pump decisions that need no backend timing: duplicate suppression, completed-key skipping,
//! lane hand-off, and the idle delay. Delivery end to end is covered in `tests/suite/durable.rs`.

use super::*;
use std::sync::atomic::Ordering;
use crate::mailbox::config::{mailbox_config_default, MailboxSettings};
use crate::mailbox::in_memory_idempotency_store::InMemoryIdempotencyStore;
use crate::{create_channel, ChannelError};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::channel::v1::{ChannelConfig, ChannelProvider, DeliveryGuarantee};
use plexspaces_service_traits::IdempotencyStore;
use std::sync::atomic::AtomicUsize;

struct Rig {
    pump: Pump,
    lane: mpsc::Receiver<ProtoMessage>,
    channel: Arc<dyn Channel>,
}

async fn rig(dedup: Option<Arc<Deduplicator>>) -> Rig {
    let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
    let config = ChannelConfig {
        name: "pump".into(),
        provider: ChannelProvider::ChannelProviderInMemory as i32,
        delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
        ..Default::default()
    };
    let channel: Arc<dyn Channel> = Arc::from(create_channel(&ctx, config).await.unwrap());
    let queue = Arc::new(MessageQueue::new(
        &MailboxSettings::resolve(&mailbox_config_default()).unwrap(),
    ));
    let (lane_tx, lane) = mpsc::channel(PUMP_LANE_CAPACITY);
    let pump = Pump {
        depth: queue.depth_counter(),
        queue,
        channel: Arc::clone(&channel),
        lane: lane_tx,
        link: Arc::new(DurableLink::new()),
        dedup,
        metrics: Arc::new(MailboxMetrics::new("t".into(), "ns".into(), "in_memory")),
    };
    Rig {
        pump,
        lane,
        channel,
    }
}

fn message(id: &str, key: &str) -> ProtoMessage {
    ProtoMessage {
        id: id.into(),
        idempotency_key: key.into(),
        ..Default::default()
    }
}

/// Send `message` and claim it back, as the writer and the pump's `try_receive` do.
async fn claimed(channel: &Arc<dyn Channel>, message: ProtoMessage) -> Vec<ProtoMessage> {
    channel.send(message).await.unwrap();
    channel.try_receive(8).await.unwrap()
}

#[tokio::test]
async fn a_claimed_message_reaches_the_lane_and_counts_toward_depth() {
    let mut rig = rig(None).await;
    let batch = claimed(&rig.channel, message("m1", "")).await;
    assert_eq!(rig.pump.forward(batch).await, Some(true));
    assert_eq!(rig.lane.recv().await.unwrap().id, "m1");
    assert_eq!(
        rig.pump.queue.depth(),
        1,
        "the receiver releases the slot when it reads the message"
    );
}

#[tokio::test]
async fn a_second_copy_of_a_message_still_held_is_dropped_until_it_is_settled() {
    let mut rig = rig(None).await;
    let batch = claimed(&rig.channel, message("m1", "")).await;
    assert_eq!(rig.pump.forward(batch.clone()).await, Some(true));
    assert_eq!(
        rig.pump.forward(batch.clone()).await,
        Some(false),
        "duplicate copy is skipped"
    );
    assert_eq!(rig.pump.queue.depth(), 1);

    rig.pump.link.finish("m1");
    assert_eq!(
        rig.pump.forward(batch).await,
        Some(true),
        "once settled, a redelivery is accepted"
    );
    assert_eq!(rig.pump.queue.depth(), 2);
    rig.lane.close();
}

#[tokio::test]
async fn a_message_whose_key_already_completed_is_acked_and_never_delivered() {
    let store: Arc<dyn IdempotencyStore> = Arc::new(InMemoryIdempotencyStore::new(
        10,
        std::time::Duration::from_secs(60),
    ));
    let dedup = Arc::new(Deduplicator::new(
        store,
        "t".into(),
        "ns".into(),
        "m1".into(),
    ));
    dedup.claim("order-7").await;
    dedup.complete("order-7").await;
    let mut rig = rig(Some(dedup)).await;

    let batch = claimed(&rig.channel, message("m1", "order-7")).await;
    assert_eq!(rig.pump.forward(batch).await, Some(false));
    assert_eq!(
        rig.lane.try_recv().unwrap_err(),
        mpsc::error::TryRecvError::Empty,
        "the handler must not run for a completed key"
    );
    assert!(
        matches!(
            rig.channel.ack("m1").await,
            Err(ChannelError::MessageNotFound(_))
        ),
        "already acked by the pump"
    );
    assert_eq!(rig.channel.get_stats().await.unwrap().messages_pending, 0);
    assert_eq!(rig.pump.queue.depth(), 0);
    assert!(
        rig.pump.link.begin("m1"),
        "the skipped message is no longer held"
    );
}

#[tokio::test]
async fn a_keyed_message_that_never_completed_is_delivered() {
    let store: Arc<dyn IdempotencyStore> = Arc::new(InMemoryIdempotencyStore::new(
        10,
        std::time::Duration::from_secs(60),
    ));
    let dedup = Arc::new(Deduplicator::new(
        store,
        "t".into(),
        "ns".into(),
        "m1".into(),
    ));
    dedup.claim("order-8").await; // claimed at enqueue, never completed: the node crashed mid-handler
    let mut rig = rig(Some(dedup)).await;

    let batch = claimed(&rig.channel, message("m1", "order-8")).await;
    assert_eq!(rig.pump.forward(batch).await, Some(true));
    assert_eq!(rig.lane.recv().await.unwrap().id, "m1");
}

#[tokio::test]
async fn forward_stops_and_releases_the_slot_when_the_actor_is_gone() {
    let rig = rig(None).await;
    let batch = claimed(&rig.channel, message("m1", "")).await;
    drop(rig.lane);
    assert_eq!(rig.pump.forward(batch).await, None);
    assert_eq!(rig.pump.queue.depth(), 0);
    assert!(
        rig.pump.link.begin("m1"),
        "an undelivered message is not left marked as held"
    );
}

#[tokio::test]
async fn the_idle_ceiling_is_half_the_visibility_timeout_within_bounds() {
    let ceiling_for = |seconds: Option<i64>| {
        let seconds = seconds.map(|s| prost_types::Duration {
            seconds: s,
            nanos: 0,
        });
        async move {
            let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
            let config = ChannelConfig {
                name: "idle".into(),
                provider: ChannelProvider::ChannelProviderInMemory as i32,
                visibility_timeout: seconds,
                ..Default::default()
            };
            let channel = create_channel(&ctx, config).await.unwrap();
            idle_for(channel.as_ref()).ceiling()
        }
    };
    assert_eq!(
        ceiling_for(None).await,
        Duration::from_secs(15),
        "the 30 s default re-reads every 15 s at most"
    );
    assert_eq!(ceiling_for(Some(20)).await, Duration::from_secs(10));
    assert_eq!(
        ceiling_for(Some(1)).await,
        wake::IDLE_FLOOR,
        "never below the floor"
    );
    assert_eq!(
        ceiling_for(Some(3600)).await,
        wake::IDLE_CEILING,
        "never above the ceiling"
    );
}

#[tokio::test]
async fn a_message_is_held_until_settled_and_only_a_held_one_reports_a_claim() {
    let link = DurableLink::new();
    assert!(
        !link.finish("ctrl"),
        "never claimed: nothing to ack or nack"
    );
    assert!(link.begin("m1"));
    assert!(link.finish("m1"), "claimed by the pump");
    assert!(!link.finish("m1"), "already settled");
}

#[tokio::test(start_paused = true)]
async fn a_stopped_pump_ends_whether_it_was_idle_or_never_started() {
    let rig = rig(None).await;
    let link = Arc::clone(&rig.pump.link);
    let handle = tokio::spawn(rig.pump.run());
    // Let the pump read the empty backend and go idle first.
    tokio::task::yield_now().await;
    link.stop();
    tokio::time::timeout(Duration::from_secs(60), handle)
        .await
        .expect("pump must end after stop")
        .unwrap();

    let rig = self::rig(None).await;
    rig.pump.link.stop();
    tokio::time::timeout(Duration::from_secs(60), rig.pump.run())
        .await
        .expect("stop before run ends it at once");
}

/// A real channel whose first `failures` sends fail, the way a backend does under lock contention
/// or a short outage. It delegates to the channel it wraps, so persistence itself is not faked;
/// only the failure is injected, which no healthy backend produces on demand.
struct FlakySend {
    inner: Arc<dyn Channel>,
    failures: AtomicUsize,
    attempts: AtomicUsize,
}

impl FlakySend {
    fn new(inner: Arc<dyn Channel>, failures: usize) -> Self {
        Self {
            inner,
            failures: AtomicUsize::new(failures),
            attempts: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl Channel for FlakySend {
    async fn send(&self, message: ProtoMessage) -> crate::ChannelResult<String> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let flaky = self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        match flaky {
            Ok(_) => Err(ChannelError::BackendError("database is locked".into())),
            Err(_) => self.inner.send(message).await,
        }
    }
    async fn receive(&self, max: u32) -> crate::ChannelResult<Vec<ProtoMessage>> {
        self.inner.receive(max).await
    }
    async fn try_receive(&self, max: u32) -> crate::ChannelResult<Vec<ProtoMessage>> {
        self.inner.try_receive(max).await
    }
    async fn subscribe(
        &self,
        group: Option<String>,
    ) -> crate::ChannelResult<futures::stream::BoxStream<'static, ProtoMessage>> {
        self.inner.subscribe(group).await
    }
    async fn publish(&self, message: ProtoMessage) -> crate::ChannelResult<u32> {
        self.inner.publish(message).await
    }
    async fn ack(&self, id: &str) -> crate::ChannelResult<()> {
        self.inner.ack(id).await
    }
    async fn nack(
        &self,
        id: &str,
        requeue: bool,
        delay: Option<Duration>,
    ) -> crate::ChannelResult<()> {
        self.inner.nack(id, requeue, delay).await
    }
    /// This backend has no deferral to clear.
    async fn expedite(&self) -> crate::ChannelResult<u64> {
        Err(ChannelError::NotSupported("expedite".to_string()))
    }

    async fn get_stats(&self) -> crate::ChannelResult<plexspaces_proto::channel::v1::ChannelStats> {
        self.inner.get_stats().await
    }
    async fn close(&self) -> crate::ChannelResult<()> {
        self.inner.close().await
    }
    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
    fn get_config(&self) -> &ChannelConfig {
        self.inner.get_config()
    }
}

fn metrics() -> MailboxMetrics {
    MailboxMetrics::new("t".into(), "ns".into(), "in_memory")
}

#[tokio::test(start_paused = true)]
async fn a_transient_persist_failure_is_retried_until_it_succeeds() {
    let rig = rig(None).await;
    let flaky = FlakySend::new(Arc::clone(&rig.channel), 3);
    let link = DurableLink::new();

    assert!(persist(&flaky, message("m1", ""), &link, &metrics()).await);

    assert_eq!(
        flaky.attempts.load(Ordering::SeqCst),
        4,
        "three failures then the success"
    );
    assert!(
        link.failure().is_none(),
        "a transient failure does not poison the mailbox"
    );
    assert_eq!(
        rig.channel.try_receive(8).await.unwrap().len(),
        1,
        "the message reached the backend once"
    );
}

#[tokio::test(start_paused = true)]
async fn persisting_gives_up_after_bounded_attempts_without_poisoning_the_mailbox() {
    let rig = rig(None).await;
    let flaky = FlakySend::new(Arc::clone(&rig.channel), usize::MAX);
    let link = DurableLink::new();
    let start = tokio::time::Instant::now();

    assert!(!persist(&flaky, message("m1", ""), &link, &metrics()).await);

    assert_eq!(
        flaky.attempts.load(Ordering::SeqCst),
        PERSIST_ATTEMPTS as usize
    );
    assert!(
        link.failure().is_none(),
        "the next message gets a fresh set of attempts"
    );
    // 5+10+20+40+80+160+320 ms: bounded, and well under a second per doubling step cap.
    assert_eq!(start.elapsed(), Duration::from_millis(635));
    assert!(rig.channel.try_receive(8).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_closed_channel_fails_the_link_and_the_writer_discards_what_is_still_staged() {
    let rig = rig(None).await;
    rig.channel.close().await.unwrap();
    let link = Arc::new(DurableLink::new());
    let metrics = Arc::new(metrics());
    for id in ["m1", "m2", "m3"] {
        rig.pump.queue.offer(message(id, "")).unwrap().expect("admitted");
    }
    rig.pump.queue.close();

    run_writer(
        Arc::clone(&rig.pump.queue),
        Arc::clone(&rig.channel),
        "c".into(),
        Arc::clone(&link),
        metrics,
    )
    .await;

    let reason = link
        .failure()
        .expect("a closed channel can never persist again");
    assert!(reason.contains("closed"), "{reason}");
    assert_eq!(rig.pump.queue.depth(), 0, "no staged message keeps a slot");
    assert!(
        rig.pump.queue.is_closed_and_drained(),
        "shutdown would not wait on discarded messages"
    );
}

#[test]
fn the_redelivery_backoff_grows_with_the_delivery_count_up_to_the_cap() {
    let first = redelivery_backoff(0);
    assert!(
        first >= Duration::from_millis(50) && first <= Duration::from_millis(100),
        "{first:?}"
    );
    let third = redelivery_backoff(2);
    assert!(
        third >= Duration::from_millis(200) && third <= Duration::from_millis(400),
        "{third:?}"
    );
    assert!(redelivery_backoff(40) <= Duration::from_secs(30));
    assert!(redelivery_backoff(u32::MAX) <= Duration::from_secs(30));
}
