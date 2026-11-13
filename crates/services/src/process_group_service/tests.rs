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

//! Process group metrics carry only the bounded scope labels.

use std::sync::Arc;

use plexspaces_actor::test_metrics::{keys, series_label_keys_async};
use plexspaces_actor::{RequestContext, RequestContextExt};

use plexspaces_actor::actor_context::{ObjectRegistry, ProcessGroupService};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::object_registry::v1::ObjectType;

use super::*;
use crate::service_locator::ServiceLocatorImpl;

const NODE_ADDRESS: &str = "http://node-1.example:8000";

/// A service on a locator holding the REAL object registry (which rejects registrations
/// without a gRPC address) and a recording metrics access.
struct Fixture {
    service: ProcessGroupServiceImpl,
    registry: Arc<dyn ObjectRegistry>,
    metrics: Arc<crate::metrics_service::RecordingMetricsAccess>,
}

async fn fixture() -> Fixture {
    let registry = plexspaces_actor::in_memory_object_registry().await;
    let metrics = Arc::new(crate::metrics_service::RecordingMetricsAccess::default());
    let locator = Arc::new(ServiceLocatorImpl::new());
    locator.register_object_registry(registry.clone()).await;
    locator.register_metrics_service_access(metrics.clone()).await;
    Fixture {
        service: ProcessGroupServiceImpl::new(
            locator,
            "node-1".to_string(),
            NODE_ADDRESS.to_string(),
        ),
        registry,
        metrics,
    }
}

fn ctx(tenant: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
}

#[tokio::test]
async fn group_and_membership_registrations_carry_the_node_address() {
    let f = fixture().await;
    let ctx = ctx("t1", "ns1");

    f.service.create_group(&ctx, "g").await.unwrap();
    f.service
        .join_group(&ctx, "g", "actor-1", vec!["topic".to_string()])
        .await
        .unwrap();

    let group = f
        .registry
        .lookup(&ctx, "pg:t1:ns1:g", Some(ObjectType::ObjectTypeProcessGroup))
        .await
        .unwrap()
        .expect("group registered");
    assert_eq!(group.grpc_address, NODE_ADDRESS);
    assert_eq!(group.node_id, "node-1");
    let member = f
        .registry
        .lookup(
            &ctx,
            "pg:t1:ns1:g:member:actor-1@node-1",
            Some(ObjectType::ObjectTypeProcessGroup),
        )
        .await
        .unwrap()
        .expect("membership registered");
    assert_eq!(member.grpc_address, NODE_ADDRESS);
}

#[tokio::test]
async fn full_lifecycle_works_against_the_real_registry() {
    let f = fixture().await;
    let ctx = ctx("t1", "ns1");

    f.service.create_group(&ctx, "g").await.unwrap();
    // The duplicate carries its typed code, which the channel backend reads through a downcast.
    let duplicate = f.service.create_group(&ctx, "g").await.unwrap_err();
    assert!(
        matches!(
            duplicate.downcast_ref::<plexspaces_service_traits::ProcessGroupError>(),
            Some(plexspaces_service_traits::ProcessGroupError::GroupAlreadyExists(_))
        ),
        "{duplicate:?}"
    );
    f.service.join_group(&ctx, "g", "a1", vec![]).await.unwrap();
    f.service.join_group(&ctx, "g", "a2", vec![]).await.unwrap();
    assert_eq!(f.service.get_members(&ctx, "g").await.unwrap(), ["a1", "a2"]);
    assert_eq!(f.service.list_groups(&ctx).await.unwrap(), ["g"]);
    assert_eq!(
        f.service
            .publish_to_group(&ctx, "g", None, Message::default())
            .await
            .unwrap(),
        2
    );

    f.service.leave_group(&ctx, "g", "a1").await.unwrap();
    assert_eq!(f.service.get_members(&ctx, "g").await.unwrap(), ["a2"]);

    f.service.delete_group(&ctx, "g").await.unwrap();
    assert!(f.service.list_groups(&ctx).await.unwrap().is_empty());
    assert!(f.service.join_group(&ctx, "g", "a3", vec![]).await.is_err());
}

#[tokio::test]
async fn a_tenant_cannot_see_or_use_another_tenants_group() {
    let f = fixture().await;
    let a = ctx("tenant-a", "ns");
    let b = ctx("tenant-b", "ns");

    f.service.create_group(&a, "shared-name").await.unwrap();
    f.service.join_group(&a, "shared-name", "a1", vec![]).await.unwrap();

    assert!(f.service.list_groups(&b).await.unwrap().is_empty());
    assert!(f.service.get_members(&b, "shared-name").await.is_err());
    assert!(f.service.join_group(&b, "shared-name", "b1", vec![]).await.is_err());
    // The same name is free in tenant B and does not disturb tenant A's group.
    f.service.create_group(&b, "shared-name").await.unwrap();
    assert!(f.service.get_members(&b, "shared-name").await.unwrap().is_empty());
    assert_eq!(f.service.get_members(&a, "shared-name").await.unwrap(), ["a1"]);
}

