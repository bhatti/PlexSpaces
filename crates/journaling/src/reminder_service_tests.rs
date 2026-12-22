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

//! Unit tests for `ReminderDispatcher` and `ReminderService`.
//!
//! Passes are driven with a manual clock, so fire times, leases and retries are deterministic
//! and nothing sleeps. The loop tests wait on channels for deliveries and use a tick so long
//! that only the wake-up can trigger a poll.

use super::*;
use crate::test_mocks::{MockActorFactory, MockStateChecker};
use crate::SqliteJournalStorage;
use async_trait::async_trait;
use plexspaces_common::ManualClock;
use plexspaces_proto::common::v1::Message as ProtoMessage;
use plexspaces_service_traits::SpawnedActorRef;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use tokio::sync::mpsc;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What an actor received: the scope the dispatcher sent under and the decoded reminder.
#[derive(Debug, PartialEq, Eq, Hash, Clone)]
struct Delivery {
    tenant: String,
    namespace: String,
    actor_id: String,
    reminder: String,
}

/// `ActorService` recording deliveries, with switches to fail every send (`failing`) or to
/// answer that the target actor does not exist (`gone`).
struct RecordingService {
    sent: mpsc::UnboundedSender<Delivery>,
    failing: AtomicBool,
    gone: AtomicBool,
    attempts: AtomicUsize,
}

impl RecordingService {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Delivery>) {
        let (sent, received) = mpsc::unbounded_channel();
        let service = Arc::new(Self {
            sent,
            failing: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            attempts: AtomicUsize::new(0),
        });
        (service, received)
    }
}

#[async_trait]
impl ActorService for RecordingService {
    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<SpawnedActorRef, BoxError> {
        Err("spawn_actor not implemented for tests".into())
    }

    async fn send(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        message: ProtoMessage,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.gone.load(Ordering::SeqCst) {
            return Err(plexspaces_service_traits::ActorSendError::NotFound(
                "Actor not found".to_string(),
            ));
        }
        if self.failing.load(Ordering::SeqCst) {
            return Err("injected send failure".into());
        }
        assert_eq!(message.message_type, "ReminderFired");
        let fired: ReminderFired = prost::Message::decode(message.payload.as_slice()).unwrap();
        let _ = self.sent.send(Delivery {
            tenant: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            actor_id: actor_id.to_string(),
            reminder: fired.reminder_name,
        });
        Ok("message-id".to_string())
    }
}

/// Reports every actor as inactive and counts the activations the dispatcher requests.
struct InactiveActors {
    activations: AtomicUsize,
}

#[async_trait]
impl ActorStateChecker for InactiveActors {
    async fn is_actor_state_active(&self, _ctx: &RequestContext, _actor_id: &ActorId) -> bool {
        false
    }
}

#[async_trait]
impl ActorFactory for InactiveActors {
    async fn activate_virtual_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        self.activations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<
        Arc<dyn plexspaces_service_traits::MessageSender>,
        plexspaces_service_traits::ActorFactoryError,
    > {
        MockActorFactory.spawn_actor(ctx, spec, facets).await
    }

    async fn stop_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        MockActorFactory.stop_actor(ctx, actor_id).await
    }
}

/// Panics when asked about the poisoned actor, to show one bad delivery is contained.
struct PanickingChecker(String);

#[async_trait]
impl ActorStateChecker for PanickingChecker {
    async fn is_actor_state_active(&self, _ctx: &RequestContext, actor_id: &ActorId) -> bool {
        assert_ne!(actor_id.to_string(), self.0, "poisoned actor");
        true
    }
}

fn canonical(name: &str) -> String {
    ActorId::new(name, "reminder_actor", "default", "test-node")
        .expect("valid canonical actor id")
        .to_string()
}

/// A fixed instant `secs` after a base far from the epoch, so fire times are exact.
fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_000_000 + secs)
}

fn scope(tenant: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
}

/// A stored reminder state first due at `first`; `interval_secs` `None` makes it one-shot.
fn state(
    (tenant, namespace): (&str, &str),
    actor_id: &str,
    name: &str,
    interval_secs: Option<i64>,
    max_occurrences: i32,
    first: SystemTime,
) -> ReminderState {
    ReminderState {
        registration: Some(ReminderRegistration {
            actor_id: actor_id.to_string(),
            reminder_name: name.to_string(),
            interval: interval_secs.map(|seconds| prost_types::Duration { seconds, nanos: 0 }),
            first_fire_time: Some(prost_types::Timestamp::from(first)),
            callback_data: vec![],
            max_occurrences,
            tenant_id: tenant.to_string(),
            namespace: namespace.to_string(),
        }),
        last_fired: None,
        next_fire_time: Some(prost_types::Timestamp::from(first)),
        fire_count: 0,
        delivery_attempts: 0,
        is_active: true,
    }
}

