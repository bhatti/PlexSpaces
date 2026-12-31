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

//! Tests of LRU victim selection.

use crate::virtual_actor_manager::passivation::select_lru_victims;
use crate::ActorId;

/// An instance last accessed `age_secs` ago, as (access stamp in ms, id).
fn instance(name: &str, age_secs: u64) -> (u64, ActorId) {
    (
        (1_000 - age_secs) * 1_000,
        ActorId::new(name, "worker", "ns", "node1").unwrap(),
    )
}

fn victims_of(instances: &[(u64, ActorId)], max_pool: usize) -> Vec<ActorId> {
    let mut candidates: Vec<(u64, &ActorId)> = instances.iter().map(|(s, id)| (*s, id)).collect();
    select_lru_victims(&mut candidates, max_pool)
}

fn names(ids: &[ActorId]) -> Vec<String> {
    ids.iter().map(|id| id.name().to_string()).collect()
}

#[test]
fn victims_are_the_oldest_and_leave_one_free_slot() {
    // Pool of 3 with 3 live: evict 1 (the oldest) so the new actor fits.
    let candidates = vec![
        instance("fresh", 1),
        instance("oldest", 30),
        instance("mid", 10),
    ];
    let victims = victims_of(&candidates, 3);
    assert_eq!(names(&victims), vec!["oldest".to_string()]);
}

#[test]
fn victims_cover_every_instance_over_the_limit() {
    let candidates = vec![
        instance("a", 40),
        instance("b", 30),
        instance("c", 20),
        instance("d", 10),
    ];
    let victims = victims_of(&candidates, 2);
    assert_eq!(
        names(&victims),
        vec!["a".to_string(), "b".to_string(), "c".to_string()]
    );
}

#[test]
fn nothing_is_evicted_below_the_limit() {
    let candidates = vec![instance("a", 2), instance("b", 1)];
    assert!(victims_of(&candidates, 3).is_empty());
}

#[test]
fn zero_pool_evicts_everything_instead_of_underflowing() {
    let candidates = vec![instance("a", 2), instance("b", 1)];
    assert_eq!(victims_of(&candidates, 0).len(), 2);
}

// Idle detection and the passivation pass. Time is a `ManualClock`, so no test waits.

mod idle {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use plexspaces_common::{ActivationStrategy, ManualClock};
    use plexspaces_facet::Facet;

    use super::super::common::{
        create_test_manager_with_clock, scope, test_actor_id, test_spec, TimedLifecycleFacet,
        TEST_TENANT,
    };
    use crate::virtual_actor_manager::VirtualActorManager;
    use crate::{ActorFactory, ActorId, MessageSender, RequestContext, RequestContextExt};

    const TIMEOUT: Duration = Duration::from_secs(60);

    /// Factory that records the scope of every stop and can fail or pause them.
    #[derive(Default)]
    struct StopRecorder {
        stops: Mutex<Vec<(String, String, ActorId)>>,
        fail: AtomicBool,
        /// When set, a stop answers that the actor is already gone.
        gone: AtomicBool,
        /// When set, a stop announces itself on `entered` and waits for `release`.
        gate: Option<(tokio::sync::Notify, tokio::sync::Notify)>,
    }

