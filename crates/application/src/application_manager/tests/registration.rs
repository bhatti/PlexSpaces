// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Registering, listing and unregistering applications.

use super::support::*;
use crate::application_manager::ApplicationManagerImpl;
use crate::{ApplicationError, SpecApplication};
use plexspaces_actor::ApplicationManager as ApplicationManagerTrait;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::v1::application::ApplicationState;
use std::sync::Arc;
use tokio::time::Duration;

#[tokio::test]
async fn test_register_application() {
    let manager = ApplicationManagerImpl::new();

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();

    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateCreated)
    );
}

/// The invariant the dashboard relies on (it lists an application by its REGISTERED namespace):
/// every writer of an application's namespace uses the application name. The registry entry
/// written by `register`, the namespace `ApplicationInfo` reports and the entry `unregister`
/// removes all agree, whatever namespace the caller's own context names.
#[tokio::test]
async fn every_writer_of_an_applications_namespace_uses_the_application_name() {
    use plexspaces_actor::DiscoverOptions;
    use plexspaces_proto::object_registry::v1::ObjectType;

    let registry = plexspaces_actor::in_memory_object_registry().await;
    let manager = ApplicationManagerImpl::new();
    manager.set_node_context(Arc::new(RegistryNode::new(registry.clone()))).await;
    let caller = tenant_app_ctx(TENANT, "the-callers-own-namespace");
    let entries = || async {
        registry
            .discover(
                // system-scope: a read of every registration, to check what the manager wrote.
                &RequestContext::system_admin(),
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeApplication),
                    limit: 100,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    };

    manager.register(&caller, mock_app("billing")).await.unwrap();

    let written = entries().await;
    assert_eq!(written.len(), 1);
    assert_eq!(
        (written[0].object_name.as_str(), written[0].namespace.as_str(), written[0].tenant_id.as_str()),
        ("billing", "billing", TENANT),
        "register writes the application name as the namespace"
    );
    let info = manager.get_application_info(&caller, "billing").await.unwrap();
    assert_eq!(info.namespace, "billing", "ApplicationInfo reports the same namespace");

    manager.unregister(&caller, "billing").await.unwrap();
    assert!(entries().await.is_empty(), "unregister removes exactly the entry register wrote");
}

#[tokio::test]
async fn an_application_cannot_be_registered_without_a_tenant() {
    let manager = ApplicationManagerImpl::new();
    let app = mock_app("tenantless-app");
    let no_tenant = RequestContext::new_without_auth(String::new(), "tenantless-app".to_string());

    let error = manager.register(&no_tenant, app).await.unwrap_err();

    assert!(matches!(error, ApplicationError::ConfigError(_)), "{error:?}");
    assert!(
        matches!(manager.health_check(&ctx(), "tenantless-app").await, Err(crate::ApplicationError::NotFound(_))),
        "nothing was registered"
    );
}

/// A native application whose spec names `tenant` (empty: none).
fn native_app(name: &str, tenant: &str) -> Box<SpecApplication> {
    let mut spec = application_spec(name, None);
    spec.tenant_id = tenant.to_string();
    Box::new(SpecApplication::new(spec))
}

#[tokio::test]
async fn a_spec_without_a_tenant_is_stamped_with_the_registering_tenant() {
    let manager = ApplicationManagerImpl::new();
    let app = native_app("stamped-app", "");
    assert_eq!(app.tenant_id(), "", "nothing is bound before registration");

    manager.register(&app_ctx("stamped-app"), app).await.unwrap();

    // Read back through the manager's own table: the instance holds the bound application
    let guard = manager.applications.read().await;
    let instance = guard.values().next().expect("registered");
    let app = instance.app.lock().await;
    let native = app.as_any().downcast_ref::<SpecApplication>().unwrap();
    assert_eq!(native.tenant_id(), TENANT);
    assert_eq!(native.spec().tenant_id, "", "the spec itself is not rewritten");
}

#[tokio::test]
async fn a_spec_naming_the_registering_tenant_is_accepted() {
    let manager = ApplicationManagerImpl::new();

    manager
        .register(&app_ctx("same-tenant-app"), native_app("same-tenant-app", TENANT))
        .await
        .unwrap();

    assert_eq!(
        manager.get_state(&ctx(), "same-tenant-app").await,
        Some(ApplicationState::ApplicationStateCreated)
    );
}

#[tokio::test]
async fn a_spec_naming_another_tenant_is_refused_and_nothing_is_registered() {
    let manager = ApplicationManagerImpl::new();

    let error = manager
        .register(&app_ctx("foreign-app"), native_app("foreign-app", "other-tenant"))
        .await
        .unwrap_err();

    assert!(
        matches!(&error, ApplicationError::ConfigError(message) if message.contains("other-tenant") && message.contains(TENANT)),
        "{error:?}"
    );
    assert!(manager.list_applications(&ctx()).await.is_empty());
    let other = tenant_ctx("other-tenant");
    assert!(manager.list_applications(&other).await.is_empty(), "not registered for the named tenant either");
}

#[tokio::test]
async fn an_application_bound_to_one_tenant_cannot_be_bound_to_another() {
    let app = native_app("rebind-app", "");
    app.bind_tenant("tenant-a").unwrap();
    app.bind_tenant("tenant-a").unwrap();

    let error = app.bind_tenant("tenant-b").unwrap_err();

    assert!(matches!(error, ApplicationError::ConfigError(_)), "{error:?}");
    assert_eq!(app.tenant_id(), "tenant-a");
}

