// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Shared fixtures of the application manager tests: contexts, a mock node and application, and
//! spec builders.

use crate::application_manager::ApplicationManagerImpl;
use crate::{Application, ApplicationError, ApplicationNode};
use async_trait::async_trait;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::application::v1::{ApplicationSpec, ApplicationType};
use plexspaces_proto::supervision::v1::{
    ChildSpec, RestartPolicy, SupervisionStrategy, SupervisorSpec,
};
use plexspaces_proto::v1::application::HealthStatus;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Tenant the single-tenant tests deploy under.
pub(super) const TENANT: &str = "test-tenant";

/// Registration context of the application `name` (the namespace is the application name).
pub(super) fn app_ctx(name: &str) -> RequestContext {
    tenant_app_ctx(TENANT, name)
}

/// Registration context of the application `name` deployed by `tenant`.
pub(super) fn tenant_app_ctx(tenant: &str, name: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), name.to_string())
}

/// Context of `tenant` for operations that only name an application.
pub(super) fn tenant_ctx(tenant: &str) -> RequestContext {
    tenant_app_ctx(tenant, "ns")
}

/// Context of [`TENANT`] for operations that only name an application.
pub(super) fn ctx() -> RequestContext {
    tenant_ctx(TENANT)
}

/// Declared **worker** instance name (must not equal a nested supervisor instance name).
pub(super) fn worker_child(instance_name: &str) -> ChildSpec {
    ChildSpec {
        actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
            name: instance_name.to_string(),
            actor_type: "test_behavior_class".to_string(),
        }),
        role: "worker".to_string(),
        restart: RestartPolicy::RestartPolicyPermanent.into(),
        ..Default::default()
    }
}

/// Declared **supervisor** instance name (behavior class `test_supervisor_class`); distinct from worker names.
pub(super) fn supervisor_child(
    supervisor_instance_name: &str,
    nested: SupervisorSpec,
) -> ChildSpec {
    ChildSpec {
        actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
            name: supervisor_instance_name.to_string(),
            actor_type: "test_supervisor_class".to_string(),
        }),
        role: "supervisor".to_string(),
        restart: RestartPolicy::RestartPolicyPermanent.into(),
        supervisor: Some(nested),
        ..Default::default()
    }
}

pub(super) fn supervisor_spec(children: Vec<ChildSpec>) -> SupervisorSpec {
    SupervisorSpec {
        strategy: SupervisionStrategy::SupervisionStrategyOneForOne.into(),
        max_restarts: 3,
        max_restart_window: None,
        children,
        ..Default::default()
    }
}

pub(super) fn application_spec(name: &str, supervisor: Option<SupervisorSpec>) -> ApplicationSpec {
    ApplicationSpec {
        name: name.to_string(),
        tenant_id: String::new(),
        version: "0.1.0".to_string(),
        description: "test application".to_string(),
        r#type: ApplicationType::ApplicationTypeActive.into(),
        dependencies: vec![],
        env: HashMap::new(),
        supervisor,
        enabled: true,
        auto_start: false,
        shutdown_timeout: None,
        seed_nodes: vec![],
        required_service_links: vec![],
        allowed_namespaces: vec![],
        metadata: None,
        static_mount: String::new(),
        start_timeout: None,
        restart_policy: None,
    }
}

// Mock Node for testing
pub(super) struct MockNode {
    id: String,
    addr: String,
}

impl MockNode {
    pub(super) fn new() -> Self {
        Self {
            id: "test-node".to_string(),
            addr: "0.0.0.0:9000".to_string(),
        }
    }
}

#[async_trait]
impl ApplicationNode for MockNode {
    fn id(&self) -> &str {
        &self.id
    }

    fn listen_addr(&self) -> &str {
        &self.addr
    }
}

/// Locator that provisions only an object registry and a node config, so the manager's
/// registry writes can be read back.
pub(super) struct RegistryLocator {
    registry: Arc<dyn plexspaces_actor::ObjectRegistry>,
    bus: Arc<plexspaces_common::event_bus::EventBus>,
}

