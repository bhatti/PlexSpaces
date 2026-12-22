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

//! Tests of the group restart (one-for-all, rest-for-one) and of the restart bookkeeping:
//! one failure is one restart against the intensity, temporary siblings are stopped for good,
//! and a restart that could not complete leaves nothing half restarted behind.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use plexspaces_proto::supervision::v1::SupervisorEventType;

use super::common::{
    create_child_spec_sync, create_child_spec_with, create_test_supervisor, test_actor_id,
};
use crate::supervisor::{RestartPolicy, SupervisionStrategy, SupervisorError};
use crate::{
    Actor, ActorContext, ActorError, BehaviorType, ExitReason, RequestContext, RequestContextExt,
};

fn one_for_all(max_restarts: u32) -> SupervisionStrategy {
    SupervisionStrategy::OneForAll {
        max_restarts,
        within_seconds: 60,
    }
}

async fn restart_count(supervisor: &crate::supervisor::Supervisor, name: &str) -> Option<u32> {
    supervisor
        .children
        .read()
        .await
        .get(&test_actor_id(name))
        .map(|child| child.restart_count)
}

async fn charged_restarts(supervisor: &crate::supervisor::Supervisor, name: &str) -> usize {
    supervisor
        .children
        .read()
        .await
        .get(&test_actor_id(name))
        .map_or(0, |child| child.restart_timestamps.len())
}

#[tokio::test]
async fn a_group_restart_is_one_restart_against_the_failing_childs_budget() {
    let (supervisor, _events) = create_test_supervisor("sup".to_string(), one_for_all(2)).await;
    for name in ["a", "b", "c"] {
        supervisor
            .add_child(create_child_spec_sync(
                name.to_string(),
                RestartPolicy::Permanent,
            ))
            .await
            .unwrap();
    }

    for _ in 0..2 {
        supervisor
            .handle_failure(&test_actor_id("b"), "boom".to_string(), None)
            .await
            .unwrap();
    }

    for name in ["a", "b", "c"] {
        assert_eq!(
            restart_count(&supervisor, name).await,
            Some(2),
            "{name} restarted with the group"
        );
    }
    assert_eq!(charged_restarts(&supervisor, "b").await, 2);
    assert_eq!(
        charged_restarts(&supervisor, "a").await,
        0,
        "siblings spend no budget"
    );
    assert_eq!(
        charged_restarts(&supervisor, "c").await,
        0,
        "siblings spend no budget"
    );

    let third = supervisor
        .handle_failure(&test_actor_id("b"), "boom".to_string(), None)
        .await;
    assert!(matches!(third, Err(SupervisorError::MaxRestartsExceeded)));
}

#[tokio::test]
async fn a_group_restart_stops_a_temporary_sibling_and_restarts_the_others_whatever_their_policy() {
    let (supervisor, _events) = create_test_supervisor("sup".to_string(), one_for_all(5)).await;
    for (name, policy) in [
        ("transient", RestartPolicy::Transient),
        ("temporary", RestartPolicy::Temporary),
        ("failing", RestartPolicy::Permanent),
    ] {
        supervisor
            .add_child(create_child_spec_sync(name.to_string(), policy))
            .await
            .unwrap();
    }
    let registry = Arc::clone(&supervisor.actor_registry);
    let scope = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());

    supervisor
        .handle_failure(
            &test_actor_id("failing"),
            "boom".to_string(),
            Some(ExitReason::Error("boom".into())),
        )
        .await
        .unwrap();

    assert_eq!(
        restart_count(&supervisor, "transient").await,
        Some(1),
        "a transient sibling is restarted even though it did not fail"
    );
    assert_eq!(restart_count(&supervisor, "failing").await, Some(1));
    assert_eq!(
        restart_count(&supervisor, "temporary").await,
        None,
        "a temporary sibling is stopped for good"
    );
    assert!(
        !registry
            .is_actor_activated(&scope, &test_actor_id("temporary"))
            .await
    );
}

