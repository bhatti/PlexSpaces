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

//! Application lifecycle through the node (register, start, stop) and node shutdown.

use super::support::*;

// ============================================================================
// Application Lifecycle Tests (Erlang/OTP-style)
// ============================================================================

use async_trait::async_trait;
use plexspaces_application::{Application, ApplicationError, ApplicationNode};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::v1::application::{ApplicationState, HealthStatus};

fn app_ctx(name: &str) -> RequestContext {
    RequestContext::new_without_auth("test-tenant".to_string(), name.to_string())
}

/// Context of the tenant the tests deploy under, for operations that only name an application.
fn ctx() -> RequestContext {
    app_ctx("ns")
}

// Mock application for testing
struct MockTestApplication {
    name: String,
    should_fail_start: bool,
    should_fail_stop: bool,
    start_called: Arc<RwLock<bool>>,
    stop_called: Arc<RwLock<bool>>,
}

impl MockTestApplication {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            should_fail_start: false,
            should_fail_stop: false,
            start_called: Arc::new(RwLock::new(false)),
            stop_called: Arc::new(RwLock::new(false)),
        }
    }

    fn new_failing_start(name: &str) -> Self {
        Self {
            name: name.to_string(),
            should_fail_start: true,
            should_fail_stop: false,
            start_called: Arc::new(RwLock::new(false)),
            stop_called: Arc::new(RwLock::new(false)),
        }
    }

    fn new_failing_stop(name: &str) -> Self {
        Self {
            name: name.to_string(),
            should_fail_start: false,
            should_fail_stop: true,
            start_called: Arc::new(RwLock::new(false)),
            stop_called: Arc::new(RwLock::new(false)),
        }
    }
}

#[async_trait]
impl Application for MockTestApplication {
    fn name(&self) -> &str {
        &self.name
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    async fn start(&mut self, node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        *self.start_called.write().await = true;
        tracing::warn!("MockApp '{}' starting on node: {}", self.name, node.id());
        if self.should_fail_start {
            Err(ApplicationError::StartupFailed("mock failure".to_string()))
        } else {
            Ok(())
        }
    }

    async fn stop(&mut self, _limit: std::time::Duration) -> Result<(), ApplicationError> {
        *self.stop_called.write().await = true;
        tracing::warn!("MockApp '{}' stopping", self.name);
        if self.should_fail_stop {
            Err(ApplicationError::ShutdownFailed("mock failure".to_string()))
        } else {
            Ok(())
        }
    }

    async fn health_check(&self) -> HealthStatus {
        HealthStatus::HealthStatusHealthy
    }
}

#[tokio::test]
async fn test_register_application() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let app = Box::new(MockTestApplication::new("test-app"));
    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();

    // Verify application is registered
    let state = node
        .application_manager()
        .get_state(&ctx(), "test-app")
        .await;
    assert_eq!(state, Some(ApplicationState::ApplicationStateCreated));
}

#[tokio::test]
async fn test_register_duplicate_application() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let app1 = Box::new(MockTestApplication::new("test-app"));
    node.application_manager()
        .register(&app_ctx("test-app"), app1)
        .await
        .unwrap();

    let app2 = Box::new(MockTestApplication::new("test-app"));
    let result = node
        .application_manager()
        .register(&app_ctx("test-app"), app2)
        .await;

    // Should fail with duplicate error
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("already registered"));
}

#[tokio::test]
async fn test_start_application() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let app = Box::new(MockTestApplication::new("test-app"));
    let start_called = app.start_called.clone();

    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "test-app")
        .await
        .unwrap();

    // Verify application started
    let state = node
        .application_manager()
        .get_state(&ctx(), "test-app")
        .await;
    assert_eq!(state, Some(ApplicationState::ApplicationStateRunning));

    // Verify start was called
    assert!(*start_called.read().await);
}

#[tokio::test]
async fn test_start_application_failure() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let app = Box::new(MockTestApplication::new_failing_start("test-app"));
    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();

    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    let result = node.application_manager().start(&ctx(), "test-app").await;

    // Should fail
    assert!(matches!(&result, Err(ApplicationError::StartupFailed(m)) if m == "mock failure"));

    // State should be Failed
    let state = node
        .application_manager()
        .get_state(&ctx(), "test-app")
        .await;
    assert_eq!(state, Some(ApplicationState::ApplicationStateFailed));
}

#[tokio::test]
async fn test_stop_application() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let app = Box::new(MockTestApplication::new("test-app"));
    let stop_called = app.stop_called.clone();

    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "test-app")
        .await
        .unwrap();
    node.application_manager()
        .stop(&ctx(), "test-app", tokio::time::Duration::from_secs(5))
        .await
        .unwrap();

    // Verify application stopped
    let state = node
        .application_manager()
        .get_state(&ctx(), "test-app")
        .await;
    assert_eq!(state, Some(ApplicationState::ApplicationStateStopped));

    // Verify stop was called
    assert!(*stop_called.read().await);
}

