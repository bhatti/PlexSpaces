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

//! Integration tests for WASM deployment with ApplicationSpec and actor verification
//!
//! Tests verify that:
//! 1. A WASM application deploys with an ApplicationSpec (over gRPC) or as a zip (over HTTP)
//! 2. Actors created from the supervisor tree appear in the dashboard "Actors by Type"
//! 3. The node dashboard reports a non-zero process memory reading
//! 4. Both the home page and the node page show the actors

use plexspaces_actor::ApplicationManager;
use plexspaces_dashboard::{DashboardServiceImpl, HealthReporterAccess};
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::application::v1::{
    application_deploy_service_server::ApplicationDeployService, ApplicationSpec,
    DeployApplicationRequest,
};
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetActorsRequest, GetApplicationsRequest,
    GetNodeDashboardRequest, GetSummaryRequest,
};
use plexspaces_proto::supervision::v1::{
    ChildSpec, RestartPolicy, SupervisionStrategy, SupervisorSpec,
};
use plexspaces_proto::wasm::v1::WasmModule;
use plexspaces_test_utils::fixtures::calculator_wasm_bytes;
use prost_types::Duration as ProstDuration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tonic::Request;

use plexspaces_test_utils::net::reserve_free_port;
use plexspaces_test_utils::test_db::TestDb;
use plexspaces_test_utils::wait::{wait_until, HANG_GUARD};

/// Scope of the tenant an unauthenticated deploy belongs to (these nodes run with authentication
/// disabled), for asking the application manager about what was deployed.
fn deploy_scope() -> plexspaces_common::RequestContext {
    use plexspaces_common::RequestContextExt as _;
    plexspaces_common::RequestContext::new_without_auth(
        plexspaces_common::NO_AUTH_TENANT_ID.to_string(),
        String::new(),
    )
}

/// Creates an auth-disabled node on a database schema of its own, listening (gRPC and HTTP
/// share one listener) on `port`; the returned `TestDb` must outlive the node.
async fn create_test_node(node_id: &str, port: u16) -> (Arc<Node>, TestDb) {
    let test_db = TestDb::new();
    let node = NodeBuilder::new(node_id)
        .with_shared_db_connection_string(test_db.url())
        .with_listen_addr(format!("127.0.0.1:{port}"))
        .with_auth_disabled()
        .build()
        .await;
    (Arc::new(node), test_db)
}

/// Runs `node.start()` on a task and returns once the node serves (start installs the
/// application manager's node context, which deploys need).
async fn start_until_ready(
    node: &Arc<Node>,
) -> tokio::task::JoinHandle<Result<(), plexspaces_node::NodeError>> {
    let node_arc = node.clone();
    let start_handle = tokio::spawn(async move { node_arc.start().await });
    // `wait_ready` errors if `start` ended without the node becoming ready.
    let ready = tokio::time::timeout(HANG_GUARD, node.wait_ready())
        .await
        .expect("the node must become ready within the hang guard");
    if let Err(not_ready) = ready {
        panic!(
            "node not ready: {not_ready}; start returned {:?}",
            start_handle.await
        );
    }
    start_handle
}

