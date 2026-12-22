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

//! Namespace authorization of the ActorService RPCs, through the gRPC entry points with
//! authentication on: callers {restricted, wildcard, tenant admin, no claim, delegated node
//! call} x namespace {own, other, empty} x source {body field, embedded actor id, canonical id in
//! `actor_type`, link and monitor operands}. A refused call carries the one fixed message and
//! happens before any side effect.

use super::*;
use crate::actor_service::supervision::{MAX_SPAWN_INSTANCES, MAX_SPAWN_REQUESTS};
use plexspaces_actor::namespace_test_callers::{
    assert_outcome, denied_message, request, Caller, Case, CALLERS, OTHER, OWN, TENANT,
};
use plexspaces_proto::actor::v1::{
    ActorDownNotification, AskReplyRequest, DeleteActorRequest, DemonitorActorRequest,
    LinkActorRequest, MonitorActorRequest, SpawnActorRequest, SpawnActorsRequest,
    UnlinkActorRequest,
};
use plexspaces_proto::common::v1::ActorIdentity;
use tonic::Code;

async fn auth_service() -> ActorServiceImpl {
    let registry = create_test_registry("node1").await;
    create_test_actor_service_with_auth(registry, "node1".to_string(), true).await
}

fn id_in(name: &str, namespace: &str) -> String {
    test_actor_id(name, "worker", namespace, "node1").to_string()
}

/// Runs `call` for every caller and case, asserting the outcome against the caller's table with
/// `reached` as the accepted codes of a call that was not refused.
async fn for_every_caller_and_case<F, Fut, T>(reached: &[Code], call: F)
where
    F: Fn(&'static Caller, Case) -> Fut,
    Fut: std::future::Future<Output = Result<T, tonic::Status>>,
    T: std::fmt::Debug,
{
    for caller in &CALLERS {
        for case in Case::ALL {
            let label = format!("{} / {:?}", caller.name, case);
            assert_outcome(
                &label,
                call(caller, case).await,
                caller.is_denied(case),
                reached,
            );
        }
    }
}

fn spawn_spec(name: &str) -> plexspaces_actor::ActorSpawnSpec {
    plexspaces_actor::ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: name.to_string(),
            actor_type: "worker".to_string(),
        }),
        ..Default::default()
    }
}

/// Registers a live actor of tenant `TENANT` and returns its mailbox receiver, which keeps the
/// actor alive.
async fn register_live_actor(
    service: &ActorServiceImpl,
    name: &str,
    namespace: &str,
) -> (ActorId, plexspaces_channel::mailbox::MailboxReceiver) {
    let actor_id = test_actor_id(name, "worker", namespace, "node1");
    let (mailbox, receiver) = Mailbox::new(
        mailbox_config_default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .expect("mailbox");
    register_test_actor_in_tenant(
        service.get_actor_registry().await,
        actor_id.clone(),
        Arc::new(mailbox),
        service.service_locator.clone(),
        "worker",
        (TENANT, namespace),
    )
    .await;
    (actor_id, receiver)
}

fn scope(namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(TENANT.to_string(), namespace.to_string())
}

#[tokio::test]
async fn send_message_authorizes_the_body_namespace() {
    let service = auth_service().await;
    for_every_caller_and_case(&[Code::NotFound], |caller, case| {
        let service = &service;
        async move {
            let message = SendMessageRequest {
                namespace: case.body().to_string(),
                actor_type: "worker".to_string(),
                http_method: "POST".to_string(),
                ..Default::default()
            };
            ActorServiceTrait::send_message(service, request(caller, case, message))
                .await
                .map(|r| r.into_inner())
        }
    })
    .await;
}

#[tokio::test]
async fn ask_reply_authorizes_the_body_namespace() {
    let service = auth_service().await;
    for_every_caller_and_case(&[Code::NotFound], |caller, case| {
        let service = &service;
        async move {
            let message = AskReplyRequest {
                namespace: case.body().to_string(),
                actor_type: "worker".to_string(),
                ..Default::default()
            };
            ActorServiceTrait::ask_reply(service, request(caller, case, message))
                .await
                .map(|r| r.into_inner())
        }
    })
    .await;
}

#[tokio::test]
async fn a_canonical_id_in_actor_type_is_authorized_like_a_body_namespace() {
    let service = auth_service().await;
    // A caller that passes finds no such actor (or, for a tell without a namespace, no route).
    let reached = [Code::NotFound, Code::Internal];
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let message = SendMessageRequest {
                actor_type: id_in("x", case.embedded()),
                http_method: "POST".to_string(),
                ..Default::default()
            };
            ActorServiceTrait::send_message(service, request(caller, case, message))
                .await
                .map(|r| r.into_inner())
        }
    })
    .await;
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let message = AskReplyRequest {
                actor_type: id_in("x", case.embedded()),
                ..Default::default()
            };
            ActorServiceTrait::ask_reply(service, request(caller, case, message))
                .await
                .map(|r| r.into_inner())
        }
    })
    .await;
}

