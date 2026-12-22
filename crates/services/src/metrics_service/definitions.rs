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

//! The catalogue of framework metrics served by `ListMetricDefinitions`.
//!
//! This is pure data, kept apart from the service so that adding a metric does not touch
//! request handling. Each group function is one table, so the catalogue stays reviewable.

use plexspaces_proto::metrics::v1::{MetricDefinition, MetricType};

const SCOPE: &[&str] = &["tenant_id", "namespace"];
const SCOPE_OUTCOME: &[&str] = &["tenant_id", "namespace", "outcome"];
const SCOPE_REASON: &[&str] = &["tenant_id", "namespace", "reason"];
const SCOPE_ERROR_TYPE: &[&str] = &["tenant_id", "namespace", "error_type"];
const CHANNEL_LABELS: &[&str] = &["tenant_id", "namespace", "operation", "backend"];
const GRPC_LABELS: &[&str] = &["grpc_service", "grpc_method"];
const FAST_BUCKETS: &[f64] = &[0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0];
const LIFECYCLE_BUCKETS: &[f64] = &[0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0];

fn definition(
    name: &str,
    metric_type: MetricType,
    help: &str,
    labels: &[&str],
    buckets: &[f64],
) -> MetricDefinition {
    MetricDefinition {
        name: name.to_string(),
        r#type: metric_type as i32,
        help: help.to_string(),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        buckets: buckets.to_vec(),
    }
}

fn counter(name: &str, help: &str, labels: &[&str]) -> MetricDefinition {
    definition(name, MetricType::MetricTypeCounter, help, labels, &[])
}

fn gauge(name: &str, help: &str, labels: &[&str]) -> MetricDefinition {
    definition(name, MetricType::MetricTypeGauge, help, labels, &[])
}

fn histogram(name: &str, help: &str, labels: &[&str], buckets: &[f64]) -> MetricDefinition {
    definition(name, MetricType::MetricTypeHistogram, help, labels, buckets)
}

pub(crate) fn unified_metric_definitions() -> Vec<MetricDefinition> {
    let mut defs = actor_metric_definitions();
    defs.extend(channel_metric_definitions());
    defs.extend(grpc_metric_definitions());
    defs.extend(node_wide_metric_definitions());
    defs
}

fn actor_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "plexspaces_actor_messages_routed_total",
            "Messages routed by actor references (rate)",
            SCOPE,
        ),
        counter(
            "plexspaces_actor_messages_failed_total",
            "Failed message routings",
            SCOPE_REASON,
        ),
        histogram(
            "plexspaces_actor_message_routing_duration_seconds",
            "Message routing duration",
            SCOPE,
            &[0.000_1, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0],
        ),
        counter(
            "plexspaces_actor_activations_total",
            "Actor activations by type",
            &["tenant_id", "namespace", "activation_type"],
        ),
        counter(
            "plexspaces_actor_activation_errors_total",
            "Failed actor activations",
            SCOPE,
        ),
        histogram(
            "plexspaces_actor_activation_duration_seconds",
            "Actor activation duration",
            &["tenant_id", "namespace", "activation_type"],
            FAST_BUCKETS,
        ),
        counter(
            "plexspaces_actor_spawn_total",
            "Total actors registered on this node (spawn/register)",
            SCOPE,
        ),
        gauge(
            "plexspaces_actor_active",
            "Currently registered active actors on this node",
            SCOPE,
        ),
    ]
}

fn channel_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "plexspaces_channel_operations_total",
            "Channel operations",
            CHANNEL_LABELS,
        ),
        counter(
            "plexspaces_channel_errors_total",
            "Channel operation errors",
            CHANNEL_LABELS,
        ),
        histogram(
            "plexspaces_channel_operation_duration_seconds",
            "Channel operation duration",
            CHANNEL_LABELS,
            FAST_BUCKETS,
        ),
        counter(
            "plexspaces_channel_backend_operations_total",
            "Channel backend operations by outcome (send, receive, ack, nack, ...)",
            &["tenant_id", "namespace", "backend", "operation", "outcome"],
        ),
    ]
}

fn grpc_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "grpc_server_started_total",
            "gRPC requests started",
            GRPC_LABELS,
        ),
        counter(
            "grpc_server_handled_total",
            "gRPC requests completed",
            &["grpc_service", "grpc_method", "grpc_code"],
        ),
        histogram(
            "grpc_server_handling_seconds",
            "gRPC handling latency",
            GRPC_LABELS,
            &[0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0],
        ),
        gauge(
            "grpc_server_active_requests",
            "Active gRPC requests",
            GRPC_LABELS,
        ),
        counter(
            "grpc_server_rate_limited_total",
            "gRPC calls refused by the per-tenant rate limit",
            &[],
        ),
        counter(
            "plexspaces_http_connection_limit_reached_total",
            "Times a listener paused accepting at runtime.grpc.max_connections",
            &[],
        ),
        counter(
            "grpc_server_msg_received_total",
            "gRPC stream messages received",
            GRPC_LABELS,
        ),
        counter(
            "grpc_server_msg_sent_total",
            "gRPC stream messages sent",
            GRPC_LABELS,
        ),
    ]
}

