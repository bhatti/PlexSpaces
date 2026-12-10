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

//! Tests of the system service probes, health and metric-label bounds.

use plexspaces_actor::PlexSpacesHealthReporter;
use plexspaces_proto::system::v1::system_service_server::SystemService;
use plexspaces_proto::system::v1::*;
use plexspaces_proto::system::v1::{DependencyRegistrationConfig, HealthProbeConfig};
use plexspaces_service_traits::NodeShutdown;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tonic::Request;

use super::SystemServiceImpl;
use crate::host_metrics::HostMetricsSampler;

fn host_sampler() -> Arc<HostMetricsSampler> {
    Arc::new(HostMetricsSampler::default())
}

/// A node that only counts how often it was asked to shut down; like the real node, it reports
/// "started" for the first call only.
#[derive(Default)]
pub(crate) struct RecordingShutdown {
    calls: AtomicUsize,
    started: AtomicUsize,
}

impl RecordingShutdown {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }
}

impl NodeShutdown for RecordingShutdown {
    fn shutdown_in_background(&self) -> bool {
        let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        if first {
            self.started.fetch_add(1, Ordering::SeqCst);
        }
        first
    }
}

pub(crate) fn shutdown_recorder() -> Arc<RecordingShutdown> {
    Arc::new(RecordingShutdown::default())
}

    #[tokio::test]
    async fn get_metrics_reports_host_values_and_no_invented_component_counters() {
        let (reporter, _) = PlexSpacesHealthReporter::with_config(HealthProbeConfig::default());
        let service = SystemServiceImpl::new(Arc::new(reporter), host_sampler(), shutdown_recorder());

        let response = service
            .get_metrics(Request::new(GetMetricsRequest::default()))
            .await
            .unwrap()
            .into_inner();

        let metrics = &response.metrics[0];
        let memory = metrics.memory.as_ref().expect("memory is measurable everywhere");
        assert!(memory.total_mb > 0);
        assert!(memory.used_mb <= memory.total_mb);
        // This service cannot count actors, so it must not return a placeholder map.
        assert!(metrics.components.is_none());
        assert!(metrics.timestamp.is_some());
    }

    /// A service over a recording node and a health reporter that stays untouched.
    fn service_with(
        node: &Arc<RecordingShutdown>,
    ) -> (SystemServiceImpl, Arc<PlexSpacesHealthReporter>) {
        let (reporter, _) = PlexSpacesHealthReporter::with_config(HealthProbeConfig::default());
        let reporter = Arc::new(reporter);
        (SystemServiceImpl::new(reporter.clone(), host_sampler(), node.clone()), reporter)
    }

    #[tokio::test]
    async fn shutdown_starts_the_node_shutdown_once_and_answers_accepted_without_waiting() {
        let node = shutdown_recorder();
        let (service, reporter) = service_with(&node);

        let response = service
            .shutdown(Request::new(ShutdownRequest {
                request_id: "req-1".to_string(),
                reason: "maintenance".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(response.accepted);
        assert_eq!(response.request_id, "req-1");
        assert!(response.message.starts_with("Shutdown accepted; "), "{}", response.message);
        assert!(!response.message.contains("already"), "{}", response.message);
        assert_eq!(node.calls(), 1);
        // The node drives the health status; this call alone neither drains nor publishes it.
        assert!(!reporter.is_shutting_down().await);
    }

    #[tokio::test]
    async fn a_second_shutdown_is_accepted_and_says_that_nothing_was_started() {
        let node = shutdown_recorder();
        let (service, _) = service_with(&node);
        let call = || service.shutdown(Request::new(ShutdownRequest::default()));

        let first = call().await.unwrap().into_inner();
        let second = call().await.unwrap().into_inner();

        assert!(first.accepted && second.accepted);
        assert!(second.message.starts_with("Shutdown accepted; "), "{}", second.message);
        assert!(second.message.contains("already in progress"), "{}", second.message);
        // The node is asked each time (it decides single flight); it reported "started" once.
        assert_eq!(node.calls(), 2);
        assert_eq!(node.started(), 1);
    }

    #[tokio::test]
    async fn begin_shutdown_only_drains_and_never_asks_the_node_to_shut_down() {
        let node = shutdown_recorder();
        let (service, reporter) = service_with(&node);

        let response = service
            .begin_shutdown(Request::new(BeginShutdownRequest::default()))
            .await
            .unwrap()
            .into_inner();

        assert!(response.drain_completed);
        assert!(reporter.is_shutting_down().await, "the drain published NOT_SERVING");
        assert_eq!(node.calls(), 0);
    }

    #[test]
    fn the_sampler_is_the_one_injected() {
        let (reporter, _) = PlexSpacesHealthReporter::with_config(HealthProbeConfig::default());
        let sampler = host_sampler();
        let service = SystemServiceImpl::new(Arc::new(reporter), sampler.clone(), shutdown_recorder());
        assert!(Arc::ptr_eq(&service.host_metrics, &sampler));
    }

    #[tokio::test]
    async fn test_liveness_probe() {
        let config = HealthProbeConfig {
            dependency_registration: Some(DependencyRegistrationConfig {
                enabled: false,
                dependencies: vec![],
            }),
            ..Default::default()
        };
        // Create HealthService without ServiceLocator for standalone tests
        let (reporter, _) = PlexSpacesHealthReporter::with_config(config);
        let reporter = Arc::new(reporter);
        let service = SystemServiceImpl::new(reporter.clone(), host_sampler(), shutdown_recorder());

        let request = Request::new(LivenessProbeRequest {
            request_id: ulid::Ulid::new().to_string(),
        });
        let response = service.liveness_probe(request).await.unwrap();
        let resp = response.into_inner();

        assert!(resp.is_alive);
        assert_eq!(resp.http_status_code, 200);
    }

    #[tokio::test]
    async fn test_readiness_probe_not_ready() {
        let config = HealthProbeConfig {
            dependency_registration: Some(DependencyRegistrationConfig {
                enabled: false,
                dependencies: vec![],
            }),
            ..Default::default()
        };
        // Create HealthService without ServiceLocator for standalone tests
        let (reporter, _) = PlexSpacesHealthReporter::with_config(config);
        let reporter = Arc::new(reporter);
        let service = SystemServiceImpl::new(reporter.clone(), host_sampler(), shutdown_recorder());

        // Initially not ready (startup not complete)
        let request = Request::new(ReadinessProbeRequest {
            request_id: ulid::Ulid::new().to_string(),
        });
        let response = service.readiness_probe(request).await.unwrap();
        let resp = response.into_inner();

        assert!(!resp.is_ready);
        assert_eq!(resp.http_status_code, 503);
    }

    #[tokio::test]
    async fn test_readiness_probe_ready() {
        let config = HealthProbeConfig {
            dependency_registration: Some(DependencyRegistrationConfig {
                enabled: false,
                dependencies: vec![],
            }),
            ..Default::default()
        };
        // Create HealthService without ServiceLocator for standalone tests
        let (reporter, _) = PlexSpacesHealthReporter::with_config(config);
        let reporter = Arc::new(reporter);

        // Mark startup complete
        reporter.mark_startup_complete(None).await;

        let service = SystemServiceImpl::new(reporter.clone(), host_sampler(), shutdown_recorder());

        let request = Request::new(ReadinessProbeRequest {
            request_id: ulid::Ulid::new().to_string(),
        });
        let response = service.readiness_probe(request).await.unwrap();
        let resp = response.into_inner();

        assert!(resp.is_ready);
        assert_eq!(resp.http_status_code, 200);
    }

    #[tokio::test]
    async fn test_startup_probe() {
        let config = HealthProbeConfig {
            dependency_registration: Some(DependencyRegistrationConfig {
                enabled: false,
                dependencies: vec![],
            }),
            ..Default::default()
        };
        // Create HealthService without ServiceLocator for standalone tests
        let (reporter, _) = PlexSpacesHealthReporter::with_config(config);
        let reporter = Arc::new(reporter);
        let service = SystemServiceImpl::new(reporter.clone(), host_sampler(), shutdown_recorder());

        // Initially not complete
        let request = Request::new(StartupProbeRequest {
            request_id: ulid::Ulid::new().to_string(),
        });
        let response = service.startup_probe(request).await.unwrap();
        let resp = response.into_inner();

        assert!(!resp.startup_complete);
        assert_eq!(resp.http_status_code, 503);

        // Mark complete
        reporter.mark_startup_complete(None).await;

        let request = Request::new(StartupProbeRequest {
            request_id: ulid::Ulid::new().to_string(),
        });
        let response = service.startup_probe(request).await.unwrap();
        let resp = response.into_inner();

        assert!(resp.startup_complete);
        assert_eq!(resp.http_status_code, 200);
    }

    #[tokio::test]
    async fn test_get_detailed_health() {
        let config = HealthProbeConfig {
            dependency_registration: Some(DependencyRegistrationConfig {
                enabled: false,
                dependencies: vec![],
            }),
            ..Default::default()
        };
        // Create HealthService without ServiceLocator for standalone tests
        let (reporter, _) = PlexSpacesHealthReporter::with_config(config);
        let reporter = Arc::new(reporter);
        let service = SystemServiceImpl::new(reporter.clone(), host_sampler(), shutdown_recorder());

        let request = Request::new(GetDetailedHealthRequest {
            include_non_critical: true,
            request_id: ulid::Ulid::new().to_string(),
        });
        let response = service.get_detailed_health(request).await.unwrap();
        let resp = response.into_inner();

        assert!(resp.health.is_some());
        let health = resp.health.unwrap();
        assert!(health.dependency_checks.is_empty()); // No checkers registered yet
    }

    #[test]
    fn client_chosen_values_never_become_metric_labels() {
        use metrics_util::debugging::DebuggingRecorder;
        use plexspaces_proto::system::v1::{CreateBackupRequest, GetConfigRequest, RestoreBackupRequest};

        let (reporter, _) = PlexSpacesHealthReporter::with_config(HealthProbeConfig::default());
        let service = SystemServiceImpl::new(Arc::new(reporter), host_sampler(), shutdown_recorder());
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        metrics::with_local_recorder(&recorder, || {
            runtime.block_on(async {
                service
                    .get_config(Request::new(GetConfigRequest {
                        key_pattern: "node.*".to_string(),
                        ..Default::default()
                    }))
                    .await
                    .unwrap_err();
                service
                    .create_backup(Request::new(CreateBackupRequest {
                        r#type: 12345,
                        ..Default::default()
                    }))
                    .await
                    .unwrap_err();
                let _ = service
                    .restore_backup(Request::new(RestoreBackupRequest {
                        backup_id: "caller-chosen-id".to_string(),
                        ..Default::default()
                    }))
                    .await;
            });
        });

        let labels: Vec<(String, String)> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .flat_map(|(key, _, _, _)| {
                key.key()
                    .labels()
                    .map(|l| (l.key().to_string(), l.value().to_string()))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(labels, [("backup_type".to_string(), "unknown".to_string())]);
    }