    impl StopRecorder {
        fn stopped(&self) -> Vec<(String, String, ActorId)> {
            self.stops.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ActorFactory for StopRecorder {
        async fn activate_virtual_actor(
            &self,
            _ctx: &RequestContext,
            _actor_id: &ActorId,
        ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
            Err("activation is not used by these tests".into())
        }

        async fn spawn_actor(
            &self,
            _ctx: &RequestContext,
            _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
            _facets: Vec<Box<dyn Facet>>,
        ) -> Result<Arc<dyn MessageSender>, plexspaces_service_traits::ActorFactoryError> {
            Err("spawn is not used by these tests".into())
        }

        async fn stop_actor(
            &self,
            ctx: &RequestContext,
            actor_id: &ActorId,
        ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
            self.stops.lock().unwrap().push((
                ctx.tenant_id().to_string(),
                ctx.namespace().to_string(),
                actor_id.clone(),
            ));
            if let Some((entered, release)) = &self.gate {
                entered.notify_one();
                release.notified().await;
            }
            if self.gone.load(Ordering::SeqCst) {
                return Err(plexspaces_service_traits::ActorFactoryError::NotFound(
                    actor_id.to_string(),
                ));
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err("stop failed".into());
            }
            Ok(())
        }
    }

    /// Registers `name` in `tenant` and marks it activated, as the factory does on activation.
    async fn activate(
        manager: &VirtualActorManager,
        tenant: &str,
        name: &str,
        strategy: ActivationStrategy,
        idle_timeout: Duration,
    ) -> (RequestContext, ActorId) {
        let ctx = scope(tenant);
        let actor_id = test_actor_id(name);
        let facet = Arc::new(tokio::sync::RwLock::new(Box::new(TimedLifecycleFacet {
            strategy,
            idle_timeout,
        })
            as Box<dyn crate::VirtualActorLifecycleFacet>));
        manager
            .register(
                &ctx,
                actor_id.clone(),
                facet,
                test_spec("gen_server", "namespace", tenant),
            )
            .await
            .unwrap();
        manager.mark_activated(&ctx, &actor_id).await.unwrap();
        (ctx, actor_id)
    }

    /// Runs one passivation pass of `manager` against `factory`.
    async fn pass(manager: &Arc<VirtualActorManager>, factory: &Arc<StopRecorder>) -> Vec<ActorId> {
        let factory: Arc<dyn ActorFactory> = Arc::clone(factory) as Arc<dyn ActorFactory>;
        manager.run_passivation_pass(&factory).await
    }

    async fn lazy(manager: &VirtualActorManager, name: &str) -> (RequestContext, ActorId) {
        activate(
            manager,
            TEST_TENANT,
            name,
            ActivationStrategy::ActivationStrategyLazy,
            TIMEOUT,
        )
        .await
    }

    async fn idle_ids(manager: &VirtualActorManager) -> HashSet<String> {
        manager
            .idle_actors_to_deactivate()
            .await
            .into_iter()
            .map(|(_, id)| id.name().to_string())
            .collect()
    }

    #[tokio::test]
    async fn actor_is_not_idle_right_after_activation() {
        let (manager, _clock) = create_test_manager_with_clock().await;
        lazy(&manager, "fresh").await;
        assert!(idle_ids(&manager).await.is_empty());
    }

    #[tokio::test]
    async fn idle_exactly_the_timeout_passivates_and_one_ms_less_does_not() {
        let (manager, clock) = create_test_manager_with_clock().await;
        lazy(&manager, "boundary").await;

        clock.advance(TIMEOUT - Duration::from_millis(1));
        assert!(idle_ids(&manager).await.is_empty());

        clock.advance(Duration::from_millis(1));
        assert_eq!(
            idle_ids(&manager).await,
            HashSet::from(["boundary".to_string()])
        );
    }

    #[tokio::test]
    async fn access_resets_the_idle_timer() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let (ctx, actor_id) = lazy(&manager, "busy").await;

        clock.advance(Duration::from_secs(50));
        manager.access_handle(&ctx, &actor_id).touch();
        clock.advance(Duration::from_secs(50));
        assert!(idle_ids(&manager).await.is_empty());

        clock.advance(Duration::from_secs(10));
        assert_eq!(idle_ids(&manager).await.len(), 1);
    }

    #[tokio::test]
    async fn clock_moving_backwards_never_underflows_or_passivates() {
        let (manager, clock) = create_test_manager_with_clock().await;
        lazy(&manager, "skewed").await;

        clock.set(ManualClock::DEFAULT_START_MS - 3_600_000);
        assert!(idle_ids(&manager).await.is_empty());

        clock.set(-1);
        assert!(idle_ids(&manager).await.is_empty());
    }

    #[tokio::test]
    async fn each_actor_uses_its_own_idle_timeout() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let lazy_strategy = ActivationStrategy::ActivationStrategyLazy;
        activate(
            &manager,
            TEST_TENANT,
            "short",
            lazy_strategy.clone(),
            Duration::from_secs(10),
        )
        .await;
        activate(
            &manager,
            TEST_TENANT,
            "long",
            lazy_strategy,
            Duration::from_secs(600),
        )
        .await;

        clock.advance(Duration::from_secs(30));
        assert_eq!(
            idle_ids(&manager).await,
            HashSet::from(["short".to_string()])
        );
    }

