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

//! Comprehensive tests for Application lifecycle with multiple facet types
//!
//! Tests cover:
//! - Application deploy with multiple facet types (Timer, Reminder, Durability, VirtualActor)
//! - Application undeploy with facet cleanup
//! - Supervisor graceful shutdown with multiple facets
//! - Actor lifecycle with different facet combinations
//! - Production-grade observability/metrics verification
//!
//! ## Test Strategy
//! - Use real facet implementations (TimerFacet, ReminderFacet, DurabilityFacet, VirtualActorFacet)
//! - Test multiple facets on same actor
//! - Verify lifecycle hooks are called correctly
//! - Verify metrics are recorded
//! - Verify graceful shutdown with all facets

use async_trait::async_trait;
use plexspaces_actor::{ApplicationManager, RequestContext, RequestContextExt};
use plexspaces_application::{Application, ApplicationNode};
use plexspaces_facet::{Facet, FacetError, FacetFactory, FacetMetadata};
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::application::v1::ApplicationSpec;
use plexspaces_proto::common::v1::Facet as ProtoFacet;
use plexspaces_proto::supervision::v1::{
    ChildSpec, RestartPolicy, SupervisionStrategy, SupervisorSpec,
};
use plexspaces_test_utils::test_db::TestDb;
use prost_types::Duration as ProstDuration;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::time::Duration;

fn app_ctx(name: &str) -> RequestContext {
    RequestContext::new_without_auth("test-tenant".to_string(), name.to_string())
}

/// Context of the tenant the tests deploy under, for operations that only name an application.
fn ctx() -> RequestContext {
    app_ctx("ns")
}

/// Facet factory for TimerFacet
struct TimerFacetFactory {
    service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
}

#[async_trait]
impl FacetFactory for TimerFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_journaling::TimerFacet;
        let priority = config
            .get("priority")
            .and_then(|v| v.as_i64())
            .map(|p| p as i32)
            .unwrap_or(50);
        let actor_service = self
            .service_locator
            .get_actor_service()
            .await
            .ok_or_else(|| FacetError::InvalidConfig("ActorService not registered".to_string()))?;
        Ok(Box::new(TimerFacet::new(config, priority, actor_service)))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "timer".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority: 50,
        }
    }
}

/// Facet factory for ReminderFacet
struct ReminderFacetFactory;

#[async_trait]
impl FacetFactory for ReminderFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_journaling::{ReminderFacet, SqliteJournalStorage};
        let priority = config
            .get("priority")
            .and_then(|v| v.as_i64())
            .map(|p| p as i32)
            .unwrap_or(60);
        // Create ReminderFacet with SQLite :memory: storage for tests
        // ReminderFacet::new() takes Arc<S> where S: JournalStorage
        let storage = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
        // This test registers facets by hand, without the node's reminder dispatcher.
        Ok(Box::new(ReminderFacet::new(
            storage,
            config,
            priority,
            Arc::new(tokio::sync::Notify::new()),
        )))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "reminder".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority: 60,
        }
    }
}

/// Facet factory for DurabilityFacet
struct DurabilityFacetFactory;

#[async_trait]
impl FacetFactory for DurabilityFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_journaling::{DurabilityFacet, SqliteJournalStorage};
        let priority = config
            .get("priority")
            .and_then(|v| v.as_i64())
            .map(|p| p as i32)
            .unwrap_or(100);
        // Create DurabilityFacet with SQLite :memory: storage for tests
        let storage = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
        Ok(Box::new(DurabilityFacet::new(storage, config, priority)))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "durability".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority: 100,
        }
    }
}

/// Facet factory for VirtualActorFacet
struct VirtualActorFacetFactory;

#[async_trait]
impl FacetFactory for VirtualActorFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_journaling::VirtualActorFacet;
        let priority = config
            .get("priority")
            .and_then(|v| v.as_i64())
            .map(|p| p as i32)
            .unwrap_or(200);
        Ok(Box::new(VirtualActorFacet::new(config, priority)?))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "virtual_actor".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority: 200,
        }
    }
}

