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

//! Unit tests for `ExecutionTraceFacet`, its exporters' integration and its factory.
//!
//! Calls run through a real `FacetContainer` so before/after correlation is exercised the
//! way the actor runtime drives it.

use super::*;
use crate::test_kv::MemKv;
use plexspaces_facet::FacetContainer;
use serde_json::json;
use std::sync::{Arc, Mutex};

// ── Spy exporter ──────────────────────────────────────────────────────────

struct SpyExporter {
    exports: Arc<Mutex<Vec<ExecutionTrace>>>,
}

impl SpyExporter {
    fn new() -> (Arc<Mutex<Vec<ExecutionTrace>>>, Arc<Self>) {
        let exports = Arc::new(Mutex::new(Vec::new()));
        let spy = Arc::new(Self {
            exports: exports.clone(),
        });
        (exports, spy)
    }
}

#[async_trait]
impl TraceExporter for SpyExporter {
    async fn export(
        &self,
        _ctx: &RequestContext,
        trace: &ExecutionTrace,
    ) -> Result<(), FacetError> {
        self.exports.lock().unwrap().push(trace.clone());
        Ok(())
    }
}

/// Attaches an `ExecutionTraceFacet` with `config` to a container, the way a node does.
async fn attached(config: Value) -> (FacetContainer, Arc<Mutex<Vec<ExecutionTrace>>>) {
    let (exports, spy) = SpyExporter::new();
    let facet =
        ExecutionTraceFacet::with_exporter(config, EXECUTION_TRACE_FACET_DEFAULT_PRIORITY, spy);
    let mut container = FacetContainer::new();
    container
        .attach_with_tenant_context(
            Box::new(facet),
            "a1",
            Some("tenant-a".to_string()),
            Some("ns-a".to_string()),
        )
        .await
        .unwrap();
    (container, exports)
}

async fn with_facet<R>(
    container: &FacetContainer,
    read: impl FnOnce(&ExecutionTraceFacet) -> R,
) -> R {
    let facet = container.get_facet("execution_trace").unwrap();
    let guard = facet.read().await;
    read(
        guard
            .as_any()
            .downcast_ref::<ExecutionTraceFacet>()
            .unwrap(),
    )
}

async fn steps(container: &FacetContainer) -> Vec<TraceStep> {
    with_facet(container, ExecutionTraceFacet::current_steps).await
}

/// One successful call through the container's before and after interceptors.
async fn call(
    container: &FacetContainer,
    method: &str,
    input: &[u8],
    output: &[u8],
    headers: &HashMap<String, String>,
) {
    container
        .intercept_before(method, input, headers)
        .await
        .unwrap();
    container
        .intercept_after(method, input, output, headers)
        .await
        .unwrap();
}

fn labelled(label: &str) -> HashMap<String, String> {
    HashMap::from([("x-trace-label".to_string(), label.to_string())])
}

async fn terminate(container: &mut FacetContainer, reason: &ExitReason) {
    assert!(container
        .call_on_terminate_start("a1", reason)
        .await
        .is_empty());
}

// ── Construction ─────────────────────────────────────────────────────────

#[tokio::test]
async fn test_priority_and_type() {
    let (container, _) = attached(json!({})).await;
    let priority = with_facet(&container, |facet| facet.get_priority()).await;
    assert_eq!(priority, EXECUTION_TRACE_FACET_DEFAULT_PRIORITY);
    assert!(container.get_facet("execution_trace").is_some());
}

#[test]
fn test_config_defaults_are_safe() {
    let cfg = Config::from_value(&json!({}));
    assert!(
        !cfg.include_payloads,
        "payloads may hold secrets, so they are opt-in"
    );
    assert_eq!(cfg.max_payload_bytes, 4096);
    assert_eq!(cfg.max_steps, 1000);
    assert_eq!(cfg.max_retained_traces, 10);
}

// ── on_attach / on_detach ─────────────────────────────────────────────────

#[tokio::test]
async fn test_on_attach_sets_trace_id() {
    let (container, _) = attached(json!({})).await;
    with_facet(&container, |facet| {
        let inner = facet.inner();
        assert_eq!(inner.actor_id.as_deref(), Some("a1"));
        assert!(inner.trace_id.is_some());
        assert!(inner.trace_started_at_ms > 0);
    })
    .await;
}

