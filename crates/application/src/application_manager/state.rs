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

//! The manager's table of applications, its keys and the lookups every operation goes through.
//!
//! Applications are named per tenant: the table is keyed by [`AppKey`] `(tenant, name)` and every
//! lookup takes the tenant from the caller's [`RequestContext`]. A name that exists only under
//! another tenant is indistinguishable from a name that does not exist (`NotFound`, which never
//! names a tenant), so a tenant cannot probe for, start, stop or unregister the applications of
//! another.

use super::metrics::GAUGE_NAMES;
use crate::application_trait::ApplicationNode;
use crate::{Application, ApplicationError};
use plexspaces_actor::{BoundedScopes, ScopeLabels, Service};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::v1::application::ApplicationState;
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Key of an application: names are unique per tenant, not across tenants.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct AppKey {
    /// Tenant that deployed the application.
    pub(super) tenant_id: String,
    /// Application name (its namespace).
    pub(super) name: String,
}

impl AppKey {
    pub(super) fn new(tenant_id: &str, name: &str) -> Self {
        Self { tenant_id: tenant_id.to_string(), name: name.to_string() }
    }
}

/// The error for an application the caller's tenant does not have. It carries only the name the
/// caller asked for, so it cannot reveal that another tenant has the name.
pub(super) fn not_found(name: &str) -> ApplicationError {
    ApplicationError::NotFound(name.to_string())
}

/// An application shared between the table and an in-flight start or stop. Start and stop take
/// `&mut self` and can be slow, so they run on this handle after the table lock is released.
pub(super) type SharedApplication = Arc<tokio::sync::Mutex<Box<dyn Application>>>;

/// The restarts an application may make when its tree loses a child for good, with the ones it
/// has made. Read from `ApplicationSpec.restart_policy` at registration.
pub(super) struct RestartBudget {
    max_restarts: u32,
    window: std::time::Duration,
    /// Wait between the stop and the start.
    pub(super) backoff: std::time::Duration,
    /// When the restarts inside the window began.
    taken: Vec<tokio::time::Instant>,
}

impl RestartBudget {
    const DEFAULT_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
    const DEFAULT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);
    const MAX_DURATION: std::time::Duration = std::time::Duration::from_secs(3600);

    /// The budget `declared` describes; `None` when the application declares none or allows no
    /// restart. A duration that is negative, has a fraction of a second or exceeds an hour is a
    /// `ConfigError`, so a bad value fails the registration and not a restart hours later.
    pub(super) fn resolve(
        application: &str,
        declared: Option<&plexspaces_proto::application::v1::ApplicationRestartPolicy>,
    ) -> Result<Option<Self>, ApplicationError> {
        let Some(declared) = declared.filter(|d| d.max_restarts > 0) else {
            return Ok(None);
        };
        let duration = |field: &str, value: Option<&prost_types::Duration>, default| {
            let Some(value) = value else { return Ok(default) };
            let valid = value.nanos == 0
                && (0..=Self::MAX_DURATION.as_secs() as i64).contains(&value.seconds);
            if !valid {
                return Err(ApplicationError::ConfigError(format!(
                    "application '{application}': restart_policy {field} must be a whole number \
                     of seconds between 0 and {}",
                    Self::MAX_DURATION.as_secs()
                )));
            }
            let value = std::time::Duration::from_secs(value.seconds as u64);
            Ok(if value.is_zero() { default } else { value })
        };
        Ok(Some(Self {
            max_restarts: declared.max_restarts,
            window: duration("window", declared.window.as_ref(), Self::DEFAULT_WINDOW)?,
            backoff: duration("backoff", declared.backoff.as_ref(), Self::DEFAULT_BACKOFF)?,
            taken: Vec::new(),
        }))
    }

    /// Takes one restart if the window has room, and says whether it did.
    pub(super) fn take(&mut self, now: tokio::time::Instant) -> bool {
        self.taken.retain(|at| now.saturating_duration_since(*at) < self.window);
        if self.taken.len() >= self.max_restarts as usize {
            return false;
        }
        self.taken.push(now);
        true
    }
}

/// Application instance wrapper
pub(super) struct ApplicationInstance {
    /// Application implementation
    pub(super) app: SharedApplication,
    /// Application version, read at registration so views need not wait for a start or stop.
    pub(super) version: String,
    /// Names of the applications of the same tenant that must run first, read at registration
    /// like `version`, so planning a start or stop never waits for an application's own lock.
    pub(super) dependencies: Vec<String>,
    /// Limit for one start, resolved at registration from the spec or the default.
    pub(super) start_timeout: std::time::Duration,
    /// The application's own stop limit, read at registration; `None` when it declares none.
    pub(super) shutdown_timeout: Option<std::time::Duration>,
    /// Restarts after the loss of the supervision tree; `None` when the application declares none.
    pub(super) restart_budget: Option<RestartBudget>,
    /// Why the application is `Failed`; set with that state, cleared when it runs again.
    pub(super) failure: Option<crate::FailureCause>,
    /// Registration order, so shutdown can stop the last registered application first. A new
    /// registration of the same name gets a new one, which tells it apart from the old.
    pub(super) sequence: u64,
    /// Set while a restart after a tree loss waits out its backoff for this application; a
    /// stop or a start of it clears it, which cancels the pending restart.
    pub(super) restart_pending: bool,
    /// Current state
    pub(super) state: ApplicationState,
    /// When the application was deployed (registered)
    pub(super) deployed_at: std::time::SystemTime,
    /// When the application started
    pub(super) started_at: Option<std::time::Instant>,
    /// When the application stopped (if stopped)
    pub(super) stopped_at: Option<std::time::Instant>,
    /// Application metrics (if available)
    pub(super) metrics: Option<plexspaces_proto::application::v1::ApplicationMetrics>,
    /// Tracked actor count (updated when actors are spawned/stopped)
    pub(super) tracked_actor_count: u32,
    /// Tracked supervisor count (updated when supervisors are created)
    pub(super) tracked_supervisor_count: u32,
}