const SCOPE_A: (&str, &str) = ("tenant-a", "ns-a");
const SCOPE_B: (&str, &str) = ("tenant-b", "ns-b");

async fn memory_storage() -> Arc<dyn JournalStorage> {
    Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap())
}

/// Unix milliseconds of `time`, the unit the shared [`ManualClock`] is set in.
fn ms_of(time: SystemTime) -> i64 {
    i64::try_from(unix_ms(time).unwrap()).unwrap()
}

/// A dispatcher over a [`ManualClock`]; its methods set the clock, then run the real code.
struct Rig {
    dispatcher: Arc<ReminderDispatcher>,
    clock: Arc<ManualClock>,
}

impl Rig {
    fn new(
        storage: Arc<dyn JournalStorage>,
        service: Arc<dyn ActorService>,
        checker: Arc<dyn ActorStateChecker>,
        factory: Arc<dyn ActorFactory>,
        attempt_timeout: Duration,
    ) -> Self {
        let clock = Arc::new(ManualClock::at(0));
        let dispatcher = ReminderDispatcher::with_clock(
            storage,
            service,
            checker,
            factory,
            clock.clone(),
            attempt_timeout,
        );
        Self { dispatcher, clock }
    }

    async fn poll_once(&self, now: SystemTime) -> PassReport {
        self.clock.set(ms_of(now));
        self.dispatcher.poll_once().await
    }

    async fn deliver(&self, reminder: ReminderState, now: SystemTime) -> bool {
        self.clock.set(ms_of(now));
        self.dispatcher.deliver(reminder).await
    }

    async fn advance(
        &self,
        ctx: &RequestContext,
        reminder: ReminderState,
        now: SystemTime,
        lease_ms: u64,
    ) {
        self.dispatcher.advance(ctx, reminder, now, lease_ms).await
    }
}

fn dispatcher_over(storage: Arc<dyn JournalStorage>, service: Arc<RecordingService>) -> Rig {
    Rig::new(
        storage,
        service,
        Arc::new(MockStateChecker),
        Arc::new(MockActorFactory),
        ATTEMPT_TIMEOUT,
    )
}

async fn register(
    storage: &Arc<dyn JournalStorage>,
    scope_of: (&str, &str),
    state: &ReminderState,
) {
    storage
        .register_reminder(&scope(scope_of.0, scope_of.1), state)
        .await
        .unwrap();
}

async fn stored(
    storage: &Arc<dyn JournalStorage>,
    scope_of: (&str, &str),
    actor_id: &str,
) -> Vec<ReminderState> {
    storage
        .load_reminders(&scope(scope_of.0, scope_of.1), actor_id)
        .await
        .unwrap()
}

fn drain(received: &mut mpsc::UnboundedReceiver<Delivery>) -> Vec<Delivery> {
    let mut deliveries = Vec::new();
    while let Ok(delivery) = received.try_recv() {
        deliveries.push(delivery);
    }
    deliveries
}

fn fire_ms(state: &ReminderState) -> u64 {
    next_fire_ms(state).unwrap()
}

#[tokio::test]
async fn recurring_reminder_is_rescheduled_by_its_interval() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service);
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "r", Some(10), 0, at(0)),
    )
    .await;

    dispatcher.poll_once(at(0)).await;
    assert_eq!(drain(&mut received).len(), 1);
    dispatcher.poll_once(at(5)).await;
    assert!(
        drain(&mut received).is_empty(),
        "not due before the interval elapsed"
    );
    dispatcher.poll_once(at(10)).await;
    assert_eq!(drain(&mut received).len(), 1);

    let reminders = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(reminders[0].fire_count, 2);
    assert_eq!(fire_ms(&reminders[0]), unix_ms(at(20)).unwrap());
    assert_eq!(
        reminders[0].last_fired,
        Some(prost_types::Timestamp::from(at(10)))
    );
}

#[tokio::test]
async fn reminder_is_retired_after_max_occurrences() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service);
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "r", Some(10), 3, at(0)),
    )
    .await;

    for step in 0..5 {
        dispatcher.poll_once(at(step * 10)).await;
    }

    assert_eq!(drain(&mut received).len(), 3);
    assert!(stored(&storage, SCOPE_A, &actor).await.is_empty());
}

