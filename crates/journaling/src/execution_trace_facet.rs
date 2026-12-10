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

//! Execution trace facet — records an ordered, time-stamped sequence of method
//! calls for any actor and exports the complete trace on termination.
//!
//! ## Purpose
//! A **general-purpose** observability primitive.  It works for any actor —
//! workflows, sagas, agents, pipelines.  There is no coupling to agent/LLM
//! semantics; those belong in caller-supplied metadata via the `x-trace-label`
//! and `x-trace-*` headers.
//!
//! ## Facet priority
//! Default priority: **85** — runs after `DurabilityFacet` (90) so durable steps
//! are already committed before we capture them, and before `MetricsFacet` (80).
//!
//! ## Configuration (app-config.toml)
//! ```toml
//! { type = "execution_trace", priority = 85, config = {
//!   include_payloads    = false,  # opt in: payloads may hold sensitive data
//!   max_payload_bytes   = 4096,   # per input / output, longer payloads are truncated
//!   max_steps           = 1000,
//!   max_retained_traces = 10,
//! }}
//! ```
//!
//! ## KV storage layout (KvTraceExporter)
//! ```text
//! trace:{trace_id}        → JSON ExecutionTrace
//! trace_index:{actor_id}  → JSON Vec<trace_id> (newest last, bounded)
//! ```
//!
//! ## Concurrency model
//! An actor handles one message at a time, so at most one call is in flight. `before_method`
//! stores it in a single pending slot and `after_method` (or `on_error`) takes it back for the
//! same method; a call that never completes is overwritten by the next one, so nothing
//! accumulates. All mutable state lives in a `Mutex<InnerState>` so `&self` calls are safe.
//!
//! ## Outcome mapping from ExitReason
//! | ExitReason variant    | outcome string |
//! |-----------------------|----------------|
//! | Normal / Shutdown     | "completed"    |
//! | Error(msg)            | "error"        |
//! | Killed                | "killed"       |
//! | Linked                | "error"        |

use async_trait::async_trait;
use plexspaces_common::{KeyValueStore, RequestContext};
use plexspaces_facet::{
    priority_from_config, ErrorHandling, ExitReason, Facet, FacetError, FacetFactory,
    FacetMetadata, InterceptResult,
};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::tenant_scope::TenantScope;
use crate::trace_exporter::{KvTraceExporter, TraceExporter};
use plexspaces_proto::v1::{ExecutionTrace, TraceStep};

/// Default facet priority — after DurabilityFacet (90), before MetricsFacet (80).
pub const EXECUTION_TRACE_FACET_DEFAULT_PRIORITY: i32 = 85;

/// Most `x-trace-*` entries one step keeps.
///
/// Decision: the headers come from the caller, so a step's metadata is bounded like its payloads
/// (`max_payload_bytes`); an unbounded map let one message grow the retained trace without
/// limit. Rejected: config keys, since a fixed bound leaves no setting to get wrong.
pub(crate) const MAX_METADATA_ENTRIES: usize = 16;
/// Longest label, metadata key or metadata value in bytes; longer text is cut on a char boundary.
pub(crate) const MAX_METADATA_BYTES: usize = 256;

/// `text` cut to at most `MAX_METADATA_BYTES`, never inside a character.
fn bounded_text(text: &str) -> String {
    let end = (0..=MAX_METADATA_BYTES.min(text.len()))
        .rev()
        .find(|&end| text.is_char_boundary(end))
        .unwrap_or(0);
    text[..end].to_string()
}