#[tokio::test]
async fn delete_actor_authorizes_the_body_namespace_and_the_embedded_id() {
    let service = auth_service().await;
    // A caller that passes reaches the factory, which has no actor of that id to stop.
    let reached = [Code::NotFound];
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let message = DeleteActorRequest {
                actor_id: id_in("gone", OWN),
                namespace: case.body().to_string(),
                ..Default::default()
            };
            ActorServiceTrait::delete_actor(service, request(caller, case, message)).await
        }
    })
    .await;
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let message = DeleteActorRequest {
                actor_id: id_in("gone", case.embedded()),
                ..Default::default()
            };
            ActorServiceTrait::delete_actor(service, request(caller, case, message)).await
        }
    })
    .await;
}

#[tokio::test]
async fn a_refused_delete_leaves_the_actor_and_answers_alike_for_a_missing_one() {
    let service = auth_service().await;
    let (live, _receiver) = register_live_actor(&service, "live", OTHER).await;
    let restricted = &CALLERS[0];
    let delete = |actor_id: String| {
        let message = DeleteActorRequest {
            actor_id,
            ..Default::default()
        };
        ActorServiceTrait::delete_actor(&service, request(restricted, Case::Own, message))
    };

    let existing = delete(live.to_string()).await.unwrap_err();
    let missing = delete(id_in("missing", OTHER)).await.unwrap_err();

    assert_eq!(existing.code(), Code::PermissionDenied);
    assert_eq!(
        (existing.code(), existing.message()),
        (missing.code(), missing.message())
    );
    assert_eq!(existing.message(), denied_message());
    assert!(
        service
            .get_actor_registry()
            .await
            .is_actor_registered(&scope(OTHER), &live)
            .await
    );
}

#[tokio::test]
async fn spawn_actor_authorizes_the_body_namespace_and_the_embedded_id() {
    let service = auth_service().await;
    // A caller that passes reaches the factory (FAILED_PRECONDITION: no behavior is registered here) or,
    // naming no namespace at all, fails to build an actor id (InvalidArgument).
    let reached = [
        Code::Internal,
        Code::InvalidArgument,
        Code::FailedPrecondition,
    ];
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let message = SpawnActorRequest {
                spec: Some(spawn_spec("w1")),
                namespace: case.body().to_string(),
                ..Default::default()
            };
            ActorServiceTrait::spawn_actor(service, request(caller, case, message))
                .await
                .map(|r| r.into_inner())
        }
    })
    .await;
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let message = SpawnActorRequest {
                spec: Some(spawn_spec(&id_in("w2", case.embedded()))),
                ..Default::default()
            };
            ActorServiceTrait::spawn_actor(service, request(caller, case, message))
                .await
                .map(|r| r.into_inner())
        }
    })
    .await;
}

/// A factory that counts the spawns it is asked for and fails them, so a test can tell a call that
/// reached the factory from one that was refused before it.
#[derive(Default)]
struct RecordingFactory {
    spawns: std::sync::atomic::AtomicUsize,
    /// When set, a spawn fails with this registry refusal (e.g. the tenant's actor cap).
    refusal: Option<&'static str>,
}

