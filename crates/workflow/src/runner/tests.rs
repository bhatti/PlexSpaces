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

//! Tests of the [`WorkflowRunner`]
//!
//! ## Purpose
//! Each test drives the runner against a real in-memory SQLite storage wrapped in a [`Spy`] that
//! parks runs on a barrier, injects failures, records the order of calls and counts requests.
//! Nothing sleeps: runs park on a closed semaphore, tests wait with `wait_until` (yield loops),
//! time-based behaviour (heartbeats, scan backoff, drain) runs on the paused clock of
//! `run_in_virtual_time`, which is taken AFTER the SQLite setup. The poison-execution backoff
//! reads the DATABASE's clock, so those tests age the stored row instead (`Fixture::age`). Hang guards are 30 s
//! and failures are asserted by kind.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_actor::{RequestContext, RequestContextExt, ScopeLabels, OTHER_SCOPE_LABEL};
use plexspaces_common::paging::Page;
use plexspaces_common::ManualClock;
use plexspaces_test_utils::wait::{run_in_virtual_time, wait_until, HANG_GUARD};
use serde_json::{json, Value};
use tokio::sync::{Barrier, Semaphore};
use tokio::time::Instant;

use super::*;
use crate::storage::definition_codec::{make_step, make_workflow_definition};
use crate::storage::{ClaimDecision, CursorPageRequest, RecoveryScope, SqlWorkflowStorage};
use crate::types::{
    ExecutionStatus, StepExecution, StepStatus, StepType, WorkflowDefinition, WorkflowExecution,
};

const NODE_A: &str = "node-a";
const NODE_B: &str = "node-b";
const NODE_C: &str = "node-c";

/// The ordered log the spy and the recorder both write to.
type Log = Arc<Mutex<Vec<String>>>;

/// Wraps a storage: parks the creation of step rows on a gate, fails or shortens stale scans,
/// holds scans at a barrier, hangs releases, and counts and records what the runner asks.
struct Spy {
    inner: Arc<dyn WorkflowStorage>,
    /// The same storage as `inner`, for the tests that age a row (see `SqlWorkflowStorage::age_row`)
    sql: Arc<SqlWorkflowStorage>,
    events: Log,
    /// `create_step_execution_with_attempt` waits here; closing it opens the gate for good
    gate: Semaphore,
    parked: AtomicUsize,
    heartbeats: AtomicUsize,
    created: AtomicUsize,
    /// `(limit, after)` of every `list_stale_executions` call
    stale_requests: Mutex<Vec<(usize, Option<String>)>>,
    stale_instants: Mutex<Vec<Instant>>,
    fail_stale_scans: AtomicUsize,
    /// Serve at most this many items per stale page, as a backend with short pages would
    stale_page_cap: Mutex<Option<usize>>,
    stale_barrier: Mutex<Option<Arc<Barrier>>>,
    /// `release_ownership` never completes for this tenant
    hang_release_for: Mutex<Option<String>>,
    /// `release_ownership` only records the event and answers 1, without touching the database:
    /// a pure fake, so a test under virtual time has no real database latency in its window
    fake_releases: AtomicBool,
    fail_history: AtomicBool,
    panic_history: AtomicBool,
    /// Only these step ids park on the gate (`None`: every step does)
    park_only: Mutex<Option<Vec<String>>>,
    /// Creations of step rows parked right now; a guard decrements it when the future is
    /// dropped, so it proves that an aborted run dropped its branches
    in_flight: Arc<AtomicUsize>,
    /// The most step-row creations that were parked at the same time
    peak_in_flight: AtomicUsize,
}

