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

//! Unit tests for SystemService implementation

use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::system::v1::system_service_client::SystemServiceClient;
use plexspaces_proto::system::v1::system_service_server::SystemService;
use plexspaces_proto::system::v1::ShutdownRequest;
use plexspaces_proto::system::v1::{
    CreateBackupRequest, GetConfigRequest, GetDetailedHealthRequest, GetHealthRequest,
    GetLogsRequest, GetMetricsRequest, GetNodeReadinessRequest, GetShutdownStatusRequest,
    GetSystemInfoRequest, ListBackupsRequest, LivenessProbeRequest, ReadinessProbeRequest,
    StartupProbeRequest,
};
use plexspaces_service_traits::NodeShutdown;
use plexspaces_services::host_metrics::HostMetricsSampler;
use plexspaces_services::system_service::SystemServiceImpl;
use plexspaces_test_utils::test_db::TestDb;
use std::sync::Arc;
use tonic::Request;

use super::test_helpers::{start_node_until_listening, HANG_GUARD};
use plexspaces_test_utils::net::reserve_free_port;

/// Helper to create a test node
async fn create_test_node() -> (TestDb, Arc<Node>) {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
    (test_db, Arc::new(node))
}

/// Helper to create a SystemService with node
async fn create_system_service_with_node() -> (TestDb, SystemServiceImpl, Arc<Node>) {
    let (test_db, node) = create_test_node().await;
    let (health_reporter, _) = plexspaces_actor::PlexSpacesHealthReporter::new();
    let health_reporter = Arc::new(health_reporter);
    let service = SystemServiceImpl::new(
        health_reporter,
        Arc::new(HostMetricsSampler::new()),
        node.clone(),
    );
    (test_db, service, node)
}

/// A shutdown trigger for tests that never call `Shutdown`.
struct UnusedShutdown;

impl NodeShutdown for UnusedShutdown {
    fn shutdown_in_background(&self) -> bool {
        unreachable!("these tests do not call Shutdown")
    }
}

/// Helper to create a SystemService without node
fn create_system_service_without_node() -> SystemServiceImpl {
    let (health_reporter, _) = plexspaces_actor::PlexSpacesHealthReporter::new();
    let health_reporter = Arc::new(health_reporter);
    SystemServiceImpl::new(
        health_reporter,
        Arc::new(HostMetricsSampler::new()),
        Arc::new(UnusedShutdown),
    )
}

#[tokio::test]
async fn test_get_system_info() {
    let (_db, service, _node) = create_system_service_with_node().await;

    let request = Request::new(GetSystemInfoRequest {
        request_id: ulid::Ulid::new().to_string(),
        include_details: true,
    });

    let response = service.get_system_info(request).await;
    assert!(response.is_ok());

    let response = response.unwrap();
    let inner = response.into_inner();
    assert!(inner.system_info.is_some());

    let system_info = inner.system_info.unwrap();
    assert!(!system_info.version.is_empty());
    assert!(system_info.cpu_cores > 0);
    assert!(system_info.total_memory_mb > 0);
}

#[tokio::test]
async fn test_get_system_info_without_node() {
    let service = create_system_service_without_node();

    let request = Request::new(GetSystemInfoRequest {
        request_id: ulid::Ulid::new().to_string(),
        include_details: false,
    });

    let response = service.get_system_info(request).await;
    assert!(response.is_ok());
}

#[tokio::test]
async fn test_get_metrics() {
    let (_db, service, _node) = create_system_service_with_node().await;

    let request = Request::new(GetMetricsRequest {
        request_id: ulid::Ulid::new().to_string(),
        start_time: None,
        end_time: None,
        interval: None,
    });

    let inner = service
        .get_metrics(request)
        .await
        .expect("get_metrics")
        .into_inner();

    ulid::Ulid::from_string(&inner.request_id).expect("request_id is a ULID");
    assert_eq!(inner.metrics.len(), 1, "one SystemMetrics for this machine");
    let metrics = &inner.metrics[0];
    let memory = metrics
        .memory
        .as_ref()
        .expect("host memory is always measurable");
    assert!(memory.total_mb > 0);
    assert!(memory.used_mb <= memory.total_mb);
    assert!(
        (0.0..=100.0).contains(&memory.usage_percent),
        "{}",
        memory.usage_percent
    );
    // This service has no view of actors, so it sets no component counters.
    assert!(metrics.components.is_none());
    assert!(metrics.timestamp.as_ref().expect("timestamp").seconds > 0);
}