impl RecordingFactory {
    fn spawns(&self) -> usize {
        self.spawns.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl plexspaces_actor::ActorFactory for RecordingFactory {
    async fn activate_virtual_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Err("recording factory".into())
    }

    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_actor::ActorSpawnSpec,
        _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn MessageSender>, plexspaces_service_traits::ActorFactoryError> {
        self.spawns
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.refusal {
            Some(text) => Err(plexspaces_actor::ActorFactoryError::LimitReached(text)),
            None => Err("recording factory".into()),
        }
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Err("recording factory".into())
    }
}

async fn service_with_recording_factory() -> (ActorServiceImpl, Arc<RecordingFactory>) {
    let service = auth_service().await;
    let factory = Arc::new(RecordingFactory::default());
    service
        .service_locator
        .register_actor_factory(factory.clone())
        .await;
    (service, factory)
}

fn spawn_in(namespace: &str, name: &str) -> SpawnActorRequest {
    SpawnActorRequest {
        spec: Some(spawn_spec(name)),
        namespace: namespace.to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_refused_spawn_never_reaches_the_factory_and_a_permitted_one_reaches_it_once() {
    let (service, factory) = service_with_recording_factory().await;
    let restricted = &CALLERS[0];

    let denied = ActorServiceTrait::spawn_actor(
        &service,
        request(restricted, Case::Own, spawn_in(OTHER, "w1")),
    )
    .await
    .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    let embedded = SpawnActorRequest {
        spec: Some(spawn_spec(&id_in("w2", OTHER))),
        ..Default::default()
    };
    let denied = ActorServiceTrait::spawn_actor(&service, request(restricted, Case::Own, embedded))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    // The permitted first request of a refused batch is not spawned either.
    let batch = SpawnActorsRequest {
        requests: vec![spawn_in(OWN, "w3"), spawn_in(OTHER, "w4")],
        ..Default::default()
    };
    let denied = ActorServiceTrait::spawn_actors(&service, request(restricted, Case::Own, batch))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    assert_eq!(factory.spawns(), 0);

    // The factory fails the permitted spawn, which proves the call got that far.
    let reached = ActorServiceTrait::spawn_actor(
        &service,
        request(restricted, Case::Own, spawn_in(OWN, "w5")),
    )
    .await
    .unwrap_err();
    assert_eq!(reached.code(), Code::Internal);
    assert_eq!(factory.spawns(), 1);
    let registry = service.get_actor_registry().await;
    assert!(registry
        .discover_actors_by_type(&scope(OTHER), "worker")
        .await
        .is_empty());
}

#[tokio::test]
async fn a_batch_of_embedded_ids_is_authorized_for_a_wildcard_holder_in_any_namespace() {
    let (service, _factory) = service_with_recording_factory().await;
    let wildcard = &CALLERS[1];
    let batch = SpawnActorsRequest {
        requests: vec![
            SpawnActorRequest {
                spec: Some(spawn_spec(&id_in("w1", OWN))),
                ..Default::default()
            },
            SpawnActorRequest {
                spec: Some(spawn_spec(&id_in("w2", OTHER))),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    // Authorization passes for both namespaces; each result reports its own spawn outcome.
    let response = ActorServiceTrait::spawn_actors(&service, request(wildcard, Case::Own, batch))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.results.len(), 2);
}

#[tokio::test]
async fn an_embedded_id_that_does_not_parse_is_invalid_not_bare() {
    let (service, factory) = service_with_recording_factory().await;
    for malformed in ["w1@node1", "w1//worker::", "worker::ns-b"] {
        let message = SpawnActorRequest {
            spec: Some(spawn_spec(malformed)),
            ..Default::default()
        };
        let status =
            ActorServiceTrait::spawn_actor(&service, request(&CALLERS[0], Case::Own, message))
                .await
                .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{malformed}");
    }
    assert_eq!(factory.spawns(), 0);
}

#[tokio::test]
async fn spawn_actors_authorizes_every_request_before_it_spawns_any() {
    let service = auth_service().await;
    for_every_caller_and_case(&[Code::Ok], |caller, case| {
        let service = &service;
        async move {
            let batch = SpawnActorsRequest {
                requests: vec![SpawnActorRequest {
                    spec: Some(spawn_spec("w1")),
                    namespace: case.body().to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            ActorServiceTrait::spawn_actors(service, request(caller, case, batch))
                .await
                .map(|r| r.into_inner())
        }
    })
    .await;

    // One refused request refuses the whole batch: no result is produced for the first one.
    let restricted = &CALLERS[0];
    let batch = SpawnActorsRequest {
        requests: vec![
            SpawnActorRequest {
                spec: Some(spawn_spec("w1")),
                namespace: OWN.to_string(),
                ..Default::default()
            },
            SpawnActorRequest {
                spec: Some(spawn_spec(&id_in("w2", OTHER))),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let denied = ActorServiceTrait::spawn_actors(&service, request(restricted, Case::Own, batch))
        .await
        .unwrap_err();
    assert_eq!(
        (denied.code(), denied.message()),
        (Code::PermissionDenied, denied_message().as_str())
    );
}

/// Sends `batch` through the gRPC entry and the in-process trait; each answers the number of
/// results or the refusal code.
async fn spawn_through_both_entries(
    service: &ActorServiceImpl,
    batch: SpawnActorsRequest,
) -> [Result<usize, Code>; 2] {
    let grpc =
        ActorServiceTrait::spawn_actors(service, request(&CALLERS[0], Case::Own, batch.clone()))
            .await
            .map(|response| response.into_inner().results.len())
            .map_err(|status| status.code());
    let in_process =
        plexspaces_actor::actor_context::ActorService::spawn_actors(service, &scope(OWN), batch)
            .await
            .map(|response| response.results.len())
            .map_err(|error| {
                error
                    .downcast_ref::<tonic::Status>()
                    .expect("a status")
                    .code()
            });
    [grpc, in_process]
}

fn instances_of(count: u32) -> SpawnActorsRequest {
    SpawnActorsRequest {
        requests: vec![SpawnActorRequest {
            spec: Some(spawn_spec("w")),
            namespace: OWN.to_string(),
            instances_count: count,
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn spawn_actors_bounds_the_instances_of_a_request_through_both_entries() {
    let (service, factory) = service_with_recording_factory().await;
    // Zero means one; each answer is one result per instance (the factory fails each spawn).
    for (asked, spawned) in [
        (0, 1),
        (1, 1),
        (MAX_SPAWN_INSTANCES, MAX_SPAWN_INSTANCES as usize),
    ] {
        let before = factory.spawns();
        let answers = spawn_through_both_entries(&service, instances_of(asked)).await;
        assert_eq!(
            answers,
            [Ok(spawned), Ok(spawned)],
            "instances_count {asked}"
        );
        assert_eq!(factory.spawns() - before, 2 * spawned);
    }
    let before = factory.spawns();
    let answers = spawn_through_both_entries(&service, instances_of(MAX_SPAWN_INSTANCES + 1)).await;
    assert_eq!(
        answers,
        [Err(Code::InvalidArgument), Err(Code::InvalidArgument)]
    );
    assert_eq!(factory.spawns(), before, "a refused batch spawns nothing");
}

#[tokio::test]
async fn spawn_actors_bounds_the_requests_of_a_call_through_both_entries() {
    let service = auth_service().await;
    let batch = |count: usize| SpawnActorsRequest {
        requests: vec![SpawnActorRequest::default(); count],
        ..Default::default()
    };
    // A request without a spec fails on its own, so the batch size is all that differs.
    for count in [0, 1, MAX_SPAWN_REQUESTS] {
        let answers = spawn_through_both_entries(&service, batch(count)).await;
        assert_eq!(answers, [Ok(count), Ok(count)], "{count} requests");
    }
    let answers = spawn_through_both_entries(&service, batch(MAX_SPAWN_REQUESTS + 1)).await;
    assert_eq!(
        answers,
        [Err(Code::InvalidArgument), Err(Code::InvalidArgument)]
    );
}

#[tokio::test]
async fn get_actor_states_authorizes_every_id() {
    let service = auth_service().await;
    for_every_caller_and_case(&[Code::Ok], |caller, case| {
        let service = &service;
        async move {
            let message = GetActorStatesRequest {
                actor_ids: vec![id_in("a", case.embedded())],
                ..Default::default()
            };
            ActorServiceTrait::get_actor_states(service, request(caller, case, message))
                .await
                .map(|r| r.into_inner())
        }
    })
    .await;

    // One id of another namespace refuses the batch, and the others are not answered.
    let message = GetActorStatesRequest {
        actor_ids: vec![id_in("a", OWN), id_in("b", OTHER)],
        ..Default::default()
    };
    let denied =
        ActorServiceTrait::get_actor_states(&service, request(&CALLERS[0], Case::Own, message))
            .await
            .unwrap_err();
    assert_eq!(
        (denied.code(), denied.message()),
        (Code::PermissionDenied, denied_message().as_str())
    );
}

/// The link and monitor RPCs with their operands: `a` in the caller's namespace, `b` in the
/// namespace the case names. A caller that passes may still meet the registry's own operand
/// scope rule (`PermissionDenied` with another message, or `NotFound` for an actor that is not
/// running), so those codes are accepted for it; the fixed denial is not.
const OPERAND_REACHED: [Code; 3] = [Code::Ok, Code::PermissionDenied, Code::NotFound];

fn operands(case: Case) -> (String, String) {
    (id_in("a", OWN), id_in("b", case.embedded()))
}

#[tokio::test]
async fn link_and_unlink_operands_are_authorized_before_the_registry_sees_them() {
    let service = auth_service().await;
    let reached = OPERAND_REACHED;
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let (a, b) = operands(case);
            let message = LinkActorRequest {
                actor_id: a,
                linked_actor_id: b,
                ..Default::default()
            };
            ActorServiceTrait::link_actor(service, request(caller, case, message)).await
        }
    })
    .await;
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let (a, b) = operands(case);
            let message = UnlinkActorRequest {
                actor_id: a,
                linked_actor_id: b,
                ..Default::default()
            };
            ActorServiceTrait::unlink_actor(service, request(caller, case, message)).await
        }
    })
    .await;
}

#[tokio::test]
async fn monitor_and_demonitor_operands_are_authorized_before_the_registry_sees_them() {
    let service = auth_service().await;
    let reached = OPERAND_REACHED;
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let (a, b) = operands(case);
            let message = MonitorActorRequest {
                actor_id: a,
                supervisor_id: b,
                ..Default::default()
            };
            ActorServiceTrait::monitor_actor(service, request(caller, case, message)).await
        }
    })
    .await;
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let (a, b) = operands(case);
            let message = DemonitorActorRequest {
                actor_id: a,
                supervisor_id: b,
                monitor_ref: "ref".to_string(),
                ..Default::default()
            };
            ActorServiceTrait::demonitor_actor(service, request(caller, case, message)).await
        }
    })
    .await;
}

#[tokio::test]
async fn a_down_notification_authorizes_both_operands() {
    let service = auth_service().await;
    // A normal exit does not propagate, so a caller that passes gets an empty answer.
    for_every_caller_and_case(&[Code::Ok], |caller, case| {
        let service = &service;
        async move {
            let (a, b) = operands(case);
            let message = ActorDownNotification {
                supervisor_id: a,
                actor_id: b,
                is_link_signal: true,
                reason: "normal".to_string(),
                ..Default::default()
            };
            ActorServiceTrait::notify_actor_down(service, request(caller, case, message)).await
        }
    })
    .await;
}

#[tokio::test]
async fn an_exit_signal_is_accepted_only_for_actors_that_are_linked() {
    let service = auth_service().await;
    let (linked_to, _receiver) = register_live_actor(&service, "a", OWN).await;
    let (terminated, _terminated_receiver) = register_live_actor(&service, "b", OWN).await;
    let restricted = &CALLERS[0];
    let notification = || ActorDownNotification {
        supervisor_id: linked_to.to_string(),
        actor_id: terminated.to_string(),
        is_link_signal: true,
        reason: "boom".to_string(),
        ..Default::default()
    };

    let forged = ActorServiceTrait::notify_actor_down(
        &service,
        request(restricted, Case::Own, notification()),
    )
    .await
    .unwrap_err();
    assert_eq!(forged.code(), Code::FailedPrecondition, "{forged:?}");

    let registry = service.get_actor_registry().await;
    registry
        .local_link(&scope(OWN), &linked_to, &terminated)
        .await
        .unwrap();
    ActorServiceTrait::notify_actor_down(&service, request(restricted, Case::Own, notification()))
        .await
        .expect("the actors are linked");
}

#[tokio::test]
async fn a_down_signal_is_accepted_only_once_for_a_monitor_this_node_issued() {
    let service = auth_service().await;
    let (watcher, mut receiver) = register_live_actor(&service, "watcher", OWN).await;
    let target = test_actor_id("remote-target", "worker", OWN, "node2");
    let restricted = &CALLERS[0];
    let notification = |monitor_ref: &str| ActorDownNotification {
        supervisor_id: watcher.to_string(),
        actor_id: target.to_string(),
        monitor_ref: monitor_ref.to_string(),
        reason: "boom".to_string(),
        ..Default::default()
    };

    let forged = ActorServiceTrait::notify_actor_down(
        &service,
        request(restricted, Case::Own, notification("ref")),
    )
    .await
    .unwrap_err();
    assert_eq!(forged.code(), Code::FailedPrecondition, "{forged:?}");

    let registry = service.get_actor_registry().await;
    let monitor = registry.actor_monitor();
    monitor
        .begin_outgoing_monitor(&scope(OWN), &watcher, &target)
        .unwrap();
    monitor.finish_outgoing_monitor(&scope(OWN), &watcher, &target, Some("ref"));
    let wrong_ref = ActorServiceTrait::notify_actor_down(
        &service,
        request(restricted, Case::Own, notification("other")),
    )
    .await
    .unwrap_err();
    assert_eq!(wrong_ref.code(), Code::FailedPrecondition, "{wrong_ref:?}");

    ActorServiceTrait::notify_actor_down(
        &service,
        request(restricted, Case::Own, notification("ref")),
    )
    .await
    .expect("the monitor was issued by this node");
    let down = receiver
        .dequeue()
        .await
        .expect("the DOWN reaches the watcher");
    assert_eq!(down.message_type, "__DOWN__");
    let replay = ActorServiceTrait::notify_actor_down(
        &service,
        request(restricted, Case::Own, notification("ref")),
    )
    .await
    .unwrap_err();
    assert_eq!(replay.code(), Code::FailedPrecondition, "{replay:?}");
}

/// Operand `a` (the actor or supervisor the caller acts on) is authorized like `b`: a restricted
/// caller naming an actor of another namespace there is refused before the registry sees it.
#[tokio::test]
async fn a_foreign_first_operand_is_refused_for_every_link_and_monitor_rpc() {
    let service = auth_service().await;
    let restricted = &CALLERS[0];
    let (foreign, own) = (id_in("a", OTHER), id_in("b", OWN));
    let denial = denied_message();
    let statuses = [
        ActorServiceTrait::link_actor(
            &service,
            request(
                restricted,
                Case::Own,
                LinkActorRequest {
                    actor_id: foreign.clone(),
                    linked_actor_id: own.clone(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap_err(),
        ActorServiceTrait::monitor_actor(
            &service,
            request(
                restricted,
                Case::Own,
                MonitorActorRequest {
                    actor_id: foreign.clone(),
                    supervisor_id: own.clone(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap_err(),
        ActorServiceTrait::notify_actor_down(
            &service,
            request(
                restricted,
                Case::Own,
                ActorDownNotification {
                    supervisor_id: foreign.clone(),
                    actor_id: own.clone(),
                    reason: "normal".to_string(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap_err(),
    ];
    for status in statuses {
        assert_eq!(
            (status.code(), status.message()),
            (Code::PermissionDenied, denial.as_str())
        );
    }
}

#[tokio::test]
async fn a_refused_link_or_monitor_changes_nothing() {
    let service = auth_service().await;
    let (b1, _r1) = register_live_actor(&service, "b1", OTHER).await;
    let (b2, _r2) = register_live_actor(&service, "b2", OTHER).await;
    let restricted = &CALLERS[0];

    let link = LinkActorRequest {
        actor_id: b1.to_string(),
        linked_actor_id: b2.to_string(),
        ..Default::default()
    };
    let monitor = MonitorActorRequest {
        actor_id: b1.to_string(),
        supervisor_id: b2.to_string(),
        ..Default::default()
    };
    let linked = ActorServiceTrait::link_actor(&service, request(restricted, Case::Own, link))
        .await
        .unwrap_err();
    let monitored =
        ActorServiceTrait::monitor_actor(&service, request(restricted, Case::Own, monitor))
            .await
            .unwrap_err();

    for status in [linked, monitored] {
        assert_eq!(
            (status.code(), status.message()),
            (Code::PermissionDenied, denied_message().as_str())
        );
    }
    let registry = service.get_actor_registry().await;
    assert!(registry.get_links(&scope(OTHER), &b1).await.is_empty());
    assert!(registry
        .actor_monitor()
        .get_monitors(&scope(OTHER), &b1)
        .await
        .is_empty());
}

#[tokio::test]
async fn a_peer_link_records_only_the_local_half_and_never_forwards() {
    let service = auth_service().await;
    let (local, _receiver) = register_live_actor(&service, "a", OWN).await;
    let remote = test_actor_id("r", "worker", OWN, "node2");
    let restricted = &CALLERS[0];
    let registry = service.get_actor_registry().await;

    // A user-facing link forwards the peer's half, and this service has no transport.
    let forwarded = ActorServiceTrait::link_actor(
        &service,
        request(
            restricted,
            Case::Own,
            LinkActorRequest {
                actor_id: local.to_string(),
                linked_actor_id: remote.to_string(),
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(forwarded.code(), Code::Internal, "{forwarded:?}");
    assert!(
        registry.get_links(&scope(OWN), &local).await.is_empty(),
        "the refused call left no half"
    );

    let peer_link = LinkActorRequest {
        actor_id: local.to_string(),
        linked_actor_id: remote.to_string(),
        ..Default::default()
    };
    ActorServiceTrait::peer_link_actor(&service, request(restricted, Case::Own, peer_link))
        .await
        .expect("a peer's half needs no return call");
    assert_eq!(
        registry.get_links(&scope(OWN), &local).await,
        [remote.clone()]
    );

    let peer_unlink = UnlinkActorRequest {
        actor_id: local.to_string(),
        linked_actor_id: remote.to_string(),
        ..Default::default()
    };
    ActorServiceTrait::peer_unlink_actor(&service, request(restricted, Case::Own, peer_unlink))
        .await
        .expect("a peer's half needs no return call");
    assert!(registry.get_links(&scope(OWN), &local).await.is_empty());
}

#[tokio::test]
async fn the_peer_rpc_widens_nothing_for_a_restricted_caller() {
    let service = auth_service().await;
    let (own, _own_receiver) = register_live_actor(&service, "own", OWN).await;
    let (foreign, _foreign_receiver) = register_live_actor(&service, "foreign", OTHER).await;
    let remote_own = test_actor_id("r", "worker", OWN, "node2");
    let remote_foreign = test_actor_id("r", "worker", OTHER, "node2");
    let restricted = &CALLERS[0];
    let registry = service.get_actor_registry().await;
    let link = |a: &ActorId, b: &ActorId| LinkActorRequest {
        actor_id: a.to_string(),
        linked_actor_id: b.to_string(),
        ..Default::default()
    };

    // A caller refused by the user-facing link is refused by the peer link, with the same message.
    for (a, b) in [
        (&foreign, &remote_own),
        (&own, &remote_foreign),
        (&foreign, &remote_foreign),
        (&own, &foreign),
    ] {
        let plain =
            ActorServiceTrait::link_actor(&service, request(restricted, Case::Own, link(a, b)))
                .await
                .unwrap_err();
        let peer = ActorServiceTrait::peer_link_actor(
            &service,
            request(restricted, Case::Own, link(a, b)),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (plain.code(), plain.message()),
            (peer.code(), peer.message()),
            "{a} {b}"
        );
    }
    // The actor a peer names must live on this node: the peer link never turns into a relay.
    let relay = ActorServiceTrait::peer_link_actor(
        &service,
        request(restricted, Case::Own, link(&remote_own, &own)),
    )
    .await
    .unwrap_err();
    assert_eq!(relay.code(), Code::PermissionDenied, "{relay:?}");

    assert!(registry.get_links(&scope(OWN), &own).await.is_empty());
    assert!(registry.get_links(&scope(OTHER), &foreign).await.is_empty());
}

#[tokio::test]
async fn in_process_contexts_are_authorized_like_requests() {
    let service = auth_service().await;
    let spec = plexspaces_actor::ActorSpawnSpec {
        namespace: OTHER.to_string(),
        ..spawn_spec("w1")
    };
    let restricted = authenticated_caller(OWN, &[OWN]);

    // A restricted in-process caller gets the same denial the RPC gives, as a boxed `Status`.
    let error = service
        .spawn_actor_local_from_spec(&restricted, &spec)
        .await
        .map(|_| ())
        .unwrap_err();
    let status = error
        .downcast_ref::<tonic::Status>()
        .expect("a denial is a Status");
    assert_eq!(
        (status.code(), status.message()),
        (Code::PermissionDenied, denied_message().as_str())
    );

    // The system scope and an unauthenticated context are not restricted: they get past
    // authorization and fail later, in the factory, with an ordinary error.
    for ctx in [RequestContext::system_admin(), scope(OWN)] {
        let error = service
            .spawn_actor_local_from_spec(&ctx, &spec)
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(error.downcast_ref::<tonic::Status>().is_none(), "{error}");
    }

    // The trait method keeps the denial as a `Status` too (it does not stringify it).
    let error =
        plexspaces_actor::actor_context::ActorService::spawn_actor(&service, &restricted, &spec)
            .await
            .map(|_| ())
            .unwrap_err();
    let status = error
        .downcast_ref::<tonic::Status>()
        .expect("the trait keeps the Status");
    assert_eq!(status.code(), Code::PermissionDenied);
}

/// A restricted caller forging the sender of a message to a live actor of its own namespace
/// delivers nothing; the next message, with an honest sender, is the first the actor sees. The
/// stand-in for "the actor replies to the forged sender" is that the message never arrives.
async fn assert_forged_address_delivers_nothing(forged: SendMessageRequest) {
    let service = auth_service().await;
    let (live, mut receiver) = register_live_actor(&service, "live", OWN).await;
    let restricted = &CALLERS[0];
    let tell = |message_id: &str, sender_id: String, reply_to: String| SendMessageRequest {
        actor_type: live.to_string(),
        http_method: "POST".to_string(),
        message_id: message_id.to_string(),
        sender_id,
        reply_to,
        ..Default::default()
    };
    let forged = SendMessageRequest {
        message_id: "forged".to_string(),
        actor_type: live.to_string(),
        ..forged
    };

    let denied = ActorServiceTrait::send_message(&service, request(restricted, Case::Own, forged))
        .await
        .unwrap_err();
    assert_eq!(
        (denied.code(), denied.message()),
        (Code::PermissionDenied, denied_message().as_str())
    );

    let honest = tell("honest", id_in("sender", OWN), id_in("sender", OWN));
    ActorServiceTrait::send_message(&service, request(restricted, Case::Own, honest))
        .await
        .unwrap();
    let first = receiver
        .dequeue()
        .await
        .expect("the honest message arrives");
    // The pipeline prefixes the id it was given with `req-`.
    assert_eq!(
        first.id, "req-honest",
        "the forged message must not have been delivered first"
    );
}

#[tokio::test]
async fn a_forged_sender_id_of_another_namespace_delivers_nothing() {
    assert_forged_address_delivers_nothing(SendMessageRequest {
        sender_id: id_in("victim", OTHER),
        correlation_id: "c1".to_string(),
        ..Default::default()
    })
    .await;
}

#[tokio::test]
async fn a_forged_reply_to_of_another_namespace_delivers_nothing() {
    assert_forged_address_delivers_nothing(SendMessageRequest {
        reply_to: id_in("victim", OTHER),
        correlation_id: "c1".to_string(),
        ..Default::default()
    })
    .await;
}

#[tokio::test]
async fn an_ask_with_a_forged_sender_is_refused_and_a_malformed_one_is_invalid() {
    let service = auth_service().await;
    let (live, _receiver) = register_live_actor(&service, "live", OWN).await;
    let restricted = &CALLERS[0];
    let ask = |sender_id: String| AskReplyRequest {
        actor_type: live.to_string(),
        sender_id,
        ..Default::default()
    };

    let forged = ActorServiceTrait::ask_reply(
        &service,
        request(restricted, Case::Own, ask(id_in("victim", OTHER))),
    )
    .await
    .unwrap_err();
    assert_eq!(forged.code(), Code::PermissionDenied);
    let malformed = ActorServiceTrait::ask_reply(
        &service,
        request(restricted, Case::Own, ask("victim//x@n".into())),
    )
    .await
    .unwrap_err();
    assert_eq!(malformed.code(), Code::InvalidArgument);
}

/// One representative shard-group RPC per policy shape (create, list, send to a shard): the scope
/// is the context's own namespace, so a restricted token without `x-namespace` is refused and the
/// same token with it is not.
#[tokio::test]
async fn shard_group_rpcs_refuse_a_restricted_token_without_a_namespace() {
    use plexspaces_proto::actor::v1::{
        CreateShardGroupRequest, ListShardGroupsRequest, SendToShardRequest,
    };
    let service = auth_service().await;
    let restricted = &CALLERS[0];
    let permitted = [
        Code::Ok,
        Code::InvalidArgument,
        Code::NotFound,
        Code::FailedPrecondition,
        Code::Internal,
    ];

    for case in [Case::Own, Case::Empty] {
        let denied = restricted.is_denied(case);
        let created = ActorServiceTrait::create_shard_group(
            &service,
            request(restricted, case, CreateShardGroupRequest::default()),
        )
        .await;
        let listed = ActorServiceTrait::list_shard_groups(
            &service,
            request(restricted, case, ListShardGroupsRequest::default()),
        )
        .await;
        let sent = ActorServiceTrait::send_to_shard(
            &service,
            request(restricted, case, SendToShardRequest::default()),
        )
        .await;
        assert_outcome(
            &format!("create / {case:?}"),
            created.map(|r| r.into_inner()),
            denied,
            &permitted,
        );
        assert_outcome(
            &format!("list / {case:?}"),
            listed.map(|r| r.into_inner()),
            denied,
            &permitted,
        );
        assert_outcome(
            &format!("send / {case:?}"),
            sent.map(|r| r.into_inner()),
            denied,
            &permitted,
        );
    }
}

/// A peer that answers an ask with a refusal whose text names an internal node.
struct RefusingPeer;

#[async_trait::async_trait]
impl plexspaces_service_traits::ActorTransportClient for RefusingPeer {
    async fn send_message(
        &self,
        _: &str,
        _: tonic::Request<SendMessageRequest>,
    ) -> Result<tonic::Response<plexspaces_proto::actor::v1::SendMessageResponse>, tonic::Status>
    {
        Err(tonic::Status::unavailable("not used"))
    }

    async fn ask_reply(
        &self,
        _: &str,
        _: tonic::Request<AskReplyRequest>,
    ) -> Result<tonic::Response<plexspaces_proto::actor::v1::AskReplyResponse>, tonic::Status> {
        Ok(tonic::Response::new(
            plexspaces_proto::actor::v1::AskReplyResponse {
                success: false,
                error_message: "refused by internal-node-7".to_string(),
                ..Default::default()
            },
        ))
    }
}

#[tokio::test]
async fn a_remote_ask_the_peer_refused_gives_every_caller_the_fixed_text_only() {
    use crate::actor_service::routing::{remote_ask, RemoteTarget};
    let target_id = test_actor_id("victim", "worker", OWN, "node2");
    let ask = |ctx: RequestContext| {
        let target_id = target_id.clone();
        async move {
            let target = RemoteTarget {
                ctx: &ctx,
                node_id: "node2",
                target_id: &target_id,
            };
            remote_ask(&RefusingPeer, &target, Default::default(), None)
                .await
                .unwrap_err()
        }
    };

    let restricted = ask(RequestContext::deployed_code(
        TENANT.to_string(),
        OWN.to_string(),
        &[],
    ))
    .await;
    let operator = ask(scope(OWN)).await;
    for status in [restricted, operator] {
        assert!(
            !status.message().contains("internal-node-7"),
            "{}",
            status.message()
        );
        assert!(
            status.message().ends_with("remote node is unavailable"),
            "{}",
            status.message()
        );
    }
}

/// A peer that answers every tell with the given gRPC code.
struct AnsweringPeer(tonic::Code);

#[async_trait::async_trait]
impl plexspaces_service_traits::ActorTransportClient for AnsweringPeer {
    async fn send_message(
        &self,
        _: &str,
        _: tonic::Request<SendMessageRequest>,
    ) -> Result<tonic::Response<plexspaces_proto::actor::v1::SendMessageResponse>, tonic::Status>
    {
        Err(tonic::Status::new(
            self.0,
            "peer detail that must not travel",
        ))
    }

    async fn ask_reply(
        &self,
        _: &str,
        _: tonic::Request<AskReplyRequest>,
    ) -> Result<tonic::Response<plexspaces_proto::actor::v1::AskReplyResponse>, tonic::Status> {
        Err(tonic::Status::new(
            self.0,
            "peer detail that must not travel",
        ))
    }
}

#[tokio::test]
async fn a_failed_remote_hop_is_internal_for_public_callers_and_typed_for_in_process_senders() {
    use crate::actor_service::routing::{peer_code, remote_send, RemoteTarget};
    let target_id = test_actor_id("gone", "worker", OWN, "node2");
    let ctx = scope(OWN);
    let target = RemoteTarget {
        ctx: &ctx,
        node_id: "node2",
        target_id: &target_id,
    };

    for code in [
        tonic::Code::NotFound,
        tonic::Code::Unavailable,
        tonic::Code::Aborted,
    ] {
        let status = remote_send(&AnsweringPeer(code), &target, Default::default())
            .await
            .unwrap_err();

        assert_eq!(status.code(), Code::Internal, "public callers see INTERNAL");
        assert!(
            !status.message().contains("peer detail"),
            "{}",
            status.message()
        );
        assert_eq!(
            peer_code(&status),
            Some(code),
            "in-process senders get the peer's kind"
        );
    }
    assert_eq!(peer_code(&tonic::Status::internal("local failure")), None);
}

#[tokio::test]
async fn a_registry_cap_refusal_from_the_factory_maps_to_resource_exhausted_for_a_restricted_caller(
) {
    let service = auth_service().await;
    let factory = Arc::new(RecordingFactory {
        refusal: Some("the actor limit of the tenant is reached"),
        ..Default::default()
    });
    service
        .service_locator
        .register_actor_factory(factory.clone())
        .await;

    let refused = ActorServiceTrait::spawn_actor(
        &service,
        request(&CALLERS[0], Case::Own, spawn_in(OWN, "w1")),
    )
    .await
    .unwrap_err();

    assert_eq!(refused.code(), Code::ResourceExhausted);
    assert_eq!(
        refused.message(),
        "the actor limit of the tenant is reached"
    );
    assert_eq!(factory.spawns(), 1);
}