#[tokio::test]
async fn one_shot_reminder_is_deleted_after_delivery() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service);
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "alarm", None, 1, at(0)),
    )
    .await;

    dispatcher.poll_once(at(0)).await;
    assert_eq!(drain(&mut received).len(), 1);
    assert!(stored(&storage, SCOPE_A, &actor).await.is_empty());

    dispatcher.poll_once(at(3600)).await;
    assert!(
        drain(&mut received).is_empty(),
        "a deleted reminder never fires again"
    );
}

#[tokio::test]
async fn failed_send_keeps_the_lease_and_is_retried_after_it_expires() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service.clone());
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "r", Some(3600), 0, at(0)),
    )
    .await;

    service.failing.store(true, Ordering::SeqCst);
    dispatcher.poll_once(at(0)).await;
    assert_eq!(service.attempts.load(Ordering::SeqCst), 1);
    assert!(drain(&mut received).is_empty());
    let leased = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(leased.len(), 1, "the reminder is not lost");
    assert_eq!(leased[0].fire_count, 0);
    assert_eq!(
        fire_ms(&leased[0]),
        unix_ms(at(0)).unwrap() + duration_ms(CLAIM_LEASE)
    );

    // While the lease is held the reminder is invisible, even to a healthy sender.
    service.failing.store(false, Ordering::SeqCst);
    dispatcher.poll_once(at(29)).await;
    assert!(drain(&mut received).is_empty());
    assert_eq!(service.attempts.load(Ordering::SeqCst), 1);

    dispatcher.poll_once(at(30)).await;
    assert_eq!(drain(&mut received).len(), 1);
    let advanced = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(advanced[0].fire_count, 1);
    assert_eq!(fire_ms(&advanced[0]), unix_ms(at(30 + 3600)).unwrap());
}

#[test]
fn lease_doubles_per_failed_attempt_up_to_the_backoff_cap() {
    let secs: Vec<u64> = (0..9)
        .map(|attempts| lease_for(attempts).as_secs())
        .collect();
    assert_eq!(secs, [30, 60, 120, 240, 480, 960, 1920, 3600, 3600]);
    assert_eq!(lease_for(u32::MAX), MAX_BACKOFF);
}

#[tokio::test]
async fn a_reminder_whose_actor_stays_missing_is_retired_after_three_attempts_not_ten() {
    let storage = memory_storage().await;
    let (service, _received) = RecordingService::new();
    service.gone.store(true, Ordering::SeqCst);
    let dispatcher = dispatcher_over(storage.clone(), service.clone());
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "r", Some(3600), 0, at(0)),
    )
    .await;
    let neighbour = canonical("a2");
    register(
        &storage,
        SCOPE_B,
        &state(SCOPE_B, &neighbour, "r", Some(3600), 0, at(0)),
    )
    .await;

    let mut now = at(0);
    for attempt in 0..GONE_RETIRE_AFTER_ATTEMPTS {
        dispatcher.poll_once(now).await;
        assert_eq!(
            service.attempts.load(Ordering::SeqCst),
            2 * (attempt as usize + 1)
        );
        if attempt + 1 < GONE_RETIRE_AFTER_ATTEMPTS {
            assert_eq!(
                stored(&storage, SCOPE_A, &actor).await.len(),
                1,
                "one answer is not proof"
            );
            now += lease_for(attempt);
        }
    }

    assert!(
        stored(&storage, SCOPE_A, &actor).await.is_empty(),
        "retired on the third answer"
    );
    assert!(
        stored(&storage, SCOPE_B, &neighbour).await.is_empty(),
        "each scope retires its own"
    );
    dispatcher.poll_once(now + MAX_BACKOFF * 2).await;
    assert_eq!(
        service.attempts.load(Ordering::SeqCst),
        2 * GONE_RETIRE_AFTER_ATTEMPTS as usize
    );
}