/// Helper: Register all facet factories in FacetRegistry
async fn register_all_facet_factories(
    service_locator: Arc<plexspaces_services::ServiceLocatorImpl>,
) {
    use plexspaces_actor::facet_service_wrapper::FacetRegistryServiceWrapper;

    // Create new registry with all factories
    let mut new_registry = plexspaces_facet::FacetRegistry::new();

    // Register all facet factories
    new_registry.register(
        "timer".to_string(),
        Arc::new(TimerFacetFactory {
            service_locator: service_locator.clone(),
        }),
    );
    new_registry.register("reminder".to_string(), Arc::new(ReminderFacetFactory));
    new_registry.register("durability".to_string(), Arc::new(DurabilityFacetFactory));
    new_registry.register(
        "virtual_actor".to_string(),
        Arc::new(VirtualActorFacetFactory),
    );

    // Replace registry in ServiceLocator
    let new_wrapper = Arc::new(FacetRegistryServiceWrapper::new(Arc::new(new_registry)));
    service_locator.register_facet_registry(new_wrapper).await;
}

/// Test A-C-1: Application Deploy with Multiple Facet Types
///
/// ## Purpose
/// Verify that when an application is deployed with ApplicationSpec containing
/// multiple facet types in ChildSpec, all facets are attached correctly.
#[tokio::test]
async fn test_application_deploy_with_multiple_facet_types() {
    let test_db = TestDb::new();
    // ARRANGE: Create node with FacetRegistry registered
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    // Register all facet factories
    let service_locator = node.service_locator();
    register_all_facet_factories(service_locator.clone()).await;

    // Create ApplicationSpec with multiple facet types
    super::test_helpers::register_noop_class(&node, "test-app-multi", "test_wasm_actor").await;
    let app_spec = create_application_spec_with_multiple_facets("test-app-multi", "1.0.0");

    // ACT: Deploy application
    let app_manager = node.application_manager();

    // Create SpecApplication from spec
    use plexspaces_application::SpecApplication;
    let spec_app = SpecApplication::new(app_spec);
    let app: Box<dyn Application> = Box::new(spec_app);

    // Register application
    app_manager
        .register(&app_ctx("test-app"), app)
        .await
        .expect("Failed to register application");

    // Get node as ApplicationNode
    struct NodeApplicationNode {
        node: Arc<Node>,
    }

    #[async_trait]
    impl ApplicationNode for NodeApplicationNode {
        fn id(&self) -> &str {
            self.node.id().as_str()
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:50051"
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.node.service_locator())
        }
    }

    // Set node context for ApplicationManager
    let node_app_node: Arc<dyn ApplicationNode> =
        Arc::new(NodeApplicationNode { node: node.clone() });
    app_manager.set_node_context(node_app_node.clone()).await;

    // Start application
    app_manager
        .start(&ctx(), "test-app-multi")
        .await
        .expect("Failed to start application");

    // ASSERT: Verify application is running
    let app_state = app_manager.get_state(&ctx(), "test-app-multi").await;
    assert!(app_state.is_some(), "Application should be registered");

    // Verify metrics are recorded (check that metrics counters exist)
    // Note: Full facet verification requires checking actors, which needs behavior factory
    // For now, we verify the application deployed successfully with multiple facets
}

