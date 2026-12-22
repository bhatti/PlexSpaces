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

//! The heartbeat of an execution a node owns
//!
//! Recovery nominates an execution as stale when its owner stopped refreshing the heartbeat.
//! [`ExecutionHeartbeat`] makes the executor refresh it for as long as the execution runs, and
//! tells the executor when the node no longer owns the execution, so that a node that was
//! displaced stops running steps instead of racing the node that took over.
//!
//! The executor runs `ExecutionHeartbeat::keep_alive` as a task of its own (`HeartbeatTask`)
//! next to the walk of the steps. The task is owned by the run: the run aborts and joins it when
//! it ends, and aborts it when the run is dropped, so it cannot keep a dead execution looking
//! alive. A step that computes or blocks inside one poll of the run's future cannot starve it,
//! because it ticks on another task of the runtime. When the task finds the claim lost it
//! reports through a channel the run selects on, and the run stops with that error.
//!
//! ## Design decisions
//! - **Ticks come from tokio's timer, the injected [`Clock`] measures.** `Clock` only reads
//!   wall time (it has no sleep), so the interval is a tokio interval, which tests drive with
//!   paused time. The clock stamps the last successful beat, so that a warning says how long
//!   the execution has been silent, which is what an operator compares to the stale
//!   threshold.
//! - **Which failures end the run.** `ConcurrentUpdate` from the storage means the execution
//!   is owned by another node (or by none): the claim is lost and the run stops with that
//!   error. `NotFound` and `PermissionDenied` mean the execution is gone or out of scope and
//!   also end the run. Anything else (a storage hiccup) is logged at warn level and tried
//!   again at the next tick: one failed beat must not kill a healthy run, and if the outage
//!   lasts, recovery will claim the execution and the next beat reports `ConcurrentUpdate`.
//! - **A bounded interval.** The interval is clamped to
//!   [`MIN_HEARTBEAT_INTERVAL`]..=[`MAX_HEARTBEAT_INTERVAL`]: a zero interval would hammer
//!   the storage and an hour-long one is longer than any sensible stale threshold. It should
//!   be well below the stale threshold recovery uses (a third is a common choice).
//!   Rejected: refusing out-of-range values with an error (a constructor that can fail for
//!   a tuning knob only moves the failure to startup).
//! - **A task of its own, not a future in the run's `select!`.** The branches of a parallel or
//!   map step run inside the run's future, so a branch that does not yield stalls the whole
//!   future; a heartbeat polled there would stall with it and a peer would claim a live run.
//!   Rejected: polling the heartbeat in the run's `select!` (starved by exactly that case) and
//!   running the branches on spawned tasks (then the join of the run proves nothing about the
//!   branches). The heartbeat task only writes the heartbeat, so it cannot change step records.
//! - **The task ends with the run, and the runner can wait for it.** Normal end: the run aborts
//!   the task and awaits it. Drop or abort of the run: the guard aborts the task (a destructor
//!   cannot await). The runner hands the heartbeat a lease it keeps for as long as the task
//!   lives (`ExecutionHeartbeat::holding`), so a run stays in the runner's live map until the
//!   task is gone and "nothing writes after release" holds for the heartbeat too.
//! - **Ownership is proven before the first step**: the executor beats ONCE right before it
//!   reads the history (`ExecutionHeartbeat::prove_ownership`) and then every interval. A
//!   node that lost the execution stops before it writes anything.
//!
//! ## Limits of the fence (read before relying on it)
//! - **The zombie window.** A displaced node learns about it at its next beat, so it can keep
//!   running for up to one interval plus one database call after the takeover. What it may
//!   write in that window is bounded by the storage, not by this type: a step row it created
//!   is closed by the new owner's resume, and its late `complete_step_execution` and final
//!   status writes are refused (`ConcurrentUpdate`, compare-and-set on the step and execution
//!   status), so it cannot overwrite the new owner's rows. Its side effects (what a step
//!   does outside the storage) are NOT fenced: steps must be idempotent (at-least-once).
//! - **The interval must be well below the stale threshold** recovery uses (a third is the
//!   rule of the example): if a beat can be later than the threshold, a live run is claimed
//!   away from under itself.
//! - **Resolution of the clock the storage uses.** SQLite stamps the heartbeat with
//!   `CURRENT_TIMESTAMP` (whole seconds) and `claim_stale_execution` compares with a strict
//!   `>`; a threshold or interval under a few seconds is therefore only as exact as one
//!   second on SQLite. PostgreSQL and DynamoDB are exact enough for any sensible setting.
//! - **Starvation of the runtime.** The beat is a task of the runtime, so a step that blocks a
//!   worker thread keeps the beat running on another worker. On a current-thread runtime, or
//!   when every worker is blocked, nothing runs and the beats stop with it. A blocking or
//!   panicking branch still affects the whole run (the branches share the run's future).
//! - **A lost claim is expected, not a failure.** `ConcurrentUpdate` from a beat means another
//!   node took the execution (or the node released it); the run stops and returns that error.
//!   Callers log it at warn level and move on.
//! - **`release_ownership` only after the owner's runs have stopped** (or been awaited): see
//!   [`WorkflowStorage::release_ownership`]. It releases RUNNING executions only; a PENDING
//!   one waits out the stale threshold.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::Clock;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tracing::instrument::WithSubscriber;