/// Counts a parked call while it is alive (also when its future is dropped).
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    /// Enters; returns the guard and how many calls are in flight now, itself included.
    fn enter(counter: &Arc<AtomicUsize>) -> (Self, usize) {
        let now = counter.fetch_add(1, Ordering::SeqCst) + 1;
        (Self(counter.clone()), now)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Spy {
    async fn new(events: Log) -> Arc<Self> {
        let sql = Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        let inner: Arc<dyn WorkflowStorage> = sql.clone();
        Arc::new(Self {
            inner,
            sql,
            events,
            gate: Semaphore::new(0),
            parked: AtomicUsize::new(0),
            heartbeats: AtomicUsize::new(0),
            created: AtomicUsize::new(0),
            stale_requests: Mutex::new(Vec::new()),
            stale_instants: Mutex::new(Vec::new()),
            fail_stale_scans: AtomicUsize::new(0),
            stale_page_cap: Mutex::new(None),
            stale_barrier: Mutex::new(None),
            hang_release_for: Mutex::new(None),
            fake_releases: AtomicBool::new(false),
            fail_history: AtomicBool::new(false),
            panic_history: AtomicBool::new(false),
            park_only: Mutex::new(None),
            in_flight: Arc::default(),
            peak_in_flight: AtomicUsize::new(0),
        })
    }

    fn peak_in_flight(&self) -> usize {
        self.peak_in_flight.load(Ordering::SeqCst)
    }

    fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    fn open_gate(&self) {
        self.gate.close();
    }

    fn parked(&self) -> usize {
        self.parked.load(Ordering::SeqCst)
    }

    fn heartbeats(&self) -> usize {
        self.heartbeats.load(Ordering::SeqCst)
    }

    fn created(&self) -> usize {
        self.created.load(Ordering::SeqCst)
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn stale_requests(&self) -> Vec<(usize, Option<String>)> {
        self.stale_requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl WorkflowStorage for Spy {
    async fn save_definition(
        &self,
        ctx: &RequestContext,
        def: &WorkflowDefinition,
    ) -> Result<(), WorkflowError> {
        self.inner.save_definition(ctx, def).await
    }

    async fn get_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        self.inner.get_definition(ctx, id, version).await
    }

    async fn list_definition_versions(
        &self,
        ctx: &RequestContext,
        id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<String>, WorkflowError> {
        self.inner.list_definition_versions(ctx, id, page).await
    }

    async fn list_definitions(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowDefinition>, WorkflowError> {
        self.inner.list_definitions(ctx, name_prefix, page).await
    }

    async fn delete_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<(), WorkflowError> {
        self.inner.delete_definition(ctx, id, version).await
    }

    async fn create_execution_with_node(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
        node_id: Option<&str>,
    ) -> Result<String, WorkflowError> {
        self.created.fetch_add(1, Ordering::SeqCst);
        self.inner
            .create_execution_with_node(
                ctx,
                definition_id,
                definition_version,
                input,
                labels,
                node_id,
            )
            .await
    }

    async fn get_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<WorkflowExecution, WorkflowError> {
        self.inner.get_execution(ctx, execution_id).await
    }

    async fn update_execution_status_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: ExecutionStatus,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        if status == ExecutionStatus::ExecutionStatusCancelled {
            self.events
                .lock()
                .unwrap()
                .push("write CANCELLED".to_string());
        }
        self.inner
            .update_execution_status_with_version(ctx, execution_id, status, expected_version)
            .await
    }

    async fn update_execution_output_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError> {
        self.inner
            .update_execution_output_with_version(ctx, execution_id, output, expected_version)
            .await
    }

    async fn complete_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
    ) -> Result<(), WorkflowError> {
        self.inner
            .complete_execution(ctx, execution_id, output)
            .await
    }

    async fn update_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<(), WorkflowError> {
        let result = self
            .inner
            .update_heartbeat(ctx, execution_id, node_id)
            .await;
        // Counted once the call is over, so a test never drops a run in the middle of a database
        // call (which would discard the connection and, in memory, the data)
        self.heartbeats.fetch_add(1, Ordering::SeqCst);
        result
    }

    async fn release_ownership(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, WorkflowError> {
        self.events.lock().unwrap().push(format!(
            "release {}/{} {}",
            ctx.tenant_id(),
            ctx.namespace(),
            node_id
        ));
        let hang = self.hang_release_for.lock().unwrap().clone();
        if hang.as_deref() == Some(ctx.tenant_id()) {
            std::future::pending::<()>().await;
        }
        if self.fake_releases.load(Ordering::SeqCst) {
            return Ok(1);
        }
        self.inner.release_ownership(ctx, node_id).await
    }

    async fn create_step_execution_with_attempt(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        input: Value,
        attempt: u32,
    ) -> Result<String, WorkflowError> {
        let parks = self
            .park_only
            .lock()
            .unwrap()
            .as_ref()
            .map_or(true, |only| only.iter().any(|id| id == step_id));
        if parks {
            self.parked.fetch_add(1, Ordering::SeqCst);
            let (_live, now) = InFlight::enter(&self.in_flight);
            self.peak_in_flight.fetch_max(now, Ordering::SeqCst);
            // Parks until the gate is closed; `acquire` then fails and the step goes on
            let _ = self.gate.acquire().await;
        }
        self.inner
            .create_step_execution_with_attempt(ctx, execution_id, step_id, input, attempt)
            .await
    }

    async fn get_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
    ) -> Result<StepExecution, WorkflowError> {
        self.inner.get_step_execution(ctx, step_exec_id).await
    }

    async fn complete_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
        status: StepStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<(), WorkflowError> {
        self.inner
            .complete_step_execution(ctx, step_exec_id, status, output, error)
            .await
    }

    async fn get_step_execution_history(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<StepExecution>, WorkflowError> {
        if self.fail_history.load(Ordering::SeqCst) {
            return Err(WorkflowError::Storage("injected history failure".into()));
        }
        if self.panic_history.load(Ordering::SeqCst) {
            panic!("injected history panic");
        }
        self.inner
            .get_step_execution_history(ctx, execution_id, page)
            .await
    }

    async fn send_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
        payload: Value,
    ) -> Result<(), WorkflowError> {
        self.inner
            .send_signal(ctx, execution_id, signal_name, payload)
            .await
    }

    async fn check_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
    ) -> Result<Option<Value>, WorkflowError> {
        self.inner
            .check_signal(ctx, execution_id, signal_name)
            .await
    }

    async fn list_executions_by_status(
        &self,
        ctx: &RequestContext,
        statuses: Vec<ExecutionStatus>,
        node_id: Option<&str>,
        definition_id: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowExecution>, WorkflowError> {
        self.inner
            .list_executions_by_status(ctx, statuses, node_id, definition_id, page)
            .await
    }

    async fn list_stale_executions(
        &self,
        scope: &RecoveryScope,
        only_scope: Option<(&str, &str)>,
        stale_threshold_seconds: u64,
        statuses: Vec<ExecutionStatus>,
        page: CursorPageRequest,
    ) -> Result<Page<(RequestContext, WorkflowExecution)>, WorkflowError> {
        self.stale_requests
            .lock()
            .unwrap()
            .push((page.limit, page.after.clone()));
        self.stale_instants.lock().unwrap().push(Instant::now());
        let injected =
            self.fail_stale_scans
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                });
        if injected.is_ok() {
            return Err(WorkflowError::Storage("injected scan failure".into()));
        }
        let cap = *self.stale_page_cap.lock().unwrap();
        let page = CursorPageRequest {
            limit: cap.map_or(page.limit, |cap| cap.min(page.limit)),
            after: page.after,
        };
        let served = self
            .inner
            .list_stale_executions(scope, only_scope, stale_threshold_seconds, statuses, page)
            .await;
        let barrier = self.stale_barrier.lock().unwrap().clone();
        if let Some(barrier) = barrier {
            // Both scans have read their page before either claims
            barrier.wait().await;
        }
        served
    }

    async fn claim_stale_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        new_node_id: &str,
        stale_threshold_seconds: u64,
        decision: ClaimDecision<'_>,
    ) -> Result<u32, WorkflowError> {
        self.inner
            .claim_stale_execution(
                ctx,
                execution_id,
                new_node_id,
                stale_threshold_seconds,
                decision,
            )
            .await
    }
}

/// Records what the runner reports, and logs run endings into the spy's ordered log.
#[derive(Default)]
struct Recorder {
    log: Log,
    started: Mutex<Vec<ScopeLabels>>,
    finished: Mutex<Vec<(ScopeLabels, RunOutcome)>>,
    scans: Mutex<Vec<ScanResult>>,
    claims: Mutex<Vec<ClaimResult>>,
    exhausted: Mutex<Vec<ScopeLabels>>,
}

impl Recorder {
    fn writing_to(log: Log) -> Arc<Self> {
        Arc::new(Self {
            log,
            ..Self::default()
        })
    }

    fn outcomes(&self) -> Vec<RunOutcome> {
        self.finished
            .lock()
            .unwrap()
            .iter()
            .map(|(_, outcome)| *outcome)
            .collect()
    }

    /// Runs started minus runs finished for `scope`: the `workflow_runs_active` gauge.
    fn active(&self, scope: &ScopeLabels) -> i64 {
        let started = self
            .started
            .lock()
            .unwrap()
            .iter()
            .filter(|s| *s == scope)
            .count();
        let finished = self
            .finished
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _)| s == scope)
            .count();
        started as i64 - finished as i64
    }

    fn claims(&self) -> Vec<ClaimResult> {
        self.claims.lock().unwrap().clone()
    }

    fn scans(&self) -> Vec<ScanResult> {
        self.scans.lock().unwrap().clone()
    }
}

impl RunnerMetrics for Recorder {
    fn run_started(&self, scope: &ScopeLabels) {
        self.started.lock().unwrap().push(scope.clone());
    }

    fn run_finished(&self, scope: &ScopeLabels, outcome: RunOutcome) {
        self.log.lock().unwrap().push("run_finished".to_string());
        self.finished.lock().unwrap().push((scope.clone(), outcome));
    }

    fn scan_finished(&self, result: ScanResult) {
        self.scans.lock().unwrap().push(result);
    }

    fn claim_finished(&self, result: ClaimResult) {
        self.claims.lock().unwrap().push(result);
    }

    fn execution_exhausted(&self, scope: &ScopeLabels) {
        self.exhausted.lock().unwrap().push(scope.clone());
    }
}

/// A spy storage with the definition `wf:1.0` (one task step) saved for `tenant-a/ns`.
struct Fixture {
    spy: Arc<Spy>,
    storage: Arc<dyn WorkflowStorage>,
}

impl Fixture {
    async fn new() -> Self {
        let spy = Spy::new(Arc::default()).await;
        let storage: Arc<dyn WorkflowStorage> = spy.clone();
        let fixture = Self { spy, storage };
        fixture.save_workflow(&ctx()).await;
        fixture
    }

    async fn save_workflow(&self, ctx: &RequestContext) {
        self.save_workflow_with("wf", json!({"action": "succeed"}), ctx)
            .await;
    }

    async fn save_workflow_with(&self, id: &str, config: Value, ctx: &RequestContext) {
        self.save_single_step(id, "only", StepType::StepTypeTask, config, ctx)
            .await;
    }

    /// The definition `id:1.0` with one step `step_id` of `step_type`.
    async fn save_single_step(
        &self,
        id: &str,
        step_id: &str,
        step_type: StepType,
        config: Value,
        ctx: &RequestContext,
    ) {
        let step = make_step(step_id, step_id, step_type, config, None, None, None).unwrap();
        let definition = make_workflow_definition(id, id, "1.0", vec![step]);
        self.storage
            .save_definition(ctx, &definition)
            .await
            .unwrap();
    }