#[tokio::test]
async fn test_stop_application_failure() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let app = Box::new(MockTestApplication::new_failing_stop("test-app"));
    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "test-app")
        .await
        .unwrap();

    let result = node
        .application_manager()
        .stop(&ctx(), "test-app", tokio::time::Duration::from_secs(5))
        .await;

    // Should fail
    assert!(matches!(&result, Err(ApplicationError::ShutdownFailed(m)) if m == "mock failure"));

    // State should be Failed
    let state = node
        .application_manager()
        .get_state(&ctx(), "test-app")
        .await;
    assert_eq!(state, Some(ApplicationState::ApplicationStateFailed));
}

#[tokio::test]
async fn test_shutdown_multiple_applications() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Register and start 3 applications
    let apps = vec![
        Box::new(MockTestApplication::new("app1")) as Box<dyn Application>,
        Box::new(MockTestApplication::new("app2")) as Box<dyn Application>,
        Box::new(MockTestApplication::new("app3")) as Box<dyn Application>,
    ];

    for app in apps {
        node.application_manager()
            .register(&app_ctx(app.name()), app)
            .await
            .unwrap();
    }

    node.application_manager()
        .set_node_context(node.clone())
        .await;
    node.application_manager()
        .start(&ctx(), "app1")
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone())
        .await;
    node.application_manager()
        .start(&ctx(), "app2")
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "app3")
        .await
        .unwrap();

    // Shutdown all applications
    node.shutdown(tokio::time::Duration::from_secs(10))
        .await
        .unwrap();

    // Verify all applications stopped
    assert_eq!(
        node.application_manager().get_state(&ctx(), "app1").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
    assert_eq!(
        node.application_manager().get_state(&ctx(), "app2").await,
        Some(ApplicationState::ApplicationStateStopped)
    );
    assert_eq!(
        node.application_manager().get_state(&ctx(), "app3").await,
        Some(ApplicationState::ApplicationStateStopped)
    );

    // Verify shutdown flag set
    assert!(node.is_shutdown_requested().await);
}

#[tokio::test]
async fn test_application_node_trait_implementation() {
    use crate::NodeBuilder;

    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .with_listen_addr("0.0.0.0:9999")
        .build()
        .await;

    // Test ApplicationNode trait methods (uses trait methods, not Node methods)
    let node_ref: &dyn ApplicationNode = &node;
    assert_eq!(node_ref.id(), "test-node");
    assert_eq!(node_ref.listen_addr(), "0.0.0.0:9999");
}

#[tokio::test]
async fn test_start_nonexistent_application() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    let result = node
        .application_manager()
        .start(&ctx(), "nonexistent")
        .await;

    // Should fail with not found error
    assert!(result.unwrap_err().to_string().contains("not found"));
}

#[tokio::test]
async fn test_stop_nonexistent_application() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let result = node
        .application_manager()
        .stop(&ctx(), "nonexistent", tokio::time::Duration::from_secs(5))
        .await;

    // Should fail with not found error
    assert!(result.unwrap_err().to_string().contains("not found"));
}

#[tokio::test]
async fn test_application_lifecycle_full_cycle() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let app = Box::new(MockTestApplication::new("lifecycle-test"));
    let start_called = app.start_called.clone();
    let stop_called = app.stop_called.clone();

    // Full lifecycle: register -> start -> stop
    node.application_manager()
        .register(&app_ctx("lifecycle-test"), app)
        .await
        .unwrap();
    assert_eq!(
        node.application_manager()
            .get_state(&ctx(), "lifecycle-test")
            .await,
        Some(ApplicationState::ApplicationStateCreated)
    );

    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "lifecycle-test")
        .await
        .unwrap();
    assert_eq!(
        node.application_manager()
            .get_state(&ctx(), "lifecycle-test")
            .await,
        Some(ApplicationState::ApplicationStateRunning)
    );
    assert!(*start_called.read().await);

    node.application_manager()
        .stop(
            &ctx(),
            "lifecycle-test",
            tokio::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(
        node.application_manager()
            .get_state(&ctx(), "lifecycle-test")
            .await,
        Some(ApplicationState::ApplicationStateStopped)
    );
    assert!(*stop_called.read().await);
}