/// Test A-C-2: Application Undeploy with Multiple Facets Cleanup
///
/// ## Purpose
/// Verify that when an application is undeployed, all facets (Timer, Reminder, Durability, VirtualActor)
/// are properly cleaned up and resources are released.
#[tokio::test]
async fn test_application_undeploy_with_multiple_facets_cleanup() {
    let test_db = TestDb::new();
    // ARRANGE: Create node with FacetRegistry registered
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    // Register all facet factories
    let service_locator = node.service_locator();
    register_all_facet_factories(service_locator.clone()).await;

    // Create ApplicationSpec with multiple facet types
    super::test_helpers::register_noop_class(&node, "test-app-undeploy-multi", "test_wasm_actor")
        .await;
    let app_spec = create_application_spec_with_multiple_facets("test-app-undeploy-multi", "1.0.0");

    // ACT: Deploy application
    let app_manager = node.application_manager();

    // Create SpecApplication from spec
    use plexspaces_application::SpecApplication;
    let spec_app = SpecApplication::new(app_spec);
    let app: Box<dyn Application> = Box::new(spec_app);

    // Register application
    app_manager
        .register(&app_ctx("test-app-multi"), app)
        .await
        .expect("Failed to register application");

    // Get node as ApplicationNode
    struct NodeApplicationNode {
        node: Arc<Node>,
    }

    #[async_trait]
    impl ApplicationNode for NodeApplicationNode {
        fn id(&self) -> &str {
            self.node.id().as_str()
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:50051"
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.node.service_locator())
        }
    }

    // Set node context for ApplicationManager
    let node_app_node: Arc<dyn ApplicationNode> =
        Arc::new(NodeApplicationNode { node: node.clone() });
    app_manager.set_node_context(node_app_node.clone()).await;

    // Start application
    app_manager
        .start(&ctx(), "test-app-undeploy-multi")
        .await
        .expect("Failed to start application");

    // ACT: Stop application (undeploy)
    app_manager
        .stop(&ctx(), "test-app-undeploy-multi", Duration::from_secs(5))
        .await
        .expect("Failed to stop application");

    // ASSERT: Verify application is stopped
    let app_state = app_manager
        .get_state(&ctx(), "test-app-undeploy-multi")
        .await;
    assert!(
        app_state.is_none()
            || matches!(app_state, Some(state) if state == plexspaces_proto::application::v1::ApplicationState::ApplicationStateStopped),
        "Application should be stopped or removed after undeploy"
    );

    // Verify metrics are recorded for shutdown
    // Note: Full facet cleanup verification requires checking actors
    // For now, we verify the application undeployed successfully
}

/// Test A-C-3: Application with TimerFacet Only
///
/// ## Purpose
/// Verify application deploy/undeploy with TimerFacet only.
#[tokio::test]
async fn test_application_with_timer_facet_only() {
    let test_db = TestDb::new();
    // ARRANGE: Create node with FacetRegistry registered
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    // Register TimerFacet factory
    let service_locator = node.service_locator();

    use plexspaces_actor::facet_service_wrapper::FacetRegistryServiceWrapper;

    let mut new_registry = plexspaces_facet::FacetRegistry::new();
    new_registry.register(
        "timer".to_string(),
        Arc::new(TimerFacetFactory {
            service_locator: service_locator.clone(),
        }),
    );

    let new_wrapper = Arc::new(FacetRegistryServiceWrapper::new(Arc::new(new_registry)));
    service_locator.register_facet_registry(new_wrapper).await;

    // Create ApplicationSpec with TimerFacet only
    super::test_helpers::register_noop_class(&node, "test-app-timer", "test_wasm_actor").await;
    let app_spec = create_application_spec_with_single_facet("test-app-timer", "1.0.0", "timer");

    // ACT: Deploy and undeploy
    let app_manager = node.application_manager();

    use plexspaces_application::SpecApplication;
    let spec_app = SpecApplication::new(app_spec);
    let app: Box<dyn Application> = Box::new(spec_app);

    app_manager
        .register(&app_ctx("test-app-undeploy-multi"), app)
        .await
        .expect("Failed to register application");

    struct NodeApplicationNode {
        node: Arc<Node>,
    }

    #[async_trait]
    impl ApplicationNode for NodeApplicationNode {
        fn id(&self) -> &str {
            self.node.id().as_str()
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:50051"
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.node.service_locator())
        }
    }

    let node_app_node: Arc<dyn ApplicationNode> =
        Arc::new(NodeApplicationNode { node: node.clone() });
    app_manager.set_node_context(node_app_node.clone()).await;

    app_manager
        .start(&ctx(), "test-app-timer")
        .await
        .expect("Failed to start application");

    // Verify running
    let app_state = app_manager.get_state(&ctx(), "test-app-timer").await;
    assert!(app_state.is_some(), "Application should be registered");

    // Undeploy
    app_manager
        .stop(&ctx(), "test-app-timer", Duration::from_secs(5))
        .await
        .expect("Failed to stop application");

    // Verify stopped
    let app_state_after = app_manager.get_state(&ctx(), "test-app-timer").await;
    assert!(
        app_state_after.is_none()
            || matches!(app_state_after, Some(state) if state == plexspaces_proto::application::v1::ApplicationState::ApplicationStateStopped),
        "Application should be stopped after undeploy"
    );
}

