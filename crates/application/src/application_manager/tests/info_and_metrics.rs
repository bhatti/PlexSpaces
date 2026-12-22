// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Application info, stored metrics and the bounded gauges.

use super::support::*;
use crate::application_manager::ApplicationManagerImpl;
use crate::test_recorder::{with_gauge_recorder, GaugeRecorder};
use plexspaces_actor::ApplicationManager as ApplicationManagerTrait;
use std::collections::HashMap;

/// Test: Update application metrics
#[tokio::test]
async fn test_update_metrics() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    // Update metrics
    let metrics = plexspaces_proto::application::v1::ApplicationMetrics {
        actor_counts: HashMap::from([("leader".to_string(), 1), ("worker".to_string(), 4)]),
        supervisor_count: 2,
        uptime_seconds: 100,
        message_count: 42,
        error_count: 3,
        counter_metrics: HashMap::from([("tuple_operations".to_string(), 77)]),
        latency_totals_ms: HashMap::from([("compute".to_string(), 123)]),
        latency_max_ms: HashMap::from([("compute".to_string(), 17)]),
        latency_samples: HashMap::from([("compute".to_string(), 9)]),
    };

    manager
        .update_metrics(&ctx(), "test-app", metrics.clone())
        .await
        .unwrap();

    // Verify metrics are stored
    let app_info = manager
        .get_application_info(&ctx(), "test-app")
        .await
        .unwrap();
    assert!(app_info.metrics.is_some());
    let stored_metrics = app_info.metrics.unwrap();
    // uptime_seconds is recomputed from monotonic clock on retrieval, not stored value
    assert!(stored_metrics.uptime_seconds <= 2);
    assert_eq!(stored_metrics.actor_counts.get("leader"), Some(&1));
    assert_eq!(stored_metrics.actor_counts.get("worker"), Some(&4));
    assert_eq!(stored_metrics.actor_counts.get("total"), Some(&5));
    assert_eq!(stored_metrics.supervisor_count, 2);
    assert_eq!(stored_metrics.message_count, 42);
    assert_eq!(stored_metrics.error_count, 3);
    assert_eq!(
        stored_metrics.counter_metrics.get("tuple_operations"),
        Some(&77)
    );
}

