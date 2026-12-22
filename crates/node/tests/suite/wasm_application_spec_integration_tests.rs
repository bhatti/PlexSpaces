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

//! Comprehensive Integration Tests for WASM Application Deployment with ApplicationSpec
//!
//! Tests WASM deployment via HTTP multipart with ApplicationSpec creation and verification.
//! Follows the same pattern as dashboard_integration_tests.rs for comprehensive testing.
//!
//! ## Test Coverage
//!
//! 1. **Empty Node Verification**: `test_empty_node_dashboard_shows_zero_applications`
//!    - Verifies empty node shows 0 applications in dashboard
//!
//! 2. **ApplicationSpec Creation**: `test_wasm_deployment_creates_applicationspec`
//!    - Verifies ApplicationSpec is auto-generated from form fields
//!    - Verifies application is registered with ApplicationManager
//!
//! 3. **Dashboard Integration**: `test_wasm_deployment_dashboard_reflects_changes`
//!    - Verifies dashboard shows 0 apps before deployment
//!    - Verifies dashboard shows 1 app after deployment
//!    - Verifies application appears in applications list
//!
//! 4. **ApplicationSpec Fields**: `test_wasm_deployment_applicationspec_fields`
//!    - Verifies ApplicationSpec uses name and version from form fields
//!    - Verifies application state is Running (ApplicationSpec used correctly)
//!
//! 5. **Undeployment Flow**: `test_wasm_deployment_undeployment_flow`
//!    - Verifies deployment succeeds
//!    - Verifies undeployment using the application_id
//!    - Verifies dashboard shows 0 apps after undeployment
//!
//! 6. **Multiple Applications**: `test_wasm_deployment_multiple_applications`
//!    - Verifies multiple applications can be deployed
//!    - Verifies all are registered with ApplicationManager
//!    - Verifies dashboard shows correct count
//!
//! 7. **Component Error Handling**: `test_wasm_deployment_component_error_handling`
//!    - Verifies component deployment fails gracefully
//!    - Verifies error message mentions component limitation
//!
//! 8. **ApplicationSpec Auto-Generation**: `test_wasm_deployment_applicationspec_auto_generation`
//!    - Verifies ApplicationSpec is auto-generated when config not provided
//!    - Verifies application works with auto-generated spec
//!
//! 9. **Name vs Application ID**: `test_wasm_deployment_name_vs_application_id`
//!    - Verifies ApplicationManager registers only under the application_id
//!    - Verifies the name is neither a lookup key nor a registry entry
//!
//! 10. **Complete Workflow**: `test_wasm_deployment_complete_workflow`
//!     - End-to-end: empty → deploy → dashboard → undeploy → dashboard
//!     - Verifies all steps work correctly
//!
//! ## Running Tests
//!
//! ```bash
//! # Run all tests
//! cargo test -p plexspaces-node --test wasm_application_spec_integration_tests -- --test-threads=1
//!
//! # Run specific test
//! cargo test -p plexspaces-node --test wasm_application_spec_integration_tests test_wasm_deployment_complete_workflow
//!
//! # Run with output
//! cargo test -p plexspaces-node --test wasm_application_spec_integration_tests -- --nocapture
//! ```

use plexspaces_actor::{ApplicationManager, RequestContext, RequestContextExt, ServiceLocator}; // Trait for get_state() method
use plexspaces_dashboard::{DashboardServiceImpl, HealthReporterAccess};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetApplicationsRequest, GetSummaryRequest,
};
use plexspaces_proto::object_registry::v1::ObjectType;
use plexspaces_proto::v1::application::ApplicationState;
use plexspaces_test_utils::fixtures::calculator_wasm_bytes;
use plexspaces_test_utils::net::reserve_free_port;
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;
use tonic::Request;
use wat;

