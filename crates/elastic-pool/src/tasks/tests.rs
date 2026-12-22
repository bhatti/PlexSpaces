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

//! Tests of the task service against a real pool registry, in-memory queues and a tenant-scoped
//! in-memory key-value store. Time is paused (no real waits) and the record clock is manual.

use super::*;
use crate::test_support::FakeFactory;
use crate::{PoolQuota, PoolRegistry};
use futures::StreamExt;
use plexspaces_common::keyvalue_store::KeyValueStoreError;
use plexspaces_common::ManualClock;
use plexspaces_proto::pool::v1::{ActorConfig, PoolConfig};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicU32;

type Key = (String, String, String);

/// A key-value store that, like the real ones, keeps each (tenant, namespace) apart.
#[derive(Default)]
struct ScopedKv {
    data: Mutex<HashMap<Key, (Vec<u8>, Option<Duration>)>>,
}

fn key(ctx: &RequestContext, k: &str) -> Key {
    (
        ctx.tenant_id().to_string(),
        ctx.namespace().to_string(),
        k.to_string(),
    )
}

#[async_trait]
impl KeyValueStore for ScopedKv {
    async fn get(
        &self,
        ctx: &RequestContext,
        k: &str,
    ) -> Result<Option<Vec<u8>>, KeyValueStoreError> {
        Ok(self
            .data
            .lock()
            .unwrap()
            .get(&key(ctx, k))
            .map(|(v, _)| v.clone()))
    }
    async fn put(
        &self,
        ctx: &RequestContext,
        k: &str,
        v: Vec<u8>,
    ) -> Result<(), KeyValueStoreError> {
        self.data.lock().unwrap().insert(key(ctx, k), (v, None));
        Ok(())
    }
    async fn put_with_ttl(
        &self,
        ctx: &RequestContext,
        k: &str,
        v: Vec<u8>,
        ttl: Duration,
    ) -> Result<(), KeyValueStoreError> {
        self.data
            .lock()
            .unwrap()
            .insert(key(ctx, k), (v, Some(ttl)));
        Ok(())
    }
    async fn delete(&self, ctx: &RequestContext, k: &str) -> Result<(), KeyValueStoreError> {
        self.data.lock().unwrap().remove(&key(ctx, k));
        Ok(())
    }
    async fn exists(&self, ctx: &RequestContext, k: &str) -> Result<bool, KeyValueStoreError> {
        Ok(self.data.lock().unwrap().contains_key(&key(ctx, k)))
    }
    async fn list_keys(
        &self,
        ctx: &RequestContext,
        prefix: &str,
    ) -> Result<Vec<String>, KeyValueStoreError> {
        let scope = key(ctx, "");
        Ok(self
            .data
            .lock()
            .unwrap()
            .keys()
            .filter(|(t, n, k)| *t == scope.0 && *n == scope.1 && k.starts_with(prefix))
            .map(|(_, _, k)| k.clone())
            .collect())
    }
    async fn cas(
        &self,
        _: &RequestContext,
        _: &str,
        _: Option<Vec<u8>>,
        _: Vec<u8>,
    ) -> Result<bool, KeyValueStoreError> {
        unimplemented!("the task store never uses cas")
    }
    async fn increment(
        &self,
        _: &RequestContext,
        _: &str,
        _: i64,
    ) -> Result<i64, KeyValueStoreError> {
        unimplemented!("the task store never counts")
    }
    async fn get_ttl(
        &self,
        ctx: &RequestContext,
        k: &str,
    ) -> Result<Option<Duration>, KeyValueStoreError> {
        Ok(self
            .data
            .lock()
            .unwrap()
            .get(&key(ctx, k))
            .and_then(|(_, ttl)| *ttl))
    }
    async fn multi_get(
        &self,
        ctx: &RequestContext,
        keys: &[&str],
    ) -> Result<Vec<Option<Vec<u8>>>, KeyValueStoreError> {
        let mut out = Vec::new();
        for k in keys {
            out.push(self.get(ctx, k).await?);
        }
        Ok(out)
    }
    async fn multi_put(
        &self,
        ctx: &RequestContext,
        pairs: &[(&str, Vec<u8>)],
    ) -> Result<(), KeyValueStoreError> {
        for (k, v) in pairs {
            self.put(ctx, k, v.clone()).await?;
        }
        Ok(())
    }
}