/// Application manager implementation for node
#[derive(Clone)]
pub struct ApplicationManagerImpl {
    /// Registered applications, per tenant.
    pub(super) applications: Arc<RwLock<HashMap<AppKey, ApplicationInstance>>>,
    /// Shutdown signal
    /// Becomes `true` once and stays: starts are refused and starts in flight are cancelled.
    pub(super) shutdown: Arc<tokio::sync::watch::Sender<bool>>,
    /// Number of owned batches (starts, stops) in flight; see `dependencies::run_owned`.
    pub(super) batches: Arc<tokio::sync::watch::Sender<usize>>,
    /// Reference to the node context for applications (protected by RwLock for Arc compatibility)
    pub(super) node_context: Arc<RwLock<Option<Arc<dyn ApplicationNode>>>>,
    /// Bounded `tenant_id`/`namespace` metric labels; a namespace is the application name.
    pub(super) metric_scopes: Arc<BoundedScopes<ScopeLabels>>,
    /// The node's metrics service, which gives a registered application's scope its own series.
    /// Set once by the node after service initialization (the manager is built before the
    /// metrics service exists); until then, and in tests, no scope is admitted.
    pub(super) metric_admission: Arc<std::sync::OnceLock<Arc<dyn plexspaces_actor::MetricScopeAdmission>>>,
    /// Last gauge values published per application, in `GAUGE_NAMES` order.
    pub(super) published_gauges: Arc<std::sync::Mutex<HashMap<AppKey, [f64; GAUGE_NAMES.len()]>>>,
    /// Source of [`ApplicationInstance::sequence`].
    pub(super) next_sequence: Arc<AtomicU64>,
    /// Counter bumped whenever a start or stop settles, so a start that finds a dependency
    /// `Starting` can wait for it without polling.
    pub(super) state_changes: Arc<tokio::sync::watch::Sender<u64>>,
}

impl Service for ApplicationManagerImpl {
    fn service_name(&self) -> String {
        // ApplicationManager is NOT registered in ServiceLocator
        // It is managed directly by Node and accessed through Node::application_manager()
        "ApplicationManager".to_string()
    }
}

impl ApplicationManagerImpl {
    /// Create new application manager
    pub fn new() -> Self {
        Self {
            applications: Arc::new(RwLock::new(HashMap::new())),
            shutdown: Arc::new(tokio::sync::watch::channel(false).0),
            batches: Arc::new(tokio::sync::watch::channel(0).0),
            node_context: Arc::new(RwLock::new(None)),
            metric_scopes: Arc::new(BoundedScopes::new(ScopeLabels::new)),
            metric_admission: Arc::new(std::sync::OnceLock::new()),
            published_gauges: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next_sequence: Arc::new(AtomicU64::new(0)),
            state_changes: Arc::new(tokio::sync::watch::channel(0).0),
        }
    }

    /// Mark the application manager as shutting down.
    ///
    /// This is used by node-level shutdown orchestration paths that stop applications
    /// individually instead of going through `stop_all()`.
    ///
    /// From now on no application starts (`ApplicationError::ShuttingDown`) and a start in
    /// flight is cancelled: the application gets its cleanup `stop()` and is `Failed`, and its
    /// batch rolls back what it started. [`Self::wait_for_batches`] waits for that to end.
    pub async fn request_shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// Waits until no start or stop batch is in flight, for at most `limit`; returns whether none
    /// is. The node calls it after [`Self::request_shutdown`] and before it plans the stops, so
    /// the applications a cancelled batch left running are among the ones it stops.
    pub async fn wait_for_batches(&self, limit: std::time::Duration) -> bool {
        let mut batches = self.batches.subscribe();
        tokio::time::timeout(limit, batches.wait_for(|in_flight| *in_flight == 0))
            .await
            .is_ok_and(|result| result.is_ok())
    }

    /// Key of the application called `name` in the tenant of `ctx`. The tenant always comes
    /// from the verified context, never from the name.
    pub(super) fn key(ctx: &RequestContext, name: &str) -> AppKey {
        AppKey::new(ctx.tenant_id(), name)
    }