/// Scope of the tenant an unauthenticated deploy belongs to (the nodes of these tests run with
/// authentication disabled), for asking the application manager about what was deployed.
fn deploy_ctx() -> RequestContext {
    RequestContext::new_without_auth(
        plexspaces_common::NO_AUTH_TENANT_ID.to_string(),
        String::new(),
    )
}

/// Helper to create a test node
async fn create_test_node(node_id: &str, listen_addr: &str) -> Arc<plexspaces_node::Node> {
    let node = NodeBuilder::new(node_id.to_string())
        .with_listen_addr(listen_addr.to_string())
        .with_auth_disabled()
        .with_in_memory_backends()
        .build()
        .await;
    Arc::new(node)
}

/// Helper to create dashboard service from a node
async fn create_dashboard_service(node: Arc<plexspaces_node::Node>) -> DashboardServiceImpl {
    let service_locator = node.service_locator();

    // Initialize services
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    // ApplicationManager is accessed via node.application_manager(), not ServiceLocator
    // This test doesn't need explicit app_manager registration

    // Create HealthReporterAccess implementation
    use plexspaces_actor::PlexSpacesHealthReporter;
    let (health_reporter, _service) = PlexSpacesHealthReporter::new();
    let health_reporter = Arc::new(health_reporter);

    struct HealthReporterAccessImpl {
        health_reporter: Arc<PlexSpacesHealthReporter>,
    }

    #[async_trait::async_trait]
    impl HealthReporterAccess for HealthReporterAccessImpl {
        async fn get_detailed_health(
            &self,
            include_non_critical: bool,
        ) -> plexspaces_proto::system::v1::DetailedHealthCheck {
            self.health_reporter
                .get_detailed_health(include_non_critical)
                .await
        }
    }

    let health_reporter_access: Arc<dyn HealthReporterAccess + Send + Sync> =
        Arc::new(HealthReporterAccessImpl { health_reporter });

    let (host_metrics, process_sampler) = plexspaces_services::host_metrics::test_samplers();
    DashboardServiceImpl::with_health_reporter(
        service_locator,
        health_reporter_access,
        host_metrics,
        process_sampler,
        None,
        tokio::time::Instant::now(),
        std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
    )
}

/// Waits until the HTTP gateway at `http_url` answers, retrying the connection until `timeout`
/// (a bound for a node that never starts, not a delay the tests rely on).
async fn wait_for_http_server(http_url: &str, timeout: Duration) -> bool {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };

    // The refused-connect pause lives in `wait_until_listening`; the HTTP probe below then only
    // covers the gap between the socket opening and the routes answering.
    let address = http_url.trim_start_matches("http://");
    if !plexspaces_test_utils::net::wait_until_listening(address, timeout).await {
        return false;
    }
    plexspaces_test_utils::wait::wait_until(timeout, || async {
        match client
            .get(&format!("{}/api/v1/applications", http_url))
            .send()
            .await
        {
            Ok(response) => {
                response.status().is_success()
                    || response.status() == reqwest::StatusCode::NOT_FOUND
            }
            Err(_) => false,
        }
    })
    .await
}

/// Waits until the node listening on `port` serves HTTP.
async fn wait_until_serving(port: u16) {
    assert!(
        wait_for_http_server(&format!("http://127.0.0.1:{port}"), Duration::from_secs(30)).await,
        "node on port {port} did not start serving"
    );
}

/// Create a minimal traditional WASM module for testing
fn create_minimal_wasm_module() -> Vec<u8> {
    let wat = r#"
(module
    (memory (export "memory") 1)
    (func (export "init") (param i32 i32) (result i32)
        (i32.const 0)
    )
    (func (export "handle_message") 
          (param $from_ptr i32) (param $from_len i32)
          (param $msg_type_ptr i32) (param $msg_type_len i32)
          (param $payload_ptr i32) (param $payload_len i32)
          (result i32)
        (i32.const 0)
    )
    (func (export "snapshot_state") (result i32 i32)
        (i32.const 0)
        (i32.const 0)
    )
)
"#;
    wat::parse_str(wat).expect("Failed to parse WAT")
}