#[tokio::test]
async fn a_failing_child_that_is_not_restarted_leaves_the_group_alone() {
    let (supervisor, _events) = create_test_supervisor("sup".to_string(), one_for_all(5)).await;
    for (name, policy) in [
        ("sibling", RestartPolicy::Permanent),
        ("done", RestartPolicy::Transient),
    ] {
        supervisor
            .add_child(create_child_spec_sync(name.to_string(), policy))
            .await
            .unwrap();
    }

    supervisor
        .handle_failure(
            &test_actor_id("done"),
            "normal".to_string(),
            Some(ExitReason::Normal),
        )
        .await
        .unwrap();

    assert_eq!(restart_count(&supervisor, "sibling").await, Some(0));
    assert_eq!(restart_count(&supervisor, "done").await, Some(0));
}

#[tokio::test]
async fn rest_for_one_restarts_only_the_failed_child_and_those_started_after_it() {
    let (supervisor, _events) = create_test_supervisor(
        "sup".to_string(),
        SupervisionStrategy::RestForOne {
            max_restarts: 5,
            within_seconds: 60,
        },
    )
    .await;
    for name in ["first", "second", "third"] {
        supervisor
            .add_child(create_child_spec_sync(
                name.to_string(),
                RestartPolicy::Permanent,
            ))
            .await
            .unwrap();
    }

    supervisor
        .handle_failure(&test_actor_id("second"), "boom".to_string(), None)
        .await
        .unwrap();

    assert_eq!(restart_count(&supervisor, "first").await, Some(0));
    assert_eq!(restart_count(&supervisor, "second").await, Some(1));
    assert_eq!(restart_count(&supervisor, "third").await, Some(1));
    assert_eq!(charged_restarts(&supervisor, "third").await, 0);
}

#[tokio::test]
async fn a_replacement_whose_child_was_removed_meanwhile_is_not_reported_restarted() {
    let (supervisor, mut events) = create_test_supervisor(
        "sup".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 5,
            within_seconds: 60,
        },
    )
    .await;
    // The second instance is built while the child is still listed; removing the child at that
    // point leaves the replacement an orphan by the time it is committed.
    let builds = Arc::new(AtomicUsize::new(0));
    let remover = supervisor.clone();
    let id = test_actor_id("vanishing");
    let spec =
        super::common::create_child_spec_with("vanishing".to_string(), RestartPolicy::Permanent, {
            let id = id.clone();
            move || {
                if builds.fetch_add(1, Ordering::SeqCst) == 1 {
                    remover
                        .children
                        .try_write()
                        .expect("no restart step holds the children lock while building")
                        .shift_remove(&id);
                }
                Box::new(crate::behavior::MockBehavior::new())
            }
        });
    supervisor.add_child(spec).await.unwrap();
    while events.try_recv().is_ok() {}

    supervisor
        .handle_failure(&id, "boom".to_string(), None)
        .await
        .unwrap();

    while let Ok(event) = events.try_recv() {
        assert_ne!(
            event.event_type,
            SupervisorEventType::SupervisorEventChildRestarted as i32,
            "nothing was restarted"
        );
    }
    assert_eq!(supervisor.stats.read().await.successful_restarts, 0);
}

