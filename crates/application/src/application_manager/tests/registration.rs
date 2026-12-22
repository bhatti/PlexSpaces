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
    manager
        .set_node_context(Arc::new(RegistryNode::new(registry.clone())))
        .await;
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

    manager
        .register(&caller, mock_app("billing"))
        .await
        .unwrap();

    let written = entries().await;
    assert_eq!(written.len(), 1);
    assert_eq!(
        (
            written[0].object_name.as_str(),
            written[0].namespace.as_str(),
            written[0].tenant_id.as_str()
        ),
        ("billing", "billing", TENANT),
        "register writes the application name as the namespace"
    );
    let info = manager
        .get_application_info(&caller, "billing")
        .await
        .unwrap();
    assert_eq!(
        info.namespace, "billing",
        "ApplicationInfo reports the same namespace"
    );

    manager.unregister(&caller, "billing").await.unwrap();
    assert!(
        entries().await.is_empty(),
        "unregister removes exactly the entry register wrote"
    );
}

#[tokio::test]
async fn an_application_cannot_be_registered_without_a_tenant() {
    let manager = ApplicationManagerImpl::new();
    let app = mock_app("tenantless-app");
    let no_tenant = RequestContext::new_without_auth(String::new(), "tenantless-app".to_string());

    let error = manager.register(&no_tenant, app).await.unwrap_err();

    assert!(
        matches!(error, ApplicationError::ConfigError(_)),
        "{error:?}"
    );
    assert!(
        matches!(
            manager.health_check(&ctx(), "tenantless-app").await,
            Err(crate::ApplicationError::NotFound(_))
        ),
        "nothing was registered"
    );
}

#[tokio::test]
async fn an_application_with_a_blank_name_is_refused() {
    let manager = ApplicationManagerImpl::new();

    for name in ["", "  "] {
        let error = manager.register(&ctx(), mock_app(name)).await.unwrap_err();
        assert!(
            matches!(&error, ApplicationError::ConfigError(m) if m.contains("non-empty name")),
            "{error:?}"
        );
    }
}

/// A native application whose spec names `tenant` (empty: none).
fn native_app(name: &str, tenant: &str) -> Box<SpecApplication> {
    let mut spec = application_spec(name, None);
    spec.tenant_id = tenant.to_string();
    Box::new(SpecApplication::new(spec))
}

#[tokio::test]
async fn the_declared_stop_limit_is_the_positive_shutdown_timeout_of_the_spec() {
    let manager = ApplicationManagerImpl::new();
    for (name, seconds) in [
        ("unset", None),
        ("zero", Some(0)),
        ("negative", Some(-4)),
        ("set", Some(12)),
    ] {
        let mut spec = application_spec(name, None);
        spec.shutdown_timeout = seconds.map(|seconds| prost_types::Duration { seconds, nanos: 0 });
        manager
            .register(&app_ctx(name), Box::new(SpecApplication::new(spec)))
            .await
            .unwrap();
    }

    let declared = |name: &'static str| {
        let manager = &manager;
        async move { manager.declared_shutdown_timeout(&ctx(), name).await }
    };

    assert_eq!(declared("unset").await, None);
    assert_eq!(declared("zero").await, None);
    assert_eq!(declared("negative").await, None);
    assert_eq!(declared("set").await, Some(Duration::from_secs(12)));
    assert_eq!(declared("absent").await, None);
}

#[tokio::test]
async fn a_declared_stop_limit_beyond_the_shutdown_maximum_is_recorded_as_the_maximum() {
    let manager = ApplicationManagerImpl::new();
    let one_year = 365 * 24 * 60 * 60;
    for (name, seconds) in [("max", i64::MAX), ("year", one_year)] {
        let mut spec = application_spec(name, None);
        spec.shutdown_timeout = Some(prost_types::Duration { seconds, nanos: 0 });
        manager
            .register(&app_ctx(name), Box::new(SpecApplication::new(spec)))
            .await
            .unwrap();
    }
    let maximum =
        Duration::from_secs(plexspaces_common::release_config::MAX_SHUTDOWN_TIMEOUT_SECONDS);

    assert_eq!(
        manager.declared_shutdown_timeout(&ctx(), "max").await,
        Some(maximum)
    );
    assert_eq!(
        manager.declared_shutdown_timeout(&ctx(), "year").await,
        Some(maximum)
    );
}

#[tokio::test]
async fn a_spec_without_a_tenant_is_stamped_with_the_registering_tenant() {
    let manager = ApplicationManagerImpl::new();
    let app = native_app("stamped-app", "");
    assert_eq!(app.tenant_id(), "", "nothing is bound before registration");

    // The step of `register` that binds the application, on an instance we keep a handle to.
    manager
        .prepare_registration(&app_ctx("stamped-app"), app.as_ref())
        .await
        .unwrap();

    assert_eq!(app.tenant_id(), TENANT, "the registering tenant is bound");
    assert_eq!(app.spec().tenant_id, "", "the spec itself is not rewritten");
}

