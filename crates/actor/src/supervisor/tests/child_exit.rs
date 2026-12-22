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

//! End-to-end tests of supervision: a child that dies on its own is detected by the registry's
//! termination watcher and handled by its supervisor according to the restart policy, and every
//! supervisor-initiated stop reaches the monitors of the child.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::supervision::v1::{SupervisorEvent, SupervisorEventType};
use tokio::sync::mpsc;

use super::common::{
    create_child_spec_sync, create_child_spec_with, create_child_spec_with_mail, test_actor_id,
    test_actor_id_string,
};
use crate::actor_registry::ActorRegistrationParams;
use crate::recording_sender::RecordingSender;
use crate::supervisor::{RestartPolicy, SupervisionStrategy, Supervisor};
use crate::ExitReason;
use crate::{
    Actor, ActorContext, ActorId, ActorRegistry, BehaviorError, BehaviorType, MessageSender,
    RequestContext, RequestContextExt,
};

/// Upper bound for waiting on a supervisor event; only reached when the supervisor is broken.
const EVENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Behavior that crashes its actor task on the first message.
struct PanicsOnMessage;

#[async_trait]
impl Actor for PanicsOnMessage {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        panic!("boom");
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("Panics".to_string())
    }
}

struct Fixture {
    registry: Arc<ActorRegistry>,
    supervisor: Supervisor,
    events: mpsc::Receiver<SupervisorEvent>,
    /// Tenant scope the test children register under (their actor context).
    scope: RequestContext,
}

async fn fixture(strategy: SupervisionStrategy) -> Fixture {
    fixture_with(strategy, crate::in_memory_object_registry().await)
}

fn fixture_with(
    strategy: SupervisionStrategy,
    objects: Arc<dyn crate::actor_context::ObjectRegistry>,
) -> Fixture {
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        objects,
        Arc::new(crate::NoMetricScopes),
    ));
    let (supervisor, events) = Supervisor::new(
        test_actor_id("supervisor"),
        strategy,
        Arc::clone(&registry),
        Arc::new(plexspaces_facet::FacetRegistry::new()),
    );
    let scope = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
    Fixture {
        registry,
        supervisor,
        events,
        scope,
    }
}

fn one_for_one(max_restarts: u32) -> SupervisionStrategy {
    SupervisionStrategy::OneForOne {
        max_restarts,
        within_seconds: 60,
    }
}

impl Fixture {
    /// Waits for the next supervisor event of `kind`, skipping others.
    async fn next_event(&mut self, kind: SupervisorEventType) -> SupervisorEvent {
        next_event_of(&mut self.events, kind).await
    }

    /// Like `next_event` without the upper bound: under a paused clock an idle runtime (the
    /// SQLite object registry is waiting on its I/O thread) auto-advances virtual time past any
    /// `timeout`, so the bound would fire spuriously. A broken supervisor shows as a hang.
    async fn next_event_unbounded(&mut self, kind: SupervisorEventType) -> SupervisorEvent {
        let wanted = kind as i32;
        loop {
            let event = self
                .events
                .recv()
                .await
                .expect("supervisor event channel open");
            if event.event_type == wanted {
                return event;
            }
        }
    }

    /// Ends the child's task the way a crash would (the loop task is cancelled).
    async fn kill(&self, id: &ActorId) {
        self.supervisor
            .children
            .read()
            .await
            .get(id)
            .and_then(|child| child.handle.as_ref())
            .expect("running child")
            .abort();
    }

    /// The sender currently registered for `id`.
    async fn registered(&self, id: &ActorId) -> Option<Arc<dyn MessageSender>> {
        self.registry.lookup_actor(&self.scope, id).await
    }