/// Helper to create dashboard service from a node
async fn create_dashboard_service(node: Arc<Node>) -> DashboardServiceImpl {
    let service_locator = node.service_locator();

    // NodeBuilder::build() already initialized services.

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

#[tokio::test]
#[ignore = "expensive full WASM deployment integration test; run explicitly"]
async fn test_wasm_deployment_with_applicationspec_creates_actors() {
    // ARRANGE: In-process ApplicationService deploy (no tonic server required).
    let (node, _test_db) = create_test_node("test-node-wasm", reserve_free_port()).await;
    let start_handle = start_until_ready(&node).await;

    // Create ApplicationSpec with supervisor tree
    let supervisor_spec = SupervisorSpec {
        strategy: SupervisionStrategy::SupervisionStrategyOneForOne.into(),
        max_restarts: 3,
        max_restart_window: Some(ProstDuration {
            seconds: 5,
            nanos: 0,
        }),
        adaptive: None,
        metadata: std::collections::HashMap::new(),
        children: vec![
            ChildSpec {
                actor_identity: Some(ActorIdentity {
                    name: "worker-1".to_string(),
                    actor_type: "test_wasm_actor".to_string(),
                }),
                role: "worker".to_string(),
                restart: RestartPolicy::RestartPolicyPermanent.into(),
                shutdown_timeout: Some(ProstDuration {
                    seconds: 5,
                    nanos: 0,
                }),
                ..Default::default()
            },
            ChildSpec {
                actor_identity: Some(ActorIdentity {
                    name: "worker-2".to_string(),
                    actor_type: "test_wasm_actor".to_string(),
                }),
                role: "worker".to_string(),
                restart: RestartPolicy::RestartPolicyPermanent.into(),
                shutdown_timeout: Some(ProstDuration {
                    seconds: 5,
                    nanos: 0,
                }),
                ..Default::default()
            },
        ],
    };

    let app_spec = ApplicationSpec {
        name: "test-wasm-app".to_string(),
        tenant_id: String::new(),
        version: "1.0.0".to_string(),
        description: "Test WASM application with supervisor tree".to_string(),
        r#type: plexspaces_proto::application::v1::ApplicationType::ApplicationTypeActive.into(),
        dependencies: vec![],
        env: HashMap::new(),
        supervisor: Some(supervisor_spec),
        enabled: true,
        auto_start: true,
        shutdown_timeout: Some(ProstDuration {
            seconds: 60,
            nanos: 0,
        }),
        seed_nodes: vec![],
        required_service_links: vec![],
        allowed_namespaces: vec![],
        metadata: None,
        static_mount: String::new(),
        start_timeout: None,
        restart_policy: None,
    };

    // Get WASM file or create minimal one (use shared module for performance)
    let wasm_bytes = calculator_wasm_bytes().to_vec();

    // Deploy via gRPC ApplicationService (more reliable than HTTP for ApplicationSpec)
    use plexspaces_services::application_service::{
        ApplicationDeployServiceImpl, ApplicationServiceImpl,
    };
    let app_service = ApplicationDeployServiceImpl::new(
        ApplicationServiceImpl::new(
            node.service_locator().clone(),
            None,
            node.configured_shutdown_grace().await,
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        )
        .with_application_manager(node.application_manager())
        .with_wasm_runtime(node.ensure_wasm_runtime().await.unwrap()),
    );

    let wasm_module = WasmModule {
        name: "test-wasm-app".to_string(),
        version: "1.0.0".to_string(),
        module_bytes: wasm_bytes,
        module_hash: String::new(), // Will be computed by server
        ..Default::default()
    };

    let deploy_request = DeployApplicationRequest {
        request_id: ulid::Ulid::new().to_string(),
        application_id: "test-wasm-app-001".to_string(),
        version: "1.0.0".to_string(),
        wasm_module: Some(wasm_module),
        config: Some(app_spec.clone()),
        initial_state: vec![],
    };

    // ACT: Deploy application
    // An API request is one the auth layer processed; this node runs without authentication.
    let mut api_request = Request::new(deploy_request);
    api_request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(false));
    let deploy_response =
        ApplicationDeployService::deploy_application(&app_service, api_request).await;
    let deploy_result = deploy_response
        .expect("deploying the calculator component must succeed")
        .into_inner();
    assert!(deploy_result.success, "Deployment should succeed");

    let dashboard_service = create_dashboard_service(node.clone()).await;

    let expected_actor_count = app_spec
        .supervisor
        .as_ref()
        .map(|s| s.children.len() as u32)
        .unwrap_or(0);
    let last_summary_error = std::sync::Mutex::new(String::new());
    let ready = wait_until(HANG_GUARD, || async {
        let summary_req = Request::new(GetSummaryRequest {
            request_id: ulid::Ulid::new().to_string(),
            tenant_id: String::new(),
            node_id: String::new(),
            cluster_id: String::new(),
            since: None,
        });
        match DashboardService::get_summary(&dashboard_service, summary_req).await {
            Ok(resp) => {
                resp.into_inner().actors_by_type.values().sum::<u32>() >= expected_actor_count
            }
            Err(error) => {
                *last_summary_error.lock().unwrap() = error.to_string();
                false
            }
        }
    })
    .await;
    assert!(
        ready,
        "expected at least {expected_actor_count} actors in summary; last get_summary error: {:?}",
        last_summary_error.lock().unwrap()
    );

    // Verify home page summary shows actors
    let summary_req = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let summary = DashboardService::get_summary(&dashboard_service, summary_req)
        .await
        .unwrap()
        .into_inner();

    // ASSERT: both workers of the supervisor tree are counted under their type
    assert_eq!(
        summary.actors_by_type.get("test_wasm_actor").copied(),
        Some(2),
        "home page actors_by_type: {:?}",
        summary.actors_by_type
    );

    // Verify node page also shows actors
    let node_dashboard_req = Request::new(GetNodeDashboardRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node-wasm".to_string(),
        since: None,
    });
    let node_dashboard =
        DashboardService::get_node_dashboard(&dashboard_service, node_dashboard_req)
            .await
            .unwrap()
            .into_inner();

    let node_summary = node_dashboard
        .summary
        .expect("node dashboard carries a summary");
    assert_eq!(
        node_summary.actors_by_type.get("test_wasm_actor").copied(),
        Some(2),
        "node page actors_by_type: {:?}",
        node_summary.actors_by_type
    );

    // Verify GetActors API lists both workers by name
    let actors_req = Request::new(GetActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node-wasm".to_string(),
        tenant_id: String::new(),
        namespace: String::new(),
        actor_id_pattern: String::new(),
        actor_group: String::new(),
        actor_type: "test_wasm_actor".to_string(),
        status: String::new(),
        since: None,
        page: None,
        behavior_kind: String::new(),
    });
    let actors_response = dashboard_service
        .get_actors(actors_req)
        .await
        .unwrap()
        .into_inner();

    let listed: Vec<&str> = actors_response
        .actors
        .iter()
        .map(|actor| actor.actor_id.as_str())
        .collect();
    assert_eq!(
        listed.len(),
        2,
        "GetActors for the worker type returned {listed:?}"
    );
    for worker in ["worker-1", "worker-2"] {
        assert!(
            listed.iter().any(|id| id.contains(worker)),
            "GetActors should list {worker}, got {listed:?}"
        );
    }

    // The node dashboard reports a real process memory reading
    let metrics = node_dashboard
        .node_metrics
        .expect("the node dashboard carries node metrics");
    assert!(
        metrics.memory_used_bytes > 0,
        "the process memory reading should be non-zero"
    );

    node.shutdown(Duration::from_secs(5))
        .await
        .expect("the node must shut down cleanly");
    tokio::time::timeout(HANG_GUARD, start_handle)
        .await
        .expect("node.start() must return once the node is shut down")
        .expect("the start task must not panic")
        .expect("node.start() must end without error");
}