/// Test: Merge application metrics accumulates counters and preserves maxima.
#[tokio::test]
async fn test_merge_metrics_accumulates_extensible_metrics() {
    let manager = manager_with_node().await;

    manager
        .register(&app_ctx("test-app"), mock_app("test-app"))
        .await
        .unwrap();
    manager.start(&ctx(), "test-app").await.unwrap();

    let merged = manager
        .merge_metrics(
            &ctx(),
            "test-app",
            plexspaces_proto::application::v1::ApplicationMetrics {
                actor_counts: HashMap::from([("leader".to_string(), 1), ("worker".to_string(), 8)]),
                supervisor_count: 1,
                uptime_seconds: 5,
                message_count: 12,
                error_count: 1,
                counter_metrics: HashMap::from([
                    ("scatter_gather_rounds".to_string(), 3),
                    ("tuple_operations".to_string(), 18),
                ]),
                latency_totals_ms: HashMap::from([
                    ("worker".to_string(), 90),
                    ("worker.compute".to_string(), 30),
                ]),
                latency_max_ms: HashMap::from([
                    ("worker".to_string(), 20),
                    ("worker.compute".to_string(), 9),
                ]),
                latency_samples: HashMap::from([
                    ("worker".to_string(), 6),
                    ("worker.compute".to_string(), 6),
                ]),
            },
        )
        .await
        .unwrap();

    assert_eq!(merged.actor_counts.get("leader"), Some(&1));
    assert_eq!(merged.actor_counts.get("worker"), Some(&8));
    assert_eq!(merged.actor_counts.get("total"), Some(&9));
    assert_eq!(merged.message_count, 12);
    assert_eq!(merged.error_count, 1);
    assert_eq!(
        merged.counter_metrics.get("scatter_gather_rounds"),
        Some(&3)
    );
    assert_eq!(merged.counter_metrics.get("tuple_operations"), Some(&18));
    assert_eq!(merged.latency_totals_ms.get("worker"), Some(&90));
    assert_eq!(merged.latency_max_ms.get("worker"), Some(&20));
    assert_eq!(merged.latency_samples.get("worker"), Some(&6));

    let merged = manager
        .merge_metrics(
            &ctx(),
            "test-app",
            plexspaces_proto::application::v1::ApplicationMetrics {
                actor_counts: HashMap::new(),
                supervisor_count: 0,
                uptime_seconds: 7,
                message_count: 5,
                error_count: 2,
                counter_metrics: HashMap::from([
                    ("scatter_gather_rounds".to_string(), 2),
                    ("tuple_operations".to_string(), 4),
                ]),
                latency_totals_ms: HashMap::from([
                    ("worker".to_string(), 40),
                    ("worker.compute".to_string(), 11),
                ]),
                latency_max_ms: HashMap::from([
                    ("worker".to_string(), 24),
                    ("worker.compute".to_string(), 6),
                ]),
                latency_samples: HashMap::from([
                    ("worker".to_string(), 2),
                    ("worker.compute".to_string(), 2),
                ]),
            },
        )
        .await
        .unwrap();

    assert_eq!(merged.actor_counts.get("leader"), Some(&1));
    assert_eq!(merged.actor_counts.get("worker"), Some(&8));
    assert_eq!(merged.actor_counts.get("total"), Some(&9));
    assert_eq!(merged.message_count, 17);
    assert_eq!(merged.error_count, 3);
    assert_eq!(
        merged.counter_metrics.get("scatter_gather_rounds"),
        Some(&5)
    );
    assert_eq!(merged.counter_metrics.get("tuple_operations"), Some(&22));
    assert_eq!(merged.latency_totals_ms.get("worker"), Some(&130));
    assert_eq!(merged.latency_totals_ms.get("worker.compute"), Some(&41));
    assert_eq!(merged.latency_max_ms.get("worker"), Some(&24));
    assert_eq!(merged.latency_max_ms.get("worker.compute"), Some(&9));
    assert_eq!(merged.latency_samples.get("worker"), Some(&8));
    assert_eq!(merged.latency_samples.get("worker.compute"), Some(&8));

    let stored = manager
        .get_application_metrics(&ctx(), "test-app")
        .await
        .unwrap();
    assert_eq!(stored.message_count, 17);
    assert_eq!(
        stored.counter_metrics.get("scatter_gather_rounds"),
        Some(&5)
    );
}

/// Test: Get application info with full details
#[tokio::test]
async fn test_get_application_info() {
    let manager = manager_with_node().await;

    let mut app = mock_app("test-app");
    app.version = "0.2.0".to_string();

    manager.register(&app_ctx("test-app"), app).await.unwrap();

    // Get info for created application
    let app_info = manager
        .get_application_info(&ctx(), "test-app")
        .await
        .unwrap();
    assert_eq!(app_info.name, "test-app");
    assert_eq!(app_info.version, "0.2.0");
    // Note: ApplicationStateCreated maps to ApplicationStatusRunning (active by default)
    assert_eq!(
        app_info.status,
        plexspaces_proto::application::v1::ApplicationStatus::ApplicationStatusRunning as i32
    );
    assert!(app_info.deployed_at.is_some());
    assert!(app_info.metrics.is_some());

    // Start application
    manager.start(&ctx(), "test-app").await.unwrap();

    // Get info for running application
    let app_info = manager
        .get_application_info(&ctx(), "test-app")
        .await
        .unwrap();
    assert_eq!(
        app_info.status,
        plexspaces_proto::application::v1::ApplicationStatus::ApplicationStatusRunning as i32
    );
    assert!(app_info.metrics.is_some());
    let metrics = app_info.metrics.unwrap();
    // uptime_seconds is a u64, always >= 0; no assertion needed
    // tracked_actor_count is 0, so "total" key is absent (only inserted when count > 0)
    assert_eq!(metrics.actor_counts.get("total"), None);
}