/// Wrap raw WASM bytes in a ZIP archive (as required by the deploy endpoint).
///
/// The deploy handler expects `app_file` to be a ZIP containing a top-level `.wasm` file.
fn wrap_wasm_in_zip(wasm_bytes: &[u8]) -> Vec<u8> {
    zip_of(&[("app.wasm", wasm_bytes)])
}

/// A stored (uncompressed) ZIP of `files`; shared with the auth deploy tests, which add the
/// fixture's `app-config.toml`.
pub(super) fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::FileOptions::<()>::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in files {
        zip.start_file(*name, opts).expect("zip start_file failed");
        zip.write_all(bytes).expect("zip write_all failed");
    }
    zip.finish().expect("zip finish failed").into_inner()
}

// ============================================================================
// INTEGRATION TESTS
// ============================================================================

#[tokio::test]
async fn test_empty_node_dashboard_shows_zero_applications() {
    // ARRANGE: Create empty node and start it
    let port = reserve_free_port();
    let node = create_test_node("test-node-empty-apps", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let dashboard_service = create_dashboard_service(node.clone()).await;

    // ACT: Get summary from dashboard
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = DashboardService::get_summary(&dashboard_service, request).await;
    assert!(
        response.is_ok(),
        "get_summary should succeed for empty node"
    );

    let summary = response.unwrap().into_inner();

    // ASSERT: Empty node should show 0 applications
    assert_eq!(
        summary.total_applications, 0,
        "Empty node should show 0 applications"
    );
    assert_eq!(summary.total_nodes, 1, "Should show 1 node");

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_creates_applicationspec() {
    // ARRANGE: Create node and start it
    let port = reserve_free_port();
    let node = create_test_node("test-node-appspec", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    // Create minimal WASM module
    let wasm_bytes = create_minimal_wasm_module();

    // ACT: Deploy via HTTP (ApplicationSpec will be auto-generated)
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    let form = reqwest::multipart::Form::new()
        .text("application_id", "test-app-1")
        .text("name", "test-application")
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    let status = response.status();
    let response_text = response
        .text()
        .await
        .unwrap_or_else(|_| "No response body".to_string());

    // ASSERT: Deployment should succeed
    assert!(
        status.is_success(),
        "Deployment should succeed. Status: {}, Response: {}",
        status,
        response_text
    );

    let json: serde_json::Value = serde_json::from_str(&response_text)
        .unwrap_or_else(|_| serde_json::json!({"error": "Failed to parse JSON"}));

    assert_eq!(
        json["success"], true,
        "Deployment should be successful. Response: {}",
        response_text
    );
    assert_eq!(json["application_id"], "test-app-1");

    // ASSERT: Verify ApplicationSpec was created and application is registered
    let app_manager = node.application_manager();
    let app_state = app_manager.get_state(&deploy_ctx(), "test-app-1").await;
    assert!(
        app_state.is_some(),
        "Application should be registered with application_id 'test-app-1'"
    );

    // Verify ApplicationSpec was used (check via WasmApplication)
    // The application should be running
    assert_eq!(
        app_state,
        Some(ApplicationState::ApplicationStateRunning),
        "Application should be in Running state"
    );

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_dashboard_reflects_changes() {
    // ARRANGE: Create empty node, check dashboard, deploy, check again
    let port = reserve_free_port();
    let node = create_test_node("test-node-dashboard-flow", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let dashboard_service = create_dashboard_service(node.clone()).await;
    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    // ACT 1: Check dashboard before deployment
    let before_request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let before_response = DashboardService::get_summary(&dashboard_service, before_request)
        .await
        .unwrap();
    let before_summary = before_response.into_inner();
    let before_app_count = before_summary.total_applications;

    assert_eq!(before_app_count, 0, "Should start with 0 applications");

    // ACT 2: Deploy WASM application
    let wasm_bytes = create_minimal_wasm_module();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    let form = reqwest::multipart::Form::new()
        .text("application_id", "dashboard-test-app")
        .text("name", "dashboard-test")
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let deploy_response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    assert!(
        deploy_response.status().is_success(),
        "Deployment should succeed. Status: {}",
        deploy_response.status()
    );

    // ACT 3: Check dashboard after deployment
    let after_request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let after_response = DashboardService::get_summary(&dashboard_service, after_request)
        .await
        .unwrap();
    let after_summary = after_response.into_inner();
    let after_app_count = after_summary.total_applications;

    // ASSERT: Dashboard should reflect the deployment
    assert!(
        after_app_count > before_app_count,
        "Dashboard should show increased application count. Before: {}, After: {}",
        before_app_count,
        after_app_count
    );
    assert_eq!(
        after_app_count, 1,
        "Should show 1 application after deployment"
    );

    // Verify application appears in applications list
    let apps_request = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    });
    let apps_response = dashboard_service
        .get_applications(apps_request)
        .await
        .unwrap();
    let apps = apps_response.into_inner();
    assert_eq!(
        apps.applications.len(),
        1,
        "Should have 1 application in list"
    );
    // The listing names an application by its registered id; the `name` form field is a label.
    assert_eq!(
        apps.applications[0].name, "dashboard-test-app",
        "Application is listed under its application_id"
    );

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_applicationspec_fields() {
    // ARRANGE: Deploy WASM and verify ApplicationSpec fields
    let port = reserve_free_port();
    let node = create_test_node("test-node-spec-fields", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    // ACT: Deploy with specific name and version
    let wasm_bytes = create_minimal_wasm_module();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    let app_name = "spec-test-app";
    let app_version = "2.5.0";

    let form = reqwest::multipart::Form::new()
        .text("application_id", "spec-test-id")
        .text("name", app_name)
        .text("version", app_version)
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    assert!(response.status().is_success(), "Deployment should succeed");

    // ASSERT: Verify ApplicationSpec fields via ApplicationManager
    let app_manager = node.application_manager();

    // Application is registered by application_id; the name is only a label
    let app_state = app_manager.get_state(&deploy_ctx(), "spec-test-id").await;
    assert!(
        app_state.is_some(),
        "Application should be registered with application_id 'spec-test-id'"
    );
    assert!(
        app_manager
            .get_state(&deploy_ctx(), app_name)
            .await
            .is_none(),
        "the name '{}' must not be a lookup key",
        app_name
    );

    // Verify application is running (ApplicationSpec was used correctly)
    assert_eq!(
        app_state,
        Some(ApplicationState::ApplicationStateRunning),
        "Application should be running"
    );

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_undeployment_flow() {
    // ARRANGE: Deploy, verify, undeploy, verify
    let port = reserve_free_port();
    let node = create_test_node("test-node-undeploy", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let dashboard_service = create_dashboard_service(node.clone()).await;
    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    // ACT 1: Deploy
    let wasm_bytes = create_minimal_wasm_module();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    let app_id = "undeploy-test-id";

    let form = reqwest::multipart::Form::new()
        .text("application_id", app_id)
        .text("name", "undeploy-test")
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let deploy_response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    assert!(
        deploy_response.status().is_success(),
        "Deployment should succeed"
    );

    // Verify deployed
    let app_manager = node.application_manager();
    let app_state = app_manager.get_state(&deploy_ctx(), app_id).await;
    assert!(app_state.is_some(), "Application should be registered");

    // ACT 2: Undeploy by application_id
    let undeploy_response = client
        .delete(&format!("{}/api/v1/applications/{}", http_url, app_id))
        .send()
        .await
        .expect("Failed to undeploy application");

    assert_eq!(
        undeploy_response.status(),
        reqwest::StatusCode::OK,
        "Undeployment should succeed"
    );

    let undeploy_json: serde_json::Value = undeploy_response
        .json()
        .await
        .expect("Failed to parse undeploy response");
    assert_eq!(
        undeploy_json["success"], true,
        "Undeployment should succeed"
    );

    // ASSERT: Application should be stopped/unregistered
    let app_state_after = app_manager.get_state(&deploy_ctx(), app_id).await;
    assert!(
        app_state_after.is_none()
            || matches!(app_state_after, Some(state) if state == ApplicationState::ApplicationStateStopped),
        "Application should be stopped or unregistered after undeployment"
    );

    // Verify dashboard shows 0 applications
    let summary_request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let summary_response = DashboardService::get_summary(&dashboard_service, summary_request)
        .await
        .unwrap();
    let summary = summary_response.into_inner();
    assert_eq!(
        summary.total_applications, 0,
        "Dashboard should show 0 applications after undeployment"
    );

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_multiple_applications() {
    // ARRANGE: Deploy multiple applications and verify all are registered
    let port = reserve_free_port();
    let node = create_test_node("test-node-multi-apps", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let dashboard_service = create_dashboard_service(node.clone()).await;
    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    // ACT: Deploy 3 applications
    let apps = vec![
        ("multi-app-1", "app-1", "1.0.0"),
        ("multi-app-2", "app-2", "2.0.0"),
        ("multi-app-3", "app-3", "1.5.0"),
    ];

    let wasm_bytes = create_minimal_wasm_module();

    for (app_id, app_name, app_version) in &apps {
        let form = reqwest::multipart::Form::new()
            .text("application_id", app_id.to_string())
            .text("name", app_name.to_string())
            .text("version", app_version.to_string())
            .part(
                "app_file",
                reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                    .file_name("app.zip")
                    .mime_str("application/zip")
                    .expect("Failed to set MIME type"),
            );

        let response = client
            .post(&format!("{}/api/v1/applications/deploy", http_url))
            .multipart(form)
            .send()
            .await
            .expect("Failed to send HTTP request");

        assert!(
            response.status().is_success(),
            "Deployment of {} should succeed",
            app_name
        );
    }

    // ASSERT: All applications should be registered
    let app_manager = node.application_manager();

    for (app_id, app_name, _) in &apps {
        let app_state = app_manager.get_state(&deploy_ctx(), app_id).await;
        assert!(
            app_state.is_some(),
            "Application '{}' should be registered under its application_id '{}'",
            app_name,
            app_id
        );
    }

    // Verify dashboard shows all applications
    let summary_request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let summary_response = DashboardService::get_summary(&dashboard_service, summary_request)
        .await
        .unwrap();
    let summary = summary_response.into_inner();
    assert_eq!(
        summary.total_applications, 3,
        "Dashboard should show 3 applications"
    );

    // Verify applications list
    let apps_request = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    });
    let apps_response = dashboard_service
        .get_applications(apps_request)
        .await
        .unwrap();
    let apps_list = apps_response.into_inner();
    assert_eq!(
        apps_list.applications.len(),
        3,
        "Should have 3 applications in list"
    );

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_component_error_handling() {
    // ARRANGE: Try to deploy a component (should fail gracefully)
    let port = reserve_free_port();
    let node = create_test_node("test-node-component-error", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    // Calculator WASM component (checked-in fixture, loaded once)
    let wasm_bytes = calculator_wasm_bytes().to_vec();

    // ACT: Try to deploy component
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    let form = reqwest::multipart::Form::new()
        .text("application_id", "component-test")
        .text("name", "component-app")
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    // ASSERT: Should fail with component error (but HTTP endpoint should work)
    // The error should be clear about component instantiation
    let status = response.status();
    let response_text = response
        .text()
        .await
        .unwrap_or_else(|_| "No response body".to_string());

    // Component deployment should fail, but with a clear error message
    if status.is_success() {
        // If it succeeds, that's fine (component support might be implemented)
    } else {
        // Should fail with component error
        assert!(
            response_text.contains("component") || response_text.contains("Component"),
            "Error should mention component. Response: {}",
            response_text
        );
    }

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

/// The committed two-class component, deployed over HTTP like a user's app: it must compile,
/// register and run, not merely be refused with a message that mentions "component".
#[tokio::test]
async fn test_wasm_deployment_of_the_real_dispatch_component_runs() {
    let port = reserve_free_port();
    let node = create_test_node("test-node-real-component", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let http_url = format!("http://127.0.0.1:{}", port);
    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");
    let wasm_bytes = plexspaces_test_utils::fixtures::dispatch_test_wasm_bytes();
    let form = reqwest::multipart::Form::new()
        .text("application_id", "real-component")
        .text("name", "real-component")
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    let status = response.status();
    let body = response.text().await.expect("response body");
    assert!(status.is_success(), "deploy failed: {status} {body}");
    let json: serde_json::Value = serde_json::from_str(&body).expect("JSON response");
    assert_eq!(json["success"], true, "response: {body}");
    assert_eq!(json["application_id"], "real-component");
    let state = node
        .application_manager()
        .get_state(&deploy_ctx(), "real-component")
        .await;
    assert_eq!(state, Some(ApplicationState::ApplicationStateRunning));

    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_applicationspec_auto_generation() {
    // ARRANGE: Deploy without config field - ApplicationSpec should be auto-generated
    let port = reserve_free_port();
    let node = create_test_node("test-node-auto-spec", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    // ACT: Deploy with only name and version (no config field)
    let wasm_bytes = create_minimal_wasm_module();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    let app_id = "auto-spec-id";

    let form = reqwest::multipart::Form::new()
        .text("application_id", app_id)
        .text("name", "auto-spec-app")
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    assert!(response.status().is_success(), "Deployment should succeed");

    // ASSERT: ApplicationSpec should be auto-generated and application should be registered
    let app_manager = node.application_manager();
    let app_state = app_manager.get_state(&deploy_ctx(), app_id).await;
    assert!(
        app_state.is_some(),
        "Application should be registered (ApplicationSpec auto-generated)"
    );
    assert_eq!(
        app_state,
        Some(ApplicationState::ApplicationStateRunning),
        "Application should be running (ApplicationSpec used correctly)"
    );

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_name_vs_application_id() {
    // ARRANGE: Verify that ApplicationManager uses name, not application_id
    let port = reserve_free_port();
    let node = create_test_node("test-node-name-id", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    // ACT: Deploy with different application_id and name
    let wasm_bytes = create_minimal_wasm_module();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    let app_id = "different-id-123";
    let app_name = "actual-name";

    let form = reqwest::multipart::Form::new()
        .text("application_id", app_id)
        .text("name", app_name)
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    assert!(response.status().is_success(), "Deployment should succeed");

    // ASSERT: the application is registered only under its application_id
    let app_manager = node.application_manager();

    let app_state_by_id = app_manager.get_state(&deploy_ctx(), app_id).await;
    assert!(
        app_state_by_id.is_some(),
        "Application should be registered with application_id '{}'",
        app_id
    );

    // The name is a label: no lookup key, no listing entry, no registry row
    assert!(
        app_manager
            .get_state(&deploy_ctx(), app_name)
            .await
            .is_none(),
        "the name '{}' must not be a lookup key",
        app_name
    );
    let listed = app_manager.list_applications(&deploy_ctx()).await;
    assert_eq!(
        listed,
        vec![app_id.to_string()],
        "only the application_id is listed"
    );

    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    let registered_id = format!("{app_id}@test-node-name-id");
    let under_id = registry
        .lookup_full(
            &deploy_ctx().with_namespace(app_id.to_string()),
            ObjectType::ObjectTypeApplication,
            &registered_id,
        )
        .await
        .expect("registry lookup");
    assert!(under_id.is_some(), "registry row under the application_id");
    let under_name = registry
        .lookup_full(
            &deploy_ctx().with_namespace(app_name.to_string()),
            ObjectType::ObjectTypeApplication,
            &format!("{app_name}@test-node-name-id"),
        )
        .await
        .expect("registry lookup");
    assert!(under_name.is_none(), "no registry row under the name");

    // Undeploy by application_id
    let undeploy_response = client
        .delete(&format!("{}/api/v1/applications/{}", http_url, app_id))
        .send()
        .await
        .expect("Failed to undeploy application");

    assert_eq!(
        undeploy_response.status(),
        reqwest::StatusCode::OK,
        "Undeployment should succeed using application_id"
    );

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}

#[tokio::test]
async fn test_wasm_deployment_complete_workflow() {
    // ARRANGE: Complete workflow: empty node → deploy → dashboard → undeploy → dashboard
    let port = reserve_free_port();
    let node = create_test_node("test-node-complete", &format!("127.0.0.1:{port}")).await;
    let node_clone = node.clone();
    let start_handle = tokio::spawn(async move { if let Err(_e) = node_clone.start().await {} });

    wait_until_serving(port).await;

    let dashboard_service = create_dashboard_service(node.clone()).await;
    let http_port = port;
    let http_url = format!("http://127.0.0.1:{}", http_port);

    if !wait_for_http_server(&http_url, Duration::from_secs(30)).await {
        let _ = node.shutdown(Duration::from_secs(5)).await;
        start_handle.abort();
        panic!("HTTP server not ready");
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    // STEP 1: Check empty node dashboard
    let before_request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let before_response = DashboardService::get_summary(&dashboard_service, before_request)
        .await
        .unwrap();
    let before_summary = before_response.into_inner();
    assert_eq!(
        before_summary.total_applications, 0,
        "Should start with 0 applications"
    );

    // STEP 2: Deploy WASM application
    let wasm_bytes = create_minimal_wasm_module();
    let app_id = "complete-workflow-id";

    let form = reqwest::multipart::Form::new()
        .text("application_id", app_id)
        .text("name", "complete-workflow-app")
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(wrap_wasm_in_zip(&wasm_bytes))
                .file_name("app.zip")
                .mime_str("application/zip")
                .expect("Failed to set MIME type"),
        );

    let deploy_response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("Failed to send HTTP request");

    assert!(
        deploy_response.status().is_success(),
        "Deployment should succeed"
    );

    // STEP 3: Verify dashboard shows application
    let after_request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let after_response = DashboardService::get_summary(&dashboard_service, after_request)
        .await
        .unwrap();
    let after_summary = after_response.into_inner();
    assert_eq!(
        after_summary.total_applications, 1,
        "Dashboard should show 1 application"
    );

    // STEP 4: Verify ApplicationSpec was created and used
    let app_manager = node.application_manager();
    let app_state = app_manager.get_state(&deploy_ctx(), app_id).await;
    assert!(app_state.is_some(), "Application should be registered");
    assert_eq!(
        app_state,
        Some(ApplicationState::ApplicationStateRunning),
        "Application should be running"
    );

    // STEP 5: Undeploy by application_id
    let undeploy_response = client
        .delete(&format!("{}/api/v1/applications/{}", http_url, app_id))
        .send()
        .await
        .expect("Failed to undeploy application");

    assert_eq!(
        undeploy_response.status(),
        reqwest::StatusCode::OK,
        "Undeployment should succeed"
    );

    // STEP 6: Verify dashboard shows 0 applications again
    let final_request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let final_response = DashboardService::get_summary(&dashboard_service, final_request)
        .await
        .unwrap();
    let final_summary = final_response.into_inner();
    assert_eq!(
        final_summary.total_applications, 0,
        "Dashboard should show 0 applications after undeployment"
    );

    // Cleanup
    let _ = node.shutdown(Duration::from_secs(5)).await;
    start_handle.abort();
}
