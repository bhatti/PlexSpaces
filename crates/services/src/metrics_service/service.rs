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

//! [`MetricsServiceImpl`]: the gRPC `MetricsService` and the in-process
//! [`plexspaces_actor::MetricsServiceAccess`] / [`plexspaces_actor::MetricScopeAdmission`]
//! facets, all backed by one shared Prometheus handle.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use metrics_exporter_prometheus::PrometheusHandle;
use plexspaces_actor::{AuthenticatedNodeCall, BoundedScopes, NodeCallKind, ScopeLabels};
use plexspaces_proto::metrics::v1::metric::Value as MetricValue;
use plexspaces_proto::metrics::v1::metrics_service_server::MetricsService;
use plexspaces_proto::metrics::v1::*;
use tonic::{Request, Response, Status};

use super::definitions::unified_metric_definitions;
use super::exposition::{metric_name_matches, parse_prometheus_text, MetricsVisibility};
use super::red::{
    prost_duration_secs, record_actor_activation_red, record_channel_metrics_red,
    record_message_routing_red,
};
use super::user_series::{user_metric, UserSeries};

/// Metrics Service implementation backed by a shared Prometheus handle.
#[derive(Clone)]
pub struct MetricsServiceImpl {
    pub(super) prometheus_handle: PrometheusHandle,
    /// False when the application owns the recorder; the handle then renders nothing.
    recorder_installed: bool,
    /// Series created through `RecordMetric`, capped globally and per tenant.
    user_series: Arc<Mutex<UserSeries>>,
    /// `(tenant_id, namespace)` label values of the typed `Record*` RPCs: the namespace is
    /// request input, so a scope beyond the caps is counted under the shared `other` scope.
    pub(super) scopes: Arc<BoundedScopes<ScopeLabels>>,
}

impl MetricsServiceImpl {
    /// A service exposing `prometheus_handle`'s registry and recording user series into it.
    pub fn new(prometheus_handle: PrometheusHandle) -> Self {
        Self {
            prometheus_handle,
            recorder_installed: true,
            user_series: Arc::new(Mutex::new(UserSeries::default())),
            scopes: Arc::new(BoundedScopes::new(ScopeLabels::new)),
        }
    }

    /// A service for a node whose application owns the recorder: it renders nothing, and the
    /// exposition endpoints say that no built-in recorder is installed.
    pub fn without_recorder() -> Self {
        let detached = metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle();
        Self {
            recorder_installed: false,
            ..Self::new(detached)
        }
    }

    /// Bounded label values of the request's scope. The request only selects among admitted
    /// scopes; anything else is counted under the shared `other` scope and admits nothing.
    ///
    /// # Errors
    /// See [`tenant_of`].
    pub(super) fn scope_of<T>(
        &self,
        request: &Request<T>,
        namespace: &str,
    ) -> Result<Arc<ScopeLabels>, Status> {
        let namespace = if namespace.is_empty() {
            "default"
        } else {
            namespace
        };
        Ok(self.scopes.get(&tenant_of(request)?, namespace))
    }
}

impl plexspaces_actor::MetricScopeAdmission for MetricsServiceImpl {
    /// Gives `namespace` in `tenant_id` its own label values. Only trusted code may call this
    /// (a scope the node itself established, such as a registered actor or a started
    /// application): the slots are never evicted, so admitting request input would let a caller
    /// use them all up.
    fn admit_scope(&self, tenant_id: &str, namespace: &str) {
        self.scopes.admit(tenant_id, namespace);
    }
}

impl plexspaces_actor::Service for MetricsServiceImpl {
    fn service_name(&self) -> String {
        use plexspaces_common::ServiceNameExt;
        plexspaces_actor::ServiceName::ServiceNameMetricsService
            .as_str()
            .to_string()
    }
}

/// The tenant of a request, read from the request context the authentication layer vouches
/// for ([`plexspaces_actor::AuthLayerApplied`]); [`plexspaces_common::NO_AUTH_TENANT_ID`] on a
/// node without authentication when none is named.
///
/// # Errors
/// `Unauthenticated` without the layer's marker or, under authentication, without a tenant.
fn tenant_of<T>(request: &Request<T>) -> Result<String, Status> {
    let marker = plexspaces_actor::AuthLayerApplied::of(request.extensions()).ok_or_else(|| {
        Status::unauthenticated("the request did not pass the authentication layer")
    })?;
    let caller = plexspaces_actor::request_context_from_grpc_metadata(
        request.metadata(),
        &HashMap::new(),
        marker.auth_enabled(),
    )
    .map_err(|e| {
        plexspaces_actor::request_context_status(
            &e,
            plexspaces_actor::FallbackStatus::Unauthenticated,
            "",
        )
    })?;
    Ok(caller.tenant_id)
}