#[tokio::test]
async fn permanently_failing_target_is_attempted_the_limit_times_with_growing_leases_then_retired()
{
    let storage = memory_storage().await;
    let (service, _received) = RecordingService::new();
    service.failing.store(true, Ordering::SeqCst);
    let dispatcher = dispatcher_over(storage.clone(), service.clone());
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "r", Some(3600), 0, at(0)),
    )
    .await;

    let mut now = at(0);
    for attempt in 0..MAX_DELIVERY_ATTEMPTS {
        dispatcher.poll_once(now).await;
        assert_eq!(
            service.attempts.load(Ordering::SeqCst),
            attempt as usize + 1
        );
        if attempt + 1 == MAX_DELIVERY_ATTEMPTS {
            break;
        }
        let leased = stored(&storage, SCOPE_A, &actor).await;
        assert_eq!(leased[0].delivery_attempts, attempt + 1);
        let lease = lease_for(attempt);
        assert_eq!(
            fire_ms(&leased[0]),
            unix_ms(now).unwrap() + duration_ms(lease)
        );
        // One tick before the lease ends the reminder is still invisible.
        dispatcher
            .poll_once(now + lease - Duration::from_millis(1))
            .await;
        assert_eq!(
            service.attempts.load(Ordering::SeqCst),
            attempt as usize + 1
        );
        now += lease;
    }

    assert!(
        stored(&storage, SCOPE_A, &actor).await.is_empty(),
        "retired on the last failure"
    );
    dispatcher.poll_once(now + MAX_BACKOFF * 2).await;
    assert_eq!(
        service.attempts.load(Ordering::SeqCst),
        MAX_DELIVERY_ATTEMPTS as usize
    );
}

#[tokio::test]
async fn success_after_transient_failures_resets_the_attempt_counter() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service.clone());
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "r", Some(3600), 0, at(0)),
    )
    .await;

    service.failing.store(true, Ordering::SeqCst);
    dispatcher.poll_once(at(0)).await;
    dispatcher.poll_once(at(30)).await;
    assert_eq!(
        stored(&storage, SCOPE_A, &actor).await[0].delivery_attempts,
        2
    );

    service.failing.store(false, Ordering::SeqCst);
    dispatcher.poll_once(at(90)).await;
    assert_eq!(drain(&mut received).len(), 1);
    let advanced = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(
        (advanced[0].fire_count, advanced[0].delivery_attempts),
        (1, 0)
    );

    // A later failure starts over with the shortest lease instead of continuing the streak.
    service.failing.store(true, Ordering::SeqCst);
    dispatcher.poll_once(at(90 + 3600)).await;
    let leased = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(leased[0].delivery_attempts, 1);
    assert_eq!(
        fire_ms(&leased[0]),
        unix_ms(at(90 + 3600)).unwrap() + duration_ms(CLAIM_LEASE)
    );
}

#[tokio::test]
async fn reminder_found_at_the_limit_is_retired_without_another_attempt() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service.clone());
    let actor = canonical("a1");
    let mut exhausted = state(SCOPE_A, &actor, "r", Some(60), 0, at(0));
    exhausted.delivery_attempts = MAX_DELIVERY_ATTEMPTS;
    register(&storage, SCOPE_A, &exhausted).await;

    dispatcher.poll_once(at(0)).await;

    assert_eq!(service.attempts.load(Ordering::SeqCst), 0);
    assert!(drain(&mut received).is_empty());
    assert!(stored(&storage, SCOPE_A, &actor).await.is_empty());
}

#[tokio::test]
async fn concurrent_claimers_count_one_attempt() {
    let storage = memory_storage().await;
    let (service, _received) = RecordingService::new();
    service.failing.store(true, Ordering::SeqCst);
    let first = dispatcher_over(storage.clone(), service.clone());
    let second = dispatcher_over(storage.clone(), service.clone());
    let actor = canonical("a1");
    let due = state(SCOPE_A, &actor, "r", Some(3600), 0, at(0));
    register(&storage, SCOPE_A, &due).await;

    let (won_first, won_second) = tokio::join!(
        first.deliver(due.clone(), at(0)),
        second.deliver(due, at(0))
    );

    assert_ne!(won_first, won_second, "exactly one claimer wins");
    assert_eq!(service.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        stored(&storage, SCOPE_A, &actor).await[0].delivery_attempts,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_dispatchers_deliver_each_reminder_once_under_its_own_scope() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reminders.db").display().to_string();
    // Two storage handles on one database stand in for two nodes.
    let node_one: Arc<dyn JournalStorage> =
        Arc::new(SqliteJournalStorage::new(&path).await.unwrap());
    let node_two: Arc<dyn JournalStorage> =
        Arc::new(SqliteJournalStorage::new(&path).await.unwrap());
    let (service, mut received) = RecordingService::new();

    let mut expected = HashSet::new();
    for scope_of in [SCOPE_A, SCOPE_B] {
        for i in 0..4 {
            let actor = canonical(&format!("actor-{i}"));
            let name = format!("r{i}");
            register(
                &node_one,
                scope_of,
                &state(scope_of, &actor, &name, Some(3600), 0, at(0)),
            )
            .await;
            expected.insert(Delivery {
                tenant: scope_of.0.to_string(),
                namespace: scope_of.1.to_string(),
                actor_id: actor,
                reminder: name,
            });
        }
    }
    let first = dispatcher_over(node_one, service.clone());
    let second = dispatcher_over(node_two, service);

    // A reminder one node fails to claim (a busy database) stays due for the next pass.
    for _ in 0..2 {
        tokio::join!(first.poll_once(at(0)), second.poll_once(at(0)));
    }

    let deliveries = drain(&mut received);
    assert_eq!(
        deliveries.len(),
        expected.len(),
        "no reminder is delivered twice"
    );
    assert_eq!(deliveries.into_iter().collect::<HashSet<_>>(), expected);
}

#[tokio::test]
async fn deactivated_actor_is_activated_and_its_reminder_fires() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let actors = Arc::new(InactiveActors {
        activations: AtomicUsize::new(0),
    });
    let dispatcher = Rig::new(
        storage.clone(),
        service,
        actors.clone(),
        actors.clone(),
        ATTEMPT_TIMEOUT,
    );
    let actor = canonical("sleeper");
    // No facet, no live actor and no other poller exist for this reminder.
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "wake-up", Some(60), 0, at(0)),
    )
    .await;

    dispatcher.poll_once(at(0)).await;

    assert_eq!(actors.activations.load(Ordering::SeqCst), 1);
    let delivery = received.try_recv().unwrap();
    assert_eq!(
        (delivery.actor_id.as_str(), delivery.reminder.as_str()),
        (actor.as_str(), "wake-up")
    );
}

