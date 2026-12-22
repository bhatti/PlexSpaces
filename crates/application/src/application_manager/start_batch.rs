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

//! Batch start: dependency groups, per-group rollback and the per-application report.
//!
//! The requested applications are split into dependency groups (applications linked by
//! dependency edges, always inside one tenant). Each group is validated on its own and starts
//! or rolls back on its own:
//!
//! - a group with a dependency cycle, a dependency that is not registered or an unknown target
//!   is `NotAttempted(InvalidGroup)` and the error names the cycle path or the missing pair; the
//!   other groups still start;
//! - the applications of a valid group start one at a time, dependencies first, each only after
//!   the previous one is `Running`; if one fails, times out or is cancelled by shutdown, only
//!   the applications this call started in that group are stopped again, last started first, and
//!   the rest of the group is `NotAttempted`; other groups and other tenants are untouched.
//!
//! Design decision: all-or-nothing per dependency group, not per batch. Applications of
//! different groups do not depend on each other, so rolling one group back for the failure of
//! another only turns one outage into several. Within a group a dependent must not run without
//! its dependency, so the group is all-or-nothing. Groups start one after the other, in the
//! order of their first requested application; running independent groups concurrently would
//! make the order of failures and logs depend on scheduling for a boot-time path. Rejected
//! alternatives: all-or-nothing for the whole batch (one broken application stops every
//! healthy one) and no rollback (a dependent running against a failed dependency).

use super::dependencies::{declared_dependencies, start_order_error};
use super::dependency_graph::{connected_groups, post_order};
use super::lifecycle::{ROLLBACK_STOP_TIMEOUT, ROLLBACK_TOTAL_TIMEOUT};
use super::start_report::{AppStart, GroupReport, NotAttempted, StartOutcome, StartReport};
use super::state::{AppKey, ApplicationManagerImpl};
use crate::ApplicationError;
use plexspaces_common::RequestContext;
use plexspaces_proto::v1::application::ApplicationState;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

/// What a batch has done so far, shared between the group task and the owned task so that a
/// panic in the group task loses neither the groups that finished nor what the running group
/// started.
#[derive(Default)]
struct BatchState {
    /// Applications the running group started; rolled back if the group task panics.
    started: Mutex<Vec<AppKey>>,
    /// The groups that finished.
    done: Mutex<Vec<GroupReport>>,
}

type SharedBatch = Arc<BatchState>;

/// A dependency group, ordered or rejected.
enum PlannedGroup {
    /// `order` lists the group dependencies first with whether each was running when planned.
    Valid {
        roots: Vec<AppKey>,
        order: Vec<(AppKey, bool)>,
    },
    /// The group cannot be ordered; `members` are the registered applications and roots in it.
    Invalid {
        members: Vec<AppKey>,
        error: ApplicationError,
    },
}

impl ApplicationManagerImpl {
    /// Start several applications together
    ///
    /// Start `targets` and everything they depend on, dependencies first. The node starts the
    /// auto-start applications of its release, and the WASM applications found in its apps
    /// directory, with it.
    ///
    /// ## Rules
    /// - Dependencies are looked up by name in the tenant of the dependent application.
    /// - The targets and their dependencies are split into dependency groups; each group is
    ///   validated and started on its own, so a broken group does not stop the healthy ones.
    /// - A target or dependency that is already `Running` is left alone; one that is `Starting`
    ///   in another batch is waited for (bounded by its start timeout); one that is `Created`,
    ///   `Stopped` or `Failed` after a start whose cleanup succeeded is started. Unlike
    ///   [`Self::start`], a target that is already running is not an error.
    /// - Within a group applications start one at a time. A start counts as complete when the
    ///   application's `start()` returned `Ok` and it is `Running`, within its start timeout.
    /// - If an application fails, times out or is cancelled by shutdown, the applications this
    ///   call started in that group are stopped again, last started first (each within a fixed
    ///   rollback limit, all within a total one). Other groups are not affected.
    /// - The batch runs in a task owned by the manager; see the `dependencies` module.
    pub async fn start_many(
        &self,
        targets: &[(RequestContext, String)],
    ) -> Result<StartReport, ApplicationError> {
        let mut keys = Vec::with_capacity(targets.len());
        for (ctx, name) in targets {
            keys.push(Self::key(ctx, name));
        }
        let manager = self.clone();
        self.run_owned(async move { manager.start_batch(&keys, false).await })
            .await
    }

