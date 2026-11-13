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
use plexspaces_actor::namespace_test_callers::{
    assert_outcome, denied_message, request, Case, Caller, CALLERS, OTHER, OWN, TENANT,
};
use plexspaces_proto::actor::v1::{
    ActorDownNotification, AskReplyRequest, DeleteActorRequest, DemonitorActorRequest, LinkActorRequest,
    MonitorActorRequest, SpawnActorRequest, SpawnActorsRequest, UnlinkActorRequest,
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
            assert_outcome(&label, call(caller, case).await, caller.is_denied(case), reached);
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
    // A caller that passes reaches the factory, which cannot stop an actor that is not running.
    let reached = [Code::Internal];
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
    assert_eq!((existing.code(), existing.message()), (missing.code(), missing.message()));
    assert_eq!(existing.message(), denied_message());
    assert!(service.get_actor_registry().await.is_actor_registered(&scope(OTHER), &live).await);
}

#[tokio::test]
async fn spawn_actor_authorizes_the_body_namespace_and_the_embedded_id() {
    let service = auth_service().await;
    // A caller that passes reaches the factory (Internal: no behavior is registered here) or,
    // naming no namespace at all, fails to build an actor id (InvalidArgument).
    let reached = [Code::Internal, Code::InvalidArgument];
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
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("recording factory".into())
    }

    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_actor::ActorSpawnSpec,
        _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn MessageSender>, Box<dyn std::error::Error + Send + Sync>> {
        self.spawns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err("recording factory".into())
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("recording factory".into())
    }
}

async fn service_with_recording_factory() -> (ActorServiceImpl, Arc<RecordingFactory>) {
    let service = auth_service().await;
    let factory = Arc::new(RecordingFactory::default());
    service.service_locator.register_actor_factory(factory.clone()).await;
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

    let denied = ActorServiceTrait::spawn_actor(&service, request(restricted, Case::Own, spawn_in(OTHER, "w1")))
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
    let reached = ActorServiceTrait::spawn_actor(&service, request(restricted, Case::Own, spawn_in(OWN, "w5")))
        .await
        .unwrap_err();
    assert_eq!(reached.code(), Code::Internal);
    assert_eq!(factory.spawns(), 1);
    let registry = service.get_actor_registry().await;
    assert!(registry.discover_actors_by_type(&scope(OTHER), "worker").await.is_empty());
}