    #[tokio::test]
    async fn eager_and_prewarm_actors_are_idle_checked() {
        let (manager, clock) = create_test_manager_with_clock().await;
        for (name, strategy) in [
            ("eager", ActivationStrategy::ActivationStrategyEager),
            ("prewarm", ActivationStrategy::ActivationStrategyPrewarm),
            ("lazy", ActivationStrategy::ActivationStrategyLazy),
        ] {
            activate(&manager, TEST_TENANT, name, strategy, TIMEOUT).await;
        }

        clock.advance(TIMEOUT);
        assert_eq!(
            idle_ids(&manager).await,
            HashSet::from([
                "eager".to_string(),
                "prewarm".to_string(),
                "lazy".to_string()
            ])
        );
    }

    #[tokio::test]
    async fn eviction_waits_for_the_pool_limit_then_evicts_the_least_recently_used() {
        let (manager, clock) = create_test_manager_with_clock().await;
        manager.set_max_pool_per_actor_type(3).await;
        let factory = Arc::new(StopRecorder::default());
        let (ctx, oldest) = lazy(&manager, "oldest").await;
        clock.advance(Duration::from_secs(1));
        lazy(&manager, "newer").await;

        // Two instances in a pool of three: room for the next activation.
        let probe = test_actor_id("probe");
        let evicted = manager
            .evict_lru_if_needed(&ctx, &probe, Some(factory.as_ref()))
            .await;
        assert!(evicted.is_empty() && factory.stopped().is_empty());

        // A third instance fills the pool: the least recently used one makes room.
        clock.advance(Duration::from_secs(1));
        lazy(&manager, "newest").await;
        let evicted = manager
            .evict_lru_if_needed(&ctx, &probe, Some(factory.as_ref()))
            .await;
        assert_eq!(evicted, vec![oldest]);
        assert_eq!(factory.stopped().len(), 1);
    }

    #[tokio::test]
    async fn pass_stops_idle_actors_in_their_own_tenant_scope() {
        let (manager, clock) = create_test_manager_with_clock().await;
        // The same actor id in two tenants is two independent instances.
        let strategy = ActivationStrategy::ActivationStrategyLazy;
        activate(&manager, "tenant-a", "shared", strategy.clone(), TIMEOUT).await;
        activate(&manager, "tenant-b", "shared", strategy, TIMEOUT).await;
        clock.advance(TIMEOUT);

        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder::default());
        assert_eq!(pass(&manager, &factory).await.len(), 2);

        let mut scopes: Vec<_> = factory
            .stopped()
            .into_iter()
            .map(|(tenant, namespace, id)| (tenant, namespace, id.name().to_string()))
            .collect();
        scopes.sort();
        assert_eq!(
            scopes,
            vec![
                (
                    "tenant-a".to_string(),
                    "namespace".to_string(),
                    "shared".to_string()
                ),
                (
                    "tenant-b".to_string(),
                    "namespace".to_string(),
                    "shared".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn pass_leaves_busy_actors_and_does_not_stop_a_passivated_actor_twice() {
        let (manager, clock) = create_test_manager_with_clock().await;
        lazy(&manager, "idle").await;
        let (ctx, busy) = lazy(&manager, "busy").await;
        clock.advance(TIMEOUT);
        manager.access_handle(&ctx, &busy).touch();

        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder::default());
        let passivated = pass(&manager, &factory).await;
        assert_eq!(
            passivated.iter().map(|id| id.name()).collect::<Vec<_>>(),
            vec!["idle"]
        );

        // The passivated actor is no longer tracked, so the next pass has nothing to stop
        // for it; the busy one is idle by now.
        clock.advance(TIMEOUT * 2);
        assert_eq!(factory.stopped().len(), 1);
        assert_eq!(pass(&manager, &factory).await.len(), 1);
        assert_eq!(factory.stopped().len(), 2);
        assert_eq!(factory.stopped()[1].2.name(), "busy");
    }

    #[tokio::test]
    async fn an_actor_that_is_already_gone_is_untracked_and_not_retried() {
        let (manager, clock) = create_test_manager_with_clock().await;
        lazy(&manager, "vanished").await;
        clock.advance(TIMEOUT);

        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder::default());
        factory.gone.store(true, Ordering::SeqCst);
        assert!(pass(&manager, &factory).await.is_empty());
        assert_eq!(factory.stopped().len(), 1);

        // Untracked: the next pass makes no stop call for it.
        assert!(pass(&manager, &factory).await.is_empty());
        assert_eq!(factory.stopped().len(), 1);
    }

    #[tokio::test]
    async fn an_actor_whose_type_bucket_is_missing_is_still_untracked_and_not_retried() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let (ctx, actor_id) = lazy(&manager, "orphaned").await;
        // The idle scan reads the access stamps; a stamp can outlive the type bucket that
        // tracked its actor (the actor was tracked under another type than the one now computed
        // from its metadata, or the bucket went with its namespace).
        crate::virtual_actor_manager::activation::lock(&manager.registry.active_instances_by_type)
            .clear();
        clock.advance(TIMEOUT);

        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder::default());
        factory.gone.store(true, Ordering::SeqCst);
        assert!(pass(&manager, &factory).await.is_empty());
        assert_eq!(factory.stopped().len(), 1);
        assert!(manager.access_stamp(&ctx, &actor_id).is_none());

