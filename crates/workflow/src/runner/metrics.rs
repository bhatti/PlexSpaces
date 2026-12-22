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

//! The metrics the [`WorkflowRunner`](super::WorkflowRunner) reports
//!
//! A sink ([`RunnerMetrics`]) the runner calls at each event, with closed label sets
//! ([`RunOutcome`], [`ScanResult`], [`ClaimResult`]) and tenant/namespace labels that are
//! ALREADY BOUNDED (`plexspaces_actor::BoundedScopes`): the runner admits a scope where trusted
//! code establishes it and passes the sink the labels to use, so a sink cannot be made to emit
//! a series per tenant. The execution id is never a label.
//!
//! ## Design decision
//! The workflow crate has no (non-optional) metrics dependency, so the runner reports through
//! this small trait and the node, which owns the
//! `metrics` recorder, implements it (`crates/node/src/node/workflow_runner.rs`). Rejected:
//! making the optional `metrics` dependency required (a dependency change for every user of
//! the crate) and a closure per metric (four closures to wire and test instead of one trait).

use plexspaces_actor::ScopeLabels;

/// How a run ended; the closed set of the `outcome` label of `workflow_runs_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunOutcome {
    /// The walk ended and the execution is COMPLETED.
    Completed,
    /// The execution is FAILED (or TIMED_OUT), the run ended with an error, or the run PANICKED
    /// (decision: a panic is `failed`, since nobody stopped the run).
    Failed,
    /// The run was stopped by `cancel`.
    Cancelled,
    /// Another node owns the execution now (a lost claim) or it was finished by someone else.
    OwnershipLost,
    /// The run was aborted without finishing because the node stopped.
    Aborted,
}

impl RunOutcome {
    /// The label value.
    pub fn label(self) -> &'static str {
        match self {
            RunOutcome::Completed => "completed",
            RunOutcome::Failed => "failed",
            RunOutcome::Cancelled => "cancelled",
            RunOutcome::OwnershipLost => "ownership_lost",
            RunOutcome::Aborted => "aborted",
        }
    }
}

/// How a stale scan ended; the closed set of the `result` label of `workflow_recovery_scans_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScanResult {
    /// The scan read the stale set it could use.
    Ok,
    /// A storage call failed; the next scan is delayed with a backoff.
    Error,
    /// The scan did not run because no resume capacity was free.
    NoCapacity,
}

impl ScanResult {
    /// The label value.
    pub fn label(self) -> &'static str {
        match self {
            ScanResult::Ok => "ok",
            ScanResult::Error => "error",
            ScanResult::NoCapacity => "no_capacity",
        }
    }
}

/// What came of an attempt to take over a stale execution; the closed set of the `result` label
/// of `workflow_claims_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClaimResult {
    /// This node took the execution over.
    Won,
    /// Another node was first (expected, not a failure).
    Lost,
    /// The storage failed.
    Error,
    /// The execution had been taken over too often: this node failed it instead of resuming it.
    Exhausted,
}

impl ClaimResult {
    /// The label value.
    pub fn label(self) -> &'static str {
        match self {
            ClaimResult::Won => "won",
            ClaimResult::Lost => "lost",
            ClaimResult::Error => "error",
            ClaimResult::Exhausted => "exhausted",
        }
    }
}

/// Where the runner reports its events. Implementations must be cheap and must not block.
pub trait RunnerMetrics: Send + Sync {
    /// A run began: `workflow_runs_active{tenant_id, namespace}` goes up by one.
    fn run_started(&self, scope: &ScopeLabels);

    /// A run ended: the gauge goes down by one and `workflow_runs_total{tenant_id, namespace,
    /// outcome}` counts it.
    fn run_finished(&self, scope: &ScopeLabels, outcome: RunOutcome);

    /// A stale scan ended: `workflow_recovery_scans_total{result}`.
    fn scan_finished(&self, result: ScanResult);

    /// A claim attempt ended: `workflow_claims_total{result}`.
    fn claim_finished(&self, result: ClaimResult);

    /// This node failed an execution as exhausted (taken over too often):
    /// `workflow_executions_exhausted_total{tenant_id, namespace}`. Reported next to the
    /// `claim_finished(Exhausted)` of the same write, with the bounded scope labels and no
    /// execution id.
    fn execution_exhausted(&self, scope: &ScopeLabels);
}

/// The sink of a runner nobody asked metrics of.
pub(crate) struct NoMetrics;

impl RunnerMetrics for NoMetrics {
    fn run_started(&self, _scope: &ScopeLabels) {}
    fn run_finished(&self, _scope: &ScopeLabels, _outcome: RunOutcome) {}
    fn scan_finished(&self, _result: ScanResult) {}
    fn claim_finished(&self, _result: ClaimResult) {}
    fn execution_exhausted(&self, _scope: &ScopeLabels) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_label_sets_are_closed_and_distinct() {
        let outcomes = [
            RunOutcome::Completed,
            RunOutcome::Failed,
            RunOutcome::Cancelled,
            RunOutcome::OwnershipLost,
            RunOutcome::Aborted,
        ]
        .map(RunOutcome::label);
        assert_eq!(
            outcomes,
            [
                "completed",
                "failed",
                "cancelled",
                "ownership_lost",
                "aborted"
            ]
        );
        assert_eq!(
            [ScanResult::Ok, ScanResult::Error, ScanResult::NoCapacity].map(ScanResult::label),
            ["ok", "error", "no_capacity"]
        );
        assert_eq!(
            [
                ClaimResult::Won,
                ClaimResult::Lost,
                ClaimResult::Error,
                ClaimResult::Exhausted
            ]
            .map(ClaimResult::label),
            ["won", "lost", "error", "exhausted"]
        );
    }
}
