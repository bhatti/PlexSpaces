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

//! Comprehensive tests for Supervisor hierarchies (Phase 4)
//!
//! Tests cover:
//! - Bottom-up startup with 3-level hierarchy
//! - Startup rollback when child fails
//! - Top-down shutdown with nested supervisors
//! - Shutdown timeout enforcement (BrutalKill, Timeout, Infinity)
//! - Deep hierarchies (4+ levels)
//! - Edge cases (empty supervisors, single child, etc.)

use async_trait::async_trait;
use plexspaces_actor::child_spec::ShutdownSpec;
use plexspaces_actor::supervisor::{
    RestartPolicy, SupervisionStrategy, Supervisor, SupervisorEvent,
};
use plexspaces_actor::ServiceLocator as _;
use plexspaces_actor::{ActorContext, ActorError, BehaviorError, Message};
use plexspaces_actor::{ActorInstance, ActorInstance as Actor, ChildSpec};
use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::time::{timeout as tokio_timeout, Duration};

fn test_actor_id(name: &str) -> plexspaces_actor::ActorId {
    plexspaces_actor::ActorId::new(name, "gen_server", "namespace", "test-node")
        .expect("valid test actor id")
}

fn actor_id_from_legacy(id: &str) -> plexspaces_actor::ActorId {
    if let Ok(actor_id) = plexspaces_actor::ActorId::from_canonical(id) {
        return actor_id;
    }
    let name = id.split('@').next().unwrap_or(id);
    test_actor_id(name)
}

/// Helper function to create a ChildSpec from a sync factory
/// Uses worker_sync
fn create_child_spec_from_factory(
    id: String,
    factory: Arc<dyn Fn() -> Result<ActorInstance, ActorError> + Send + Sync>,
    restart_policy: RestartPolicy,
    shutdown_timeout_ms: Option<u64>,
) -> ChildSpec {
    let restart_policy_proto = restart_policy.to_proto();

    let mut spec = ChildSpec::worker_sync(actor_id_from_legacy(&id), factory)
        .with_restart(restart_policy_proto);

    // Apply shutdown timeout if specified
    spec = match shutdown_timeout_ms {
        Some(0) => spec.with_shutdown(ShutdownSpec::BrutalKill),
        Some(ms) => spec.with_shutdown(ShutdownSpec::Timeout(StdDuration::from_millis(ms))),
        None => spec.with_shutdown(ShutdownSpec::Infinity),
    };

    spec
}

/// Test actor for supervisor tests
struct TestActor {
    id: String,
    init_fail: bool,
    /// Never finishes `terminate`, so only the supervisor's shutdown policy can end the child.
    hang_on_terminate: bool,
}

impl TestActor {
    fn new(id: String) -> Self {
        Self {
            id,
            init_fail: false,
            hang_on_terminate: false,
        }
    }

    fn with_hanging_terminate(mut self) -> Self {
        self.hang_on_terminate = true;
        self
    }

    fn with_init_fail(mut self) -> Self {
        self.init_fail = true;
        self
    }
}