#[tokio::test]
async fn a_refused_duplicate_registration_leaves_the_instance_unbound() {
    let manager = ApplicationManagerImpl::new();
    manager
        .register(&app_ctx("dup-app"), native_app("dup-app", ""))
        .await
        .unwrap();
    let second = native_app("dup-app", "");

    let refused = manager.prepare_registration(&app_ctx("dup-app"), second.as_ref()).await;

    assert!(
        matches!(&refused, Err(ApplicationError::Other(message)) if message.contains("already registered")),
        "{:?}",
        refused.err()
    );
    assert_eq!(second.tenant_id(), "", "a failed registration must not bind the instance");
    // Bound only by a registration that is accepted: it can still be bound to another tenant
    second.bind_tenant("tenant-b").unwrap();
    assert_eq!(second.tenant_id(), "tenant-b");
}

#[tokio::test]
async fn test_register_duplicate_application() {
    let manager = ApplicationManagerImpl::new();

    let app1 = mock_app("test-app");
    let mut app2 = mock_app("test-app");
    app2.version = "0.2.0".to_string();

    manager.register(&app_ctx("test-app"), app1).await.unwrap();
    let result = manager.register(&app_ctx("test-app"), app2).await;

    assert!(
        matches!(&result, Err(crate::ApplicationError::Other(message)) if message.contains("already registered")),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_list_applications() {
    let manager = ApplicationManagerImpl::new();

    for i in 1..=3 {
        manager
            .register(
                &app_ctx(&format!("test-app-{}", i)),
                mock_app(&format!("test-app-{}", i)),
            )
            .await
            .unwrap();
    }

    let apps = manager.list_applications(&ctx()).await;
    assert_eq!(apps.len(), 3);
    assert!(apps.contains(&"test-app-1".to_string()));
    assert!(apps.contains(&"test-app-2".to_string()));
    assert!(apps.contains(&"test-app-3".to_string()));
}

/// Test: Unregister stopped application
#[tokio::test]
async fn test_unregister_stopped_application() {
    let manager = manager_with_node().await;

    let mut app = mock_app("test-app");
    let cleanup_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    app.cleanup_called = cleanup_called.clone();

    manager.register(&app_ctx("test-app"), app).await.unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();
    manager
        .stop(&ctx(), "test-app", Duration::from_secs(5))
        .await
        .unwrap();

    // Unregister should succeed for stopped application
    manager.unregister(&ctx(), "test-app").await.unwrap();

    // Application should no longer exist
    assert_eq!(manager.get_state(&ctx(), "test-app").await, None);
    assert!(manager.list_applications(&ctx()).await.is_empty());
    assert!(cleanup_called.load(std::sync::atomic::Ordering::SeqCst));
}

/// Test: Unregister running application fails
#[tokio::test]
async fn test_unregister_running_application_fails() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    // Unregister should fail for running application
    let result = manager.unregister(&ctx(), "test-app").await;
    assert!(
        matches!(&result, Err(crate::ApplicationError::Other(message))
            if message.contains("Cannot unregister application 'test-app' in state ApplicationStateRunning")),
        "{result:?}"
    );

    // Application should still exist
    assert_eq!(
        manager.get_state(&ctx(), "test-app").await,
        Some(ApplicationState::ApplicationStateRunning)
    );
}

/// Test: Unregister non-existent application fails
#[tokio::test]
async fn test_unregister_nonexistent_application_fails() {
    let manager = ApplicationManagerImpl::new();

    let result = manager.unregister(&ctx(), "nonexistent").await;
    assert!(matches!(&result, Err(crate::ApplicationError::NotFound(name)) if name == "nonexistent"), "{result:?}");
}

#[test]
fn test_count_supervisors_in_spec_counts_nested_supervisors() {
    let nested = supervisor_spec(vec![worker_child("leaf-worker")]);
    let middle = supervisor_spec(vec![
        supervisor_child("leaf-supervisor", nested),
        worker_child("middle-worker"),
    ]);
    let root = supervisor_spec(vec![
        worker_child("root-worker"),
        supervisor_child("middle-supervisor", middle),
    ]);

    let spec = application_spec("nested-supervisors", Some(root));

    let tree = spec.supervisor.as_ref().expect("the spec declares a supervisor");
    assert_eq!(ApplicationManagerImpl::supervisor_count_from_tree_spec(tree), 3);
}

#[tokio::test]
async fn test_register_seeds_supervisor_count_from_application_spec() {
    let manager = ApplicationManagerImpl::new();
    let nested = supervisor_spec(vec![worker_child("leaf-worker")]);
    let root = supervisor_spec(vec![
        worker_child("root-worker"),
        supervisor_child("sub-supervisor", nested),
    ]);
    let app = Box::new(SpecApplication::new(application_spec(
        "spec-app",
        Some(root),
    )));

    manager.register(&app_ctx("spec-app"), app).await.unwrap();

    let info = manager
        .get_application_info(&ctx(), "spec-app")
        .await
        .expect("application info should exist after registration");
    let metrics = info
        .metrics
        .expect("application info should include synthesized metrics");

    assert_eq!(metrics.supervisor_count, 2);
}
