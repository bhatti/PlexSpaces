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
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public
// General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Tests of the metrics service across its submodules (recorder, RED recorders, user series
//! admission, exposition parsing and the gRPC surface).

use std::collections::HashMap;
use std::sync::Arc;

use plexspaces_actor::{AuthenticatedNodeCall, MetricScopeAdmission, NodeCallKind, ScopeLabels};
use plexspaces_proto::metrics::v1::metric::Value as MetricValue;
use plexspaces_proto::metrics::v1::metrics_service_server::MetricsService;
use plexspaces_proto::metrics::v1::*;
use plexspaces_proto::node::v1::MetricsConfig;
use tonic::Request;

use super::exposition::{parse_prometheus_text, MetricsVisibility};
use super::recorder::{install_metrics_recorder, prometheus_builder};
use super::red::{activation_type_label, ACTIVATION_TYPES};
use super::service::MetricsServiceImpl;
use super::user_series::{
    user_metric, UserSeries, MAX_USER_METRIC_SERIES, MAX_USER_METRIC_SERIES_PER_TENANT,
};

    fn test_service() -> MetricsServiceImpl {
        let h = install_metrics_recorder(&MetricsConfig::default());
        MetricsServiceImpl::new(h)
    }

    fn render_histogram(config: &MetricsConfig) -> String {
        let recorder = prometheus_builder(config).build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::histogram!("plexspaces_quantile_test_seconds", "tenant_id" => "t1")
                .record(0.25);
        });
        handle.render()
    }

    #[test]
    fn test_default_config_emits_only_p50_and_p90() {
        let body = render_histogram(&MetricsConfig::default());
        assert!(body.contains(r#"quantile="0.5""#), "body={body}");
        assert!(body.contains(r#"quantile="0.9""#), "body={body}");
        for dropped in ["0", "0.95", "0.99", "0.999", "1"] {
            assert!(
                !body.contains(&format!(r#"quantile="{dropped}""#)),
                "quantile {dropped} present: {body}"
            );
        }
    }

    #[test]
    #[should_panic(expected = "invalid metrics config")]
    fn test_out_of_range_quantile_panics() {
        let _ = prometheus_builder(&MetricsConfig {
            quantiles: vec![1.5],
        });
    }

    #[test]
    fn test_configured_quantiles_replace_defaults() {
        let body = render_histogram(&MetricsConfig {
            quantiles: vec![0.99],
        });
        assert!(body.contains(r#"quantile="0.99""#), "body={body}");
        assert!(!body.contains(r#"quantile="0.5""#), "body={body}");
        assert!(!body.contains(r#"quantile="0.9""#), "body={body}");
    }

    /// A label value no other test records on the process-global recorder, so a sample found by
    /// it is this test's own.
    fn unique(prefix: &str) -> String {
        format!("{prefix}-{}", ulid::Ulid::new().to_string().to_lowercase())
    }

    /// The value of the one sample of `name` that carries `labels` in the exposition `text`.
    fn sample_value(text: &str, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        let filter: HashMap<String, String> =
            labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let mut found = parse_prometheus_text(text, name, &filter)
            .into_iter()
            .filter(|m| m.name == name);
        let sample = found.next()?;
        assert!(found.next().is_none(), "{name} {labels:?} is exported twice in {text}");
        match sample.value {
            Some(MetricValue::GaugeValue(v)) | Some(MetricValue::CounterValue(v)) => Some(v),
            other => panic!("unexpected sample value {other:?}"),
        }
    }

    async fn exported_text(service: &MetricsServiceImpl) -> String {
        service
            .export_prometheus(Request::new(ExportPrometheusRequest {
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap()
            .into_inner()
            .content
    }

    #[tokio::test]
    async fn test_export_prometheus_includes_recorded_counter() {
        let service = test_service();
        let namespace = unique("test-ns");
        metrics::counter!("plexspaces_actor_messages_routed_total", "namespace" => namespace.clone())
            .increment(1);

        let body = exported_text(&service).await;

        assert_eq!(
            sample_value(&body, "plexspaces_actor_messages_routed_total", &[("namespace", &namespace)]),
            Some(1.0),
            "body={body}"
        );
    }

    #[tokio::test]
    async fn test_record_metric_counter_visible_in_export() {
        let service = test_service();
        let env = unique("env");
        let request = open_request(RecordMetricRequest {
            metric: Some(Metric {
                name: "manual_test_counter".to_string(),
                labels: std::collections::HashMap::from([("env".to_string(), env.clone())]),
                timestamp: None,
                value: Some(MetricValue::CounterValue(3.0)),
            }),
            request_id: ulid::Ulid::new().to_string(),
        });
        service.record_metric(request).await.unwrap();

        let body = exported_text(&service).await;

        assert_eq!(
            sample_value(&body, "plexspaces_user_manual_test_counter", &[("env", &env)]),
            Some(3.0),
            "body={body}"
        );
    }

    fn counter(name: &str, labels: &[(&str, &str)]) -> RecordMetricRequest {
        RecordMetricRequest {
            metric: Some(Metric {
                name: name.to_string(),
                labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                timestamp: None,
                value: Some(MetricValue::CounterValue(1.0)),
            }),
            request_id: ulid::Ulid::new().to_string(),
        }
    }

    #[tokio::test]
    async fn record_metric_rejects_reserved_names_and_framework_labels() {
        let service = test_service();

        for request in [
            counter("plexspaces_actor_spawn_total", &[]),
            counter("Bad-Name", &[]),
            counter("fine_name", &[("tenant_id", "other-tenant")]),
            counter("fine_name", &[("Not-Snake", "x")]),
            counter("fine_name", &[("a", "1"), ("b", "2"), ("c", "3"), ("d", "4"), ("e", "5")]),
            counter("fine_name", &[("a", &"x".repeat(65))]),
        ] {
            let error = service.record_metric(open_request(request)).await.unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
        }
    }

    #[tokio::test]
    async fn record_metric_rejects_values_that_would_corrupt_the_series() {
        let service = test_service();
        let record = |value| {
            open_request(RecordMetricRequest {
                metric: Some(Metric {
                    name: "bad_values".to_string(),
                    labels: std::collections::HashMap::new(),
                    timestamp: None,
                    value: Some(value),
                }),
                request_id: ulid::Ulid::new().to_string(),
            })
        };

        for value in [
            MetricValue::CounterValue(f64::NAN),
            MetricValue::CounterValue(-1.0),
            MetricValue::CounterValue(1e300),
            MetricValue::GaugeValue(f64::NAN),
            MetricValue::GaugeValue(f64::INFINITY),
        ] {
            let error = service.record_metric(record(value)).await.unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
        }
        service.record_metric(record(MetricValue::CounterValue(0.0))).await.unwrap();
        
    }

    #[test]
    fn user_metrics_are_exported_under_their_own_prefix_with_sorted_labels() {
        let labels = HashMap::from([("b".to_string(), "2".to_string()), ("a".to_string(), "1".to_string())]);
        let (name, exported, key) = user_metric("t1", "jobs", &labels).unwrap();
        assert_eq!(name, "plexspaces_user_jobs");
        let keys: Vec<_> = exported.iter().map(|l| l.key().to_string()).collect();
        assert_eq!(keys, ["tenant_id", "a", "b"], "the tenant label comes first, then the sorted labels");
        let (_, _, same_key) = user_metric("t1", "jobs", &HashMap::from([("a".into(), "1".into()), ("b".into(), "2".into())])).unwrap();
        assert_eq!(key, same_key, "the series key does not depend on map order");
    }

    #[tokio::test]
    async fn record_metric_caps_the_number_of_distinct_series_per_tenant() {
        let service = test_service();
        for n in 0..MAX_USER_METRIC_SERIES_PER_TENANT {
            service
                .record_metric(open_request(counter("capped", &[("shard", &n.to_string())])))
                .await
                .unwrap();
        }

        let error = service
            .record_metric(open_request(counter("capped", &[("shard", "one-more")])))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        // An existing series keeps accepting values.
        service
            .record_metric(open_request(counter("capped", &[("shard", "0")])))
            .await
            .unwrap();
    }


    /// Everything the closure records, as `(metric name, sorted label pairs)` series.
    fn recorded_series(
        record: impl FnOnce(&tokio::runtime::Runtime),
    ) -> std::collections::BTreeSet<(String, Vec<(String, String)>)> {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        metrics::with_local_recorder(&recorder, || record(&runtime));
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(key, _, _, _)| {
                let mut labels: Vec<(String, String)> = key
                    .key()
                    .labels()
                    .map(|l| (l.key().to_string(), l.value().to_string()))
                    .collect();
                labels.sort();
                (key.key().name().to_string(), labels)
            })
            .collect()
    }

    /// A request the authentication layer processed on a node without authentication.
    fn open_request<T>(payload: T) -> Request<T> {
        let mut request = Request::new(payload);
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(false));
        request
    }

    fn with_tenant<T>(payload: T, tenant: &str) -> Request<T> {
        let mut request = Request::new(payload);
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        request
            .metadata_mut()
            .insert("x-tenant-id", tenant.parse().unwrap());
        request
    }

    fn pairs(labels: &[(&str, &str)]) -> Vec<(String, String)> {
        labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn typed_rpcs_emit_exactly_the_bounded_label_sets() {
        let series = recorded_series(|rt| {
            let service = MetricsServiceImpl::new(test_service().prometheus_handle);
            service.admit_scope("t1", "app");
            rt.block_on(async {
                service
                    .record_message_routing(with_tenant(
                        RecordMessageRoutingRequest {
                            namespace: "app".to_string(),
                            success: false,
                            error_type: "free text from a caller".to_string(),
                            ..Default::default()
                        },
                        "t1",
                    ))
                    .await
                    .unwrap();
                service
                    .record_actor_activation(with_tenant(
                        RecordActorActivationRequest {
                            namespace: "app".to_string(),
                            activation_type: "virtual".to_string(),
                            success: false,
                            ..Default::default()
                        },
                        "t1",
                    ))
                    .await
                    .unwrap();
                service
                    .record_channel_metrics(with_tenant(
                        RecordChannelMetricsRequest {
                            namespace: "app".to_string(),
                            operation: "ack".to_string(),
                            backend: "redis".to_string(),
                            success: false,
                            ..Default::default()
                        },
                        "t1",
                    ))
                    .await
                    .unwrap();
            });
        });

        let scope = [("namespace", "app"), ("tenant_id", "t1")];
        let with = |extra: &[(&str, &str)]| {
            let mut all = scope.to_vec();
            all.extend_from_slice(extra);
            all.sort();
            pairs(&all)
        };
        let expected = std::collections::BTreeSet::from([
            ("plexspaces_actor_messages_routed_total".to_string(), with(&[])),
            ("plexspaces_actor_messages_failed_total".to_string(), with(&[("reason", "other")])),
            ("plexspaces_actor_message_routing_duration_seconds".to_string(), with(&[])),
            ("plexspaces_actor_activations_total".to_string(), with(&[("activation_type", "virtual")])),
            ("plexspaces_actor_activation_errors_total".to_string(), with(&[])),
            ("plexspaces_actor_activation_duration_seconds".to_string(), with(&[("activation_type", "virtual")])),
            ("plexspaces_channel_operations_total".to_string(), with(&[("operation", "ack"), ("backend", "redis")])),
            ("plexspaces_channel_errors_total".to_string(), with(&[("operation", "ack"), ("backend", "redis")])),
            ("plexspaces_channel_operation_duration_seconds".to_string(), with(&[("operation", "ack"), ("backend", "redis")])),
        ]);
        assert_eq!(series, expected);
    }

    #[test]
    fn flooding_the_typed_rpcs_with_random_strings_creates_a_bounded_number_of_series() {
        let series = recorded_series(|rt| {
            let service = MetricsServiceImpl::new(test_service().prometheus_handle);
            service.admit_scope("t1", "real");
            rt.block_on(async {
                for n in 0..2_000 {
                    let random = format!("random-{n}");
                    service
                        .record_message_routing(with_tenant(
                            RecordMessageRoutingRequest {
                                namespace: random.clone(),
                                error_type: random.clone(),
                                ..Default::default()
                            },
                            &random,
                        ))
                        .await
                        .unwrap();
                    service
                        .record_actor_activation(with_tenant(
                            RecordActorActivationRequest {
                                namespace: random.clone(),
                                activation_type: random.clone(),
                                ..Default::default()
                            },
                            "t1",
                        ))
                        .await
                        .unwrap();
                    service
                        .record_channel_metrics(with_tenant(
                            RecordChannelMetricsRequest {
                                namespace: random.clone(),
                                operation: random.clone(),
                                backend: random,
                                success: n % 2 == 0,
                                ..Default::default()
                            },
                            "t1",
                        ))
                        .await
                        .unwrap();
                }
            });
        });

        // Request input never admits a scope, so only the admitted scope and the shared one
        // exist, times at most (activation types + 2) x (operations + 1) x (backends + 1).
        let scopes = 2;
        let per_scope_bound = 3 /* routing */
            + (ACTIVATION_TYPES.len() + 2) * 2 /* activation total and duration */ + 1
            + 3 * (plexspaces_channel::ChannelOperation::ALL.len() + 1)
                * (plexspaces_channel::BACKEND_LABELS.len() + 1);
        assert!(
            series.len() <= scopes * per_scope_bound,
            "{} series for 2000 random strings",
            series.len()
        );
        let scope_values: std::collections::BTreeSet<_> = series
            .iter()
            .flat_map(|(_, labels)| labels.iter())
            .filter(|(k, _)| k == "namespace" || k == "tenant_id")
            .map(|(_, v)| v.clone())
            .collect();
        assert_eq!(
            scope_values,
            std::collections::BTreeSet::from([plexspaces_actor::OTHER_SCOPE_LABEL.to_string()])
        );
    }

    #[test]
    fn a_flood_of_forged_scopes_neither_takes_slots_nor_evicts_real_scopes() {
        let service = test_service();
        service.admit_scope("real", "prod");
        for n in 0..plexspaces_actor::MAX_METRIC_SCOPES + 10 {
            let request = with_tenant((), &format!("forged-{n}"));
            service.scope_of(&request, &format!("ns-{n}")).unwrap();
        }
        assert_eq!(service.scopes.admitted(), 1);

        let request = with_tenant((), "real");
        assert_eq!(
            *service.scope_of(&request, "prod").unwrap(),
            ScopeLabels::new("real", "prod")
        );
        service.admit_scope("late-tenant", "ns");
        assert_eq!(service.scopes.admitted(), 2);
    }

    #[test]
    fn the_tenant_of_a_request_comes_only_from_the_authentication_layers_context() {
        let service = test_service();
        // Without the layer's marker a tenant header is not trusted.
        let mut skipped = Request::new(());
        skipped.metadata_mut().insert("x-tenant-id", "forged".parse().unwrap());
        assert_eq!(
            service.scope_of(&skipped, "ns").unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
        // With authentication on, a request without a tenant is refused, not the shared tenant.
        let mut no_tenant = Request::new(());
        no_tenant.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        assert_eq!(
            service.scope_of(&no_tenant, "ns").unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
        // Without authentication, the no-auth tenant.
        assert_eq!(
            *service.scope_of(&open_request(()), "ns").unwrap(),
            *service.scopes.get(plexspaces_common::NO_AUTH_TENANT_ID, "ns")
        );
    }

    /// Sender of a registered test actor; registration only reads its tenant.
    struct IdleSender(&'static str);

    #[async_trait::async_trait]
    impl plexspaces_actor::MessageSender for IdleSender {
        async fn tell(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            _message: plexspaces_proto::common::v1::Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }

        fn tenant_id(&self) -> Option<&str> {
            Some(self.0)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[test]
    fn a_registered_actor_scope_gets_its_own_series_and_forged_scopes_share_other() {
        let series = recorded_series(|rt| {
            let service = Arc::new(MetricsServiceImpl::new(test_service().prometheus_handle));
            rt.block_on(async {
                let registry = plexspaces_actor::ActorRegistry::new(
                    "test-node".to_string(),
                    plexspaces_actor::in_memory_object_registry().await,
                    service.clone(),
                );
                use plexspaces_actor::RequestContextExt;
                let ctx = plexspaces_actor::RequestContext::new_without_auth(
                    "t1".to_string(),
                    "real".to_string(),
                );
                registry
                    .register_actor(
                        &ctx,
                        plexspaces_actor::ActorRegistrationParams {
                            actor_id: plexspaces_actor::ActorId::new("a", "worker", "real", "test-node")
                                .unwrap(),
                            sender: Arc::new(IdleSender("t1")),
                            actor_type: "worker".to_string(),
                            config: None,
                            instance: None,
                            behavior_kind: None,
                        },
                    )
                    .await.unwrap();
                for namespace in ["real", "forged"] {
                    service
                        .record_message_routing(with_tenant(
                            RecordMessageRoutingRequest {
                                namespace: namespace.to_string(),
                                success: true,
                                ..Default::default()
                            },
                            "t1",
                        ))
                        .await
                        .unwrap();
                }
            });
        });

        let other = plexspaces_actor::OTHER_SCOPE_LABEL;
        let routed: std::collections::BTreeSet<(String, String)> = series
            .iter()
            .filter(|(name, _)| name == "plexspaces_actor_messages_routed_total")
            .map(|(_, labels)| {
                let value = |key: &str| {
                    labels.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap()
                };
                (value("tenant_id"), value("namespace"))
            })
            .collect();
        assert_eq!(
            routed,
            std::collections::BTreeSet::from([
                ("t1".to_string(), "real".to_string()),
                (other.to_string(), other.to_string()),
            ])
        );
    }

    #[test]
    fn admission_holds_the_per_tenant_and_global_caps() {
        let service = test_service();
        for n in 0..plexspaces_actor::MAX_SCOPES_PER_TENANT + 10 {
            service.admit_scope("one-tenant", &format!("ns-{n}"));
        }
        assert_eq!(service.scopes.admitted(), plexspaces_actor::MAX_SCOPES_PER_TENANT);

        let tenants = plexspaces_actor::MAX_METRIC_SCOPES / plexspaces_actor::MAX_SCOPES_PER_TENANT + 8;
        for tenant in 0..tenants {
            for n in 0..plexspaces_actor::MAX_SCOPES_PER_TENANT {
                service.admit_scope(&format!("tenant-{tenant}"), &format!("ns-{n}"));
            }
        }
        assert_eq!(service.scopes.admitted(), plexspaces_actor::MAX_METRIC_SCOPES);
    }

    #[tokio::test]
    async fn forged_tenants_allocate_nothing_when_refused() {
        let mut series = UserSeries::default();
        series.total = MAX_USER_METRIC_SERIES;
        for n in 0..50 {
            let refused = series
                .admit(&format!("forged-{n}"), "counter", "m", "k")
                .unwrap_err();
            assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
        }
        assert!(series.by_tenant.is_empty());
        assert!(series.kinds.is_empty());
    }

    #[tokio::test]
    async fn a_metric_type_is_per_tenant_and_never_leaks_across_tenants() {
        let service = test_service();
        service
            .record_metric(with_tenant(counter("shared_name", &[]), "tenant-a"))
            .await
            .unwrap();
        let gauge = RecordMetricRequest {
            metric: Some(Metric {
                name: "shared_name".to_string(),
                labels: HashMap::new(),
                timestamp: None,
                value: Some(MetricValue::GaugeValue(1.0)),
            }),
            request_id: String::new(),
        };
        service.record_metric(with_tenant(gauge.clone(), "tenant-b")).await.unwrap();

        let error = service.record_metric(with_tenant(gauge, "tenant-a")).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn record_metric_keeps_tenants_apart() {
        let service = test_service();
        for (tenant, value) in [("tenant-x", 1.0), ("tenant-y", 2.0)] {
            let request = RecordMetricRequest {
                metric: Some(Metric {
                    name: "isolated_gauge".to_string(),
                    labels: HashMap::new(),
                    timestamp: None,
                    value: Some(MetricValue::GaugeValue(value)),
                }),
                request_id: String::new(),
            };
            service.record_metric(with_tenant(request, tenant)).await.unwrap();
        }

        let text = plexspaces_actor::MetricsServiceAccess::export_prometheus_text(&service).await;
        let samples = crate::metrics_service::parse_prometheus_text(
            &text,
            "plexspaces_user_isolated_gauge",
            &HashMap::new(),
        );
        let mut by_tenant: Vec<(String, f64)> = samples
            .iter()
            .map(|m| match m.value {
                Some(MetricValue::GaugeValue(v)) => (m.labels["tenant_id"].clone(), v),
                _ => panic!("not a gauge"),
            })
            .collect();
        by_tenant.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            by_tenant,
            [("tenant-x".to_string(), 1.0), ("tenant-y".to_string(), 2.0)]
        );
    }

    #[tokio::test]
    async fn record_metric_rejects_a_second_type_for_the_same_name() {
        let service = test_service();
        service
            .record_metric(open_request(counter("typed_once", &[])))
            .await
            .unwrap();
        let gauge = RecordMetricRequest {
            metric: Some(Metric {
                name: "typed_once".to_string(),
                labels: HashMap::new(),
                timestamp: None,
                value: Some(MetricValue::GaugeValue(1.0)),
            }),
            request_id: String::new(),
        };
        let error = service.record_metric(open_request(gauge)).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn one_tenant_cannot_use_up_the_series_of_another() {
        let service = test_service();
        for n in 0..MAX_USER_METRIC_SERIES_PER_TENANT {
            service
                .record_metric(with_tenant(counter("greedy", &[("i", &n.to_string())]), "greedy"))
                .await
                .unwrap();
        }
        let refused = service
            .record_metric(with_tenant(counter("greedy", &[("i", "more")]), "greedy"))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::ResourceExhausted);

        service
            .record_metric(with_tenant(counter("modest", &[]), "other-tenant"))
            .await
            .unwrap();
    }

    #[test]
    fn exposition_text_parses_to_plain_samples_and_applies_the_filters() {
        let text = "# TYPE a counter\n\
                    a_total{tenant_id=\"t1\",namespace=\"ns\"} 3\n\
                    a_total{tenant_id=\"t2\",namespace=\"ns\"} 5\n\
                    plain 2.5\n\
                    skipped_nan NaN\n\
                    h_bucket{le=\"1\"} 4\n\
                    h_sum 9\n\
                    h_count 4\n\
                    broken{no_close 1\n";

        let all = parse_prometheus_text(text, "*", &HashMap::new());
        let names: Vec<_> = all.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["a_total", "a_total", "plain"]);

        let filter = HashMap::from([("tenant_id".to_string(), "t2".to_string())]);
        let only_t2 = parse_prometheus_text(text, "a_*", &filter);
        assert_eq!(only_t2.len(), 1);
        assert_eq!(only_t2[0].labels["namespace"], "ns");
        assert!(matches!(only_t2[0].value, Some(MetricValue::GaugeValue(v)) if v == 5.0));
    }

    const MIXED_EXPOSITION: &str = "# HELP node_up Node level\n\
        # TYPE node_up gauge\n\
        node_up 1\n\
        # HELP a_total Per tenant\n\
        # TYPE a_total counter\n\
        a_total{tenant_id=\"t1\",namespace=\"ns\"} 3\n\
        a_total{tenant_id=\"t2\",namespace=\"ns\"} 5\n\
        # HELP only_t2_total Other tenant only\n\
        # TYPE only_t2_total counter\n\
        only_t2_total{tenant_id=\"t2\"} 9\n\
        # TYPE lat histogram\n\
        lat_bucket{tenant_id=\"t1\",le=\"1\"} 2\n\
        lat_sum{tenant_id=\"t1\"} 0.5\n\
        lat_count{tenant_id=\"t1\"} 2\n\
        lat_bucket{tenant_id=\"t2\",le=\"1\"} 7\n";

    #[test]
    fn a_tenant_sees_only_its_own_series_in_the_exposition_text() {
        let text = MetricsVisibility::Tenant("t1".into()).filter_text(MIXED_EXPOSITION);
        assert!(text.contains("a_total{tenant_id=\"t1\",namespace=\"ns\"} 3"), "{text}");
        assert!(text.contains("lat_bucket{tenant_id=\"t1\",le=\"1\"} 2"), "{text}");
        assert!(text.contains("lat_count{tenant_id=\"t1\"} 2"), "{text}");
        // Other tenants' series and the unlabelled node-level ones are gone ...
        for hidden in ["t2", "node_up", "only_t2_total"] {
            assert!(!text.contains(hidden), "{hidden} leaked into {text}");
        }
        // ... and so are the HELP/TYPE lines of families the tenant has no series of, while
        // each family it does have keeps them exactly once.
        assert_eq!(text.matches("# TYPE a_total counter").count(), 1);
        assert_eq!(text.matches("# TYPE lat histogram").count(), 1);
    }

    #[test]
    fn the_system_view_is_the_whole_exposition() {
        assert_eq!(MetricsVisibility::All.filter_text(MIXED_EXPOSITION), MIXED_EXPOSITION);
    }

    #[test]
    fn a_tenant_filter_cannot_name_another_tenant() {
        let asked = HashMap::from([
            ("tenant_id".to_string(), "t2".to_string()),
            ("namespace".to_string(), "ns".to_string()),
        ]);
        let tenant = MetricsVisibility::Tenant("t1".into()).restrict(asked.clone());
        assert_eq!(tenant["tenant_id"], "t1");
        assert_eq!(tenant["namespace"], "ns");
        assert_eq!(MetricsVisibility::All.restrict(asked.clone()), asked);

        let samples = parse_prometheus_text(MIXED_EXPOSITION, "*", &tenant);
        assert!(samples.iter().all(|m| m.labels["tenant_id"] == "t1"));
        assert_eq!(samples.len(), 1);
    }

    #[test]
    fn a_label_value_cannot_forge_a_tenant_label() {
        // A user metric label value is free text; quote-aware parsing keeps it in one label.
        let text = "user_metric{tenant_id=\"mallory\",k=\"x\\\",tenant_id=\\\"victim\"} 1\n";
        let samples = parse_prometheus_text(text, "*", &HashMap::new());
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].labels["tenant_id"], "mallory");
        assert_eq!(samples[0].labels["k"], "x\",tenant_id=\"victim");
        let victim = MetricsVisibility::Tenant("victim".into());
        assert!(victim.filter_text(text).is_empty());
        assert!(parse_prometheus_text(text, "*", &victim.restrict(HashMap::new())).is_empty());
    }

    fn call_with(tenant: Option<&str>, node_call: Option<NodeCallKind>) -> Request<GetMetricsRequest> {
        let mut request = Request::new(GetMetricsRequest {
            request_id: ulid::Ulid::new().to_string(),
            name_pattern: "plexspaces_isolation_probe*".to_string(),
            label_filter: HashMap::new(),
        });
        // What the authentication layer leaves on every request it processed.
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));
        if let Some(tenant) = tenant {
            request.metadata_mut().insert("x-tenant-id", tenant.parse().unwrap());
        }
        if let Some(kind) = node_call {
            request
                .extensions_mut()
                .insert(AuthenticatedNodeCall::new("node:peer", kind));
            // A delegated call carries the wildcard grant (see `apply_request_context_to_grpc_metadata`).
            request.metadata_mut().insert("x-allowed-namespaces", "*".parse().unwrap());
        }
        request
    }

    /// A user's call: `tenant` with the grant `allowed` (comma-joined, as the layer stamps it).
    fn user_call(tenant: &str, allowed: &str) -> Request<GetMetricsRequest> {
        let mut request = call_with(Some(tenant), None);
        request.metadata_mut().insert("x-allowed-namespaces", allowed.parse().unwrap());
        request
    }

    const NAMESPACED_EXPOSITION: &str = "# TYPE a_total counter\n\
        a_total{tenant_id=\"t1\",namespace=\"ns-a\"} 1\n\
        a_total{tenant_id=\"t1\",namespace=\"ns-b\"} 2\n\
        a_total{tenant_id=\"t2\",namespace=\"ns-a\"} 4\n\
        # TYPE plexspaces_user_hits counter\n\
        plexspaces_user_hits{tenant_id=\"t1\"} 8\n\
        # TYPE aggregate_total counter\n\
        aggregate_total{tenant_id=\"t1\"} 16\n\
        node_up 1\n";

    fn restricted(namespaces: &[&str]) -> MetricsVisibility {
        MetricsVisibility::Namespaces {
            tenant: "t1".into(),
            allowed: namespaces.iter().map(|ns| ns.to_string()).collect(),
        }
    }

    #[test]
    fn a_restricted_caller_sees_its_namespaces_and_the_tenants_user_series_only() {
        let text = restricted(&["ns-a"]).filter_text(NAMESPACED_EXPOSITION);
        assert!(text.contains("a_total{tenant_id=\"t1\",namespace=\"ns-a\"} 1"), "{text}");
        assert!(text.contains("plexspaces_user_hits{tenant_id=\"t1\"} 8"), "{text}");
        // Another namespace, another tenant, a tenant series without a namespace label that is
        // not a user series (it may aggregate namespaces) and node-level series are hidden.
        for hidden in ["ns-b", "t2", "aggregate_total", "node_up"] {
            assert!(!text.contains(hidden), "{hidden} leaked into {text}");
        }

        let samples = restricted(&["ns-a"]).filter_metrics(parse_prometheus_text(
            NAMESPACED_EXPOSITION,
            "*",
            &restricted(&["ns-a"]).restrict(HashMap::new()),
        ));
        let mut names: Vec<_> = samples.iter().map(|m| m.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["a_total", "plexspaces_user_hits"]);

        // A grant that lists nothing sees only the user series; a tenant-wide caller sees all
        // of its tenant's series.
        let none = restricted(&[]).filter_text(NAMESPACED_EXPOSITION);
        assert!(none.contains("plexspaces_user_hits") && !none.contains("a_total{"), "{none}");
        let whole = MetricsVisibility::Tenant("t1".into()).filter_text(NAMESPACED_EXPOSITION);
        assert!(whole.contains("ns-b") && whole.contains("aggregate_total"), "{whole}");
    }

    #[test]
    fn visibility_follows_the_grant_rule() {
        let list = |entries: &[&str]| entries.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        assert_eq!(
            MetricsVisibility::of_grant("t1", &list(&["*"]), false),
            Some(MetricsVisibility::Tenant("t1".into()))
        );
        assert_eq!(
            MetricsVisibility::of_grant("t1", &[], true),
            Some(MetricsVisibility::Tenant("t1".into()))
        );
        assert_eq!(
            MetricsVisibility::of_grant("t1", &list(&["ns-a", "ns-b"]), false),
            Some(restricted(&["ns-a", "ns-b"]))
        );
        assert_eq!(MetricsVisibility::of_grant("t1", &[], false), Some(restricted(&[])));
        assert_eq!(
            MetricsVisibility::of_caller(&<plexspaces_actor::RequestContext as plexspaces_actor::RequestContextExt>::system_admin()),
            MetricsVisibility::All
        );
    }

    #[test]
    fn a_grant_without_a_tenant_has_no_visibility() {
        // `Tenant("")` would match series with an empty `tenant_id` label, which no tenant owns.
        for held in [vec![], vec!["*".to_string()], vec!["ns-a".to_string()]] {
            assert_eq!(MetricsVisibility::of_grant("", &held, false), None);
            assert_eq!(MetricsVisibility::of_grant("", &held, true), None);
        }
    }

    #[test]
    fn a_caller_the_layer_did_not_authenticate_sees_every_series() {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        // A node without authentication: a tenantless request carries the no-auth tenant.
        let unauthenticated =
            RequestContext::from_auth(RequestContext::default(), false, None).unwrap();
        assert_eq!(MetricsVisibility::of_caller(&unauthenticated), MetricsVisibility::All);

        // With authentication the same tenant name is only its own series.
        let authenticated = RequestContext::from_auth(
            RequestContext {
                tenant_id: "t1".to_string(),
                allowed_namespaces: vec!["*".to_string()],
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
        assert_eq!(MetricsVisibility::of_caller(&authenticated), MetricsVisibility::Tenant("t1".into()));
    }

    #[test]
    fn filtering_for_a_caller_that_sees_everything_returns_the_text_without_copying_it() {
        let all = MetricsVisibility::All.filter_text(NAMESPACED_EXPOSITION);
        assert!(matches!(all, std::borrow::Cow::Borrowed(_)));
        let narrowed = MetricsVisibility::Tenant("t1".into()).filter_text(NAMESPACED_EXPOSITION);
        assert!(matches!(narrowed, std::borrow::Cow::Owned(_)));
    }

    /// The `plexspaces_user_` prefix marks the series tenants record through `RecordMetric`,
    /// which the namespace-restricted views show to every caller of the tenant (they carry no
    /// namespace label). A framework series with the prefix would be shown the same way, so no
    /// framework series may use it: neither the catalogue nor any metric macro in the sources.
    #[test]
    fn no_framework_series_uses_the_tenant_series_prefix() {
        use super::definitions::unified_metric_definitions;
        use super::user_series::USER_METRIC_PREFIX;

        for definition in unified_metric_definitions() {
            assert!(
                !definition.name.starts_with(USER_METRIC_PREFIX),
                "{} is in the catalogue",
                definition.name
            );
        }

        // Every metric macro call of the workspace sources names its series with a literal
        // (`counter!("plexspaces_..."`); none of those literals may carry the prefix.
        let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut offenders = Vec::new();
        let mut pending = vec![crates_dir];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory).unwrap().flatten() {
                let path = entry.path();
                let name = entry.file_name();
                if path.is_dir() {
                    if name != "target" && name != "generated" && name != ".git" {
                        pending.push(path);
                    }
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap_or_default();
                    for (number, line) in source.lines().enumerate() {
                        let emits = ["counter!(", "gauge!(", "histogram!("]
                            .iter()
                            .any(|macro_call| line.contains(macro_call));
                        if emits && line.contains(&format!("\"{USER_METRIC_PREFIX}")) {
                            offenders.push(format!("{}:{}", path.display(), number + 1));
                        }
                    }
                }
            }
        }
        assert!(offenders.is_empty(), "framework series with the tenant prefix: {offenders:?}");
    }

    #[test]
    fn a_namespace_the_grant_does_not_list_is_denied_not_answered_empty() {
        let asked = |ns: &str| HashMap::from([("namespace".to_string(), ns.to_string())]);
        let visibility = restricted(&["ns-a"]);
        assert!(visibility.authorize_filter(&asked("ns-a")).is_ok());
        assert!(visibility.authorize_filter(&HashMap::new()).is_ok());
        for denied in ["ns-b", "", "*"] {
            let status = visibility.authorize_filter(&asked(denied)).unwrap_err();
            assert_eq!(status.code(), tonic::Code::PermissionDenied, "{denied:?}");
        }
        assert!(MetricsVisibility::Tenant("t1".into()).authorize_filter(&asked("ns-b")).is_ok());
    }

    #[tokio::test]
    async fn get_metrics_answers_each_caller_with_the_series_it_may_see() {
        let service = test_service();
        metrics::counter!("plexspaces_isolation_probe_total", "tenant_id" => "iso-a").increment(1);
        metrics::counter!("plexspaces_isolation_probe_total", "tenant_id" => "iso-b").increment(1);
        metrics::gauge!("plexspaces_isolation_probe_node_level").set(1.0);

        let tenants_seen = |response: tonic::Response<GetMetricsResponse>| {
            let mut seen: Vec<String> = response
                .into_inner()
                .metrics
                .iter()
                .map(|m| m.labels.get("tenant_id").cloned().unwrap_or_else(|| "<none>".into()))
                .collect();
            seen.sort();
            seen
        };

        // A delegated call carries a tenant and sees that tenant only.
        let delegated = service
            .get_metrics(call_with(Some("iso-a"), Some(NodeCallKind::Delegated)))
            .await
            .unwrap();
        assert_eq!(tenants_seen(delegated), ["iso-a"]);

        // A request that skipped the auth layer carries no marker: refused, not served.
        let mut skipped = call_with(Some("iso-a"), None);
        skipped.extensions_mut().remove::<plexspaces_actor::AuthLayerApplied>();
        let refused = service.get_metrics(skipped).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::Unauthenticated);

        // Authentication on and no tenant: refused too.
        let anonymous = service.get_metrics(call_with(None, None)).await.unwrap_err();
        assert_eq!(anonymous.code(), tonic::Code::Unauthenticated);

        // Authentication off: the layer's marker says so, and the caller sees every series,
        // node-level ones included, like `/metrics` and the dashboard on such a node.
        let mut open = call_with(None, None);
        open.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(false));
        assert_eq!(
            tenants_seen(service.get_metrics(open).await.unwrap()),
            ["<none>", "iso-a", "iso-b"]
        );

        // Naming another tenant in the filter does not widen the view.
        let mut request = call_with(Some("iso-a"), Some(NodeCallKind::Delegated));
        request.get_mut().label_filter.insert("tenant_id".into(), "iso-b".into());
        assert_eq!(tenants_seen(service.get_metrics(request).await.unwrap()), ["iso-a"]);

        // Only an internal node call sees every series, node-level ones included.
        let internal = service
            .get_metrics(call_with(None, Some(NodeCallKind::Internal)))
            .await
            .unwrap();
        assert_eq!(tenants_seen(internal), ["<none>", "iso-a", "iso-b"]);
    }

    #[tokio::test]
    async fn get_metrics_of_a_restricted_token_shows_only_the_namespaces_it_holds() {
        let service = test_service();
        for namespace in ["ns-a", "ns-b"] {
            metrics::counter!(
                "plexspaces_isolation_ns_total",
                "tenant_id" => "iso-n",
                "namespace" => namespace
            )
            .increment(1);
        }
        let namespaces_seen = |response: tonic::Response<GetMetricsResponse>| {
            let mut seen: Vec<String> = response
                .into_inner()
                .metrics
                .iter()
                .map(|m| m.labels["namespace"].clone())
                .collect();
            seen.sort();
            seen
        };
        let ask = |mut request: Request<GetMetricsRequest>, namespace: Option<&str>| {
            request.get_mut().name_pattern = "plexspaces_isolation_ns*".to_string();
            if let Some(namespace) = namespace {
                request.get_mut().label_filter.insert("namespace".into(), namespace.into());
            }
            request
        };

        let restricted = service
            .get_metrics(ask(user_call("iso-n", "ns-a"), None))
            .await
            .unwrap();
        assert_eq!(namespaces_seen(restricted), ["ns-a"]);

        let own = service
            .get_metrics(ask(user_call("iso-n", "ns-a"), Some("ns-a")))
            .await
            .unwrap();
        assert_eq!(namespaces_seen(own), ["ns-a"]);

        // Asking for a namespace outside the grant is denied, whether or not it has series.
        for other in ["ns-b", "ns-unknown"] {
            let denied = service
                .get_metrics(ask(user_call("iso-n", "ns-a"), Some(other)))
                .await
                .unwrap_err();
            assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{other}");
        }

        // A token with no grant reaches no namespace; a wildcard holder reaches all of them.
        let none = service.get_metrics(ask(user_call("iso-n", ""), None)).await.unwrap();
        assert!(namespaces_seen(none).is_empty());
        let wildcard = service.get_metrics(ask(user_call("iso-n", "*"), None)).await.unwrap();
        assert_eq!(namespaces_seen(wildcard), ["ns-a", "ns-b"]);

        // A delegated call (what a peer dashboard sends) carries the wildcard and receives the
        // whole tenant; the forwarding dashboard filters the rows for its own caller.
        let delegated = service
            .get_metrics(ask(call_with(Some("iso-n"), Some(NodeCallKind::Delegated)), None))
            .await
            .unwrap();
        assert_eq!(namespaces_seen(delegated), ["ns-a", "ns-b"]);
    }

    #[test]
    fn activation_types_outside_the_closed_set_are_folded() {
        assert_eq!(activation_type_label("lazy"), "lazy");
        assert_eq!(activation_type_label("virtual"), "virtual");
        assert_eq!(activation_type_label(""), "unknown");
        assert_eq!(activation_type_label("actor-123456"), "other");
    }

    #[tokio::test]
    async fn test_record_message_routing_rpc() {
        let service = test_service();
        let namespace = unique("app");
        service.admit_scope(plexspaces_common::NO_AUTH_TENANT_ID, &namespace);
        let request = open_request(RecordMessageRoutingRequest {
            actor_id: "a1".to_string(),
            namespace: namespace.clone(),
            success: true,
            duration: Some(prost_types::Duration {
                seconds: 0,
                nanos: 1_000_000,
            }),
            error_type: String::new(),
            request_id: ulid::Ulid::new().to_string(),
        });
        service.record_message_routing(request).await.unwrap();

        let body = exported_text(&service).await;

        assert_eq!(
            sample_value(
                &body,
                "plexspaces_actor_messages_routed_total",
                &[
                    ("namespace", &namespace),
                    ("tenant_id", plexspaces_common::NO_AUTH_TENANT_ID),
                ],
            ),
            Some(1.0),
            "body={body}"
        );
    }

    #[tokio::test]
    async fn test_list_metric_definitions_includes_unified() {
        let service = test_service();
        let request = Request::new(ListMetricDefinitionsRequest {
            name_pattern: "plexspaces_actor_messages_*".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        });
        let response = service.list_metric_definitions(request).await.unwrap();
        let names: Vec<_> = response
            .get_ref()
            .definitions
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(names.contains(&"plexspaces_actor_messages_routed_total"));
        assert!(names.contains(&"plexspaces_actor_messages_failed_total"));
    }

    #[tokio::test]
    async fn test_get_metrics_filters_by_name() {
        let service = test_service();
        let namespace = unique("z9");
        metrics::counter!("plexspaces_actor_messages_routed_total", "namespace" => namespace.clone())
            .increment(1);
        metrics::counter!("plexspaces_actor_messages_failed_total", "namespace" => namespace.clone())
            .increment(1);
        // The series carries no tenant, so only the node-wide (internal node call) view has it.
        let mut request = Request::new(GetMetricsRequest {
            name_pattern: "plexspaces_actor_messages_routed*".to_string(),
            label_filter: HashMap::from([("namespace".to_string(), namespace.clone())]),
            request_id: ulid::Ulid::new().to_string(),
        });
        request
            .extensions_mut()
            .insert(AuthenticatedNodeCall::new("node:peer", NodeCallKind::Internal));
        let response = service.get_metrics(request).await.unwrap();
        let metrics = &response.get_ref().metrics;
        assert_eq!(metrics.len(), 1, "only the routed series matches the name and label: {metrics:?}");
        assert_eq!(metrics[0].name, "plexspaces_actor_messages_routed_total");
        assert_eq!(metrics[0].labels["namespace"], namespace);
        assert!(matches!(metrics[0].value, Some(MetricValue::GaugeValue(v)) if v == 1.0));
    }

    #[tokio::test]
    async fn test_metrics_service_access_matches_grpc_read_paths() {
        use plexspaces_actor::MetricsServiceAccess;

        let service = test_service();
        let namespace = unique("trait-ns");
        metrics::counter!("plexspaces_actor_messages_routed_total", "namespace" => namespace.clone())
            .increment(3);
        let text = MetricsServiceAccess::export_prometheus_text(&service).await;
        assert_eq!(
            sample_value(&text, "plexspaces_actor_messages_routed_total", &[("namespace", &namespace)]),
            Some(3.0),
            "text={text}"
        );
        let mut lf = std::collections::HashMap::new();
        lf.insert("namespace".to_string(), namespace.clone());
        let samples = crate::metrics_service::parse_prometheus_text(
            &text,
            "plexspaces_actor_messages_routed_total",
            &lf,
        );
        let sum: f64 = samples
            .iter()
            .filter_map(|m| match &m.value {
                Some(MetricValue::GaugeValue(v)) => Some(*v),
                Some(MetricValue::CounterValue(v)) => Some(*v),
                _ => None,
            })
            .sum();
        assert_eq!(sum, 3.0, "samples={:?}", samples);
        let pattern = "plexspaces_actor_spawn_total";
        let defs: Vec<_> = crate::metrics_service::unified_metric_definitions()
            .into_iter()
            .filter(|d| crate::metrics_service::metric_name_matches(pattern, &d.name))
            .collect();
        assert!(
            defs.iter()
                .any(|d| d.name == "plexspaces_actor_spawn_total"),
            "defs={:?}",
            defs
        );
    }

    /// What the typed recorders emit (successes and failures) must be what the catalogue
    /// declares: same names, same label keys.
    #[test]
    fn test_catalogue_declares_the_labels_the_red_recorders_emit() {
        use super::definitions::unified_metric_definitions;
        use super::red::{
            record_actor_activation_red, record_channel_metrics_red, record_message_routing_red,
        };

        let recorder = prometheus_builder(&MetricsConfig::default()).build_recorder();
        let handle = recorder.handle();
        let scope = ScopeLabels { tenant_id: "t1".into(), namespace: "ns".into() };
        metrics::with_local_recorder(&recorder, || {
            for success in [true, false] {
                record_message_routing_red(&scope, success, 0.01, "mailbox_full");
                record_actor_activation_red(&scope, "lazy", success, 0.01);
                record_channel_metrics_red(&scope, "send", "in_memory", success, 0.01);
            }
        });

        let catalogue = unified_metric_definitions();
        let samples = super::exposition::parse_prometheus_text(&handle.render(), "plexspaces_*", &HashMap::new());
        assert!(samples.len() >= 8, "samples={samples:?}");
        for sample in samples {
            let definition = catalogue
                .iter()
                .find(|d| d.name == sample.name)
                .unwrap_or_else(|| panic!("{} is emitted but not in the catalogue", sample.name));
            let mut emitted: Vec<_> = sample.labels.keys().filter(|k| *k != "quantile").cloned().collect();
            emitted.sort();
            let mut declared = definition.labels.clone();
            declared.sort();
            assert_eq!(emitted, declared, "labels of {}", sample.name);
        }
    }