        // Untracked: the passes after it make no stop call for it.
        assert!(pass(&manager, &factory).await.is_empty());
        assert_eq!(factory.stopped().len(), 1);
    }

    #[tokio::test]
    async fn untracking_drops_the_instance_from_whichever_type_bucket_holds_it() {
        let (manager, _clock) = create_test_manager_with_clock().await;
        let (ctx, actor_id) = lazy(&manager, "misfiled").await;
        {
            // Filed under a type other than the one its metadata names.
            let mut by_type = crate::virtual_actor_manager::activation::lock(
                &manager.registry.active_instances_by_type,
            );
            let (key, instances) = by_type.drain().next().unwrap();
            let other = crate::virtual_actor_manager::types::TypeKey::new(
                &key.tenant_id,
                &key.namespace,
                "SomeOtherType",
            );
            by_type.insert(other, instances);
        }

        manager.remove_from_active_tracking(&ctx, &actor_id).await;

        assert!(manager.access_stamp(&ctx, &actor_id).is_none());
        assert!(crate::virtual_actor_manager::activation::lock(
            &manager.registry.active_instances_by_type
        )
        .is_empty());
    }

    #[tokio::test]
    async fn an_actor_that_ends_on_its_own_is_untracked_by_the_teardown() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let manager = Arc::new(manager);
        manager
            .actor_registry
            .set_virtual_actor_manager(Arc::clone(&manager))
            .await;
        let (ctx, actor_id) = lazy(&manager, "ended").await;
        let (_, other) = lazy(&manager, "alive").await;
        assert!(manager.access_stamp(&ctx, &actor_id).is_some());

        // The teardown every stop cause ends in (here with no explicit stop before it).
        manager
            .actor_registry
            .teardown_actor(&ctx, &actor_id, None, crate::ExitReason::Normal)
            .await;

        assert!(manager.access_stamp(&ctx, &actor_id).is_none());
        // Only the ended actor leaves the tracking; the pass finds no stop to attempt for it.
        assert!(manager.access_stamp(&ctx, &other).is_some());
        clock.advance(TIMEOUT);
        let factory = Arc::new(StopRecorder::default());
        pass(&manager, &factory).await;
        let stopped: Vec<_> = factory
            .stopped()
            .into_iter()
            .map(|s| s.2.name().to_string())
            .collect();
        assert_eq!(stopped, vec!["alive".to_string()]);
    }

    #[tokio::test]
    async fn failed_stop_keeps_the_actor_tracked_for_the_next_pass() {
        let (manager, clock) = create_test_manager_with_clock().await;
        lazy(&manager, "stuck").await;
        clock.advance(TIMEOUT);

        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder::default());
        factory.fail.store(true, Ordering::SeqCst);
        assert!(pass(&manager, &factory).await.is_empty());

        factory.fail.store(false, Ordering::SeqCst);
        assert_eq!(pass(&manager, &factory).await.len(), 1);
        assert_eq!(factory.stopped().len(), 2);
    }

    #[tokio::test]
    async fn activation_in_flight_defers_passivation() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let (ctx, actor_id) = lazy(&manager, "activating").await;
        clock.advance(TIMEOUT);

        let guard = manager.try_acquire_activation(&ctx, &actor_id);
        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder::default());
        assert!(pass(&manager, &factory).await.is_empty());
        assert!(factory.stopped().is_empty());

        drop(guard);
        assert_eq!(pass(&manager, &factory).await.len(), 1);
    }

    #[tokio::test]
    async fn access_during_the_stop_cannot_revive_tracking() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let (ctx, actor_id) = lazy(&manager, "racing").await;
        clock.advance(TIMEOUT);

        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder {
            gate: Some((tokio::sync::Notify::new(), tokio::sync::Notify::new())),
            ..StopRecorder::default()
        });
        let passing = {
            let (manager, factory) = (Arc::clone(&manager), Arc::clone(&factory));
            tokio::spawn(async move { pass(&manager, &factory).await })
        };

        // The stop is in progress: this delivery lands exactly between the idle decision and the
        // completion of the stop.
        let (entered, release) = factory.gate.as_ref().unwrap();
        entered.notified().await;
        manager.access_handle(&ctx, &actor_id).touch();
        release.notify_one();

        assert_eq!(passing.await.unwrap().len(), 1);
        assert!(manager.access_stamp(&ctx, &actor_id).is_none());
        clock.advance(TIMEOUT);
        assert!(idle_ids(&manager).await.is_empty());
    }

    #[tokio::test]
    async fn an_actor_activated_again_during_its_stop_stays_tracked() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let (ctx, actor_id) = lazy(&manager, "reborn").await;
        clock.advance(TIMEOUT);
        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder {
            gate: Some((tokio::sync::Notify::new(), tokio::sync::Notify::new())),
            ..StopRecorder::default()
        });
        let passing = {
            let (manager, factory) = (Arc::clone(&manager), Arc::clone(&factory));
            tokio::spawn(async move { pass(&manager, &factory).await })
        };

        // The stop is in progress: the old incarnation is torn down and a new one is activated
        // before the pass finishes its bookkeeping.
        let (entered, release) = factory.gate.as_ref().unwrap();
        entered.notified().await;
        manager.remove_from_active_tracking(&ctx, &actor_id).await;
        manager.mark_activated(&ctx, &actor_id).await.unwrap();
        release.notify_one();
        passing.await.unwrap();

        assert!(
            manager.access_stamp(&ctx, &actor_id).is_some(),
            "the new incarnation is tracked"
        );
    }

    #[tokio::test]
    async fn a_delivery_between_scan_and_stop_keeps_the_actor() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let (ctx, actor_id) = lazy(&manager, "rescued").await;
        clock.advance(TIMEOUT);

        // The scan finds the actor idle; the delivery arrives before the pass re-checks it.
        assert_eq!(manager.idle_actors_to_deactivate().await.len(), 1);
        manager.access_handle(&ctx, &actor_id).touch();

        let manager = Arc::new(manager);
        let factory = Arc::new(StopRecorder::default());
        assert!(pass(&manager, &factory).await.is_empty());
        assert!(factory.stopped().is_empty());
    }

    /// Factory whose stops wait for the test and count how many run at the same time.
    struct HeldStops {
        running: std::sync::atomic::AtomicUsize,
        most_running: std::sync::atomic::AtomicUsize,
        /// One permit per stop that has started.
        started: tokio::sync::Semaphore,
        /// A stop returns once it can take a permit.
        release: tokio::sync::Semaphore,
        /// Stops whose future was dropped before it finished.
        abandoned: std::sync::atomic::AtomicUsize,
    }

    impl HeldStops {
        fn new() -> Self {
            Self {
                running: Default::default(),
                most_running: Default::default(),
                started: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
                abandoned: Default::default(),
            }
        }
    }

    /// Counts a stop as abandoned unless it ran to the end.
    struct StopRun<'a>(&'a HeldStops, bool);

    impl Drop for StopRun<'_> {
        fn drop(&mut self) {
            self.0.running.fetch_sub(1, Ordering::SeqCst);
            if !self.1 {
                self.0.abandoned.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    #[async_trait]
    impl ActorFactory for HeldStops {
        async fn activate_virtual_actor(
            &self,
            _: &RequestContext,
            _: &ActorId,
        ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
            Err("activation is not used by these tests".into())
        }

        async fn spawn_actor(
            &self,
            _: &RequestContext,
            _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
            _: Vec<Box<dyn Facet>>,
        ) -> Result<Arc<dyn MessageSender>, plexspaces_service_traits::ActorFactoryError> {
            Err("spawn is not used by these tests".into())
        }

        async fn stop_actor(
            &self,
            _: &RequestContext,
            _: &ActorId,
        ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_running.fetch_max(now, Ordering::SeqCst);
            let mut run = StopRun(self, false);
            self.started.add_permits(1);
            self.release.acquire().await.expect("never closed").forget();
            run.1 = true;
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_pass_stops_a_bounded_number_of_actors_at_a_time() {
        let (manager, clock) = create_test_manager_with_clock().await;
        for n in 0..40 {
            lazy(&manager, &format!("idle-{n}")).await;
        }
        clock.advance(TIMEOUT);
        let manager = Arc::new(manager);
        let factory = Arc::new(HeldStops::new());
        let pass = {
            let (manager, factory) = (
                Arc::clone(&manager),
                Arc::clone(&factory) as Arc<dyn ActorFactory>,
            );
            tokio::spawn(async move { manager.run_passivation_pass(&factory).await })
        };

        // The first batch runs and the rest waits for a free slot: with the bound, exactly the
        // 16 stops that signalled are running, whatever else the pass has scheduled.
        factory.started.acquire_many(16).await.unwrap().forget();
        assert_eq!(factory.running.load(Ordering::SeqCst), 16);

        factory.release.add_permits(40);
        assert_eq!(pass.await.unwrap().len(), 40);
        assert_eq!(factory.most_running.load(Ordering::SeqCst), 16);
    }

    #[tokio::test]
    async fn dropping_a_pass_abandons_a_stuck_stop_instead_of_waiting_for_it() {
        let (manager, clock) = create_test_manager_with_clock().await;
        lazy(&manager, "stuck").await;
        clock.advance(TIMEOUT);
        let manager = Arc::new(manager);
        let factory = Arc::new(HeldStops::new());
        let pass = {
            let (manager, factory) = (
                Arc::clone(&manager),
                Arc::clone(&factory) as Arc<dyn ActorFactory>,
            );
            tokio::spawn(async move { manager.run_passivation_pass(&factory).await })
        };
        factory.started.acquire().await.unwrap().forget();

        // What the node's shutdown does to a pass in flight.
        pass.abort();
        assert!(pass.await.unwrap_err().is_cancelled());

        // The stop task was aborted with the pass; nothing is left running.
        while factory.running.load(Ordering::SeqCst) != 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(factory.abandoned.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn touching_the_access_handle_resets_the_idle_timer() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let (ctx, actor_id) = lazy(&manager, "looped").await;
        let handle = manager.access_handle(&ctx, &actor_id);

        clock.advance(Duration::from_secs(59));
        handle.touch();
        clock.advance(Duration::from_secs(59));
        assert!(idle_ids(&manager).await.is_empty());

        clock.advance(Duration::from_secs(1));
        assert_eq!(idle_ids(&manager).await.len(), 1);
    }

    #[tokio::test]
    async fn access_handle_created_before_activation_starts_fresh_and_is_reused() {
        let (manager, clock) = create_test_manager_with_clock().await;
        clock.advance(Duration::from_secs(3_600));
        let ctx = scope(TEST_TENANT);
        let actor_id = test_actor_id("early");
        let handle = manager.access_handle(&ctx, &actor_id);
        // The stamp starts at the current time, not at the epoch, so the instance is not idle.
        assert!(manager.idle_actors_to_deactivate().await.is_empty());

        // Recording the activation reuses the stamp the handle refreshes.
        let facet = Arc::new(tokio::sync::RwLock::new(Box::new(TimedLifecycleFacet {
            strategy: ActivationStrategy::ActivationStrategyLazy,
            idle_timeout: TIMEOUT,
        })
            as Box<dyn crate::VirtualActorLifecycleFacet>));
        manager
            .register(
                &ctx,
                actor_id.clone(),
                facet,
                test_spec("gen_server", "namespace", TEST_TENANT),
            )
            .await
            .unwrap();
        manager.mark_activated(&ctx, &actor_id).await.unwrap();
        clock.advance(TIMEOUT - Duration::from_millis(1));
        handle.touch();
        clock.advance(TIMEOUT - Duration::from_millis(1));
        assert!(idle_ids(&manager).await.is_empty());
    }

    #[tokio::test]
    async fn actor_without_an_access_stamp_is_never_idle() {
        let (manager, clock) = create_test_manager_with_clock().await;
        let ctx = scope(TEST_TENANT);
        let actor_id = test_actor_id("never-activated");
        let facet = Arc::new(tokio::sync::RwLock::new(Box::new(TimedLifecycleFacet {
            strategy: ActivationStrategy::ActivationStrategyLazy,
            idle_timeout: TIMEOUT,
        })
            as Box<dyn crate::VirtualActorLifecycleFacet>));
        manager
            .register(
                &ctx,
                actor_id,
                facet,
                test_spec("gen_server", "namespace", TEST_TENANT),
            )
            .await
            .unwrap();

        clock.advance(TIMEOUT * 10);
        assert!(idle_ids(&manager).await.is_empty());
    }
}