/// The `x-trace-*` headers of a call as step metadata: the first `MAX_METADATA_ENTRIES` by key
/// (sorted, so the kept set does not depend on hash order), each key and value bounded.
fn step_metadata(headers: &HashMap<String, String>) -> HashMap<String, String> {
    let mut entries: Vec<_> = headers
        .iter()
        .filter(|(key, _)| key.starts_with("x-trace-"))
        .collect();
    entries.sort_unstable_by_key(|(key, _)| *key);
    entries
        .into_iter()
        .take(MAX_METADATA_ENTRIES)
        .map(|(key, value)| (bounded_text(key), bounded_text(value)))
        .collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The call currently in flight, captured by `before_method`.
struct PendingStep {
    method: String,
    label: String,
    input: Vec<u8>,
    started_at_ms: i64,
}

/// Parsed configuration.
struct Config {
    include_payloads: bool,
    max_payload_bytes: usize,
    max_steps: usize,
    max_retained_traces: usize,
}

impl Config {
    fn from_value(v: &Value) -> Self {
        let limit = |key: &str, default: u64| {
            v.get(key)
                .and_then(Value::as_u64)
                .unwrap_or(default)
                .try_into()
                .unwrap_or(usize::MAX)
        };
        Self {
            include_payloads: v
                .get("include_payloads")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            max_payload_bytes: limit("max_payload_bytes", 4096),
            max_steps: limit("max_steps", 1000),
            max_retained_traces: limit("max_retained_traces", 10),
        }
    }

    /// The payload to record for one step: empty unless payloads are enabled, else cut to
    /// `max_payload_bytes`.
    fn captured(&self, payload: &[u8]) -> Vec<u8> {
        if self.include_payloads {
            payload[..payload.len().min(self.max_payload_bytes)].to_vec()
        } else {
            Vec::new()
        }
    }
}

/// All mutable tracing state, behind a single `Mutex` so that `before_method` and
/// `after_method` (which take `&self`) can mutate safely.
struct InnerState {
    /// Actor ID once attached.
    actor_id: Option<String>,
    /// Current trace ID (ULID).
    trace_id: Option<String>,
    /// Wall-clock time of `on_attach` (ms).
    trace_started_at_ms: i64,
    /// Collected steps for the current lifecycle.
    steps: Vec<TraceStep>,
    /// The call in flight; an actor handles one message at a time.
    pending: Option<PendingStep>,
    /// Completed traces retained in memory (bounded).
    completed_traces: VecDeque<ExecutionTrace>,
}

impl InnerState {
    fn new() -> Self {
        Self {
            actor_id: None,
            trace_id: None,
            trace_started_at_ms: 0,
            steps: Vec::new(),
            pending: None,
            completed_traces: VecDeque::new(),
        }
    }

    /// Takes the pending call if it is for `method`; a leftover from a call that never
    /// completed is dropped.
    fn take_pending(&mut self, method: &str) -> Option<PendingStep> {
        self.pending.take().filter(|pending| pending.method == method)
    }
}

/// Export counters per outcome, resolved once per attach so exporting does not allocate labels.
/// `outcome` is a closed set (see [`ExecutionTraceFacet::map_exit_reason`]).
struct ExportCounters {
    completed: metrics::Counter,
    error: metrics::Counter,
    killed: metrics::Counter,
}

impl ExportCounters {
    fn for_outcome(&self, outcome: &str) -> &metrics::Counter {
        match outcome {
            "completed" => &self.completed,
            "killed" => &self.killed,
            _ => &self.error,
        }
    }

    fn new(scope: &TenantScope) -> Self {
        let counter = |outcome: &'static str| {
            scope.counter_with_label(
                "plexspaces_journaling_execution_trace_exported_total",
                "outcome",
                outcome,
            )
        };
        Self {
            completed: counter("completed"),
            error: counter("error"),
            killed: counter("killed"),
        }
    }
}

/// Execution trace facet.
pub struct ExecutionTraceFacet {
    config_value: Value,
    priority: i32,
    cfg: Config,
    exporter: Arc<dyn TraceExporter>,
    trace_metadata: HashMap<String, String>,
    /// Tenant-scoped context handed to the exporter; set on `on_attach`.
    ctx: RequestContext,
    counters: ExportCounters,
    inner: Mutex<InnerState>,
}

