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

//! Every dashboard API answers with valid data on a node that has no applications or actors.

use super::support::{create_dashboard_service, create_test_node};
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetActorsRequest, GetApplicationsRequest,
    GetDependencyHealthRequest, GetNodeDashboardRequest, GetNodesRequest, GetSummaryRequest,
    GetWorkflowsRequest,
};
use tonic::Request;

#[tokio::test]
async fn test_empty_node_all_apis_return_valid_data() {
    // ARRANGE: Create completely empty node (no apps, no actors)
    let (_db, node) = create_test_node("test-node-all-apis").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT & ASSERT: Test all API endpoints return valid data (not errors)

    // 1. Summary API
    let summary_req = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let summary_resp = DashboardService::get_summary(&service, summary_req).await;
    assert!(
        summary_resp.is_ok(),
        "Summary API should succeed for empty node"
    );
    let summary = summary_resp.unwrap().into_inner();
    assert_eq!(summary.total_nodes, 1, "Summary should show 1 node");
    assert_eq!(summary.total_clusters, 1, "Summary should show 1 cluster");

    // 2. Nodes API
    let nodes_req = Request::new(GetNodesRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        cluster_id: String::new(),
        page: None,
    });
    let nodes_resp = DashboardService::get_nodes(&service, nodes_req).await;
    assert!(
        nodes_resp.is_ok(),
        "Nodes API should succeed for empty node"
    );
    let nodes = nodes_resp.unwrap().into_inner();
    assert_eq!(nodes.nodes.len(), 1, "Nodes API should return 1 node");

    // 3. Node Dashboard API
    let node_dashboard_req = Request::new(GetNodeDashboardRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node-all-apis".to_string(),
        since: None,
    });
    let node_dashboard_resp =
        DashboardService::get_node_dashboard(&service, node_dashboard_req).await;
    assert!(
        node_dashboard_resp.is_ok(),
        "Node Dashboard API should succeed for empty node"
    );
    let node_dashboard = node_dashboard_resp.unwrap().into_inner();
    assert!(
        node_dashboard.node.is_some(),
        "Node Dashboard should have node info"
    );
    assert!(
        node_dashboard.node_metrics.is_some(),
        "Node Dashboard should have metrics"
    );
    assert!(
        node_dashboard.summary.is_some(),
        "Node Dashboard should have summary"
    );

    // 4. Applications API
    let apps_req = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    });
    let apps_resp = service.get_applications(apps_req).await;
    assert!(
        apps_resp.is_ok(),
        "Applications API should succeed for empty node (return empty list)"
    );
    let apps = apps_resp.unwrap().into_inner();
    assert_eq!(apps.applications.len(), 0, "Applications should be empty");

    // 5. Actors API
    let actors_req = Request::new(GetActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        actor_id_pattern: String::new(),
        actor_group: String::new(),
        actor_type: String::new(),
        status: String::new(),
        since: None,
        page: None,
        behavior_kind: String::new(),
    });
    let actors_resp = service.get_actors(actors_req).await;
    assert!(
        actors_resp.is_ok(),
        "Actors API should succeed for empty node (return empty list)"
    );
    let actors = actors_resp.unwrap().into_inner();
    assert_eq!(actors.actors.len(), 0, "Actors should be empty");

    // 6. Workflows API
    let mut workflows_req = Request::new(GetWorkflowsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        definition_id: String::new(),
        status: 0,
        page_size: 0,
        page_token: String::new(),
    });
    // Workflow storage is read within one tenant and namespace
    workflows_req
        .metadata_mut()
        .insert("x-tenant-id", "test-tenant".parse().unwrap());
    workflows_req
        .metadata_mut()
        .insert("x-namespace", "test-ns".parse().unwrap());
    let workflows_resp = service.get_workflows(workflows_req).await;
    assert!(
        workflows_resp.is_ok(),
        "Workflows API should succeed for empty node"
    );

    // 7. Dependency Health API
    let deps_req = Request::new(GetDependencyHealthRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        include_non_critical: true,
    });
    let deps_resp = DashboardService::get_dependency_health(&service, deps_req).await;
    assert!(
        deps_resp.is_ok(),
        "Dependency Health API should succeed for empty node"
    );
    let deps = deps_resp.unwrap().into_inner();
    assert!(deps.health_check.is_some(), "Should have health check");
}

#[tokio::test]
async fn test_dashboard_home_page_data() {
    let (_db, node) = create_test_node("test-node-home").await;
    let service = create_dashboard_service(node.clone()).await;

    // Dashboard reads local state via ServiceLocator; full node.start() (tonic server) is not required.

    // Test summary
    let summary_req = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let summary_resp = DashboardService::get_summary(&service, summary_req).await;
    assert!(summary_resp.is_ok(), "Summary should succeed");
    let summary = summary_resp.unwrap().into_inner();
    assert!(summary.total_nodes >= 1, "Should have at least 1 node");

    // Test nodes
    let nodes_req = Request::new(GetNodesRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        cluster_id: String::new(),
        page: None,
    });
    let nodes_resp = DashboardService::get_nodes(&service, nodes_req).await;
    assert!(nodes_resp.is_ok(), "Nodes should succeed");
    let nodes = nodes_resp.unwrap().into_inner();
    assert!(!nodes.nodes.is_empty(), "Should have at least 1 node");
    assert_eq!(nodes.nodes[0].id, "test-node-home", "Node ID should match");

    // Test applications (should be empty initially)
    let apps_req = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    });
    let apps_resp = service.get_applications(apps_req).await;
    assert!(apps_resp.is_ok(), "Applications should succeed");
    let apps = apps_resp.unwrap().into_inner();
    assert_eq!(
        apps.applications.len(),
        0,
        "Should have no applications initially"
    );
}