#[tokio::test]
async fn test_shutdown_with_partial_failure() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Register 2 apps: one normal, one failing to stop
    let app1 = Box::new(MockTestApplication::new("good-app")) as Box<dyn Application>;
    let app2 = Box::new(MockTestApplication::new_failing_stop("bad-app")) as Box<dyn Application>;

    node.application_manager()
        .register(&app_ctx("good-app"), app1)
        .await
        .unwrap();
    node.application_manager()
        .register(&app_ctx("bad-app"), app2)
        .await
        .unwrap();

    node.application_manager()
        .set_node_context(node.clone())
        .await;
    node.application_manager()
        .start(&ctx(), "good-app")
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "bad-app")
        .await
        .unwrap();

    // Shutdown should fail due to bad-app
    let result = node.shutdown(tokio::time::Duration::from_secs(5)).await;
    assert!(matches!(&result, Err(ApplicationError::Other(m))
        if m == "Failed to stop applications: bad-app: Application shutdown failed: mock failure"));

    // good-app should still be stopped
    assert_eq!(
        node.application_manager()
            .get_state(&ctx(), "good-app")
            .await,
        Some(ApplicationState::ApplicationStateStopped)
    );

    // bad-app should be in Failed state
    assert_eq!(
        node.application_manager()
            .get_state(&ctx(), "bad-app")
            .await,
        Some(ApplicationState::ApplicationStateFailed)
    );
}

#[tokio::test]
async fn test_shutdown_request_flag() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Initially not requested
    assert!(!node.is_shutdown_requested().await);

    // Register and start an app
    let app = Box::new(MockTestApplication::new("test-app"));
    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "test-app")
        .await
        .unwrap();

    // Shutdown
    node.shutdown(tokio::time::Duration::from_secs(5))
        .await
        .unwrap();

    // Now shutdown is requested
    assert!(node.is_shutdown_requested().await);
}

#[tokio::test]
async fn test_shutdown_with_no_applications() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Initialize services
    node.initialize_services().await.unwrap();

    // Shutdown with no apps should succeed
    let result = node.shutdown(tokio::time::Duration::from_secs(5)).await;
    assert!(result.is_ok());

    // Shutdown flag should be set
    assert!(node.is_shutdown_requested().await);
}

#[tokio::test]
async fn test_application_manager_accessor() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Get application manager reference
    let manager = node.application_manager();

    // Verify it's the same manager (returns empty list initially)
    let apps = manager.list_applications(&ctx()).await;
    assert_eq!(apps.len(), 0);
}

#[tokio::test]
async fn test_multiple_start_attempts() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let app = Box::new(MockTestApplication::new("test-app"));
    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();

    // First start succeeds
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "test-app")
        .await
        .unwrap();
    assert_eq!(
        node.application_manager()
            .get_state(&ctx(), "test-app")
            .await,
        Some(ApplicationState::ApplicationStateRunning)
    );

    // Second start should fail (not in Created state)
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    let result = node.application_manager().start(&ctx(), "test-app").await;
    assert!(result.unwrap_err().to_string().contains("state"));
}

#[tokio::test]
async fn test_stop_already_stopped_application() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let app = Box::new(MockTestApplication::new("test-app"));
    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "test-app")
        .await
        .unwrap();

    // First stop succeeds
    node.application_manager()
        .stop(&ctx(), "test-app", tokio::time::Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        node.application_manager()
            .get_state(&ctx(), "test-app")
            .await,
        Some(ApplicationState::ApplicationStateStopped)
    );

    // Second stop should succeed (already stopped)
    let result = node
        .application_manager()
        .stop(&ctx(), "test-app", tokio::time::Duration::from_secs(5))
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_shutdown_stops_all_applications() {
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_in_memory_backends()
            .build()
            .await,
    );

    // Track which apps were stopped
    let stopped_apps = Arc::new(RwLock::new(Vec::new()));

    // Create apps that record when they stop
    struct StopTrackingApp {
        name: String,
        stopped_apps: Arc<RwLock<Vec<String>>>,
    }

    #[async_trait]
    impl Application for StopTrackingApp {
        fn name(&self) -> &str {
            &self.name
        }

        fn version(&self) -> &str {
            "0.1.0"
        }

        async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
            Ok(())
        }

        async fn stop(&mut self, _limit: std::time::Duration) -> Result<(), ApplicationError> {
            self.stopped_apps.write().await.push(self.name.clone());
            Ok(())
        }

        async fn health_check(&self) -> HealthStatus {
            HealthStatus::HealthStatusHealthy
        }
    }

    // Register and start multiple apps
    for i in 1..=3 {
        let app = Box::new(StopTrackingApp {
            name: format!("app{}", i),
            stopped_apps: stopped_apps.clone(),
        }) as Box<dyn Application>;
        node.application_manager()
            .register(&app_ctx(&format!("app{}", i)), app)
            .await
            .unwrap();
        node.application_manager()
            .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
            .await;
        node.application_manager()
            .start(&ctx(), &format!("app{}", i))
            .await
            .unwrap();
    }

    // Shutdown
    node.shutdown(tokio::time::Duration::from_secs(10))
        .await
        .unwrap();

    // Verify all apps were stopped (order not guaranteed due to HashMap)
    let stopped = stopped_apps.read().await;
    assert_eq!(stopped.len(), 3);
    assert!(stopped.contains(&"app1".to_string()));
    assert!(stopped.contains(&"app2".to_string()));
    assert!(stopped.contains(&"app3".to_string()));
}

