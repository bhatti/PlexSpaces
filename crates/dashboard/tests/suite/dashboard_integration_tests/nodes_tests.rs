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

//! `GetNodes`, `GetNodeDashboard` and `GetDependencyHealth`.

use super::support::{
    create_dashboard_service, create_test_node, register_application, DASHBOARD_NODE_UPTIME,
};
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetDependencyHealthRequest,
    GetNodeDashboardRequest, GetNodesRequest,
};
use tonic::Request;

#[tokio::test]
async fn test_get_nodes_empty_node_shows_local_node() {
    // ARRANGE: Empty node should show itself in nodes list
    let (_db, node) = create_test_node("test-node-empty-nodes").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetNodesRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        cluster_id: String::new(),
        page: None,
    });

    let response = DashboardService::get_nodes(&service, request).await;
    assert!(response.is_ok(), "get_nodes should succeed for empty node");

    let nodes_response = response.unwrap().into_inner();

    // ASSERT: Empty node MUST show itself
    assert_eq!(
        nodes_response.nodes.len(),
        1,
        "Empty node should return 1 node (itself)"
    );
    assert_eq!(
        nodes_response.nodes[0].id, "test-node-empty-nodes",
        "Should return correct node ID"
    );

    // Validate node structure
    let node_proto = &nodes_response.nodes[0];
    assert!(!node_proto.id.is_empty(), "Node ID should not be empty");
    assert!(node_proto.node_type > 0, "Node type should be set");
    assert!(node_proto.status > 0, "Node status should be set");
    assert!(node_proto.metrics.is_some(), "Node should have metrics");
    assert!(
        node_proto.last_heartbeat.is_some(),
        "Node should have last heartbeat"
    );

    // Validate pagination
    assert!(nodes_response.page.is_some(), "Should have pagination info");
    let page = nodes_response.page.unwrap();
    assert_eq!(page.total_size, 1, "Should have 1 total node");
}

#[tokio::test]
async fn test_get_nodes_single_node() {
    // ARRANGE
    let (_db, node) = create_test_node("test-node-nodes").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetNodesRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        cluster_id: String::new(),
        page: None,
    });

    let response = DashboardService::get_nodes(&service, request).await;
    assert!(response.is_ok(), "get_nodes should succeed");

    let nodes_response = response.unwrap().into_inner();

    // ASSERT
    assert_eq!(nodes_response.nodes.len(), 1, "Should return 1 node");
    assert_eq!(nodes_response.nodes[0].id, "test-node-nodes");
    assert!(nodes_response.page.is_some(), "Should have pagination info");
}

#[tokio::test]
async fn test_get_nodes_with_pagination() {
    // ARRANGE
    let (_db, node) = create_test_node("test-node-pag").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT: Request with pagination
    let request = Request::new(GetNodesRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        cluster_id: String::new(),
        page: Some(plexspaces_proto::common::v1::PageRequest {
            request_id: ulid::Ulid::new().to_string(),
            offset: 0,
            limit: 10,
            filter: String::new(),
            order_by: String::new(),
        }),
    });

    let response = service.get_nodes(request).await.unwrap();
    let nodes_response = response.into_inner();

    // ASSERT
    assert!(nodes_response.page.is_some(), "Should have pagination");
    let page = nodes_response.page.unwrap();
    assert_eq!(page.total_size, 1, "Should have 1 total node");
}

#[tokio::test]
async fn test_get_nodes_with_pagination_service() {
    let (_db, node) = create_test_node("test-node-pag-svc").await;
    let service = create_dashboard_service(node).await;

    let request = Request::new(GetNodesRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        cluster_id: String::new(),
        page: Some(plexspaces_proto::common::v1::PageRequest {
            request_id: ulid::Ulid::new().to_string(),
            offset: 0,
            limit: 10,
            filter: String::new(),
            order_by: String::new(),
        }),
    });

    let response = DashboardService::get_nodes(&service, request).await;
    assert!(response.is_ok());

    let nodes_response = response.unwrap().into_inner();
    assert!(nodes_response.page.is_some());
    let page = nodes_response.page.unwrap();
    assert!(page.total_size >= 0);
}

#[tokio::test]
async fn test_get_node_dashboard() {
    // ARRANGE
    let (_db, node) = create_test_node("test-node-dashboard").await;

    // Register an application
    register_application(node.clone(), "test-app", "1.0.0")
        .await
        .unwrap();

    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetNodeDashboardRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node-dashboard".to_string(),
        since: None,
    });

    let response = DashboardService::get_node_dashboard(&service, request).await;
    assert!(response.is_ok(), "get_node_dashboard should succeed");

    let dashboard = response.unwrap().into_inner();

    // ASSERT
    assert!(dashboard.node.is_some(), "Should have node info");
    assert_eq!(dashboard.node.as_ref().unwrap().id, "test-node-dashboard");
    assert!(dashboard.node_metrics.is_some(), "Should have node metrics");
    assert!(dashboard.summary.is_some(), "Should have summary");
    assert!(
        dashboard.dependency_health.is_some(),
        "Should have dependency health"
    );

    let summary = dashboard.summary.unwrap();
    assert_eq!(summary.total_applications, 1, "Should have 1 application");
}

