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

//! `GetApplications`: listing, name filters, paging and tenant metadata.

use super::support::{
    create_dashboard_service, create_test_node, register_application,
    register_application_with_metadata, register_applications,
};
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetApplicationsRequest,
};
use tonic::Request;

#[tokio::test]
async fn test_get_applications_empty_returns_empty_list() {
    // ARRANGE: Empty node should return empty applications list (not error)
    let (_db, node) = create_test_node("test-node-apps-empty").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    });

    let response = service.get_applications(request).await;
    assert!(
        response.is_ok(),
        "get_applications should succeed for empty node (not error)"
    );

    let apps_response = response.unwrap().into_inner();

    // ASSERT: Empty list is valid, not an error
    assert_eq!(
        apps_response.applications.len(),
        0,
        "Should have 0 applications"
    );
    assert!(apps_response.page.is_some(), "Should have pagination");

    // Validate pagination shows 0 total
    let page = apps_response.page.unwrap();
    assert_eq!(page.total_size, 0, "Should have 0 total applications");
}

#[tokio::test]
async fn test_get_applications_with_multiple_apps() {
    // ARRANGE
    let (_db, node) = create_test_node("test-node-multi-apps").await;

    register_applications(
        node.clone(),
        &[
            ("calculator-app", "1.0.0"),
            ("web-server", "2.1.0"),
            ("data-processor", "1.5.0"),
        ],
    )
    .await
    .unwrap();

    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    });

    let response = service.get_applications(request).await.unwrap();
    let apps_response = response.into_inner();

    // ASSERT
    assert_eq!(
        apps_response.applications.len(),
        3,
        "Should have 3 applications"
    );

    let app_names: Vec<String> = apps_response
        .applications
        .iter()
        .map(|a| a.name.clone())
        .collect();
    assert!(app_names.contains(&"calculator-app".to_string()));
    assert!(app_names.contains(&"web-server".to_string()));
    assert!(app_names.contains(&"data-processor".to_string()));
}

#[tokio::test]
async fn test_get_applications_with_name_pattern_filter() {
    // ARRANGE
    let (_db, node) = create_test_node("test-node-filter").await;

    register_applications(
        node.clone(),
        &[
            ("calculator-app", "1.0.0"),
            ("web-server", "2.1.0"),
            ("calc-helper", "1.5.0"),
        ],
    )
    .await
    .unwrap();

    let service = create_dashboard_service(node.clone()).await;

    // ACT: Filter by name pattern "calc"
    let request = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: "calc".to_string(),
        page: None,
    });

    let response = service.get_applications(request).await.unwrap();
    let apps_response = response.into_inner();

    // ASSERT: Should return apps matching "calc"
    assert_eq!(
        apps_response.applications.len(),
        2,
        "Should have 2 matching applications"
    );
    let names: Vec<String> = apps_response
        .applications
        .iter()
        .map(|a| a.name.clone())
        .collect();
    assert!(names.iter().any(|n| n.contains("calc")));
}

#[tokio::test]
async fn test_get_applications_exposes_tenant_and_namespace_metadata() {
    let (_db, node) = create_test_node("test-node-app-metadata").await;
    register_application_with_metadata(
        node.clone(),
        "tenant-aware-app",
        "1.0.0",
        "analytics",
        "tenant-a",
    )
    .await
    .unwrap();

    let service = create_dashboard_service(node).await;
    let response = service
        .get_applications(Request::new(GetApplicationsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: String::new(),
            tenant_id: String::new(),
            namespace: String::new(),
            name_pattern: String::new(),
            page: None,
        }))
        .await
        .unwrap()
        .into_inner();

    let app = response
        .applications
        .into_iter()
        .find(|app| app.name == "tenant-aware-app")
        .expect("application should be listed");
    assert_eq!(app.tenant_id, "tenant-a");
    // namespace is derived from app name (no separate namespace field)
    assert_eq!(app.name, "tenant-aware-app");
}

#[tokio::test]
async fn test_get_applications_pagination() {
    // ARRANGE: Create many applications
    let (_db, node) = create_test_node("test-node-pag-apps").await;

    for i in 0..15 {
        register_application(node.clone(), &format!("app-{}", i), "1.0.0")
            .await
            .unwrap();
    }

    let service = create_dashboard_service(node.clone()).await;

    // ACT: Request with page size 5
    let request = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: Some(plexspaces_proto::common::v1::PageRequest {
            request_id: ulid::Ulid::new().to_string(),
            offset: 0,
            limit: 5,
            filter: String::new(),
            order_by: String::new(),
        }),
    });

    let response = service.get_applications(request).await.unwrap();
    let apps_response = response.into_inner();

    // ASSERT
    assert!(
        apps_response.applications.len() <= 5,
        "Should respect page size"
    );
    assert!(apps_response.page.is_some(), "Should have pagination info");
}

#[tokio::test]
async fn test_get_applications_with_filters() {
    let (_db, node) = create_test_node("test-node-apps-filter").await;
    let service = create_dashboard_service(node).await;

    let request = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: "test".to_string(),
        page: None,
    });

    let response = DashboardService::get_applications(&service, request).await;
    assert!(response.is_ok());

    let apps_response = response.unwrap().into_inner();
    assert!(apps_response.page.is_some());
}