use crate::storage::WorkflowStorage;
use crate::types::WorkflowError;

/// The heartbeat interval used unless another one is configured.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// The shortest heartbeat interval; shorter values are raised to it.
pub const MIN_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);

/// The longest heartbeat interval; longer values are lowered to it.
pub const MAX_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3600);

/// Refreshes the heartbeat of an execution on behalf of the node that owns it.
///
/// # Examples
/// ```
/// use std::sync::Arc;
/// use std::time::Duration;
/// use plexspaces_workflow::{ExecutionHeartbeat, SystemClock};
///
/// let heartbeat = ExecutionHeartbeat::new("node-1", Arc::new(SystemClock))
///     .with_interval(Duration::from_secs(10));
/// assert_eq!(heartbeat.interval(), Duration::from_secs(10));
/// ```
#[derive(Clone)]
pub struct ExecutionHeartbeat {
    node_id: String,
    interval: Duration,
    clock: Arc<dyn Clock>,
    /// Kept alive by every [`HeartbeatTask`] started from this heartbeat, for as long as the
    /// task lives (see [`Self::holding`]).
    lease: Option<Arc<dyn Send + Sync>>,
}

impl ExecutionHeartbeat {
    /// A heartbeat for `node_id` with the default interval.
    pub fn new(node_id: impl Into<String>, clock: Arc<dyn Clock>) -> Self {
        Self {
            node_id: node_id.into(),
            interval: DEFAULT_HEARTBEAT_INTERVAL,
            clock,
            lease: None,
        }
    }

    /// The same heartbeat, whose tasks hold `lease` until they have really ended (also when
    /// aborted by a dropped run, which cannot await them). The runner passes the lease that
    /// keeps a run in its live map, so the map entry outlives the heartbeat task.
    /// Rejected: a join handle handed back to the runner (a run dropped by an abort has no
    /// caller to hand it to).
    pub(crate) fn holding(mut self, lease: Arc<dyn Send + Sync>) -> Self {
        self.lease = Some(lease);
        self
    }

    /// The same heartbeat with `interval`, clamped to the bounds documented on the module.
    ///
    /// The interval must be well below the stale threshold recovery uses (a third of it at
    /// most): a displaced run can still write for up to one interval plus one database call
    /// (the zombie window), and a live run whose beats come later than the threshold is
    /// claimed away from under itself. The clamp does not know the threshold; whoever derives
    /// the interval from it must check the relation (the example's recovery service does).
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval.clamp(MIN_HEARTBEAT_INTERVAL, MAX_HEARTBEAT_INTERVAL);
        self
    }

    /// The node the executions are heartbeated for.
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// The time between two heartbeats.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Proves, before the first step runs, that this node owns `execution_id`: one beat right
    /// now. The executor calls it before it touches the history, so a node that is not (or no
    /// longer) the owner stops before it writes a single row, instead of one interval later.
    ///
    /// Returns the time of the last good beat (the clock reading when the beat succeeded, or
    /// the one taken before it if it failed in a way worth retrying), which [`Self::keep_alive`]
    /// continues from.
    ///
    /// # Errors
    /// `ConcurrentUpdate` if another node (or none) owns the execution, `NotFound` or
    /// `PermissionDenied` if it is gone or out of scope. A storage error is logged and the run
    /// goes on (as for every later beat); the next beat then decides.
    pub(crate) async fn prove_ownership(
        &self,
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<i64, WorkflowError> {
        let mut last_beat_ms = self.clock.now_ms();
        self.beat(storage, ctx, execution_id, &mut last_beat_ms)
            .await?;
        Ok(last_beat_ms)
    }

    /// Refreshes the heartbeat of `execution_id` every interval until the node no longer owns
    /// it, and returns why. It never returns while the claim holds: it runs in a
    /// [`HeartbeatTask`] that the run aborts when it ends.
    ///
    /// The first beat is one interval after the call: the ownership proof
    /// ([`Self::prove_ownership`], whose result is `last_beat_ms`) beat just before the run
    /// started.
    pub(crate) async fn keep_alive(
        &self,
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        mut last_beat_ms: i64,
    ) -> WorkflowError {
        let mut ticks = interval_at(Instant::now() + self.interval, self.interval);
        // A beat that ran late is not made up for with a burst of beats
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if let Err(lost) = self
                .beat(storage, ctx, execution_id, &mut last_beat_ms)
                .await
            {
                return lost;
            }
        }
    }

    /// One beat. `Ok` if the heartbeat was refreshed or failed in a way worth retrying (logged
    /// at warn level with the time since the last good beat, `last_beat_ms`); `Err` when the
    /// run must stop (see the module documentation).
    async fn beat(
        &self,
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        last_beat_ms: &mut i64,
    ) -> Result<(), WorkflowError> {
        match storage
            .update_heartbeat(ctx, execution_id, &self.node_id)
            .await
        {
            Ok(()) => {
                *last_beat_ms = self.clock.now_ms();
                Ok(())
            }
            Err(error @ WorkflowError::ConcurrentUpdate(_)) => {
                // Expected when another node took the execution over: not a failure
                tracing::warn!(
                    tenant_id = %ctx.tenant_id(),
                    namespace = %ctx.namespace(),
                    execution_id = %execution_id,
                    node_id = %self.node_id,
                    %error,
                    "The execution is no longer owned by this node; stopping it"
                );
                Err(error)
            }
            Err(error @ (WorkflowError::NotFound(_) | WorkflowError::PermissionDenied)) => {
                Err(error)
            }
            Err(error) => {
                tracing::warn!(
                    tenant_id = %ctx.tenant_id(),
                    namespace = %ctx.namespace(),
                    execution_id = %execution_id,
                    node_id = %self.node_id,
                    silent_ms = self.clock.now_ms().saturating_sub(*last_beat_ms),
                    %error,
                    "Heartbeat failed; trying again at the next interval"
                );
                Ok(())
            }
        }
    }
}