#[tokio::test]
async fn test_detach_clears_actor_and_pending() {
    let (mut container, _) = attached(json!({})).await;
    container
        .intercept_before("m", b"", &HashMap::new())
        .await
        .unwrap();
    // The container drops the facet on detach, so the test keeps its own handle.
    let handle = container.get_facet("execution_trace").unwrap();
    let state = || {
        let guard = handle.try_read().expect("no writer");
        let facet = guard
            .as_any()
            .downcast_ref::<ExecutionTraceFacet>()
            .unwrap();
        let inner = facet.inner.lock().unwrap();
        (
            inner.actor_id.is_some(),
            inner.trace_id.is_some(),
            inner.pending.is_some(),
        )
    };
    assert_eq!(state(), (true, true, true), "the call left state to clear");

    container.detach("execution_trace", "a1").await.unwrap();

    assert_eq!(state(), (false, false, false));
}

#[tokio::test]
async fn test_poisoned_mutex_does_not_panic() {
    let (container, _) = attached(json!({})).await;
    with_facet(&container, |facet| {
        std::thread::scope(|scope| {
            let _ = scope
                .spawn(|| {
                    let _guard = facet.inner.lock().unwrap();
                    panic!("poison the trace state");
                })
                .join();
        });
        assert!(facet.current_steps().is_empty());
    })
    .await;
}

// ── Step recording through the interceptor chain ──────────────────────────

#[tokio::test]
async fn test_call_records_step_with_input_output_and_timing() {
    let (container, _) = attached(json!({ "include_payloads": true })).await;

    call(&container, "handle_request", b"in", b"out", &HashMap::new()).await;

    let steps = steps(&container).await;
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].method, "handle_request");
    assert_eq!(steps[0].label, "handle_request");
    assert_eq!(steps[0].input, b"in");
    assert_eq!(steps[0].output, b"out");
    assert!(steps[0].success);
    assert!(steps[0].completed_at_ms >= steps[0].started_at_ms);
}

#[tokio::test]
async fn test_before_and_after_correlate_without_correlation_header() {
    // The runtime passes message headers, which normally carry no correlation id.
    let (container, _) = attached(json!({ "include_payloads": true })).await;

    call(&container, "m", b"request", b"", &labelled("observe")).await;

    let steps = steps(&container).await;
    assert_eq!(
        steps[0].label, "observe",
        "label comes from the before_method capture"
    );
    assert_eq!(
        steps[0].input, b"request",
        "input comes from the before_method capture"
    );
    assert_eq!(
        with_facet(&container, |facet| facet.inner().pending.is_none()).await,
        true,
        "completing a call must free the pending slot"
    );
}

#[tokio::test]
async fn test_x_trace_headers_become_step_metadata() {
    let (container, _) = attached(json!({})).await;
    let mut headers = labelled("plan");
    headers.insert("x-trace-model".to_string(), "m1".to_string());
    headers.insert("other".to_string(), "ignored".to_string());

    call(&container, "m", b"", b"", &headers).await;

    let metadata = &steps(&container).await[0].metadata;
    assert_eq!(
        metadata.get("x-trace-model").map(String::as_str),
        Some("m1")
    );
    assert!(!metadata.contains_key("other"));
}

#[tokio::test]
async fn test_step_metadata_is_bounded_in_count_and_size() {
    let (container, _) = attached(json!({})).await;
    let mut headers = HashMap::new();
    for i in 0..MAX_METADATA_ENTRIES * 2 {
        headers.insert(
            format!("x-trace-k{i:03}"),
            "v".repeat(MAX_METADATA_BYTES * 4),
        );
    }

    call(&container, "m", b"", b"", &headers).await;

    let metadata = &steps(&container).await[0].metadata;
    assert_eq!(metadata.len(), MAX_METADATA_ENTRIES);
    assert!(metadata.values().all(|v| v.len() == MAX_METADATA_BYTES));
    let mut kept: Vec<_> = metadata.keys().cloned().collect();
    kept.sort();
    let expected: Vec<_> = (0..MAX_METADATA_ENTRIES)
        .map(|i| format!("x-trace-k{i:03}"))
        .collect();
    assert_eq!(
        kept, expected,
        "the kept entries do not depend on hash order"
    );
}