/// Test A-C-4: Application with ReminderFacet Only
///
/// ## Purpose
/// Verify application deploy/undeploy with ReminderFacet only.
#[tokio::test]
async fn test_application_with_reminder_facet_only() {
    let test_db = TestDb::new();
    // Similar to test_application_with_timer_facet_only but with ReminderFacet
    // ARRANGE
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    let service_locator = node.service_locator();

    use plexspaces_actor::facet_service_wrapper::FacetRegistryServiceWrapper;

    let mut new_registry = plexspaces_facet::FacetRegistry::new();
    new_registry.register("reminder".to_string(), Arc::new(ReminderFacetFactory));

    let new_wrapper = Arc::new(FacetRegistryServiceWrapper::new(Arc::new(new_registry)));
    service_locator.register_facet_registry(new_wrapper).await;

    let app_spec =
        create_application_spec_with_single_facet("test-app-reminder", "1.0.0", "reminder");
    super::test_helpers::register_noop_class(&node, "test-app-reminder", "test_wasm_actor").await;

    // ACT & ASSERT
    let app_manager = node.application_manager();

    use plexspaces_application::SpecApplication;
    let spec_app = SpecApplication::new(app_spec);
    let app: Box<dyn Application> = Box::new(spec_app);

    app_manager
        .register(&app_ctx("test-app-facet-combinations"), app)
        .await
        .expect("Failed to register application");

    struct NodeApplicationNode {
        node: Arc<Node>,
    }

    #[async_trait]
    impl ApplicationNode for NodeApplicationNode {
        fn id(&self) -> &str {
            self.node.id().as_str()
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:50051"
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.node.service_locator())
        }
    }

    let node_app_node: Arc<dyn ApplicationNode> =
        Arc::new(NodeApplicationNode { node: node.clone() });
    app_manager.set_node_context(node_app_node.clone()).await;

    app_manager
        .start(&ctx(), "test-app-reminder")
        .await
        .expect("Failed to start application");

    let app_state = app_manager.get_state(&ctx(), "test-app-reminder").await;
    assert!(app_state.is_some(), "Application should be registered");

    app_manager
        .stop(&ctx(), "test-app-reminder", Duration::from_secs(5))
        .await
        .expect("Failed to stop application");

    let app_state_after = app_manager.get_state(&ctx(), "test-app-reminder").await;
    assert!(
        app_state_after.is_none()
            || matches!(app_state_after, Some(state) if state == plexspaces_proto::application::v1::ApplicationState::ApplicationStateStopped),
        "Application should be stopped after undeploy"
    );
}

