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

//! Trace exporter trait and built-in implementations.
//!
//! ## Purpose
//! Provides the `TraceExporter` trait and its key-value implementation:
//! - `KvTraceExporter` — writes traces to a `KeyValueStore` under `trace:{trace_id}` with a
//!   TTL, plus a bounded per-actor index at `trace_index:{actor_id}`
//!
//! ## Storage layout
//! ```text
//! trace:{trace_id}          → JSON-serialised ExecutionTrace (full), expires after the TTL
//! trace_index:{actor_id}    → JSON array of the newest trace_id strings (oldest first, bounded)
//! ```
//!
//! This layout mirrors how distributed tracing systems (Jaeger, Zipkin) work:
//! individual spans/traces are stored by ID, and a per-service index enables
//! "find all traces for actor X" without full-table scan.

use async_trait::async_trait;
use plexspaces_common::{KeyValueStore, KeyValueStoreError, RequestContext};
use plexspaces_facet::FacetError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

// ─── Data types ──────────────────────────────────────────────────────────────

/// A single step within an execution trace.
///
/// Recorded by `ExecutionTraceFacet` for every method call on the actor.
/// The `label` field lets callers attach semantic meaning without baking
/// vocabulary (OODA, saga, etc.) into the framework.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TraceStep {
    /// Unique step ID (ULID — lexicographically sortable)
    pub step_id: String,
    /// Method name called on the actor
    pub method: String,
    /// Caller-supplied semantic label (from `x-trace-label` header, defaults to method)
    pub label: String,
    /// Input bytes (present only when `include_payloads = true`)
    #[serde(default)]
    pub input: Vec<u8>,
    /// Output bytes (present only when `include_payloads = true`)
    #[serde(default)]
    pub output: Vec<u8>,
    /// Wall-clock start time (milliseconds since Unix epoch)
    pub started_at_ms: i64,
    /// Wall-clock completion time (milliseconds since Unix epoch)
    pub completed_at_ms: i64,
    /// Whether the method completed without error
    pub success: bool,
    /// Error message when `success = false`
    #[serde(default)]
    pub error: String,
    /// Arbitrary key-value metadata (token counts, model names, etc.)
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

impl TraceStep {
    /// Duration in milliseconds.
    pub fn duration_ms(&self) -> i64 {
        self.completed_at_ms.saturating_sub(self.started_at_ms)
    }
}

/// A complete execution trace for one actor lifecycle.
///
/// Produced by `ExecutionTraceFacet` on actor termination.
/// Written to KV storage by `KvTraceExporter`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecutionTrace {
    /// Unique trace ID (ULID)
    pub trace_id: String,
    /// Actor that produced this trace
    pub actor_id: String,
    /// Ordered steps in method-invocation order
    pub steps: Vec<TraceStep>,
    /// Outcome: "completed", "error", "killed" (or "in_progress" for a live snapshot)
    pub outcome: String,
    /// Human-readable detail about the outcome (e.g. error message)
    #[serde(default)]
    pub outcome_detail: String,
    /// Wall-clock start time (ms since epoch, set on `on_attach`)
    pub started_at_ms: i64,
    /// Wall-clock end time (ms since epoch, set on `on_terminate_start`)
    pub completed_at_ms: i64,
    /// Arbitrary key-value metadata (eval_run_id, scenario_id, etc.)
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

impl ExecutionTrace {
    /// Total duration from attach to termination, in milliseconds.
    pub fn duration_ms(&self) -> i64 {
        self.completed_at_ms.saturating_sub(self.started_at_ms)
    }

    /// Number of successful steps.
    pub fn success_count(&self) -> usize {
        self.steps.iter().filter(|s| s.success).count()
    }

    /// Number of failed steps.
    pub fn error_count(&self) -> usize {
        self.steps.iter().filter(|s| !s.success).count()
    }
}

// ─── TraceExporter trait ─────────────────────────────────────────────────────

/// Export a completed `ExecutionTrace` to a backend.
///
/// Implemented by `KvTraceExporter`. Custom exporters can write to any sink: message queues, observability pipelines,
/// databases, etc.
#[async_trait]
pub trait TraceExporter: Send + Sync {
    /// Export the completed trace.
    ///
    /// Called exactly once per actor lifecycle, from `on_terminate_start`.
    /// Errors are logged but do not affect actor termination.
    async fn export(&self, ctx: &RequestContext, trace: &ExecutionTrace) -> Result<(), FacetError>;
}

// ─── KvTraceExporter ─────────────────────────────────────────────────────────

/// How long a stored trace blob lives; the index drops its id earlier or at the same time.
const DEFAULT_TRACE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Newest trace ids kept per actor in the index.
const DEFAULT_MAX_INDEXED_TRACES: usize = 1000;

/// Attempts at the compare-and-swap index update before giving up under contention.
const INDEX_CAS_ATTEMPTS: usize = 8;