#[test]
fn group_operation_series_carry_exactly_tenant_id_and_namespace() {
    let series = series_label_keys_async(async {
        let f = fixture().await;
        let ctx = ctx("t1", "ns1");
        f.service.create_group(&ctx, "g").await.unwrap();
        f.service.join_group(&ctx, "g", "a1", vec![]).await.unwrap();
        f.service
            .publish_to_group(&ctx, "g", None, Message::default())
            .await
            .unwrap();
        f.service.leave_group(&ctx, "g", "a1").await.unwrap();
        f.service.delete_group(&ctx, "g").await.unwrap();
    });

    let counters: Vec<_> = series
        .iter()
        .filter(|(n, _)| n.starts_with("plexspaces_process_groups_") && n.ends_with("_total"))
        .collect();
    assert_eq!(counters.len(), 5, "{:?}", series.keys());
    for (name, label_sets) in counters {
        assert_eq!(label_sets, &[keys(&["tenant_id", "namespace"])], "{name}");
    }
    // The fan-out histogram is node-wide: no scope labels.
    assert_eq!(series["plexspaces_process_groups_fanout_size"], [Vec::<String>::new()]);
}

#[test]
fn series_do_not_grow_with_the_number_of_operations_in_a_scope() {
    let mut admitted = 0;
    let mut stranger_namespace = String::new();
    let series = series_label_keys_async(async {
        let f = fixture().await;
        let ctx = ctx("t1", "ns1");
        f.service.create_group(&ctx, "g").await.unwrap();
        for _ in 0..50 {
            f.service.join_group(&ctx, "g", "a1", vec![]).await.unwrap();
        }
        admitted = f.service.metric_scopes.admitted();
        let scope = f.service.metric_scopes.get("t1", "ns1");
        assert_eq!((scope.tenant_id.as_str(), scope.namespace.as_str()), ("t1", "ns1"));
        stranger_namespace = f.service.metric_scopes.get("t1", "never-used").namespace.clone();
    });

    let group_series: Vec<_> = series.keys().filter(|n| n.starts_with("plexspaces_process_groups_")).collect();
    assert_eq!(group_series.len(), 2, "{:?}", series.keys());
    assert_eq!(admitted, 1);
    assert_eq!(stranger_namespace, plexspaces_actor::OTHER_SCOPE_LABEL);
}

async fn service_with_metrics(
) -> (ProcessGroupServiceImpl, Arc<crate::metrics_service::RecordingMetricsAccess>) {
    let metrics = Arc::new(crate::metrics_service::RecordingMetricsAccess::default());
    let locator = Arc::new(ServiceLocatorImpl::new());
    locator.register_metrics_service_access(metrics.clone()).await;
    (
        ProcessGroupServiceImpl::new(locator, "node-1".to_string(), NODE_ADDRESS.to_string()),
        metrics,
    )
}

#[tokio::test]
async fn a_flood_of_refused_requests_takes_no_slots_here_or_in_the_metrics_service() {
    // No object registry: every operation fails after its context was built.
    let (service, metrics) = service_with_metrics().await;

    for n in 0..200 {
        let ctx = RequestContext::new_without_auth(format!("forged-{n}"), format!("ns-{n}"));
        assert!(service.create_group(&ctx, "g").await.is_err());
        assert!(service.delete_group(&ctx, "g").await.is_err());
    }

    assert_eq!(service.metric_scopes.admitted(), 0);
    assert!(metrics.admitted().is_empty());
}

#[tokio::test]
async fn a_successful_operation_admits_its_scope_here_and_in_the_metrics_service() {
    let f = fixture().await;

    f.service.create_group(&ctx("tenant-a", "prod"), "g").await.unwrap();

    assert_eq!(f.service.metric_scopes.get("tenant-a", "prod").namespace, "prod");
    assert_eq!(f.metrics.admitted(), [("tenant-a".to_string(), "prod".to_string())]);
}

#[tokio::test]
async fn failed_operations_against_the_real_registry_admit_no_scope() {
    let f = fixture().await;
    let ctx = ctx("tenant-a", "prod");

    assert!(f.service.join_group(&ctx, "missing", "a1", vec![]).await.is_err());
    assert!(f.service.get_members(&ctx, "missing").await.is_err());
    assert!(f.service.leave_group(&ctx, "missing", "a1").await.is_err());

    assert_eq!(f.service.metric_scopes.admitted(), 0);
    assert!(f.metrics.admitted().is_empty());
}

#[tokio::test]
async fn operations_of_one_tenant_stay_within_its_per_tenant_cap() {
    let f = fixture().await;

    for n in 0..plexspaces_actor::MAX_SCOPES_PER_TENANT + 10 {
        f.service.create_group(&ctx("t2", &format!("ns-{n}")), "g").await.unwrap();
    }

    assert_eq!(f.service.metric_scopes.admitted(), plexspaces_actor::MAX_SCOPES_PER_TENANT);
}

mod namespace_auth;