#[tokio::test]
async fn get_config_is_unimplemented_instead_of_answering_with_no_settings() {
    let (_db, service, _node) = create_system_service_with_node().await;

    let request = Request::new(GetConfigRequest {
        request_id: ulid::Ulid::new().to_string(),
        key_pattern: "node.*".to_string(),
        include_secrets: false,
    });

    let status = service.get_config(request).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
}

#[tokio::test]
async fn get_config_with_a_pattern_is_unimplemented_too() {
    let (_db, service, _node) = create_system_service_with_node().await;

    let request = Request::new(GetConfigRequest {
        request_id: ulid::Ulid::new().to_string(),
        key_pattern: "node.listen_addr".to_string(),
        include_secrets: false,
    });

    let status = service.get_config(request).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
}

#[tokio::test]
async fn test_get_health() {
    let service = create_system_service_without_node();

    let request = Request::new(GetHealthRequest {
        request_id: ulid::Ulid::new().to_string(),
        components: vec![],
    });

    let response = service.get_health(request).await;
    assert!(response.is_ok());
}

#[tokio::test]
async fn test_get_detailed_health() {
    let service = create_system_service_without_node();

    let request = Request::new(GetDetailedHealthRequest {
        request_id: ulid::Ulid::new().to_string(),
        include_non_critical: true,
    });

    let response = service.get_detailed_health(request).await;
    assert!(response.is_ok());
}

#[tokio::test]
async fn test_liveness_probe() {
    let service = create_system_service_without_node();

    let request = Request::new(LivenessProbeRequest {
        request_id: ulid::Ulid::new().to_string(),
    });

    let response = service.liveness_probe(request).await;
    assert!(response.is_ok());
}

#[tokio::test]
async fn test_readiness_probe() {
    let service = create_system_service_without_node();

    let request = Request::new(ReadinessProbeRequest {
        request_id: ulid::Ulid::new().to_string(),
    });

    let response = service.readiness_probe(request).await;
    assert!(response.is_ok());
}

#[tokio::test]
async fn test_startup_probe() {
    let service = create_system_service_without_node();

    let request = Request::new(StartupProbeRequest {
        request_id: ulid::Ulid::new().to_string(),
    });

    let response = service.startup_probe(request).await;
    assert!(response.is_ok());
}

#[tokio::test]
async fn test_get_node_readiness() {
    let service = create_system_service_without_node();

    let request = Request::new(GetNodeReadinessRequest {
        request_id: ulid::Ulid::new().to_string(),
    });

    let response = service.get_node_readiness(request).await;
    assert!(response.is_ok());
}

#[tokio::test]
async fn test_get_shutdown_status() {
    let service = create_system_service_without_node();

    let request = Request::new(GetShutdownStatusRequest {
        request_id: ulid::Ulid::new().to_string(),
    });

    let response = service.get_shutdown_status(request).await;
    assert!(response.is_ok());

    let response = response.unwrap();
    let inner = response.into_inner();
    assert!(inner.status.is_some());
}

#[tokio::test]
async fn create_backup_is_unimplemented_instead_of_inventing_a_backup() {
    let service = create_system_service_without_node();

    let request = Request::new(CreateBackupRequest {
        request_id: ulid::Ulid::new().to_string(),
        r#type: 0, // BackupType::BackupTypeUnspecified
        components: vec![],
        destination: "/tmp/backup".to_string(),
        compress: false,
        encrypt: false,
    });

    let status = service.create_backup(request).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
}