#[tokio::test]
async fn a_child_whose_replacement_cannot_start_is_removed_by_the_public_failure_path() {
    let (supervisor, mut events) = create_test_supervisor(
        "sup".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 5,
            within_seconds: 60,
        },
    )
    .await;
    let mut spec = create_child_spec_sync("fragile".to_string(), RestartPolicy::Permanent);
    let first_start = spec.start_fn.clone();
    let starts = Arc::new(AtomicUsize::new(0));
    spec.start_fn = Arc::new(move || {
        if starts.fetch_add(1, Ordering::SeqCst) == 0 {
            first_start()
        } else {
            Box::pin(async { Err(ActorError::InvalidState("cannot start".to_string())) })
        }
    });
    supervisor.add_child(spec).await.unwrap();
    let id = test_actor_id("fragile");

    let outcome = supervisor
        .handle_failure(&id, "boom".to_string(), None)
        .await;

    assert!(
        matches!(outcome, Err(SupervisorError::RestartFailed(_))),
        "{outcome:?}"
    );
    assert!(
        !supervisor.children.read().await.contains_key(&id),
        "a child without a running instance is not left listed"
    );
    let mut stopped = false;
    let mut restart_failed = None;
    while let Ok(event) = events.try_recv() {
        stopped |= event.event_type == SupervisorEventType::SupervisorEventChildStopped as i32;
        if event.event_type == SupervisorEventType::SupervisorEventChildRestartFailed as i32 {
            restart_failed = Some(event);
        }
    }
    assert!(stopped, "its removal is reported");
    let restart_failed = restart_failed.expect("the failed replacement is reported");
    assert_eq!(restart_failed.actor_id, id.to_string());
    // The runtime's own text ("cannot start") stays in the log, not in the event.
    assert_eq!(
        restart_failed.reason,
        "the replacement could not be started"
    );
}

#[tokio::test]
async fn a_child_supervisor_that_cannot_start_again_is_reported_and_the_failure_escalates() {
    let (parent, mut events) =
        create_test_supervisor("parent".to_string(), one_for_one_budget(5)).await;
    let (nested, _nested_events) =
        create_test_supervisor("nested".to_string(), one_for_one_budget(5)).await;
    // The worker starts once; a rebuild cannot start it again.
    let mut spec = create_child_spec_sync("worker".to_string(), RestartPolicy::Permanent);
    let first_start = spec.start_fn.clone();
    let starts = Arc::new(AtomicUsize::new(0));
    spec.start_fn = Arc::new(move || {
        if starts.fetch_add(1, Ordering::SeqCst) == 0 {
            first_start()
        } else {
            Box::pin(async { Err(crate::ActorError::InvalidState("cannot start".to_string())) })
        }
    });
    nested.add_child(spec).await.unwrap();
    let (forwarded_tx, forwarded_rx) = tokio::sync::mpsc::channel(1);
    drop(forwarded_tx);
    parent
        .add_supervisor_child(
            nested,
            forwarded_rx,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::Permanent,
            None,
        )
        .await
        .unwrap();
    let nested_id = super::common::test_actor_id("nested");
    while events.try_recv().is_ok() {}

    let outcome = parent
        .handle_supervisor_failure(&nested_id, "boom".to_string())
        .await;

    assert!(
        matches!(outcome, Err(SupervisorError::RestartFailed(_))),
        "{outcome:?}"
    );
    let mut reported = None;
    while let Ok(event) = events.try_recv() {
        if event.event_type == SupervisorEventType::SupervisorEventChildRestartFailed as i32 {
            reported = Some(event);
        }
    }
    let reported = reported.expect("the failed restart of the child supervisor is reported");
    assert_eq!(reported.actor_id, nested_id.to_string());
    assert_eq!(reported.reason, "the replacement could not be started");
    assert!(
        *parent.failure().borrow(),
        "the subtree is lost for good, the parent answers for it"
    );
}

fn one_for_one_budget(max_restarts: u32) -> SupervisionStrategy {
    SupervisionStrategy::OneForOne {
        max_restarts,
        within_seconds: 60,
    }
}