    /// Runs the batch groups in a task of their own, so a panic in an application or in the
    /// batch code still reaches the rollback of the group that was running.
    pub(super) async fn start_batch(
        &self,
        roots: &[AppKey],
        strict_roots: bool,
    ) -> Result<StartReport, ApplicationError> {
        let state: SharedBatch = Arc::default();
        let task = {
            let (manager, roots, state) = (self.clone(), roots.to_vec(), state.clone());
            tokio::spawn(async move { manager.start_groups(&roots, strict_roots, &state).await })
        };
        let abnormal = match task.await {
            Ok(()) => None,
            Err(error) => Some(
                self.recover_panicked_group(&state, &error.to_string())
                    .await,
            ),
        };
        let groups = std::mem::take(&mut *state.done.lock().unwrap_or_else(|p| p.into_inner()));
        Ok(StartReport { groups, abnormal })
    }

    /// After a panic in the group task: rolls back what the running group had started, records
    /// that group as finished with the result of each rollback, and describes what happened.
    async fn recover_panicked_group(&self, state: &SharedBatch, error: &str) -> String {
        let keys = std::mem::take(&mut *state.started.lock().unwrap_or_else(|p| p.into_inner()));
        let results = self.rollback_started(&keys).await;
        let stuck = results.iter().filter(|result| result.is_err()).count();
        let apps = keys
            .iter()
            .zip(results)
            .map(|(key, result)| AppStart {
                tenant_id: key.tenant_id.clone(),
                name: key.name.clone(),
                outcome: match result {
                    Ok(()) => StartOutcome::RolledBack,
                    Err(reason) => StartOutcome::RollbackFailed(reason),
                },
            })
            .collect();
        state
            .done
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(GroupReport {
                apps,
                invalid: None,
            });
        format!(
            "start batch ended abnormally ({error}); rolled back {} application(s), \
             {stuck} not rolled back (possibly still running)",
            keys.len() - stuck
        )
    }

    async fn start_groups(&self, roots: &[AppKey], strict_roots: bool, state: &SharedBatch) {
        for group in self.plan_groups(roots).await {
            state
                .started
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            let report = if *self.shutdown.borrow() {
                shutting_down_group(&group)
            } else {
                match group {
                    PlannedGroup::Valid { roots, order } => {
                        self.run_group(&roots, order, strict_roots, state).await
                    }
                    PlannedGroup::Invalid { members, error } => invalid_group(members, error),
                }
            };
            state
                .done
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(report);
        }
    }

    /// Splits `roots` into dependency groups and orders each, under the table's read lock.
    ///
    /// An application that is already running and was not requested is not a join point: its
    /// dependencies are running too and were validated when it started, so groups are not joined
    /// through it (two requested applications sharing a running dependency are separate groups)
    /// and an invalid group never discovers it, so it is not listed as unattempted. Ordering
    /// still lists it as a leaf of the groups that use it.
    async fn plan_groups(&self, roots: &[AppKey]) -> Vec<PlannedGroup> {
        let apps = self.applications.read().await;
        let requested: HashSet<&AppKey> = roots.iter().collect();
        let is_running = |key: &AppKey| {
            apps.get(key)
                .is_some_and(|instance| instance.state == ApplicationState::ApplicationStateRunning)
        };
        // Grouping leaves a running, unrequested dependency out of the edges: it joins nothing.
        let group_edges = |key: &AppKey| {
            declared_dependencies(&apps, key).map(|targets| {
                targets
                    .into_iter()
                    .filter(|target| requested.contains(target) || !is_running(target))
                    .collect::<Vec<_>>()
            })
        };
        // Ordering still lists it, as a leaf, so the report says it was already running.
        let edges = |key: &AppKey| {
            if !requested.contains(key) && is_running(key) {
                Some(Vec::new())
            } else {
                declared_dependencies(&apps, key)
            }
        };
        connected_groups(roots, group_edges)
            .into_iter()
            .map(|group| match post_order(&group.roots, edges) {
                Ok(order) => PlannedGroup::Valid {
                    order: order
                        .into_iter()
                        .map(|key| {
                            let running = is_running(&key);
                            (key, running)
                        })
                        .collect(),
                    roots: group.roots,
                },
                Err(error) => PlannedGroup::Invalid {
                    members: group
                        .members
                        .into_iter()
                        .filter(|member| requested.contains(member) || apps.contains_key(member))
                        .collect(),
                    error: start_order_error(error),
                },
            })
            .collect()
    }