    /// Sets the metrics service that admits the scope of every registered application. The
    /// node calls it once the metrics service exists; a later call is ignored.
    pub fn set_metric_admission(&self, admission: Arc<dyn plexspaces_actor::MetricScopeAdmission>) {
        let _ = self.metric_admission.set(admission);
    }

    /// Set the node context for the application manager.
    /// This is called by the Node after its creation.
    /// Can be called multiple times safely (idempotent).
    pub async fn set_node_context(&self, node_context: Arc<dyn ApplicationNode>) {
        let mut ctx = self.node_context.write().await;
        *ctx = Some(node_context);
    }

    /// Get node context (for behavior re-registration during reactivation)
    ///
    /// ## Purpose
    /// Returns the ApplicationNode stored in node_context, which is needed
    /// to call register_behaviors_from_supervisor_tree during actor reactivation.
    ///
    /// ## Returns
    /// Some(ApplicationNode) if set, None otherwise
    pub async fn get_node_context(&self) -> Option<Arc<dyn ApplicationNode>> {
        let ctx = self.node_context.read().await;
        ctx.clone()
    }

    /// Access application instance for downcasting (node-specific functionality)
    ///
    /// ## Purpose
    /// Allows node-specific code to access the application instance for downcasting
    /// to SpecApplication or WasmApplication.
    ///
    /// ## Arguments
    /// * `ctx` - Request context; only applications of its tenant are visible
    /// * `name` - Application name
    /// * `f` - Closure that receives the application as `&dyn std::any::Any`
    ///
    /// ## Returns
    /// Result of the closure, or None if the tenant has no such application
    pub async fn with_application<F, R>(&self, ctx: &RequestContext, name: &str, f: F) -> Option<R>
    where
        F: FnOnce(&dyn std::any::Any) -> Option<R>,
    {
        let app = {
            let apps = self.applications.read().await;
            apps.get(&Self::key(ctx, name))?.app.clone()
        };
        // Waits for an in-flight start or stop of this application, not for the table.
        let app = app.lock().await;
        f(app.as_any())
    }

    /// Number of registered applications across all tenants. Node-internal accounting (shutdown
    /// logging); it names no application and no tenant.
    pub async fn application_count(&self) -> usize {
        self.applications.read().await.len()
    }
}

impl Default for ApplicationManagerImpl {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod restart_budget_tests {
    use super::*;
    use plexspaces_proto::application::v1::ApplicationRestartPolicy;
    use std::time::Duration;

    fn secs(seconds: i64, nanos: i32) -> Option<prost_types::Duration> {
        Some(prost_types::Duration { seconds, nanos })
    }

    fn policy(
        max_restarts: u32,
        window: Option<prost_types::Duration>,
        backoff: Option<prost_types::Duration>,
    ) -> ApplicationRestartPolicy {
        ApplicationRestartPolicy { max_restarts, window, backoff }
    }

    #[test]
    fn no_policy_or_zero_restarts_means_no_budget() {
        assert!(RestartBudget::resolve("app", None).unwrap().is_none());
        let none_allowed = policy(0, secs(5, 0), None);
        assert!(RestartBudget::resolve("app", Some(&none_allowed)).unwrap().is_none());
    }

    #[test]
    fn a_missing_or_zero_duration_takes_the_default() {
        for declared in [policy(1, None, None), policy(1, secs(0, 0), secs(0, 0))] {
            let budget = RestartBudget::resolve("app", Some(&declared)).unwrap().unwrap();
            assert_eq!(budget.window, Duration::from_secs(60));
            assert_eq!(budget.backoff, Duration::from_secs(1));
        }
    }

    #[test]
    fn an_hour_is_accepted_and_a_second_more_is_refused() {
        let ok = RestartBudget::resolve("app", Some(&policy(1, secs(3600, 0), secs(3600, 0))));
        assert_eq!(ok.unwrap().unwrap().window, Duration::from_secs(3600));
        for bad in [policy(1, secs(3601, 0), None), policy(1, None, secs(3601, 0))] {
            assert!(matches!(
                RestartBudget::resolve("app", Some(&bad)),
                Err(ApplicationError::ConfigError(_))
            ));
        }
    }

    #[test]
    fn fractions_and_negative_values_are_refused_naming_the_field() {
        let nanos = RestartBudget::resolve("app", Some(&policy(1, secs(1, 5), None)));
        let negative = RestartBudget::resolve("app", Some(&policy(1, None, secs(-1, 0))));
        assert!(matches!(nanos, Err(ApplicationError::ConfigError(m)) if m.contains("window")));
        assert!(matches!(negative, Err(ApplicationError::ConfigError(m)) if m.contains("backoff")));
    }

    #[tokio::test(start_paused = true)]
    async fn restarts_are_taken_until_the_window_is_full_and_again_once_it_slides() {
        let mut budget =
            RestartBudget::resolve("app", Some(&policy(2, secs(10, 0), None))).unwrap().unwrap();
        let start = tokio::time::Instant::now();

        assert!(budget.take(start));
        assert!(budget.take(start + Duration::from_secs(1)));
        assert!(!budget.take(start + Duration::from_secs(9)));
        assert!(budget.take(start + Duration::from_secs(10)));
    }
}
