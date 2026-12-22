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

//! Dependency rules shared by start and stop: dependency lookup inside a tenant, the stop order
//! and cascade, waiting for a dependency another batch is starting, and ownership of batches.
//! The start batch itself (groups, rollback) is in `start_batch`.
//!
//! An application declares the applications it needs (`ApplicationSpec.dependencies`); they are
//! looked up by name inside the application's own tenant, never across tenants.
//!
//! - **Stop**: an application is stopped after every running application that depends on it,
//!   those after the ones that depend on them. Explicit stop and node shutdown use the same
//!   order and the same `stop`; the shutdown only adds its own budget around it.
//!
//! Design decisions:
//! - The order is computed and the dependency rules are enforced here, in the manager every start
//!   and stop goes through, not in the node's release loop: applications deployed through the
//!   API, auto-started from a release and stopped at shutdown then obey one rule. Rejected
//!   alternative: ordering in the node only (deploys through the service would bypass it).
//! - A batch (a start with its groups and rollback, a stop with its cascade) runs in a task owned
//!   by the manager ([`ApplicationManagerImpl::run_owned`]); the caller only awaits the result. A
//!   caller that is dropped, or gives up on a timeout, cannot leave a half-started batch or skip
//!   the rollback. A panic in the task is returned as an error. The manager counts batches in
//!   flight, so shutdown can cancel starts and wait for the batches to end. Worst case of one
//!   group without shutdown: for each of n applications its start limit plus the 10 s cleanup,
//!   then at most 60 s of rollback; groups run one after the other, so a whole batch takes the
//!   SUM of its groups' worst cases, and a slow group delays the groups behind it, other
//!   tenants' included (head-of-line blocking, a tracked trade-off). After shutdown is requested
//!   a start in flight is cancelled and later groups are not attempted, so a batch ends within
//!   one cleanup (10 s) and one rollback (60 s). Rejected
//!   alternative: running the batch in the caller's future with a guard per application, which
//!   cannot roll back from a drop.
//! - Two batches that share a dependency do not fight over it: a dependency that is already
//!   `Running` counts as started (and is not rolled back by the batch that did not start it),
//!   one that is `Starting` is waited for, bounded by its start timeout, through a change
//!   counter (no polling), and one that ended `Failed` or `Stopped` fails the dependent cleanly
//!   with `DependencyFailed` instead of being started again by the waiter. Rejected alternative:
//!   the second batch aborting and rolling back because it lost a race for the claim.
//! - The claim of an application re-checks the graph under the table lock: a start requires its
//!   dependencies `Running`, a stop requires that no dependent is up. A rollback that would pull
//!   a dependency out from under another batch's dependent is refused and reported in
//!   `rollback_failed`. A stop first waits (bounded) for dependents that are `Stopping`, so a
//!   concurrent stop of a dependent does not leave the dependency running. Cost: the stop checks
//!   scan the table (linear per stop, so quadratic in the number of applications over a whole
//!   shutdown), acceptable for the tens to hundreds of applications a node hosts. Rejected
//!   alternative: a dependent counter per application, which needs updating on every transition
//!   of every dependent.
//! - A stop cascades to running dependents instead of refusing while they run: stopping a
//!   database application should stop the services using it rather than leave them running
//!   against a dead dependency, and refusing would make `undeploy` need a second round trip.
//!   Rejected alternative: refuse with an error naming the dependents.
//! - The graph is read from the table under the read lock, in one synchronous pass, and the lock
//!   is released before any application runs. Dependencies are copied into the table at
//!   registration, so planning never waits for an application's own lock.

use super::dependency_graph::{dependents_first, OrderError};
use super::state::{not_found, AppKey, ApplicationInstance, ApplicationManagerImpl};
use crate::ApplicationError;
use plexspaces_common::RequestContext;
use plexspaces_proto::v1::application::ApplicationState;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::timeout;

/// Counts a batch as in flight until dropped, wherever the batch ends (return, panic).
struct BatchGuard(Arc<watch::Sender<usize>>);

impl BatchGuard {
    fn enter(batches: &Arc<watch::Sender<usize>>) -> Self {
        batches.send_modify(|in_flight| *in_flight += 1);
        Self(batches.clone())
    }
}

impl Drop for BatchGuard {
    fn drop(&mut self) {
        self.0.send_modify(|in_flight| *in_flight -= 1);
    }
}

