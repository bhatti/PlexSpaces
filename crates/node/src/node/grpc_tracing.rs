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

//! OpenTelemetry server spans for node gRPC calls (`runtime.grpc.tracing`).
//!
//! One trace across the cluster: each call gets a server span that continues the caller's W3C
//! `traceparent`, and the node's own peer calls carry the current context on
//! (`NodeTokenInterceptor`), so Jaeger/Tempo show a request through every node it touched.
//!
//! ## Design decisions
//! - **Native OTel spans, not the `tracing` subscriber.** The node may be embedded in an
//!   application that owns the process-wide subscriber, so the exporter must not depend on
//!   installing a layer into it. The cost: `tracing` log spans do not nest under the RPC span.
//! - **The span starts inside the authentication layer and ends with the call.** An
//!   unauthenticated caller must not pick the trace id or the sampling decision of the node (it
//!   would fill the operator's trace backend), so only authenticated calls are traced and only
//!   they continue a caller's `traceparent`; rejected and public calls are in the metrics only.
//!   The call lifecycle of `grpc_metrics_layer` (outside auth) creates a [`TraceSlot`], this
//!   module's layer fills it, and the lifecycle ends it at the trailers or the drop, so streams
//!   and cancelled calls get the right duration and one body wrapper serves both.
//! - **Parent-based sampling.** A call whose caller sampled the trace always continues it;
//!   otherwise `sampling_rate` of calls start a trace. Unsampled calls cost one span-context
//!   check.
//! - **Span names and attributes are bounded**: the service and method labels are the ones of
//!   the policy table (anything else is `unknown`), never the client's path.
//! - **The OTLP batch processor runs on the Tokio runtime** that built it. The provider's
//!   shutdown blocks until that task has flushed, so [`GrpcTracer::shutdown`] runs it on the
//!   blocking pool at the end of `start`; relying on `Drop` would block a runtime thread and, on a
//!   current-thread runtime, deadlock.

use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use crate::grpc_auth::AccessPolicies;
use opentelemetry::propagation::{Extractor, TextMapPropagator};
use opentelemetry::trace::{FutureExt, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{global, Context, KeyValue};
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::runtime::Tokio;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::{Sampler, SdkTracer, SdkTracerProvider};
use opentelemetry_sdk::Resource;
use plexspaces_proto::node::v1::GrpcTracingConfig;

use super::NodeError;

/// `service.name` when the config leaves it empty.
const DEFAULT_SERVICE_NAME: &str = "plexspaces-node";

/// gRPC codes whose server span is an error (OpenTelemetry RPC semantic conventions): the
/// others are the caller's doing and leave the span unset.
const SERVER_ERROR_CODES: [i64; 6] = [2, 4, 12, 13, 14, 15];

/// Creates the server span of each call.
pub(super) struct GrpcTracer {
    tracer: SdkTracer,
    propagator: TraceContextPropagator,
    provider: SdkTracerProvider,
}

impl GrpcTracer {
    /// Starts the OTLP exporter of `config` and installs the W3C propagator that the peer-call
    /// interceptor injects with.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when the exporter cannot be built (a malformed endpoint).
    pub(super) fn start(config: &GrpcTracingConfig) -> Result<Self, NodeError> {
        let exporter = SpanExporter::builder()
            .with_tonic()
            .with_endpoint(config.otlp_endpoint.clone())
            .build()
            .map_err(|e| NodeError::ConfigError(format!("runtime.grpc.tracing: {e}")))?;
        let service_name = match config.service_name.as_str() {
            "" => DEFAULT_SERVICE_NAME,
            name => name,
        };
        let provider = SdkTracerProvider::builder()
            .with_span_processor(BatchSpanProcessor::builder(exporter, Tokio).build())
            .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                config.sampling_rate,
            ))))
            .with_resource(
                Resource::builder()
                    .with_service_name(service_name.to_string())
                    .build(),
            )
            .build();
        // The OTel API has one process-wide propagator by design; the peer-call interceptor of
        // the actor crate reads it.
        global::set_text_map_propagator(TraceContextPropagator::new());
        Ok(Self::over(provider))
    }

    #[cfg(test)]
    pub(super) fn for_tests(provider: SdkTracerProvider) -> Self {
        Self::over(provider)
    }

    fn over(provider: SdkTracerProvider) -> Self {
        use opentelemetry::trace::TracerProvider;
        Self {
            tracer: provider.tracer("plexspaces-node"),
            propagator: TraceContextPropagator::new(),
            provider,
        }
    }

    /// Flushes the queued spans and stops the exporter; call it once the node stopped serving.
    pub(super) async fn shutdown(&self) {
        let provider = self.provider.clone();
        match tokio::task::spawn_blocking(move || provider.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("trace exporter shutdown failed: {error}"),
            Err(error) => tracing::warn!("trace exporter shutdown task failed: {error}"),
        }
    }

    /// Starts the server span of a call, a child of the caller's `traceparent` when it sent one.
    pub(super) fn begin(&self, headers: &HeaderMap, service: &str, method: &str) -> ServerSpan {
        let parent = self.propagator.extract(&HeaderExtractor(headers));
        let span = self
            .tracer
            .span_builder(format!("{service}/{method}"))
            .with_kind(SpanKind::Server)
            .with_attributes([
                KeyValue::new("rpc.system", "grpc"),
                KeyValue::new("rpc.service", service.to_string()),
                KeyValue::new("rpc.method", method.to_string()),
            ])
            .start_with_context(&self.tracer, &parent);
        ServerSpan {
            cx: parent.with_span(span),
        }
    }
}

