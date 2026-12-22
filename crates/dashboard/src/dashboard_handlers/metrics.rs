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

//! Metrics API endpoints: the local-recorder chart summary and the metrics table.
//!
//! Split from the other API areas because both endpoints translate metric values (Prometheus
//! recorder text, proto `Metric` variants) rather than registry or topology data.

use axum::{
    extract::Query,
    http::{HeaderMap, StatusCode},
    response::Json,
};
use std::collections::HashMap;

use plexspaces_actor::local_prometheus_recorder_chart_summary;
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetDashboardMetricsRequest, GetMetricsTableRequest,
};

use super::request::{dashboard_request, http_status_of, param, timestamp_to_json};
use super::HttpGatewayState;

/// API: Chart aggregates from the **local** process Prometheus recorder (`GetDashboardMetrics` pipeline).
///
/// If `node_id` is set and does not match this process's configured node id, returns zeros with
/// `scope: "remote"` (only the local recorder is available to this handler).
pub(super) async fn api_local_recorder_summary(
    axum::extract::State((_, auth_disabled, _, service_locator, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let requested = param(&params, "node_id");
    let local_id = service_locator
        .get_node_config()
        .await
        .map(|c| c.id)
        .unwrap_or_default();
    if !requested.is_empty() && !local_id.is_empty() && requested != local_id {
        return Ok(Json(serde_json::json!({
            "scope": "remote",
            "message_routing_latency_avg_ms": 0.0,
            "message_routing_latency_max_ms": 0.0,
            "actor_message_processing_latency_avg_ms": 0.0,
            "actor_message_processing_latency_max_ms": 0.0,
            "application_supervisors_total": 0,
        })));
    }

    let req = dashboard_request(
        GetDashboardMetricsRequest {
            request_id: ulid::Ulid::new().to_string(),
            namespace: String::new(),
            name_pattern: "*".to_string(),
            label_filter: HashMap::new(),
            include_definitions: false,
            include_prometheus_text: true,
        },
        &headers,
        !auth_disabled,
    );
    let text = dashboard
        .get_dashboard_metrics(req)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner()
        .prometheus_text;
    let s = local_prometheus_recorder_chart_summary(&text);
    Ok(Json(serde_json::json!({
        "scope": "local",
        "message_routing_latency_avg_ms": s.message_routing_latency_avg_ms,
        "message_routing_latency_max_ms": s.message_routing_latency_max_ms,
        "actor_message_processing_latency_avg_ms": s.actor_message_processing_latency_avg_ms,
        "actor_message_processing_latency_max_ms": s.actor_message_processing_latency_max_ms,
        "application_supervisors_total": s.application_supervisors_total,
    })))
}

/// One metrics-table row: name, type tag, value, labels and optional timestamp.
fn metric_to_json(m: &plexspaces_proto::metrics::v1::Metric) -> serde_json::Value {
    use plexspaces_proto::metrics::v1::metric::Value as MV;
    let labels: serde_json::Map<String, serde_json::Value> = m
        .labels
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    let (metric_type, value) = match &m.value {
        Some(MV::CounterValue(v)) => ("counter", serde_json::json!(v)),
        Some(MV::GaugeValue(v)) => ("gauge", serde_json::json!(v)),
        Some(MV::HistogramValue(h)) => (
            "histogram",
            serde_json::json!({"count": h.count, "sum": h.sum}),
        ),
        Some(MV::SummaryValue(s)) => (
            "summary",
            serde_json::json!({"count": s.count, "sum": s.sum}),
        ),
        None => ("unknown", serde_json::Value::Null),
    };
    let mut mj = serde_json::Map::new();
    mj.insert("name".into(), m.name.clone().into());
    mj.insert("metric_type".into(), metric_type.into());
    mj.insert("value".into(), value);
    mj.insert("labels".into(), serde_json::Value::Object(labels));
    if let Some(ts) = &m.timestamp {
        mj.insert("timestamp".into(), timestamp_to_json(ts));
    }
    serde_json::Value::Object(mj)
}

/// `label_<name>=<value>` query parameters as a label filter keyed by `<name>`.
fn label_filter(params: &HashMap<String, String>) -> HashMap<String, String> {
    params
        .iter()
        .filter(|(k, _)| k.starts_with("label_"))
        .map(|(k, v)| (k.trim_start_matches("label_").to_string(), v.clone()))
        .collect()
}

/// API: Get metrics table
pub(super) async fn api_metrics_table(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetMetricsTableRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            namespace: param(&params, "namespace"),
            name_pattern: params
                .get("name_pattern")
                .cloned()
                .unwrap_or_else(|| "*".to_string()),
            label_filter: label_filter(&params),
        },
        &headers,
        !auth_disabled,
    );

    // A namespace the token does not hold is denied by the service (403), not an empty table.
    let inner = dashboard_service
        .get_metrics_table(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let metrics: Vec<serde_json::Value> = inner.metrics.iter().map(metric_to_json).collect();

    Ok(Json(serde_json::json!({ "metrics": metrics })))
}

#[cfg(test)]
mod tests {
    use super::{label_filter, metric_to_json};
    use plexspaces_proto::metrics::v1::{
        metric::Value as MV, HistogramValue, Metric, SummaryValue,
    };
    use serde_json::json;
    use std::collections::HashMap;

    fn metric(name: &str, value: Option<MV>) -> Metric {
        Metric {
            name: name.to_string(),
            value,
            ..Default::default()
        }
    }

    #[test]
    fn scalar_metrics_carry_their_type_tag_and_value() {
        assert_eq!(
            metric_to_json(&metric(
                "actor_messages_total",
                Some(MV::CounterValue(42.0))
            )),
            json!({"name": "actor_messages_total", "metric_type": "counter", "value": 42.0, "labels": {}})
        );
        assert_eq!(
            metric_to_json(&metric("active_actors", Some(MV::GaugeValue(7.0)))),
            json!({"name": "active_actors", "metric_type": "gauge", "value": 7.0, "labels": {}})
        );
    }

    #[test]
    fn distribution_metrics_report_count_and_sum() {
        let histogram = HistogramValue {
            count: 3,
            sum: 1.5,
            ..Default::default()
        };
        let summary = SummaryValue {
            count: 2,
            sum: 0.5,
            ..Default::default()
        };
        let histogram = metric_to_json(&metric("latency", Some(MV::HistogramValue(histogram))));
        assert_eq!(histogram["metric_type"], "histogram");
        assert_eq!(histogram["value"], json!({"count": 3, "sum": 1.5}));
        let summary = metric_to_json(&metric("size", Some(MV::SummaryValue(summary))));
        assert_eq!(summary["metric_type"], "summary");
        assert_eq!(summary["value"], json!({"count": 2, "sum": 0.5}));
    }

    #[test]
    fn metric_without_a_value_is_unknown_and_labels_are_kept() {
        let mut m = metric("odd", None);
        m.labels.insert("tenant".into(), "t1".into());
        let rendered = metric_to_json(&m);
        assert_eq!(rendered["metric_type"], "unknown");
        assert_eq!(rendered["value"], serde_json::Value::Null);
        assert_eq!(rendered["labels"], json!({"tenant": "t1"}));
        assert!(rendered.get("timestamp").is_none());
    }

    #[test]
    fn label_filter_takes_only_label_prefixed_parameters() {
        let params: HashMap<String, String> = [
            ("label_tenant".to_string(), "t1".to_string()),
            ("name_pattern".to_string(), "*".to_string()),
        ]
        .into();
        assert_eq!(
            label_filter(&params),
            HashMap::from([("tenant".to_string(), "t1".to_string())])
        );
    }
}