/// Running or starting applications by the application they depend on, each list newest
/// registered first so the order of a walk does not depend on hash order.
fn live_dependents(apps: &HashMap<AppKey, ApplicationInstance>) -> HashMap<AppKey, Vec<AppKey>> {
    let mut dependents: HashMap<AppKey, Vec<AppKey>> = HashMap::new();
    for (key, instance) in apps.iter().filter(|(_, instance)| {
        matches!(
            instance.state,
            ApplicationState::ApplicationStateRunning | ApplicationState::ApplicationStateStarting
        )
    }) {
        for dependency in &instance.dependencies {
            dependents
                .entry(AppKey::new(&key.tenant_id, dependency))
                .or_default()
                .push(key.clone());
        }
    }
    // Only the lists that were built are sorted (a dependency's dependents), not the whole table.
    for list in dependents.values_mut() {
        list.sort_by_key(|key| Reverse(apps.get(key).map_or(0, |instance| instance.sequence)));
    }
    dependents
}

/// `roots` ordered so every application follows the applications that depend on it; applications
/// the walk adds on the way (live dependents that are not roots) are left out.
fn stop_order_within(roots: Vec<AppKey>, dependents: &HashMap<AppKey, Vec<AppKey>>) -> Vec<AppKey> {
    let wanted: HashSet<&AppKey> = roots.iter().collect();
    dependents_first(&roots, dependents)
        .into_iter()
        .filter(|key| wanted.contains(key))
        .collect()
}

/// The applications `key` declares as dependencies, in its tenant; `None` if `key` is not
/// registered.
pub(super) fn declared_dependencies(
    apps: &HashMap<AppKey, ApplicationInstance>,
    key: &AppKey,
) -> Option<Vec<AppKey>> {
    apps.get(key).map(|instance| {
        instance
            .dependencies
            .iter()
            .map(|dependency| AppKey::new(&key.tenant_id, dependency))
            .collect()
    })
}

/// The error for a start order that could not be computed.
pub(super) fn start_order_error(error: OrderError<AppKey>) -> ApplicationError {
    match error {
        OrderError::Cycle(path) => {
            ApplicationError::DependencyCycle(path.into_iter().map(|key| key.name).collect())
        }
        OrderError::Unknown {
            from: Some(from),
            target,
        } => ApplicationError::MissingDependency {
            application: from.name,
            dependency: target.name,
        },
        OrderError::Unknown { from: None, target } => not_found(&target.name),
    }
}

/// The error for a dependency that is not (or no longer) running.
fn dependency_not_running(key: &AppKey, state: &ApplicationState) -> ApplicationError {
    ApplicationError::DependencyFailed(format!("dependency '{}' is {state:?}", key.name))
}

impl ApplicationManagerImpl {
    /// Runs a batch in a task of its own and waits for its result. The task finishes whether or
    /// not the caller still waits and is counted in `wait_for_batches` until it does; a panic in
    /// it becomes an error for the caller.
    pub(super) async fn run_owned<T, F>(&self, task: F) -> Result<T, ApplicationError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ApplicationError>> + Send + 'static,
    {
        let guard = BatchGuard::enter(&self.batches);
        let owned = tokio::spawn(async move {
            let _in_flight = guard;
            task.await
        });
        match owned.await {
            Ok(result) => result,
            Err(error) => Err(ApplicationError::LifecycleTaskFailed(format!(
                "application lifecycle task ended abnormally: {error}"
            ))),
        }
    }

    /// Makes sure the dependency `key` is running. Returns whether this call started it (and so
    /// has to roll it back). A concurrent batch may be starting the same dependency: a
    /// `Running` one is success, a `Starting` one is awaited. The same applies to a root of
    /// `start_many`, which may be running or starting in another batch.
    pub(super) async fn start_dependency(&self, key: &AppKey) -> Result<bool, ApplicationError> {
        let mut changes = self.state_changes.subscribe();
        loop {
            let Some((state, limit)) = self.state_and_start_timeout(key).await else {
                return Err(not_found(&key.name));
            };
            match state {
                ApplicationState::ApplicationStateRunning => return Ok(false),
                ApplicationState::ApplicationStateStarting => {
                    self.await_dependency(key, limit, &mut changes).await?;
                    return Ok(false);
                }
                ApplicationState::ApplicationStateStopping => {
                    return Err(dependency_not_running(key, &state))
                }
                _ => match self.start_key(key).await {
                    Ok(()) => return Ok(true),
                    // Another batch claimed it between the read and the claim: look again.
                    Err(ApplicationError::InvalidState {
                        state:
                            ApplicationState::ApplicationStateStarting
                            | ApplicationState::ApplicationStateRunning,
                        ..
                    }) => continue,
                    Err(error) => return Err(error),
                },
            }
        }
    }