/// The keep-alive of one run, as a task of its own that the run owns.
///
/// The task ends when the run ends: [`Self::stop`] aborts it and waits until it is gone, and
/// dropping the value aborts it. It reports a lost claim through [`Self::lost`].
pub(crate) struct HeartbeatTask {
    /// `None` once stopped.
    handle: Option<JoinHandle<()>>,
    lost: oneshot::Receiver<WorkflowError>,
}

impl HeartbeatTask {
    /// Starts the keep-alive of `execution_id`; `last_beat_ms` is the time of the ownership
    /// proof that preceded the run.
    pub(crate) fn spawn(
        heartbeat: &ExecutionHeartbeat,
        storage: &Arc<dyn WorkflowStorage>,
        ctx: &RequestContext,
        execution_id: &str,
        last_beat_ms: i64,
    ) -> Self {
        let (heartbeat, storage) = (heartbeat.clone(), storage.clone());
        let (ctx, execution_id) = (ctx.clone(), execution_id.to_string());
        let (report, lost) = oneshot::channel();
        let keep_alive = async move {
            let error = heartbeat
                .keep_alive(&storage, &ctx, &execution_id, last_beat_ms)
                .await;
            // The receiver is gone when the run ended first: nobody is waiting for the news
            let _ = report.send(error);
        };
        // The task logs to the subscriber the run logs to, also when that one is scoped to the
        // run (a spawned task would otherwise fall back to the global default)
        let handle = tokio::spawn(keep_alive.with_current_subscriber());
        Self {
            handle: Some(handle),
            lost,
        }
    }

    /// Resolves with the reason the claim is lost (see the module documentation for which
    /// failures end the run). A task that died without a reason (it panicked) also ends the
    /// run: without its beats the execution would be claimed away from under it.
    pub(crate) async fn lost(&mut self) -> WorkflowError {
        match (&mut self.lost).await {
            Ok(error) => error,
            Err(_) => WorkflowError::Execution(
                "The heartbeat task ended without a result; stopping the execution".to_string(),
            ),
        }
    }

    /// Aborts the task and waits until it has ended, so that nothing of it runs after this
    /// returns.
    pub(crate) async fn stop(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
            // A cancelled or panicked task is the expected end here
            let _ = handle.await;
        }
    }
}

impl Drop for HeartbeatTask {
    fn drop(&mut self) {
        if let Some(handle) = &self.handle {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::{ManualClock, SystemClock};

    #[test]
    fn the_interval_is_bounded() {
        let beat = |interval| {
            ExecutionHeartbeat::new("n", Arc::new(ManualClock::new()))
                .with_interval(interval)
                .interval()
        };
        assert_eq!(beat(Duration::ZERO), MIN_HEARTBEAT_INTERVAL);
        assert_eq!(beat(Duration::from_secs(10)), Duration::from_secs(10));
        assert_eq!(beat(Duration::from_secs(86_400)), MAX_HEARTBEAT_INTERVAL);
    }

    #[test]
    fn the_default_interval_applies_until_configured() {
        let beat = ExecutionHeartbeat::new("node-7", Arc::new(SystemClock));
        assert_eq!(beat.interval(), DEFAULT_HEARTBEAT_INTERVAL);
        assert_eq!(beat.node_id(), "node-7");
    }
}