#[async_trait]
impl plexspaces_actor::ServiceLocator for RegistryLocator {
    fn is_shutdown_requested(&self) -> bool {
        false
    }

    fn event_bus(&self) -> Arc<plexspaces_common::event_bus::EventBus> {
        self.bus.clone()
    }

    async fn request_context_for_system_operations(&self) -> RequestContext {
        RequestContext::new_without_auth("default".to_string(), "default".to_string())
    }

    async fn request_context_for_system_operations_with_namespace(
        &self,
        namespace: String,
    ) -> RequestContext {
        RequestContext::new_without_auth("default".to_string(), namespace)
    }

    async fn initialize_services(
        &self,
        _release_config: Option<plexspaces_proto::node::v1::ReleaseSpec>,
    ) -> Result<(), plexspaces_actor::ServiceInitError> {
        Ok(())
    }

    async fn is_auth_disabled(&self) -> bool {
        false
    }

    fn request_shutdown(&self) {}

    async fn get_object_registry(&self) -> Option<Arc<dyn plexspaces_actor::ObjectRegistry>> {
        Some(self.registry.clone())
    }

    async fn get_node_config(&self) -> Option<plexspaces_proto::node::v1::NodeConfig> {
        Some(plexspaces_proto::node::v1::NodeConfig {
            id: "test-node".to_string(),
            listen_addr: "0.0.0.0:9000".to_string(),
            ..Default::default()
        })
    }
}

/// A node whose service locator holds `registry`.
pub(super) struct RegistryNode {
    locator: Arc<RegistryLocator>,
}

impl RegistryNode {
    pub(super) fn new(registry: Arc<dyn plexspaces_actor::ObjectRegistry>) -> Self {
        Self {
            locator: Arc::new(RegistryLocator {
                registry,
                bus: Arc::new(plexspaces_common::event_bus::EventBus::new(Arc::new(
                    plexspaces_channel::ChannelServiceImpl::new(),
                ))),
            }),
        }
    }
}

#[async_trait]
impl ApplicationNode for RegistryNode {
    fn id(&self) -> &str {
        "test-node"
    }

    fn listen_addr(&self) -> &str {
        "0.0.0.0:9000"
    }

    fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
        Some(self.locator.clone())
    }
}

/// A manager whose node context is set, so applications can start.
pub(super) async fn manager_with_node() -> ApplicationManagerImpl {
    let manager = ApplicationManagerImpl::new();
    manager.set_node_context(Arc::new(MockNode::new())).await;
    manager
}

// Mock Application for testing
pub(super) struct MockApplication {
    pub(super) name: String,
    pub(super) version: String,
    pub(super) should_fail_start: bool,
    pub(super) should_fail_stop: bool,
    pub(super) hang_on_stop: bool,
    pub(super) cleanup_called: Arc<AtomicBool>,
}

#[async_trait]
impl Application for MockApplication {
    fn name(&self) -> &str {
        &self.name
    }

    fn version(&self) -> &str {
        &self.version
    }

    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        if self.should_fail_start {
            Err(ApplicationError::StartupFailed("mock failure".to_string()))
        } else {
            Ok(())
        }
    }

    async fn stop(&mut self, _limit: std::time::Duration) -> Result<(), ApplicationError> {
        if self.hang_on_stop {
            std::future::pending::<()>().await;
        }

        if self.should_fail_stop {
            Err(ApplicationError::ShutdownFailed("mock failure".to_string()))
        } else {
            Ok(())
        }
    }

    async fn health_check(&self) -> HealthStatus {
        HealthStatus::HealthStatusHealthy
    }

    async fn cleanup_for_undeploy(&mut self) -> Result<(), ApplicationError> {
        self.cleanup_called
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

/// A healthy mock application `name` at version 0.1.0.
pub(super) fn mock_app(name: &str) -> Box<MockApplication> {
    Box::new(MockApplication {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        should_fail_start: false,
        should_fail_stop: false,
        hang_on_stop: false,
        cleanup_called: Arc::new(AtomicBool::new(false)),
    })
}