/// The span of one call.
pub(super) struct ServerSpan {
    cx: Context,
}

impl ServerSpan {
    /// The context handlers run in, so peer calls made for this request continue the trace.
    pub(super) fn context(&self) -> Context {
        self.cx.clone()
    }

    /// Ends the span with the numeric `grpc-status` of the call; `None` (the response carried no
    /// status) leaves the span's status unset.
    pub(super) fn finish(&self, grpc_code: Option<&str>) {
        let span = self.cx.span();
        if let Some(code) = grpc_code.and_then(|code| code.parse::<i64>().ok()) {
            span.set_attribute(KeyValue::new("rpc.grpc.status_code", code));
            if SERVER_ERROR_CODES.contains(&code) {
                span.set_status(Status::error(format!("grpc-status {code}")));
            }
        }
        span.end();
    }
}

/// The span of one call, handed from the tracing layer to the lifecycle that ends it. The
/// labels are the bounded ones of the policy table.
pub(super) struct TraceSlot {
    service: String,
    method: String,
    span: Mutex<Option<ServerSpan>>,
}

impl TraceSlot {
    pub(super) fn new(service: &str, method: &str) -> Self {
        Self {
            service: service.to_string(),
            method: method.to_string(),
            span: Mutex::default(),
        }
    }

    /// Ends the span if the tracing layer started one (a call refused before it never did).
    pub(super) fn finish(&self, grpc_code: Option<&str>) {
        let span = self
            .span
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(span) = span {
            span.finish(grpc_code);
        }
    }
}

/// Wraps every route of `routes` so authenticated calls get a server span. Apply it BEFORE the
/// authentication layer so it runs after it.
pub(super) fn trace_authenticated_calls(
    routes: Router,
    tracer: Arc<GrpcTracer>,
    policies: AccessPolicies,
) -> Router {
    routes.layer(from_fn_with_state((tracer, policies), trace))
}