    /// Waits until the dependency `key`, which another start is bringing up, is no longer
    /// `Starting`, for at most `limit`. It must have ended `Running`; one that failed is not
    /// started again by the waiter, because the failure may have left something behind.
    async fn await_dependency(
        &self,
        key: &AppKey,
        limit: Duration,
        changes: &mut watch::Receiver<u64>,
    ) -> Result<(), ApplicationError> {
        let settled = timeout(limit, async {
            loop {
                match self.state_and_start_timeout(key).await {
                    Some((ApplicationState::ApplicationStateStarting, _)) => {}
                    other => return other.map(|(state, _)| state),
                }
                if changes.changed().await.is_err() {
                    return None;
                }
            }
        })
        .await;
        match settled {
            Ok(Some(ApplicationState::ApplicationStateRunning)) => Ok(()),
            Ok(Some(state)) => Err(dependency_not_running(key, &state)),
            Ok(None) => Err(not_found(&key.name)),
            Err(_) => Err(ApplicationError::DependencyFailed(format!(
                "dependency '{}' is still starting after {limit:?}",
                key.name
            ))),
        }
    }

    /// State and start timeout of `key`, or `None` if it is not registered.
    async fn state_and_start_timeout(&self, key: &AppKey) -> Option<(ApplicationState, Duration)> {
        let apps = self.applications.read().await;
        apps.get(key)
            .map(|instance| (instance.state.clone(), instance.start_timeout))
    }

    /// Waits, for at most `limit`, until no application that depends on `key` is `Stopping`.
    /// Another stop is taking those down; stopping `key` under them would fail and, at
    /// shutdown, leave it running. After the limit the stop goes on and its claim decides.
    pub(super) async fn wait_for_stopping_dependents(&self, key: &AppKey, limit: Duration) {
        let mut changes = self.state_changes.subscribe();
        let settled = timeout(limit, async {
            while self.has_stopping_dependent(key).await {
                if changes.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        if settled.is_err() {
            tracing::warn!(
                application = %key.name,
                tenant_id = %key.tenant_id,
                "A dependent was still stopping when the wait for it ended"
            );
        }
    }

    async fn has_stopping_dependent(&self, key: &AppKey) -> bool {
        let apps = self.applications.read().await;
        apps.iter().any(|(other, instance)| {
            other.tenant_id == key.tenant_id
                && instance.state == ApplicationState::ApplicationStateStopping
                && instance.dependencies.contains(&key.name)
        })
    }

    /// The applications `stop` takes down for `key`: its live dependents, dependents of
    /// dependents and so on, each before the applications it depends on, then `key` itself.
    pub(super) async fn cascade_plan(
        &self,
        key: &AppKey,
        requested: &str,
    ) -> Result<Vec<AppKey>, ApplicationError> {
        let apps = self.applications.read().await;
        if !apps.contains_key(key) {
            return Err(not_found(requested));
        }
        Ok(dependents_first(
            std::slice::from_ref(key),
            &live_dependents(&apps),
        ))
    }

    /// The names [`Self::stop`] would stop for `name`, in stop order (the live dependents first,
    /// `name` itself last). Read-only: a service authorizes every name before it stops any.
    pub async fn stop_plan(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<Vec<String>, ApplicationError> {
        let key = Self::key(ctx, name);
        let plan = self.cascade_plan(&key, name).await?;
        Ok(plan.into_iter().map(|key| key.name).collect())
    }

    /// Keys of the running applications in the order a shutdown stops them: dependents before the
    /// applications they depend on, otherwise the most recently registered first.
    pub(super) async fn running_keys_for_stop(&self) -> Vec<AppKey> {
        let apps = self.applications.read().await;
        let mut running: Vec<(&AppKey, u64)> = apps
            .iter()
            .filter(|(_, instance)| instance.state == ApplicationState::ApplicationStateRunning)
            .map(|(key, instance)| (key, instance.sequence))
            .collect();
        running.sort_by_key(|(_, sequence)| Reverse(*sequence));
        let newest_first = running.into_iter().map(|(key, _)| key.clone()).collect();
        stop_order_within(newest_first, &live_dependents(&apps))
    }

    /// `(tenant, name)` of every running application of every tenant, in the order a shutdown
    /// stops them: dependents before the applications they depend on, otherwise the most
    /// recently registered first.
    ///
    /// Read-only. The node uses it to name the applications its release config does not list,
    /// so each gets its own stop limit and a pass cut off by the grace period can say which
    /// applications it did not reach.
    pub async fn running_application_keys(&self) -> Vec<(String, String)> {
        self.running_keys_for_stop()
            .await
            .into_iter()
            .map(|key| (key.tenant_id, key.name))
            .collect()
    }

    /// `keys` (`(tenant, name)`) reordered so that no application comes before an application
    /// that depends on it; the order among the rest is kept. Keys that are not registered are
    /// kept in place. The node uses it to order the stop plan it built from its release config
    /// and from the running applications.
    pub async fn order_for_stop(&self, keys: &[(String, String)]) -> Vec<(String, String)> {
        let roots: Vec<AppKey> = keys
            .iter()
            .map(|(tenant, name)| AppKey::new(tenant, name))
            .collect();
        let dependents = live_dependents(&*self.applications.read().await);
        stop_order_within(roots, &dependents)
            .into_iter()
            .map(|key| (key.tenant_id, key.name))
            .collect()
    }
}