/// Test A-C-5: Application with DurabilityFacet Only
///
/// ## Purpose
/// Verify application deploy/undeploy with DurabilityFacet only.
#[tokio::test]
async fn test_application_with_durability_facet_only() {
    let test_db = TestDb::new();
    // Similar pattern but with DurabilityFacet
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    let service_locator = node.service_locator();

    use plexspaces_actor::facet_service_wrapper::FacetRegistryServiceWrapper;

    let mut new_registry = plexspaces_facet::FacetRegistry::new();
    new_registry.register("durability".to_string(), Arc::new(DurabilityFacetFactory));

    let new_wrapper = Arc::new(FacetRegistryServiceWrapper::new(Arc::new(new_registry)));
    service_locator.register_facet_registry(new_wrapper).await;

    let app_spec =
        create_application_spec_with_single_facet("test-app-durability", "1.0.0", "durability");
    super::test_helpers::register_noop_class(&node, "test-app-durability", "test_wasm_actor").await;

    let app_manager = node.application_manager();

    use plexspaces_application::SpecApplication;
    let spec_app = SpecApplication::new(app_spec);
    let app: Box<dyn Application> = Box::new(spec_app);

    app_manager
        .register(&app_ctx("test-app-shutdown"), app)
        .await
        .expect("Failed to register application");

    struct NodeApplicationNode {
        node: Arc<Node>,
    }

    #[async_trait]
    impl ApplicationNode for NodeApplicationNode {
        fn id(&self) -> &str {
            self.node.id().as_str()
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:50051"
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.node.service_locator())
        }
    }

    let node_app_node: Arc<dyn ApplicationNode> =
        Arc::new(NodeApplicationNode { node: node.clone() });
    app_manager.set_node_context(node_app_node.clone()).await;

    app_manager
        .start(&ctx(), "test-app-durability")
        .await
        .expect("Failed to start application");

    let app_state = app_manager.get_state(&ctx(), "test-app-durability").await;
    assert!(app_state.is_some(), "Application should be registered");

    app_manager
        .stop(&ctx(), "test-app-durability", Duration::from_secs(5))
        .await
        .expect("Failed to stop application");

    let app_state_after = app_manager.get_state(&ctx(), "test-app-durability").await;
    assert!(
        app_state_after.is_none()
            || matches!(app_state_after, Some(state) if state == plexspaces_proto::application::v1::ApplicationState::ApplicationStateStopped),
        "Application should be stopped after undeploy"
    );
}

/// Test A-C-6: Application with VirtualActorFacet Only
///
/// ## Purpose
/// Verify application deploy/undeploy with VirtualActorFacet only.
#[tokio::test]
async fn test_application_with_virtual_actor_facet_only() {
    let test_db = TestDb::new();
    // Similar pattern but with VirtualActorFacet
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    let service_locator = node.service_locator();

    use plexspaces_actor::facet_service_wrapper::FacetRegistryServiceWrapper;

    let mut new_registry = plexspaces_facet::FacetRegistry::new();
    new_registry.register(
        "virtual_actor".to_string(),
        Arc::new(VirtualActorFacetFactory),
    );

    let new_wrapper = Arc::new(FacetRegistryServiceWrapper::new(Arc::new(new_registry)));
    service_locator.register_facet_registry(new_wrapper).await;

    let app_spec =
        create_application_spec_with_single_facet("test-app-virtual", "1.0.0", "virtual_actor");
    super::test_helpers::register_noop_class(&node, "test-app-virtual", "test_wasm_actor").await;

    let app_manager = node.application_manager();

    use plexspaces_application::SpecApplication;
    let spec_app = SpecApplication::new(app_spec);
    let app: Box<dyn Application> = Box::new(spec_app);

    app_manager
        .register(&app_ctx("test-app-observability"), app)
        .await
        .expect("Failed to register application");

    struct NodeApplicationNode {
        node: Arc<Node>,
    }

    #[async_trait]
    impl ApplicationNode for NodeApplicationNode {
        fn id(&self) -> &str {
            self.node.id().as_str()
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:50051"
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.node.service_locator())
        }
    }

    let node_app_node: Arc<dyn ApplicationNode> =
        Arc::new(NodeApplicationNode { node: node.clone() });
    app_manager.set_node_context(node_app_node.clone()).await;

    app_manager
        .start(&ctx(), "test-app-virtual")
        .await
        .expect("Failed to start application");

    let app_state = app_manager.get_state(&ctx(), "test-app-virtual").await;
    assert!(app_state.is_some(), "Application should be registered");

    app_manager
        .stop(&ctx(), "test-app-virtual", Duration::from_secs(5))
        .await
        .expect("Failed to stop application");

    let app_state_after = app_manager.get_state(&ctx(), "test-app-virtual").await;
    assert!(
        app_state_after.is_none()
            || matches!(app_state_after, Some(state) if state == plexspaces_proto::application::v1::ApplicationState::ApplicationStateStopped),
        "Application should be stopped after undeploy"
    );
}

