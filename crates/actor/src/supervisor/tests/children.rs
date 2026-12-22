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

//! Tests of adding, removing and listing children.

use std::sync::Arc;

use super::common::{create_child_spec_sync, create_test_supervisor, next_event, test_actor_id};
use crate::supervisor::{RestartPolicy, SupervisionStrategy, SupervisorBuilder, SupervisorError};
use crate::ActorId;
use plexspaces_proto::actor::v1::SupervisorErrorCode;

#[tokio::test]
async fn test_supervisor_creation() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add a child
    let spec = create_child_spec_sync("test-child".to_string(), RestartPolicy::Permanent);

    let actor_ref = supervisor.add_child(spec).await.unwrap();
    assert_eq!(actor_ref.id(), &test_actor_id("test-child"));

    // Check event
    if let Some(event) = next_event(&mut event_rx).await {
        assert_eq!(
            event.event_type,
            plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildStarted
                as i32
        );
        assert_eq!(
            ActorId::from(event.actor_id.clone()),
            test_actor_id("test-child")
        );
    }
}

#[tokio::test]
async fn test_supervisor_builder() {
    let spec = create_child_spec_sync("worker-1".to_string(), RestartPolicy::Transient);
    let (_supervisor, _event_rx) = SupervisorBuilder::new(test_actor_id("root"))
        .with_strategy(SupervisionStrategy::OneForAll {
            max_restarts: 5,
            within_seconds: 30,
        })
        .add_child(spec)
        .build(
            Arc::new(crate::ActorRegistry::new(
                "test-node".to_string(),
                crate::in_memory_object_registry().await,
                Arc::new(crate::NoMetricScopes),
            )),
            Arc::new(plexspaces_facet::FacetRegistry::new()),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_remove_child() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add a child
    let spec = create_child_spec_sync("removable-child".to_string(), RestartPolicy::Permanent);

    supervisor.add_child(spec).await.unwrap();
    let _ = next_event(&mut event_rx).await; // Consume ChildStarted event

    // Remove the child
    supervisor
        .remove_child(&test_actor_id("removable-child"))
        .await
        .unwrap();

    // Check event
    if let Some(event) = next_event(&mut event_rx).await {
        assert_eq!(
            event.event_type,
            plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildStopped
                as i32
        );
        assert_eq!(
            ActorId::from(event.actor_id.clone()),
            test_actor_id("removable-child")
        );
    }
}

#[tokio::test]
async fn test_remove_nonexistent_child() {
    let (supervisor, _event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Try to remove a child that doesn't exist
    let result = supervisor.remove_child(&test_actor_id("nonexistent")).await;
    match result.unwrap_err() {
        SupervisorError::ChildNotFound(_) => (),
        _ => panic!("Expected ChildNotFound error"),
    }
}

#[tokio::test]
async fn test_supervisor_stats() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 5,
            within_seconds: 60,
        },
    )
    .await;

    let spec = create_child_spec_sync("stats-child".to_string(), RestartPolicy::Permanent);

    supervisor.add_child(spec).await.unwrap();
    let _ = next_event(&mut event_rx).await; // ChildStarted

    // Trigger a failure and restart
    supervisor
        .handle_failure(
            &test_actor_id("stats-child"),
            "test error".to_string(),
            None, // Will be parsed from reason string
        )
        .await
        .unwrap();

    let _ = next_event(&mut event_rx).await; // ChildFailed
    let _ = next_event(&mut event_rx).await; // ChildRestarted

    // Check stats
    let stats = supervisor.stats().await;
    assert_eq!(stats.total_restarts, 1);
    assert_eq!(stats.successful_restarts, 1);
    assert_eq!(stats.failed_restarts, 0);
    assert_eq!(stats.failure_patterns.get("EXIT_REASON_ERROR"), Some(&1));
    assert_eq!(
        stats.failure_patterns.len(),
        1,
        "the reason text is not a key"
    );
}