    /// A runner for `node_id` over the spy, with its own recorder.
    fn runner(&self, node_id: &str, config: RunnerConfig) -> (WorkflowRunner, Arc<Recorder>) {
        let recorder = Recorder::writing_to(self.spy.events.clone());
        let runner = WorkflowRunner::with_metrics(
            self.storage.clone(),
            Arc::new(crate::simulated::SimulatedStepDispatcher),
            node_id,
            Arc::new(ManualClock::new()),
            config,
            recorder.clone(),
        )
        .unwrap();
        (runner, recorder)
    }

    /// `count` RUNNING executions of `wf:1.0` in `ctx` whose owner died: their heartbeat is the
    /// epoch, so every threshold finds them stale.
    async fn stale_executions(&self, ctx: &RequestContext, count: usize) -> Vec<String> {
        let mut ids = Vec::new();
        for _ in 0..count {
            let id = self
                .storage
                .create_execution_with_node(
                    ctx,
                    "wf",
                    "1.0",
                    json!({}),
                    HashMap::new(),
                    Some("dead"),
                )
                .await
                .unwrap();
            let running = ExecutionStatus::ExecutionStatusRunning;
            self.storage
                .update_execution_status(ctx, &id, running)
                .await
                .unwrap();
            ids.push(id);
        }
        self.storage.release_ownership(ctx, "dead").await.unwrap();
        ids
    }

    async fn execution(&self, ctx: &RequestContext, id: &str) -> WorkflowExecution {
        self.storage.get_execution(ctx, id).await.unwrap()
    }

    /// Moves the heartbeat and the backoff of `id` `secs` seconds into the past: the database
    /// clock decides both, so a test ages the row instead of waiting.
    async fn age(&self, id: &str, secs: i64) {
        self.spy.sql.age_row(id, secs).await;
    }
}

fn ctx() -> RequestContext {
    RequestContext::new_without_auth("tenant-a".into(), "ns".into())
}

/// The cross-tenant proof the scan needs, made from a system context as production code does.
fn proof() -> RecoveryScope {
    RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap()
}

fn labels() -> ScopeLabels {
    ScopeLabels::new("tenant-a", "ns")
}

/// Whole-second thresholds because the SQL stores compare whole seconds.
fn config() -> RunnerConfig {
    RunnerConfig {
        stale_threshold: Duration::from_secs(30),
        scan_interval: Duration::from_secs(10),
        heartbeat_interval: Duration::from_secs(5),
        ..RunnerConfig::default()
    }
}

fn deadline() -> Instant {
    Instant::now() + HANG_GUARD
}

async fn start(runner: &WorkflowRunner, ctx: &RequestContext) -> Result<String, RunnerError> {
    runner
        .start(ctx, "wf", "1.0", json!({}), HashMap::new())
        .await
}

async fn wait_for_parked(spy: &Spy, runs: usize) {
    assert!(
        wait_until(HANG_GUARD, || async { spy.parked() >= runs }).await,
        "runs did not park"
    );
}

async fn wait_idle(runner: &WorkflowRunner) {
    assert!(
        wait_until(HANG_GUARD, || async { runner.live_runs() == 0 }).await,
        "runs did not end"
    );
}

#[tokio::test]
async fn a_detached_start_returns_while_the_run_is_parked_on_a_barrier() {
    let fx = Fixture::new().await;
    let (runner, recorder) = fx.runner(NODE_A, config());

    let id = start(&runner, &ctx()).await.unwrap();
    wait_for_parked(&fx.spy, 1).await;

    // The start returned while the run is parked: RUNNING, owned by this node, live here
    let status = runner.status(&ctx(), &id).await.unwrap();
    assert!(status.running_here);
    assert_eq!(
        status.execution.status,
        ExecutionStatus::ExecutionStatusRunning as i32
    );
    assert_eq!(status.execution.node_id, NODE_A);
    assert_eq!(runner.live_runs(), 1);
    assert_eq!(recorder.active(&labels()), 1);

    fx.spy.open_gate();
    wait_idle(&runner).await;
    let status = runner.status(&ctx(), &id).await.unwrap();
    assert!(!status.running_here);
    assert_eq!(
        status.execution.status,
        ExecutionStatus::ExecutionStatusCompleted as i32
    );
    assert_eq!(recorder.outcomes(), vec![RunOutcome::Completed]);
    assert_eq!(recorder.active(&labels()), 0);
}