#[tokio::test]
async fn a_replacement_refused_at_the_tenant_cap_is_reported_with_the_fixed_text_and_not_left_running(
) {
    use crate::actor_registry::ActorRegistrationParams;
    use crate::recording_sender::RecordingSender;

    let (supervisor, mut events, registry) = super::common::create_capped_supervisor(
        SupervisionStrategy::OneForOne {
            max_restarts: 5,
            within_seconds: 60,
        },
        1,
    )
    .await;
    let mut spec = create_child_spec_sync("capped".to_string(), RestartPolicy::Permanent);
    let first_start = spec.start_fn.clone();
    let starts = Arc::new(AtomicUsize::new(0));
    let rival_registry = Arc::clone(&registry);
    // The old instance's slot is free when the replacement is built: another actor of the tenant
    // takes it first, as a concurrent spawn would.
    spec.start_fn = Arc::new(move || {
        let build = first_start();
        if starts.fetch_add(1, Ordering::SeqCst) == 0 {
            return build;
        }
        let registry = Arc::clone(&rival_registry);
        Box::pin(async move {
            let scope =
                RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
            let (sender, _mail) = RecordingSender::new("test-tenant");
            registry
                .register_actor(
                    &scope,
                    ActorRegistrationParams {
                        actor_id: test_actor_id("rival"),
                        sender,
                        actor_type: "worker".to_string(),
                        config: None,
                        instance: None,
                        behavior_kind: None,
                    },
                )
                .await
                .expect("the freed slot is available to the rival");
            build.await
        })
    });
    supervisor.add_child(spec).await.unwrap();
    let id = test_actor_id("capped");

    let outcome = supervisor
        .handle_failure(&id, "boom".to_string(), None)
        .await;

    let Err(SupervisorError::RestartFailed(text)) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        text.contains("the actor limit of the tenant is reached"),
        "{text}"
    );
    let mut restart_failed = None;
    while let Ok(event) = events.try_recv() {
        if event.event_type == SupervisorEventType::SupervisorEventChildRestartFailed as i32 {
            restart_failed = Some(event);
        }
    }
    let restart_failed = restart_failed.expect("the refused replacement is reported");
    assert_eq!(restart_failed.actor_id, id.to_string());
    assert_eq!(
        restart_failed.reason,
        "the actor limit of the tenant is reached"
    );
    assert!(
        !supervisor.children.read().await.contains_key(&id),
        "the child is removed"
    );
    assert_eq!(supervisor.stats.read().await.failed_restarts, 1);
    let scope = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
    assert!(
        registry.lookup_actor(&scope, &id).await.is_none(),
        "the refused replacement is not registered"
    );
}

const CAP_TEXT: &str = "the actor limit of the tenant is reached";