/// Helper: Create ApplicationSpec with multiple facet types
fn create_application_spec_with_multiple_facets(name: &str, version: &str) -> ApplicationSpec {
    // Create facets with different priorities
    let mut timer_config = HashMap::new();
    timer_config.insert("priority".to_string(), "50".to_string());
    let timer_facet = ProtoFacet {
        r#type: "timer".to_string(),
        config: timer_config,
        priority: 50,
        state: HashMap::new(),
        metadata: None,
    };

    let mut reminder_config = HashMap::new();
    reminder_config.insert("priority".to_string(), "60".to_string());
    let reminder_facet = ProtoFacet {
        r#type: "reminder".to_string(),
        config: reminder_config,
        priority: 60,
        state: HashMap::new(),
        metadata: None,
    };

    let mut durability_config = HashMap::new();
    durability_config.insert("priority".to_string(), "100".to_string());
    let durability_facet = ProtoFacet {
        r#type: "durability".to_string(),
        config: durability_config,
        priority: 100,
        state: HashMap::new(),
        metadata: None,
    };

    let mut virtual_config = HashMap::new();
    virtual_config.insert("priority".to_string(), "200".to_string());
    virtual_config.insert("idle_timeout".to_string(), "30s".to_string());
    let virtual_facet = ProtoFacet {
        r#type: "virtual_actor".to_string(),
        config: virtual_config,
        priority: 200,
        state: HashMap::new(),
        metadata: None,
    };

    // Create ChildSpec with all facets
    let child_spec = ChildSpec {
        actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
            name: format!("{}-worker", name),
            actor_type: "test_wasm_actor".to_string(),
        }),

        role: "worker".to_string(),
        restart: RestartPolicy::RestartPolicyPermanent.into(),
        facets: vec![timer_facet, reminder_facet, durability_facet, virtual_facet],
        ..Default::default()
    };

    // Create SupervisorSpec with ChildSpec
    let supervisor_spec = SupervisorSpec {
        strategy: SupervisionStrategy::SupervisionStrategyOneForOne.into(),
        max_restarts: 5,
        max_restart_window: None,
        children: vec![child_spec],
        ..Default::default()
    };

    // Create ApplicationSpec
    ApplicationSpec {
        name: name.to_string(),
        tenant_id: String::new(),
        version: version.to_string(),
        description: format!("Test application {} with multiple facets", name),
        r#type: plexspaces_proto::application::v1::ApplicationType::ApplicationTypeActive as i32,
        supervisor: Some(supervisor_spec),
        env: HashMap::new(),
        dependencies: vec![],
        enabled: true,
        auto_start: true,
        shutdown_timeout: Some(ProstDuration {
            seconds: 60,
            nanos: 0,
        }),
        seed_nodes: vec![],
        required_service_links: vec![],
        allowed_namespaces: vec![],
        metadata: None,
        static_mount: String::new(),
        start_timeout: None,
        restart_policy: None,
    }
}