/// Worker double: results follow a script (then succeed with `"done"`); can hold a run open.
#[derive(Default)]
struct Scripted {
    calls: AtomicU32,
    script: Mutex<VecDeque<Result<Vec<u8>, String>>>,
    /// Rung when a run starts; with `hold`, the run waits for `release`.
    entered: Notify,
    hold: AtomicBool,
    release: Notify,
}

#[async_trait]
impl TaskWorkerClient for Scripted {
    async fn run(
        &self,
        _ctx: &RequestContext,
        _actor_id: &str,
        _spec: &TaskSpec,
        _timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        if self.hold.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(b"done".to_vec()))
    }
}

struct Fixture {
    service: Arc<TaskService>,
    worker: Arc<Scripted>,
    bus: Arc<EventBus>,
    clock: Arc<ManualClock>,
}

fn ctx(tenant: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
}

fn queue(max_attempts: u32) -> TaskQueueConfig {
    TaskQueueConfig {
        name: "jobs".to_string(),
        pool_name: "workers".to_string(),
        retry_policy: Some(RetryPolicy {
            max_attempts,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn pool_template() -> PoolConfig {
    PoolConfig {
        name: "workers".to_string(),
        min_size: 1,
        max_size: 2,
        initial_size: 1,
        actor_config: Some(ActorConfig {
            actor_type: "Worker".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn fixture_with(queue: TaskQueueConfig, quota: Option<TaskQuotaConfig>) -> Fixture {
    fixture_on(queue, quota, None)
}

fn fixture_on(
    queue: TaskQueueConfig,
    quota: Option<TaskQuotaConfig>,
    repository: Option<Arc<dyn plexspaces_channel::ChannelRepository>>,
) -> Fixture {
    let clock = Arc::new(ManualClock::new());
    let worker = Arc::new(Scripted::default());
    let bus = Arc::new(EventBus::new(Arc::new(
        plexspaces_channel::ChannelServiceImpl::new(),
    )));
    let pools = Arc::new(
        PoolRegistry::new(
            Arc::new(FakeFactory::default()),
            vec![pool_template()],
            PoolQuota::default(),
        )
        .unwrap(),
    );
    let service = TaskService::start(TaskServiceDeps {
        queues: vec![queue],
        quota,
        repository,
        store: Arc::new(ScopedKv::default()),
        pools,
        worker: worker.clone(),
        bus: bus.clone(),
        clock: clock.clone(),
    })
    .unwrap();
    Fixture {
        service,
        worker,
        bus,
        clock,
    }
}

fn fixture() -> Fixture {
    fixture_with(queue(3), None)
}

fn spec() -> TaskSpec {
    TaskSpec {
        queue_name: "jobs".to_string(),
        method: "run".to_string(),
        payload: b"in".to_vec(),
        ..Default::default()
    }
}

/// Polls `get` (virtual sleeps; the manual clock is advanced by `advance` each round, which is
/// how a backoff or delay is let to pass) until the task reaches `want`.
async fn wait_for(
    f: &Fixture,
    who: &RequestContext,
    id: &str,
    want: TaskStatus,
    advance: Duration,
) -> TaskRecord {
    let code = want.clone() as i32;
    for _ in 0..2_000 {
        let record = f.service.get(who, id).await.unwrap();
        if record.status == code {
            return record;
        }
        f.clock.advance(advance);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("task never reached {want:?}");
}

#[tokio::test(start_paused = true)]
async fn a_submitted_task_runs_on_a_pool_worker_and_records_its_result() {
    let f = fixture();
    let mut done = f
        .bus
        .subscribe_system::<TaskCompletedEvent>()
        .await
        .unwrap();
    let a = ctx("a");
    let id = f.service.submit(&a, spec()).await.unwrap();
    let record = wait_for(&f, &a, &id, TaskStatus::TaskStatusSucceeded, Duration::ZERO).await;
    assert_eq!(record.attempts, 1);
    assert_eq!(record.result.unwrap().payload, b"done");
    let event = done.next().await.unwrap();
    assert_eq!(
        (event.task_id, event.status),
        (id.clone(), TaskStatus::TaskStatusSucceeded as i32)
    );
    let pool = f
        .service
        .inner
        .pools
        .get_metrics(&a, "workers")
        .await
        .unwrap();
    assert_eq!(pool.busy_actors, 0, "the worker is checked back in");
}

#[tokio::test(start_paused = true)]
async fn a_failing_task_retries_with_backoff_and_ends_failed_at_the_cap() {
    let f = fixture();
    f.worker
        .script
        .lock()
        .unwrap()
        .extend((0..3).map(|_| Err("boom".to_string())));
    let a = ctx("a");
    let id = f.service.submit(&a, spec()).await.unwrap();
    let record = wait_for(
        &f,
        &a,
        &id,
        TaskStatus::TaskStatusFailed,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(record.attempts, 3);
    assert_eq!(f.worker.calls.load(Ordering::SeqCst), 3);
    let result = record.result.unwrap();
    assert!(!result.success && result.error_message == "boom");
}

#[tokio::test(start_paused = true)]
async fn the_retry_policy_not_the_channel_default_sets_how_often_a_task_runs() {
    let f = fixture_with(queue(8), None);
    f.worker
        .script
        .lock()
        .unwrap()
        .extend((0..8).map(|_| Err("boom".to_string())));
    let a = ctx("a");
    let id = f.service.submit(&a, spec()).await.unwrap();
    let record = wait_for(
        &f,
        &a,
        &id,
        TaskStatus::TaskStatusFailed,
        Duration::from_secs(60),
    )
    .await;
    assert_eq!(
        (record.attempts, f.worker.calls.load(Ordering::SeqCst)),
        (8, 8)
    );
}

#[tokio::test(start_paused = true)]
async fn a_retry_policy_above_the_bound_is_refused() {
    let f = fixture();
    let policy = RetryPolicy {
        max_attempts: 1001,
        ..Default::default()
    };
    let refused = f
        .service
        .submit(
            &ctx("a"),
            TaskSpec {
                retry_policy: Some(policy),
                ..spec()
            },
        )
        .await;
    assert!(matches!(refused, Err(TaskServiceError::InvalidSpec(_))));
}

#[tokio::test(start_paused = true)]
async fn a_finished_record_expires_after_the_result_ttl_and_a_pending_one_never_does() {
    let f = fixture();
    let a = ctx("a");
    let id = f
        .service
        .submit(
            &a,
            TaskSpec {
                initial_delay: Some(prost_types::Duration {
                    seconds: 3600,
                    nanos: 0,
                }),
                ..spec()
            },
        )
        .await
        .unwrap();
    let kv = &f.service.inner.store;
    assert_eq!(kv.ttl_of(&a, &id).await, None, "pending: no TTL");
    f.clock.advance(Duration::from_secs(3601));
    wait_for(&f, &a, &id, TaskStatus::TaskStatusSucceeded, Duration::ZERO).await;
    assert_eq!(
        kv.ttl_of(&a, &id).await,
        Some(Duration::from_secs(DEFAULT_RESULT_TTL_SECONDS))
    );
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_pending_task_prevents_it_from_ever_running() {
    let f = fixture();
    let a = ctx("a");
    let delay = prost_types::Duration {
        seconds: 3600,
        nanos: 0,
    };
    let id = f
        .service
        .submit(
            &a,
            TaskSpec {
                initial_delay: Some(delay),
                ..spec()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        f.service.cancel(&a, &id).await.unwrap(),
        TaskStatus::TaskStatusCancelled
    );
    assert_eq!(
        f.service.get(&a, &id).await.unwrap().status,
        TaskStatus::TaskStatusCancelled as i32
    );
    wait_for(
        &f,
        &a,
        &id,
        TaskStatus::TaskStatusCancelled,
        Duration::from_secs(7200),
    )
    .await;
    assert_eq!(f.worker.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_running_task_cannot_be_cancelled() {
    let f = fixture();
    f.worker.hold.store(true, Ordering::SeqCst);
    let a = ctx("a");
    let id = f.service.submit(&a, spec()).await.unwrap();
    f.worker.entered.notified().await;
    wait_for(&f, &a, &id, TaskStatus::TaskStatusRunning, Duration::ZERO).await;
    assert_eq!(
        f.service.cancel(&a, &id).await,
        Err(TaskServiceError::AlreadyFinished)
    );
    f.worker.release.notify_one();
    wait_for(&f, &a, &id, TaskStatus::TaskStatusSucceeded, Duration::ZERO).await;
}

#[tokio::test(start_paused = true)]
async fn a_task_whose_deadline_passed_while_pending_is_cancelled_not_run() {
    let f = fixture();
    let a = ctx("a");
    let now = f.clock.now_ms() / 1000;
    let spec = TaskSpec {
        initial_delay: Some(prost_types::Duration {
            seconds: 10,
            nanos: 0,
        }),
        deadline: Some(prost_types::Timestamp {
            seconds: now + 5,
            nanos: 0,
        }),
        ..spec()
    };
    let id = f.service.submit(&a, spec).await.unwrap();
    wait_for(
        &f,
        &a,
        &id,
        TaskStatus::TaskStatusCancelled,
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(f.worker.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_repeated_idempotency_key_returns_the_first_task() {
    let f = fixture();
    let a = ctx("a");
    let keyed = TaskSpec {
        idempotency_key: "order-1".to_string(),
        ..spec()
    };
    let first = f.service.submit(&a, keyed.clone()).await.unwrap();
    assert_eq!(f.service.submit(&a, keyed.clone()).await.unwrap(), first);
    assert_ne!(
        f.service.submit(&ctx("b"), keyed).await.unwrap(),
        first,
        "keys are per scope"
    );
}

#[tokio::test(start_paused = true)]
async fn invalid_submits_are_typed_errors() {
    let f = fixture();
    let a = ctx("a");
    let unknown = TaskSpec {
        queue_name: "nope".to_string(),
        ..spec()
    };
    assert_eq!(
        f.service.submit(&a, unknown).await,
        Err(TaskServiceError::QueueNotFound("nope".into()))
    );
    let no_method = TaskSpec {
        method: String::new(),
        ..spec()
    };
    assert!(matches!(
        f.service.submit(&a, no_method).await,
        Err(TaskServiceError::InvalidSpec(_))
    ));
    let late = TaskSpec {
        deadline: Some(prost_types::Timestamp {
            seconds: 1,
            nanos: 0,
        }),
        ..spec()
    };
    assert!(matches!(
        f.service.submit(&a, late).await,
        Err(TaskServiceError::InvalidSpec(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn an_initial_delay_outside_the_supported_range_is_refused() {
    let f = fixture();
    let a = ctx("a");
    for seconds in [-1, 7 * 24 * 3600 + 1, i64::MAX] {
        let delayed = TaskSpec {
            initial_delay: Some(prost_types::Duration { seconds, nanos: 0 }),
            ..spec()
        };
        assert!(
            matches!(
                f.service.submit(&a, delayed).await,
                Err(TaskServiceError::InvalidSpec(_))
            ),
            "{seconds}"
        );
    }
    let huge = TaskSpec {
        deadline: Some(prost_types::Timestamp {
            seconds: i64::MAX,
            nanos: 0,
        }),
        ..spec()
    };
    f.service
        .submit(&a, huge)
        .await
        .expect("an out-of-range deadline saturates instead of overflowing");
}

#[tokio::test(start_paused = true)]
async fn a_deferred_first_run_still_counts_as_attempt_one() {
    let f = fixture();
    let a = ctx("a");
    let delayed = TaskSpec {
        initial_delay: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
        ..spec()
    };
    let id = f.service.submit(&a, delayed).await.unwrap();
    let record = wait_for(
        &f,
        &a,
        &id,
        TaskStatus::TaskStatusSucceeded,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(record.attempts, 1);
}

#[tokio::test(start_paused = true)]
async fn the_pending_quota_of_a_scope_is_enforced_per_scope() {
    let quota = TaskQuotaConfig {
        max_pending: 1,
        max_queues: 0,
    };
    let f = fixture_with(queue(3), Some(quota));
    let delayed = TaskSpec {
        initial_delay: Some(prost_types::Duration {
            seconds: 3600,
            nanos: 0,
        }),
        ..spec()
    };
    f.service.submit(&ctx("a"), delayed.clone()).await.unwrap();
    assert!(matches!(
        f.service.submit(&ctx("a"), delayed.clone()).await,
        Err(TaskServiceError::QuotaExceeded(_))
    ));
    f.service.submit(&ctx("b"), delayed).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_settled_task_frees_its_place_in_the_pending_quota() {
    let quota = TaskQuotaConfig {
        max_pending: 1,
        max_queues: 0,
    };
    let f = fixture_with(queue(3), Some(quota));
    let a = ctx("a");
    let first = f.service.submit(&a, spec()).await.unwrap();
    wait_for(
        &f,
        &a,
        &first,
        TaskStatus::TaskStatusSucceeded,
        Duration::ZERO,
    )
    .await;
    // The record is stored just before the row settles, so yield until the place is free.
    for _ in 0..1_000 {
        match f.service.submit(&a, spec()).await {
            Err(TaskServiceError::QuotaExceeded(_)) => tokio::task::yield_now().await,
            other => return assert!(other.is_ok(), "{other:?}"),
        }
    }
    panic!("the settled task kept its place in the quota");
}

#[tokio::test(start_paused = true)]
async fn one_tenant_never_sees_or_cancels_another_tenants_tasks() {
    let f = fixture();
    let (a, b) = (ctx("a"), ctx("b"));
    let id = f.service.submit(&a, spec()).await.unwrap();
    assert_eq!(
        f.service.get(&b, &id).await,
        Err(TaskServiceError::NotFound)
    );
    assert_eq!(
        f.service.cancel(&b, &id).await,
        Err(TaskServiceError::NotFound)
    );
    assert!(f.service.list(&b, 0, 10, None).await.unwrap().0.is_empty());
    wait_for(&f, &a, &id, TaskStatus::TaskStatusSucceeded, Duration::ZERO).await;
    let (listed, more) = f
        .service
        .list(&a, 0, 10, Some(TaskStatus::TaskStatusSucceeded))
        .await
        .unwrap();
    assert_eq!((listed.len(), more), (1, false));
}

#[tokio::test(start_paused = true)]
async fn list_pages_in_submission_order() {
    let f = fixture();
    let a = ctx("a");
    let delayed = TaskSpec {
        initial_delay: Some(prost_types::Duration {
            seconds: 3600,
            nanos: 0,
        }),
        ..spec()
    };
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(f.service.submit(&a, delayed.clone()).await.unwrap());
    }
    let (first, more) = f.service.list(&a, 0, 2, None).await.unwrap();
    assert_eq!(
        (
            first.iter().map(|r| r.task_id.clone()).collect::<Vec<_>>(),
            more
        ),
        (ids[..2].to_vec(), true)
    );
    let (rest, more) = f.service.list(&a, 2, 2, None).await.unwrap();
    assert_eq!(
        (rest[0].task_id.clone(), rest.len(), more),
        (ids[2].clone(), 1, false)
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_lets_a_running_task_finish_and_refuses_new_submits() {
    let f = fixture();
    f.worker.hold.store(true, Ordering::SeqCst);
    let a = ctx("a");
    let id = f.service.submit(&a, spec()).await.unwrap();
    f.worker.entered.notified().await;
    let service = f.service.clone();
    let stopping = tokio::spawn(async move { service.shutdown(Duration::from_secs(60)).await });
    f.worker.release.notify_one();
    stopping.await.unwrap();
    assert_eq!(
        f.service.get(&a, &id).await.unwrap().status,
        TaskStatus::TaskStatusSucceeded as i32
    );
    assert!(matches!(
        f.service.submit(&a, spec()).await,
        Err(TaskServiceError::Backend(_))
    ));
}

#[test]
fn queue_names_follow_the_pool_name_rules() {
    for ok in ["a", "jobs", "Job_1-x", &"a".repeat(64)] {
        assert!(valid_queue_name(ok), "{ok}");
    }
    for bad in ["", "_x", "-x", "a b", "a/b", &"a".repeat(65)] {
        assert!(!valid_queue_name(bad), "{bad}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_idle_lane_is_retired_and_a_later_submit_starts_it_again() {
    let f = fixture();
    let a = ctx("a");
    let first = f.service.submit(&a, spec()).await.unwrap();
    wait_for(
        &f,
        &a,
        &first,
        TaskStatus::TaskStatusSucceeded,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(f.service.inner.lanes.lock().unwrap().len(), 1);

    f.clock.advance(LANE_IDLE_RETIRE + Duration::from_secs(1));
    f.service.inner.sweep().await;
    assert!(
        f.service.inner.lanes.lock().unwrap().is_empty(),
        "the idle lane was retired"
    );

    let second = f.service.submit(&a, spec()).await.unwrap();
    wait_for(
        &f,
        &a,
        &second,
        TaskStatus::TaskStatusSucceeded,
        Duration::from_secs(1),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_lane_that_was_used_recently_is_kept() {
    let f = fixture();
    let a = ctx("a");
    let id = f.service.submit(&a, spec()).await.unwrap();
    // No clock steps: the lane must not look idle before the advance below.
    wait_for(&f, &a, &id, TaskStatus::TaskStatusSucceeded, Duration::ZERO).await;
    f.clock.advance(LANE_IDLE_RETIRE - Duration::from_secs(1));
    f.service.inner.sweep().await;
    assert_eq!(f.service.inner.lanes.lock().unwrap().len(), 1);
}

// Real time: the SQL pool's acquire timeout would fire at once on a paused clock.
#[tokio::test]
async fn a_sweep_starts_a_lane_for_durable_work_left_by_an_earlier_run() {
    use plexspaces_channel::ClaimOptions;
    let repository = plexspaces_channel::create_channel_repository_from_shared_db(
        &plexspaces_proto::storage::v1::SharedDbConfig {
            connection_string: "sqlite::memory:".to_string(),
            auto_migrate: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // The row an earlier run left behind: the node restarted before any worker claimed it.
    let a = ctx("a");
    let record = TaskRecord {
        task_id: "left-over".to_string(),
        spec: Some(spec()),
        status: TaskStatus::TaskStatusPending as i32,
        ..Default::default()
    };
    let channel = repository
        .get_or_create_with_claim(
            &a,
            "tasks/jobs",
            ClaimOptions {
                lease: Duration::from_secs(30),
                max_deliveries: CHANNEL_MAX_DELIVERIES,
                keep_dead_letters: false,
            },
        )
        .await
        .unwrap();
    channel
        .send(Message {
            id: "left-over".to_string(),
            payload: prost::Message::encode_to_vec(&record),
            ..Default::default()
        })
        .await
        .unwrap();

    let queue = TaskQueueConfig {
        durable: true,
        visibility_timeout_seconds: 30,
        ..queue(3)
    };
    let f = fixture_on(queue, None, Some(repository));
    let mut done = f
        .bus
        .subscribe_system::<TaskCompletedEvent>()
        .await
        .unwrap();
    assert!(
        f.service.inner.lanes.lock().unwrap().is_empty(),
        "nothing submitted yet"
    );

    f.service.inner.sweep().await;
    // Generous ceiling: only reached when the task never ran.
    let event = tokio::time::timeout(Duration::from_secs(30), done.next())
        .await
        .expect("task ran")
        .unwrap();
    assert_eq!(
        (event.task_id.as_str(), event.status),
        ("left-over", TaskStatus::TaskStatusSucceeded as i32)
    );
}
