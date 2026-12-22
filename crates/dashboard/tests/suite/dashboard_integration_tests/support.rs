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

//! Fixtures shared by the dashboard integration tests: nodes, the dashboard service,
//! mock applications and behaviors.

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_application::{Application, ApplicationError, ApplicationNode};
use plexspaces_dashboard::{open_workflow_storage, DashboardServiceImpl, HealthReporterAccess};
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig, SecurityConfig};
use plexspaces_proto::storage::v1::SharedDbConfig;
use plexspaces_test_utils::test_db::TestDb;
use std::sync::Arc;

/// Simple no-op actor behavior for test spawning
pub(super) struct NoopBehavior;

#[async_trait::async_trait]
impl plexspaces_actor::Actor for NoopBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &plexspaces_actor::ActorContext,
        _message: plexspaces_proto::common::v1::Message,
    ) -> Result<(), plexspaces_actor::BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenServer
    }
}

pub(super) struct NoopFsmBehavior;

#[async_trait::async_trait]
impl plexspaces_actor::Actor for NoopFsmBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &plexspaces_actor::ActorContext,
        _message: plexspaces_proto::common::v1::Message,
    ) -> Result<(), plexspaces_actor::BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenStateMachine
    }
}

/// Register a no-op behavior for each actor type in the node's behavior registry, in each of the
/// `scopes` a test spawns from (the registry is keyed by tenant, namespace and class).
pub(super) async fn register_noop_behaviors(
    node: &Node,
    scopes: &[plexspaces_actor::RequestContext],
    types: &[&str],
) {
    use plexspaces_actor::ServiceLocator;
    let registry = node
        .service_locator()
        .get_behavior_registry()
        .await
        .unwrap();
    for scope in scopes {
        for actor_type in types {
            registry
                .register_simple(scope, "test", actor_type.to_string(), move || {
                    Box::pin(async move {
                        Ok(Box::new(NoopBehavior) as Box<dyn plexspaces_actor::Actor>)
                    })
                })
                .await
                .unwrap();
        }
    }
}

// Mock Application for testing
struct MockApplication {
    name: String,
    version: String,
}

#[async_trait::async_trait]
impl Application for MockApplication {
    fn name(&self) -> &str {
        &self.name
    }

    fn version(&self) -> &str {
        &self.version
    }

    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }

    async fn stop(&mut self, _limit: std::time::Duration) -> Result<(), ApplicationError> {
        Ok(())
    }
}