#[tokio::test]
async fn test_list_backups() {
    let service = create_system_service_without_node();

    let request = Request::new(ListBackupsRequest {
        request_id: ulid::Ulid::new().to_string(),
        page_request: None,
        r#type: 0,
        status: 0,
    });

    let response = service.list_backups(request).await;
    assert!(response.is_ok());

    let response = response.unwrap();
    let inner = response.into_inner();
    assert!(inner.page_response.is_some());
}

#[tokio::test]
async fn get_logs_is_unimplemented_instead_of_answering_with_no_lines() {
    let service = create_system_service_without_node();

    let request = Request::new(GetLogsRequest {
        request_id: ulid::Ulid::new().to_string(),
        start_time: None,
        end_time: None,
        min_level: 0, // LogLevel::LogLevelUnspecified
        components: vec![],
        query: String::new(),
        page_request: None,
    });

    let status = service.get_logs(request).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
}

#[tokio::test]
async fn test_set_config() {
    let (_db, service, _node) = create_system_service_with_node().await;

    use plexspaces_proto::prost_types::Value;
    use plexspaces_proto::system::v1::{ConfigSetting, SetConfigRequest};

    let settings = vec![ConfigSetting {
        key: "test.key".to_string(),
        value: Some(Value {
            kind: Some(plexspaces_proto::prost_types::value::Kind::StringValue(
                "test_value".to_string(),
            )),
        }),
        description: "Test setting".to_string(),
        is_secret: false,
        requires_restart: false,
        updated_at: None,
        updated_by: String::new(),
    }];

    let request = Request::new(SetConfigRequest {
        request_id: ulid::Ulid::new().to_string(),
        settings,
        validate_only: false,
    });

    let response = service.set_config(request).await;
    // This might fail if validation is strict, but should not panic
    let _ = response;
}

#[tokio::test]
#[serial_test::serial]
async fn the_shutdown_rpc_is_accepted_and_the_started_node_shuts_down_once_in_the_background() {
    let db = TestDb::new();
    let port = reserve_free_port();
    let node = Arc::new(
        NodeBuilder::new("shutdown-rpc-node")
            .with_shared_db_connection_string(db.url())
            .with_listen_addr(format!("127.0.0.1:{port}"))
            .with_auth_disabled()
            .build()
            .await,
    );
    let _running = start_node_until_listening(node.clone())
        .await
        .expect("the node starts");
    assert_eq!(
        node.shutdown_result(),
        None,
        "nothing has asked the node to stop"
    );
    let mut client = SystemServiceClient::connect(format!("http://127.0.0.1:{port}"))
        .await
        .expect("the node accepts gRPC connections");

    let response = client
        .shutdown(ShutdownRequest {
            request_id: "shutdown-1".to_string(),
            ..Default::default()
        })
        .await
        .expect("Shutdown is accepted")
        .into_inner();

    assert!(response.accepted);
    assert_eq!(response.request_id, "shutdown-1");
    assert!(
        response.message.starts_with("Shutdown accepted; "),
        "{}",
        response.message
    );
    // The call answered without waiting for the node; this joins the sequence it started.
    tokio::time::timeout(HANG_GUARD, node.shutdown(HANG_GUARD))
        .await
        .expect("the shutdown did not finish")
        .expect("the shutdown succeeded");
    assert_eq!(node.shutdown_result(), Some(Ok(())));
    let reporter = node.health_reporter().await.expect("health reporter");
    assert!(
        reporter.is_shutting_down().await,
        "the node went NOT_SERVING"
    );

    // A second call is accepted too and starts no second sequence.
    let service =
        SystemServiceImpl::new(reporter, Arc::new(HostMetricsSampler::new()), node.clone());
    let again = service
        .shutdown(Request::new(ShutdownRequest::default()))
        .await
        .expect("a repeated Shutdown is accepted")
        .into_inner();
    assert!(again.accepted);
    assert!(
        again.message.contains("already in progress or finished"),
        "{}",
        again.message
    );
    assert_eq!(
        node.shutdown_result(),
        Some(Ok(())),
        "the stored result is unchanged"
    );
}