#[tokio::test]
async fn lost_claim_delivers_nothing() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service.clone());
    let actor = canonical("a1");
    let due = state(SCOPE_A, &actor, "r", Some(60), 0, at(0));
    register(&storage, SCOPE_A, &due).await;

    // Another dispatcher claims the reminder after this one read it as due.
    let (scope_a, expected) = (scope(SCOPE_A.0, SCOPE_A.1), unix_ms(at(0)).unwrap());
    assert!(storage
        .claim_due_reminder(&scope_a, &actor, "r", expected, expected + 30_000)
        .await
        .unwrap());

    assert!(!dispatcher.deliver(due, at(0)).await);

    assert_eq!(service.attempts.load(Ordering::SeqCst), 0);
    assert!(drain(&mut received).is_empty());
}

#[tokio::test]
async fn lost_lease_does_not_overwrite_the_new_owners_state() {
    let storage = memory_storage().await;
    let (service, _received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service);
    let actor = canonical("a1");
    let due = state(SCOPE_A, &actor, "r", Some(60), 0, at(0));
    register(&storage, SCOPE_A, &due).await;
    let ctx = scope(SCOPE_A.0, SCOPE_A.1);

    // This dispatcher's lease ended at 30 s; another node took over and advanced the reminder.
    let mut taken_over = due.clone();
    taken_over.fire_count = 5;
    taken_over.next_fire_time = Some(prost_types::Timestamp::from(at(500)));
    storage.update_reminder(&ctx, &taken_over).await.unwrap();

    dispatcher
        .advance(&ctx, due, at(31), unix_ms(at(30)).unwrap())
        .await;

    let kept = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(kept[0].fire_count, 5);
    assert_eq!(fire_ms(&kept[0]), unix_ms(at(500)).unwrap());
}

#[tokio::test]
async fn reminder_with_invalid_actor_id_is_retired_instead_of_crowding_every_poll() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service.clone());
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, "not-canonical", "bad", Some(60), 0, at(0)),
    )
    .await;

    dispatcher.poll_once(at(0)).await;

    assert_eq!(service.attempts.load(Ordering::SeqCst), 0);
    assert!(drain(&mut received).is_empty());
    assert!(stored(&storage, SCOPE_A, "not-canonical").await.is_empty());
}

#[tokio::test]
async fn interval_that_overflows_the_clock_retires_the_reminder_without_panicking() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service);
    let actor = canonical("a1");
    // Registration rejects this interval; storage written by anything else must still be safe.
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "huge", Some(i64::MAX), 0, at(0)),
    )
    .await;

    dispatcher.poll_once(at(0)).await;

    assert_eq!(drain(&mut received).len(), 1);
    assert!(stored(&storage, SCOPE_A, &actor).await.is_empty());
}

#[tokio::test]
async fn panic_in_one_delivery_does_not_stop_the_others() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let (poisoned, healthy) = (canonical("poisoned"), canonical("healthy"));
    let dispatcher = Rig::new(
        storage.clone(),
        service,
        Arc::new(PanickingChecker(poisoned.clone())),
        Arc::new(MockActorFactory),
        ATTEMPT_TIMEOUT,
    );
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &poisoned, "p", Some(60), 0, at(0)),
    )
    .await;
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &healthy, "h", Some(60), 0, at(1)),
    )
    .await;

    dispatcher.poll_once(at(5)).await;

    let deliveries = drain(&mut received);
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].actor_id, healthy);
    // The poisoned reminder holds a lease and comes back when it expires.
    assert_eq!(stored(&storage, SCOPE_A, &poisoned).await.len(), 1);
}