/// The series a `GetMetrics` caller may read.
///
/// Everything only for a peer node acting for itself, proved by the auth layer's
/// [`AuthenticatedNodeCall`] extension. Any other request sees only its tenant's series,
/// narrowed to the namespaces its grant lists ([`MetricsVisibility::of_caller`]). A delegated call
/// that forwards a tenant's query carries the wildcard grant, so it receives the whole tenant and
/// the forwarding dashboard filters the rows for its own caller.
///
/// Decision: whether the layer authenticates comes from the request's own
/// [`plexspaces_actor::AuthLayerApplied`] marker, so this service needs no constructor flag and
/// the answer is what the layer actually did. A request that skipped the layer carries no marker
/// and is `Unauthenticated` (fail closed). When the layer did not authenticate (a node without
/// authentication) the caller sees every series, like `/metrics` and the dashboard on such a
/// node ([`MetricsVisibility::of_caller`]). Rejected alternatives: an `auth_enabled`
/// constructor parameter (a second copy of the node's switch that could be wired wrongly), and
/// showing an unauthenticated caller only the no-auth tenant's series.
///
/// # Errors
/// `Unauthenticated` without the marker or a tenant under authentication; `PermissionDenied` for
/// a namespace header the token does not reach.
fn visibility_of_call<T>(request: &Request<T>) -> Result<MetricsVisibility, Status> {
    let internal_node_call = request
        .extensions()
        .get::<AuthenticatedNodeCall>()
        .is_some_and(|call| call.kind() == NodeCallKind::Internal);
    if internal_node_call {
        return Ok(MetricsVisibility::All);
    }
    let marker = plexspaces_actor::AuthLayerApplied::of(request.extensions()).ok_or_else(|| {
        Status::unauthenticated("the request did not pass the authentication layer")
    })?;
    let caller = plexspaces_actor::request_context_from_grpc_metadata(
        request.metadata(),
        &HashMap::new(),
        marker.auth_enabled(),
    )
    .map_err(|e| {
        plexspaces_actor::request_context_status(
            &e,
            plexspaces_actor::FallbackStatus::Unauthenticated,
            "",
        )
    })?;
    Ok(MetricsVisibility::of_caller(&caller))
}

#[async_trait::async_trait]
impl plexspaces_actor::MetricsServiceAccess for MetricsServiceImpl {
    async fn export_prometheus_text(&self) -> String {
        self.prometheus_handle.render()
    }

    fn has_builtin_recorder(&self) -> bool {
        self.recorder_installed
    }
}

/// What the exposition endpoints answer when the application owns the metrics recorder.
pub const NO_BUILTIN_RECORDER: &str = "no built-in metrics recorder is installed";

/// Largest counter increment one call may carry: 2^53, the largest integer an `f64` holds
/// exactly. A larger one (or `u64::MAX` from a saturating cast of `1e300`) would push the
/// series to a value no later increment can move.
const MAX_COUNTER_INCREMENT: f64 = 9_007_199_254_740_992.0;

/// Refuses values that would corrupt a user series: a counter increment that is NaN, negative
/// or above [`MAX_COUNTER_INCREMENT`] (the `as u64` cast would silently turn them into 0 or
/// `u64::MAX`), and a gauge that is not finite (Prometheus would export `NaN`/`Inf` and break
/// every rate or sum over the series).
fn check_metric_value(value: &Option<MetricValue>) -> Result<(), Status> {
    match value {
        Some(MetricValue::CounterValue(v)) if !(0.0..=MAX_COUNTER_INCREMENT).contains(v) => Err(
            Status::invalid_argument("counter value must be between 0 and 2^53 (not NaN)"),
        ),
        Some(MetricValue::GaugeValue(v)) if !v.is_finite() => {
            Err(Status::invalid_argument("gauge value must be finite"))
        }
        _ => Ok(()),
    }
}

#[tonic::async_trait]
impl MetricsService for MetricsServiceImpl {
    async fn export_prometheus(
        &self,
        _request: Request<ExportPrometheusRequest>,
    ) -> Result<Response<ExportPrometheusResponse>, Status> {
        if !self.recorder_installed {
            return Err(Status::failed_precondition(NO_BUILTIN_RECORDER));
        }
        let content = self.prometheus_handle.render();
        Ok(Response::new(ExportPrometheusResponse {
            request_id: ulid::Ulid::new().to_string(),
            content,
        }))
    }

    async fn get_metrics(
        &self,
        request: Request<GetMetricsRequest>,
    ) -> Result<Response<GetMetricsResponse>, Status> {
        let visibility = visibility_of_call(&request)?;
        let req = request.into_inner();
        // A namespace the caller asks for must be one it may see: denied, not an empty answer.
        visibility.authorize_filter(&req.label_filter)?;
        let text = self.prometheus_handle.render();
        let metrics = visibility.filter_metrics(parse_prometheus_text(
            &text,
            &req.name_pattern,
            &visibility.restrict(req.label_filter),
        ));
        Ok(Response::new(GetMetricsResponse {
            request_id: req.request_id.clone(),
            metrics,
        }))
    }