    /// Registers an actor that records its mail and monitors `target` from it.
    async fn monitor(&self, target: &ActorId) -> mpsc::UnboundedReceiver<Message> {
        let observer = observer_id();
        let (sender, deliveries) = RecordingSender::new(self.scope.tenant_id());
        self.registry
            .register_actor(
                &self.scope,
                ActorRegistrationParams {
                    actor_id: observer.clone(),
                    sender,
                    actor_type: "worker".to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
        self.registry
            .local_monitor(&self.scope, target, &observer, "monitor-1".to_string())
            .await
            .unwrap();
        deliveries
    }
}

/// The monitoring actor: on the registry's own node, so the DOWN is delivered locally.
fn observer_id() -> ActorId {
    ActorId::new("observer", "worker", "default", "test-node").expect("valid observer id")
}

fn same_instance(a: &Arc<dyn MessageSender>, b: &Arc<dyn MessageSender>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_permanent_child_that_dies_is_restarted_each_time() {
    let mut f = fixture(one_for_one(5)).await;
    let id = test_actor_id("worker");
    f.supervisor
        .add_child(create_child_spec_sync(
            "worker".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    let first = f.registered(&id).await.expect("registered");

    f.kill(&id).await;
    let restarted = f
        .next_event(SupervisorEventType::SupervisorEventChildRestarted)
        .await;
    assert_eq!(restarted.restart_count, 1);
    let second = f
        .registered(&id)
        .await
        .expect("the replacement is registered");
    assert!(
        !same_instance(&first, &second),
        "a new instance runs under the same id"
    );

    // The replacement is supervised too.
    f.kill(&id).await;
    let restarted = f
        .next_event(SupervisorEventType::SupervisorEventChildRestarted)
        .await;
    assert_eq!(restarted.restart_count, 2);
    assert_eq!(f.supervisor.stats().await.successful_restarts, 2);
}

#[tokio::test]
async fn a_child_whose_task_panics_is_reported_with_the_panic_and_restarted() {
    let mut f = fixture(one_for_one(5)).await;
    let id = test_actor_id("crasher");
    f.supervisor
        .add_child(create_child_spec_with(
            "crasher".to_string(),
            RestartPolicy::Permanent,
            || Box::new(PanicsOnMessage),
        ))
        .await
        .unwrap();
    let first = f.registered(&id).await.expect("registered");

    let message = Message {
        id: ulid::Ulid::new().to_string(),
        message_type: "cast".to_string(),
        ..Default::default()
    };
    f.registry.tell(&f.scope, &id, message).await.unwrap();

    let failed = f
        .next_event(SupervisorEventType::SupervisorEventChildFailed)
        .await;
    assert!(
        failed.reason.starts_with("panic: boom"),
        "{}",
        failed.reason
    );
    f.next_event(SupervisorEventType::SupervisorEventChildRestarted)
        .await;
    assert!(!same_instance(&first, &f.registered(&id).await.unwrap()));
}

#[tokio::test]
async fn a_transient_child_is_restarted_after_an_abnormal_exit_but_not_after_a_normal_one() {
    let mut f = fixture(one_for_one(5)).await;
    let abnormal = test_actor_id("abnormal");
    let normal = test_actor_id("normal");
    for name in ["abnormal", "normal"] {
        f.supervisor
            .add_child(create_child_spec_sync(
                name.to_string(),
                RestartPolicy::Transient,
            ))
            .await
            .unwrap();
    }

    f.kill(&abnormal).await;
    f.next_event(SupervisorEventType::SupervisorEventChildRestarted)
        .await;
    assert!(f.registered(&abnormal).await.is_some());

    // The child ends its own loop without error.
    f.registry
        .get_actor_instance(&f.scope, &normal)
        .await
        .unwrap()
        .stop_actor()
        .await
        .unwrap();
    let stopped = f
        .next_event(SupervisorEventType::SupervisorEventChildStopped)
        .await;
    assert_eq!(ActorId::from(stopped.actor_id), normal);
    assert!(f.registered(&normal).await.is_none(), "not restarted");
    assert!(
        !f.supervisor.children.read().await.contains_key(&normal),
        "and no longer supervised"
    );
    assert_eq!(f.supervisor.stats().await.total_restarts, 1);
}

#[test]
fn a_restart_records_how_long_it_held_the_restart_turn() {
    use crate::test_metrics::{keys, series_label_keys_async};

    let series = series_label_keys_async(async {
        let mut f = fixture(one_for_one(5)).await;
        let id = test_actor_id("held");
        f.supervisor
            .add_child(create_child_spec_sync(
                "held".to_string(),
                RestartPolicy::Permanent,
            ))
            .await
            .unwrap();

        f.kill(&id).await;
        f.next_event(SupervisorEventType::SupervisorEventChildRestarted)
            .await;
    });

    assert_eq!(
        series["plexspaces_supervisor_restart_turn_seconds"],
        [keys(&["tenant_id", "namespace"])]
    );
}

#[tokio::test]
async fn a_temporary_child_is_never_restarted_and_is_dropped() {
    let mut f = fixture(one_for_one(5)).await;
    let id = test_actor_id("temp");
    f.supervisor
        .add_child(create_child_spec_sync(
            "temp".to_string(),
            RestartPolicy::Temporary,
        ))
        .await
        .unwrap();

    f.kill(&id).await;
    f.next_event(SupervisorEventType::SupervisorEventChildFailed)
        .await;
    f.next_event(SupervisorEventType::SupervisorEventChildStopped)
        .await;

    assert!(f.registered(&id).await.is_none());
    assert!(f.supervisor.children.read().await.is_empty());
    assert_eq!(f.supervisor.stats().await.total_restarts, 0);
}

/// A child supervisor with a restart budget of one, nested under `parent`, with the workers
/// `names`. Returns a handle sharing the child supervisor's state and its event stream.
async fn nested_supervisor(
    parent: &Supervisor,
    registry: &Arc<ActorRegistry>,
    names: &[&str],
) -> (Supervisor, mpsc::Receiver<SupervisorEvent>) {
    let (child, child_events) = Supervisor::new(
        test_actor_id("child-supervisor"),
        one_for_one(1),
        Arc::clone(registry),
        Arc::new(plexspaces_facet::FacetRegistry::new()),
    );
    let child = child.with_parent(parent);
    for name in names {
        child
            .add_child(create_child_spec_sync(
                name.to_string(),
                RestartPolicy::Permanent,
            ))
            .await
            .unwrap();
    }
    // The nested supervisor takes its parent's tenant scope on `add_supervisor_child`.
    let view = child.clone();
    let (forwarded_tx, forwarded_rx) = mpsc::channel(100);
    drop(forwarded_tx);
    parent
        .add_supervisor_child(
            child,
            forwarded_rx,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::Permanent,
            None,
        )
        .await
        .unwrap();
    (view, child_events)
}

/// Waits for the next event of `kind` on `events`, skipping others.
async fn next_event_of(
    events: &mut mpsc::Receiver<SupervisorEvent>,
    kind: SupervisorEventType,
) -> SupervisorEvent {
    let wanted = kind as i32;
    let wait = async {
        loop {
            let event = events.recv().await.expect("supervisor event channel open");
            if event.event_type == wanted {
                return event;
            }
        }
    };
    tokio::time::timeout(EVENT_TIMEOUT, wait)
        .await
        .expect("the supervisor event arrives")
}

async fn kill_child(supervisor: &Supervisor, id: &ActorId) {
    supervisor
        .children
        .read()
        .await
        .get(id)
        .and_then(|child| child.handle.as_ref())
        .expect("running child")
        .abort();
}

#[tokio::test]
async fn an_exhausted_restart_budget_stops_restarting_and_the_parent_restarts_the_child_supervisor()
{
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let (parent, mut parent_events) = Supervisor::new(
        test_actor_id("parent"),
        one_for_one(5),
        Arc::clone(&registry),
        Arc::new(plexspaces_facet::FacetRegistry::new()),
    );
    let (child, mut child_events) = nested_supervisor(&parent, &registry, &["flaky"]).await;
    let id = test_actor_id("flaky");

    kill_child(&child, &id).await;
    next_event_of(
        &mut child_events,
        SupervisorEventType::SupervisorEventChildRestarted,
    )
    .await;
    kill_child(&child, &id).await;
    next_event_of(
        &mut child_events,
        SupervisorEventType::SupervisorEventMaxRestartsExceeded,
    )
    .await;
    next_event_of(
        &mut child_events,
        SupervisorEventType::SupervisorEventChildStopped,
    )
    .await;

    // The parent recorded the failure of the child supervisor and restarted it.
    let failed = next_event_of(
        &mut parent_events,
        SupervisorEventType::SupervisorEventChildFailed,
    )
    .await;
    assert_eq!(failed.actor_id, test_actor_id_string("child-supervisor"));
    let restarted = next_event_of(
        &mut parent_events,
        SupervisorEventType::SupervisorEventChildRestarted,
    )
    .await;
    assert_eq!(restarted.actor_id, test_actor_id_string("child-supervisor"));
    assert_eq!(restarted.restart_count, 1);
    assert!(
        registry
            .lookup_actor(
                &RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string()),
                &id
            )
            .await
            .is_some(),
        "the parent rebuilt the subtree: the worker lost for good runs again"
    );
    assert_eq!(child.stats().await.successful_restarts, 1);
}

#[tokio::test]
async fn a_nested_exhaustion_the_parent_rebuilds_does_not_latch_the_root() {
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let (parent, mut parent_events) = Supervisor::new(
        test_actor_id("parent"),
        one_for_one(5),
        Arc::clone(&registry),
        Arc::new(plexspaces_facet::FacetRegistry::new()),
    );
    let (child, mut child_events) = nested_supervisor(&parent, &registry, &["flaky"]).await;
    let id = test_actor_id("flaky");
    let root_failure = parent.failure();

    kill_child(&child, &id).await;
    next_event_of(
        &mut child_events,
        SupervisorEventType::SupervisorEventChildRestarted,
    )
    .await;
    assert!(
        !*root_failure.borrow(),
        "a recovered child is not a failure"
    );

    kill_child(&child, &id).await;
    next_event_of(
        &mut child_events,
        SupervisorEventType::SupervisorEventMaxRestartsExceeded,
    )
    .await;
    // The parent rebuilds the subtree; the root answers for the tree only if it cannot.
    next_event_of(
        &mut parent_events,
        SupervisorEventType::SupervisorEventChildRestarted,
    )
    .await;
    assert!(
        !*root_failure.borrow(),
        "a rebuilt subtree is not a lost tree"
    );
    assert!(
        !*child.failure().borrow(),
        "the rebuilt subtree is clear again"
    );
}

#[tokio::test]
async fn a_parent_whose_own_budget_is_spent_reports_the_exhaustion_to_its_parent() {
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let facets = Arc::new(plexspaces_facet::FacetRegistry::new());
    let (grandparent, mut grandparent_events) = Supervisor::new(
        test_actor_id("grandparent"),
        one_for_one(5),
        Arc::clone(&registry),
        Arc::clone(&facets),
    );
    let (parent, mut parent_events) = Supervisor::new(
        test_actor_id("parent"),
        one_for_one(1),
        Arc::clone(&registry),
        facets,
    );
    let parent = parent.with_parent(&grandparent);
    let (parent_events_tx, parent_events_rx) = mpsc::channel(1);
    drop(parent_events_tx);
    let parent_view = parent.clone();
    grandparent
        .add_supervisor_child(
            parent,
            parent_events_rx,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::Permanent,
            None,
        )
        .await
        .unwrap();
    let (child, mut child_events) =
        nested_supervisor(&parent_view, &registry, &["first", "second"]).await;

    // Each exhausted worker is one failure of the child supervisor; the second one is more
    // than the parent's budget of one restart allows.
    for name in ["first", "second"] {
        let id = test_actor_id(name);
        kill_child(&child, &id).await;
        next_event_of(
            &mut child_events,
            SupervisorEventType::SupervisorEventChildRestarted,
        )
        .await;
        kill_child(&child, &id).await;
        next_event_of(
            &mut child_events,
            SupervisorEventType::SupervisorEventMaxRestartsExceeded,
        )
        .await;
        if name == "first" {
            // The parent's one restart rebuilds the subtree; the next kill needs it running.
            next_event_of(
                &mut parent_events,
                SupervisorEventType::SupervisorEventChildRestarted,
            )
            .await;
        }
    }

    let exceeded = next_event_of(
        &mut parent_events,
        SupervisorEventType::SupervisorEventMaxRestartsExceeded,
    )
    .await;
    assert_eq!(exceeded.actor_id, test_actor_id_string("child-supervisor"));
    // And the failure travels up: the grandparent handles the parent as failed.
    let failed = next_event_of(
        &mut grandparent_events,
        SupervisorEventType::SupervisorEventChildFailed,
    )
    .await;
    assert_eq!(failed.actor_id, test_actor_id_string("parent"));
    assert!(
        *parent_view.failure().borrow(),
        "the spent budget latches the supervisor"
    );
}

/// Behavior that crashes its actor task on a message; each instance of a child built from it
/// with mail dies right after it starts.
fn crash_message() -> Message {
    Message {
        id: ulid::Ulid::new().to_string(),
        message_type: "cast".to_string(),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_that_dies_on_every_start_exhausts_its_budget_and_escalates() {
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let facets = Arc::new(plexspaces_facet::FacetRegistry::new());
    let (parent, mut parent_events) = Supervisor::new(
        test_actor_id("parent"),
        one_for_one(5),
        Arc::clone(&registry),
        Arc::clone(&facets),
    );
    let (supervisor, events) = Supervisor::new(
        test_actor_id("child-supervisor"),
        one_for_one(3),
        Arc::clone(&registry),
        facets,
    );
    let mut f = Fixture {
        registry,
        supervisor: supervisor.with_parent(&parent),
        events,
        scope: RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string()),
    };
    let id = test_actor_id("crash-loop");
    // Every instance, the first included, crashes on the message waiting in its mailbox.
    f.supervisor
        .add_child(create_child_spec_with_mail(
            "crash-loop".to_string(),
            RestartPolicy::Permanent,
            || Box::new(PanicsOnMessage),
            vec![crash_message()],
        ))
        .await
        .unwrap();

    // Every restart is accounted for, then the budget runs out.
    for expected in 1..=3 {
        let restarted = f
            .next_event(SupervisorEventType::SupervisorEventChildRestarted)
            .await;
        assert_eq!(restarted.restart_count, expected);
    }
    f.next_event(SupervisorEventType::SupervisorEventMaxRestartsExceeded)
        .await;
    let stopped = f
        .next_event(SupervisorEventType::SupervisorEventChildStopped)
        .await;
    assert_eq!(ActorId::from(stopped.actor_id), id);

    assert!(f.supervisor.children.read().await.is_empty());
    assert_eq!(f.supervisor.stats().await.total_restarts, 3);
    let escalated = next_event_of(
        &mut parent_events,
        SupervisorEventType::SupervisorEventChildFailed,
    )
    .await;
    assert_eq!(escalated.actor_id, test_actor_id_string("child-supervisor"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_supervisor_added_to_a_parent_escalates_its_exhausted_budget_to_it() {
    let objects = crate::in_memory_object_registry().await;
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        objects,
        Arc::new(crate::NoMetricScopes),
    ));
    let facets = Arc::new(plexspaces_facet::FacetRegistry::new());
    let (parent, mut parent_events) = Supervisor::new(
        test_actor_id("parent"),
        one_for_one(5),
        Arc::clone(&registry),
        Arc::clone(&facets),
    );
    let (nested, nested_events) =
        Supervisor::new(test_actor_id("nested"), one_for_one(1), registry, facets);
    nested
        .add_child(create_child_spec_with_mail(
            "crash-loop".to_string(),
            RestartPolicy::Permanent,
            || Box::new(PanicsOnMessage),
            vec![crash_message()],
        ))
        .await
        .unwrap();
    // No parent is set by hand: adding the child supervisor is what links the two.
    parent
        .add_supervisor_child(
            nested,
            nested_events,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::Permanent,
            None,
        )
        .await
        .unwrap();

    let escalated = next_event_of(
        &mut parent_events,
        SupervisorEventType::SupervisorEventChildFailed,
    )
    .await;
    assert_eq!(escalated.actor_id, test_actor_id_string("nested"));
}

#[tokio::test]
async fn a_restarted_child_whose_new_instance_is_already_gone_is_not_dropped_unaccounted() {
    let f = fixture(one_for_one(5)).await;
    let id = test_actor_id("worker");
    f.supervisor
        .add_child(create_child_spec_sync(
            "worker".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    // An instance id that is not the child's current one: the handled (old) instance.
    let old_instance = tokio::spawn(async {}).id();

    f.supervisor
        .reap_dead_children(&id, Some(old_instance))
        .await;
    assert!(
        f.supervisor.children.read().await.contains_key(&id),
        "the new instance stays"
    );

    let current = f.supervisor.children.read().await[&id]
        .handle
        .as_ref()
        .unwrap()
        .id();
    f.supervisor.reap_dead_children(&id, Some(current)).await;
    assert!(
        f.supervisor.children.read().await.is_empty(),
        "the ended instance is removed"
    );
}

#[tokio::test]
async fn simultaneous_crashes_in_a_one_for_all_group_restart_the_group_once() {
    let f = fixture(SupervisionStrategy::OneForAll {
        max_restarts: 5,
        within_seconds: 60,
    })
    .await;
    let (a, b) = (test_actor_id("a"), test_actor_id("b"));
    for name in ["a", "b"] {
        f.supervisor
            .add_child(create_child_spec_sync(
                name.to_string(),
                RestartPolicy::Permanent,
            ))
            .await
            .unwrap();
    }
    let instance = |id: &ActorId| {
        let supervisor = &f.supervisor;
        let id = id.clone();
        async move {
            supervisor.children.read().await[&id]
                .handle
                .as_ref()
                .unwrap()
                .id()
        }
    };
    let (instance_a, instance_b) = (instance(&a).await, instance(&b).await);

    // Both exit reports are handled concurrently, as when two children crash together.
    tokio::join!(
        f.supervisor
            .handle_child_exit(&a, instance_a, ExitReason::Error("a".to_string())),
        f.supervisor
            .handle_child_exit(&b, instance_b, ExitReason::Error("b".to_string())),
    );

    let stats = f.supervisor.stats().await;
    assert_eq!(
        stats.total_restarts, 2,
        "each child restarted once, not once per crash"
    );
    let children = f.supervisor.children.read().await;
    assert!(children.values().all(|child| child.restart_count == 1));
}

#[tokio::test]
async fn a_group_restart_that_cannot_restart_one_child_still_restarts_the_others() {
    let mut f = fixture(SupervisionStrategy::OneForAll {
        max_restarts: 5,
        within_seconds: 60,
    })
    .await;
    let (broken, healthy) = (test_actor_id("broken"), test_actor_id("healthy"));
    // `broken` can be started once; its restart fails.
    let starts = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut spec = create_child_spec_sync("broken".to_string(), RestartPolicy::Permanent);
    let build = Arc::clone(&spec.start_fn);
    spec.start_fn = Arc::new({
        let starts = Arc::clone(&starts);
        move || {
            let build = Arc::clone(&build);
            let attempt = starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if attempt == 0 {
                    build().await
                } else {
                    Err(crate::ActorError::InvalidState("cannot start".to_string()))
                }
            })
        }
    });
    f.supervisor.add_child(spec).await.unwrap();
    f.supervisor
        .add_child(create_child_spec_sync(
            "healthy".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    let before = f.registered(&healthy).await.unwrap();

    f.kill(&healthy).await;
    f.next_event(SupervisorEventType::SupervisorEventChildStopped)
        .await;

    assert!(
        !same_instance(&before, &f.registered(&healthy).await.unwrap()),
        "healthy was restarted"
    );
    assert!(
        !f.supervisor.children.read().await.contains_key(&broken),
        "the failed one is gone"
    );
    assert!(f.supervisor.children.read().await.contains_key(&healthy));
}

/// A child spec whose start function succeeds on the attempts where `succeeds(attempt)` holds
/// (attempts count from 0) and fails otherwise.
fn child_failing_some_starts(
    name: &str,
    succeeds: impl Fn(u32) -> bool + Send + Sync + 'static,
) -> crate::ChildSpec {
    let mut spec = create_child_spec_sync(name.to_string(), RestartPolicy::Permanent);
    let build = Arc::clone(&spec.start_fn);
    let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
    spec.start_fn = Arc::new(move || {
        let build = Arc::clone(&build);
        let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ok = succeeds(attempt);
        Box::pin(async move {
            if ok {
                build().await
            } else {
                Err(crate::ActorError::InvalidState("cannot start".to_string()))
            }
        })
    });
    spec
}

/// Like [`child_failing_some_starts`], failing with `failure()` instead of a plain error.
fn child_refused_on_some_starts(
    name: &str,
    succeeds: impl Fn(u32) -> bool + Send + Sync + 'static,
    failure: fn() -> crate::ActorError,
) -> crate::ChildSpec {
    let mut spec = child_failing_some_starts(name, succeeds);
    let wrapped = Arc::clone(&spec.start_fn);
    spec.start_fn = Arc::new(move || {
        let next = wrapped();
        Box::pin(async move {
            match next.await {
                Err(_) => Err(failure()),
                started => started,
            }
        })
    });
    spec
}

#[tokio::test]
async fn a_replacement_refused_by_the_tenant_cap_is_retried_and_the_child_runs_again() {
    let mut f = fixture(one_for_one(5)).await;
    let id = test_actor_id("capped");
    // The cap refuses the first restart only: the actor limit is transient, never final.
    f.supervisor
        .add_child(child_refused_on_some_starts(
            "capped",
            |attempt| attempt != 1,
            || crate::ActorError::LimitReached("tenant actor limit reached"),
        ))
        .await
        .unwrap();
    tokio::time::pause();

    f.kill(&id).await;
    f.next_event_unbounded(SupervisorEventType::SupervisorEventChildRestarted)
        .await;

    assert!(f
        .supervisor
        .children
        .read()
        .await
        .get(&id)
        .is_some_and(|c| c.handle.is_some()));
}

#[tokio::test]
async fn retries_of_a_failing_replacement_stop_at_the_budget_even_when_the_window_expires() {
    // Each retry waits 2 s of backoff and the window is 1 s, so no earlier attempt is ever
    // inside it: only an absolute ceiling per failure ends the retries.
    let strategy = SupervisionStrategy::OneForOne {
        max_restarts: 3,
        within_seconds: 1,
    };
    let mut f = fixture(strategy).await;
    let id = test_actor_id("slow-retries");
    let mut spec = create_child_spec_with(
        "slow-retries".to_string(),
        RestartPolicy::ExponentialBackoff {
            initial_delay_ms: 2000,
            max_delay_ms: 2000,
            factor: 1.0,
        },
        || Box::new(crate::behavior::MockBehavior::new()),
    );
    let build = Arc::clone(&spec.start_fn);
    let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
    spec.start_fn = Arc::new(move || {
        let build = Arc::clone(&build);
        let first = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        Box::pin(async move {
            if first {
                build().await
            } else {
                Err(crate::ActorError::InvalidState("cannot start".to_string()))
            }
        })
    });
    f.supervisor.add_child(spec).await.unwrap();
    tokio::time::pause();

    f.kill(&id).await;

    f.next_event_unbounded(SupervisorEventType::SupervisorEventMaxRestartsExceeded)
        .await;
}

#[tokio::test]
async fn a_replacement_that_fails_once_is_retried_and_the_child_runs_again() {
    let mut f = fixture(one_for_one(5)).await;
    let id = test_actor_id("flaky-start");
    // The first start works, the first restart fails, the retry works.
    f.supervisor
        .add_child(child_failing_some_starts("flaky-start", |attempt| {
            attempt != 1
        }))
        .await
        .unwrap();
    tokio::time::pause();

    f.kill(&id).await;
    f.next_event_unbounded(SupervisorEventType::SupervisorEventChildRestartFailed)
        .await;
    let restarted = f
        .next_event_unbounded(SupervisorEventType::SupervisorEventChildRestarted)
        .await;

    assert_eq!(ActorId::from(restarted.actor_id), id);
    assert!(
        f.registered(&id).await.is_some(),
        "the retried replacement is registered"
    );
    let stats = f.supervisor.stats().await;
    assert_eq!((stats.failed_restarts, stats.successful_restarts), (1, 1));
}

#[tokio::test]
async fn a_replacement_that_never_starts_exhausts_the_budget_and_escalates() {
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let facets = Arc::new(plexspaces_facet::FacetRegistry::new());
    let (parent, mut parent_events) = Supervisor::new(
        test_actor_id("parent"),
        one_for_one(5),
        Arc::clone(&registry),
        Arc::clone(&facets),
    );
    let (supervisor, events) = Supervisor::new(
        test_actor_id("child-supervisor"),
        one_for_one(3),
        Arc::clone(&registry),
        facets,
    );
    let mut f = Fixture {
        registry,
        supervisor: supervisor.with_parent(&parent),
        events,
        scope: RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string()),
    };
    let id = test_actor_id("never-restarts");
    f.supervisor
        .add_child(child_failing_some_starts("never-restarts", |attempt| {
            attempt == 0
        }))
        .await
        .unwrap();
    tokio::time::pause();

    f.kill(&id).await;
    // Every failed attempt is charged to the budget of 3, then the supervisor gives up.
    for _ in 0..3 {
        f.next_event_unbounded(SupervisorEventType::SupervisorEventChildRestartFailed)
            .await;
    }
    f.next_event_unbounded(SupervisorEventType::SupervisorEventMaxRestartsExceeded)
        .await;
    f.next_event_unbounded(SupervisorEventType::SupervisorEventChildStopped)
        .await;

    assert!(f.supervisor.children.read().await.is_empty());
    // No bound on the wait: under the paused clock a timeout would fire spuriously.
    let escalated = loop {
        let event = parent_events
            .recv()
            .await
            .expect("parent event channel open");
        if event.event_type == SupervisorEventType::SupervisorEventChildFailed as i32 {
            break event;
        }
    };
    assert_eq!(escalated.actor_id, test_actor_id_string("child-supervisor"));
}

#[tokio::test]
async fn an_exponential_backoff_child_waits_longer_before_each_restart() {
    let mut f = fixture(one_for_one(10)).await;
    let id = test_actor_id("backoff");
    f.supervisor
        .add_child(create_child_spec_with(
            "backoff".to_string(),
            RestartPolicy::ExponentialBackoff {
                initial_delay_ms: 150,
                max_delay_ms: 10_000,
                factor: 2.0,
            },
            || Box::new(crate::behavior::MockBehavior::new()),
        ))
        .await
        .unwrap();

    // Paused after setup so the backoff sleep runs on virtual time: with every task idle the
    // clock jumps exactly to the sleep's deadline, making the measured wait exact.
    tokio::time::pause();

    // The delays grow with the restarts inside the window.
    for expected_delay in [150, 300, 600] {
        assert_eq!(
            f.supervisor.backoff_delay(&id).await,
            Duration::from_millis(expected_delay)
        );
        let killed_at = tokio::time::Instant::now();
        f.kill(&id).await;
        f.next_event_unbounded(SupervisorEventType::SupervisorEventChildRestarted)
            .await;
        assert!(
            killed_at.elapsed() >= Duration::from_millis(expected_delay),
            "waited {:?}, expected at least {expected_delay}ms",
            killed_at.elapsed()
        );
    }
}

#[tokio::test]
async fn a_permanent_child_that_crashes_again_waits_the_minimum_restart_spacing() {
    let mut f = fixture(one_for_one(10)).await;
    let id = test_actor_id("crash-loop");
    f.supervisor
        .add_child(create_child_spec_sync(
            "crash-loop".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    tokio::time::pause();

    // The first restart in the window is immediate, every later one waits the floor.
    assert_eq!(f.supervisor.backoff_delay(&id).await, Duration::ZERO);
    f.kill(&id).await;
    f.next_event_unbounded(SupervisorEventType::SupervisorEventChildRestarted)
        .await;
    assert_eq!(
        f.supervisor.backoff_delay(&id).await,
        Duration::from_millis(100)
    );

    let killed_at = tokio::time::Instant::now();
    f.kill(&id).await;
    f.next_event_unbounded(SupervisorEventType::SupervisorEventChildRestarted)
        .await;
    assert!(
        killed_at.elapsed() >= Duration::from_millis(100),
        "{:?}",
        killed_at.elapsed()
    );
}

#[tokio::test]
async fn removing_a_child_delivers_down_to_its_monitors() {
    let f = fixture(one_for_one(5)).await;
    let id = test_actor_id("watched");
    f.supervisor
        .add_child(create_child_spec_sync(
            "watched".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    let mut downs = f.monitor(&id).await;

    f.supervisor.remove_child(&id).await.unwrap();

    let down = downs.recv().await.expect("DOWN");
    assert_eq!(down.message_type, "__DOWN__");
    assert_eq!(down.headers["down_reason"], "shutdown");
    assert!(f.registered(&id).await.is_none());
    assert_eq!(
        downs.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "exactly one DOWN"
    );
}

#[tokio::test]
async fn shutting_the_supervisor_down_delivers_down_to_monitors_of_every_child() {
    let mut f = fixture(one_for_one(5)).await;
    let (first, second) = (test_actor_id("first"), test_actor_id("second"));
    for name in ["first", "second"] {
        f.supervisor
            .add_child(create_child_spec_sync(
                name.to_string(),
                RestartPolicy::Permanent,
            ))
            .await
            .unwrap();
    }
    let mut first_downs = f.monitor(&first).await;
    f.registry
        .local_monitor(&f.scope, &second, &observer_id(), "monitor-2".to_string())
        .await
        .unwrap();

    f.supervisor.shutdown().await.unwrap();

    assert_eq!(first_downs.recv().await.unwrap().message_type, "__DOWN__");
    assert_eq!(first_downs.recv().await.unwrap().message_type, "__DOWN__");
    assert!(f.registered(&first).await.is_none() && f.registered(&second).await.is_none());
    f.next_event(SupervisorEventType::SupervisorEventChildStopped)
        .await;
}

#[tokio::test]
async fn a_group_is_stopped_last_started_first_before_any_member_starts_again() {
    let mut f = fixture(SupervisionStrategy::OneForAll {
        max_restarts: 5,
        within_seconds: 60,
    })
    .await;
    let ids: Vec<ActorId> = ["a", "b", "c"]
        .iter()
        .map(|name| test_actor_id(name))
        .collect();
    for name in ["a", "b", "c"] {
        f.supervisor
            .add_child(create_child_spec_sync(
                name.to_string(),
                RestartPolicy::Permanent,
            ))
            .await
            .unwrap();
    }
    // One observer monitors the whole group; each stop delivers a DOWN naming its member.
    let mut downs = f.monitor(&ids[0]).await;
    for (n, id) in ids.iter().enumerate().skip(1) {
        f.registry
            .local_monitor(&f.scope, id, &observer_id(), format!("monitor-{n}"))
            .await
            .unwrap();
    }

    // The failure is reported while "b" is alive, so its own stop is part of the group's.
    f.supervisor
        .handle_failure(&ids[1], "boom".to_string(), None)
        .await
        .unwrap();

    let mut stopped = Vec::new();
    while let Ok(down) = downs.try_recv() {
        stopped.push(down.headers["down_from"].clone());
    }
    assert_eq!(
        stopped,
        [ids[2].to_string(), ids[1].to_string(), ids[0].to_string()],
        "last started stops first"
    );
    let mut restarted = Vec::new();
    while let Ok(event) = f.events.try_recv() {
        if event.event_type == SupervisorEventType::SupervisorEventChildRestarted as i32 {
            restarted.push(event.actor_id);
        }
    }
    assert_eq!(
        restarted,
        ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "started in order"
    );
}

#[tokio::test]
async fn restarting_a_healthy_sibling_delivers_down_for_the_replaced_instance() {
    let mut f = fixture(SupervisionStrategy::OneForAll {
        max_restarts: 5,
        within_seconds: 60,
    })
    .await;
    let (failing, sibling) = (test_actor_id("failing"), test_actor_id("sibling"));
    for name in ["failing", "sibling"] {
        f.supervisor
            .add_child(create_child_spec_sync(
                name.to_string(),
                RestartPolicy::Permanent,
            ))
            .await
            .unwrap();
    }
    let mut downs = f.monitor(&sibling).await;
    let before = f.registered(&sibling).await.unwrap();

    f.kill(&failing).await;
    // One restart event per child of the one-for-all group.
    f.next_event(SupervisorEventType::SupervisorEventChildRestarted)
        .await;
    f.next_event(SupervisorEventType::SupervisorEventChildRestarted)
        .await;

    let down = downs.recv().await.expect("DOWN of the replaced sibling");
    assert_eq!(down.headers["down_from"], sibling.to_string());
    assert!(!same_instance(
        &before,
        &f.registered(&sibling).await.unwrap()
    ));
    assert_eq!(
        downs.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "the replacement is not reported dead"
    );
}

/// Behavior that records that its cleanup ran to the end.
struct RecordsTerminate(Arc<std::sync::atomic::AtomicBool>);

#[async_trait]
impl Actor for RecordsTerminate {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), crate::ActorError> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("RecordsTerminate".to_string())
    }
}

/// The time the caller of a shutdown gives the tree.
const LIMIT: Duration = Duration::from_secs(10);

use super::common::hung_child_spec as hung_child;

/// Starts the paused clock after the setup (the SQLite object registry needs real time) and
/// returns the instant `LIMIT` from now. The exact time a stop takes is asserted in
/// `shutdown.rs` on parts that do no registry I/O: the registry's SQLite wait idles the runtime
/// and a paused clock then jumps over every timer, so the total here is not a stable number.
fn pause_with_deadline() -> tokio::time::Instant {
    tokio::time::pause();
    tokio::time::Instant::now() + LIMIT
}

/// The ids the DOWN messages received so far name, sorted.
fn down_from(downs: &mut mpsc::UnboundedReceiver<Message>) -> Vec<String> {
    let mut from = Vec::new();
    while let Ok(down) = downs.try_recv() {
        assert_eq!(down.message_type, "__DOWN__");
        from.push(down.headers["down_from"].clone());
    }
    from.sort();
    from
}

#[tokio::test]
async fn a_child_that_never_finishes_its_stop_is_force_stopped_at_the_deadline() {
    let f = fixture(one_for_one(5)).await;
    let id = test_actor_id("hung");
    f.supervisor.add_child(hung_child("hung")).await.unwrap();
    let mut downs = f.monitor(&id).await;
    let deadline = pause_with_deadline();

    f.supervisor.shutdown_by(deadline).await.unwrap();

    assert!(
        f.registered(&id).await.is_none(),
        "the force-stopped child is unregistered"
    );
    assert_eq!(down_from(&mut downs), [id.to_string()]);
}

#[tokio::test]
async fn a_child_with_a_longer_own_timeout_is_still_stopped_by_the_deadline() {
    let f = fixture(one_for_one(5)).await;
    let id = test_actor_id("hung");
    let spec = hung_child("hung").with_shutdown(crate::child_spec::ShutdownSpec::Timeout(
        Duration::from_secs(30),
    ));
    f.supervisor.add_child(spec).await.unwrap();
    let mut downs = f.monitor(&id).await;
    let deadline = pause_with_deadline();

    f.supervisor.shutdown_by(deadline).await.unwrap();

    assert!(f.registered(&id).await.is_none());
    assert_eq!(down_from(&mut downs), [id.to_string()]);
}

#[tokio::test]
async fn a_healthy_child_stops_gracefully_while_a_hung_one_is_force_stopped() {
    let f = fixture(one_for_one(5)).await;
    let (hung, healthy) = (test_actor_id("hung"), test_actor_id("healthy"));
    let cleaned_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let recorded = Arc::clone(&cleaned_up);
    f.supervisor.add_child(hung_child("hung")).await.unwrap();
    f.supervisor
        .add_child(create_child_spec_with(
            "healthy".to_string(),
            RestartPolicy::Permanent,
            move || Box::new(RecordsTerminate(Arc::clone(&recorded))),
        ))
        .await
        .unwrap();
    let mut downs = f.monitor(&healthy).await;
    f.registry
        .local_monitor(&f.scope, &hung, &observer_id(), "monitor-2".to_string())
        .await
        .unwrap();
    let deadline = pause_with_deadline();

    f.supervisor.shutdown_by(deadline).await.unwrap();

    assert!(
        cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
        "the healthy child ran its cleanup"
    );
    assert!(f.registered(&healthy).await.is_none() && f.registered(&hung).await.is_none());
    let mut both = [healthy.to_string(), hung.to_string()];
    both.sort();
    assert_eq!(down_from(&mut downs), both);
}

#[tokio::test]
async fn a_cancelled_shutdown_still_stops_the_children_behind_the_hung_ones() {
    const HUNG: usize = 3;
    let f = fixture(one_for_one(5)).await;
    // The oldest child stops last, behind every hung one (stops run one at a time).
    let healthy = test_actor_id("healthy");
    f.supervisor
        .add_child(create_child_spec_sync(
            "healthy".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    for n in 0..HUNG {
        f.supervisor
            .add_child(hung_child(&format!("hung-{n}")))
            .await
            .unwrap();
    }
    let mut downs = f.monitor(&healthy).await;
    let deadline = pause_with_deadline();

    let cancelled =
        tokio::time::timeout(Duration::from_secs(1), f.supervisor.shutdown_by(deadline)).await;
    let _elapsed: tokio::time::error::Elapsed =
        cancelled.expect_err("the caller gave up while the hung children were stopping");

    // The stop goes on without its caller, reaches the oldest child and ends in the force-stop
    // (the bound is generous: the registry's SQLite wait lets the paused clock jump).
    let down = tokio::time::timeout(LIMIT * 60, downs.recv())
        .await
        .expect("the stop was completed without its caller")
        .expect("DOWN");
    assert_eq!(down.headers["down_from"], healthy.to_string());
    assert!(f.registered(&healthy).await.is_none());
}

#[tokio::test]
async fn every_nested_supervisor_with_a_hung_child_is_force_stopped_at_the_shared_deadline() {
    const NESTED: usize = 3;
    let f = fixture(one_for_one(5)).await;
    let mut ids = Vec::new();
    for n in 0..NESTED {
        let (child, _events) = Supervisor::new(
            test_actor_id(&format!("nested-{n}")),
            one_for_one(1),
            Arc::clone(&f.registry),
            Arc::new(plexspaces_facet::FacetRegistry::new()),
        );
        let name = format!("hung-{n}");
        child.add_child(hung_child(&name)).await.unwrap();
        ids.push(test_actor_id(&name));
        let (forwarded_tx, forwarded_rx) = mpsc::channel(1);
        drop(forwarded_tx);
        f.supervisor
            .add_supervisor_child(
                child,
                forwarded_rx,
                plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
                RestartPolicy::Permanent,
                None,
            )
            .await
            .unwrap();
    }
    let deadline = pause_with_deadline();

    f.supervisor.shutdown_by(deadline).await.unwrap();

    for id in &ids {
        assert!(f.registered(id).await.is_none(), "{id} is stopped");
    }
}

#[tokio::test]
async fn a_child_with_a_negative_shutdown_timeout_is_refused() {
    let f = fixture(one_for_one(5)).await;
    let mut spec = hung_child("invalid");
    spec.proto.shutdown_timeout = Some(prost_types::Duration {
        seconds: -1,
        nanos: 0,
    });

    let error = f.supervisor.add_child(spec).await.unwrap_err();

    assert!(
        matches!(&error, crate::SupervisorError::ConfigError(text) if text.contains("negative or invalid")),
        "{error}"
    );
    assert!(f.registered(&test_actor_id("invalid")).await.is_none());
}

#[tokio::test]
async fn a_restart_waiting_out_its_backoff_ends_when_the_supervisor_shuts_down() {
    const BACKOFF: Duration = Duration::from_secs(3600);
    let mut f = fixture(one_for_one(5)).await;
    let id = test_actor_id("slow");
    let policy = RestartPolicy::ExponentialBackoff {
        initial_delay_ms: BACKOFF.as_millis() as u64,
        max_delay_ms: BACKOFF.as_millis() as u64,
        factor: 1.0,
    };
    f.supervisor
        .add_child(create_child_spec_sync("slow".to_string(), policy))
        .await
        .unwrap();
    let instance = f.supervisor.children.read().await[&id]
        .handle
        .as_ref()
        .unwrap()
        .id();
    // Paused only after setup: the SQLite connect of the object registry needs real time.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let waiting = {
        let supervisor = f.supervisor.clone();
        let id = id.clone();
        tokio::spawn(async move {
            supervisor
                .handle_child_exit(&id, instance, ExitReason::Killed)
                .await
        })
    };
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished(), "the restart waits for its backoff");

    f.supervisor.shutdown().await.unwrap();
    waiting.await.unwrap();

    assert!(
        started.elapsed() < BACKOFF,
        "the wait ended with the shutdown, not the backoff"
    );
}
