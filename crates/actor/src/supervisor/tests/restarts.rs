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

//! Tests of restart policies, intensity and strategies.

use super::common::{create_child_spec_sync, create_test_supervisor, test_actor_id};
use crate::supervisor::{RestartPolicy, SupervisionStrategy, SupervisorError, SupervisorEventType};
use crate::ActorId;

#[tokio::test]
async fn test_handle_failure_one_for_one() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add a child
    let spec = create_child_spec_sync("failing-child".to_string(), RestartPolicy::Permanent);

    supervisor.add_child(spec).await.unwrap();
    let _ = event_rx.recv().await; // Consume ChildStarted

    // Handle failure
    supervisor
        .handle_failure(
            &test_actor_id("failing-child"),
            "test error".to_string(),
            None, // Will be parsed from reason string
        )
        .await
        .unwrap();

    // Check for ChildFailed event
    let event = event_rx.recv().await.unwrap();
    assert_eq!(
        event.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildFailed as i32,
        "Expected ChildFailed event, got event_type={}",
        event.event_type
    );
    assert_eq!(
        ActorId::from(event.actor_id.clone()),
        test_actor_id("failing-child")
    );
    assert_eq!(event.reason, "test error");

    // Check for ChildRestarted event
    let event = event_rx.recv().await.unwrap();
    assert_eq!(
        event.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildRestarted
            as i32,
        "Expected ChildRestarted event, got event_type={}",
        event.event_type
    );
    assert_eq!(
        ActorId::from(event.actor_id.clone()),
        test_actor_id("failing-child")
    );
    assert_eq!(event.restart_count, 1); // First restart
}

#[tokio::test]
async fn test_temporary_restart_policy() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add a temporary child (should not restart)
    let spec = create_child_spec_sync("temp-child".to_string(), RestartPolicy::Temporary);

    supervisor.add_child(spec).await.unwrap();
    let _ = event_rx.recv().await; // Consume ChildStarted

    // Handle failure
    supervisor
        .handle_failure(
            &test_actor_id("temp-child"),
            "test error".to_string(),
            None, // Will be parsed from reason string
        )
        .await
        .unwrap();

    // Should get ChildFailed but NOT ChildRestarted
    let event = event_rx.recv().await.unwrap();
    assert_eq!(
        event.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildFailed as i32,
        "Expected ChildFailed event"
    );

    // No restart event should follow for Temporary (try_recv should fail immediately)
    assert_eq!(
        event_rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "Should not restart temporary actor"
    );
}

#[tokio::test]
async fn test_max_restarts_exceeded() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 2, // Low limit to test
            within_seconds: 60,
        },
    )
    .await;

    let spec = create_child_spec_sync("crash-child".to_string(), RestartPolicy::Permanent);

    supervisor.add_child(spec).await.unwrap();
    let _ = event_rx.recv().await; // ChildStarted

    // Trigger failures until max restarts exceeded
    for i in 0..3 {
        let result = supervisor
            .handle_failure(&test_actor_id("crash-child"), format!("crash {}", i), None)
            .await;

        let _ = event_rx.recv().await; // ChildFailed

        if i < 2 {
            // Should succeed
            assert!(result.is_ok());
            let _ = event_rx.recv().await; // ChildRestarted
        } else {
            // Third failure should exceed limit
            match result.unwrap_err() {
                SupervisorError::MaxRestartsExceeded => (),
                e => panic!("Expected MaxRestartsExceeded, got {:?}", e),
            }

            // Should get MaxRestartsExceeded event
            let event = event_rx.recv().await.unwrap();
            assert_eq!(
                event.event_type,
                plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventMaxRestartsExceeded as i32,
                "Expected MaxRestartsExceeded event"
            );
            assert_eq!(
                ActorId::from(event.actor_id.clone()),
                test_actor_id("crash-child")
            );
        }
    }
}

#[tokio::test]
async fn test_transient_child_is_restarted_only_after_abnormal_exit() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;
    let spec = create_child_spec_sync("transient-child".to_string(), RestartPolicy::Transient);
    supervisor.add_child(spec).await.unwrap();
    let _ = event_rx.recv().await; // ChildStarted

    // A normal exit is reported as a failure event but the child is not restarted.
    supervisor
        .handle_failure(
            &test_actor_id("transient-child"),
            "normal".to_string(),
            Some(crate::ExitReason::Normal),
        )
        .await
        .unwrap();
    let failed = event_rx.recv().await.unwrap();
    assert_eq!(
        failed.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildFailed as i32
    );
    assert_eq!(
        event_rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "a normal exit must not restart a transient child"
    );

    // An abnormal exit restarts it.
    supervisor
        .handle_failure(
            &test_actor_id("transient-child"),
            "boom".to_string(),
            Some(crate::ExitReason::Error("boom".to_string())),
        )
        .await
        .unwrap();
    let _ = event_rx.recv().await; // ChildFailed
    let restarted = event_rx.recv().await.unwrap();
    assert_eq!(
        restarted.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildRestarted
            as i32
    );
}