/// Writes traces to a `KeyValueStore`.
///
/// ## Storage layout
/// ```text
/// trace:{trace_id}        → JSON-serialised ExecutionTrace (full), with a TTL
/// trace_index:{actor_id}  → JSON-serialised Vec<String> of the newest trace IDs (bounded)
/// ```
///
/// This enables two access patterns:
/// 1. Retrieve a specific trace: `kv.get("trace:{id}")`
/// 2. Retrieve the recent traces of an actor: `kv.get("trace_index:{actor_id}")` → list of IDs
///
/// The index is updated with compare-and-swap, so concurrent exporters for the same actor id
/// (for example after a restart on another node) never lose entries. A trace whose id fell off
/// the index still exists until its TTL elapses.
pub struct KvTraceExporter {
    kv: Arc<dyn KeyValueStore>,
    trace_ttl: Duration,
    max_indexed_traces: usize,
}

impl KvTraceExporter {
    /// Create a new `KvTraceExporter` backed by `kv`, keeping traces for 7 days and the
    /// newest 1000 trace ids per actor.
    pub fn new(kv: Arc<dyn KeyValueStore>) -> Self {
        Self::with_retention(kv, DEFAULT_TRACE_TTL, DEFAULT_MAX_INDEXED_TRACES)
    }

    /// Create an exporter with explicit retention: `trace_ttl` for each stored trace and at
    /// most `max_indexed_traces` ids (at least one) in each actor's index.
    pub fn with_retention(
        kv: Arc<dyn KeyValueStore>,
        trace_ttl: Duration,
        max_indexed_traces: usize,
    ) -> Self {
        Self {
            kv,
            trace_ttl,
            max_indexed_traces: max_indexed_traces.max(1),
        }
    }

    /// KV key for the full trace blob.
    fn trace_key(trace_id: &str) -> String {
        format!("trace:{}", trace_id)
    }

    /// KV key for the per-actor index of trace IDs.
    fn index_key(actor_id: &str) -> String {
        format!("trace_index:{}", actor_id)
    }

    /// Appends `trace_id` to the actor's index, dropping the oldest ids beyond the bound.
    async fn append_to_index(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        trace_id: &str,
    ) -> Result<(), FacetError> {
        let index_key = Self::index_key(actor_id);
        let failure = |what: &str, e: &dyn std::fmt::Display| {
            FacetError::InterceptionFailed(format!(
                "KvTraceExporter: {what} for '{actor_id}' failed: {e}"
            ))
        };

        for _ in 0..INDEX_CAS_ATTEMPTS {
            // A failed read aborts: writing a fresh index would erase the existing one.
            let current = self
                .kv
                .get(ctx, &index_key)
                .await
                .map_err(|e| failure("reading index", &e))?;
            let mut ids: Vec<String> = match &current {
                Some(bytes) => serde_json::from_slice(bytes).unwrap_or_else(|error| {
                    tracing::warn!(actor_id = %actor_id, %error, "Replacing unreadable trace index");
                    Vec::new()
                }),
                None => Vec::new(),
            };
            ids.push(trace_id.to_string());
            let excess = ids.len().saturating_sub(self.max_indexed_traces);
            ids.drain(..excess);

            let index_json =
                serde_json::to_vec(&ids).map_err(|e| failure("serialising index", &e))?;
            match self.kv.cas(ctx, &index_key, current, index_json).await {
                Ok(true) => return Ok(()),
                Ok(false) | Err(KeyValueStoreError::CasConflict) => continue,
                Err(e) => return Err(failure("writing index", &e)),
            }
        }
        Err(failure("updating index (contention)", &"too many conflicting writers"))
    }
}

#[async_trait]
impl TraceExporter for KvTraceExporter {
    async fn export(&self, ctx: &RequestContext, trace: &ExecutionTrace) -> Result<(), FacetError> {
        let trace_json = serde_json::to_vec(trace).map_err(|e| {
            FacetError::InterceptionFailed(format!(
                "KvTraceExporter: failed to serialise trace '{}': {}",
                trace.trace_id, e
            ))
        })?;

        self.kv
            .put_with_ttl(
                ctx,
                &Self::trace_key(&trace.trace_id),
                trace_json,
                self.trace_ttl,
            )
            .await
            .map_err(|e| {
                FacetError::InterceptionFailed(format!(
                    "KvTraceExporter: kv.put trace '{}' failed: {}",
                    trace.trace_id, e
                ))
            })?;

        self.append_to_index(ctx, &trace.actor_id, &trace.trace_id)
            .await?;

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                trace_id = %trace.trace_id,
                actor_id = %trace.actor_id,
                steps = trace.steps.len(),
                outcome = %trace.outcome,
                duration_ms = trace.duration_ms(),
                "KvTraceExporter: exported trace"
            );
        }

        Ok(())
    }
}

#[cfg(test)]
#[path = "trace_exporter_tests.rs"]
mod tests;