/// Test: Get application info for non-existent application
#[tokio::test]
async fn test_get_application_info_nonexistent() {
    let manager = ApplicationManagerImpl::new();

    let app_info = manager.get_application_info(&ctx(), "nonexistent").await;
    assert!(app_info.is_none());
}

#[test]
fn application_gauge_labels_are_bounded_however_many_names_callers_deploy() {
    let recorder = GaugeRecorder::default();
    let deployed = plexspaces_actor::MAX_SCOPES_PER_TENANT + 30;

    with_gauge_recorder(&recorder, async {
        let manager = ApplicationManagerImpl::new();
        for n in 0..deployed {
            let name = format!("app-{n}");
            manager
                .register(&app_ctx(&name), mock_app(&name))
                .await
                .unwrap();
        }
    });

    let scopes = recorder.scopes_of("plexspaces_application_tracked_actors");
    assert_eq!(scopes.len(), plexspaces_actor::MAX_SCOPES_PER_TENANT + 1);
    assert!(scopes.contains(&(
        plexspaces_actor::OTHER_SCOPE_LABEL.to_string(),
        plexspaces_actor::OTHER_SCOPE_LABEL.to_string()
    )));
    assert!(scopes.contains(&(TENANT.to_string(), "app-0".to_string())));
    assert!(!scopes.contains(&(TENANT.to_string(), format!("app-{}", deployed - 1))));
}

#[test]
fn info_requests_are_counted_in_the_bounded_scope_of_the_application() {
    let recorder = GaugeRecorder::default();
    let counter = "plexspaces_node_application_info_requests_total";

    with_gauge_recorder(&recorder, async {
        let manager = ApplicationManagerImpl::new();
        manager
            .register(&app_ctx("app-a"), mock_app("app-a"))
            .await
            .unwrap();
        manager
            .register(&app_ctx("app-b"), mock_app("app-b"))
            .await
            .unwrap();
        manager.get_application_info(&ctx(), "app-a").await.unwrap();
        manager.get_application_info(&ctx(), "app-a").await.unwrap();
        manager.get_application_info(&ctx(), "app-b").await.unwrap();
        // A name that is not deployed has no scope and counts nowhere.
        assert!(manager
            .get_application_info(&ctx(), "caller-chosen-name")
            .await
            .is_none());
    });

    assert_eq!(recorder.counter(counter, TENANT, "app-a"), Some(2.0));
    assert_eq!(recorder.counter(counter, TENANT, "app-b"), Some(1.0));
    assert_eq!(
        recorder.counter(counter, TENANT, "caller-chosen-name"),
        None
    );
}

#[test]
fn listing_application_infos_is_not_counted_as_info_requests() {
    let recorder = GaugeRecorder::default();
    let mut names = Vec::new();

    with_gauge_recorder(&recorder, async {
        let manager = ApplicationManagerImpl::new();
        manager
            .register(&app_ctx("app-b"), mock_app("app-b"))
            .await
            .unwrap();
        manager
            .register(&app_ctx("app-a"), mock_app("app-a"))
            .await
            .unwrap();
        manager
            .register(&tenant_app_ctx("other-tenant", "app-c"), mock_app("app-c"))
            .await
            .unwrap();
        names = manager
            .list_application_infos(&ctx())
            .await
            .into_iter()
            .map(|info| info.name)
            .collect();
    });

    assert_eq!(
        names,
        ["app-a", "app-b"],
        "the caller's tenant only, sorted"
    );
    let counter = "plexspaces_node_application_info_requests_total";
    assert_eq!(recorder.counter(counter, TENANT, "app-a"), None);
    assert_eq!(recorder.counter(counter, TENANT, "app-b"), None);
}