#[tokio::test]
async fn outcomes_are_counted_per_tenant_namespace_and_closed_outcome() {
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    // The runtime is current-thread, so the spawned deliveries record on this thread too.
    let _guard = metrics::set_default_local_recorder(&recorder);

    let storage = memory_storage().await;
    let (service, _received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service.clone());
    let (ok, failing) = (canonical("ok"), canonical("failing"));
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &ok, "r", Some(3600), 0, at(0)),
    )
    .await;
    dispatcher.poll_once(at(0)).await;
    service.failing.store(true, Ordering::SeqCst);
    register(
        &storage,
        SCOPE_B,
        &state(SCOPE_B, &failing, "r", Some(60), 0, at(0)),
    )
    .await;
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, "not-canonical", "bad", Some(60), 0, at(0)),
    )
    .await;
    dispatcher.poll_once(at(60)).await;
    let lost = state(SCOPE_A, &ok, "r", Some(3600), 0, at(0));
    assert!(!dispatcher.deliver(lost, at(100)).await);

    let counted: HashSet<(String, String, String, u64)> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "plexspaces_journaling_reminders_total")
        .map(|(key, _, _, value)| {
            let label = |name: &str| {
                key.key()
                    .labels()
                    .find(|l| l.key() == name)
                    .map(|l| l.value().to_string())
                    .unwrap()
            };
            let metrics_util::debugging::DebugValue::Counter(count) = value else {
                panic!("counter expected")
            };
            (
                label("tenant_id"),
                label("namespace"),
                label("outcome"),
                count,
            )
        })
        .collect();
    let expected = [
        ("tenant-a", "ns-a", "delivered", 1),
        ("tenant-a", "ns-a", "claim_lost", 1),
        ("tenant-a", "ns-a", "retired", 1),
        ("tenant-b", "ns-b", "failed", 1),
    ]
    .map(|(t, n, o, c)| (t.to_string(), n.to_string(), o.to_string(), c));
    assert_eq!(counted, HashSet::from(expected));
}

/// A clock that advances by `step` on every read, so the tests can tell *when* the dispatcher
/// read it: a lease computed from the pass-start read differs from one read at delivery.
struct SteppingClock {
    reads: AtomicU64,
    step: Duration,
}

impl Clock for SteppingClock {
    fn now_ms(&self) -> i64 {
        let read = self.reads.fetch_add(1, Ordering::SeqCst);
        ms_of(at(0) + self.step * u32::try_from(read).unwrap())
    }
}

fn stepping_dispatcher(
    storage: Arc<dyn JournalStorage>,
    service: Arc<RecordingService>,
    step: Duration,
) -> Arc<ReminderDispatcher> {
    ReminderDispatcher::with_clock(
        storage,
        service,
        Arc::new(MockStateChecker),
        Arc::new(MockActorFactory),
        Arc::new(SteppingClock {
            reads: AtomicU64::new(0),
            step,
        }),
        ATTEMPT_TIMEOUT,
    )
}

// The pass reads the clock once to query (read 0, `at(0)`); the delivery reads it again when it
// starts (read 1, `at(100)`), as a delivery that waited for a permit would.
#[tokio::test]
async fn lease_runs_from_the_moment_the_delivery_starts_not_from_the_pass_start() {
    let storage = memory_storage().await;
    let (service, _received) = RecordingService::new();
    let dispatcher =
        stepping_dispatcher(storage.clone(), service.clone(), Duration::from_secs(100));
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "r", Some(3600), 0, at(0)),
    )
    .await;

    service.failing.store(true, Ordering::SeqCst);
    dispatcher.poll_once().await;

    let leased = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(
        fire_ms(&leased[0]),
        unix_ms(at(100)).unwrap() + duration_ms(CLAIM_LEASE)
    );
}

#[tokio::test]
async fn delivery_stamps_fired_at_and_the_next_fire_from_the_moment_it_starts() {
    let storage = memory_storage().await;
    let (service, _received) = RecordingService::new();
    let dispatcher = stepping_dispatcher(storage.clone(), service, Duration::from_secs(100));
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "r", Some(3600), 0, at(0)),
    )
    .await;

    dispatcher.poll_once().await;

    let advanced = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(
        advanced[0].last_fired,
        Some(prost_types::Timestamp::from(at(100)))
    );
    assert_eq!(fire_ms(&advanced[0]), unix_ms(at(100 + 3600)).unwrap());
}