#[tokio::test]
async fn a_spec_naming_the_registering_tenant_is_accepted() {
    let manager = ApplicationManagerImpl::new();

    manager
        .register(
            &app_ctx("same-tenant-app"),
            native_app("same-tenant-app", TENANT),
        )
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
        .register(
            &app_ctx("foreign-app"),
            native_app("foreign-app", "other-tenant"),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(&error, ApplicationError::ConfigError(message) if message.contains("other-tenant") && message.contains(TENANT)),
        "{error:?}"
    );
    assert!(manager.list_applications(&ctx()).await.is_empty());
    let other = tenant_ctx("other-tenant");
    assert!(
        manager.list_applications(&other).await.is_empty(),
        "not registered for the named tenant either"
    );
}

#[tokio::test]
async fn an_application_bound_to_one_tenant_cannot_be_bound_to_another() {
    let app = native_app("rebind-app", "");
    app.bind_tenant("tenant-a").unwrap();
    app.bind_tenant("tenant-a").unwrap();

    let error = app.bind_tenant("tenant-b").unwrap_err();

    assert!(
        matches!(error, ApplicationError::ConfigError(_)),
        "{error:?}"
    );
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

    let refused = manager
        .prepare_registration(&app_ctx("dup-app"), second.as_ref())
        .await;

    assert!(
        matches!(&refused, Err(ApplicationError::AlreadyRegistered(_))),
        "{:?}",
        refused.err()
    );
    assert_eq!(
        second.tenant_id(),
        "",
        "a failed registration must not bind the instance"
    );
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
        matches!(&result, Err(crate::ApplicationError::AlreadyRegistered(_))),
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
        matches!(&result, Err(crate::ApplicationError::InvalidState { application, state, .. })
            if application == "test-app"
                && *state == plexspaces_proto::v1::application::ApplicationState::ApplicationStateRunning),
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
    assert!(
        matches!(&result, Err(crate::ApplicationError::NotFound(name)) if name == "nonexistent"),
        "{result:?}"
    );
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

    let tree = spec
        .supervisor
        .as_ref()
        .expect("the spec declares a supervisor");
    assert_eq!(
        ApplicationManagerImpl::supervisor_count_from_tree_spec(tree),
        3
    );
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

/// An application whose undeploy cleanup can fail and can be held open.
struct CleanupApplication {
    name: String,
    fail: Arc<std::sync::atomic::AtomicBool>,
    /// Signalled when the cleanup has begun.
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    /// The cleanup returns when this fires.
    release: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[async_trait::async_trait]
impl crate::Application for CleanupApplication {
    fn name(&self) -> &str {
        &self.name
    }
    fn version(&self) -> &str {
        "1.0"
    }
    async fn start(
        &mut self,
        _node: Arc<dyn crate::ApplicationNode>,
    ) -> Result<(), ApplicationError> {
        Ok(())
    }
    async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
        Ok(())
    }
    async fn cleanup_for_undeploy(&mut self) -> Result<(), ApplicationError> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).ok();
        }
        if let Some(release) = self.release.take() {
            release.await.ok();
        }
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ApplicationError::Other("cleanup failed".to_string()));
        }
        Ok(())
    }
}

fn cleanup_application(
    name: &str,
    fail: &Arc<std::sync::atomic::AtomicBool>,
) -> Box<CleanupApplication> {
    Box::new(CleanupApplication {
        name: name.to_string(),
        fail: fail.clone(),
        entered: None,
        release: None,
    })
}

/// The cleanup of an undeploy destroys what the (tenant, application id) owns, so a deploy of
/// the same id that arrives meanwhile must be refused, not wiped by it.
#[tokio::test]
async fn a_deploy_during_an_undeploy_of_the_same_id_is_refused() {
    let manager = Arc::new(ApplicationManagerImpl::new());
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let app = Box::new(CleanupApplication {
        name: "busy".to_string(),
        fail: Arc::default(),
        entered: Some(entered_tx),
        release: Some(release_rx),
    });
    manager.register(&app_ctx("busy"), app).await.unwrap();

    let unregistering = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.unregister(&ctx(), "busy").await })
    };
    entered_rx.await.unwrap();

    let refused = manager
        .register(
            &app_ctx("busy"),
            cleanup_application("busy", &Arc::default()),
        )
        .await;
    assert!(
        matches!(&refused, Err(ApplicationError::AlreadyRegistered(_))),
        "{refused:?}"
    );

    release_tx.send(()).unwrap();
    unregistering.await.unwrap().unwrap();
    manager
        .register(
            &app_ctx("busy"),
            cleanup_application("busy", &Arc::default()),
        )
        .await
        .expect("the key is free once the cleanup is done");
}

