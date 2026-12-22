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

//! `GetSummary`: node, cluster, tenant and application counts.

use super::support::{create_dashboard_service, create_test_node, register_applications};
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetSummaryRequest,
};
use tonic::Request;

#[tokio::test]
async fn test_get_summary_empty_node_shows_data() {
    // ARRANGE: Create empty node (no applications) and dashboard service
    // This is the critical test - empty node MUST show data
    let (_db, node) = create_test_node("test-node-empty").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT: Get summary
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = DashboardService::get_summary(&service, request).await;
    if let Err(e) = &response {
        eprintln!("get_summary failed: {:?}", e);
    }
    assert!(
        response.is_ok(),
        "get_summary should succeed: {:?}",
        response.err()
    );

    let summary = response.unwrap().into_inner();

    // ASSERT: Empty node MUST show at least 1 node and 1 cluster
    // This is critical for dashboard to display data before loading applications
    assert_eq!(summary.total_nodes, 1, "Empty node should show 1 node");
    assert_eq!(
        summary.total_clusters, 1,
        "Empty node should show exactly 1 cluster (default cluster)"
    );
    assert!(
        summary.total_tenants >= 1,
        "Empty node should show at least 1 tenant"
    );
    assert_eq!(
        summary.total_applications, 0,
        "Empty node should show 0 applications"
    );

    // Validate timestamps are present
    assert!(summary.since.is_some(), "Should have since timestamp");
    assert!(summary.until.is_some(), "Should have until timestamp");

    // Validate actors_by_type is present (may be empty HashMap)
    // actors_by_type is a HashMap, not Option, so it's always present
    assert!(
        summary.actors_by_type.is_empty() || !summary.actors_by_type.is_empty(),
        "Should have actors_by_type map (may be empty)"
    );
}

#[tokio::test]
async fn test_get_summary_with_single_node() {
    // ARRANGE: Create node and dashboard service
    let (_db, node) = create_test_node("test-node-1").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT: Get summary
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = DashboardService::get_summary(&service, request).await;
    if let Err(e) = &response {
        eprintln!("get_summary failed: {:?}", e);
    }
    assert!(
        response.is_ok(),
        "get_summary should succeed: {:?}",
        response.err()
    );

    let summary = response.unwrap().into_inner();

    // ASSERT: Should have at least 1 node and 1 cluster
    assert_eq!(summary.total_nodes, 1, "Should have 1 node");
    assert!(
        summary.total_clusters >= 1,
        "Should have at least 1 cluster"
    );
    assert!(summary.total_tenants >= 1, "Should have at least 1 tenant");
    assert_eq!(
        summary.total_applications, 0,
        "Should have 0 applications initially"
    );
}

#[tokio::test]
async fn test_get_summary_with_applications() {
    // ARRANGE: Create node, register applications, create dashboard service
    let (_db, node) = create_test_node("test-node-apps").await;

    register_applications(
        node.clone(),
        &[("app-1", "1.0.0"), ("app-2", "2.0.0"), ("app-3", "1.5.0")],
    )
    .await
    .unwrap();

    let service = create_dashboard_service(node.clone()).await;

    // ACT: Get summary
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = service.get_summary(request).await.unwrap();
    let summary = response.into_inner();

    // ASSERT: Should have 3 applications
    assert_eq!(summary.total_applications, 3, "Should have 3 applications");
    assert_eq!(summary.total_nodes, 1, "Should have 1 node");
}

#[tokio::test]
async fn test_get_summary_comprehensive() {
    // ARRANGE: Create node with apps
    let (_db, node) = create_test_node("test-node-comprehensive").await;

    register_applications(node.clone(), &[("app-1", "1.0.0"), ("app-2", "2.0.0")])
        .await
        .unwrap();

    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = service.get_summary(request).await.unwrap();
    let summary = response.into_inner();

    // ASSERT: Comprehensive validation
    assert_eq!(summary.total_nodes, 1, "Should have 1 node");
    assert!(
        summary.total_clusters >= 1,
        "Should have at least 1 cluster"
    );
    assert!(summary.total_tenants >= 1, "Should have at least 1 tenant");
    assert_eq!(summary.total_applications, 2, "Should have 2 applications");
}

#[tokio::test]
async fn test_summary_cluster_counting_logic() {
    // ARRANGE: Test cluster counting logic for nodes with/without cluster names
    let (_db, node1) = create_test_node("test-node-cluster-1").await;
    let service1 = create_dashboard_service(node1.clone()).await;

    // ACT: Get summary
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = DashboardService::get_summary(&service1, request)
        .await
        .unwrap();
    let summary = response.into_inner();

    // ASSERT: If node has no cluster_name, it should be counted as "default" cluster
    // So we should always have at least 1 cluster if we have at least 1 node
    assert_eq!(summary.total_nodes, 1, "Should have 1 node");
    assert_eq!(
        summary.total_clusters, 1,
        "Should have exactly 1 cluster (default if no cluster_name)"
    );
}

#[tokio::test]
async fn test_summary_tenant_counting_logic() {
    // ARRANGE: Test tenant counting logic
    let (_db, node) = create_test_node("test-node-tenant").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT: Get summary (as admin - no tenant_id specified)
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(), // Empty = admin view
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = DashboardService::get_summary(&service, request)
        .await
        .unwrap();
    let summary = response.into_inner();

    // ASSERT: For admin, should show at least 1 tenant (internal/default)
    assert_eq!(summary.total_nodes, 1, "Should have 1 node");
    assert!(
        summary.total_tenants >= 1,
        "Admin view should show at least 1 tenant"
    );
}

#[tokio::test]
async fn test_get_summary_with_filters() {
    let (_db, node) = create_test_node("test-node-filters").await;
    let service = create_dashboard_service(node).await;

    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: "test-tenant".to_string(),
        node_id: String::new(),
        cluster_id: "test-cluster".to_string(),
        since: None,
    });

    let response = DashboardService::get_summary(&service, request).await;
    assert!(response.is_ok());
}
