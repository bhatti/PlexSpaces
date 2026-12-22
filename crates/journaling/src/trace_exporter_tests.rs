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

//! Unit tests for the trace data types and the KV / no-op exporters.

use super::*;
use crate::test_kv::MemKv;
use plexspaces_common::RequestContextExt;
use std::collections::HashMap;

fn ctx() -> RequestContext {
    RequestContext::new_without_auth("tenant".to_string(), "ns".to_string())
}

fn make_trace(trace_id: &str, actor_id: &str, steps: usize) -> ExecutionTrace {
    let step_list: Vec<TraceStep> = (0..steps)
        .map(|i| TraceStep {
            step_id: format!("step-{}", i),
            method: "handle_request".to_string(),
            label: "handle_request".to_string(),
            input: vec![],
            output: vec![],
            started_at_ms: 1000 + i as i64 * 10,
            completed_at_ms: 1005 + i as i64 * 10,
            success: true,
            error: String::new(),
            metadata: HashMap::new(),
        })
        .collect();

    ExecutionTrace {
        trace_id: trace_id.to_string(),
        actor_id: actor_id.to_string(),
        steps: step_list,
        outcome: "completed".to_string(),
        outcome_detail: String::new(),
        started_at_ms: 1000,
        completed_at_ms: 2000,
        metadata: HashMap::new(),
    }
}

// ── TraceStep ─────────────────────────────────────────────────────────────

#[test]
fn test_trace_step_duration() {
    let step = TraceStep {
        step_id: "s1".into(),
        method: "m".into(),
        label: "m".into(),
        input: vec![],
        output: vec![],
        started_at_ms: 1000,
        completed_at_ms: 1050,
        success: true,
        error: String::new(),
        metadata: HashMap::new(),
    };
    assert_eq!(step_duration_ms(&step), 50);
}

#[test]
fn test_execution_trace_counts() {
    let mut trace = make_trace("t1", "a1", 3);
    trace.steps[1].success = false;
    trace.steps[1].error = "oops".into();

    assert_eq!(success_count(&trace), 2);
    assert_eq!(error_count(&trace), 1);
    assert_eq!(trace_duration_ms(&trace), 1000);
}

// ── Stored JSON shape ─────────────────────────────────────────────────────

/// Readers of the stored blob (the minipi examples) depend on exactly these keys.
fn golden_trace() -> ExecutionTrace {
    let step = |id: &str, success: bool| TraceStep {
        step_id: id.to_string(),
        method: "think".to_string(),
        label: "orient".to_string(),
        input: vec![1, 2],
        output: vec![3],
        started_at_ms: 10,
        completed_at_ms: 25,
        success,
        error: if success {
            String::new()
        } else {
            "boom".to_string()
        },
        metadata: HashMap::from([("model".to_string(), "m1".to_string())]),
    };
    ExecutionTrace {
        trace_id: "t-1".to_string(),
        actor_id: "a-1".to_string(),
        steps: vec![step("s-1", true), step("s-2", false)],
        outcome: "error".to_string(),
        outcome_detail: "step failed".to_string(),
        started_at_ms: 5,
        completed_at_ms: 30,
        metadata: HashMap::from([("eval_run_id".to_string(), "r-9".to_string())]),
    }
}

fn golden_step_json(id: &str, success: bool, error: &str) -> serde_json::Value {
    serde_json::json!({
        "step_id": id, "method": "think", "label": "orient", "input": [1, 2], "output": [3],
        "started_at_ms": 10, "completed_at_ms": 25, "success": success, "error": error,
        "metadata": {"model": "m1"}
    })
}

#[test]
fn the_stored_json_of_a_trace_has_the_published_keys() {
    let expected = serde_json::json!({
        "trace_id": "t-1", "actor_id": "a-1",
        "steps": [golden_step_json("s-1", true, ""), golden_step_json("s-2", false, "boom")],
        "outcome": "error", "outcome_detail": "step failed",
        "started_at_ms": 5, "completed_at_ms": 30,
        "metadata": {"eval_run_id": "r-9"}
    });
    assert_eq!(serde_json::to_value(golden_trace()).unwrap(), expected);
    assert_eq!(
        serde_json::from_value::<ExecutionTrace>(expected).unwrap(),
        golden_trace()
    );
}

