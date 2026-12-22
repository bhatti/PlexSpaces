// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Applications are named per tenant: two tenants may deploy the same name and neither can see
//! or touch the other's.

use super::support::*;
use crate::test_recorder::{with_gauge_recorder, GaugeRecorder};
use crate::{ApplicationError, ApplicationManagerImpl};
use plexspaces_actor::ApplicationManager as ApplicationManagerTrait;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::application::v1::ApplicationMetrics;
use plexspaces_proto::v1::application::ApplicationState;
use tokio::time::Duration;

const SHARED: &str = "shared-app";

/// Registers `name` for tenant `a` and, when given, for tenant `b`.
async fn manager_with_apps(name: &str, tenants: &[&str]) -> ApplicationManagerImpl {
    let manager = manager_with_node().await;
    for tenant in tenants {
        manager
            .register(&tenant_app_ctx(tenant, name), mock_app(name))
            .await
            .unwrap();
    }
    manager
}

fn assert_not_found<T: std::fmt::Debug>(
    result: Result<T, ApplicationError>,
    name: &str,
    other_tenant: &str,
) {
    let error = result.expect_err("another tenant's application must not be reachable");
    assert!(matches!(error, ApplicationError::NotFound(_)), "{error:?}");
    let text = error.to_string();
    assert!(text.contains(name), "{text}");
    assert!(
        !text.contains(other_tenant),
        "the error must not name the owning tenant: {text}"
    );
}

#[tokio::test]
async fn two_tenants_register_the_same_name_and_a_tenant_cannot_register_it_twice() {
    let manager = manager_with_apps(SHARED, &["tenant-a", "tenant-b"]).await;

    let again = manager
        .register(&tenant_app_ctx("tenant-a", SHARED), mock_app(SHARED))
        .await
        .unwrap_err();
    assert!(again.to_string().contains("already registered"), "{again}");

    for tenant in ["tenant-a", "tenant-b"] {
        assert_eq!(
            manager.get_state(&tenant_ctx(tenant), SHARED).await,
            Some(ApplicationState::ApplicationStateCreated),
            "{tenant}"
        );
        assert_eq!(
            manager.list_applications(&tenant_ctx(tenant)).await,
            [SHARED],
            "{tenant}"
        );
    }
}

#[tokio::test]
async fn same_named_applications_start_and_stop_independently() {
    let manager = manager_with_apps(SHARED, &["tenant-a", "tenant-b"]).await;
    let (a, b) = (tenant_ctx("tenant-a"), tenant_ctx("tenant-b"));
    let state = |ctx: RequestContext| {
        let manager = manager.clone();
        async move { manager.get_state(&ctx, SHARED).await }
    };

    manager.start(&a, SHARED).await.unwrap();
    assert_eq!(
        state(a.clone()).await,
        Some(ApplicationState::ApplicationStateRunning)
    );
    assert_eq!(
        state(b.clone()).await,
        Some(ApplicationState::ApplicationStateCreated)
    );

    manager.start(&b, SHARED).await.unwrap();
    manager
        .stop(&a, SHARED, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        state(a.clone()).await,
        Some(ApplicationState::ApplicationStateStopped)
    );
    assert_eq!(
        state(b.clone()).await,
        Some(ApplicationState::ApplicationStateRunning)
    );

    // Unregistering one leaves the other registered and running.
    manager.unregister(&a, SHARED).await.unwrap();
    assert_eq!(state(a).await, None);
    assert_eq!(
        state(b.clone()).await,
        Some(ApplicationState::ApplicationStateRunning)
    );
    manager
        .stop(&b, SHARED, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        state(b).await,
        Some(ApplicationState::ApplicationStateStopped)
    );
}

#[tokio::test]
async fn stop_all_stops_every_tenants_application_in_its_own_tenant() {
    let manager = manager_with_apps(SHARED, &["tenant-a", "tenant-b"]).await;
    for tenant in ["tenant-a", "tenant-b"] {
        manager.start(&tenant_ctx(tenant), SHARED).await.unwrap();
    }

    manager.stop_all(Duration::from_secs(5)).await.unwrap();

    for tenant in ["tenant-a", "tenant-b"] {
        assert_eq!(
            manager.get_state(&tenant_ctx(tenant), SHARED).await,
            Some(ApplicationState::ApplicationStateStopped),
            "{tenant}"
        );
    }
}