    async fn list_metric_definitions(
        &self,
        request: Request<ListMetricDefinitionsRequest>,
    ) -> Result<Response<ListMetricDefinitionsResponse>, Status> {
        let inner = request.into_inner();
        let request_id = inner.request_id.clone();
        let pat = inner.name_pattern;
        let definitions: Vec<MetricDefinition> = unified_metric_definitions()
            .into_iter()
            .filter(|d| metric_name_matches(&pat, &d.name))
            .collect();
        Ok(Response::new(ListMetricDefinitionsResponse {
            request_id,
            definitions,
        }))
    }

    // Namespace exemption: a user series is scoped to the caller's TENANT only. The `namespace`
    // label is reserved (`RESERVED_LABEL_KEYS`), so the request names no namespace of its own and
    // there is nothing to authorize.
    //
    // Decision: the policy table gives `RecordMetric` to any member, and the series is
    // tenant-wide: a caller with a restricted grant can create or overwrite a series that every
    // namespace of the tenant reads (`MetricsVisibility::Namespaces` shows user series to all of
    // the tenant's callers because they carry no namespace label). Rejected alternative: a
    // namespace label on user series (it would change the series key and the per-tenant caps, and
    // `RecordMetric` has no namespace field to authorize).
    async fn record_metric(
        &self,
        request: Request<RecordMetricRequest>,
    ) -> Result<Response<plexspaces_proto::common::v1::Empty>, Status> {
        let tenant_id = tenant_of(&request)?;
        let req = request.into_inner();
        let Some(m) = req.metric else {
            return Err(Status::invalid_argument("metric required"));
        };
        if m.name.is_empty() {
            return Err(Status::invalid_argument("metric.name required"));
        }
        let (name, labels, series_key) = user_metric(&tenant_id, &m.name, &m.labels)?;
        check_metric_value(&m.value)?;
        let kind = match m.value {
            Some(MetricValue::CounterValue(_)) => Some("counter"),
            Some(MetricValue::GaugeValue(_)) => Some("gauge"),
            _ => None,
        };
        if let Some(kind) = kind {
            self.user_series
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .admit(&tenant_id, kind, &name, &series_key)?;
        }
        match m.value {
            Some(MetricValue::CounterValue(v)) => {
                // check_metric_value guarantees 0 <= v <= MAX_COUNTER_INCREMENT, so the cast is exact.
                metrics::counter!(name.clone(), labels.clone()).increment(v as u64);
            }
            Some(MetricValue::GaugeValue(v)) => {
                metrics::gauge!(name, labels).set(v);
            }
            Some(MetricValue::HistogramValue(_)) => {
                return Err(Status::unimplemented(
                    "histogram recording via RecordMetric is not supported",
                ));
            }
            Some(MetricValue::SummaryValue(_)) => {
                return Err(Status::unimplemented(
                    "summary recording via RecordMetric is not supported",
                ));
            }
            None => return Err(Status::invalid_argument("metric.value required")),
        }
        Ok(Response::new(plexspaces_proto::common::v1::Empty {}))
    }

    // system-scope: the three typed `Record*` RPCs below are `SystemOnly` in the policy table
    // (the node records these framework series in process), so their body `namespace` is never
    // a tenant's input and is not authorized here; `scope_of` only maps it onto bounded labels.
    async fn record_message_routing(
        &self,
        request: Request<RecordMessageRoutingRequest>,
    ) -> Result<Response<plexspaces_proto::common::v1::Empty>, Status> {
        let scope = self.scope_of(&request, &request.get_ref().namespace)?;
        let r = request.into_inner();
        record_message_routing_red(
            &scope,
            r.success,
            prost_duration_secs(&r.duration),
            r.error_type.as_str(),
        );
        Ok(Response::new(plexspaces_proto::common::v1::Empty {}))
    }

    async fn record_actor_activation(
        &self,
        request: Request<RecordActorActivationRequest>,
    ) -> Result<Response<plexspaces_proto::common::v1::Empty>, Status> {
        let scope = self.scope_of(&request, &request.get_ref().namespace)?;
        let r = request.into_inner();
        record_actor_activation_red(
            &scope,
            r.activation_type.as_str(),
            r.success,
            prost_duration_secs(&r.duration),
        );
        Ok(Response::new(plexspaces_proto::common::v1::Empty {}))
    }

    async fn record_channel_metrics(
        &self,
        request: Request<RecordChannelMetricsRequest>,
    ) -> Result<Response<plexspaces_proto::common::v1::Empty>, Status> {
        let scope = self.scope_of(&request, &request.get_ref().namespace)?;
        let r = request.into_inner();
        record_channel_metrics_red(
            &scope,
            r.operation.as_str(),
            r.backend.as_str(),
            r.success,
            prost_duration_secs(&r.duration),
        );
        Ok(Response::new(plexspaces_proto::common::v1::Empty {}))
    }
}