#[tokio::test]
async fn a_start_function_refused_by_the_cap_fails_add_child_with_the_typed_limit_error() {
    let (supervisor, _events) =
        create_test_supervisor("parent".to_string(), one_for_one_budget(5)).await;
    let mut spec = create_child_spec_sync("capped".to_string(), RestartPolicy::Permanent);
    spec.start_fn = Arc::new(|| Box::pin(async { Err(ActorError::LimitReached(CAP_TEXT)) }));

    let outcome = supervisor.add_child(spec).await;

    assert!(
        matches!(outcome, Err(SupervisorError::ActorLimitReached(CAP_TEXT))),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_replacement_refused_by_the_cap_in_its_start_function_is_reported_with_the_cap_text() {
    let (supervisor, mut events) =
        create_test_supervisor("parent".to_string(), one_for_one_budget(5)).await;
    let mut spec = create_child_spec_sync("capped".to_string(), RestartPolicy::Permanent);
    let first_start = spec.start_fn.clone();
    let starts = Arc::new(AtomicUsize::new(0));
    spec.start_fn = Arc::new(move || {
        if starts.fetch_add(1, Ordering::SeqCst) == 0 {
            first_start()
        } else {
            Box::pin(async { Err(ActorError::LimitReached(CAP_TEXT)) })
        }
    });
    supervisor.add_child(spec).await.unwrap();
    let id = test_actor_id("capped");
    while events.try_recv().is_ok() {}

    let outcome = supervisor
        .handle_failure(&id, "boom".to_string(), None)
        .await;

    assert!(
        matches!(outcome, Err(SupervisorError::ActorLimitReached(CAP_TEXT))),
        "{outcome:?}"
    );
    let mut reason = None;
    while let Ok(event) = events.try_recv() {
        if event.event_type == SupervisorEventType::SupervisorEventChildRestartFailed as i32 {
            reason = Some(event.reason);
        }
    }
    assert_eq!(reason.as_deref(), Some(CAP_TEXT));
}

#[tokio::test]
async fn a_start_function_naming_an_unregistered_class_fails_add_child_with_the_typed_class_error()
{
    let (supervisor, _events) =
        create_test_supervisor("parent".to_string(), one_for_one_budget(5)).await;
    let mut spec = create_child_spec_sync("missing".to_string(), RestartPolicy::Permanent);
    spec.start_fn =
        Arc::new(|| Box::pin(async { Err(ActorError::ClassNotRegistered("ghost".to_string())) }));

    let outcome = supervisor.add_child(spec).await;

    assert!(
        matches!(&outcome, Err(SupervisorError::ActorClassNotRegistered(class)) if class == "ghost"),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_replacement_whose_class_is_gone_is_reported_with_the_fixed_class_reason() {
    let (supervisor, mut events) =
        create_test_supervisor("parent".to_string(), one_for_one_budget(5)).await;
    let mut spec = create_child_spec_sync("vanishing".to_string(), RestartPolicy::Permanent);
    let first_start = spec.start_fn.clone();
    let starts = Arc::new(AtomicUsize::new(0));
    spec.start_fn = Arc::new(move || {
        if starts.fetch_add(1, Ordering::SeqCst) == 0 {
            first_start()
        } else {
            Box::pin(async { Err(ActorError::ClassNotRegistered("ghost".to_string())) })
        }
    });
    supervisor.add_child(spec).await.unwrap();
    let id = test_actor_id("vanishing");
    while events.try_recv().is_ok() {}

    let outcome = supervisor
        .handle_failure(&id, "boom".to_string(), None)
        .await;

    assert!(
        matches!(outcome, Err(SupervisorError::ActorClassNotRegistered(_))),
        "{outcome:?}"
    );
    let mut reason = None;
    while let Ok(event) = events.try_recv() {
        if event.event_type == SupervisorEventType::SupervisorEventChildRestartFailed as i32 {
            reason = Some(event.reason);
        }
    }
    assert_eq!(
        reason.as_deref(),
        Some(crate::supervisor::restart::child_restart::REPLACEMENT_CLASS_NOT_REGISTERED)
    );
}

/// Counts the graceful stops it was given, to tell them from an abort.
struct CountsTerminate(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl Actor for CountsTerminate {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("CountsTerminate".to_string())
    }
}

#[tokio::test]
async fn a_group_restart_stops_a_healthy_sibling_gracefully_not_by_abort() {
    let (supervisor, _events) = create_test_supervisor("sup".to_string(), one_for_all(5)).await;
    let terminated = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&terminated);
    supervisor
        .add_child(create_child_spec_with(
            "healthy".to_string(),
            RestartPolicy::Permanent,
            move || Box::new(CountsTerminate(Arc::clone(&counter))),
        ))
        .await
        .unwrap();
    supervisor
        .add_child(create_child_spec_sync(
            "failing".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();

    supervisor
        .handle_failure(&test_actor_id("failing"), "boom".to_string(), None)
        .await
        .unwrap();

    assert_eq!(
        terminated.load(Ordering::SeqCst),
        1,
        "the sibling's terminate hook ran"
    );
    assert_eq!(restart_count(&supervisor, "healthy").await, Some(1));
}

#[tokio::test]
async fn stopping_a_temporary_sibling_in_a_group_restart_does_not_latch_the_supervisor_failed() {
    let (supervisor, _events) = create_test_supervisor("sup".to_string(), one_for_all(5)).await;
    for (name, policy) in [
        ("temporary", RestartPolicy::Temporary),
        ("failing", RestartPolicy::Permanent),
    ] {
        supervisor
            .add_child(create_child_spec_sync(name.to_string(), policy))
            .await
            .unwrap();
    }

    supervisor
        .handle_failure(
            &test_actor_id("failing"),
            "boom".to_string(),
            Some(ExitReason::Error("boom".into())),
        )
        .await
        .unwrap();

    assert!(
        !*supervisor.failure().borrow(),
        "a temporary child that was stopped on purpose is not a lost restart"
    );
}