#[tokio::test]
async fn another_tenants_application_is_not_found_by_every_operation() {
    let manager = manager_with_apps("only-a", &["tenant-a"]).await;
    let b = tenant_ctx("tenant-b");
    let metrics = ApplicationMetrics {
        message_count: 9,
        ..Default::default()
    };

    assert_not_found(manager.start(&b, "only-a").await, "only-a", "tenant-a");
    assert_not_found(
        manager.stop(&b, "only-a", Duration::from_secs(1)).await,
        "only-a",
        "tenant-a",
    );
    assert_not_found(
        manager.health_check(&b, "only-a").await,
        "only-a",
        "tenant-a",
    );
    assert_not_found(manager.unregister(&b, "only-a").await, "only-a", "tenant-a");
    assert_not_found(
        manager.update_metrics(&b, "only-a", metrics.clone()).await,
        "only-a",
        "tenant-a",
    );
    assert_not_found(
        manager.merge_metrics(&b, "only-a", metrics.clone()).await,
        "only-a",
        "tenant-a",
    );
    assert_not_found(
        manager.update_actor_count(&b, "only-a", 4).await,
        "only-a",
        "tenant-a",
    );
    assert_not_found(
        manager.update_supervisor_count(&b, "only-a", 4).await,
        "only-a",
        "tenant-a",
    );

    assert_eq!(manager.get_state(&b, "only-a").await, None);
    assert!(manager.get_application_info(&b, "only-a").await.is_none());
    assert!(manager
        .get_application_metrics(&b, "only-a")
        .await
        .is_none());
    assert!(
        // The trait method reports errors as text; the text names only the requested name.
        matches!(
            manager.merge_application_metrics(&b, "only-a", metrics).await,
            Err(message) if message.contains("only-a") && !message.contains("tenant-a")
        ),
        "another tenant's application is not found"
    );
    assert!(manager.list_applications(&b).await.is_empty());
    assert!(manager
        .with_application(&b, "only-a", |_| Some(()))
        .await
        .is_none());

    // The owner is untouched by all of that and still operates normally.
    let a = tenant_ctx("tenant-a");
    assert_eq!(
        manager.get_state(&a, "only-a").await,
        Some(ApplicationState::ApplicationStateCreated)
    );
    let info = manager.get_application_info(&a, "only-a").await.unwrap();
    assert_eq!(
        (info.name.as_str(), info.tenant_id.as_str()),
        ("only-a", "tenant-a")
    );
    assert!(manager
        .with_application(&a, "only-a", |_| Some(()))
        .await
        .is_some());
    manager.start(&a, "only-a").await.unwrap();
    let stored = manager.get_application_metrics(&a, "only-a").await.unwrap();
    assert_eq!(
        stored.message_count, 0,
        "tenant-b's metrics update was refused"
    );
}

#[tokio::test]
async fn a_context_without_a_tenant_reaches_no_application() {
    let manager = manager_with_apps("only-a", &["tenant-a"]).await;

    for ctx in [
        RequestContext::new_without_auth(String::new(), "ns".to_string()),
        RequestContext::system_admin(),
    ] {
        assert_not_found(manager.start(&ctx, "only-a").await, "only-a", "tenant-a");
        assert_not_found(
            manager.unregister(&ctx, "only-a").await,
            "only-a",
            "tenant-a",
        );
        assert_eq!(manager.get_state(&ctx, "only-a").await, None);
        assert!(manager.list_applications(&ctx).await.is_empty());
    }
}

#[tokio::test]
async fn same_named_applications_keep_separate_metrics() {
    let manager = manager_with_apps(SHARED, &["tenant-a", "tenant-b"]).await;
    let (a, b) = (tenant_ctx("tenant-a"), tenant_ctx("tenant-b"));

    manager
        .update_metrics(
            &a,
            SHARED,
            ApplicationMetrics {
                message_count: 11,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager
        .merge_metrics(
            &b,
            SHARED,
            ApplicationMetrics {
                message_count: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.update_actor_count(&b, SHARED, 7).await.unwrap();

    let of_a = manager.get_application_metrics(&a, SHARED).await.unwrap();
    let of_b = manager.get_application_metrics(&b, SHARED).await.unwrap();
    assert_eq!(
        (of_a.message_count, of_a.actor_counts.get("total")),
        (11, None)
    );
    assert_eq!(
        (of_b.message_count, of_b.actor_counts.get("total")),
        (5, Some(&7))
    );
    assert_eq!(
        manager
            .get_application_info(&a, SHARED)
            .await
            .unwrap()
            .tenant_id,
        "tenant-a"
    );
    assert_eq!(
        manager
            .get_application_info(&b, SHARED)
            .await
            .unwrap()
            .tenant_id,
        "tenant-b"
    );
}

#[test]
fn gauge_series_of_same_named_applications_stay_per_tenant_scope() {
    let recorder = GaugeRecorder::default();
    let gauge = "plexspaces_application_tracked_actors";

    with_gauge_recorder(&recorder, async {
        let manager = manager_with_apps(SHARED, &["tenant-a", "tenant-b"]).await;
        let (a, b) = (tenant_ctx("tenant-a"), tenant_ctx("tenant-b"));
        manager.update_actor_count(&a, SHARED, 3).await.unwrap();
        manager.update_actor_count(&b, SHARED, 5).await.unwrap();
        assert_eq!(recorder.value(gauge, "tenant-a", SHARED), Some(3.0));
        assert_eq!(recorder.value(gauge, "tenant-b", SHARED), Some(5.0));

        // Retracting one tenant's contribution leaves the other's series alone.
        manager.unregister(&a, SHARED).await.unwrap();
        assert_eq!(recorder.value(gauge, "tenant-a", SHARED), Some(0.0));
        assert_eq!(recorder.value(gauge, "tenant-b", SHARED), Some(5.0));
    });

    assert_eq!(
        recorder.scopes_of(gauge),
        [
            ("tenant-a".to_string(), SHARED.to_string()),
            ("tenant-b".to_string(), SHARED.to_string())
        ]
    );
}