#[tokio::test]
async fn test_restart_intensity_window_reset() {
    use std::time::Duration;

    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 2,
            within_seconds: 1, // 1 second window
        },
    )
    .await;
    // Paused only after setup: the SQLite connect of the object registry needs real time.
    tokio::time::pause();

    let spec = create_child_spec_sync("window-child".to_string(), RestartPolicy::Permanent);

    supervisor.add_child(spec).await.unwrap();
    let _ = event_rx.recv().await; // ChildStarted

    // First restart
    supervisor
        .handle_failure(&test_actor_id("window-child"), "error 1".to_string(), None)
        .await
        .unwrap();
    let _ = event_rx.recv().await; // ChildFailed
    let _ = event_rx.recv().await; // ChildRestarted

    // Second restart (within window)
    supervisor
        .handle_failure(&test_actor_id("window-child"), "error 2".to_string(), None)
        .await
        .unwrap();
    let _ = event_rx.recv().await; // ChildFailed
    let _ = event_rx.recv().await; // ChildRestarted

    // Let the window expire (paused clock: no real wait)
    tokio::time::advance(Duration::from_secs(2)).await;

    // Third restart (outside window - should reset counter)
    let result = supervisor
        .handle_failure(&test_actor_id("window-child"), "error 3".to_string(), None)
        .await;

    // Should succeed because counter was reset
    assert!(
        result.is_ok(),
        "Expected restart to succeed after window reset"
    );
    let _ = event_rx.recv().await; // ChildFailed
    let _ = event_rx.recv().await; // ChildRestarted
}

#[tokio::test]
async fn test_one_for_all_strategy() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForAll {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add 3 children
    for i in 0..3 {
        let id = format!("child-{}", i);
        let spec = create_child_spec_sync(id.clone(), RestartPolicy::Permanent);
        supervisor.add_child(spec).await.unwrap();
        let _ = event_rx.recv().await; // Consume ChildStarted
    }

    // Trigger failure on child-1
    supervisor
        .handle_failure(&test_actor_id("child-1"), "test error".to_string(), None)
        .await
        .unwrap();

    // Should get ChildFailed for child-1
    let event = event_rx.recv().await.unwrap();
    assert_eq!(
        event.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildFailed as i32,
        "Expected ChildFailed event"
    );
    assert_eq!(
        ActorId::from(event.actor_id.clone()),
        test_actor_id("child-1")
    );

    // OneForAll should restart ALL children (0, 1, 2)
    // Collect all restart events
    let mut restarted_ids = Vec::new();
    for _ in 0..3 {
        let event = event_rx.recv().await.unwrap();
        assert_eq!(
            event.event_type,
            plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildRestarted
                as i32,
            "Expected ChildRestarted event"
        );
        restarted_ids.push(ActorId::from(event.actor_id.clone()));
    }

    // All 3 children should be restarted
    assert_eq!(restarted_ids.len(), 3);
    assert!(restarted_ids.contains(&test_actor_id("child-0")));
    assert!(restarted_ids.contains(&test_actor_id("child-1")));
    assert!(restarted_ids.contains(&test_actor_id("child-2")));
}

#[tokio::test]
async fn test_rest_for_one_strategy() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::RestForOne {
            max_restarts: 3,
            within_seconds: 60,
        },
    )
    .await;

    // Add 3 children
    for i in 0..3 {
        let id = format!("child-{}", i);
        let spec = create_child_spec_sync(id.clone(), RestartPolicy::Permanent);
        supervisor.add_child(spec).await.unwrap();
        let _ = event_rx.recv().await; // Consume ChildStarted
    }

    // Trigger failure on child-1
    supervisor
        .handle_failure(&test_actor_id("child-1"), "test error".to_string(), None)
        .await
        .unwrap();

    // Should get ChildFailed for child-1
    let event = event_rx.recv().await.unwrap();
    assert_eq!(
        event.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildFailed as i32,
        "Expected ChildFailed event"
    );
    assert_eq!(
        ActorId::from(event.actor_id.clone()),
        test_actor_id("child-1")
    );

    // child-1 is the only child, so RestForOne restarts just it (later siblings would restart too).
    let event = event_rx.recv().await.unwrap();
    assert_eq!(
        event.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildRestarted
            as i32,
        "Expected ChildRestarted event"
    );
    assert_eq!(
        ActorId::from(event.actor_id.clone()),
        test_actor_id("child-1")
    );
    assert_eq!(event.restart_count, 1);
}