/// Helper to create a test node
pub(super) async fn create_test_node(node_id: &str) -> (TestDb, Arc<Node>) {
    use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig};
    use plexspaces_proto::storage::v1::SharedDbConfig;

    // A private DB file per node keeps parallel tests isolated; it is removed with the guard.
    let test_db = TestDb::new();
    let connection_string = test_db.url();
    let release_spec = ReleaseSpec {
        name: format!("dashboard-{node_id}"),
        version: "0.0.0".to_string(),
        runtime: Some(RuntimeConfig {
            db: Some(SharedDbConfig {
                connection_string,
                auto_migrate: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let node = Arc::new(
        NodeBuilder::new(node_id)
            .with_release_spec(release_spec)
            .with_auth_disabled()
            .build()
            .await,
    );
    node.service_locator()
        .register_security_config(SecurityConfig {
            disable_auth: true,
            oidc: None,
            ..Default::default()
        })
        .await.expect("valid security config");
    (test_db, node)
}

pub(super) async fn create_file_backed_test_node(node_id: &str) -> (TestDb, Arc<Node>, String) {
    let test_db = TestDb::new();
    let connection_string = test_db.url();
    let release_spec = ReleaseSpec {
        name: format!("dashboard-{node_id}"),
        version: "0.0.0".to_string(),
        runtime: Some(RuntimeConfig {
            db: Some(SharedDbConfig {
                connection_string: connection_string.clone(),
                auto_migrate: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };

    let node = Arc::new(
        NodeBuilder::new(node_id)
            .with_release_spec(release_spec)
            .build()
            .await,
    );
    node.service_locator()
        .register_security_config(SecurityConfig {
            disable_auth: true,
            oidc: None,
            ..Default::default()
        })
        .await.expect("valid security config");
    (test_db, node, connection_string)
}

/// Helper to create dashboard service from a node
pub(super) async fn create_dashboard_service(node: Arc<Node>) -> DashboardServiceImpl {
    let service_locator = node.service_locator();

    // NodeBuilder::build() already called initialize_services(); avoid repeating it (slow + contends under parallel tests).

    // ApplicationManager is already registered in service_locator by NodeBuilder::build()
    // Do NOT create a new one here - that would overwrite the one apps are registered in

    // ObjectRegistry is already registered via ServiceLocator initialization

    // Create HealthReporterAccess implementation
    use plexspaces_actor::PlexSpacesHealthReporter;
    let (health_reporter, _service) = PlexSpacesHealthReporter::new();
    let health_reporter = Arc::new(health_reporter);

    struct HealthReporterAccessImpl {
        health_reporter: Arc<PlexSpacesHealthReporter>,
    }

    #[async_trait::async_trait]
    impl HealthReporterAccess for HealthReporterAccessImpl {
        async fn get_detailed_health(
            &self,
            include_non_critical: bool,
        ) -> plexspaces_proto::system::v1::DetailedHealthCheck {
            self.health_reporter
                .get_detailed_health(include_non_critical)
                .await
        }
    }

    let health_access: Arc<dyn HealthReporterAccess + Send + Sync> =
        Arc::new(HealthReporterAccessImpl { health_reporter });

    // Opened once, as the node does where it builds the dashboard
    let workflow_storage = open_workflow_storage(service_locator.as_ref())
        .await
        .unwrap();
    let (host_metrics, process_sampler) = plexspaces_services::host_metrics::test_samplers();
    DashboardServiceImpl::with_health_reporter(
        service_locator,
        health_access,
        host_metrics,
        process_sampler,
        workflow_storage,
        tokio::time::Instant::now() - DASHBOARD_NODE_UPTIME,
        std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
    )
}

/// How long the node behind [`create_dashboard_service`] counts as running, so a test can assert
/// an uptime without waiting for one.
pub(super) const DASHBOARD_NODE_UPTIME: std::time::Duration = std::time::Duration::from_secs(60);

/// Helper to register a mock application
pub(super) async fn register_application(
    node: Arc<Node>,
    name: &str,
    version: &str,
) -> Result<(), ApplicationError> {
    register_application_with_metadata(node, name, version, name, "test-tenant").await
}

pub(super) async fn register_applications(
    node: Arc<Node>,
    applications: &[(&str, &str)],
) -> Result<(), ApplicationError> {
    for (name, version) in applications {
        register_application(node.clone(), name, version).await?;
    }

    Ok(())
}

pub(super) async fn register_application_with_metadata(
    node: Arc<Node>,
    name: &str,
    version: &str,
    namespace: &str,
    tenant_id: &str,
) -> Result<(), ApplicationError> {
    let app = Box::new(MockApplication {
        name: name.to_string(),
        version: version.to_string(),
    });
    let app_ctx = RequestContext::new_without_auth(tenant_id.to_string(), name.to_string());
    node.application_manager().register(&app_ctx, app).await?;

    let object_registry = node
        .service_locator()
        .object_registry()
        .await
        .expect("ObjectRegistry should be registered for dashboard tests");
    let registry_ctx =
        RequestContext::new_without_auth(tenant_id.to_string(), namespace.to_string());
    plexspaces_actor::object_registrations::register_application(
        &object_registry,
        &registry_ctx,
        name,
        version,
        node.id().as_str(),
        &format!("http://{}", node.config().listen_addr),
    )
    .await
    .map_err(|err| ApplicationError::Other(err.to_string()))?;

    Ok(())
}

pub(super) async fn enable_auth(node: &Node) {
    node.service_locator()
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: false,
            oidc: None,
            ..Default::default()
        })
        .await.expect("valid security config");
}