#[tokio::test]
async fn test_oversized_label_and_key_are_cut_on_a_char_boundary() {
    let (container, _) = attached(json!({})).await;
    // 3-byte chars: the cut at MAX bytes would fall inside one without the boundary rule.
    let long = "€".repeat(MAX_METADATA_BYTES);
    let mut headers = labelled(&long);
    headers.insert(format!("x-trace-{long}"), long.clone());

    call(&container, "m", b"", b"", &headers).await;

    let step = &steps(&container).await[0];
    assert!(step.label.len() <= MAX_METADATA_BYTES && long.starts_with(&step.label));
    // The label header is an `x-trace-*` entry too; pick the long custom key.
    let (key, value) = step
        .metadata
        .iter()
        .find(|(key, _)| key.starts_with("x-trace-€"))
        .expect("the custom entry");
    assert!(key.len() <= MAX_METADATA_BYTES && format!("x-trace-{long}").starts_with(key));
    assert!(value.len() <= MAX_METADATA_BYTES && long.starts_with(value));
}

#[tokio::test]
async fn test_sequential_calls_each_keep_their_own_label() {
    let (container, _) = attached(json!({})).await;

    for label in ["first", "second", "third"] {
        call(&container, "m", b"", b"", &labelled(label)).await;
    }

    let labels: Vec<String> = steps(&container)
        .await
        .into_iter()
        .map(|s| s.label)
        .collect();
    assert_eq!(labels, ["first", "second", "third"]);
}

#[tokio::test]
async fn test_abandoned_call_does_not_leak_or_mislabel_next_call() {
    let (container, _) = attached(json!({})).await;
    // A handler error: the runtime never reports it to after_method.
    container
        .intercept_before("risky", b"", &labelled("abandoned"))
        .await
        .unwrap();

    call(&container, "m", b"", b"", &labelled("next")).await;

    let steps = steps(&container).await;
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].label, "next");
    assert!(with_facet(&container, |facet| facet.inner().pending.is_none()).await);
}

#[tokio::test]
async fn test_after_for_other_method_ignores_stale_pending() {
    let (container, _) = attached(json!({})).await;
    container
        .intercept_before("stale", b"", &labelled("stale-label"))
        .await
        .unwrap();

    container
        .intercept_after("other", b"", b"", &HashMap::new())
        .await
        .unwrap();

    let steps = steps(&container).await;
    assert_eq!(steps[0].method, "other");
    assert_eq!(
        steps[0].label, "other",
        "must not inherit the stale call's label"
    );
}

#[tokio::test]
async fn test_on_error_records_failed_step_with_pending_context() {
    let (container, _) = attached(json!({ "include_payloads": true })).await;
    container
        .intercept_before("risky_method", b"input", &labelled("risky"))
        .await
        .unwrap();

    let facet = container.get_facet("execution_trace").unwrap();
    facet
        .read()
        .await
        .on_error("risky_method", "something exploded")
        .await
        .unwrap();

    let steps = steps(&container).await;
    assert_eq!(steps.len(), 1);
    assert!(!steps[0].success);
    assert_eq!(steps[0].error, "something exploded");
    assert_eq!(steps[0].label, "risky");
    assert_eq!(steps[0].input, b"input");
}

#[tokio::test]
async fn test_on_error_without_matching_pending_uses_method_name() {
    let (container, _) = attached(json!({})).await;
    container
        .intercept_before("a", b"", &labelled("a-label"))
        .await
        .unwrap();

    let facet = container.get_facet("execution_trace").unwrap();
    facet.read().await.on_error("b", "boom").await.unwrap();

    let steps = steps(&container).await;
    assert_eq!(steps[0].label, "b");
}

// ── Payload handling ──────────────────────────────────────────────────────

#[tokio::test]
async fn test_payloads_are_omitted_by_default() {
    let (container, _) = attached(json!({})).await;

    call(
        &container,
        "m",
        b"secret-payload",
        b"secret-response",
        &HashMap::new(),
    )
    .await;

    let steps = steps(&container).await;
    assert!(steps[0].input.is_empty());
    assert!(steps[0].output.is_empty());
}

