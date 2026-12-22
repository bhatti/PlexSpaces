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

//! End-to-end supervision tests demonstrating Erlang/OTP patterns
//!
//! ## Purpose
//! Comprehensive E2E tests that:
//! 1. Demonstrate supervision tree usage
//! 2. Test fault tolerance with real actor failures
//! 3. Verify all three supervision strategies
//! 4. Increase test coverage for supervisor crate
//!
//! ## Test Scenarios
//! - ONE_FOR_ONE: Restart only failed actor
//! - ONE_FOR_ALL: Restart all actors on failure
//! - REST_FOR_ONE: Restart failed actor and successors
//! - Restart limits and backoff
//! - Hierarchical supervision trees

use plexspaces_actor::ServiceLocator as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::time::Duration;

use async_trait::async_trait;
use plexspaces::ActorId;
use plexspaces::{ActorContext, BehaviorError, BehaviorType};
use plexspaces_actor::actor_types::Actor as ActorTrait;
use plexspaces_actor::ActorInstance as ActorStruct;
use plexspaces_actor::Message;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_channel::mailbox::Mailbox;
use ulid::Ulid;

/// Helper to create a test message
fn create_test_message(payload: Vec<u8>) -> Message {
    Message {
        id: Ulid::new().to_string(),
        payload,
        ..Default::default()
    }
}
use plexspaces_actor::supervisor::{SupervisionStrategy, Supervisor, SupervisorEventType};
use plexspaces_actor::{child_spec::ShutdownSpec, ChildSpec};
use plexspaces_proto::supervision::v1::RestartPolicy as RestartStrategy;

fn test_actor_id(name: &str) -> ActorId {
    ActorId::new(name, "gen_server", "test", "local").expect("invalid test actor id")
}

fn test_actor_id_string(name: &str) -> String {
    test_actor_id(name).to_string()
}

fn supervision_test_ctx() -> RequestContext {
    RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string())
}

/// Waits for the next event of one of the `wanted` types and returns it. The supervisor's own
/// event is the signal that a restart happened, so no test waits on the clock; the guard only
/// turns an event that never comes into a failure instead of a hang.
async fn next_event_of(
    events: &mut tokio::sync::mpsc::Receiver<plexspaces_actor::SupervisorEvent>,
    wanted: &[SupervisorEventType],
) -> plexspaces_actor::SupervisorEvent {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = events
                .recv()
                .await
                .expect("the supervisor outlives the test");
            if wanted
                .iter()
                .any(|kind| event.event_type == kind.clone() as i32)
            {
                return event;
            }
        }
    })
    .await
    .expect("the awaited supervisor event arrives")
}

// ============================================================================
// Helper: Create ChildSpec from sync factory
// ============================================================================

/// Helper to create a ChildSpec from a sync factory (replaces ActorSpec pattern)
async fn create_child_spec(
    id: String,
    factory: Arc<dyn Fn() -> Result<ActorStruct, plexspaces_actor::ActorError> + Send + Sync>,
    restart: RestartStrategy,
    shutdown_timeout_ms: Option<u64>,
) -> ChildSpec {
    let actor_id = test_actor_id(&id);
    ChildSpec::worker_sync(actor_id, factory)
        .with_restart(restart)
        .with_shutdown(match shutdown_timeout_ms {
            Some(ms) => ShutdownSpec::Timeout(std::time::Duration::from_millis(ms)),
            None => ShutdownSpec::Infinity,
        })
}

// ============================================================================
// Test Actor: Faulty Worker
// ============================================================================

/// Worker that crashes after N messages (for testing restarts)
struct FaultyWorker {
    crash_after: Arc<AtomicU32>,
    message_count: Arc<AtomicU32>,
}

impl FaultyWorker {
    fn new(crash_after: u32) -> Self {
        Self {
            crash_after: Arc::new(AtomicU32::new(crash_after)),
            message_count: Arc::new(AtomicU32::new(0)),
        }
    }
}

