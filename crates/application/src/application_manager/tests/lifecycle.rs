// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Start, stop, stop-all and health of registered applications.

use super::support::*;
use crate::application_manager::ApplicationManagerImpl;
use crate::test_recorder::{with_gauge_recorder, GaugeRecorder};
use crate::{Application, ApplicationError, ApplicationNode};
use async_trait::async_trait;
use plexspaces_actor::ApplicationManager as ApplicationManagerTrait;
use plexspaces_proto::v1::application::{ApplicationState, HealthStatus};
use std::sync::Arc;
use tokio::time::Duration;

#[tokio::test]
async fn test_start_application_success() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test]
async fn test_start_application_failure() {
    let manager = manager_with_node().await;

    let mut app = mock_app("test-app");
    app.should_fail_start = true;

    manager.register(&app_ctx("test-app"), app).await.unwrap();
    let result = manager.start(&ctx(), "test-app").await;

    assert!(matches!(result, Err(ApplicationError::StartupFailed(_))), "{result:?}");
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
}

#[tokio::test]
async fn test_stop_application_success() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();
    manager
        .stop(&ctx(), "test-app", Duration::from_secs(5))
        .await
        .unwrap();

    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[tokio::test(start_paused = true)]
async fn test_stop_application_timeout() {
    let manager = manager_with_node().await;

    let mut app = mock_app("test-app");
    app.hang_on_stop = true;

    manager.register(&app_ctx("test-app"), app).await.unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    let result = manager
        .stop(&ctx(), "test-app", Duration::from_millis(100))
        .await;

    assert!(matches!(result, Err(ApplicationError::ShutdownTimeout(_))), "{result:?}");
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateFailed)
    );
}

#[tokio::test]
async fn test_stop_all_applications() {
    let manager = manager_with_node().await;

    // Register and start multiple applications
    for i in 1..=3 {
        let name = format!("test-app-{}", i);
        manager
            .register(&app_ctx(&name), mock_app(&name))
            .await
            .unwrap();
        manager.start(&ctx(), &name).await.unwrap();
    }

    manager.stop_all(Duration::from_secs(5)).await.unwrap();

    // Verify all stopped
    for i in 1..=3 {
        assert_eq!(
            manager.get_state(&ctx(), &format!("test-app-{}", i)).await,
            Some(ApplicationState::ApplicationStateStopped)
        );
    }

    assert!(manager.is_shutdown_requested().await);
}

#[tokio::test]
async fn test_health_check() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    let health = manager.health_check(&ctx(), "test-app").await.unwrap();
    assert_eq!(health, HealthStatus::HealthStatusHealthy);
}

/// `update_supervisor_count()` after `start()` takes the table lock and must show up in the
/// application info.
#[tokio::test]
async fn test_supervisor_count_can_be_updated_after_start() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    manager
        .update_supervisor_count(&ctx(), "test-app", 3)
        .await
        .unwrap();

    let info = manager.get_application_info(&ctx(), "test-app").await.unwrap();
    let metrics = info.metrics.expect("metrics should be present");
    assert_eq!(metrics.supervisor_count, 3);
}