    /// Starts one valid group; on a failure rolls back what the group started.
    async fn run_group(
        &self,
        roots: &[AppKey],
        order: Vec<(AppKey, bool)>,
        strict_roots: bool,
        state: &SharedBatch,
    ) -> GroupReport {
        let root_set: HashSet<&AppKey> = roots.iter().collect();
        let mut apps: Vec<AppStart> = Vec::with_capacity(order.len());
        let mut started_at: Vec<usize> = Vec::new();
        let mut failed: Option<String> = None;
        for (key, running) in order {
            let strict = strict_roots && root_set.contains(&key);
            let outcome = if running && !strict {
                StartOutcome::SkippedRunning
            } else if let Some(failed) = &failed {
                StartOutcome::NotAttempted(NotAttempted::GroupFailed {
                    failed: failed.clone(),
                })
            } else {
                let result = if strict {
                    self.start_key(&key).await.map(|()| true)
                } else {
                    self.start_dependency(&key).await
                };
                match result {
                    Ok(true) => {
                        state
                            .started
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(key.clone());
                        started_at.push(apps.len());
                        StartOutcome::Started
                    }
                    Ok(false) => StartOutcome::SkippedRunning,
                    Err(cause) => {
                        failed = Some(key.name.clone());
                        StartOutcome::Failed(cause)
                    }
                }
            };
            let failed_now = matches!(outcome, StartOutcome::Failed(_));
            apps.push(AppStart {
                tenant_id: key.tenant_id.clone(),
                name: key.name.clone(),
                outcome,
            });
            if failed_now {
                self.roll_back_group(&mut apps, &started_at).await;
            }
        }
        GroupReport {
            apps,
            invalid: None,
        }
    }

    /// Stops the applications of `apps[started_at]` again and records how that went.
    async fn roll_back_group(&self, apps: &mut [AppStart], started_at: &[usize]) {
        let keys: Vec<AppKey> = started_at
            .iter()
            .map(|&at| AppKey::new(&apps[at].tenant_id, &apps[at].name))
            .collect();
        if let Some(first) = apps.iter().find_map(|app| match &app.outcome {
            StartOutcome::Failed(cause) => Some((app.name.clone(), cause.to_string())),
            _ => None,
        }) {
            tracing::error!(
                application = %first.0,
                error = %first.1,
                started = keys.len(),
                "Application failed to start; rolling back the applications of its group started before it"
            );
        }
        let results = self.rollback_started(&keys).await;
        for (&at, result) in started_at.iter().zip(results) {
            apps[at].outcome = match result {
                Ok(()) => StartOutcome::RolledBack,
                Err(reason) => StartOutcome::RollbackFailed(reason),
            };
        }
    }

    /// Stops `started` again, last started first, each within `ROLLBACK_STOP_TIMEOUT` and all
    /// within `ROLLBACK_TOTAL_TIMEOUT`. The results are in the order of `started`; an `Err`
    /// says why the application may still be running.
    pub(super) async fn rollback_started(&self, started: &[AppKey]) -> Vec<Result<(), String>> {
        let deadline = Instant::now() + ROLLBACK_TOTAL_TIMEOUT;
        let mut results: Vec<Result<(), String>> = started.iter().map(|_| Ok(())).collect();
        for (at, key) in started.iter().enumerate().rev() {
            // A stop never outlives its limit, so the whole rollback stays within the total.
            let limit = deadline
                .saturating_duration_since(Instant::now())
                .min(ROLLBACK_STOP_TIMEOUT);
            if limit.is_zero() {
                results[at] = Err("not attempted: the rollback budget was used up".to_string());
                continue;
            }
            if let Err(error) = self.stop_key(key, limit, false).await {
                tracing::warn!(
                    application = %key.name,
                    tenant_id = %key.tenant_id,
                    error = %error,
                    "Rollback could not stop an application started earlier"
                );
                results[at] = Err(error.to_string());
            }
        }
        results
    }
}

fn invalid_group(members: Vec<AppKey>, error: ApplicationError) -> GroupReport {
    GroupReport {
        apps: members
            .into_iter()
            .map(|key| AppStart {
                tenant_id: key.tenant_id,
                name: key.name,
                outcome: StartOutcome::NotAttempted(NotAttempted::InvalidGroup),
            })
            .collect(),
        invalid: Some(error),
    }
}

fn shutting_down_group(group: &PlannedGroup) -> GroupReport {
    let keys: Vec<&AppKey> = match group {
        PlannedGroup::Valid { order, .. } => order.iter().map(|(key, _)| key).collect(),
        PlannedGroup::Invalid { members, .. } => members.iter().collect(),
    };
    GroupReport {
        apps: keys
            .into_iter()
            .map(|key| AppStart {
                tenant_id: key.tenant_id.clone(),
                name: key.name.clone(),
                outcome: StartOutcome::NotAttempted(NotAttempted::ShuttingDown),
            })
            .collect(),
        invalid: None,
    }
}