fn node_wide_metric_definitions() -> Vec<MetricDefinition> {
    let mut defs = node_metric_definitions();
    defs.extend(actor_lifecycle_metric_definitions());
    defs.extend(application_startup_metric_definitions());
    defs.extend(application_shutdown_metric_definitions());
    defs.extend(application_supervisor_metric_definitions());
    defs.extend(outbox_metric_definitions());
    defs.extend(task_metric_definitions());
    defs
}

fn node_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter("plexspaces_node_health_requests_total", "Total health check requests", &[]),
        counter(
            "plexspaces_node_readiness_checks_total",
            "Readiness evaluations: one per external probe (source=probe) and one per background evaluator run (source=background)",
            &["source"],
        ),
        counter(
            "plexspaces_node_liveness_checks_total",
            "Liveness evaluations: one per external probe (source=probe) and one per background evaluator run (source=background)",
            &["source"],
        ),
        counter(
            "plexspaces_node_application_deploy_attempts_total",
            "Total application deployment attempts",
            SCOPE,
        ),
        counter(
            "plexspaces_node_application_deploy_success_total",
            "Total successful application deployments",
            SCOPE,
        ),
        counter(
            "plexspaces_node_application_undeploy_attempts_total",
            "Total application undeployment attempts",
            SCOPE,
        ),
        counter(
            "plexspaces_node_application_undeploy_success_total",
            "Total successful application undeployments",
            SCOPE,
        ),
    ]
}

fn actor_lifecycle_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "plexspaces_actor_init_total",
            "Total actor initializations",
            &["tenant_id", "namespace", "outcome"],
        ),
        counter(
            "plexspaces_actor_terminate_total",
            "Total actor terminations",
            SCOPE_REASON,
        ),
        counter(
            "plexspaces_actor_exit_handled_total",
            "Total exit signals handled by actors",
            &["tenant_id", "namespace", "action"],
        ),
        counter(
            "plexspaces_supervisor_child_started_total",
            "Total supervisor child starts",
            SCOPE,
        ),
        counter(
            "plexspaces_supervisor_child_restarted_total",
            "Total supervisor child restarts",
            SCOPE,
        ),
    ]
}

fn application_startup_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "plexspaces_application_startup_total",
            "Total application startup attempts",
            SCOPE,
        ),
        histogram(
            "plexspaces_application_startup_duration_seconds",
            "Application startup duration in seconds",
            SCOPE,
            LIFECYCLE_BUCKETS,
        ),
        counter(
            "plexspaces_application_startup_success_total",
            "Total successful application startups",
            SCOPE,
        ),
        counter(
            "plexspaces_application_startup_errors_total",
            "Total failed application startup attempts",
            SCOPE,
        ),
    ]
}

fn application_shutdown_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "plexspaces_application_shutdown_total",
            "Total application shutdown attempts",
            SCOPE,
        ),
        histogram(
            "plexspaces_application_shutdown_duration_seconds",
            "Application shutdown duration in seconds",
            SCOPE,
            LIFECYCLE_BUCKETS,
        ),
        counter(
            "plexspaces_application_shutdown_success_total",
            "Total successful application shutdowns",
            SCOPE,
        ),
        counter(
            "plexspaces_application_shutdown_errors_total",
            "Total failed application shutdown attempts",
            SCOPE_ERROR_TYPE,
        ),
    ]
}

fn application_supervisor_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "plexspaces_application_supervisor_tree_init_total",
            "Total application supervisor tree initialization attempts",
            SCOPE,
        ),
        histogram(
            "plexspaces_application_supervisor_tree_init_duration_seconds",
            "Application supervisor tree initialization duration in seconds",
            SCOPE,
            LIFECYCLE_BUCKETS,
        ),
        counter(
            "plexspaces_application_supervisor_tree_init_errors_total",
            "Total failed application supervisor tree initialization attempts",
            SCOPE_ERROR_TYPE,
        ),
        counter(
            "plexspaces_application_supervisor_tree_init_success_total",
            "Total successful application supervisor tree initializations",
            SCOPE,
        ),
        counter(
            "plexspaces_application_supervisor_shutdown_total",
            "Total application supervisor hierarchy shutdown attempts",
            SCOPE,
        ),
        histogram(
            "plexspaces_application_supervisor_shutdown_duration_seconds",
            "Application supervisor hierarchy shutdown duration in seconds",
            SCOPE,
            LIFECYCLE_BUCKETS,
        ),
        counter(
            "plexspaces_application_supervisor_shutdown_errors_total",
            "Total failed application supervisor hierarchy shutdown attempts",
            SCOPE_ERROR_TYPE,
        ),
    ]
}