/// `start()` does not hold the table lock while the application starts, so an application may
/// call back into the manager from its `start()`.
#[tokio::test(start_paused = true)]
async fn test_app_start_may_reenter_manager() {
    struct MockAppWithReentrantCall {
        name: String,
        manager: Arc<ApplicationManagerImpl>,
    }

    #[async_trait]
    impl Application for MockAppWithReentrantCall {
        fn name(&self) -> &str {
            &self.name
        }
        fn version(&self) -> &str {
            "1.0"
        }
        async fn start(
            &mut self,
            _node: Arc<dyn ApplicationNode>,
        ) -> Result<(), ApplicationError> {
            // Paused time turns a re-entrant call that blocks on the table lock into a
            // timeout instead of a hung test.
            tokio::time::timeout(
                Duration::from_secs(5),
                self.manager.update_supervisor_count(&ctx(), &self.name, 2),
            )
            .await
            .expect("the table lock is not held during start()")
        }
        async fn stop(&mut self) -> Result<(), ApplicationError> {
            Ok(())
        }
        async fn health_check(&self) -> HealthStatus {
            HealthStatus::HealthStatusHealthy
        }
        async fn cleanup_for_undeploy(&mut self) -> Result<(), ApplicationError> {
            Ok(())
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    let manager = Arc::new(ApplicationManagerImpl::new());
    manager.set_node_context(Arc::new(MockNode::new())).await;

    let app = Box::new(MockAppWithReentrantCall {
        name: "test-app".to_string(),
        manager: manager.clone(),
    });
    manager.register(&app_ctx("test-app"), app).await.unwrap();

    manager.start(&ctx(), "test-app").await.unwrap();
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

/// An application whose start and stop can be held open, to observe the manager meanwhile.
struct GatedApplication {
    name: String,
    /// Signalled when `start()` has begun.
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    /// `start()` returns when this fires.
    release: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[async_trait]
impl Application for GatedApplication {
    fn name(&self) -> &str {
        &self.name
    }
    fn version(&self) -> &str {
        "1.0"
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).ok();
        }
        if let Some(release) = self.release.take() {
            release.await.ok();
        }
        Ok(())
    }
    async fn stop(&mut self) -> Result<(), ApplicationError> {
        Ok(())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Registers a gated application for `tenant` and returns the signals that observe and release
/// its start.
async fn register_gated(
    manager: &ApplicationManagerImpl,
    tenant: &str,
    name: &str,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let app = Box::new(GatedApplication {
        name: name.to_string(),
        entered: Some(entered_tx),
        release: Some(release_rx),
    });
    manager
        .register(&tenant_app_ctx(tenant, name), app)
        .await
        .unwrap();
    (entered_rx, release_tx)
}

#[tokio::test(start_paused = true)]
async fn slow_start_of_one_tenant_does_not_block_another_tenant() {
    let manager = Arc::new(manager_with_node().await);
    let (entered, release) = register_gated(&manager, "tenant-a", "slow").await;
    let starting = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start(&tenant_ctx("tenant-a"), "slow").await })
    };
    entered.await.unwrap();

    // Paused time makes a call that waits for tenant A's start fail instead of hanging.
    let other_tenant_work = async {
        let b = tenant_ctx("tenant-b");
        manager
            .register(&tenant_app_ctx("tenant-b", "fast"), mock_app("fast"))
            .await
            .unwrap();
        assert_eq!(manager.list_applications(&b).await, vec!["fast".to_string()]);
        assert_eq!(
            manager.health_check(&b, "fast").await.unwrap(),
            HealthStatus::HealthStatusUnhealthy
        );
        manager.start(&b, "fast").await.unwrap();
        assert_eq!(
            manager.health_check(&b, "fast").await.unwrap(),
            HealthStatus::HealthStatusHealthy
        );
        // Views of the starting application itself do not wait for it either.
        let a = tenant_ctx("tenant-a");
        assert_eq!(
            manager.get_state(&a, "slow").await,
            Some(ApplicationState::ApplicationStateStarting)
        );
        assert_eq!(
            manager.health_check(&a, "slow").await.unwrap(),
            HealthStatus::HealthStatusUnhealthy
        );
        assert!(manager.get_application_info(&a, "slow").await.is_some());
    };
    tokio::time::timeout(Duration::from_secs(5), other_tenant_work)
        .await
        .expect("tenant B must not wait for tenant A's start");

    release.send(()).unwrap();
    starting.await.unwrap().unwrap();
    assert_eq!(
        manager.get_state(&tenant_ctx("tenant-a"), "slow").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_transitions_of_the_same_application_are_rejected() {
    let manager = Arc::new(manager_with_node().await);
    let (entered, release) = register_gated(&manager, TENANT, "slow").await;
    let starting = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start(&ctx(), "slow").await })
    };
    entered.await.unwrap();

    let second_start = manager.start(&ctx(), "slow").await.unwrap_err();
    assert!(
        matches!(
            second_start,
            ApplicationError::InvalidState {
                state: ApplicationState::ApplicationStateStarting,
                ..
            }
        ),
        "{second_start:?}"
    );
    let stop = manager
        .stop(&ctx(), "slow", Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(matches!(stop, ApplicationError::InvalidState { .. }), "{stop:?}");
    assert!(
        matches!(manager.unregister(&ctx(), "slow").await, Err(ApplicationError::Other(_))),
        "a starting application cannot be unregistered"
    );

    release.send(()).unwrap();
    starting.await.unwrap().unwrap();
    assert_eq!(
        manager.get_state(&ctx(), "slow").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test]
async fn start_without_node_context_restores_the_previous_state() {
    let manager = ApplicationManagerImpl::new();
    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();

    assert!(
        matches!(manager.start(&ctx(), "test-app").await, Err(ApplicationError::Other(_))),
        "no node context: the start is refused"
    );
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateCreated)
    );

    manager.set_node_context(Arc::new(MockNode::new())).await;
    manager.start(&ctx(), "test-app").await.unwrap();
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

#[tokio::test]
async fn a_start_outlives_a_caller_that_is_dropped() {
    let manager = Arc::new(manager_with_node().await);
    let (entered, release) = register_gated(&manager, TENANT, "slow").await;
    let starting = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start(&ctx(), "slow").await })
    };
    entered.await.unwrap();

    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());

    // The start runs in a task of the manager: dropping the caller does not abandon it, so the
    // application is neither stuck nor failed, and the start completes.
    assert_eq!(
        manager.get_state(&ctx(), "slow").await,
        Some(ApplicationState::ApplicationStateStarting)
    );
    let mut changes = manager.state_changes.subscribe();
    release.send(()).unwrap();
    tokio::time::timeout(plexspaces_test_utils::wait::HANG_GUARD, async {
        while manager.get_state(&ctx(), "slow").await != Some(ApplicationState::ApplicationStateRunning) {
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
}

/// An application that records when it stops.
struct OrderedApplication {
    name: String,
    stops: Arc<std::sync::Mutex<Vec<String>>>,
    fail_stop: bool,
}

#[async_trait]
impl Application for OrderedApplication {
    fn name(&self) -> &str {
        &self.name
    }
    fn version(&self) -> &str {
        "1.0"
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }
    async fn stop(&mut self) -> Result<(), ApplicationError> {
        self.stops.lock().unwrap().push(self.name.clone());
        if self.fail_stop {
            Err(ApplicationError::ShutdownFailed("mock failure".to_string()))
        } else {
            Ok(())
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn stop_running_stops_in_reverse_registration_order_and_counts_the_result() {
    let manager = manager_with_node().await;
    let stops = Arc::new(std::sync::Mutex::new(Vec::new()));
    for (tenant, name, fail_stop) in [
        ("tenant-a", "first", false),
        ("tenant-b", "second", true),
        ("tenant-a", "third", false),
    ] {
        let app = Box::new(OrderedApplication {
            name: name.to_string(),
            stops: stops.clone(),
            fail_stop,
        });
        manager.register(&tenant_app_ctx(tenant, name), app).await.unwrap();
    }
    // Starting in another order must not change the stop order.
    for (tenant, name) in [("tenant-a", "third"), ("tenant-a", "first"), ("tenant-b", "second")] {
        manager.start(&tenant_ctx(tenant), name).await.unwrap();
    }

    let report = manager.stop_running(Duration::from_secs(5)).await;

    assert_eq!(*stops.lock().unwrap(), vec!["third", "second", "first"]);
    assert_eq!(report.stopped, 2);
    assert_eq!(report.failures.len(), 1);
    assert!(report.failures[0].starts_with("second: "), "{:?}", report.failures);
}

#[tokio::test]
async fn running_application_keys_lists_every_tenants_running_applications_newest_first() {
    let manager = manager_with_node().await;
    let stops = Arc::new(std::sync::Mutex::new(Vec::new()));
    for (tenant, name) in [
        ("tenant-a", "first"),
        ("tenant-b", "second"),
        ("tenant-a", "third"),
        ("tenant-b", "never-started"),
    ] {
        let app = Box::new(OrderedApplication {
            name: name.to_string(),
            stops: stops.clone(),
            fail_stop: false,
        });
        manager.register(&tenant_app_ctx(tenant, name), app).await.unwrap();
    }
    for (tenant, name) in [("tenant-a", "third"), ("tenant-a", "first"), ("tenant-b", "second")] {
        manager.start(&tenant_ctx(tenant), name).await.unwrap();
    }
    let key = |tenant: &str, name: &str| (tenant.to_string(), name.to_string());

    assert_eq!(
        manager.running_application_keys().await,
        [key("tenant-a", "third"), key("tenant-b", "second"), key("tenant-a", "first")],
        "registration order, newest first, not start order; unstarted applications are left out"
    );

    manager.stop(&tenant_ctx("tenant-b"), "second", Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        manager.running_application_keys().await,
        [key("tenant-a", "third"), key("tenant-a", "first")],
        "a stopped application is no longer running"
    );
    assert_eq!(*stops.lock().unwrap(), ["second"], "listing stopped nothing");
}

#[test]
fn lifecycle_counters_are_emitted_once_per_call_under_bounded_labels() {
    let recorder = GaugeRecorder::default();

    with_gauge_recorder(&recorder, async {
        let manager = manager_with_node().await;
        manager.register(&app_ctx("app-a"), mock_app("app-a")).await.unwrap();
        manager.start(&ctx(), "app-a").await.unwrap();
        manager.stop(&ctx(), "app-a", Duration::from_secs(5)).await.unwrap();
    });

    for name in [
        "plexspaces_application_startup_total",
        "plexspaces_application_startup_success_total",
        "plexspaces_application_shutdown_total",
        "plexspaces_application_shutdown_success_total",
    ] {
        assert_eq!(recorder.counter(name, TENANT, "app-a"), Some(1.0), "{name}");
    }
}