#[tokio::test]
async fn test_adaptive_strategy() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::Adaptive {
            initial_strategy: Box::new(SupervisionStrategy::OneForOne {
                max_restarts: 5,
                within_seconds: 60,
            }),
            learning_rate: 0.1,
        },
    )
    .await;

    // Add a child
    let spec = create_child_spec_sync("adaptive-child".to_string(), RestartPolicy::Permanent);

    supervisor.add_child(spec).await.unwrap();
    let _ = event_rx.recv().await; // Consume ChildStarted

    // Trigger failure with adaptive strategy
    supervisor
        .handle_failure(
            &test_actor_id("adaptive-child"),
            "test error".to_string(),
            None, // Will be parsed from reason string
        )
        .await
        .unwrap();

    // Should get ChildFailed
    let event = event_rx.recv().await.unwrap();
    assert_eq!(
        event.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildFailed as i32,
        "Expected ChildFailed event"
    );

    // Should get ChildRestarted (adaptive strategy uses initial OneForOne)
    let event = event_rx.recv().await.unwrap();
    assert_eq!(
        event.event_type,
        plexspaces_proto::supervision::v1::SupervisorEventType::SupervisorEventChildRestarted
            as i32,
        "Expected ChildRestarted event"
    );
    assert_eq!(
        ActorId::from(event.actor_id.clone()),
        test_actor_id("adaptive-child")
    );
    assert_eq!(event.restart_count, 1);
}

/// A child whose policy does not restart it must not consume the restart budget, so repeated
/// failures of a temporary child never end in `MaxRestartsExceeded`.
#[tokio::test]
async fn a_temporary_child_never_exhausts_the_restart_budget() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 1,
            within_seconds: 60,
        },
    )
    .await;
    supervisor
        .add_child(create_child_spec_sync(
            "temp".to_string(),
            RestartPolicy::Temporary,
        ))
        .await
        .unwrap();
    let _ = event_rx.recv().await; // ChildStarted

    for attempt in 0..3 {
        supervisor
            .handle_failure(&test_actor_id("temp"), format!("error {attempt}"), None)
            .await
            .expect("a temporary child is not restarted and not counted");
    }

    let mut restarted = 0;
    while let Ok(event) = event_rx.try_recv() {
        assert_ne!(
            event.event_type,
            SupervisorEventType::SupervisorEventMaxRestartsExceeded as i32
        );
        if event.event_type == SupervisorEventType::SupervisorEventChildRestarted as i32 {
            restarted += 1;
        }
    }
    assert_eq!(restarted, 0);
}

/// A transient child that exits normally is not restarted and is not charged either.
#[tokio::test]
async fn a_transient_child_exiting_normally_does_not_consume_the_budget() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 1,
            within_seconds: 60,
        },
    )
    .await;
    supervisor
        .add_child(create_child_spec_sync(
            "t".to_string(),
            RestartPolicy::Transient,
        ))
        .await
        .unwrap();
    let _ = event_rx.recv().await; // ChildStarted

    for _ in 0..3 {
        supervisor
            .handle_failure(
                &test_actor_id("t"),
                "normal".to_string(),
                Some(crate::ExitReason::Normal),
            )
            .await
            .expect("a normal exit of a transient child is not a restart");
    }

    // The single restart of the budget is still available for a real failure.
    supervisor
        .handle_failure(
            &test_actor_id("t"),
            "boom".to_string(),
            Some(crate::ExitReason::Error("boom".to_string())),
        )
        .await
        .expect("the budget is untouched");
}

/// A permanent child that fails more often than its budget allows does exhaust it.
#[tokio::test]
async fn a_permanent_child_exhausts_the_restart_budget() {
    let (supervisor, mut event_rx) = create_test_supervisor(
        "test-supervisor".to_string(),
        SupervisionStrategy::OneForOne {
            max_restarts: 1,
            within_seconds: 60,
        },
    )
    .await;
    supervisor
        .add_child(create_child_spec_sync(
            "p".to_string(),
            RestartPolicy::Permanent,
        ))
        .await
        .unwrap();
    let _ = event_rx.recv().await; // ChildStarted

    supervisor
        .handle_failure(&test_actor_id("p"), "first".to_string(), None)
        .await
        .unwrap();
    let second = supervisor
        .handle_failure(&test_actor_id("p"), "second".to_string(), None)
        .await;

    assert!(matches!(second, Err(SupervisorError::MaxRestartsExceeded)));
}
