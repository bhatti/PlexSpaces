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
    assert_eq!(step.duration_ms(), 50);
}

#[test]
fn test_execution_trace_counts() {
    let mut trace = make_trace("t1", "a1", 3);
    trace.steps[1].success = false;
    trace.steps[1].error = "oops".into();

    assert_eq!(trace.success_count(), 2);
    assert_eq!(trace.error_count(), 1);
    assert_eq!(trace.duration_ms(), 1000);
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

    assert!(result.is_err());
    let index: Vec<String> = kv.get_json("trace_index:actor-x").unwrap();
    assert_eq!(index, vec!["t1"], "a failed read must not overwrite the index");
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

    assert!(result.is_err());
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