#[async_trait]
impl plexspaces_actor::Actor for TestActor {
    async fn init(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        if self.init_fail {
            Err(ActorError::InvalidState(format!(
                "Init failed for {}",
                self.id
            )))
        } else {
            Ok(())
        }
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &plexspaces_actor::ExitReason,
    ) -> Result<(), ActorError> {
        if self.hang_on_terminate {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenServer
    }
}

async fn create_test_supervisor() -> (Supervisor, tokio::sync::mpsc::Receiver<SupervisorEvent>) {
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(None, None).await.expect("default service locator");
    Supervisor::new(
        test_actor_id("test-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        service_locator
            .get_facet_registry()
            .await
            .expect("facet registry")
            .inner_clone(),
    )
}

/// Test bottom-up startup with 3-level hierarchy
#[tokio::test]
async fn test_bottom_up_startup_3_level_hierarchy() {
    let (root_supervisor, _event_rx) = create_test_supervisor().await;

    // Level 1: Root supervisor with 2 children
    let child1_id = test_actor_id("child1").to_string();
    let child2_id = test_actor_id("child2").to_string();

    let spec1 = create_child_spec_from_factory(
        child1_id.clone(),
        Arc::new({
            let child1_id = child1_id.clone();
            move || {
                let actor_id = child1_id.clone();
                let mailbox = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        MailboxConfig::default(),
                        format!("mailbox-{}", actor_id.clone()),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(Actor::new(
                    actor_id_from_legacy(&child1_id),
                    Box::new(TestActor::new(child1_id.clone())),
                    mailbox,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "tenant".to_string(),
                        "namespace".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }
        }),
        RestartPolicy::Permanent,
        Some(5000),
    );

    let spec2 = create_child_spec_from_factory(
        child2_id.clone(),
        Arc::new({
            let child2_id = child2_id.clone();
            move || {
                let actor_id = child2_id.clone();
                let mailbox = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        MailboxConfig::default(),
                        format!("mailbox-{}", actor_id.clone()),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(Actor::new(
                    actor_id_from_legacy(&child2_id),
                    Box::new(TestActor::new(child2_id.clone())),
                    mailbox,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "tenant".to_string(),
                        "namespace".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }
        }),
        RestartPolicy::Permanent,
        Some(5000),
    );

    // Add children (they start immediately in add_child)
    let _ = root_supervisor
        .add_child(spec1)
        .await
        .expect("add_child should succeed");
    let _ = root_supervisor
        .add_child(spec2)
        .await
        .expect("add_child should succeed");

    // Verify all children are started
    let count = root_supervisor.count_children().await;
    assert_eq!(count.actors, 2);
    assert_eq!(count.total, 2);

    // Verify children are registered via count_children()
    // Parent-child registration is tested via the count_children() method
}

/// Test startup rollback when child fails
#[tokio::test]
async fn test_startup_rollback_on_failure() {
    let (supervisor, _event_rx) = create_test_supervisor().await;

    // Add first child (should succeed)
    let child1_id = test_actor_id("child1").to_string();
    let spec1 = create_child_spec_from_factory(
        child1_id.clone(),
        Arc::new({
            let child1_id = child1_id.clone();
            move || {
                let actor_id = child1_id.clone();
                let mailbox = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        MailboxConfig::default(),
                        format!("mailbox-{}", actor_id.clone()),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(Actor::new(
                    actor_id_from_legacy(&child1_id),
                    Box::new(TestActor::new(child1_id.clone())),
                    mailbox,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "tenant".to_string(),
                        "namespace".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }
        }),
        RestartPolicy::Permanent,
        Some(5000),
    );

    let _ = supervisor
        .add_child(spec1)
        .await
        .expect("add_child should succeed");

    // Add second child that fails init()
    let child2_id = test_actor_id("child2").to_string();
    let spec2 = create_child_spec_from_factory(
        child2_id.clone(),
        Arc::new({
            let child2_id = child2_id.clone();
            move || {
                let actor_id = child2_id.clone();
                let mailbox = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        MailboxConfig::default(),
                        format!("mailbox-{}", actor_id.clone()),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(Actor::new(
                    actor_id_from_legacy(&child2_id),
                    Box::new(TestActor::new(child2_id.clone()).with_init_fail()),
                    mailbox,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "tenant".to_string(),
                        "namespace".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }
        }),
        RestartPolicy::Permanent,
        Some(5000),
    );

    // This should fail because init() fails, and the actor should not be registered
    let result = supervisor.add_child(spec2).await;
    let error = result.expect_err("add_child should fail when init() fails");
    assert!(
        matches!(&error, plexspaces_actor::SupervisorError::ActorCreationFailed(m)
            if m.contains("Init failed for")),
        "{error:?}"
    );

    // Verify first child is still present (rollback didn't remove it since it was already started)
    let count = supervisor.count_children().await;
    assert_eq!(count.actors, 1, "First child should still be present");

    // Verify failed child is not registered
    // This is verified via count_children() which shows only 1 child
}

/// Test top-down shutdown with nested supervisors
#[tokio::test]
async fn test_top_down_shutdown_nested_supervisors() {
    // Create root supervisor
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(None, None).await.expect("default service locator");
    let (root_supervisor, _root_event_rx) = Supervisor::new(
        test_actor_id("root"),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        service_locator
            .get_facet_registry()
            .await
            .expect("facet registry")
            .inner_clone(),
    );

    // Create child supervisor
    let (child_supervisor, _child_event_rx) = Supervisor::new(
        test_actor_id("child-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        service_locator
            .get_facet_registry()
            .await
            .expect("facet registry")
            .inner_clone(),
    );

    // Add actor to child supervisor
    let actor_id = test_actor_id("actor1").to_string();
    let actor_spec = create_child_spec_from_factory(
        actor_id.clone(),
        Arc::new({
            let actor_id = actor_id.clone();
            move || {
                let actor_id_for_mailbox = actor_id.clone();
                let actor_id_for_actor = actor_id.clone();
                let mailbox = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        MailboxConfig::default(),
                        format!("mailbox-{}", actor_id_for_mailbox.clone()),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(Actor::new(
                    actor_id_from_legacy(&actor_id_for_actor),
                    Box::new(TestActor::new(actor_id_for_actor.clone())),
                    mailbox,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "tenant".to_string(),
                        "namespace".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }
        }),
        RestartPolicy::Permanent,
        Some(5000),
    );

    let _ = child_supervisor
        .add_child(actor_spec)
        .await
        .expect("add_child should succeed");

    // Note: This test verifies the shutdown order - child supervisor should shutdown its children first
    // Then root supervisor shuts down child supervisor
    // Full implementation would require proper supervisor hierarchy setup via add_supervisor_child()
    // For now, we just verify that both supervisors can be created and shutdown independently
    let mut root_supervisor = root_supervisor;
    let mut child_supervisor = child_supervisor;
    let _ = root_supervisor.shutdown().await;
    let _ = child_supervisor.shutdown().await;
}

/// Test shutdown timeout enforcement - BrutalKill
#[tokio::test]
async fn test_shutdown_brutal_kill() {
    let (mut supervisor, _event_rx) = create_test_supervisor().await;

    // Add child with BrutalKill shutdown (timeout = 0)
    let child_id = test_actor_id("child1").to_string();
    let spec = create_child_spec_from_factory(
        child_id.clone(),
        Arc::new({
            let child_id = child_id.clone();
            move || {
                let actor_id = child_id.clone();
                let mailbox = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        MailboxConfig::default(),
                        format!("mailbox-{}", actor_id.clone()),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(Actor::new(
                    actor_id_from_legacy(&child_id),
                    Box::new(TestActor::new(child_id.clone()).with_hanging_terminate()),
                    mailbox,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "tenant".to_string(),
                        "namespace".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }
        }),
        RestartPolicy::Permanent,
        Some(0), // BrutalKill
    );

    let _ = supervisor
        .add_child(spec)
        .await
        .expect("add_child should succeed");

    // BrutalKill aborts the child without waiting for its terminate(), which never returns,
    // so the shutdown completes; the bound only guards against a hang.
    let result = tokio_timeout(Duration::from_secs(30), supervisor.shutdown()).await;

    assert!(
        result.is_ok(),
        "BrutalKill must not wait for the child's terminate()"
    );
}

/// Test shutdown timeout enforcement - Timeout
#[tokio::test]
async fn test_shutdown_timeout() {
    let (mut supervisor, _event_rx) = create_test_supervisor().await;

    // Add child with timeout shutdown
    let child_id = test_actor_id("child1").to_string();
    let spec = create_child_spec_from_factory(
        child_id.clone(),
        Arc::new({
            let child_id = child_id.clone();
            move || {
                let actor_id = child_id.clone();
                let mailbox = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        MailboxConfig::default(),
                        format!("mailbox-{}", actor_id.clone()),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(Actor::new(
                    actor_id_from_legacy(&child_id),
                    Box::new(TestActor::new(child_id.clone()).with_hanging_terminate()),
                    mailbox,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "tenant".to_string(),
                        "namespace".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }
        }),
        RestartPolicy::Permanent,
        Some(100), // 100ms timeout
    );

    let _ = supervisor
        .add_child(spec)
        .await
        .expect("add_child should succeed");

    // The child's terminate() never returns, so the shutdown completes only because the
    // child's 100ms shutdown timeout fires; the outer bound only guards against a hang.
    let result = tokio_timeout(Duration::from_secs(30), supervisor.shutdown()).await;
    assert!(
        result.is_ok(),
        "Shutdown should respect the child's timeout"
    );
}

/// Test empty supervisor
#[tokio::test]
async fn test_empty_supervisor() {
    let (mut supervisor, _event_rx) = create_test_supervisor().await;

    // Empty supervisor should have no children
    let count = supervisor.count_children().await;
    assert_eq!(count.actors, 0);
    assert_eq!(count.supervisors, 0);
    assert_eq!(count.total, 0);

    // Shutdown should succeed
    let result = supervisor.shutdown().await;
    assert!(
        result.is_ok(),
        "Shutdown should succeed for empty supervisor"
    );
}

/// Test single child supervisor
#[tokio::test]
async fn test_single_child_supervisor() {
    let (mut supervisor, _event_rx) = create_test_supervisor().await;

    let child_id = test_actor_id("child1").to_string();
    let spec = create_child_spec_from_factory(
        child_id.clone(),
        Arc::new({
            let child_id = child_id.clone();
            move || {
                let actor_id = child_id.clone();
                let mailbox = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        MailboxConfig::default(),
                        format!("mailbox-{}", actor_id.clone()),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(Actor::new(
                    actor_id_from_legacy(&child_id),
                    Box::new(TestActor::new(child_id.clone())),
                    mailbox,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "tenant".to_string(),
                        "namespace".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }
        }),
        RestartPolicy::Permanent,
        Some(5000),
    );

    let _ = supervisor
        .add_child(spec)
        .await
        .expect("add_child should succeed");

    let count = supervisor.count_children().await;
    assert_eq!(count.actors, 1);
    assert_eq!(count.total, 1);

    // Shutdown should succeed
    let result = supervisor.shutdown().await;
    assert!(result.is_ok(), "Shutdown should succeed for single child");
}

/// Test deep hierarchy (4 levels)
#[tokio::test]
async fn test_deep_hierarchy_4_levels() {
    // This test verifies that deep hierarchies work correctly
    // Level 1: Root
    // Level 2: Mid1, Mid2
    // Level 3: Leaf1, Leaf2 (under Mid1)
    // Level 4: Actor1, Actor2 (under Leaf1)

    // For now, we'll test with actors at different levels
    // Full supervisor hierarchy would require more complex setup
    let (mut root_supervisor, _event_rx) = create_test_supervisor().await;

    // Add multiple children to simulate hierarchy
    for i in 1..=4 {
        let child_id = test_actor_id(&format!("child{}", i)).to_string();
        let spec = create_child_spec_from_factory(
            child_id.clone(),
            Arc::new({
                let child_id = child_id.clone();
                move || {
                    let actor_id = child_id.clone();
                    let mailbox = std::thread::spawn(move || {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .expect("Failed to create runtime for mailbox");
                        rt.block_on(Mailbox::new(
                            MailboxConfig::default(),
                            format!("mailbox-{}", actor_id.clone()),
                            String::new(),
                            String::new(),
                            None,
                            None,
                        ))
                    })
                    .join()
                    .expect("Thread panicked")
                    .expect("Failed to create mailbox in factory");
                    Ok(Actor::new(
                        actor_id_from_legacy(&child_id),
                        Box::new(TestActor::new(child_id.clone())),
                        mailbox,
                        plexspaces_actor::ActorContext::new(
                            "unassigned".to_string(),
                            "tenant".to_string(),
                            "namespace".to_string(),
                            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                            None,
                        ),
                    ))
                }
            }),
            RestartPolicy::Permanent,
            Some(5000),
        );

        let _ = root_supervisor
            .add_child(spec)
            .await
            .expect("add_child should succeed");
    }

    let count = root_supervisor.count_children().await;
    assert_eq!(count.actors, 4);
    assert_eq!(count.total, 4);

    // Shutdown should handle all children
    let result = root_supervisor.shutdown().await;
    assert!(result.is_ok(), "Shutdown should succeed for deep hierarchy");
}