/// Sends to `hung` never complete; every other actor goes to `inner`.
struct HangingService {
    hung: String,
    inner: Arc<RecordingService>,
}

#[async_trait]
impl ActorService for HangingService {
    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<SpawnedActorRef, BoxError> {
        self.inner.spawn_actor(ctx, spec).await
    }

    async fn send(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        message: ProtoMessage,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        if actor_id == self.hung {
            std::future::pending::<()>().await;
        }
        self.inner.send(ctx, actor_id, message).await
    }
}

/// Bound for a hung attempt in tests; the healthy mock targets complete on their first poll, so
/// it can never cut a healthy delivery short.
const SHORT_ATTEMPT: Duration = Duration::from_millis(20);

#[tokio::test]
async fn hung_send_times_out_frees_its_permit_and_leaves_other_reminders_unaffected() {
    let storage = memory_storage().await;
    let (inner, mut received) = RecordingService::new();
    let (hung, healthy) = (canonical("hung"), canonical("healthy"));
    let service = Arc::new(HangingService {
        hung: hung.clone(),
        inner,
    });
    let dispatcher = Rig::new(
        storage.clone(),
        service,
        Arc::new(MockStateChecker),
        Arc::new(MockActorFactory),
        SHORT_ATTEMPT,
    );
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &hung, "h", Some(3600), 0, at(0)),
    )
    .await;
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &healthy, "ok", Some(3600), 0, at(0)),
    )
    .await;

    let report = dispatcher.poll_once(at(0)).await;

    assert_eq!(
        report.claimed, 2,
        "the pass finished and both reminders were claimed"
    );
    let deliveries = drain(&mut received);
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].actor_id, healthy);
    assert_eq!(
        dispatcher.dispatcher.permits.available_permits(),
        MAX_CONCURRENT_DELIVERIES,
        "the hung target released its permit"
    );
    let kept = stored(&storage, SCOPE_A, &hung).await;
    assert_eq!(kept[0].fire_count, 0, "not delivered, so not advanced");
    assert_eq!(
        fire_ms(&kept[0]),
        unix_ms(at(0)).unwrap() + duration_ms(CLAIM_LEASE)
    );
}

/// Reports every actor inactive and never finishes activating it.
struct HangingActivation {
    started: AtomicUsize,
}

#[async_trait]
impl ActorStateChecker for HangingActivation {
    async fn is_actor_state_active(&self, _ctx: &RequestContext, _actor_id: &ActorId) -> bool {
        false
    }
}

#[async_trait]
impl ActorFactory for HangingActivation {
    async fn activate_virtual_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }

    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<
        Arc<dyn plexspaces_service_traits::MessageSender>,
        plexspaces_service_traits::ActorFactoryError,
    > {
        MockActorFactory.spawn_actor(ctx, spec, facets).await
    }

    async fn stop_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        MockActorFactory.stop_actor(ctx, actor_id).await
    }
}

#[tokio::test]
async fn hung_activation_times_out_without_sending_and_keeps_the_lease() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let actors = Arc::new(HangingActivation {
        started: AtomicUsize::new(0),
    });
    let dispatcher = Rig::new(
        storage.clone(),
        service.clone(),
        actors.clone(),
        actors.clone(),
        SHORT_ATTEMPT,
    );
    let actor = canonical("sleeper");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "wake", Some(3600), 0, at(0)),
    )
    .await;

    let report = dispatcher.poll_once(at(0)).await;

    assert_eq!(report.claimed, 1);
    assert_eq!(actors.started.load(Ordering::SeqCst), 1);
    assert_eq!(
        service.attempts.load(Ordering::SeqCst),
        0,
        "an actor that did not activate gets no send"
    );
    assert!(drain(&mut received).is_empty());
    assert_eq!(
        dispatcher.dispatcher.permits.available_permits(),
        MAX_CONCURRENT_DELIVERIES
    );
    let kept = stored(&storage, SCOPE_A, &actor).await;
    assert_eq!(
        fire_ms(&kept[0]),
        unix_ms(at(0)).unwrap() + duration_ms(CLAIM_LEASE)
    );
}