#[tokio::test]
async fn test_payloads_are_capped_per_step() {
    let (container, _) =
        attached(json!({ "include_payloads": true, "max_payload_bytes": 4 })).await;

    call(
        &container,
        "m",
        b"0123456789",
        b"abcdefghij",
        &HashMap::new(),
    )
    .await;

    let steps = steps(&container).await;
    assert_eq!(steps[0].input, b"0123");
    assert_eq!(steps[0].output, b"abcd");
}

// ── Max steps cap ─────────────────────────────────────────────────────────

#[tokio::test]
async fn test_max_steps_cap() {
    let (container, _) = attached(json!({ "max_steps": 3 })).await;

    for _ in 0..10 {
        call(&container, "m", b"", b"", &HashMap::new()).await;
    }

    assert_eq!(
        steps(&container).await.len(),
        3,
        "must not exceed max_steps"
    );
}

// ── on_terminate_start / export ───────────────────────────────────────────

#[tokio::test]
async fn test_terminate_normal_exports_completed() {
    let (mut container, exports) = attached(json!({})).await;
    call(&container, "m", b"", b"ok", &HashMap::new()).await;

    terminate(&mut container, &ExitReason::Normal).await;

    let exports = exports.lock().unwrap();
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].outcome, "completed");
    assert_eq!(exports[0].steps.len(), 1);
    assert_eq!(exports[0].actor_id, "a1");
}

#[tokio::test]
async fn test_terminate_drops_pending_call() {
    let (mut container, _) = attached(json!({})).await;
    container
        .intercept_before("m", b"", &HashMap::new())
        .await
        .unwrap();

    terminate(&mut container, &ExitReason::Normal).await;

    assert!(with_facet(&container, |facet| facet.inner().pending.is_none()).await);
}

#[tokio::test]
async fn test_terminate_error_exports_error_outcome() {
    let (mut container, exports) = attached(json!({})).await;

    terminate(&mut container, &ExitReason::Error("database down".into())).await;

    let exports = exports.lock().unwrap();
    assert_eq!(exports[0].outcome, "error");
    assert_eq!(exports[0].outcome_detail, "database down");
}

#[tokio::test]
async fn test_terminate_killed_exports_killed_outcome() {
    let (mut container, exports) = attached(json!({})).await;
    terminate(&mut container, &ExitReason::Killed).await;
    assert_eq!(exports.lock().unwrap()[0].outcome, "killed");
}

#[tokio::test]
async fn test_terminate_shutdown_exports_completed() {
    let (mut container, exports) = attached(json!({})).await;
    terminate(&mut container, &ExitReason::Shutdown).await;
    assert_eq!(exports.lock().unwrap()[0].outcome, "completed");
}

#[tokio::test]
async fn test_terminate_linked_exports_error_outcome() {
    let (mut container, exports) = attached(json!({})).await;
    terminate(
        &mut container,
        &ExitReason::Linked {
            actor_id: "supervisor".to_string(),
            reason: Box::new(ExitReason::Error("crash".to_string())),
        },
    )
    .await;

    let exports = exports.lock().unwrap();
    assert_eq!(exports[0].outcome, "error");
    assert!(exports[0].outcome_detail.contains("supervisor"));
}

// ── max_retained_traces eviction ──────────────────────────────────────────

#[tokio::test]
async fn test_max_retained_traces_eviction() {
    let (mut container, _) = attached(json!({ "max_retained_traces": 3 })).await;

    for i in 0..5 {
        call(&container, &format!("m{i}"), b"", b"", &HashMap::new()).await;
        terminate(&mut container, &ExitReason::Normal).await;
    }

    let completed = with_facet(&container, ExecutionTraceFacet::completed_traces).await;
    assert_eq!(
        completed.len(),
        3,
        "should retain at most max_retained_traces"
    );
    assert_eq!(
        completed[0].steps[0].method, "m2",
        "oldest traces are evicted first"
    );
}

