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

//! The group key is claimed before any shard is spawned and released when the create ends.

use super::*;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::actor::v1::{
    CreateShardGroupRequest, DataParallelConfig, NodePlacement, NodePlacementStrategy,
};

async fn service() -> ActorServiceImpl {
    let registry = create_test_registry("node1").await;
    create_test_actor_service(registry, "node1".to_string()).await
}

fn ctx() -> RequestContext {
    RequestContext::new_without_auth("tenant".to_string(), "ns".to_string())
}

/// A create whose first shard cannot be spawned: it is placed on a node nobody can reach.
fn unplaceable(group_id: &str) -> CreateShardGroupRequest {
    CreateShardGroupRequest {
        config: Some(DataParallelConfig {
            group_id: group_id.to_string(),
            shard_count: 2,
            placement: Some(NodePlacement {
                strategy: NodePlacementStrategy::NodePlacementStrategyNodeIds as i32,
                node_ids: vec!["unreachable-node".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        }),
        actor_type: "worker".to_string(),
        ..Default::default()
    }
}

/// An authenticating service on `node1` of cluster `heat`; `node2` is in it, `node3` is not.
async fn service_in_a_cluster() -> ActorServiceImpl {
    let registry = create_test_registry("node1").await;
    let service = create_test_actor_service_with_auth(registry, "node1".to_string(), true).await;
    let nodes = vec![
        node_in_cluster("node1", "heat"),
        node_in_cluster("node2", "heat"),
        node_in_cluster("node3", "other"),
    ];
    service
        .service_locator
        .register_node_registry(Arc::new(MockNodeRegistry { nodes }))
        .await;
    assign_cluster(&service, "heat").await;
    service
}

fn placed_on(node_ids: &[&str]) -> CreateShardGroupRequest {
    let mut req = unplaceable("g");
    let placement = req
        .config
        .as_mut()
        .and_then(|config| config.placement.as_mut())
        .unwrap();
    placement.node_ids = node_ids.iter().map(|id| id.to_string()).collect();
    req
}

async fn create_as_restricted(
    service: &ActorServiceImpl,
    req: CreateShardGroupRequest,
) -> Result<(), tonic::Status> {
    use plexspaces_actor::namespace_test_callers::{request, Case, CALLERS};
    ActorServiceTrait::create_shard_group(service, request(&CALLERS[0], Case::Own, req))
        .await
        .map(|_| ())
}

#[tokio::test]
async fn an_explicit_placement_outside_the_cluster_is_refused_without_naming_the_node() {
    let service = service_in_a_cluster().await;
    for node in ["node3", "ghost-node"] {
        let refused = create_as_restricted(&service, placed_on(&[node]))
            .await
            .unwrap_err();
        assert!(!refused.message().contains(node), "{}", refused.message());
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(
            refused
                .message()
                .ends_with(crate::actor_service::partition::create::PLACEMENT_NODE_NOT_IN_CLUSTER),
            "{}",
            refused.message()
        );
    }
    assert!(service.shard_groups.read().await.is_empty());
}

#[tokio::test]
async fn a_failed_remote_spawn_tells_a_restricted_caller_nothing_about_the_node() {
    let service = service_in_a_cluster().await;
    let failed = create_as_restricted(&service, placed_on(&["node2"]))
        .await
        .unwrap_err();
    assert!(!failed.message().contains("node2"), "{}", failed.message());
    assert!(
        failed.message().ends_with("remote node is unavailable"),
        "{}",
        failed.message()
    );
}

#[tokio::test]
async fn a_failed_local_spawn_gives_a_restricted_caller_the_fixed_text_not_the_cause() {
    let service = service_in_a_cluster().await;
    let mut req = unplaceable("g");
    req.config.as_mut().unwrap().placement = None;

    let failed = create_as_restricted(&service, req).await.unwrap_err();

    assert_eq!(failed.code(), tonic::Code::Internal);
    assert_eq!(failed.message(), "Failed to spawn a shard on this node");
}

#[tokio::test]
async fn a_create_is_refused_while_another_create_holds_the_group_key() {
    let service = service().await;
    let held = service.reserve_group_key(&ctx(), "g").await.unwrap();

    // The refusal is the claim's, not the spawn failure this request would otherwise end with.
    let refused = service
        .create_shard_group_internal(&ctx(), unplaceable("g"))
        .await
        .unwrap_err();
    assert_eq!(
        boxed_code(refused),
        (
            tonic::Code::Aborted,
            "ShardGroup g is already being created".into()
        )
    );

    let other_scope = RequestContext::new_without_auth("tenant".to_string(), "other".to_string());
    drop(
        service
            .reserve_group_key(&other_scope, "g")
            .await
            .expect("another scope is not blocked"),
    );
    drop(held);
    service
        .reserve_group_key(&ctx(), "g")
        .await
        .expect("the claim ends with its holder");
}

#[tokio::test]
async fn a_failed_create_releases_its_claim_and_leaves_no_group() {
    let service = service().await;

    let failed = service
        .create_shard_group_internal(&ctx(), unplaceable("g"))
        .await
        .unwrap_err();
    assert_eq!(
        boxed_code(failed),
        (
            tonic::Code::InvalidArgument,
            crate::actor_service::partition::create::PLACEMENT_NODE_NOT_IN_CLUSTER.to_string()
        )
    );

    assert!(service.shard_groups.read().await.is_empty());
    service
        .reserve_group_key(&ctx(), "g")
        .await
        .expect("a failed create releases the key");
}

#[tokio::test]
async fn listing_groups_follows_the_shared_page_window() {
    use plexspaces_common::{DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};
    use plexspaces_proto::actor::v1::{
        actor_service_server::ActorService as _, ListShardGroupsRequest,
    };
    use plexspaces_proto::common::v1::PageRequest;

    let service = service().await;
    let scope = ctx();
    let total = DEFAULT_PAGE_SIZE + 5;
    for index in 0..total {
        service.shard_groups.write().await.insert(
            crate::actor_service::partition::ShardGroupKey::new(&scope, &format!("g{index}")),
            Default::default(),
        );
    }
    let list = |page: Option<PageRequest>| {
        let service = &service;
        let scope = &scope;
        async move {
            let mut request = tonic::Request::new(ListShardGroupsRequest {
                page,
                ..Default::default()
            });
            plexspaces_actor::apply_request_context_to_grpc_metadata(scope, request.metadata_mut());
            service.list_shard_groups(request).await
        }
    };
    let page = |offset, limit| {
        Some(PageRequest {
            offset,
            limit,
            ..Default::default()
        })
    };

    // No page, or a zero limit, is the default page and not an empty one.
    for response in [list(None).await, list(page(0, 0)).await] {
        let response = response.unwrap().into_inner();
        assert_eq!(response.groups.len(), DEFAULT_PAGE_SIZE);
        assert!(response.page.unwrap().has_next);
    }
    let capped = list(page(0, i32::MAX)).await.unwrap().into_inner();
    assert_eq!(capped.groups.len(), total);
    assert_eq!(capped.page.unwrap().limit as usize, MAX_PAGE_SIZE);
    assert_eq!(
        list(page(-1, 10)).await.unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        list(page(0, -1)).await.unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
}

#[tokio::test]
async fn a_group_records_a_bounded_number_of_barrier_ids() {
    use crate::actor_service::partition::collective::MAX_BARRIERS_PER_GROUP;
    use plexspaces_proto::actor::v1::BarrierShardGroupRequest;

    let service = service().await;
    let scope = ctx();
    let group = plexspaces_proto::actor::v1::ShardGroup {
        barrier_rounds: (0..MAX_BARRIERS_PER_GROUP)
            .map(|i| (format!("b{i}"), 1))
            .collect(),
        ..Default::default()
    };
    service.shard_groups.write().await.insert(
        crate::actor_service::partition::ShardGroupKey::new(&scope, "g"),
        group,
    );
    let barrier = |barrier_id: &str| BarrierShardGroupRequest {
        group_id: "g".to_string(),
        barrier_id: barrier_id.to_string(),
        ..Default::default()
    };
    let status = |error: Box<dyn std::error::Error + Send + Sync>| {
        error.downcast::<tonic::Status>().expect("a Status").code()
    };

    // A known barrier passes the bound (and meets the group's lack of shards); a new one is refused.
    let known = service
        .barrier_shard_group_internal(&scope, barrier("b0"))
        .await
        .unwrap_err();
    assert_eq!(status(known), tonic::Code::FailedPrecondition);
    let new = service
        .barrier_shard_group_internal(&scope, barrier("one-too-many"))
        .await
        .unwrap_err();
    assert_eq!(status(new), tonic::Code::ResourceExhausted);
}

#[tokio::test]
async fn a_barrier_id_longer_than_the_bound_is_refused_before_the_group_is_read() {
    use crate::actor_service::partition::collective::MAX_BARRIER_ID_BYTES;
    use plexspaces_proto::actor::v1::BarrierShardGroupRequest;

    let barrier = |barrier_id: String| BarrierShardGroupRequest {
        group_id: "absent".to_string(),
        barrier_id,
        ..Default::default()
    };
    let status = |error: Box<dyn std::error::Error + Send + Sync>| {
        error.downcast::<tonic::Status>().expect("a Status").code()
    };
    let service = service().await;

    let at_the_bound = service
        .barrier_shard_group_internal(&ctx(), barrier("b".repeat(MAX_BARRIER_ID_BYTES)))
        .await
        .unwrap_err();
    assert_eq!(
        status(at_the_bound),
        tonic::Code::NotFound,
        "the id passes, the group is missing"
    );
    let beyond = service
        .barrier_shard_group_internal(&ctx(), barrier("b".repeat(MAX_BARRIER_ID_BYTES + 1)))
        .await
        .unwrap_err();
    assert_eq!(status(beyond), tonic::Code::InvalidArgument);
}

fn scoped<T>(message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    plexspaces_actor::apply_request_context_to_grpc_metadata(&ctx(), request.metadata_mut());
    request
}

/// A shard id on this node that nothing runs under.
fn gone_shard(service: &ActorServiceImpl, name: &str) -> String {
    service
        .build_canonical_actor_id(name, "worker", "ns", "node1")
        .unwrap()
        .to_string()
}

async fn insert_group(
    service: &ActorServiceImpl,
    group_id: &str,
    state: plexspaces_proto::actor::v1::ShardGroupState,
    shard_actor_ids: Vec<String>,
) {
    let group = plexspaces_proto::actor::v1::ShardGroup {
        config: Some(DataParallelConfig {
            group_id: group_id.to_string(),
            shard_count: shard_actor_ids.len() as u32,
            ..Default::default()
        }),
        state: state as i32,
        shard_actor_ids,
        ..Default::default()
    };
    service.shard_groups.write().await.insert(
        crate::actor_service::partition::ShardGroupKey::new(&ctx(), group_id),
        group,
    );
}

fn boxed_code(error: Box<dyn std::error::Error + Send + Sync>) -> (tonic::Code, String) {
    let status = error.downcast::<tonic::Status>().expect("a Status");
    (status.code(), status.message().to_string())
}

#[tokio::test]
async fn a_shard_that_is_already_gone_counts_as_stopped() {
    let service = service().await;
    let factory = service.service_locator.get_actor_factory().await.unwrap();
    let ids = vec![gone_shard(&service, "s0"), gone_shard(&service, "s1")];

    let not_stopped = service.stop_spawned_shards(&ctx(), &factory, &ids).await;

    assert!(
        not_stopped.is_empty(),
        "an actor that is not registered is already stopped: {not_stopped:?}"
    );
}

#[tokio::test]
async fn deleting_a_group_whose_shards_are_already_gone_removes_it() {
    use plexspaces_proto::actor::v1::{
        actor_service_server::ActorService as _, DeleteShardGroupRequest, ShardGroupState,
    };

    let service = service().await;
    insert_group(
        &service,
        "g",
        ShardGroupState::ShardGroupStateStopping,
        vec![gone_shard(&service, "s0")],
    )
    .await;

    for _ in 0..2 {
        service
            .delete_shard_group(scoped(DeleteShardGroupRequest {
                group_id: "g".to_string(),
                ..Default::default()
            }))
            .await
            .expect("a delete, and a second one, finish");
    }

    assert!(service.shard_groups.read().await.is_empty());
}

/// A factory whose stop reports that it started, waits to be released and then reports that it
/// ran to its end.
struct GatedStopFactory {
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    finished: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[async_trait::async_trait]
impl plexspaces_actor::ActorFactory for GatedStopFactory {
    async fn activate_virtual_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &plexspaces_actor::ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Err("activation is not used by this test".into())
    }

    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_actor::ActorSpawnSpec,
        _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<
        Arc<dyn plexspaces_actor::MessageSender>,
        plexspaces_service_traits::ActorFactoryError,
    > {
        Err("spawn is not used by this test".into())
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &plexspaces_actor::ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        let entered = self.entered.lock().unwrap().take();
        let release = self.release.lock().unwrap().take();
        let finished = self.finished.lock().unwrap().take();
        if let Some(entered) = entered {
            entered.send(()).ok();
        }
        if let Some(release) = release {
            release.await.ok();
        }
        if let Some(finished) = finished {
            finished.send(()).ok();
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_local_stop_that_outlasts_its_bound_is_reported_but_not_cancelled() {
    let service = service().await;
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    let (finished_tx, finished) = tokio::sync::oneshot::channel();
    let factory: Arc<dyn plexspaces_actor::ActorFactory> = Arc::new(GatedStopFactory {
        entered: std::sync::Mutex::new(Some(entered_tx)),
        release: std::sync::Mutex::new(Some(release_rx)),
        finished: std::sync::Mutex::new(Some(finished_tx)),
    });
    let ids = vec![gone_shard(&service, "s0")];

    let scope = ctx();
    let stop = service.stop_spawned_shards(&scope, &factory, &ids);
    tokio::pin!(stop);
    tokio::select! {
        done = &mut stop => panic!("the stop ended before it started: {done:?}"),
        _ = entered => {}
    }
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(11)).await;
    let not_stopped = tokio::time::timeout(std::time::Duration::from_secs(1), stop)
        .await
        .expect("the stop outlasted its bound");
    assert_eq!(
        not_stopped, ids,
        "a stop past its bound is reported as not stopped"
    );

    release.send(()).unwrap();
    finished
        .await
        .expect("the stop was cancelled instead of left to finish");
}

/// A factory whose first stop never ends; every later stop succeeds.
struct FirstStopHangsFactory {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl plexspaces_actor::ActorFactory for FirstStopHangsFactory {
    async fn activate_virtual_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &plexspaces_actor::ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Err("activation is not used by this test".into())
    }

    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_actor::ActorSpawnSpec,
        _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<
        Arc<dyn plexspaces_actor::MessageSender>,
        plexspaces_service_traits::ActorFactoryError,
    > {
        Err("spawn is not used by this test".into())
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &plexspaces_actor::ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_hung_local_stop_skips_the_rest_of_the_local_shards_and_a_repeat_stop_is_safe() {
    let service = service().await;
    let hanging = Arc::new(FirstStopHangsFactory {
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let factory: Arc<dyn plexspaces_actor::ActorFactory> = hanging.clone();
    let ids = vec![
        gone_shard(&service, "s0"),
        gone_shard(&service, "s1"),
        gone_shard(&service, "s2"),
    ];

    tokio::time::pause();
    let not_stopped = service.stop_spawned_shards(&ctx(), &factory, &ids).await;
    assert_eq!(
        not_stopped, ids,
        "one hung stop leaves the node's other shards untried"
    );
    assert_eq!(
        hanging.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the other shards were not tried"
    );

    // The hung stop is still the actor's stop in flight: the retry reports on it.
    let retried = service.stop_spawned_shards(&ctx(), &factory, &ids).await;
    assert_eq!(
        retried, ids,
        "a retry reports on the stop that is still running"
    );
    assert_eq!(
        hanging.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the retry started no second stop"
    );
}

/// A factory whose first stop waits to be released; every later stop succeeds at once.
struct FirstStopWaitsFactory {
    calls: std::sync::atomic::AtomicUsize,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl plexspaces_actor::ActorFactory for FirstStopWaitsFactory {
    async fn activate_virtual_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &plexspaces_actor::ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Err("activation is not used by this test".into())
    }

    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_actor::ActorSpawnSpec,
        _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<
        Arc<dyn plexspaces_actor::MessageSender>,
        plexspaces_service_traits::ActorFactoryError,
    > {
        Err("spawn is not used by this test".into())
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &plexspaces_actor::ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            self.release.notified().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn retries_against_one_hung_local_stop_share_it_and_the_entry_ends_with_the_stop() {
    let service = service().await;
    let waiting = Arc::new(FirstStopWaitsFactory {
        calls: std::sync::atomic::AtomicUsize::new(0),
        release: tokio::sync::Notify::new(),
    });
    let factory: Arc<dyn plexspaces_actor::ActorFactory> = waiting.clone();
    let ids = vec![gone_shard(&service, "s0")];
    let calls = || waiting.calls.load(std::sync::atomic::Ordering::SeqCst);

    tokio::time::pause();
    for _ in 0..3 {
        assert_eq!(
            service.stop_spawned_shards(&ctx(), &factory, &ids).await,
            ids
        );
    }
    assert_eq!(
        calls(),
        1,
        "three attempts against one hung stop started one stop"
    );
    let in_flight: Vec<_> = service
        .local_stops
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    assert_eq!(in_flight.len(), 1);

    waiting.release.notify_one();
    for stop in in_flight {
        stop.await.expect("the released stop ends well");
    }
    assert!(
        service.local_stops.lock().unwrap().is_empty(),
        "the entry ends with the stop"
    );

    assert!(service
        .stop_spawned_shards(&ctx(), &factory, &ids)
        .await
        .is_empty());
    assert_eq!(calls(), 2, "a retry after the stop ended stops again");
}

#[tokio::test]
async fn every_delete_attempt_takes_the_group_out_of_the_task_router() {
    use plexspaces_proto::actor::v1::{
        actor_service_server::ActorService as _, DeleteShardGroupRequest, ShardGroup,
        ShardGroupState,
    };

    let service = service().await;
    let router = Arc::new(plexspaces_scheduler::TaskRouter::new(|_, _| async {
        Err("no channels".to_string())
    }));
    service
        .service_locator
        .register_task_router(router.clone())
        .await;
    // A retry: the group is already STOPPING and a first attempt left it routable (its
    // unregistration failed or its future was dropped). The unparsable shard keeps the delete failing.
    let routed = ShardGroup {
        config: Some(DataParallelConfig {
            group_id: "g".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    router.register_group(&ctx(), routed).await.unwrap();
    insert_group(
        &service,
        "g",
        ShardGroupState::ShardGroupStateStopping,
        vec!["not-a-canonical-id".to_string()],
    )
    .await;

    let refused = service
        .delete_shard_group(scoped(DeleteShardGroupRequest {
            group_id: "g".to_string(),
            ..Default::default()
        }))
        .await
        .unwrap_err();

    assert_eq!(refused.code(), tonic::Code::Unavailable);
    let gone = router.get_group(&ctx(), "g").await;
    assert!(
        matches!(&gone, Err(plexspaces_scheduler::TaskRouterError::GroupNotFound(id)) if id == "g"),
        "the retry unregistered the group: {gone:?}"
    );
}

#[tokio::test]
async fn a_failed_delete_keeps_the_whole_shard_list_and_every_operation_but_delete_is_refused() {
    const STOPPING_REFUSAL: &str = "The ShardGroup is being stopped; delete it again to finish";
    use plexspaces_proto::actor::v1::{
        actor_service_server::ActorService as _, BarrierShardGroupRequest,
        BroadcastShardGroupRequest, DeleteShardGroupRequest, GetShardGroupRequest,
        ReduceShardGroupRequest, SendToShardRequest, ShardGroupState,
    };

    let service = service().await;
    // The unparsable id can never be stopped; the first one is gone and must keep its index.
    let ids = vec![gone_shard(&service, "s0"), "not-a-canonical-id".to_string()];
    insert_group(
        &service,
        "g",
        ShardGroupState::ShardGroupStateActive,
        ids.clone(),
    )
    .await;

    let refused = service
        .delete_shard_group(scoped(DeleteShardGroupRequest {
            group_id: "g".to_string(),
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::Unavailable);

    let kept = service
        .shard_groups
        .read()
        .await
        .values()
        .next()
        .cloned()
        .unwrap();
    assert_eq!(
        kept.shard_actor_ids, ids,
        "the list is never shrunk, so no index shifts"
    );
    assert_eq!(kept.state, ShardGroupState::ShardGroupStateStopping as i32);

    let group_id = "g".to_string();
    let expected = (
        tonic::Code::FailedPrecondition,
        STOPPING_REFUSAL.to_string(),
    );
    let status = |status: tonic::Status| (status.code(), status.message().to_string());
    assert_eq!(
        status(
            service
                .get_shard_group(scoped(GetShardGroupRequest {
                    group_id: group_id.clone(),
                    ..Default::default()
                }))
                .await
                .unwrap_err()
        ),
        expected
    );
    assert_eq!(
        status(
            service
                .send_to_shard(scoped(SendToShardRequest {
                    group_id: group_id.clone(),
                    partition_key: b"k".to_vec(),
                    ..Default::default()
                }))
                .await
                .unwrap_err()
        ),
        expected
    );
    let broadcast = service
        .broadcast_shard_group_internal(
            &ctx(),
            BroadcastShardGroupRequest {
                group_id: group_id.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(boxed_code(broadcast), expected);
    let reduce = service
        .reduce_shard_group_internal(
            &ctx(),
            ReduceShardGroupRequest {
                group_id: group_id.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(boxed_code(reduce), expected);
    let barrier = service
        .barrier_shard_group_internal(
            &ctx(),
            BarrierShardGroupRequest {
                group_id: group_id.clone(),
                barrier_id: "b".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(boxed_code(barrier), expected);
    let recreate = service
        .create_shard_group_internal(&ctx(), unplaceable("g"))
        .await
        .unwrap_err();
    assert_eq!(boxed_code(recreate), expected);
}

#[tokio::test]
async fn purging_a_namespace_removes_its_groups_even_when_a_shard_cannot_be_stopped() {
    use plexspaces_actor::actor_context::ActorService as _;
    use plexspaces_proto::actor::v1::ShardGroupState;

    let service = service().await;
    insert_group(
        &service,
        "stuck",
        ShardGroupState::ShardGroupStateActive,
        vec![gone_shard(&service, "s0"), "not-a-canonical-id".to_string()],
    )
    .await;

    let purged = service
        .purge_shard_groups_for_namespace(&ctx(), "ns")
        .await
        .unwrap();

    assert_eq!(purged, 1);
    assert!(service.shard_groups.read().await.is_empty());
}

#[tokio::test]
async fn a_listing_shows_a_stopping_group_without_its_shards() {
    use plexspaces_proto::actor::v1::{
        actor_service_server::ActorService as _, ListShardGroupsRequest, ShardGroupState,
    };

    let service = service().await;
    insert_group(
        &service,
        "g",
        ShardGroupState::ShardGroupStateStopping,
        vec![gone_shard(&service, "s0")],
    )
    .await;

    let listed = service
        .list_shard_groups(scoped(ListShardGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(listed.groups.len(), 1);
    assert_eq!(
        listed.groups[0].state,
        ShardGroupState::ShardGroupStateStopping as i32
    );
    assert!(listed.groups[0].shard_actor_ids.is_empty());
}

#[tokio::test]
async fn reserving_an_existing_group_is_refused_and_leaves_no_claim() {
    let service = service().await;
    service.shard_groups.write().await.insert(
        crate::actor_service::partition::ShardGroupKey::new(&ctx(), "g"),
        Default::default(),
    );

    let refused = service
        .reserve_group_key(&ctx(), "g")
        .await
        .err()
        .expect("the group exists");
    assert_eq!(
        boxed_code(refused),
        (
            tonic::Code::AlreadyExists,
            crate::actor_service::partition::create::group_exists_message("g")
        )
    );
    assert!(service.groups_being_created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_grpc_handler_answers_a_refused_create_with_the_refusals_own_code() {
    use plexspaces_proto::actor::v1::actor_service_server::ActorService as _;
    let service = service().await;
    let mut empty_id = unplaceable("g");
    empty_id.config.as_mut().unwrap().group_id.clear();
    let invalid = service
        .create_shard_group(scoped(empty_id))
        .await
        .unwrap_err();
    assert_eq!(invalid.code(), tonic::Code::InvalidArgument, "{invalid:?}");

    let active = plexspaces_proto::actor::v1::ShardGroupState::ShardGroupStateActive;
    insert_group(&service, "g", active, vec![]).await;
    let duplicate = service
        .create_shard_group(scoped(unplaceable("g")))
        .await
        .unwrap_err();
    assert_eq!(
        duplicate.code(),
        tonic::Code::AlreadyExists,
        "{duplicate:?}"
    );
}