impl ExecutionTraceFacet {
    /// Create a new `ExecutionTraceFacet` that hands each completed trace to `exporter`.
    pub fn with_exporter(config: Value, priority: i32, exporter: Arc<dyn TraceExporter>) -> Self {
        let cfg = Config::from_value(&config);
        let trace_metadata: HashMap<String, String> = config
            .get("metadata")
            .and_then(|v| v.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        Self {
            config_value: config,
            priority,
            cfg,
            exporter,
            trace_metadata,
            ctx: TenantScope::default().request_context(),
            counters: ExportCounters::new(&TenantScope::default()),
            inner: Mutex::new(InnerState::new()),
        }
    }

    fn inner(&self) -> MutexGuard<'_, InnerState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns all completed traces retained in memory.
    pub fn completed_traces(&self) -> Vec<ExecutionTrace> {
        self.inner().completed_traces.iter().cloned().collect()
    }

    /// Returns the in-progress steps for the current trace (cloned).
    pub fn current_steps(&self) -> Vec<TraceStep> {
        self.inner().steps.clone()
    }

    /// Returns a snapshot of the current in-progress trace.
    pub fn current_trace_snapshot(&self) -> Option<ExecutionTrace> {
        let inner = self.inner();
        let actor_id = inner.actor_id.as_deref()?.to_string();
        let trace_id = inner.trace_id.as_deref()?.to_string();
        Some(ExecutionTrace {
            trace_id,
            actor_id,
            steps: inner.steps.clone(),
            outcome: "in_progress".to_string(),
            outcome_detail: String::new(),
            started_at_ms: inner.trace_started_at_ms,
            completed_at_ms: now_ms(),
            metadata: self.trace_metadata.clone(),
        })
    }

    fn map_exit_reason(reason: &ExitReason) -> (&'static str, String) {
        match reason {
            ExitReason::Normal | ExitReason::Shutdown => ("completed", String::new()),
            ExitReason::Error(msg) => ("error", msg.clone()),
            ExitReason::Killed => ("killed", String::new()),
            ExitReason::Linked { actor_id, reason } => (
                "error",
                format!("linked actor '{}' exited: {:?}", actor_id, reason),
            ),
        }
    }
}

#[async_trait]
impl Facet for ExecutionTraceFacet {
    fn facet_type(&self) -> &str {
        "execution_trace"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        let scope = TenantScope::required("execution_trace", &config)?;
        self.ctx = scope.request_context();
        self.counters = ExportCounters::new(&scope);
        let mut inner = self.inner();
        inner.actor_id = Some(actor_id.to_string());
        inner.trace_id = Some(ulid::Ulid::new().to_string());
        inner.trace_started_at_ms = now_ms();
        inner.steps.clear();
        inner.pending = None;
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        let mut inner = self.inner();
        inner.actor_id = None;
        inner.trace_id = None;
        inner.pending = None;
        Ok(())
    }

    /// Record the start of a method call.
    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        let mut inner = self.inner();

        if inner.steps.len() >= self.cfg.max_steps {
            return Ok(InterceptResult::Continue);
        }

        let label = headers
            .get("x-trace-label")
            .map_or_else(|| bounded_text(method), |label| bounded_text(label));

        inner.pending = Some(PendingStep {
            method: method.to_string(),
            label,
            input: self.cfg.captured(args),
            started_at_ms: now_ms(),
        });

        Ok(InterceptResult::Continue)
    }

    /// Record the completion of a method call.
    async fn after_method(
        &self,
        method: &str,
        _args: &[u8],
        result: &[u8],
        headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        let mut inner = self.inner();
        let pending = inner.take_pending(method);
        let completed_at_ms = now_ms();

        if inner.steps.len() < self.cfg.max_steps {
            let (started_at_ms, label, input) = match pending {
                Some(p) => (p.started_at_ms, p.label, p.input),
                None => (completed_at_ms, bounded_text(method), Vec::new()),
            };
            let metadata = step_metadata(headers);

            inner.steps.push(TraceStep {
                step_id: ulid::Ulid::new().to_string(),
                method: bounded_text(method),
                label,
                input,
                output: self.cfg.captured(result),
                started_at_ms,
                completed_at_ms,
                success: true,
                error: String::new(),
                metadata,
            });
        }

        Ok(InterceptResult::Continue)
    }