// ── Snapshot ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_current_trace_snapshot() {
    let (container, _) = attached(json!({})).await;
    call(&container, "m", b"", b"", &HashMap::new()).await;

    let snapshot = with_facet(&container, |facet| facet.current_trace_snapshot())
        .await
        .unwrap();

    assert_eq!(snapshot.actor_id, "a1");
    assert_eq!(snapshot.steps.len(), 1);
    assert_eq!(snapshot.outcome, "in_progress");
}

// ── ExitReason mapping ────────────────────────────────────────────────────

#[test]
fn test_exit_reason_mapping() {
    assert_eq!(
        ExecutionTraceFacet::map_exit_reason(&ExitReason::Normal).0,
        "completed"
    );
    assert_eq!(
        ExecutionTraceFacet::map_exit_reason(&ExitReason::Shutdown).0,
        "completed"
    );
    assert_eq!(
        ExecutionTraceFacet::map_exit_reason(&ExitReason::Error("e".into())).0,
        "error"
    );
    assert_eq!(
        ExecutionTraceFacet::map_exit_reason(&ExitReason::Killed).0,
        "killed"
    );
    assert_eq!(
        ExecutionTraceFacet::map_exit_reason(&ExitReason::Linked {
            actor_id: "x".into(),
            reason: Box::new(ExitReason::Error("r".into())),
        })
        .0,
        "error"
    );
}

// ── Factory ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn factory_creates_facet_with_default_priority() {
    let factory = ExecutionTraceFacetFactory::new(MemKv::new());
    let facet = factory
        .create(json!({ "include_payloads": true, "max_steps": 500 }))
        .await
        .unwrap();
    assert_eq!(facet.facet_type(), "execution_trace");
    assert_eq!(facet.get_priority(), EXECUTION_TRACE_FACET_DEFAULT_PRIORITY);

    let metadata = factory.metadata();
    assert_eq!(metadata.facet_type, "execution_trace");
    assert_eq!(metadata.priority, EXECUTION_TRACE_FACET_DEFAULT_PRIORITY);
}

#[tokio::test]
async fn factory_honours_config_priority() {
    let facet = ExecutionTraceFacetFactory::new(MemKv::new())
        .create(json!({ "priority": 80 }))
        .await
        .unwrap();
    assert_eq!(facet.get_priority(), 80);
}

#[tokio::test]
async fn factory_rejects_out_of_range_priority() {
    let result = ExecutionTraceFacetFactory::new(MemKv::new())
        .create(json!({ "priority": 4294967296i64 }))
        .await;
    assert!(matches!(result, Err(FacetError::InvalidConfig(_))));
}

#[tokio::test]
async fn factory_facets_export_to_the_kv_store_in_the_attached_tenant() {
    let kv = MemKv::new();
    let facet = ExecutionTraceFacetFactory::new(kv.clone())
        .create(json!({}))
        .await
        .unwrap();
    let mut container = FacetContainer::new();
    container
        .attach_with_tenant_context(facet, "a1", Some("t".into()), Some("n".into()))
        .await
        .unwrap();
    call(&container, "m", b"", b"", &HashMap::new()).await;

    terminate(&mut container, &ExitReason::Normal).await;

    let index: Vec<String> = kv.get_json("trace_index:a1").unwrap();
    assert_eq!(index.len(), 1);
    let stored: ExecutionTrace = kv.get_json(&format!("trace:{}", index[0])).unwrap();
    assert_eq!(stored.steps.len(), 1);
}

#[tokio::test]
async fn test_retained_method_and_error_text_are_bounded() {
    let (container, _) = attached(json!({})).await;
    let long_method = "m".repeat(MAX_METADATA_BYTES * 4);

    call(&container, &long_method, b"", b"", &HashMap::new()).await;
    let facet = container.get_facet("execution_trace").unwrap();
    facet
        .read()
        .await
        .on_error(&long_method, &"e".repeat(MAX_METADATA_BYTES * 4))
        .await
        .unwrap();

    let steps = steps(&container).await;
    assert_eq!(steps.len(), 2);
    for step in &steps {
        assert!(
            step.method.len() <= MAX_METADATA_BYTES,
            "{}",
            step.method.len()
        );
        assert!(
            step.error.len() <= MAX_METADATA_BYTES,
            "{}",
            step.error.len()
        );
    }
}