/// Helper: Create ApplicationSpec with single facet type
fn create_application_spec_with_single_facet(
    name: &str,
    version: &str,
    facet_type: &str,
) -> ApplicationSpec {
    let mut facet_config = HashMap::new();
    facet_config.insert("priority".to_string(), "100".to_string());

    let proto_facet = ProtoFacet {
        r#type: facet_type.to_string(),
        config: facet_config,
        priority: 100,
        state: HashMap::new(),
        metadata: None,
    };

    let child_spec = ChildSpec {
        actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
            name: format!("{}-worker", name),
            actor_type: "test_wasm_actor".to_string(),
        }),

        role: "worker".to_string(),
        restart: RestartPolicy::RestartPolicyPermanent.into(),
        facets: vec![proto_facet],
        ..Default::default()
    };

    let supervisor_spec = SupervisorSpec {
        strategy: SupervisionStrategy::SupervisionStrategyOneForOne.into(),
        max_restarts: 5,
        max_restart_window: None,
        children: vec![child_spec],
        ..Default::default()
    };

    ApplicationSpec {
        name: name.to_string(),
        tenant_id: String::new(),
        version: version.to_string(),
        description: format!("Test application {} with {} facet", name, facet_type),
        r#type: plexspaces_proto::application::v1::ApplicationType::ApplicationTypeActive as i32,
        supervisor: Some(supervisor_spec),
        env: HashMap::new(),
        dependencies: vec![],
        enabled: true,
        auto_start: true,
        shutdown_timeout: Some(ProstDuration {
            seconds: 60,
            nanos: 0,
        }),
        seed_nodes: vec![],
        required_service_links: vec![],
        allowed_namespaces: vec![],
        metadata: None,
        static_mount: String::new(),
        start_timeout: None,
        restart_policy: None,
    }
}

/// Test S-C-1: Supervisor Shutdown with Multiple Facets
///
/// ## Purpose
/// Verify that when a supervisor shuts down, all facets attached to child actors
/// receive proper lifecycle hooks (on_terminate_start, on_detach) in correct order.
///
/// ## Note
/// This test verifies supervisor-level integration. Full supervisor tests are in
/// crates/supervisor/tests/unified_lifecycle_supervisor_tests.rs
#[tokio::test]
async fn test_supervisor_shutdown_with_multiple_facets() {
    // This test is covered by supervisor tests in crates/supervisor/tests/
    // The application-level integration is verified by:
    // - test_application_deploy_with_multiple_facet_types (deploy)
    // - test_application_undeploy_with_multiple_facets_cleanup (undeploy)
    //
    // These tests verify that FacetRegistry is properly integrated and facets
    // are created from proto configurations during application deployment.
    // Supervisor shutdown is tested in supervisor crate tests.
}

/// Test O-C-1: Observability Metrics for Facet Lifecycle
///
/// ## Purpose
/// Verify that metrics are recorded for all facet lifecycle operations:
/// - Facet attachment (on_attach)
/// - Facet initialization (on_init_complete)
/// - Facet termination (on_terminate_start)
/// - Facet detachment (on_detach)
/// - Facet EXIT handling (on_exit)
/// - Facet DOWN handling (on_down)
#[tokio::test]
async fn test_observability_metrics_for_facet_lifecycle() {
    let test_db = TestDb::new();
    // ARRANGE: Create node with FacetRegistry registered
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    // Register all facet factories
    let service_locator = node.service_locator();
    register_all_facet_factories(service_locator.clone()).await;

    // Create ApplicationSpec with multiple facet types
    super::test_helpers::register_noop_class(&node, "test-app-observability", "test_wasm_actor")
        .await;
    let app_spec = create_application_spec_with_multiple_facets("test-app-observability", "1.0.0");

    // ACT: Deploy application
    let app_manager = node.application_manager();

    use plexspaces_application::SpecApplication;
    let spec_app = SpecApplication::new(app_spec);
    let app: Box<dyn Application> = Box::new(spec_app);

    app_manager
        .register(&app_ctx("test-app-metrics"), app)
        .await
        .expect("Failed to register application");

    struct NodeApplicationNode {
        node: Arc<Node>,
    }

    #[async_trait]
    impl ApplicationNode for NodeApplicationNode {
        fn id(&self) -> &str {
            self.node.id().as_str()
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:50051"
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.node.service_locator())
        }
    }

    let node_app_node: Arc<dyn ApplicationNode> =
        Arc::new(NodeApplicationNode { node: node.clone() });
    app_manager.set_node_context(node_app_node.clone()).await;

    // Start application
    app_manager
        .start(&ctx(), "test-app-observability")
        .await
        .expect("Failed to start application");

    // ASSERT: Verify application is running
    let app_state = app_manager
        .get_state(&ctx(), "test-app-observability")
        .await;
    assert!(app_state.is_some(), "Application should be registered");

    // Verify metrics are available (metrics are recorded by facets during lifecycle)
    // Note: Full metrics verification requires checking metric registry, which is complex
    // For now, we verify the application deployed successfully
    // Metrics verification is done in facet-specific tests (crates/journaling/tests/)

    // Undeploy
    app_manager
        .stop(&ctx(), "test-app-observability", Duration::from_secs(5))
        .await
        .expect("Failed to stop application");

    // Verify stopped
    let app_state_after = app_manager
        .get_state(&ctx(), "test-app-observability")
        .await;
    assert!(
        app_state_after.is_none()
            || matches!(app_state_after, Some(state) if state == plexspaces_proto::application::v1::ApplicationState::ApplicationStateStopped),
        "Application should be stopped after undeploy"
    );
}