#[tokio::test]
#[ignore = "expensive full WASM deployment integration test; run explicitly"]
async fn test_dashboard_wasm_deployment_flow() {
    let port = reserve_free_port();
    let (node, _test_db) = create_test_node("test-node", port).await;
    let dashboard_service = create_dashboard_service(node.clone()).await;

    let http_url = format!("http://127.0.0.1:{port}");

    let start_handle = start_until_ready(&node).await;

    // Get initial state
    let initial_apps_req = Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node".to_string(),
        tenant_id: String::new(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    });
    let initial_apps = dashboard_service
        .get_applications(initial_apps_req)
        .await
        .unwrap()
        .into_inner();
    let initial_app_count = initial_apps.applications.len();

    // Deploy WASM application via HTTP with ApplicationSpec (use shared module for performance)
    let wasm_bytes = calculator_wasm_bytes().to_vec();

    // The deploy route takes one `app_file` zip holding `app.wasm`. Without `app-config.toml`
    // it generates a default supervisor tree with one worker actor named after the application.
    let app_zip = {
        use std::io::Write;
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer.start_file("app.wasm", options).unwrap();
        writer.write_all(&wasm_bytes).unwrap();
        writer.finish().unwrap().into_inner()
    };

    use reqwest::multipart;
    let form = multipart::Form::new()
        .text("application_id", "calculator-app")
        .text("name", "calculator")
        .text("version", "1.0.0")
        .part(
            "app_file",
            multipart::Part::bytes(app_zip)
                .file_name("app.zip")
                .mime_str("application/zip")
                .unwrap(),
        );

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to create HTTP client");

    let response = client
        .post(&format!("{}/api/v1/applications/deploy", http_url))
        .multipart(form)
        .send()
        .await
        .expect("the deploy request must reach the node's HTTP server");

    let status = response.status();
    if !status.is_success() {
        let error_text = response
            .text()
            .await
            .unwrap_or_else(|_| "Unknown error".to_string());
        panic!(
            "Deployment should succeed, got status: {} - {}",
            status, error_text
        );
    }

    // Wait for deployment to complete by checking ApplicationManager directly
    // This is more reliable than polling the dashboard service
    let service_locator = node.service_locator();
    let app_manager: Arc<dyn ApplicationManager> = service_locator
        .get_application_manager()
        .await
        .expect("ApplicationManager should be available");

    // Wait for application to be registered (deployment is async)
    let registered = wait_until(HANG_GUARD, || async {
        let apps: Vec<String> = app_manager.list_applications(&deploy_scope()).await;
        apps.contains(&"calculator".to_string())
    })
    .await;
    assert!(
        registered,
        "Application 'calculator' should be registered after deployment"
    );

    // Now check dashboard service
    let apps = dashboard_service
        .get_applications(Request::new(GetApplicationsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: "test-node".to_string(),
            tenant_id: String::new(),
            namespace: String::new(),
            name_pattern: String::new(),
            page: None,
        }))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(
        apps.applications.len(),
        initial_app_count + 1,
        "Should have one more application after deployment"
    );

    // ApplicationInfo uses name as application_id (see ApplicationManager::get_application_info)
    let deployed_app = apps
        .applications
        .iter()
        .find(|app| app.application_id == "calculator" || app.name == "calculator");
    assert!(
        deployed_app.is_some(),
        "Deployed application should be in list"
    );
    let app = deployed_app.unwrap();
    assert_eq!(app.name, "calculator", "Application name should match");
    assert_eq!(app.version, "1.0.0", "Application version should match");

    // Verify node dashboard shows the application
    let node_dashboard_req = Request::new(GetNodeDashboardRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node".to_string(),
        since: None,
    });
    let node_dashboard =
        DashboardService::get_node_dashboard(&dashboard_service, node_dashboard_req)
            .await
            .unwrap()
            .into_inner();

    let summary = node_dashboard
        .summary
        .expect("node dashboard carries a summary");
    assert!(
        summary.total_applications >= 1,
        "Node dashboard should show at least 1 application"
    );

    // Without app-config.toml the HTTP handler generates a supervisor tree with one worker
    // named after the application, of type "calculator_wasm".
    let calculator_count = summary
        .actors_by_type
        .get("calculator_wasm")
        .copied()
        .unwrap_or(0);
    assert!(
        calculator_count >= 1,
        "Actor type 'calculator_wasm' should appear in actors_by_type (found {})",
        calculator_count
    );

    let metrics = node_dashboard
        .node_metrics
        .expect("the node dashboard carries node metrics");
    assert!(
        metrics.memory_used_bytes > 0,
        "the process memory reading should be non-zero"
    );

    // Verify home page summary also shows actors
    let summary_req = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });
    let home_summary = DashboardService::get_summary(&dashboard_service, summary_req)
        .await
        .unwrap()
        .into_inner();

    // Verify actors_by_type on home page
    // HTTP handler auto-generates supervisor tree with one worker actor
    let total_actors: u32 = home_summary.actors_by_type.values().sum();
    assert!(
        total_actors >= 1,
        "Home page should show at least 1 actor (found {})",
        total_actors
    );

    // Verify the auto-generated actor type appears
    let calculator_count = home_summary
        .actors_by_type
        .get("calculator_wasm")
        .copied()
        .unwrap_or(0);
    assert!(
        calculator_count >= 1,
        "Home page should show 'calculator_wasm' actor type (found {})",
        calculator_count
    );

    // Undeploy application
    let undeploy_response = client
        .delete(&format!("{}/api/v1/applications/calculator-app", http_url))
        .send()
        .await
        .expect("the undeploy request must reach the node's HTTP server");
    assert!(
        undeploy_response.status().is_success(),
        "undeploy should succeed, got {}",
        undeploy_response.status()
    );

    let applications = || async {
        dashboard_service
            .get_applications(Request::new(GetApplicationsRequest {
                request_id: ulid::Ulid::new().to_string(),
                node_id: "test-node".to_string(),
                tenant_id: String::new(),
                namespace: String::new(),
                name_pattern: String::new(),
                page: None,
            }))
            .await
            .unwrap()
            .into_inner()
            .applications
            .len()
    };
    let removed = wait_until(HANG_GUARD, || async {
        applications().await == initial_app_count
    })
    .await;
    assert!(
        removed,
        "Application count should return to initial value after undeploy"
    );

    // Shutdown node
    node.shutdown(Duration::from_secs(5))
        .await
        .expect("the node must shut down cleanly");
    tokio::time::timeout(HANG_GUARD, start_handle)
        .await
        .expect("node.start() must return once the node is shut down")
        .expect("the start task must not panic")
        .expect("node.start() must end without error");
}