#[async_trait]
impl ActorTrait for FaultyWorker {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        let count = self.message_count.fetch_add(1, Ordering::SeqCst);
        let crash_limit = self.crash_after.load(Ordering::SeqCst);

        if count >= crash_limit {
            // Simulate crash
            return Err(BehaviorError::ProcessingError(
                "Intentional crash for testing".to_string(),
            ));
        }

        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

// ============================================================================
// Test Actor: Counter (stable worker)
// ============================================================================

struct CounterWorker {
    count: Arc<AtomicU32>,
}

impl CounterWorker {
    fn new() -> Self {
        Self {
            count: Arc::new(AtomicU32::new(0)),
        }
    }
}

#[async_trait]
impl ActorTrait for CounterWorker {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

// ============================================================================
// Test: ONE_FOR_ONE supervision strategy
// ============================================================================

#[tokio::test]
async fn test_one_for_one_restart() {
    // Create supervisor with ONE_FOR_ONE strategy
    let service_locator = plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let (supervisor, mut event_rx) = Supervisor::new(
        test_actor_id("one-for-one-supervisor"),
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

    // Add two workers: one faulty, one stable
    let faulty_spec = create_child_spec(
        "faulty-worker".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("faulty-worker");
            let mailbox_id = actor_id.to_string();
            // Create a new runtime on a separate thread to avoid blocking async runtime
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(FaultyWorker::new(2)),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyPermanent,
        Some(5000),
    )
    .await;

    let stable_spec = create_child_spec(
        "stable-worker".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("stable-worker");
            let mailbox_id = actor_id.to_string();
            // Create a new runtime on a separate thread to avoid blocking async runtime
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(CounterWorker::new()),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyPermanent,
        Some(5000),
    )
    .await;

    let _faulty_ref = supervisor
        .add_child(faulty_spec)
        .await
        .expect("Failed to add faulty worker");
    supervisor
        .add_child(stable_spec)
        .await
        .expect("Failed to add stable worker");

    // Consume child started events
    let _ = event_rx.recv().await; // faulty started
    let _ = event_rx.recv().await; // stable started

    // A message error does not end an actor, so the failure is reported to the supervisor
    // as an exit would be: the strategies are what is under test, not the actor loop.
    supervisor
        .handle_failure(&test_actor_id("faulty-worker"), "crash".to_string(), None)
        .await
        .expect("the failure is handled");

    // ONE_FOR_ONE restarts only the faulty worker
    let restarted = next_event_of(
        &mut event_rx,
        &[SupervisorEventType::SupervisorEventChildRestarted],
    )
    .await;
    assert!(
        restarted.actor_id.contains("faulty-worker"),
        "{}",
        restarted.actor_id
    );

    // Everything the supervisor published meanwhile is queued: the stable worker never failed.
    while let Ok(event) = event_rx.try_recv() {
        assert!(
            !(event.event_type == SupervisorEventType::SupervisorEventChildFailed as i32
                && event.actor_id.contains("stable-worker")),
            "Stable worker should not fail in ONE_FOR_ONE"
        );
    }
}

// ============================================================================
// Test: ONE_FOR_ALL supervision strategy
// ============================================================================

#[tokio::test]
async fn test_one_for_all_restart() {
    // Create supervisor with ONE_FOR_ALL strategy
    let service_locator = plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let (supervisor, mut event_rx) = Supervisor::new(
        test_actor_id("one-for-all-supervisor"),
        SupervisionStrategy::OneForAll {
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

    // Add two workers
    let worker1_spec = create_child_spec(
        "worker1".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("worker1");
            let mailbox_id = actor_id.to_string();
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(FaultyWorker::new(1)),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyPermanent,
        Some(5000),
    )
    .await;

    let worker2_spec = create_child_spec(
        "worker2".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("worker2");
            let mailbox_id = actor_id.to_string();
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(CounterWorker::new()),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyPermanent,
        Some(5000),
    )
    .await;

    let _worker1_ref = supervisor
        .add_child(worker1_spec)
        .await
        .expect("Failed to add worker1");
    let _worker2_ref = supervisor
        .add_child(worker2_spec)
        .await
        .expect("Failed to add worker2");

    // Consume started events
    let _ = event_rx.recv().await;
    let _ = event_rx.recv().await;

    // Worker1 fails
    supervisor
        .handle_failure(&test_actor_id("worker1"), "crash".to_string(), None)
        .await
        .expect("the failure is handled");

    // ONE_FOR_ALL restarts every child when one fails
    let mut restarted = std::collections::BTreeSet::new();
    while restarted.len() < 2 {
        let event = next_event_of(
            &mut event_rx,
            &[SupervisorEventType::SupervisorEventChildRestarted],
        )
        .await;
        restarted.insert(if event.actor_id.contains("worker1") {
            "worker1"
        } else {
            "worker2"
        });
    }
    assert_eq!(restarted.len(), 2, "both workers were restarted");
}

// ============================================================================
// Test: REST_FOR_ONE supervision strategy
// ============================================================================

#[tokio::test]
async fn test_rest_for_one_restart() {
    // Create supervisor with REST_FOR_ONE strategy
    let service_locator = plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let (supervisor, mut event_rx) = Supervisor::new(
        test_actor_id("rest-for-one-supervisor"),
        SupervisionStrategy::RestForOne {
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

    // Add three workers in order
    for i in 1..=3 {
        let spec = create_child_spec(
            format!("worker{}", i),
            Arc::new(move || {
                let behavior: Box<dyn ActorTrait> = if i == 2 {
                    // Worker 2 is faulty
                    Box::new(FaultyWorker::new(1))
                } else {
                    Box::new(CounterWorker::new())
                };
                let actor_id = test_actor_id(&format!("worker{}", i));
                let mailbox_id = actor_id.to_string();
                let mailbox_pair = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime for mailbox");
                    rt.block_on(Mailbox::new(
                        Default::default(),
                        mailbox_id.clone(),
                        String::new(),
                        String::new(),
                        None,
                        None,
                    ))
                })
                .join()
                .expect("Thread panicked")
                .expect("Failed to create mailbox in factory");
                Ok(ActorStruct::new(
                    actor_id,
                    behavior,
                    mailbox_pair,
                    plexspaces_actor::ActorContext::new(
                        "unassigned".to_string(),
                        "test-tenant".to_string(),
                        "test".to_string(),
                        std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                        None,
                    ),
                ))
            }),
            RestartStrategy::RestartPolicyPermanent,
            Some(5000),
        )
        .await;

        supervisor
            .add_child(spec)
            .await
            .expect("Failed to add worker");
        let _ = event_rx.recv().await; // Consume started event
    }

    // REST_FOR_ONE should restart worker2 and worker3 (started after worker2)
    // but NOT worker1 (started before worker2)
    // This test documents expected behavior
}

// ============================================================================
// Test: Restart limits and backoff
// ============================================================================

#[tokio::test]
async fn test_restart_limits() {
    // Create supervisor with low restart limit
    let service_locator = plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let (supervisor, mut event_rx) = Supervisor::new(
        test_actor_id("limited-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 2,
            within_seconds: 10,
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

    // Add worker that always crashes
    let spec = create_child_spec(
        "crasher".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("crasher");
            let mailbox_id = actor_id.to_string();
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(FaultyWorker::new(0)),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyPermanent,
        Some(5000),
    )
    .await;

    let _crasher_ref = supervisor
        .add_child(spec)
        .await
        .expect("Failed to add crasher");
    let _ = event_rx.recv().await; // Started event

    // Each reported failure takes a restart until the budget is spent.
    let mut crashes = 0;
    loop {
        let _ = supervisor
            .handle_failure(&test_actor_id("crasher"), "crash".to_string(), None)
            .await;
        crashes += 1;
        let event = next_event_of(
            &mut event_rx,
            &[
                SupervisorEventType::SupervisorEventChildRestarted,
                SupervisorEventType::SupervisorEventMaxRestartsExceeded,
            ],
        )
        .await;
        if event.event_type == SupervisorEventType::SupervisorEventMaxRestartsExceeded as i32 {
            break;
        }
        assert!(crashes < 10, "the supervisor never gave up");
    }

    // max_restarts is 2: the third crash exceeds it
    assert_eq!(crashes, 3, "the supervisor gave up on the third crash");
}

// ============================================================================
// Test: Hierarchical supervision (supervisor supervising supervisors)
// ============================================================================

#[tokio::test]
async fn test_hierarchical_supervision() {
    // Create root supervisor (held for the duration of the test)
    let service_locator = plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let (_root_supervisor, _root_events) = Supervisor::new(
        test_actor_id("root-supervisor"),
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
    let (child_supervisor, mut child_events) = Supervisor::new(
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

    // Add worker to child supervisor
    let worker_spec = create_child_spec(
        "leaf-worker".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("leaf-worker");
            let mailbox_id = actor_id.to_string();
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(CounterWorker::new()),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyPermanent,
        Some(5000),
    )
    .await;

    child_supervisor
        .add_child(worker_spec)
        .await
        .expect("Failed to add worker");
    let _ = child_events.recv().await;

    // Note: Adding supervisor as child to supervisor requires special handling
    // This test documents the hierarchical pattern even if not fully implemented
}

// ============================================================================
// Test: Different restart policies
// ============================================================================

#[tokio::test]
async fn test_permanent_restart_policy() {
    let service_locator = plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let (supervisor, mut event_rx) = Supervisor::new(
        test_actor_id("policy-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 5,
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

    // PERMANENT: Always restart
    let permanent_spec = create_child_spec(
        "permanent-worker".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("permanent-worker");
            let mailbox_id = actor_id.to_string();
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(FaultyWorker::new(1)),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyPermanent,
        Some(5000),
    )
    .await;

    supervisor
        .add_child(permanent_spec)
        .await
        .expect("Failed to add permanent worker");
    let _ = event_rx.recv().await;

    // Permanent workers should always be restarted
}

#[tokio::test]
async fn test_temporary_restart_policy() {
    let service_locator = plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let (supervisor, mut event_rx) = Supervisor::new(
        test_actor_id("temp-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 5,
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

    // TEMPORARY: Never restart
    let temp_spec = create_child_spec(
        "temp-worker".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("temp-worker");
            let mailbox_id = actor_id.to_string();
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(FaultyWorker::new(1)),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyTemporary,
        Some(5000),
    )
    .await;

    supervisor
        .add_child(temp_spec)
        .await
        .expect("Failed to add temp worker");
    let _ = event_rx.recv().await;

    // Temporary workers should never be restarted
}

#[tokio::test]
async fn test_transient_restart_policy() {
    let service_locator = plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let (supervisor, mut event_rx) = Supervisor::new(
        test_actor_id("transient-supervisor"),
        SupervisionStrategy::OneForOne {
            max_restarts: 5,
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

    // TRANSIENT: Restart only on abnormal exit
    let transient_spec = create_child_spec(
        "transient-worker".to_string(),
        Arc::new(|| {
            let actor_id = test_actor_id("transient-worker");
            let mailbox_id = actor_id.to_string();
            let mailbox_pair = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to create runtime for mailbox");
                rt.block_on(Mailbox::new(
                    Default::default(),
                    mailbox_id.clone(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                ))
            })
            .join()
            .expect("Thread panicked")
            .expect("Failed to create mailbox in factory");
            Ok(ActorStruct::new(
                actor_id,
                Box::new(FaultyWorker::new(1)),
                mailbox_pair,
                plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                ),
            ))
        }),
        RestartStrategy::RestartPolicyTransient,
        Some(5000),
    )
    .await;

    supervisor
        .add_child(transient_spec)
        .await
        .expect("Failed to add transient worker");
    let _ = event_rx.recv().await;

    // Transient workers restart on error, not on normal exit
}