#[tokio::test]
async fn listing_application_infos_shows_a_restricted_caller_only_the_applications_it_may_reach() {
    use plexspaces_common::{RequestContext, RequestContextExt};
    let manager = ApplicationManagerImpl::new();
    for name in ["app-a", "app-b", "app-c"] {
        manager
            .register(&app_ctx(name), mock_app(name))
            .await
            .unwrap();
    }
    let caller = |held: &[&str], admin: bool| {
        let mut skeleton = RequestContext::new_without_auth(TENANT.to_string(), String::new());
        skeleton.allowed_namespaces = held.iter().map(|n| n.to_string()).collect();
        RequestContext::from_auth(skeleton, true, None)
            .unwrap()
            .with_admin(admin)
    };
    let names = |ctx: RequestContext| {
        let manager = &manager;
        async move {
            manager
                .list_application_infos(&ctx)
                .await
                .into_iter()
                .map(|i| i.name)
                .collect::<Vec<_>>()
        }
    };

    assert_eq!(
        names(caller(&["app-a", "app-c"], false)).await,
        ["app-a", "app-c"]
    );
    assert_eq!(
        names(caller(&[], false)).await,
        Vec::<String>::new(),
        "no grant sees nothing"
    );
    assert_eq!(
        names(caller(&["*"], false)).await,
        ["app-a", "app-b", "app-c"]
    );
    assert_eq!(
        names(caller(&["app-b"], true)).await,
        ["app-a", "app-b", "app-c"],
        "an admin sees its tenant"
    );
}

#[tokio::test]
async fn the_trait_reads_apply_the_same_namespace_grant_as_the_infos_listing() {
    use plexspaces_actor::ApplicationManager as Reads;
    use plexspaces_common::{RequestContext, RequestContextExt};
    let manager = ApplicationManagerImpl::new();
    for name in ["app-a", "app-b"] {
        manager
            .register(&app_ctx(name), mock_app(name))
            .await
            .unwrap();
    }
    let mut skeleton = RequestContext::new_without_auth(TENANT.to_string(), String::new());
    skeleton.allowed_namespaces = vec!["app-a".to_string()];
    let caller = RequestContext::from_auth(skeleton, true, None).unwrap();

    assert_eq!(Reads::list_applications(&manager, &caller).await, ["app-a"]);
    assert!(Reads::get_state(&manager, &caller, "app-a").await.is_some());
    assert!(Reads::get_state(&manager, &caller, "app-b").await.is_none());
    assert!(Reads::get_application_info(&manager, &caller, "app-a")
        .await
        .is_some());
    assert!(Reads::get_application_info(&manager, &caller, "app-b")
        .await
        .is_none());
    assert!(Reads::get_application_metrics(&manager, &caller, "app-b")
        .await
        .is_none());
}

#[test]
fn applications_folded_into_other_share_gauges_by_sum_and_retract_on_unregister() {
    let recorder = GaugeRecorder::default();
    let cap = plexspaces_actor::MAX_SCOPES_PER_TENANT;
    let other = plexspaces_actor::OTHER_SCOPE_LABEL;
    let gauge = "plexspaces_application_tracked_actors";

    with_gauge_recorder(&recorder, async {
        let manager = ApplicationManagerImpl::new();
        for n in 0..cap + 2 {
            let name = format!("app-{n}");
            manager
                .register(&app_ctx(&name), mock_app(&name))
                .await
                .unwrap();
        }
        let (first, second) = (format!("app-{cap}"), format!("app-{}", cap + 1));
        manager.update_actor_count(&ctx(), &first, 3).await.unwrap();
        manager
            .update_actor_count(&ctx(), &second, 4)
            .await
            .unwrap();
        manager
            .update_actor_count(&ctx(), "app-0", 5)
            .await
            .unwrap();
        assert_eq!(recorder.value(gauge, other, other), Some(7.0));

        manager.update_actor_count(&ctx(), &first, 1).await.unwrap();
        assert_eq!(recorder.value(gauge, other, other), Some(5.0));

        manager.unregister(&ctx(), &second).await.unwrap();
        assert_eq!(recorder.value(gauge, other, other), Some(1.0));
        assert_eq!(recorder.value(gauge, TENANT, "app-0"), Some(5.0));

        manager.unregister(&ctx(), "app-0").await.unwrap();
        assert_eq!(recorder.value(gauge, TENANT, "app-0"), Some(0.0));
    });
}