#[tokio::test]
async fn one_tenant_cannot_take_more_than_its_share_of_a_pass() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let dispatcher = dispatcher_over(storage.clone(), service);
    let backlog = MAX_TENANT_DELIVERIES_PER_PASS + 6;
    for i in 0..backlog {
        let actor = canonical(&format!("a{i}"));
        register(
            &storage,
            SCOPE_A,
            &state(SCOPE_A, &actor, "r", Some(3600), 0, at(0)),
        )
        .await;
    }
    for i in 0..3 {
        let actor = canonical(&format!("b{i}"));
        register(
            &storage,
            SCOPE_B,
            &state(SCOPE_B, &actor, "r", Some(3600), 0, at(0)),
        )
        .await;
    }

    let first = dispatcher.poll_once(at(0)).await;

    let delivered = drain(&mut received);
    let by_tenant = |tenant: &str| delivered.iter().filter(|d| d.tenant == tenant).count();
    assert_eq!(by_tenant("tenant-a"), MAX_TENANT_DELIVERIES_PER_PASS);
    assert_eq!(
        by_tenant("tenant-b"),
        3,
        "the small tenant is not starved by the large one"
    );
    assert_eq!(first.deferred, 6);
    assert!(
        first.has_backlog(),
        "deferred work makes the service poll again at once"
    );

    let second = dispatcher.poll_once(at(0)).await;
    assert_eq!(drain(&mut received).len(), 6);
    assert_eq!(second.deferred, 0);
    assert!(!second.has_backlog());
}

#[test]
fn backlog_needs_both_pending_work_and_progress() {
    let full = PassReport {
        due: DUE_BATCH_LIMIT,
        claimed: 1,
        deferred: 0,
    };
    let deferred = PassReport {
        due: 10,
        claimed: 1,
        deferred: 2,
    };
    assert!(full.has_backlog() && deferred.has_backlog());
    assert!(
        !PassReport { claimed: 0, ..full }.has_backlog(),
        "no claim, no progress, no spin"
    );
    assert!(!PassReport {
        due: 10,
        claimed: 10,
        deferred: 0
    }
    .has_backlog());
}

/// Generous failure bound for waits that complete at once when the code is right.
const WAIT_BOUND: Duration = Duration::from_secs(30);
/// A tick so long that only a wake-up can trigger the polls these tests wait for.
const NEVER: Duration = Duration::from_secs(3600);

#[tokio::test]
async fn service_delivers_due_reminders_and_stops_on_shutdown() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "due", Some(3600), 0, SystemTime::now()),
    )
    .await;

    let wake = Arc::new(Notify::new());
    let reminders = ReminderService::start_with_interval(
        storage.clone(),
        service,
        Arc::new(MockStateChecker),
        Arc::new(MockActorFactory),
        wake.clone(),
        NEVER,
    );

    let delivery = tokio::time::timeout(WAIT_BOUND, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (delivery.tenant.as_str(), delivery.reminder.as_str()),
        ("tenant-a", "due")
    );
    tokio::time::timeout(WAIT_BOUND, reminders.shutdown())
        .await
        .expect("shutdown must not wait for the next tick");
    // Stopping twice is harmless.
    reminders.shutdown().await;
}

#[tokio::test]
async fn registration_wake_up_polls_without_waiting_for_the_tick() {
    let storage = memory_storage().await;
    let (service, mut received) = RecordingService::new();
    let wake = Arc::new(Notify::new());
    let reminders = ReminderService::start_with_interval(
        storage.clone(),
        service,
        Arc::new(MockStateChecker),
        Arc::new(MockActorFactory),
        wake.clone(),
        NEVER,
    );
    // A sentinel proves the first poll has run, so the next poll can only come from the wake-up.
    let actor = canonical("a1");
    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "first", Some(3600), 0, SystemTime::now()),
    )
    .await;
    wake.notify_one();
    let first = tokio::time::timeout(WAIT_BOUND, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.reminder, "first");

    register(
        &storage,
        SCOPE_A,
        &state(SCOPE_A, &actor, "second", Some(3600), 0, SystemTime::now()),
    )
    .await;
    wake.notify_one();

    let second = tokio::time::timeout(WAIT_BOUND, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.reminder, "second");
    reminders.shutdown().await;
}

#[tokio::test]
async fn dropping_the_service_stops_its_task() {
    let storage = memory_storage().await;
    let (service, _received) = RecordingService::new();
    let reminders = ReminderService::start_with_interval(
        storage,
        service,
        Arc::new(MockStateChecker),
        Arc::new(MockActorFactory),
        Arc::new(Notify::new()),
        NEVER,
    );
    let task = reminders.task.lock().unwrap().take().unwrap();

    drop(reminders);

    tokio::time::timeout(WAIT_BOUND, task)
        .await
        .unwrap()
        .unwrap();
}