/// A client that disconnects drops the unregister future; the application must not stay
/// `Stopping` (no start, no second unregister) for good, and a cleanup that began may have
/// destroyed part of what it owned, so the application is not startable afterwards.
#[tokio::test]
async fn an_unregister_dropped_during_its_cleanup_leaves_the_application_failed_and_not_restartable(
) {
    let manager = ApplicationManagerImpl::new();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (_release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let app = Box::new(CleanupApplication {
        name: "dropped".to_string(),
        fail: Arc::default(),
        entered: Some(entered_tx),
        release: Some(release_rx),
    });
    manager.register(&app_ctx("dropped"), app).await.unwrap();

    {
        let caller = ctx();
        let unregistering = manager.unregister(&caller, "dropped");
        tokio::pin!(unregistering);
        tokio::select! {
            done = &mut unregistering => panic!("the unregister ended before its cleanup was released: {done:?}"),
            _ = entered_rx => {}
        }
        assert_eq!(
            manager.get_state(&ctx(), "dropped").await,
            Some(ApplicationState::ApplicationStateStopping)
        );
    }

    assert_failed_and_not_restartable(&manager, "dropped").await;
    manager
        .unregister(&ctx(), "dropped")
        .await
        .expect("a failed application can still be unregistered");
}

/// A drop while the unregister still waits for the application's own lock means no cleanup began,
/// so the application returns to the state it had.
#[tokio::test]
async fn an_unregister_dropped_before_its_cleanup_began_restores_the_previous_state() {
    let manager = ApplicationManagerImpl::new();
    manager
        .register(
            &app_ctx("waiting"),
            cleanup_application("waiting", &Arc::default()),
        )
        .await
        .unwrap();
    let before = manager.get_state(&ctx(), "waiting").await;
    let app = manager
        .applications
        .read()
        .await
        .values()
        .next()
        .unwrap()
        .app
        .clone();
    let held = app.lock().await;

    {
        let caller = ctx();
        let unregistering = manager.unregister(&caller, "waiting");
        tokio::pin!(unregistering);
        tokio::select! {
            biased;
            done = &mut unregistering => panic!("the lock is held: {done:?}"),
            _ = std::future::ready(()) => {}
        }
    }

    assert_eq!(manager.get_state(&ctx(), "waiting").await, before);
    assert!(manager
        .applications
        .read()
        .await
        .values()
        .next()
        .unwrap()
        .failure
        .is_none());
    drop(held);
    manager
        .unregister(&ctx(), "waiting")
        .await
        .expect("the application is still unregisterable");
}

/// A drop while the removal waits for the table lock happens after the cleanup is done, so the
/// guard finishes the removal instead of leaving a cleaned application `Failed`.
#[tokio::test]
async fn an_unregister_dropped_while_removing_the_entry_still_removes_it() {
    let manager = ApplicationManagerImpl::new();
    manager
        .register(
            &app_ctx("removing"),
            cleanup_application("removing", &Arc::default()),
        )
        .await
        .unwrap();
    let key = ApplicationManagerImpl::key(&ctx(), "removing");
    let (_app, mut guard) = manager.claim_for_unregister(&key).await.unwrap();
    guard.fail_with(crate::FailureCause::CleanupFailed);
    let mut changes = manager.state_changes.subscribe();
    let held = manager.applications.write().await;

    {
        let removing = guard.finish_removed();
        tokio::pin!(removing);
        tokio::select! {
            biased;
            _ = &mut removing => panic!("the table is locked"),
            _ = std::future::ready(()) => {}
        }
    }
    drop(held);

    changes.changed().await.expect("the removal is announced");
    assert_eq!(manager.get_state(&ctx(), "removing").await, None);
}

/// The gauges of an application whose cleanup is done go with it, also when the unregister is
/// dropped while it waits for the table lock to remove the entry.
#[test]
fn an_unregister_dropped_while_removing_the_entry_retracts_the_gauges() {
    use crate::test_recorder::{with_gauge_recorder, GaugeRecorder};

    let recorder = GaugeRecorder::default();
    let gauge = "plexspaces_application_tracked_actors";
    with_gauge_recorder(&recorder, async {
        let manager = ApplicationManagerImpl::new();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let app = Box::new(CleanupApplication {
            name: "removing".to_string(),
            fail: Arc::default(),
            entered: Some(entered_tx),
            release: Some(release_rx),
        });
        manager.register(&app_ctx("removing"), app).await.unwrap();
        manager
            .update_actor_count(&ctx(), "removing", 3)
            .await
            .unwrap();
        assert_eq!(recorder.value(gauge, TENANT, "removing"), Some(3.0));
        let mut changes = manager.state_changes.subscribe();

        let held;
        {
            let caller = ctx();
            let unregistering = manager.unregister(&caller, "removing");
            tokio::pin!(unregistering);
            tokio::select! {
                biased;
                done = &mut unregistering => panic!("the cleanup is held: {done:?}"),
                _ = entered => {}
            }
            held = manager.applications.write().await;
            release.send(()).unwrap();
            tokio::select! {
                biased;
                done = &mut unregistering => panic!("the table is locked: {done:?}"),
                _ = std::future::ready(()) => {}
            }
        }
        drop(held);

        changes.changed().await.expect("the removal is announced");
        assert_eq!(manager.get_state(&ctx(), "removing").await, None);
        assert_eq!(recorder.value(gauge, TENANT, "removing"), Some(0.0));
    });
}

/// The application is `Failed` with `CleanupFailed`: a start is refused, an unregister is allowed.
async fn assert_failed_and_not_restartable(manager: &ApplicationManagerImpl, name: &str) {
    assert_eq!(
        manager.get_state(&ctx(), name).await,
        Some(ApplicationState::ApplicationStateFailed)
    );
    let start = manager.start(&ctx(), name).await;
    assert!(
        matches!(
            &start,
            Err(ApplicationError::NotRestartable {
                cause: crate::FailureCause::CleanupFailed,
                ..
            })
        ),
        "{start:?}"
    );
}

/// A manager over a registry whose removal fails or, when `entered` is set, parks the first
/// removal until its caller is dropped.
async fn manager_whose_registry_removal(
    entered: Option<tokio::sync::oneshot::Sender<()>>,
) -> ApplicationManagerImpl {
    use plexspaces_test_utils::faulty_object_registry::FaultyObjectRegistry;
    let faulty = FaultyObjectRegistry::over(plexspaces_actor::in_memory_object_registry().await)
        .failing_unregister();
    let registry = Arc::new(match entered {
        Some(entered) => faulty.parking_first_unregister(entered),
        None => faulty,
    });
    let manager = ApplicationManagerImpl::new();
    manager
        .set_node_context(Arc::new(RegistryNode::new(registry)))
        .await;
    manager
        .register(&app_ctx("hollow"), mock_app("hollow"))
        .await
        .unwrap();
    manager
}

/// Once the cleanup has destroyed what the application owned, a failure of the last step (the
/// registry entry) must not leave it startable.
#[tokio::test]
async fn an_unregister_that_fails_after_its_cleanup_leaves_the_application_failed_and_not_restartable(
) {
    let manager = manager_whose_registry_removal(None).await;

    let failed = manager.unregister(&ctx(), "hollow").await;

    assert!(
        matches!(&failed, Err(ApplicationError::Other(m)) if m.contains("object registry")),
        "{failed:?}"
    );
    assert_failed_and_not_restartable(&manager, "hollow").await;
}

/// A caller dropped after the cleanup succeeded and before the entry is removed leaves the same state.
#[tokio::test]
async fn an_unregister_dropped_between_its_cleanup_and_the_removal_leaves_the_application_failed() {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let manager = manager_whose_registry_removal(Some(entered_tx)).await;
    {
        let caller = ctx();
        let unregistering = manager.unregister(&caller, "hollow");
        tokio::pin!(unregistering);
        tokio::select! {
            done = &mut unregistering => panic!("the unregister ended before its removal was released: {done:?}"),
            _ = entered_rx => {}
        }
    }

    assert_failed_and_not_restartable(&manager, "hollow").await;
}

/// A cleanup that failed may have destroyed part of what the application owned.
#[tokio::test]
async fn a_failed_cleanup_leaves_the_application_failed_and_the_unregister_can_be_retried() {
    let manager = ApplicationManagerImpl::new();
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    manager
        .register(&app_ctx("sticky"), cleanup_application("sticky", &fail))
        .await
        .unwrap();

    let failed = manager.unregister(&ctx(), "sticky").await;
    assert!(
        matches!(&failed, Err(ApplicationError::Other(m)) if m == "cleanup failed"),
        "{failed:?}"
    );
    assert_failed_and_not_restartable(&manager, "sticky").await;

    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    manager
        .unregister(&ctx(), "sticky")
        .await
        .expect("the retry succeeds");
    assert_eq!(manager.get_state(&ctx(), "sticky").await, None);
}

#[tokio::test]
async fn the_trait_hands_out_the_node_context_that_was_set() {
    let manager = ApplicationManagerImpl::new();
    assert!(ApplicationManagerTrait::get_node_context(&manager)
        .await
        .is_none());

    manager.set_node_context(Arc::new(MockNode::new())).await;

    let node = ApplicationManagerTrait::get_node_context(&manager)
        .await
        .expect("the context set on the manager is returned through the trait");
    assert_eq!(node.id(), "test-node");
}