async fn trace(
    State((tracer, policies)): State<(Arc<GrpcTracer>, AccessPolicies)>,
    request: Request,
    next: Next,
) -> Response {
    let slot = request.extensions().get::<Arc<TraceSlot>>().cloned();
    // A public call has no caller to trust a `traceparent` from.
    let Some(slot) = slot.filter(|_| !policies.is_public(request.uri().path())) else {
        return next.run(request).await;
    };
    let span = tracer.begin(request.headers(), &slot.service, &slot.method);
    let cx = span.context();
    *slot
        .span
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(span);
    // The handler runs in the span's context so the peer calls it makes continue the trace.
    next.run(request).with_context(cx).await
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|name| name.as_str()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::SpanId;
    use opentelemetry_sdk::trace::InMemorySpanExporter;

    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const CALLER_SPAN_ID: &str = "00f067aa0ba902b7";

    fn tracer(rate: f64) -> (GrpcTracer, InMemorySpanExporter) {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                rate,
            ))))
            .build();
        (GrpcTracer::over(provider), exporter)
    }

    fn headers(sampled: bool) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let flags = if sampled { "01" } else { "00" };
        let traceparent = format!("00-{TRACE_ID}-{CALLER_SPAN_ID}-{flags}");
        headers.insert("traceparent", traceparent.parse().unwrap());
        headers
    }

    #[tokio::test]
    async fn the_exporter_is_built_from_the_endpoint_of_the_config() {
        let config = |endpoint: &str| GrpcTracingConfig {
            otlp_endpoint: endpoint.to_string(),
            service_name: String::new(),
            sampling_rate: 0.1,
        };
        let tracer = GrpcTracer::start(&config("http://127.0.0.1:4317")).expect("valid endpoint");
        tracer.shutdown().await;
        let error = GrpcTracer::start(&config("not a url"))
            .err()
            .expect("malformed endpoint");
        assert!(matches!(error, NodeError::ConfigError(message) if message.contains("tracing")));
    }

    #[test]
    fn a_call_continues_the_trace_of_its_caller() {
        let (tracer, exporter) = tracer(0.0);
        tracer
            .begin(&headers(true), "ActorService", "SpawnActor")
            .finish(Some("0"));
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(span.span_context.trace_id().to_string(), TRACE_ID);
        assert_eq!(
            span.parent_span_id,
            SpanId::from_hex(CALLER_SPAN_ID).unwrap()
        );
        assert_eq!(span.name, "ActorService/SpawnActor");
        assert_eq!(span.span_kind, SpanKind::Server);
        assert_eq!(span.status, Status::Unset);
    }

    #[test]
    fn a_call_without_a_trace_starts_one_at_the_sampling_rate() {
        let (always, exported) = tracer(1.0);
        always.begin(&HeaderMap::new(), "S", "M").finish(Some("0"));
        assert_eq!(exported.get_finished_spans().unwrap().len(), 1);
        let (never, exported) = tracer(0.0);
        never.begin(&HeaderMap::new(), "S", "M").finish(Some("0"));
        assert!(exported.get_finished_spans().unwrap().is_empty());
    }

    #[test]
    fn a_caller_that_did_not_sample_the_trace_is_not_traced() {
        let (tracer, exported) = tracer(1.0);
        tracer.begin(&headers(false), "S", "M").finish(Some("0"));
        assert!(exported.get_finished_spans().unwrap().is_empty());
    }

    #[test]
    fn only_server_side_failures_mark_the_span_as_an_error() {
        let (tracer, exporter) = tracer(1.0);
        for code in ["5", "13"] {
            tracer.begin(&HeaderMap::new(), "S", "M").finish(Some(code));
        }
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(
            spans[0].status,
            Status::Unset,
            "NOT_FOUND is the caller's doing"
        );
        assert!(
            matches!(spans[1].status, Status::Error { .. }),
            "INTERNAL is the server's"
        );
    }

    #[test]
    fn handlers_run_in_the_context_of_the_span() {
        let (tracer, _exporter) = tracer(1.0);
        let span = tracer.begin(&headers(true), "S", "M");
        let cx = span.context();
        assert_eq!(cx.span().span_context().trace_id().to_string(), TRACE_ID);
        span.finish(Some("0"));
    }
}