#[tokio::test]
async fn a_failing_workflow_is_counted_failed() {
    let fx = Fixture::new().await;
    fx.save_workflow_with("bad", json!({"action": "fail", "error": "boom"}), &ctx())
        .await;
    fx.spy.open_gate();
    let (runner, recorder) = fx.runner(NODE_A, config());

    let id = runner
        .start(&ctx(), "bad", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    wait_idle(&runner).await;

    let stored = fx.execution(&ctx(), &id).await;
    assert_eq!(stored.status, ExecutionStatus::ExecutionStatusFailed as i32);
    assert_eq!(recorder.outcomes(), vec![RunOutcome::Failed]);
}

#[tokio::test]
async fn the_heartbeat_advances_under_virtual_time_and_a_lost_claim_ends_the_run() {
    let fx = Fixture::new().await;
    let beating = RunnerConfig {
        heartbeat_interval: Duration::from_secs(1),
        ..config()
    };
    let (runner, recorder) = fx.runner(NODE_A, beating);

    run_in_virtual_time(async {
        start(&runner, &ctx()).await.unwrap();
        // The ownership proof plus two intervals of virtual time
        let beat = wait_until(HANG_GUARD, || async { fx.spy.heartbeats() >= 3 }).await;
        assert!(beat, "the heartbeat did not advance");
        // Another node takes the execution over: the next beat finds out
        fx.storage.release_ownership(&ctx(), NODE_A).await.unwrap();
        wait_idle(&runner).await;
    })
    .await;

    assert_eq!(recorder.outcomes(), vec![RunOutcome::OwnershipLost]);
}

#[tokio::test]
async fn the_stale_scan_claims_and_resumes_another_runners_execution() {
    let fx = Fixture::new().await;
    let (runner_a, _) = fx.runner(NODE_A, config());
    let (runner_b, recorder_b) = fx.runner(NODE_B, config());
    let id = start(&runner_a, &ctx()).await.unwrap();
    wait_for_parked(&fx.spy, 1).await;

    // Node A stops gracefully: its run is aborted and its execution released
    let report = runner_a.stop_and_release(deadline()).await;
    assert!(report.is_complete(), "{report:?}");
    assert_eq!(report.released, 1);
    assert_eq!(fx.execution(&ctx(), &id).await.node_id, "");

    fx.spy.open_gate();
    let summary = runner_b.scan_once(&proof()).await.unwrap();
    assert_eq!(summary.claimed, 1, "{summary:?}");
    wait_idle(&runner_b).await;

    let stored = fx.execution(&ctx(), &id).await;
    assert_eq!(
        stored.status,
        ExecutionStatus::ExecutionStatusCompleted as i32
    );
    assert_eq!(stored.node_id, NODE_B);
    assert_eq!(recorder_b.claims(), vec![ClaimResult::Won]);
    assert_eq!(recorder_b.outcomes(), vec![RunOutcome::Completed]);
}

#[tokio::test]
async fn of_two_runners_scanning_the_same_row_exactly_one_wins_the_claim() {
    let fx = Fixture::new().await;
    let ids = fx.stale_executions(&ctx(), 1).await;
    let (runner_b, recorder_b) = fx.runner(NODE_B, config());
    let (runner_c, recorder_c) = fx.runner(NODE_C, config());
    *fx.spy.stale_barrier.lock().unwrap() = Some(Arc::new(Barrier::new(2)));
    fx.spy.open_gate();

    let proof = proof();
    let (scan_b, scan_c) = tokio::join!(runner_b.scan_once(&proof), runner_c.scan_once(&proof));
    let (scan_b, scan_c) = (scan_b.unwrap(), scan_c.unwrap());

    assert_eq!(scan_b.claimed + scan_c.claimed, 1, "{scan_b:?} {scan_c:?}");
    assert_eq!(scan_b.lost + scan_c.lost, 1, "{scan_b:?} {scan_c:?}");
    let mut claims = recorder_b.claims();
    claims.extend(recorder_c.claims());
    claims.sort_by_key(|result| result.label());
    assert_eq!(claims, vec![ClaimResult::Lost, ClaimResult::Won]);
    wait_idle(&runner_b).await;
    wait_idle(&runner_c).await;
    let owner = fx.execution(&ctx(), &ids[0]).await.node_id;
    assert!(owner == NODE_B || owner == NODE_C, "{owner}");
}

#[tokio::test]
async fn concurrent_runs_are_bounded_by_the_semaphore() {
    let fx = Fixture::new().await;
    let limited = RunnerConfig {
        max_concurrent_runs: 2,
        ..config()
    };
    let (runner, _) = fx.runner(NODE_A, limited);
    start(&runner, &ctx()).await.unwrap();
    start(&runner, &ctx()).await.unwrap();
    wait_for_parked(&fx.spy, 2).await;

    let refused = start(&runner, &ctx()).await;
    assert!(
        matches!(refused, Err(RunnerError::AtCapacity { limit: 2 })),
        "{refused:?}"
    );
    // Refused before anything was written
    assert_eq!(fx.spy.created(), 2);

    fx.spy.open_gate();
    wait_idle(&runner).await;
    start(&runner, &ctx()).await.unwrap();
    wait_idle(&runner).await;
    assert_eq!(fx.spy.created(), 3);
}

#[tokio::test]
async fn close_refuses_starts_and_the_supervisor() {
    let fx = Fixture::new().await;
    let (runner, _) = fx.runner(NODE_A, config());
    assert!(runner.spawn_supervisor());
    assert!(
        !runner.spawn_supervisor(),
        "a second supervisor must not start"
    );

    runner.close().await;
    runner.close().await;

    let refused = start(&runner, &ctx()).await;
    assert!(
        matches!(refused, Err(RunnerError::ShuttingDown)),
        "{refused:?}"
    );
    assert_eq!(fx.spy.created(), 0);
    assert!(!runner.spawn_supervisor());
    assert!(!runner.health().supervisor_running);
}

#[tokio::test]
async fn a_scan_backs_off_after_a_storage_error_and_resets_after_a_success() {
    let fx = Fixture::new().await;
    fx.spy.fail_stale_scans.store(2, Ordering::SeqCst);
    let (runner, recorder) = fx.runner(NODE_A, config());

    run_in_virtual_time(async {
        assert!(runner.spawn_supervisor());
        let scanned = wait_until(HANG_GUARD, || async { recorder.scans().len() >= 4 }).await;
        assert!(scanned, "the supervisor did not scan four times");
        let health = runner.health();
        assert_eq!(health.consecutive_scan_failures, 0);
        assert!(health.since_last_successful_scan.is_some());
        assert!(health.supervisor_running);
    })
    .await;

    assert_eq!(
        recorder.scans()[..4],
        [
            ScanResult::Error,
            ScanResult::Error,
            ScanResult::Ok,
            ScanResult::Ok
        ]
    );
    let at = fx.spy.stale_instants.lock().unwrap().clone();
    let gap = |from: usize| at[from + 1] - at[from];
    // LOWER bounds only: the waits are 1 s then 2 s, each jittered down by at most 20 %, and
    // after a success the scan interval (10 s, jittered down to 8 s) applies again. An upper
    // bound would depend on how long the real database takes while the virtual clock runs.
    assert!(gap(0) >= Duration::from_millis(800), "{:?}", gap(0));
    assert!(gap(1) >= Duration::from_millis(1600), "{:?}", gap(1));
    assert!(gap(2) >= Duration::from_secs(8), "{:?}", gap(2));
    runner.close().await;
}

#[tokio::test]
async fn stop_aborts_joins_then_releases_each_scope_in_that_order() {
    let fx = Fixture::new().await;
    let (ctx_a, ctx_b) = (
        ctx(),
        RequestContext::new_without_auth("tenant-b".into(), "ns2".into()),
    );
    fx.save_workflow(&ctx_b).await;
    let (runner, recorder) = fx.runner(NODE_A, config());
    let mut ids = vec![
        start(&runner, &ctx_a).await.unwrap(),
        start(&runner, &ctx_a).await.unwrap(),
    ];
    ids.push(start(&runner, &ctx_b).await.unwrap());
    wait_for_parked(&fx.spy, 3).await;

    let report = runner.stop_and_release(deadline()).await;

    assert!(report.is_complete(), "{report:?}");
    assert_eq!(report.runs_stopped, 3);
    assert_eq!((report.scopes_released, report.released), (2, 3));
    // Every run task had ended (its guard logged) before the first release, and each scope
    // is released once, in scope order
    let log = fx.spy.events();
    let first_release = log.iter().position(|e| e.starts_with("release")).unwrap();
    assert_eq!(log[..first_release], ["run_finished"; 3]);
    assert_eq!(
        log[first_release..],
        ["release tenant-a/ns node-a", "release tenant-b/ns2 node-a"]
    );
    assert_eq!(recorder.outcomes(), vec![RunOutcome::Aborted; 3]);
    assert_eq!(fx.execution(&ctx_a, &ids[0]).await.node_id, "");
    assert_eq!(fx.execution(&ctx_b, &ids[2]).await.node_id, "");
    assert_eq!(runner.live_runs(), 0);
}

#[tokio::test]
async fn a_deadline_that_passes_mid_release_leaves_the_rest_of_the_scopes_owned() {
    let fx = Fixture::new().await;
    let (ctx_a, ctx_b) = (
        ctx(),
        RequestContext::new_without_auth("tenant-b".into(), "ns2".into()),
    );
    fx.save_workflow(&ctx_b).await;
    *fx.spy.hang_release_for.lock().unwrap() = Some("tenant-b".to_string());
    // The releases are a pure fake (no database call inside the virtual-time window), so the
    // paused clock can only be advanced by the release that hangs
    fx.spy.fake_releases.store(true, Ordering::SeqCst);
    let (runner, _) = fx.runner(NODE_A, config());
    start(&runner, &ctx_a).await.unwrap();
    start(&runner, &ctx_b).await.unwrap();
    wait_for_parked(&fx.spy, 2).await;

    let report = run_in_virtual_time(async {
        runner
            .stop_and_release(Instant::now() + Duration::from_secs(5))
            .await
    })
    .await;

    assert!(report.all_joined);
    assert!(!report.is_complete());
    assert_eq!((report.scopes_released, report.released), (1, 1));
    assert_eq!(
        report.unreleased_scopes,
        vec![("tenant-b".to_string(), "ns2".to_string())]
    );
    // Both releases were attempted, in scope order; tenant-b's never answered, so its
    // executions stay owned and a peer takes them after the stale threshold, as after a crash
    let releases: Vec<String> = fx
        .spy
        .events()
        .into_iter()
        .filter(|e| e.starts_with("release"))
        .collect();
    assert_eq!(
        releases,
        ["release tenant-a/ns node-a", "release tenant-b/ns2 node-a"]
    );
}

#[tokio::test]
async fn a_deadline_that_passed_before_the_join_releases_nothing() {
    let fx = Fixture::new().await;
    let (runner, _) = fx.runner(NODE_A, config());
    // Aborting a parked task ends it on the spot, so a real run cannot be made to outlive the
    // join. An entry in the live map whose guard has not run is exactly a task that has not
    // ended (a branch still writing, a task stuck in a blocking call), and its guard is the only
    // thing that removes it.
    let key = RunKey::of(&ctx(), "stuck-execution");
    let stuck = LiveRun {
        serial: 7,
        ctx: ctx(),
        handle: None,
        reason: Arc::new(OnceLock::new()),
    };
    runner.inner.lock().live.insert(key.clone(), stuck);

    // The deadline is already due when the stop begins
    let report = runner.stop_and_release(Instant::now()).await;

    assert!(!report.all_joined, "{report:?}");
    assert!(!report.is_complete());
    assert_eq!(report.runs_stopped, 1);
    assert_eq!((report.released, report.scopes_released), (0, 0));
    assert_eq!(
        report.unreleased_scopes,
        vec![("tenant-a".to_string(), "ns".to_string())]
    );
    // NO release was even attempted: a task that may still write must not lose its ownership
    assert!(
        fx.spy
            .events()
            .iter()
            .all(|event| !event.starts_with("release")),
        "{:?}",
        fx.spy.events()
    );
    // The entry is still there; the end of its task removes it
    assert_eq!(runner.live_runs(), 1);
    runner.inner.forget(&key, 7);
    assert_eq!(runner.live_runs(), 0);
}

#[tokio::test]
async fn cancel_stops_and_joins_the_run_before_it_writes_cancelled() {
    let fx = Fixture::new().await;
    let (runner, _) = fx.runner(NODE_A, config());
    let id = start(&runner, &ctx()).await.unwrap();
    wait_for_parked(&fx.spy, 1).await;

    runner.cancel(&ctx(), &id).await.unwrap();

    // The guard of the ended run logged `run_finished` (after leaving the map) before the
    // CANCELLED write was issued
    assert_eq!(fx.spy.events(), ["run_finished", "write CANCELLED"]);
    assert_eq!(fx.spy.in_flight(), 0);
}

#[tokio::test]
async fn a_cancelled_run_stays_in_the_map_until_its_task_has_ended() {
    let fx = Fixture::new().await;
    let (runner, _) = fx.runner(NODE_A, config());
    let id = start(&runner, &ctx()).await.unwrap();
    wait_for_parked(&fx.spy, 1).await;

    // `wait_until_gone` is what `cancel` waits on after the abort; a concurrent stop that takes
    // the handle first must see the same entry and wait for the same end
    let (owner, limit) = (ctx(), deadline());
    let (cancelled, report) =
        tokio::join!(runner.cancel(&owner, &id), runner.stop_and_release(limit));

    assert!(report.all_joined, "{report:?}");
    assert_eq!(runner.live_runs(), 0);
    // Whichever came first, the stop never released while the run could still write
    let log = fx.spy.events();
    let first_release = log.iter().position(|e| e.starts_with("release"));
    let finished = log.iter().position(|e| e == "run_finished").unwrap();
    assert!(first_release.map_or(true, |at| finished < at), "{log:?}");
    assert!(
        cancelled.is_ok() || matches!(cancelled, Err(WorkflowError::ConcurrentUpdate(_))),
        "{cancelled:?}"
    );
}

/// Starts `step_type` with `config` as step `parent`, parks the creation of the rows `parked`
/// (its branches or items), stops the runner and asserts that no branch outlives the run.
async fn assert_stopping_drops_the_branches(
    step_type: StepType,
    parent: &str,
    step_config: Value,
    parked: [&str; 2],
) {
    let fx = Fixture::new().await;
    fx.save_single_step("branchy", parent, step_type, step_config, &ctx())
        .await;
    *fx.spy.park_only.lock().unwrap() = Some(parked.iter().map(|id| id.to_string()).collect());
    let (runner, _) = fx.runner(NODE_A, config());
    let id = runner
        .start(&ctx(), "branchy", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    // Both branches are inside the run, each waiting for its row
    wait_for_parked(&fx.spy, 2).await;
    assert_eq!(fx.spy.in_flight(), 2);

    let report = runner.stop_and_release(deadline()).await;

    assert!(report.is_complete(), "{report:?}");
    // The join of the run task proves it: no branch future is left that could write a row
    assert_eq!(fx.spy.in_flight(), 0, "a branch outlived its run");
    fx.spy.open_gate();
    let rows = fx
        .storage
        .get_step_execution_history(&ctx(), &id, CursorPageRequest::first(50))
        .await
        .unwrap();
    let steps: Vec<_> = rows.items.iter().map(|row| row.step_id.as_str()).collect();
    assert_eq!(
        steps,
        [parent],
        "only the parent has a row, no branch wrote one"
    );
}

#[tokio::test]
async fn the_branches_of_a_stopped_parallel_run_are_dropped_with_the_run() {
    let branches = json!({"branches": [
        {"id": "a", "action": "succeed"},
        {"id": "b", "action": "succeed"}
    ]});
    assert_stopping_drops_the_branches(StepType::StepTypeParallel, "p", branches, ["a", "b"]).await;
}

#[tokio::test]
async fn the_items_of_a_stopped_map_run_are_dropped_with_the_run() {
    let items = json!({"items": [1, 2], "max_concurrency": 2, "iterator": {"action": "succeed"}});
    assert_stopping_drops_the_branches(StepType::StepTypeMap, "m", items, ["m-item-0", "m-item-1"])
        .await;
}

#[tokio::test]
async fn the_branches_of_a_parallel_step_are_in_flight_together() {
    let fx = Fixture::new().await;
    let branches = json!({"branches": [
        {"id": "a", "action": "succeed"},
        {"id": "b", "action": "succeed"},
        {"id": "c", "action": "succeed"}
    ]});
    fx.save_single_step("par3", "p", StepType::StepTypeParallel, branches, &ctx())
        .await;
    *fx.spy.park_only.lock().unwrap() = Some(vec!["a".into(), "b".into(), "c".into()]);
    let (runner, _) = fx.runner(NODE_A, config());
    let id = runner
        .start(&ctx(), "par3", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    // Run one after the other the branches could never be parked together: the wait below
    // would hit its hang guard
    wait_for_parked(&fx.spy, 3).await;
    assert_eq!(fx.spy.peak_in_flight(), 3);

    fx.spy.open_gate();
    wait_idle(&runner).await;
    let stored = fx.execution(&ctx(), &id).await;
    assert_eq!(
        stored.status,
        ExecutionStatus::ExecutionStatusCompleted as i32
    );
}

#[tokio::test]
async fn a_map_step_runs_at_most_max_concurrency_items_at_once() {
    let fx = Fixture::new().await;
    let items: Vec<u32> = (1..=10).collect();
    let map = json!({"items": items, "max_concurrency": 3, "iterator": {"action": "succeed"}});
    fx.save_single_step("map10", "m", StepType::StepTypeMap, map, &ctx())
        .await;
    let item_ids: Vec<String> = (0..10).map(|n| format!("m-item-{n}")).collect();
    *fx.spy.park_only.lock().unwrap() = Some(item_ids);
    let (runner, _) = fx.runner(NODE_A, config());
    let id = runner
        .start(&ctx(), "map10", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    // The first batch of three is parked together, and nothing past it can start while it waits
    wait_for_parked(&fx.spy, 3).await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert_eq!((fx.spy.parked(), fx.spy.in_flight()), (3, 3));

    fx.spy.open_gate();
    wait_idle(&runner).await;
    assert_eq!(fx.spy.parked(), 10, "every item ran");
    assert_eq!(
        fx.spy.peak_in_flight(),
        3,
        "never more than max_concurrency at once"
    );
    let stored = fx.execution(&ctx(), &id).await;
    assert_eq!(
        stored.status,
        ExecutionStatus::ExecutionStatusCompleted as i32
    );
}

#[tokio::test]
async fn a_scan_after_close_claims_nothing() {
    let fx = Fixture::new().await;
    fx.stale_executions(&ctx(), 2).await;
    let (runner, recorder) = fx.runner(NODE_B, config());
    runner.close().await;

    let summary = runner.scan_once(&proof()).await.unwrap();

    assert_eq!(summary, ScanSummary::default());
    assert!(
        fx.spy.stale_requests().is_empty(),
        "a closed runner must not even read the stale set"
    );
    assert!(recorder.claims().is_empty());
}

#[tokio::test]
async fn a_resume_that_panics_is_failed_and_counted_by_its_claim() {
    let fx = Fixture::new().await;
    let ids = fx.stale_executions(&ctx(), 1).await;
    fx.spy.panic_history.store(true, Ordering::SeqCst);
    let (runner, recorder) = fx.runner(NODE_B, config());

    let first = runner.scan_once(&proof()).await.unwrap();
    assert_eq!(first.claimed, 1, "{first:?}");
    wait_idle(&runner).await;

    // A panic is `failed` (decision: not `aborted`); the claim that started it was counted and
    // backed the execution off, so it is not listed again at once
    assert_eq!(recorder.outcomes(), vec![RunOutcome::Failed]);
    let row = fx.execution(&ctx(), &ids[0]).await;
    assert_eq!(row.resume_attempts, 1);
    assert!(row.not_before.is_some());
}

#[tokio::test]
async fn a_poison_resume_is_left_alone_while_backed_off_and_a_restarted_runner_remembers() {
    let fx = Fixture::new().await;
    let ids = fx.stale_executions(&ctx(), 1).await;
    fx.spy.fail_history.store(true, Ordering::SeqCst);
    let (runner, _) = fx.runner(NODE_B, config());

    let first = runner.scan_once(&proof()).await.unwrap();
    assert_eq!(first.claimed, 1, "{first:?}");
    wait_idle(&runner).await;
    assert_eq!(fx.execution(&ctx(), &ids[0]).await.resume_attempts, 1);

    // Stale again (31 s silent against the 30 s threshold) but inside its backoff (>= 240 s):
    // the storage does not list it, for the old runner and for a new one on the same storage
    fx.age(&ids[0], 31).await;
    let (restarted, recorder) = fx.runner(NODE_C, config());
    for scanner in [&runner, &restarted] {
        let summary = scanner.scan_once(&proof()).await.unwrap();
        assert_eq!(
            (summary.claimed, summary.lost, summary.exhausted),
            (0, 0, 0),
            "{summary:?}"
        );
    }
    assert!(recorder.claims().is_empty());

    // Once the backoff passed the new runner takes it over, and the count goes on from 1
    fx.age(&ids[0], 400).await;
    let third = restarted.scan_once(&proof()).await.unwrap();
    assert_eq!(third.claimed, 1, "{third:?}");
    wait_idle(&restarted).await;
    assert_eq!(fx.execution(&ctx(), &ids[0]).await.resume_attempts, 2);
}

#[tokio::test]
async fn an_execution_taken_over_max_resume_attempts_times_is_failed_with_a_reason() {
    let fx = Fixture::new().await;
    let ids = fx.stale_executions(&ctx(), 1).await;
    fx.spy.fail_history.store(true, Ordering::SeqCst);
    let two = RunnerConfig {
        max_resume_attempts: 2,
        ..config()
    };
    let (runner, recorder) = fx.runner(NODE_B, two);

    for attempt in 1..=2 {
        let summary = runner.scan_once(&proof()).await.unwrap();
        assert_eq!(summary.claimed, 1, "attempt {attempt}: {summary:?}");
        wait_idle(&runner).await;
        // Past the longest wait of the first two takeovers (300 s and 600 s)
        fx.age(&ids[0], 1_000).await;
    }
    let last = runner.scan_once(&proof()).await.unwrap();

    assert_eq!((last.claimed, last.exhausted), (0, 1), "{last:?}");
    let row = fx.execution(&ctx(), &ids[0]).await;
    assert_eq!(
        row.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert!(
        row.error.starts_with("exceeded 2 resume attempts: "),
        "{}",
        row.error
    );
    assert_eq!(
        recorder.claims(),
        vec![ClaimResult::Won, ClaimResult::Won, ClaimResult::Exhausted]
    );
    assert_eq!(recorder.exhausted.lock().unwrap().clone(), vec![labels()]);
    // Final: never listed or claimed again, by this runner or any other
    let again = runner.scan_once(&proof()).await.unwrap();
    assert_eq!(
        (again.claimed, again.exhausted, again.pages),
        (0, 0, 1),
        "{again:?}"
    );
}

#[tokio::test]
async fn a_manual_resume_counts_its_claim_and_fails_an_exhausted_execution() {
    let fx = Fixture::new().await;
    let ids = fx.stale_executions(&ctx(), 1).await;
    fx.spy.fail_history.store(true, Ordering::SeqCst);
    let one = RunnerConfig {
        max_resume_attempts: 1,
        ..config()
    };
    let (runner, first) = fx.runner(NODE_B, one.clone());
    let (other, recorder) = fx.runner(NODE_C, one);

    runner.resume(&ctx(), &ids[0]).await.unwrap();
    wait_idle(&runner).await;
    assert_eq!(fx.execution(&ctx(), &ids[0]).await.resume_attempts, 1);
    // A manual resume records its claim result like the scan does (one place: `Inner::claim`)
    assert_eq!(first.claims(), vec![ClaimResult::Won]);
    // Backed off: another node's manual resume loses the claim like its scan would
    fx.age(&ids[0], 31).await;
    let early = other.resume(&ctx(), &ids[0]).await;
    assert!(
        matches!(
            early,
            Err(RunnerError::Workflow(WorkflowError::ConcurrentUpdate(_)))
        ),
        "{early:?}"
    );
    assert_eq!(recorder.claims(), vec![ClaimResult::Lost]);

    fx.age(&ids[0], 400).await;
    let exhausted = other.resume(&ctx(), &ids[0]).await;
    assert!(
        matches!(
            exhausted,
            Err(RunnerError::Workflow(WorkflowError::Execution(_)))
        ),
        "{exhausted:?}"
    );
    let row = fx.execution(&ctx(), &ids[0]).await;
    assert_eq!(
        row.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!(
        recorder.claims(),
        vec![ClaimResult::Lost, ClaimResult::Exhausted]
    );
    // The scope is admitted before the metric is reported: the label is the real scope, not `other`
    assert_eq!(recorder.exhausted.lock().unwrap().clone(), vec![labels()]);
}

#[tokio::test]
async fn the_scan_claims_a_stale_row_of_another_tenant_with_that_rows_own_context() {
    let fx = Fixture::new().await;
    let other = RequestContext::new_without_auth("tenant-b".into(), "ns-b".into());
    fx.save_workflow(&other).await;
    let ids = fx.stale_executions(&other, 1).await;
    let (runner, recorder) = fx.runner(NODE_B, config());

    let summary = runner.scan_once(&proof()).await.unwrap();

    // The scan (system scope) found the row of tenant-b and claimed it as tenant-b: a claim made
    // with any other context would be NotFound, counted lost
    assert_eq!(
        (summary.claimed, summary.lost, summary.errors),
        (1, 0, 0),
        "{summary:?}"
    );
    assert_eq!(recorder.claims(), vec![ClaimResult::Won]);
    let row = fx.execution(&other, &ids[0]).await;
    assert_eq!((row.node_id.as_str(), row.resume_attempts), (NODE_B, 1));
    // The run belongs to tenant-b's scope; tenant-a sees nothing of it
    let foreign = fx.storage.get_execution(&ctx(), &ids[0]).await;
    assert!(
        matches!(foreign, Err(WorkflowError::NotFound(_))),
        "{foreign:?}"
    );
    wait_for_parked(&fx.spy, 1).await;
    let status = runner.status(&other, &ids[0]).await.unwrap();
    assert!(status.running_here);
    fx.spy.open_gate();
    wait_idle(&runner).await;
}

#[test]
fn an_exhaustion_reason_is_cut_on_a_char_boundary_and_never_holds_a_nul() {
    let max = crate::storage::MAX_FAILURE_REASON_LEN;
    // Three-byte characters never fit the limit exactly, so the cut must step back
    let long = "\u{20AC}".repeat(max);
    let reason = supervisor::exhaustion_reason(5, &long);
    assert!(
        reason.len() <= max && reason.starts_with("exceeded 5 resume attempts: "),
        "{}",
        reason.len()
    );
    assert!(reason.chars().all(|c| c == '\u{20AC}' || c.is_ascii()));
    // A NUL byte (which PostgreSQL cannot store) is replaced, and the storage accepts the result
    let with_nul = supervisor::exhaustion_reason(2, "boom\0after");
    assert_eq!(with_nul, "exceeded 2 resume attempts: boom\u{FFFD}after");
    let decision = ClaimDecision::Exhausted {
        expected_attempts: 2,
        reason: &with_nul,
    };
    assert!(crate::storage::require_claim_decision(&decision).is_ok());
}

#[test]
fn a_row_that_never_recorded_an_error_gets_the_fixed_phrase() {
    assert_eq!(
        supervisor::exhaustion_reason(3, ""),
        "exceeded 3 resume attempts: the execution did not complete after being resumed"
    );
}

#[tokio::test]
async fn a_run_that_outlives_its_backoff_resets_the_count_with_its_next_heartbeat() {
    let fx = Fixture::new().await;
    let ids = fx.stale_executions(&ctx(), 1).await;
    let (runner, _) = fx.runner(NODE_B, config());

    run_in_virtual_time(async {
        let summary = runner.scan_once(&proof()).await.unwrap();
        assert_eq!(summary.claimed, 1, "{summary:?}");
        wait_for_parked(&fx.spy, 1).await;
        assert_eq!(fx.execution(&ctx(), &ids[0]).await.resume_attempts, 1);

        // The run is still alive after the backoff (the row is aged past it): the next beat
        // zeroes the count and clears the backoff
        fx.age(&ids[0], 400).await;
        let reset = wait_until(HANG_GUARD, || async {
            let row = fx.execution(&ctx(), &ids[0]).await;
            row.resume_attempts == 0 && row.not_before.is_none()
        })
        .await;
        assert!(reset, "the heartbeat did not reset the count");
    })
    .await;
}

#[test]
fn the_resume_delay_follows_the_formula_within_the_jitter_bounds() {
    let config = RunnerConfig {
        resume_backoff_initial: Duration::from_secs(10),
        resume_backoff_max: Duration::from_secs(100),
        ..RunnerConfig::default()
    };
    for attempts_before in 0..8u32 {
        let cap = (10u64 << attempts_before).min(100);
        for _ in 0..200 {
            let delay = supervisor::resume_delay_secs(&config, attempts_before);
            // 20 % jitter downwards, rounded up to whole seconds
            assert!(
                delay >= cap * 8 / 10 && delay <= cap,
                "attempt {attempts_before}: {delay} vs {cap}"
            );
        }
    }
    // A count at the type's limit saturates instead of overflowing, and gives the cap
    for _ in 0..200 {
        let delay = supervisor::resume_delay_secs(&config, u32::MAX);
        assert!((80..=100).contains(&delay), "u32::MAX attempts: {delay}");
    }
    // The storage refuses a delay under one second: the smallest policy still gives one
    let tiny = RunnerConfig {
        resume_backoff_initial: Duration::from_secs(1),
        resume_backoff_max: Duration::from_secs(1),
        ..RunnerConfig::default()
    };
    assert!((0..200).all(|_| supervisor::resume_delay_secs(&tiny, 3) == 1));
}

#[tokio::test]
async fn a_resume_is_a_live_run_the_stop_joins_and_a_second_resume_of_it_is_refused() {
    let fx = Fixture::new().await;
    let ids = fx.stale_executions(&ctx(), 1).await;
    let (runner, _) = fx.runner(NODE_B, config());

    runner.resume(&ctx(), &ids[0]).await.unwrap();
    wait_for_parked(&fx.spy, 1).await;
    let again = runner.resume(&ctx(), &ids[0]).await;
    assert!(
        matches!(
            again,
            Err(RunnerError::Workflow(WorkflowError::ConcurrentUpdate(_)))
        ),
        "{again:?}"
    );
    assert_eq!(runner.live_runs(), 1);

    // The resume is a live run: the stop aborts, joins and releases it
    let report = runner.stop_and_release(deadline()).await;
    assert!(report.is_complete(), "{report:?}");
    assert_eq!((report.runs_stopped, report.released), (1, 1));
    let closed = runner.resume(&ctx(), &ids[0]).await;
    assert!(
        matches!(closed, Err(RunnerError::ShuttingDown)),
        "{closed:?}"
    );
}

#[tokio::test]
async fn resuming_an_execution_this_node_already_finished_is_refused_and_leaves_it_untouched() {
    let fx = Fixture::new().await;
    fx.spy.open_gate();
    let (runner, recorder) = fx.runner(NODE_A, config());
    let id = start(&runner, &ctx()).await.unwrap();
    wait_idle(&runner).await;
    let finished = fx.execution(&ctx(), &id).await;
    assert_eq!(
        finished.status,
        ExecutionStatus::ExecutionStatusCompleted as i32
    );
    let history = CursorPageRequest::first(50);
    let rows_before = fx
        .storage
        .get_step_execution_history(&ctx(), &id, history.clone())
        .await
        .unwrap();

    // The node owns the execution (a finished row keeps its node), so no claim is made; the
    // resume is accepted and detached, and the EXECUTOR refuses the final execution
    runner.resume(&ctx(), &id).await.unwrap();
    wait_idle(&runner).await;

    assert_eq!(
        recorder.outcomes(),
        vec![RunOutcome::Completed, RunOutcome::Failed]
    );
    let after = fx.execution(&ctx(), &id).await;
    assert_eq!(after.status, finished.status);
    assert_eq!(after.output, finished.output);
    let rows_after = fx
        .storage
        .get_step_execution_history(&ctx(), &id, history)
        .await
        .unwrap();
    assert_eq!(
        rows_after.items, rows_before.items,
        "the refused resume wrote a row"
    );
    // No claim was made, so nothing was counted
    assert_eq!(after.resume_attempts, 0);
}

#[tokio::test]
async fn the_drain_lets_a_run_finish_before_anything_is_aborted() {
    let fx = Fixture::new().await;
    let draining = RunnerConfig {
        drain: Duration::from_secs(10),
        ..config()
    };
    let (runner, recorder) = fx.runner(NODE_A, draining);
    start(&runner, &ctx()).await.unwrap();
    wait_for_parked(&fx.spy, 1).await;

    let (report, ()) = run_in_virtual_time(async {
        tokio::join!(
            runner.stop_and_release(Instant::now() + Duration::from_secs(60)),
            async { fx.spy.open_gate() }
        )
    })
    .await;

    assert_eq!(report.runs_stopped, 0, "{report:?}");
    assert_eq!(recorder.outcomes(), vec![RunOutcome::Completed]);
}

#[tokio::test]
async fn the_drain_is_bounded_and_then_the_runs_are_aborted() {
    let fx = Fixture::new().await;
    let draining = RunnerConfig {
        drain: Duration::from_secs(10),
        ..config()
    };
    // A real database call inside the paused window lets the clock jump to the deadline, which
    // times the release out; the real release is covered by the tests that stop under no clock
    fx.spy.fake_releases.store(true, Ordering::SeqCst);
    let (runner, recorder) = fx.runner(NODE_A, draining);
    start(&runner, &ctx()).await.unwrap();
    wait_for_parked(&fx.spy, 1).await;

    let (report, waited) = run_in_virtual_time(async {
        let begun = Instant::now();
        let report = runner
            .stop_and_release(begun + Duration::from_secs(60))
            .await;
        (report, begun.elapsed())
    })
    .await;

    assert!(waited >= Duration::from_secs(10), "{waited:?}");
    assert!(waited < Duration::from_secs(60), "{waited:?}");
    assert_eq!((report.runs_stopped, report.released), (1, 1));
    assert!(report.is_complete(), "{report:?}");
    assert_eq!(recorder.outcomes(), vec![RunOutcome::Aborted]);
}

#[tokio::test]
async fn another_tenant_cannot_cancel_or_see_an_execution() {
    let fx = Fixture::new().await;
    let (runner, _) = fx.runner(NODE_A, config());
    let id = start(&runner, &ctx()).await.unwrap();
    wait_for_parked(&fx.spy, 1).await;
    let foreign = RequestContext::new_without_auth("tenant-b".into(), "ns".into());
    let other_namespace = RequestContext::new_without_auth("tenant-a".into(), "other".into());

    for stranger in [&foreign, &other_namespace] {
        let cancel = runner.cancel(stranger, &id).await;
        assert!(
            matches!(cancel, Err(WorkflowError::NotFound(_))),
            "{cancel:?}"
        );
        let status = runner.status(stranger, &id).await;
        assert!(
            matches!(status, Err(WorkflowError::NotFound(_))),
            "{:?}",
            status.err()
        );
    }

    // The run is untouched
    assert_eq!(runner.live_runs(), 1);
    let status = runner.status(&ctx(), &id).await.unwrap();
    assert!(status.running_here);
    assert_eq!(
        status.execution.status,
        ExecutionStatus::ExecutionStatusRunning as i32
    );

    // The owner can: the task is joined before CANCELLED is written
    runner.cancel(&ctx(), &id).await.unwrap();
    assert_eq!(runner.live_runs(), 0);
    let stored = fx.execution(&ctx(), &id).await;
    assert_eq!(
        stored.status,
        ExecutionStatus::ExecutionStatusCancelled as i32
    );
}

#[tokio::test]
async fn claims_are_capped_by_free_resume_capacity() {
    let fx = Fixture::new().await;
    fx.stale_executions(&ctx(), 3).await;
    let limited = RunnerConfig {
        max_concurrent_resumes: 2,
        ..config()
    };
    let (runner, recorder) = fx.runner(NODE_B, limited);

    let summary = runner.scan_once(&proof()).await.unwrap();

    // The scan asked for as many rows as it had capacity for and claimed exactly those
    assert_eq!(summary.claimed, 2, "{summary:?}");
    assert_eq!(fx.spy.stale_requests()[0].0, 2);
    assert_eq!(recorder.claims(), vec![ClaimResult::Won; 2]);
    // The third row stays stale for other nodes
    let proof = proof();
    let running = vec![ExecutionStatus::ExecutionStatusRunning];
    let left = fx
        .storage
        .list_stale_executions(&proof, None, 30, running, CursorPageRequest::first(10))
        .await
        .unwrap();
    assert_eq!(left.items.len(), 1);
    // With the capacity used up the next scan reads nothing at all
    let calls = fx.spy.stale_requests().len();
    let again = runner.scan_once(&proof).await.unwrap();
    assert!(again.no_capacity);
    assert_eq!(fx.spy.stale_requests().len(), calls);
}

#[tokio::test]
async fn a_paged_scan_follows_the_cursor_while_capacity_remains() {
    let fx = Fixture::new().await;
    fx.stale_executions(&ctx(), 3).await;
    fx.spy.open_gate();
    // A backend that serves one row per page, with a cursor
    *fx.spy.stale_page_cap.lock().unwrap() = Some(1);
    let (runner, _) = fx.runner(NODE_B, config());

    let summary = runner.scan_once(&proof()).await.unwrap();

    assert_eq!((summary.pages, summary.claimed), (3, 3), "{summary:?}");
    let requests = fx.spy.stale_requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].1.is_none());
    assert!(requests[1].1.is_some() && requests[2].1.is_some());
    wait_idle(&runner).await;
}

#[tokio::test]
async fn metrics_labels_stay_bounded_and_never_carry_an_execution_id() {
    let fx = Fixture::new().await;
    fx.spy.open_gate();
    let (runner, recorder) = fx.runner(NODE_A, config());
    let tenant = "tenant-m";
    let spread = plexspaces_actor::MAX_SCOPES_PER_TENANT + 6;
    let mut ids = Vec::new();
    for n in 0..spread {
        let scope = RequestContext::new_without_auth(tenant.into(), format!("ns{n}"));
        fx.save_workflow(&scope).await;
        ids.push(start(&runner, &scope).await.unwrap());
    }
    wait_idle(&runner).await;

    let finished = recorder.finished.lock().unwrap().clone();
    assert_eq!(finished.len(), spread);
    let mut namespaces: Vec<String> = finished.iter().map(|(s, _)| s.namespace.clone()).collect();
    namespaces.sort();
    namespaces.dedup();
    // The scopes beyond the per-tenant cap share one label value
    assert_eq!(
        namespaces.len(),
        plexspaces_actor::MAX_SCOPES_PER_TENANT + 1
    );
    assert!(namespaces
        .iter()
        .any(|namespace| namespace == OTHER_SCOPE_LABEL));
    let overflow = finished
        .iter()
        .filter(|(s, _)| s.namespace == OTHER_SCOPE_LABEL)
        .count();
    assert_eq!(overflow, spread - plexspaces_actor::MAX_SCOPES_PER_TENANT);
    // The tenant is never replaced and no label carries any part of an execution id
    for (scope, _) in &finished {
        // Past the cap the whole scope (tenant included) is folded into the "other" label
        assert!(
            scope.tenant_id == tenant || scope.tenant_id == OTHER_SCOPE_LABEL,
            "{scope:?}"
        );
        let carries_an_id = |label: &str| ids.iter().any(|id| label.contains(id.as_str()));
        assert!(
            !carries_an_id(&scope.tenant_id) && !carries_an_id(&scope.namespace),
            "{scope:?}"
        );
    }
}

#[tokio::test]
async fn a_hand_built_invalid_configuration_is_refused_when_the_runner_is_built() {
    let broken = RunnerConfig {
        heartbeat_interval: Duration::from_secs(300),
        ..RunnerConfig::default()
    };
    let fx = Fixture::new().await;
    let built = WorkflowRunner::new(
        fx.storage.clone(),
        Arc::new(crate::simulated::SimulatedStepDispatcher),
        NODE_A,
        Arc::new(ManualClock::new()),
        broken,
    );
    assert!(matches!(built, Err(WorkflowError::Storage(_))));
}