#[tokio::test]
async fn test_with_parent_supervisor() {
    let (parent, _parent_rx) = create_test_supervisor(
        "parent-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    let (mut child_supervisor, _child_rx) = create_test_supervisor(
        "child-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    child_supervisor = child_supervisor.with_parent(&parent);

    // Verify parent is set (we can't directly access it due to privacy, but test compiles)
    let strategy = child_supervisor.strategy.read().await.clone();
    match strategy {
        SupervisionStrategy::OneForOne {
            max_restarts,
            within_seconds,
        } => {
            assert_eq!(max_restarts, 3);
            assert_eq!(within_seconds, 60);
        }
        _ => panic!("Wrong strategy type"),
    }
}

/// A supervised child whose task ends on its own is unregistered by the registry's watcher, so
/// its registry entry and active gauge do not leak; a stop by the supervisor is not repeated.
#[tokio::test]
async fn a_supervised_child_that_stops_on_its_own_is_unregistered() {
    use crate::{RequestContext, RequestContextExt};
    use plexspaces_proto::actor_lifecycle_event::EventType;

    let registry = Arc::new(crate::ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let mut events = registry
        .subscribe_lifecycle_events(&RequestContext::system_admin())
        .unwrap()
        .events;
    let (supervisor, _supervisor_events) = crate::supervisor::Supervisor::new(
        test_actor_id("watching-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        Arc::clone(&registry),
        Arc::new(plexspaces_facet::FacetRegistry::new()),
    );
    let child = test_actor_id("self-ending");
    let actor_ref = supervisor
        .add_child(create_child_spec_sync(
            "self-ending".to_string(),
            RestartPolicy::Temporary,
        ))
        .await
        .unwrap();
    let scope = RequestContext::new_without_auth(
        actor_ref.tenant_id().to_string(),
        actor_ref.namespace().to_string(),
    );
    assert!(registry.lookup_actor(&scope, &child).await.is_some());

    // Ending the actor through its state handle is not a supervisor stop.
    registry
        .get_actor_instance(&scope, &child)
        .await
        .unwrap()
        .stop_actor()
        .await
        .unwrap();
    let terminated = async {
        loop {
            let event = events.recv().await.expect("lifecycle event");
            if event.actor_id == child.to_string()
                && matches!(event.event_type, Some(EventType::Terminated(_)))
            {
                break;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), terminated)
        .await
        .expect("the watcher announces the termination");

    // The event is published after the cleanup, so the actor is already gone.
    assert!(registry.lookup_actor(&scope, &child).await.is_none());
}

#[tokio::test]
async fn a_child_over_the_tenant_actor_cap_is_refused_with_the_typed_limit_and_leaves_no_trace() {
    let (supervisor, _events, _registry) = super::common::create_capped_supervisor(
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        1,
    )
    .await;
    supervisor
        .add_child(create_child_spec_sync(
            "first".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();

    let refused = supervisor
        .add_child(create_child_spec_sync(
            "second".to_string(),
            RestartPolicy::Permanent,
        ))
        .await;

    assert!(
        matches!(
            refused,
            Err(SupervisorError::ActorLimitReached(
                "the actor limit of the tenant is reached"
            ))
        ),
        "{refused:?}"
    );
    assert!(!supervisor
        .children
        .read()
        .await
        .contains_key(&test_actor_id("second")));
}

/// What the probe facets record, shared with the test.
#[derive(Default)]
struct Probe {
    attached: std::sync::atomic::AtomicUsize,
    detached: std::sync::atomic::AtomicUsize,
    /// While set, the factory cannot create a probe facet.
    creation_fails: std::sync::atomic::AtomicBool,
}

/// A facet that counts how often the supervisor attaches and detaches it.
struct ProbeFacet {
    probe: Arc<Probe>,
}

#[async_trait::async_trait]
impl plexspaces_facet::Facet for ProbeFacet {
    fn facet_type(&self) -> &str {
        "probe"
    }

    fn get_config(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    fn get_priority(&self) -> i32 {
        50
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        _config: serde_json::Value,
    ) -> Result<(), plexspaces_facet::FacetError> {
        self.probe
            .attached
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), plexspaces_facet::FacetError> {
        self.probe
            .detached
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

struct ProbeFacetFactory {
    probe: Arc<Probe>,
}

#[async_trait::async_trait]
impl plexspaces_facet::FacetFactory for ProbeFacetFactory {
    async fn create(
        &self,
        _config: serde_json::Value,
    ) -> Result<Box<dyn plexspaces_facet::Facet>, plexspaces_facet::FacetError> {
        if self
            .probe
            .creation_fails
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(plexspaces_facet::FacetError::ConfigurationError(
                "storage down".into(),
            ));
        }
        Ok(Box::new(ProbeFacet {
            probe: Arc::clone(&self.probe),
        }))
    }

    fn metadata(&self) -> plexspaces_facet::FacetMetadata {
        plexspaces_facet::FacetMetadata {
            facet_type: "probe".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority: 50,
        }
    }
}

/// A facet whose attach always fails.
struct FailingAttachFacet;

#[async_trait::async_trait]
impl plexspaces_facet::Facet for FailingAttachFacet {
    fn facet_type(&self) -> &str {
        "failing"
    }

    fn get_config(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    fn get_priority(&self) -> i32 {
        60
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        _config: serde_json::Value,
    ) -> Result<(), plexspaces_facet::FacetError> {
        Err(plexspaces_facet::FacetError::AttachmentFailed(
            "boom".to_string(),
        ))
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), plexspaces_facet::FacetError> {
        Ok(())
    }
}

struct FailingAttachFactory;

#[async_trait::async_trait]
impl plexspaces_facet::FacetFactory for FailingAttachFactory {
    async fn create(
        &self,
        _config: serde_json::Value,
    ) -> Result<Box<dyn plexspaces_facet::Facet>, plexspaces_facet::FacetError> {
        Ok(Box::new(FailingAttachFacet))
    }

    fn metadata(&self) -> plexspaces_facet::FacetMetadata {
        plexspaces_facet::FacetMetadata {
            facet_type: "failing".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority: 60,
        }
    }
}

/// A supervisor whose facet registry knows `probe` (recorded in the returned [`Probe`]) and
/// `failing` (attach always fails).
async fn supervisor_with_probe_facet() -> (crate::supervisor::Supervisor, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let mut facets = plexspaces_facet::FacetRegistry::new();
    facets.register(
        "probe".to_string(),
        Arc::new(ProbeFacetFactory {
            probe: Arc::clone(&probe),
        }),
    );
    facets.register("failing".to_string(), Arc::new(FailingAttachFactory));
    let registry = Arc::new(crate::ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let (supervisor, _events) = crate::supervisor::Supervisor::new(
        test_actor_id("faceted-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        registry,
        Arc::new(facets),
    );
    (supervisor, probe)
}

fn probe_proto_facet() -> plexspaces_proto::common::v1::Facet {
    plexspaces_proto::common::v1::Facet {
        r#type: "probe".to_string(),
        config: Default::default(),
        priority: 50,
        state: Default::default(),
        metadata: None,
    }
}

#[tokio::test]
async fn a_child_added_with_declared_facets_gets_them_once_before_it_starts() {
    let (supervisor, probe) = supervisor_with_probe_facet().await;
    let spec = create_child_spec_sync("faceted".to_string(), RestartPolicy::Permanent)
        .with_facet(probe_proto_facet());

    supervisor.add_child(spec).await.unwrap();

    assert_eq!(probe.attached.load(std::sync::atomic::Ordering::SeqCst), 1);
    let child = test_actor_id("faceted");
    let actor = supervisor.children.read().await[&child].actor.clone();
    assert_eq!(
        actor.read().await.list_facets().await,
        vec!["probe".to_string()]
    );
}

#[tokio::test]
async fn a_restarted_child_gets_its_declared_facets_exactly_once() {
    let (supervisor, probe) = supervisor_with_probe_facet().await;
    let spec = create_child_spec_sync("faceted".to_string(), RestartPolicy::Permanent)
        .with_facet(probe_proto_facet());
    supervisor.add_child(spec).await.unwrap();

    supervisor
        .handle_failure(&test_actor_id("faceted"), "crash".to_string(), None)
        .await
        .unwrap();

    // One attach per instance: the first start, then the replacement.
    assert_eq!(probe.attached.load(std::sync::atomic::Ordering::SeqCst), 2);
    let actor = supervisor.children.read().await[&test_actor_id("faceted")]
        .actor
        .clone();
    assert_eq!(
        actor.read().await.list_facets().await,
        vec!["probe".to_string()]
    );
}

fn one_for_one() -> SupervisionStrategy {
    SupervisionStrategy::OneForOne {
        max_restarts: 3,
        within_seconds: 60,
    }
}

#[tokio::test]
async fn a_child_with_an_identity_already_in_the_tree_is_refused_and_the_first_keeps_running() {
    let (supervisor, _events) = create_test_supervisor("dup".to_string(), one_for_one()).await;
    supervisor
        .add_child(create_child_spec_sync(
            "twin".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();

    let refused = supervisor
        .add_child(create_child_spec_sync(
            "twin".to_string(),
            RestartPolicy::Permanent,
        ))
        .await;

    assert!(
        matches!(refused, Err(SupervisorError::ConfigError(_))),
        "{refused:?}"
    );
    assert!(supervisor
        .children
        .read()
        .await
        .contains_key(&test_actor_id("twin")));
}

#[tokio::test]
async fn a_second_child_supervisor_with_the_same_id_is_refused() {
    let (parent, _parent_events) =
        create_test_supervisor("parent".to_string(), one_for_one()).await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (child, child_events) =
            create_test_supervisor("nested".to_string(), one_for_one()).await;
        ids.push(
            parent
                .add_supervisor_child(
                    child,
                    child_events,
                    plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
                    RestartPolicy::Permanent,
                    None,
                )
                .await,
        );
    }

    assert!(ids[0].is_ok());
    assert!(
        matches!(ids[1], Err(SupervisorError::ConfigError(_))),
        "{:?}",
        ids[1]
    );
    assert_eq!(parent.child_supervisors.read().await.len(), 1);
}

#[tokio::test]
async fn nothing_is_added_to_a_supervisor_that_has_shut_down() {
    let (mut supervisor, _events) =
        create_test_supervisor("closing".to_string(), one_for_one()).await;
    supervisor.shutdown().await.unwrap();

    let refused = supervisor
        .add_child(create_child_spec_sync(
            "late".to_string(),
            RestartPolicy::Permanent,
        ))
        .await;

    assert!(
        matches!(refused, Err(SupervisorError::ActorCreationFailed(_))),
        "{refused:?}"
    );
    assert!(supervisor.children.read().await.is_empty());
}

#[tokio::test]
async fn removing_a_child_supervisor_that_is_busy_reports_it_instead_of_skipping_the_stop() {
    let (parent, _parent_events) =
        create_test_supervisor("parent".to_string(), one_for_one()).await;
    let (child, child_events) = create_test_supervisor("busy".to_string(), one_for_one()).await;
    let child_label = child.id.clone();
    parent
        .add_supervisor_child(
            child,
            child_events,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::Permanent,
            Some(50),
        )
        .await
        .unwrap();
    let held = Arc::clone(&parent.child_supervisors.read().await[&child_label].supervisor);
    let _in_use = held.write().await;

    let removed = parent.remove_supervisor_child(&child_label).await;

    assert!(
        matches!(
            removed,
            Err(SupervisorError::ShutdownTaskFailed(
                crate::supervisor::StopTaskFailure::SupervisorBusy
            ))
        ),
        "{removed:?}"
    );
}

/// The scope the test children register under (their actor context).
fn child_scope() -> crate::RequestContext {
    use crate::RequestContextExt;
    crate::RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string())
}

fn facet_of_type(facet_type: &str) -> plexspaces_proto::common::v1::Facet {
    plexspaces_proto::common::v1::Facet {
        r#type: facet_type.to_string(),
        ..probe_proto_facet()
    }
}

#[tokio::test]
async fn a_child_declaring_an_unknown_facet_type_is_refused_and_never_registered() {
    let (supervisor, _probe) = supervisor_with_probe_facet().await;
    let spec = create_child_spec_sync("faceted".to_string(), RestartPolicy::Permanent)
        .with_facet(facet_of_type("missing"));

    let refused = supervisor.add_child(spec).await;

    assert!(
        matches!(&refused, Err(SupervisorError::FacetFailed(t)) if t == "missing"),
        "{refused:?}"
    );
    assert_eq!(
        refused.unwrap_err().code(),
        SupervisorErrorCode::SupervisorErrorFacetFailed
    );
    assert!(supervisor.children.read().await.is_empty());
}

#[tokio::test]
async fn a_facet_that_fails_to_attach_refuses_the_child_and_detaches_the_attached_ones() {
    let (supervisor, probe) = supervisor_with_probe_facet().await;
    let spec = create_child_spec_sync("faceted".to_string(), RestartPolicy::Permanent)
        .with_facet(probe_proto_facet())
        .with_facet(facet_of_type("failing"));

    let refused = supervisor.add_child(spec).await;

    assert!(
        matches!(&refused, Err(SupervisorError::FacetFailed(t)) if t == "failing"),
        "{refused:?}"
    );
    assert_eq!(probe.attached.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        probe.detached.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "undone"
    );
    assert!(supervisor.children.read().await.is_empty());
    assert!(
        supervisor
            .actor_registry
            .lookup_actor(&child_scope(), &test_actor_id("faceted"))
            .await
            .is_none(),
        "nothing was registered"
    );
}

#[tokio::test]
async fn a_restart_whose_facet_cannot_be_created_is_a_failed_replacement() {
    let (supervisor, probe) = supervisor_with_probe_facet().await;
    let id = test_actor_id("faceted");
    supervisor
        .add_child(
            create_child_spec_sync("faceted".to_string(), RestartPolicy::Permanent)
                .with_facet(probe_proto_facet()),
        )
        .await
        .unwrap();
    probe
        .creation_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let outcome = supervisor
        .handle_failure(&id, "crash".to_string(), None)
        .await;

    assert!(
        matches!(&outcome, Err(SupervisorError::FacetFailed(t)) if t == "probe"),
        "{outcome:?}"
    );
    let stats = supervisor.stats().await;
    assert_eq!((stats.failed_restarts, stats.successful_restarts), (1, 0));
}

#[tokio::test]
async fn restart_child_replaces_the_instance_with_its_facets_once_and_spares_the_budget() {
    let (supervisor, probe) = supervisor_with_probe_facet().await;
    let id = test_actor_id("faceted");
    supervisor
        .add_child(
            create_child_spec_sync("faceted".to_string(), RestartPolicy::Permanent)
                .with_facet(probe_proto_facet()),
        )
        .await
        .unwrap();

    supervisor.restart_child(&id).await.unwrap();

    assert_eq!(probe.attached.load(std::sync::atomic::Ordering::SeqCst), 2);
    let children = supervisor.children.read().await;
    assert_eq!(children[&id].restart_count, 1);
    assert!(
        children[&id].restart_timestamps.is_empty(),
        "a requested restart is not a failure"
    );
    drop(children);
    let missing = supervisor.restart_child(&test_actor_id("absent")).await;
    assert!(
        matches!(missing, Err(SupervisorError::ChildNotFound(_))),
        "{missing:?}"
    );
}

#[tokio::test]
async fn start_child_and_delete_child_go_through_add_child_and_remove_child() {
    let (supervisor, probe) = supervisor_with_probe_facet().await;
    let spec = create_child_spec_sync("dynamic".to_string(), RestartPolicy::Permanent)
        .with_facet(probe_proto_facet());

    let id = supervisor.start_child(spec).await.unwrap();

    assert_eq!(id, test_actor_id("dynamic"));
    assert_eq!(probe.attached.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(
        supervisor
            .actor_registry
            .lookup_actor(&child_scope(), &id)
            .await
            .is_some(),
        "registered like any child"
    );
    supervisor.delete_child(&id).await.unwrap();
    assert!(supervisor.children.read().await.is_empty());
}

#[tokio::test]
async fn a_tree_dropped_without_stop_is_freed() {
    let (parent, _parent_events) =
        create_test_supervisor("parent".to_string(), one_for_one()).await;
    let (child, child_events) = create_test_supervisor("nested".to_string(), one_for_one()).await;
    parent
        .add_supervisor_child(
            child,
            child_events,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::Permanent,
            None,
        )
        .await
        .unwrap();
    let nested = Arc::clone(
        &parent
            .child_supervisors
            .read()
            .await
            .values()
            .next()
            .unwrap()
            .supervisor,
    );
    let (parent_state, nested_state) = (
        Arc::downgrade(&parent.inner),
        Arc::downgrade(&nested.read().await.inner),
    );
    drop(nested);

    drop(parent);

    assert!(
        parent_state.upgrade().is_none(),
        "the parent is not kept alive by its child"
    );
    assert!(
        nested_state.upgrade().is_none(),
        "nor the child by the parent"
    );
}

#[tokio::test]
async fn a_childspec_lookup_by_a_non_canonical_id_finds_nothing_and_does_not_panic() {
    let (supervisor, _events) = create_test_supervisor("sup".to_string(), one_for_one()).await;

    assert!(supervisor
        .get_childspec("not a canonical id")
        .await
        .is_none());
}

#[tokio::test]
async fn the_childspec_of_a_nested_supervisor_carries_its_own_id() {
    let (parent, _parent_events) =
        create_test_supervisor("parent".to_string(), one_for_one()).await;
    let (child, child_events) = create_test_supervisor("nested".to_string(), one_for_one()).await;
    parent
        .add_supervisor_child(
            child,
            child_events,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::Permanent,
            None,
        )
        .await
        .unwrap();

    let spec = parent
        .get_childspec(&test_actor_id("nested"))
        .await
        .expect("a nested supervisor");

    assert_eq!(spec.actor_id, test_actor_id("nested"));
}

/// An actor whose `init` fails, so its start is refused after its facets were attached.
struct FailsToInit;

#[async_trait::async_trait]
impl crate::Actor for FailsToInit {
    async fn init(&mut self, _ctx: &crate::ActorContext) -> Result<(), crate::ActorError> {
        Err(crate::ActorError::InvalidState("init failed".to_string()))
    }

    async fn handle_message(
        &mut self,
        _ctx: &crate::ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::Custom("FailsToInit".to_string())
    }
}

#[tokio::test]
async fn a_child_whose_init_fails_has_its_facets_detached_and_is_not_registered() {
    let (supervisor, probe) = supervisor_with_probe_facet().await;
    let spec = super::common::create_child_spec_with(
        "broken".to_string(),
        RestartPolicy::Permanent,
        || Box::new(FailsToInit),
    )
    .with_facet(probe_proto_facet());

    let refused = supervisor.add_child(spec).await;

    assert!(
        matches!(refused, Err(SupervisorError::ActorCreationFailed(_))),
        "{refused:?}"
    );
    assert_eq!(probe.attached.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        probe.detached.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "undone"
    );
    assert!(supervisor.children.read().await.is_empty());
}

#[tokio::test]
async fn a_caller_that_gives_up_on_add_child_does_not_strand_the_started_child() {
    let (supervisor, mut events) = create_test_supervisor(
        "parent".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let mut spec = create_child_spec_sync("late".to_string(), RestartPolicy::Permanent);
    let first_start = spec.start_fn.clone();
    let (entered, gate) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (entered_in, gate_in) = (Arc::clone(&entered), Arc::clone(&gate));
    spec.start_fn = Arc::new(move || {
        let (entered, gate, start) = (Arc::clone(&entered_in), Arc::clone(&gate_in), first_start());
        Box::pin(async move {
            entered.notify_one();
            gate.notified().await;
            start.await
        })
    });
    let caller = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.add_child(spec).await }
    });

    entered.notified().await;
    caller.abort();
    gate.notify_one();

    // The child still lands in the supervisor: the start was not cancelled with its caller.
    let started = tokio::time::timeout(std::time::Duration::from_secs(30), next_event(&mut events))
        .await
        .expect("the child starts");
    assert_eq!(
        started.expect("an event").event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildStarted as i32
    );
    assert!(supervisor
        .children
        .read()
        .await
        .contains_key(&test_actor_id("late")));
}

#[tokio::test]
async fn a_child_whose_start_outlasts_a_shutdown_is_refused_and_not_left_running() {
    let (mut supervisor, _events) = create_test_supervisor(
        "closing".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let mut spec = create_child_spec_sync("late".to_string(), RestartPolicy::Permanent);
    let first_start = spec.start_fn.clone();
    let (entered, gate) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (entered_in, gate_in) = (Arc::clone(&entered), Arc::clone(&gate));
    spec.start_fn = Arc::new(move || {
        let (entered, gate, start) = (Arc::clone(&entered_in), Arc::clone(&gate_in), first_start());
        Box::pin(async move {
            entered.notify_one();
            gate.notified().await;
            start.await
        })
    });
    let adding = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.add_child(spec).await }
    });

    entered.notified().await;
    supervisor.shutdown().await.unwrap();
    gate.notify_one();

    let added = adding.await.unwrap();
    assert!(
        matches!(added, Err(SupervisorError::ActorCreationFailed(_))),
        "a shutdown that began during the start refuses the child: {added:?}"
    );
    assert!(
        supervisor.children.read().await.is_empty(),
        "no child is left running that nobody will stop"
    );
}

#[tokio::test]
async fn a_child_supervisors_backoff_follows_the_restarts_inside_the_window() {
    use std::time::Duration;
    let (parent, _parent_events) =
        create_test_supervisor("parent".to_string(), one_for_one()).await;
    let (child, child_events) = create_test_supervisor("nested".to_string(), one_for_one()).await;
    let child_id = child.id.clone();
    parent
        .add_supervisor_child(
            child,
            child_events,
            plexspaces_proto::supervision::v1::EventPropagation::EventPropagationNone,
            RestartPolicy::ExponentialBackoff {
                initial_delay_ms: 1_000,
                max_delay_ms: 60_000,
                factor: 2.0,
            },
            None,
        )
        .await
        .unwrap();
    // Paused after setup: the backoff sleeps run on virtual time, so each wait is exact.
    tokio::time::pause();

    let mut waits = Vec::new();
    for _ in 0..3 {
        let before = tokio::time::Instant::now();
        parent.restart_supervisor(&child_id, 10, 30).await.unwrap();
        waits.push(before.elapsed());
    }
    // The timer rounds a sleep up to the next millisecond.
    let near = |wait: Duration, secs: u64| {
        wait >= Duration::from_secs(secs)
            && wait < Duration::from_secs(secs) + Duration::from_millis(5)
    };
    assert!(
        near(waits[0], 1) && near(waits[1], 2) && near(waits[2], 4),
        "each restart inside the window doubles the wait: {waits:?}"
    );

    // The window passes: the earlier restarts no longer count, so the wait starts over.
    tokio::time::advance(Duration::from_secs(31)).await;
    let before = tokio::time::Instant::now();
    parent.restart_supervisor(&child_id, 10, 30).await.unwrap();
    assert!(
        near(before.elapsed(), 1),
        "the wait starts over: {:?}",
        before.elapsed()
    );
}

#[tokio::test]
async fn the_reference_from_add_child_still_reaches_the_actor_after_a_restart() {
    use crate::{RequestContext, RequestContextExt};
    let (supervisor, _events) = create_test_supervisor(
        "routed".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let spec = create_child_spec_sync("worker".to_string(), RestartPolicy::Permanent);
    let actor_ref = supervisor.add_child(spec).await.unwrap();
    supervisor
        .handle_failure(&test_actor_id("worker"), "boom".to_string(), None)
        .await
        .unwrap();

    // A reference bound to the first mailbox would still accept this and drop it unseen.
    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
    let delivered = actor_ref
        .tell(
            &ctx,
            plexspaces_proto::common::v1::Message {
                id: ulid::Ulid::new().to_string(),
                message_type: "cast".to_string(),
                ..Default::default()
            },
        )
        .await;

    assert!(delivered.is_ok(), "{delivered:?}");
    let live = supervisor.children.read().await[&test_actor_id("worker")]
        .actor
        .clone();
    let enqueued = live.read().await.mailbox().get_stats().total_enqueued;
    assert_eq!(
        enqueued, 1,
        "the message reached the restarted actor's mailbox"
    );
}

/// A copy of `spec` whose start function fails while `fail` is set.
fn failing_while(
    mut spec: crate::ChildSpec,
    fail: Arc<std::sync::atomic::AtomicBool>,
) -> crate::ChildSpec {
    let inner = Arc::clone(&spec.start_fn);
    spec.start_fn = Arc::new(move || {
        if fail.load(std::sync::atomic::Ordering::SeqCst) {
            Box::pin(async { Err(crate::ActorError::InvalidState("start refused".to_string())) })
        } else {
            inner()
        }
    });
    spec
}

#[tokio::test]
async fn a_rebuild_that_fails_midway_keeps_every_spec_for_the_next_rebuild() {
    let (supervisor, _events) = create_test_supervisor("rebuilt".to_string(), one_for_one()).await;
    let refuse_second = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for name in ["first", "second", "third"] {
        let mut spec = create_child_spec_sync(name.to_string(), RestartPolicy::Permanent);
        if name == "second" {
            spec = failing_while(spec, Arc::clone(&refuse_second));
        }
        supervisor.add_child(spec).await.unwrap();
    }

    refuse_second.store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = supervisor.rebuild_subtree().await;
    assert!(
        matches!(refused, Err(SupervisorError::ActorCreationFailed(_))),
        "the second child cannot start: {refused:?}"
    );
    refuse_second.store(false, std::sync::atomic::Ordering::SeqCst);
    supervisor
        .rebuild_subtree()
        .await
        .expect("the second child starts now");

    let running: Vec<_> = supervisor.children.read().await.keys().cloned().collect();
    assert_eq!(
        running,
        vec![
            test_actor_id("first"),
            test_actor_id("second"),
            test_actor_id("third")
        ],
        "a failed rebuild must not forget the specs it did not reach"
    );
}

/// An actor that closes its channel when it is dropped, which happens once nothing holds it
/// any more: neither its loop task nor a supervisor entry.
struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

#[async_trait::async_trait]
impl crate::Actor for DropSignal {
    async fn handle_message(
        &mut self,
        _ctx: &crate::ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::Custom("DropSignal".to_string())
    }
}

#[tokio::test]
async fn a_child_refused_at_registration_does_not_keep_its_loop_task_running() {
    let (supervisor, _events, _registry) = super::common::create_capped_supervisor(
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        1,
    )
    .await;
    supervisor
        .add_child(create_child_spec_sync(
            "first".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
    let dropped_tx = std::sync::Mutex::new(Some(dropped_tx));
    let spec = super::common::create_child_spec_with(
        "second".to_string(),
        RestartPolicy::Permanent,
        move || Box::new(DropSignal(dropped_tx.lock().unwrap().take())),
    );

    let refused = supervisor.add_child(spec).await;

    assert!(
        matches!(refused, Err(SupervisorError::ActorLimitReached(_))),
        "{refused:?}"
    );
    // The sender is dropped only when the actor is: a leaked loop task still owns it.
    tokio::time::timeout(std::time::Duration::from_secs(30), dropped_rx)
        .await
        .expect("the refused child's loop task ended")
        .expect_err("nothing was ever sent");
}

#[tokio::test(start_paused = true)]
async fn a_remove_child_call_that_is_given_up_on_still_stops_the_child() {
    use crate::{RequestContext, RequestContextExt};
    use std::time::Duration;
    // No I/O in the registry, so the paused clock only moves when the test waits.
    let (supervisor, _events) = super::common::create_test_supervisor_with(
        "sup".to_string(),
        one_for_one(),
        std::sync::Arc::new(plexspaces_test_utils::faulty_object_registry::NullObjectRegistry),
    );
    supervisor
        .add_child(super::common::hung_child_spec("hung"))
        .await
        .unwrap();
    let id = test_actor_id("hung");
    let scope = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
    assert!(supervisor
        .actor_registry
        .lookup_actor(&scope, &id)
        .await
        .is_some());
    super::common::wait_until_active(&supervisor, &id).await;

    // The caller gives up while the child's graceful stop is still waiting.
    let given_up = tokio::time::timeout(Duration::from_secs(1), supervisor.remove_child(&id)).await;
    given_up.expect_err("the hung child is still stopping: the caller timed out");
    // The stop runs to its deadline on its own.
    // Waits on the paused clock for the detached stop; the bound only guards a hang.
    tokio::time::timeout(Duration::from_secs(300), async {
        while supervisor
            .actor_registry
            .lookup_actor(&scope, &id)
            .await
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("a removal nobody awaits any more must still end with the child stopped");
}

#[tokio::test(start_paused = true)]
async fn a_restart_that_is_given_up_on_still_retires_the_old_instance() {
    use std::time::Duration;
    // No I/O in the registry, so the paused clock only moves when the test waits.
    let (supervisor, _events) = super::common::create_test_supervisor_with(
        "sup".to_string(),
        one_for_one(),
        std::sync::Arc::new(plexspaces_test_utils::faulty_object_registry::NullObjectRegistry),
    );
    supervisor
        .add_child(super::common::hung_child_spec("hung"))
        .await
        .unwrap();
    let id = test_actor_id("hung");
    let old = supervisor.children.read().await[&id]
        .handle
        .clone()
        .expect("running");
    super::common::wait_until_active(&supervisor, &id).await;

    // Whether the retirement finishes within the second depends on how far the loop got before
    // the abort, so the outcome is not asserted; only that nothing outlives the abandoned call.
    let _ = tokio::time::timeout(Duration::from_secs(1), supervisor.restart_child(&id)).await;
    tokio::time::timeout(Duration::from_secs(300), async {
        while !old.is_finished() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the old instance must not outlive an abandoned restart");
}