fn task_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "plexspaces_task_submitted_total",
            "Background tasks accepted by submit",
            SCOPE,
        ),
        counter(
            "plexspaces_task_completed_total",
            "Background tasks that reached a terminal status",
            SCOPE_OUTCOME,
        ),
        counter(
            "plexspaces_task_retries_total",
            "Background task attempts requeued with backoff",
            SCOPE,
        ),
    ]
}

fn outbox_metric_definitions() -> Vec<MetricDefinition> {
    vec![
        counter(
            "plexspaces_outbox_enqueued_total",
            "Messages stored in the node outbox",
            SCOPE,
        ),
        counter(
            "plexspaces_outbox_expedited_total",
            "Deferred outbox messages made due by a reachability event",
            &[],
        ),
        counter(
            "plexspaces_outbox_relay_delivered_total",
            "Outbox messages successfully delivered",
            SCOPE,
        ),
        counter(
            "plexspaces_outbox_relay_errors_total",
            "Outbox non-backpressure delivery errors",
            SCOPE,
        ),
        counter(
            "plexspaces_outbox_relay_dead_lettered_total",
            "Outbox messages sent to dead-letter queue",
            SCOPE,
        ),
        counter(
            "plexspaces_outbox_relay_retries_total",
            "Outbox retry attempts",
            SCOPE,
        ),
        counter(
            "plexspaces_outbox_relay_backpressure_total",
            "Outbox RESOURCE_EXHAUSTED backpressure responses",
            SCOPE,
        ),
        gauge(
            "plexspaces_outbox_relay_pending",
            "Outbox pending messages in channel",
            SCOPE,
        ),
        gauge(
            "plexspaces_outbox_limiter_current_limit",
            "Current AIMD concurrency limit",
            SCOPE,
        ),
        gauge(
            "plexspaces_outbox_limiter_in_flight",
            "Current in-flight concurrency permits",
            SCOPE,
        ),
        counter(
            "plexspaces_outbox_limiter_success_total",
            "Limiter permits completed successfully",
            SCOPE,
        ),
        counter(
            "plexspaces_outbox_limiter_rejection_total",
            "RESOURCE_EXHAUSTED rejections triggering multiplicative decrease",
            SCOPE,
        ),
        counter(
            "plexspaces_outbox_limiter_acquire_rejected_total",
            "Permit acquisition failures at capacity",
            SCOPE,
        ),
    ]
}

#[cfg(test)]
mod catalogue_tests {
    use super::*;
    use std::collections::HashSet;

    /// Label keys with a closed or bounded value set; anything else (ids, names, free text)
    /// must never become a label.
    const BOUNDED_LABELS: &[&str] = &[
        "tenant_id",
        "namespace",
        "reason",
        "error_type",
        "operation",
        "backend",
        "outcome",
        "action",
        "activation_type",
        "grpc_service",
        "grpc_method",
        "grpc_code",
        "source",
    ];

    #[test]
    fn names_are_unique_prefixed_and_labels_bounded() {
        let defs = unified_metric_definitions();
        let mut names = HashSet::new();
        for def in &defs {
            assert!(
                names.insert(def.name.clone()),
                "duplicate definition {}",
                def.name
            );
            assert!(
                def.name.starts_with("plexspaces_") || def.name.starts_with("grpc_server_"),
                "{}",
                def.name
            );
            let mut labels = HashSet::new();
            for label in &def.labels {
                assert!(labels.insert(label), "{} repeats label {label}", def.name);
                assert!(
                    BOUNDED_LABELS.contains(&label.as_str()),
                    "{} has unbounded label {label}",
                    def.name
                );
            }
            assert!(!def.help.is_empty(), "{} has no help", def.name);
            let is_histogram = def.r#type == MetricType::MetricTypeHistogram as i32;
            assert_eq!(
                is_histogram,
                !def.buckets.is_empty(),
                "{} buckets",
                def.name
            );
        }
    }

    #[test]
    fn application_deploy_series_carry_the_scope() {
        let defs = unified_metric_definitions();
        for name in [
            "plexspaces_node_application_deploy_attempts_total",
            "plexspaces_node_application_deploy_success_total",
            "plexspaces_node_application_undeploy_attempts_total",
            "plexspaces_node_application_undeploy_success_total",
        ] {
            let def = defs
                .iter()
                .find(|d| d.name == name)
                .unwrap_or_else(|| panic!("{name} missing"));
            assert_eq!(def.labels, ["tenant_id", "namespace"], "{name}");
        }
    }
}