#[tokio::test]
async fn test_shutdown_stops_manual_applications_with_runtime_only_release_spec() {
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_in_memory_backends()
            .build()
            .await,
    );

    let app = Box::new(MockTestApplication::new("test-app"));
    let stop_called = app.stop_called.clone();

    node.application_manager()
        .register(&app_ctx("test-app"), app)
        .await
        .unwrap();
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node.application_manager()
        .start(&ctx(), "test-app")
        .await
        .unwrap();

    node.shutdown(tokio::time::Duration::from_secs(5))
        .await
        .unwrap();

    assert_eq!(
        node.application_manager()
            .get_state(&ctx(), "test-app")
            .await,
        Some(ApplicationState::ApplicationStateStopped)
    );
    assert!(
        *stop_called.read().await,
        "shutdown should stop manually registered applications even when the node only carries runtime configuration in ReleaseSpec"
    );
}

#[tokio::test]
async fn a_release_entry_with_a_reserved_tenant_gets_no_context() {
    use plexspaces_proto::application::v1::ApplicationSpec;

    let node = NodeBuilder::new("test-node")
        .with_in_memory_backends()
        .build()
        .await;
    let spec = |tenant: &str| ApplicationSpec {
        name: "chat".to_string(),
        tenant_id: tenant.to_string(),
        ..Default::default()
    };

    node.service_locator().freeze_auth_disabled(false).unwrap();
    for reserved in ["system", "SYSTEM", "plexspaces", "default"] {
        assert!(
            node.release_application_context(&spec(reserved))
                .await
                .is_none(),
            "{reserved}"
        );
    }
    let ctx = node
        .release_application_context(&spec("acme"))
        .await
        .unwrap();
    assert_eq!(ctx.tenant_id(), "acme");
}

#[tokio::test]
async fn a_release_entry_may_name_the_default_tenant_when_authentication_is_off() {
    use plexspaces_proto::application::v1::ApplicationSpec;

    let node = NodeBuilder::new("test-node")
        .with_in_memory_backends()
        .build()
        .await;
    node.service_locator().freeze_auth_disabled(true).unwrap();
    let spec = ApplicationSpec {
        name: "chat".to_string(),
        ..Default::default()
    };
    let ctx = node.release_application_context(&spec).await.unwrap();
    assert_eq!(ctx.tenant_id(), "default");
}

/// Nodes share the registry: a graceful shutdown removes the local node only, and leaves the
/// registration of a peer and the objects it hosts alive.
#[tokio::test]
async fn test_shutdown_unregisters_only_the_local_node() {
    use plexspaces_proto::node::v1::{NodeRegistration, NodeRole};
    use plexspaces_proto::object_registry::v1::{
        HealthStatus as ObjectHealth, ObjectRegistration, ObjectType,
    };

    let node = NodeBuilder::new("local")
        .with_in_memory_backends()
        .build()
        .await;
    node.initialize_services().await.unwrap();
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let node_registry = node
        .service_locator()
        .get_node_registry()
        .await
        .expect("node registry");
    for node_id in ["local", "peer"] {
        node_registry
            .register_node(
                &admin,
                NodeRegistration {
                    node_id: node_id.to_string(),
                    node_address: format!("http://{node_id}:9000"),
                    node_role: NodeRole::NodeRoleFull as i32,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let tenant = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let object_registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    object_registry
        .register(
            &tenant,
            ObjectRegistration {
                object_type: ObjectType::ObjectTypeActor as i32,
                object_id: "worker@peer".to_string(),
                object_name: "worker@peer".to_string(),
                node_id: "peer".to_string(),
                grpc_address: "http://peer:9000".to_string(),
                tenant_id: "t1".to_string(),
                namespace: "ns".to_string(),
                health_status: ObjectHealth::HealthStatusHealthy as i32,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    node.shutdown(tokio::time::Duration::from_secs(5))
        .await
        .unwrap();

    assert!(
        node_registry
            .lookup_node(&admin, "peer")
            .await
            .unwrap()
            .is_some(),
        "the peer's registration survives the local shutdown"
    );
    let hosted = object_registry
        .lookup_full(&tenant, ObjectType::ObjectTypeActor, "worker@peer")
        .await
        .unwrap()
        .expect("the peer's object is still registered");
    assert_eq!(
        hosted.health_status,
        ObjectHealth::HealthStatusHealthy as i32
    );
    let local = object_registry
        .lookup_full(&admin, ObjectType::ObjectTypeNode, "local")
        .await
        .unwrap();
    assert!(local.is_none(), "the local node unregistered itself");
}