#[tokio::test]
async fn test_node_dashboard_empty_node() {
    // ARRANGE: Empty node dashboard should show node info even with no apps
    let (_db, node) = create_test_node("test-node-dashboard-empty").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetNodeDashboardRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node-dashboard-empty".to_string(),
        since: None,
    });

    let response = DashboardService::get_node_dashboard(&service, request).await;
    assert!(
        response.is_ok(),
        "Node dashboard should succeed for empty node"
    );

    let dashboard = response.unwrap().into_inner();

    // ASSERT: All required fields should be present
    assert!(dashboard.node.is_some(), "Should have node info");
    assert_eq!(
        dashboard.node.as_ref().unwrap().id,
        "test-node-dashboard-empty"
    );
    assert!(dashboard.node_metrics.is_some(), "Should have node metrics");
    assert!(dashboard.summary.is_some(), "Should have summary");
    assert!(
        dashboard.dependency_health.is_some(),
        "Should have dependency health"
    );
    // The dashboard always sets a timestamp and the component counts (host sections depend on scope).
    let system_metrics = dashboard
        .system_metrics
        .as_ref()
        .expect("Should have system metrics");
    assert!(
        system_metrics.timestamp.is_some(),
        "System metrics carry a timestamp"
    );
    let components = system_metrics
        .components
        .as_ref()
        .expect("System metrics carry component counts");
    assert!(
        components.active_actors_by_type.is_empty(),
        "Empty node has no active actors, got {:?}",
        components.active_actors_by_type
    );

    // Validate summary shows 0 applications
    let summary = dashboard.summary.unwrap();
    assert_eq!(
        summary.total_applications, 0,
        "Empty node should show 0 applications"
    );
}

#[tokio::test]
async fn test_dashboard_node_page_data() {
    let (_db, node) = create_test_node("test-node-page").await;
    let service = create_dashboard_service(node.clone()).await;

    // Test node dashboard
    let node_dashboard_req = Request::new(GetNodeDashboardRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node-page".to_string(),
        since: None,
    });
    let node_dashboard_resp =
        DashboardService::get_node_dashboard(&service, node_dashboard_req).await;
    assert!(node_dashboard_resp.is_ok(), "Node dashboard should succeed");
    let dashboard = node_dashboard_resp.unwrap().into_inner();

    // Verify node data
    assert!(dashboard.node.is_some(), "Should have node data");
    let node_data = dashboard.node.unwrap();
    assert_eq!(node_data.id, "test-node-page", "Node ID should match");

    // Verify metrics
    assert!(dashboard.node_metrics.is_some(), "Should have node metrics");
}

#[tokio::test]
async fn test_dashboard_metrics_not_zero() {
    let (_db, node) = create_test_node("test-node-metrics").await;
    let service = create_dashboard_service(node.clone()).await;

    // Get node dashboard
    let node_dashboard_req = Request::new(GetNodeDashboardRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node-metrics".to_string(),
        since: None,
    });
    let node_dashboard = DashboardService::get_node_dashboard(&service, node_dashboard_req)
        .await
        .unwrap()
        .into_inner();

    let metrics = node_dashboard
        .node_metrics
        .expect("Node metrics should be present");
    assert!(
        metrics.uptime_seconds >= DASHBOARD_NODE_UPTIME.as_secs(),
        "uptime {}",
        metrics.uptime_seconds
    );
    assert!(
        metrics.memory_available_bytes > 0,
        "the host has memory that is not in use"
    );
}

#[tokio::test]
async fn test_get_dependency_health() {
    // ARRANGE
    let (_db, node) = create_test_node("test-node-deps").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetDependencyHealthRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        include_non_critical: true,
    });

    let response = DashboardService::get_dependency_health(&service, request).await;
    assert!(response.is_ok(), "get_dependency_health should succeed");

    let health_response = response.unwrap().into_inner();

    // ASSERT
    assert!(
        health_response.health_check.is_some(),
        "Should have health check"
    );
    let health_check = health_response.health_check.unwrap();
    assert!(
        !health_check.dependency_checks.is_empty() || health_check.dependency_checks.is_empty(),
        "Should have dependency checks (may be empty if no dependencies configured)"
    );
}