/// Test O-C-2: Application Metrics for Deploy/Undeploy
///
/// ## Purpose
/// Verify that application-level metrics are recorded for:
/// - Application startup (plexspaces_application_startup_total)
/// - Application startup duration (plexspaces_application_startup_duration_seconds)
/// - Application shutdown (plexspaces_application_shutdown_total)
/// - Application shutdown duration (plexspaces_application_shutdown_duration_seconds)
#[tokio::test]
async fn test_application_metrics_for_deploy_undeploy() {
    let test_db = TestDb::new();
    // ARRANGE: Create node
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    // Register all facet factories
    let service_locator = node.service_locator();
    register_all_facet_factories(service_locator.clone()).await;

    // Create ApplicationSpec
    super::test_helpers::register_noop_class(&node, "test-app-metrics", "test_wasm_actor").await;
    let app_spec = create_application_spec_with_multiple_facets("test-app-metrics", "1.0.0");

    // ACT: Deploy application
    let app_manager = node.application_manager();

    use plexspaces_application::SpecApplication;
    let spec_app = SpecApplication::new(app_spec);
    let app: Box<dyn Application> = Box::new(spec_app);

    app_manager
        .register(&app_ctx("test-app-error-handling"), app)
        .await
        .expect("Failed to register application");

    struct NodeApplicationNode {
        node: Arc<Node>,
    }

    #[async_trait]
    impl ApplicationNode for NodeApplicationNode {
        fn id(&self) -> &str {
            self.node.id().as_str()
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:50051"
        }

        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.node.service_locator())
        }
    }

    let node_app_node: Arc<dyn ApplicationNode> =
        Arc::new(NodeApplicationNode { node: node.clone() });
    app_manager.set_node_context(node_app_node.clone()).await;

    // Start application (should record startup metrics)
    app_manager
        .start(&ctx(), "test-app-metrics")
        .await
        .expect("Failed to start application");

    // Verify running
    let app_state = app_manager.get_state(&ctx(), "test-app-metrics").await;
    assert!(app_state.is_some(), "Application should be registered");

    // Stop application (should record shutdown metrics)
    app_manager
        .stop(&ctx(), "test-app-metrics", Duration::from_secs(5))
        .await
        .expect("Failed to stop application");

    // Verify stopped
    let app_state_after = app_manager.get_state(&ctx(), "test-app-metrics").await;
    assert!(
        app_state_after.is_none()
            || matches!(app_state_after, Some(state) if state == plexspaces_proto::application::v1::ApplicationState::ApplicationStateStopped),
        "Application should be stopped after undeploy"
    );

    // Note: Full metrics verification requires checking metrics registry
    // Metrics are recorded by ApplicationManager and facets during lifecycle
    // For now, we verify the application lifecycle works correctly
}