    /// Record a failed method call.
    async fn on_error(&self, method: &str, error: &str) -> Result<ErrorHandling, FacetError> {
        let mut inner = self.inner();
        let pending = inner.take_pending(method);
        let completed_at_ms = now_ms();

        if inner.steps.len() < self.cfg.max_steps {
            let (started_at_ms, label, input) = match pending {
                Some(p) => (p.started_at_ms, p.label, p.input),
                None => (completed_at_ms, bounded_text(method), Vec::new()),
            };
            inner.steps.push(TraceStep {
                step_id: ulid::Ulid::new().to_string(),
                method: bounded_text(method),
                label,
                input,
                output: Vec::new(),
                started_at_ms,
                completed_at_ms,
                success: false,
                error: bounded_text(error),
                metadata: HashMap::new(),
            });
        }

        Ok(ErrorHandling::Propagate)
    }

    fn get_config(&self) -> Value {
        self.config_value.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }

    /// Export the completed trace.
    async fn on_terminate_start(
        &mut self,
        _actor_id: &str,
        reason: &ExitReason,
    ) -> Result<(), FacetError> {
        let (actor_id, trace_id, steps, started_at_ms) = {
            let mut inner = self.inner();
            let actor_id = match inner.actor_id.clone() {
                Some(id) => id,
                None => return Ok(()),
            };
            let trace_id = match inner.trace_id.clone() {
                Some(id) => id,
                None => return Ok(()),
            };
            let steps = std::mem::take(&mut inner.steps);
            inner.pending = None;
            let started_at_ms = inner.trace_started_at_ms;
            (actor_id, trace_id, steps, started_at_ms)
        };

        let (outcome, outcome_detail) = Self::map_exit_reason(reason);
        let completed_at_ms = now_ms();

        let trace = ExecutionTrace {
            trace_id,
            actor_id: actor_id.clone(),
            steps,
            outcome: outcome.to_string(),
            outcome_detail,
            started_at_ms,
            completed_at_ms,
            metadata: self.trace_metadata.clone(),
        };

        // Retain in memory (bounded).
        {
            let mut inner = self.inner();
            inner.completed_traces.push_back(trace.clone());
            let max = self.cfg.max_retained_traces;
            while inner.completed_traces.len() > max {
                inner.completed_traces.pop_front();
            }
        }

        // Export — errors are non-fatal.
        if let Err(e) = self.exporter.export(&self.ctx, &trace).await {
            tracing::warn!(
                actor_id = %actor_id,
                trace_id = %trace.trace_id,
                error = %e,
                "ExecutionTraceFacet: exporter failed (non-fatal)"
            );
        }

        self.counters.for_outcome(outcome).increment(1);

        Ok(())
    }
}

/// Factory for creating `ExecutionTraceFacet` instances.
///
/// ## Purpose
/// Creates `ExecutionTraceFacet` instances that record ordered method-call traces and
/// export each finished trace to the node's `KeyValueStore` through `KvTraceExporter`.
pub struct ExecutionTraceFacetFactory {
    exporter: Arc<dyn TraceExporter>,
}

impl ExecutionTraceFacetFactory {
    /// Create a new `ExecutionTraceFacetFactory` exporting to `kv_store`.
    pub fn new(kv_store: Arc<dyn KeyValueStore>) -> Self {
        Self {
            exporter: Arc::new(KvTraceExporter::new(kv_store)),
        }
    }
}

#[async_trait]
impl FacetFactory for ExecutionTraceFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let priority = priority_from_config(&config, EXECUTION_TRACE_FACET_DEFAULT_PRIORITY)?;
        Ok(Box::new(ExecutionTraceFacet::with_exporter(
            config,
            priority,
            self.exporter.clone(),
        )))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "execution_trace".to_string(),
            attached_at: std::time::Instant::now(),
            config: Value::Null,
            priority: EXECUTION_TRACE_FACET_DEFAULT_PRIORITY,
        }
    }
}

#[cfg(test)]
#[path = "execution_trace_facet_tests.rs"]
mod tests;