#[tokio::test]
async fn a_batch_of_embedded_ids_is_authorized_for_a_wildcard_holder_in_any_namespace() {
    let (service, _factory) = service_with_recording_factory().await;
    let wildcard = &CALLERS[1];
    let batch = SpawnActorsRequest {
        requests: vec![
            SpawnActorRequest { spec: Some(spawn_spec(&id_in("w1", OWN))), ..Default::default() },
            SpawnActorRequest { spec: Some(spawn_spec(&id_in("w2", OTHER))), ..Default::default() },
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
        let message = SpawnActorRequest { spec: Some(spawn_spec(malformed)), ..Default::default() };
        let status = ActorServiceTrait::spawn_actor(&service, request(&CALLERS[0], Case::Own, message))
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
    assert_eq!((denied.code(), denied.message()), (Code::PermissionDenied, denied_message().as_str()));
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
    let denied = ActorServiceTrait::get_actor_states(&service, request(&CALLERS[0], Case::Own, message))
        .await
        .unwrap_err();
    assert_eq!((denied.code(), denied.message()), (Code::PermissionDenied, denied_message().as_str()));
}

/// The link and monitor RPCs with their operands: `a` in the caller's namespace, `b` in the
/// namespace the case names. A caller that passes may still meet the registry's own operand
/// scope rule (`PermissionDenied` with another message, or `NotFound` for an actor that is not
/// running), so those codes are accepted for it; the fixed denial is not.
const OPERAND_REACHED: [Code; 3] = [Code::Ok, Code::PermissionDenied, Code::Internal];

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
            let message = LinkActorRequest { actor_id: a, linked_actor_id: b, ..Default::default() };
            ActorServiceTrait::link_actor(service, request(caller, case, message)).await
        }
    })
    .await;
    for_every_caller_and_case(&reached, |caller, case| {
        let service = &service;
        async move {
            let (a, b) = operands(case);
            let message = UnlinkActorRequest { actor_id: a, linked_actor_id: b, ..Default::default() };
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
            let message = MonitorActorRequest { actor_id: a, supervisor_id: b, ..Default::default() };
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
            request(restricted, Case::Own, LinkActorRequest {
                actor_id: foreign.clone(),
                linked_actor_id: own.clone(),
                ..Default::default()
            }),
        )
        .await
        .unwrap_err(),
        ActorServiceTrait::monitor_actor(
            &service,
            request(restricted, Case::Own, MonitorActorRequest {
                actor_id: foreign.clone(),
                supervisor_id: own.clone(),
                ..Default::default()
            }),
        )
        .await
        .unwrap_err(),
        ActorServiceTrait::notify_actor_down(
            &service,
            request(restricted, Case::Own, ActorDownNotification {
                supervisor_id: foreign.clone(),
                actor_id: own.clone(),
                reason: "normal".to_string(),
                ..Default::default()
            }),
        )
        .await
        .unwrap_err(),
    ];
    for status in statuses {
        assert_eq!((status.code(), status.message()), (Code::PermissionDenied, denial.as_str()));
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
    let monitored = ActorServiceTrait::monitor_actor(&service, request(restricted, Case::Own, monitor))
        .await
        .unwrap_err();

    for status in [linked, monitored] {
        assert_eq!((status.code(), status.message()), (Code::PermissionDenied, denied_message().as_str()));
    }
    let registry = service.get_actor_registry().await;
    assert!(registry.get_links(&scope(OTHER), &b1).await.is_empty());
    assert!(registry.actor_monitor().get_monitors(&scope(OTHER), &b1).await.is_empty());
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
    let status = error.downcast_ref::<tonic::Status>().expect("a denial is a Status");
    assert_eq!((status.code(), status.message()), (Code::PermissionDenied, denied_message().as_str()));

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
    let error = plexspaces_actor::actor_context::ActorService::spawn_actor(&service, &restricted, &spec)
        .await
        .map(|_| ())
        .unwrap_err();
    let status = error.downcast_ref::<tonic::Status>().expect("the trait keeps the Status");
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
    let forged = SendMessageRequest { message_id: "forged".to_string(), actor_type: live.to_string(), ..forged };

    let denied = ActorServiceTrait::send_message(&service, request(restricted, Case::Own, forged))
        .await
        .unwrap_err();
    assert_eq!((denied.code(), denied.message()), (Code::PermissionDenied, denied_message().as_str()));

    let honest = tell("honest", id_in("sender", OWN), id_in("sender", OWN));
    ActorServiceTrait::send_message(&service, request(restricted, Case::Own, honest)).await.unwrap();
    let first = receiver.dequeue().await.expect("the honest message arrives");
    // The pipeline prefixes the id it was given with `req-`.
    assert_eq!(first.id, "req-honest", "the forged message must not have been delivered first");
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

    let forged = ActorServiceTrait::ask_reply(&service, request(restricted, Case::Own, ask(id_in("victim", OTHER))))
        .await
        .unwrap_err();
    assert_eq!(forged.code(), Code::PermissionDenied);
    let malformed = ActorServiceTrait::ask_reply(&service, request(restricted, Case::Own, ask("victim//x@n".into())))
        .await
        .unwrap_err();
    assert_eq!(malformed.code(), Code::InvalidArgument);
}

/// One representative shard-group RPC per policy shape (create, list, send to a shard): the scope
/// is the context's own namespace, so a restricted token without `x-namespace` is refused and the
/// same token with it is not.
#[tokio::test]
async fn shard_group_rpcs_refuse_a_restricted_token_without_a_namespace() {
    use plexspaces_proto::actor::v1::{CreateShardGroupRequest, ListShardGroupsRequest, SendToShardRequest};
    let service = auth_service().await;
    let restricted = &CALLERS[0];
    let permitted = [Code::Ok, Code::InvalidArgument, Code::NotFound, Code::FailedPrecondition, Code::Internal];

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
        assert_outcome(&format!("create / {case:?}"), created.map(|r| r.into_inner()), denied, &permitted);
        assert_outcome(&format!("list / {case:?}"), listed.map(|r| r.into_inner()), denied, &permitted);
        assert_outcome(&format!("send / {case:?}"), sent.map(|r| r.into_inner()), denied, &permitted);
    }
}