#[test]
fn a_blob_that_omits_the_defaulted_fields_reads_as_their_defaults() {
    let old = serde_json::json!({
        "trace_id": "t-2", "actor_id": "a-2",
        "steps": [{
            "step_id": "s-1", "method": "m", "label": "m",
            "started_at_ms": 1, "completed_at_ms": 2, "success": true
        }],
        "outcome": "completed", "started_at_ms": 1, "completed_at_ms": 2
    });
    let read: ExecutionTrace = serde_json::from_value(old).unwrap();
    let mut expected = make_trace("t-2", "a-2", 1);
    expected.steps[0] = TraceStep {
        step_id: "s-1".to_string(),
        method: "m".to_string(),
        label: "m".to_string(),
        input: vec![],
        output: vec![],
        started_at_ms: 1,
        completed_at_ms: 2,
        success: true,
        error: String::new(),
        metadata: HashMap::new(),
    };
    expected.started_at_ms = 1;
    expected.completed_at_ms = 2;
    assert_eq!(read, expected);
}

// ── KvTraceExporter ───────────────────────────────────────────────────────

#[tokio::test]
async fn test_kv_exporter_writes_trace() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());
    let trace = make_trace("trace-001", "actor-abc", 3);

    exporter.export(&ctx(), &trace).await.unwrap();

    // Trace should be stored at "trace:trace-001"
    let stored: ExecutionTrace = kv.get_json("trace:trace-001").expect("trace not found");
    assert_eq!(stored.trace_id, "trace-001");
    assert_eq!(stored.steps.len(), 3);
    assert_eq!(stored.outcome, "completed");
}

#[tokio::test]
async fn test_kv_exporter_writes_index() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());
    let trace = make_trace("trace-001", "actor-abc", 1);

    exporter.export(&ctx(), &trace).await.unwrap();

    // Index should be at "trace_index:actor-abc"
    let index: Vec<String> = kv
        .get_json("trace_index:actor-abc")
        .expect("index not found");
    assert_eq!(index, vec!["trace-001"]);
}

#[tokio::test]
async fn test_kv_exporter_appends_to_index() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());

    // Export two traces for the same actor
    exporter
        .export(&ctx(), &make_trace("t1", "actor-abc", 1))
        .await
        .unwrap();
    exporter
        .export(&ctx(), &make_trace("t2", "actor-abc", 2))
        .await
        .unwrap();

    let index: Vec<String> = kv.get_json("trace_index:actor-abc").unwrap();
    assert_eq!(index.len(), 2);
    assert!(index.contains(&"t1".to_string()));
    assert!(index.contains(&"t2".to_string()));
}

#[tokio::test]
async fn test_kv_exporter_different_actors_separate_indexes() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());

    exporter
        .export(&ctx(), &make_trace("t1", "actor-A", 1))
        .await
        .unwrap();
    exporter
        .export(&ctx(), &make_trace("t2", "actor-B", 1))
        .await
        .unwrap();

    let idx_a: Vec<String> = kv.get_json("trace_index:actor-A").unwrap();
    let idx_b: Vec<String> = kv.get_json("trace_index:actor-B").unwrap();
    assert_eq!(idx_a, vec!["t1"]);
    assert_eq!(idx_b, vec!["t2"]);
}

#[tokio::test]
async fn test_kv_exporter_preserves_metadata() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());

    let mut trace = make_trace("t1", "actor-x", 1);
    trace
        .metadata
        .insert("eval_run_id".into(), "run-007".into());
    trace
        .metadata
        .insert("scenario_id".into(), "sc-math-01".into());

    exporter.export(&ctx(), &trace).await.unwrap();

    let stored: ExecutionTrace = kv.get_json("trace:t1").unwrap();
    assert_eq!(
        stored.metadata.get("eval_run_id").map(|s| s.as_str()),
        Some("run-007")
    );
    assert_eq!(
        stored.metadata.get("scenario_id").map(|s| s.as_str()),
        Some("sc-math-01")
    );
}

#[tokio::test]
async fn test_kv_exporter_preserves_error_steps() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());

    let mut trace = make_trace("t1", "actor-x", 2);
    trace.steps[0].success = false;
    trace.steps[0].error = "tool_call schema validation failed".into();
    trace.outcome = "error".into();
    trace.outcome_detail = "step 0 failed".into();

    exporter.export(&ctx(), &trace).await.unwrap();

    let stored: ExecutionTrace = kv.get_json("trace:t1").unwrap();
    assert_eq!(stored.outcome, "error");
    assert!(!stored.steps[0].success);
    assert_eq!(stored.steps[0].error, "tool_call schema validation failed");
}

#[tokio::test]
async fn test_kv_exporter_stores_trace_with_ttl() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::with_retention(kv.clone(), Duration::from_secs(90), 10);

    exporter
        .export(&ctx(), &make_trace("t1", "actor-x", 1))
        .await
        .unwrap();

    assert_eq!(kv.ttl_of("trace:t1"), Some(Duration::from_secs(90)));
}

#[tokio::test]
async fn test_kv_exporter_index_keeps_only_newest_ids() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::with_retention(kv.clone(), Duration::from_secs(60), 3);

    for i in 0..5 {
        exporter
            .export(&ctx(), &make_trace(&format!("t{i}"), "actor-x", 1))
            .await
            .unwrap();
    }

    let index: Vec<String> = kv.get_json("trace_index:actor-x").unwrap();
    assert_eq!(index, vec!["t2", "t3", "t4"]);
}

#[tokio::test]
async fn test_kv_exporter_index_read_error_keeps_existing_index() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());
    exporter
        .export(&ctx(), &make_trace("t1", "actor-x", 1))
        .await
        .unwrap();

    kv.fail_gets(true);
    let result = exporter
        .export(&ctx(), &make_trace("t2", "actor-x", 1))
        .await;
    kv.fail_gets(false);

    assert!(matches!(
        result,
        Err(FacetError::InterceptionFailed(m)) if m.contains("reading index for 'actor-x' failed")
    ));
    let index: Vec<String> = kv.get_json("trace_index:actor-x").unwrap();
    assert_eq!(
        index,
        vec!["t1"],
        "a failed read must not overwrite the index"
    );
}

#[tokio::test]
async fn test_kv_exporter_retries_index_update_after_cas_conflict() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());
    kv.conflict_next_cas(2);

    exporter
        .export(&ctx(), &make_trace("t1", "actor-x", 1))
        .await
        .unwrap();

    let index: Vec<String> = kv.get_json("trace_index:actor-x").unwrap();
    assert_eq!(index, vec!["t1"]);
}

#[tokio::test]
async fn test_kv_exporter_gives_up_under_persistent_cas_conflict() {
    let kv = MemKv::new();
    let exporter = KvTraceExporter::new(kv.clone());
    kv.conflict_next_cas(usize::MAX);

    let result = exporter
        .export(&ctx(), &make_trace("t1", "actor-x", 1))
        .await;

    assert!(matches!(
        result,
        Err(FacetError::InterceptionFailed(m)) if m.contains("updating index (contention)")
    ));
}

#[tokio::test]
async fn test_kv_exporter_replaces_unreadable_index() {
    let kv = MemKv::new();
    kv.set_raw("trace_index:actor-x", b"not json");
    let exporter = KvTraceExporter::new(kv.clone());

    exporter
        .export(&ctx(), &make_trace("t1", "actor-x", 1))
        .await
        .unwrap();

    let index: Vec<String> = kv.get_json("trace_index:actor-x").unwrap();
    assert_eq!(index, vec!["t1"]);
}
