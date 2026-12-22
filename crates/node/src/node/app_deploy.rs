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

//! Applications that start with the node: those the release config marks `auto_start`, and the
//! WASM applications found in the configured `wasm_apps_directory`.
//!
//! The two run at different times on purpose. Release applications start during startup, before
//! the node serves. The WASM directory is deployed in the background once the server accepts
//! requests, so compiling large modules cannot delay node readiness.

use super::definition::Node;
#[cfg(feature = "wasm")]
use plexspaces_actor::{HealthCheckContext, HealthCheckError, HealthCheckResult, HealthChecker};
use plexspaces_actor::{
    ApplicationManager as ApplicationManagerTrait, RequestContext, RequestContextExt,
};
use plexspaces_application::application_manager::{StartOutcome, StartReport};
use plexspaces_proto::application::v1::ApplicationSpec;
#[cfg(feature = "wasm")]
use std::sync::Arc;

#[cfg(feature = "wasm")]
/// What the apps-directory loader last found.
#[derive(Default)]
enum LoaderState {
    #[default]
    Healthy,
    /// This many applications are not running.
    NotRunning(usize),
    /// The run itself failed (the directory could not be read, or the loader task panicked).
    RunFailed,
}

#[cfg(feature = "wasm")]
/// Readiness checker for the apps-directory loader: healthy until a run leaves applications not
/// running, then unhealthy. Non-critical, so the node stays ready and reports degraded health.
///
/// Decision (privacy): the health message goes to probes that may be unauthenticated and is read
/// by every tenant, so it carries only the COUNT of applications not running. The names
/// (`tenant/name`) and the causes (paths, module details, other applications' errors) are in the
/// node log, where the operator reads them. Rejected alternatives: the full `tenant/name: cause`
/// list (leaks every tenant's application names and unbounded error text) and a capped list of
/// names (still leaks names of other tenants to every reader of the probe).
#[derive(Default)]
struct AppsLoaderHealth {
    state: std::sync::Mutex<LoaderState>,
}

#[cfg(feature = "wasm")]
impl AppsLoaderHealth {
    /// Records how many applications a run left not running; zero means healthy.
    fn record(&self, not_running: usize) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = if not_running == 0 {
            LoaderState::Healthy
        } else {
            LoaderState::NotRunning(not_running)
        };
    }

    /// Records that the run itself failed.
    fn record_run_failed(&self) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = LoaderState::RunFailed;
    }

    /// The health message of a state (`None` is healthy).
    fn summary(state: &LoaderState) -> Option<String> {
        match state {
            LoaderState::Healthy => None,
            LoaderState::RunFailed => {
                Some("the apps directory loader did not complete".to_string())
            }
            LoaderState::NotRunning(count) => Some(format!("{count} application(s) not running")),
        }
    }
}

#[cfg(feature = "wasm")]
/// Registers the loader's health checker with the node's reporter. Done BEFORE the loader task
/// is spawned, so the checker exists whenever the task finishes. Without a reporter the degraded
/// state cannot be surfaced, which is logged at error level.
async fn register_loader_health(
    reporter: Option<Arc<plexspaces_actor::PlexSpacesHealthReporter>>,
) -> Arc<AppsLoaderHealth> {
    let health = Arc::new(AppsLoaderHealth::default());
    match reporter {
        Some(reporter) => reporter.register_readiness_checker(health.clone()).await,
        None => tracing::error!(
            "No health reporter: WASM applications that fail to start will not be reported as \
             degraded health"
        ),
    }
    health
}

#[cfg(feature = "wasm")]
/// Records the end of a loader run in `health`: the applications left not running, or that the
/// run itself failed (an error, or a panic of the loader task).
fn finish_loader_run(
    health: &AppsLoaderHealth,
    outcome: Result<
        Result<crate::wasm_apps_loader::LoaderReport, crate::wasm_apps_loader::WasmAppsLoaderError>,
        tokio::task::JoinError,
    >,
) {
    match outcome {
        Ok(Ok(report)) => {
            let failures = report.failures();
            let failed_apps = report.failed_apps();
            if !failures.is_empty() {
                // The names and causes are logged here only; the health message carries a count.
                tracing::warn!(
                    failed = failures.len(),
                    applications = ?failed_apps,
                    causes = ?failures,
                    "Some WASM applications are not running (node will continue, degraded)"
                );
            }
            health.record(failed_apps.len());
        }
        Ok(Err(error)) => {
            tracing::warn!(
                error = %error,
                "Failed to auto-deploy WASM applications (node will continue)"
            );
            health.record_run_failed();
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                "The WASM apps loader task ended abnormally (node will continue)"
            );
            health.record_run_failed();
        }
    }
}

#[cfg(feature = "wasm")]
#[async_trait::async_trait]
impl HealthChecker for AppsLoaderHealth {
    fn name(&self) -> &str {
        "wasm-apps-loader"
    }

    fn is_critical(&self) -> bool {
        false
    }

    async fn check(&self, _ctx: &HealthCheckContext) -> HealthCheckResult {
        let summary = Self::summary(&self.state.lock().unwrap_or_else(|p| p.into_inner()));
        match summary {
            None => Ok(()),
            Some(summary) => Err(HealthCheckError::CheckFailed(summary)),
        }
    }
}

#[cfg(feature = "wasm")]
#[cfg(test)]
mod loader_health_tests {
    use super::*;

    fn message(health: &AppsLoaderHealth) -> Option<String> {
        AppsLoaderHealth::summary(&health.state.lock().unwrap())
    }

    #[tokio::test]
    async fn the_checker_is_healthy_until_a_run_leaves_applications_not_running() {
        let health = AppsLoaderHealth::default();
        let ctx = HealthCheckContext::default();
        assert!(health.check(&ctx).await.is_ok());

        health.record(1);
        match health.check(&ctx).await {
            Err(HealthCheckError::CheckFailed(message)) => {
                assert_eq!(message, "1 application(s) not running")
            }
            other => panic!("{other:?}"),
        }

        health.record(0);
        assert!(
            health.check(&ctx).await.is_ok(),
            "a clean run clears the degraded state"
        );
        assert!(!health.is_critical());
        assert_eq!(health.name(), "wasm-apps-loader");
    }

    #[test]
    fn the_message_is_only_a_count_and_names_no_tenant_or_application() {
        let health = AppsLoaderHealth::default();
        assert_eq!(message(&health), None);

        // The report knows tenant and application names; the health record takes a count only,
        // so none of them can reach the message (the log carries them).
        use crate::wasm_apps_loader::{LoadOutcome, LoadedApp, LoaderReport};
        let failed = |tenant: &str, name: &str| LoadedApp {
            tenant_id: tenant.to_string(),
            name: name.to_string(),
            outcome: LoadOutcome::StartFailed("path /etc/secret".to_string()),
        };
        let report = LoaderReport {
            apps: vec![
                failed("tenant-secret", "app-secret"),
                failed("other-tenant", "other-app"),
            ],
        };
        finish_loader_run(&health, Ok(Ok(report)));

        let text = message(&health).unwrap();
        assert_eq!(text, "2 application(s) not running");
        for name in ["tenant-secret", "app-secret", "other-tenant", "other-app"] {
            assert!(!text.contains(name), "{text}");
        }
    }

    #[test]
    fn a_failed_run_is_reported_without_any_detail() {
        let health = AppsLoaderHealth::default();
        health.record_run_failed();
        assert_eq!(
            message(&health).as_deref(),
            Some("the apps directory loader did not complete")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_checker_is_registered_before_any_run_and_exists_without_a_reporter() {
        let (reporter, _service) = plexspaces_actor::PlexSpacesHealthReporter::new();
        let reporter = Arc::new(reporter);
        let health = register_loader_health(Some(reporter.clone())).await;
        // The reporter holds the checker the caller got back: recording is visible to it.
        health.record(1);
        reporter.mark_startup_complete(None).await;
        let (ready, text) = reporter.check_readiness().await;
        assert!(ready);
        assert_eq!(
            text,
            "Degraded mode: non-critical dependencies unhealthy: wasm-apps-loader"
        );

        let detached = register_loader_health(None).await;
        detached.record(1);
        assert!(message(&detached).is_some());
    }

    #[tokio::test]
    async fn a_failed_run_and_a_panicked_loader_task_both_record_degraded_health() {
        use crate::wasm_apps_loader::{LoaderReport, WasmAppsLoaderError};
        let failed = AppsLoaderHealth::default();
        let loader_error = WasmAppsLoaderError::Deployment("secret path /etc".into());
        finish_loader_run(&failed, Ok(Err(loader_error)));
        assert_eq!(
            message(&failed).as_deref(),
            Some("the apps directory loader did not complete")
        );

        let panicked = AppsLoaderHealth::default();
        let join_error = tokio::spawn(async { panic!("loader bug") })
            .await
            .unwrap_err();
        assert!(join_error.is_panic());
        finish_loader_run(&panicked, Err(join_error));
        assert_eq!(
            message(&panicked).as_deref(),
            Some("the apps directory loader did not complete")
        );

        let clean = AppsLoaderHealth::default();
        clean.record(2);
        finish_loader_run(&clean, Ok(Ok(LoaderReport::default())));
        assert_eq!(message(&clean), None, "a clean run clears earlier failures");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_run_makes_the_node_report_degraded_readiness_not_unready() {
        let (reporter, _service) = plexspaces_actor::PlexSpacesHealthReporter::new();
        let health = Arc::new(AppsLoaderHealth::default());
        reporter.register_readiness_checker(health.clone()).await;
        health.record(1);
        reporter.mark_startup_complete(None).await;

        let (ready, message) = reporter.check_readiness().await;

        assert!(ready, "a non-critical failure leaves the node ready");
        assert_eq!(
            message,
            "Degraded mode: non-critical dependencies unhealthy: wasm-apps-loader"
        );
    }
}

/// Logs what a batch start of the release did: one error per group that could not be ordered,
/// one per application that failed or may still be running, one summary.
fn log_release_start(report: &StartReport) {
    for group in &report.groups {
        if let Some(error) = &group.invalid {
            tracing::error!(error = %error, "A dependency group of the release was not started");
        }
    }
    let mut started = 0usize;
    for app in report.apps() {
        match &app.outcome {
            StartOutcome::Started => started += 1,
            StartOutcome::Failed(cause) => tracing::error!(
                application = %app.name,
                tenant_id = %app.tenant_id,
                error = %cause,
                "Failed to auto-start application from release config"
            ),
            StartOutcome::RollbackFailed(reason) => tracing::error!(
                application = %app.name,
                tenant_id = %app.tenant_id,
                error = %reason,
                "Application of a failed release group may still be running"
            ),
            _ => {}
        }
    }
    if report.is_success() {
        tracing::info!(started, "Auto-started applications from release config");
    } else {
        tracing::warn!(
            started,
            "Auto-start of the release finished with failed dependency groups"
        );
    }
}

impl Node {
    /// The context under which the node starts and stops an application of its release config:
    /// the tenant the spec names, or the no-auth tenant when authentication is disabled (the
    /// rule a startup deploy registers it under), with the application name as namespace.
    /// `None` (logged) when auth is enabled and the spec names no tenant: such an application
    /// cannot have been registered, so the node leaves it alone.
    pub(super) async fn release_application_context(
        &self,
        app_config: &ApplicationSpec,
    ) -> Option<RequestContext> {
        let auth_disabled = self.service_locator.is_auth_disabled().await;
        let Some(tenant) =
            plexspaces_common::unauthenticated_deploy_tenant(&app_config.tenant_id, auth_disabled)
        else {
            tracing::warn!(
                application = %app_config.name,
                "Application in release config names no tenant_id and auth is enabled; skipping"
            );
            return None;
        };
        // A reserved tenant name is refused for a release entry like at every other door.
        if let Err(error) = plexspaces_common::validate_tenant_name(&tenant, !auth_disabled) {
            tracing::warn!(
                application = %app_config.name,
                error = %error,
                "Application in release config names an unusable tenant_id; skipping"
            );
            return None;
        }
        // tenant-source: the tenant of the release spec entry (or the no-auth tenant); an
        // application id is a namespace, so the name is the namespace. Release start and stop
        // serve no request.
        Some(RequestContext::new_without_auth(
            tenant,
            app_config.name.clone(),
        ))
    }

    /// Auto-start applications from Release if configured.
    ///
    /// Decision: the `auto_start` applications start together in one
    /// `ApplicationManager::start_many`, all-or-nothing per dependency group, and the node keeps
    /// booting on a failure (docs/detailed-design.md, "Release auto-start").
    ///
    /// The `release_spec` read guard is held only while the batch is collected, not while it
    /// starts (a start can take minutes and would block a writer and the shutdown's reader).
    pub(super) async fn auto_start_release_applications(&self) {
        let targets = self.auto_start_targets().await;
        if targets.is_empty() {
            return;
        }
        match self.application_manager.start_many(&targets).await {
            Ok(report) => log_release_start(&report),
            Err(e) => tracing::error!(
                error = %e,
                "Failed to auto-start applications from release config"
            ),
        }
    }

    /// The registered, enabled, `auto_start` applications of the release with the context to
    /// start each under.
    async fn auto_start_targets(&self) -> Vec<(RequestContext, String)> {
        let release_spec = self.release_spec.read().await;
        let Some(ref spec) = *release_spec else {
            return Vec::new();
        };
        let mut targets = Vec::new();
        for app_config in &spec.applications {
            // Only auto-start if enabled and auto_start is true
            if !app_config.enabled || !app_config.auto_start {
                continue;
            }

            let Some(ctx) = self.release_application_context(app_config).await else {
                continue;
            };

            // Check if application is registered
            let app_state = ApplicationManagerTrait::get_state(
                self.application_manager.as_ref(),
                &ctx,
                &app_config.name,
            )
            .await;
            if app_state.is_none() {
                tracing::warn!(
                    application = %app_config.name,
                    "Application in release config is not registered, skipping auto-start"
                );
                continue;
            }

            // Environment variables are already in ApplicationSpec.
            targets.push((ctx, app_config.name.clone()));
        }
        targets
    }

    /// The configured auto-deploy directory of WASM applications, if any.
    pub(super) async fn wasm_apps_directory(&self) -> Option<String> {
        self.release_spec
            .read()
            .await
            .as_ref()
            .and_then(|spec| spec.runtime.as_ref())
            .map(|runtime| runtime.wasm_apps_directory.clone())
            .filter(|s| !s.is_empty())
    }

    #[cfg(feature = "wasm")]
    /// Deploys every WASM application of `wasm_apps_dir_str` in a background task.
    ///
    /// Design decision: the node keeps booting whatever the loader finds. Applications that
    /// are not running afterwards (a failed registration, a failed start, a group left out
    /// because of either) make the node report degraded health through the health reporter it
    /// already owns: a non-critical readiness checker, `wasm-apps-loader`, lists the first
    /// applications and their causes; the node stays ready. Rejected alternatives: failing
    /// readiness (one broken application would take a healthy node out of rotation) and a new
    /// method on the reporter.
    pub(super) async fn spawn_wasm_apps_auto_deploy(
        &self,
        wasm_apps_dir_str: String,
        node_connectivity: Arc<dyn plexspaces_actor::NodeConnectivity>,
    ) -> Result<(), super::error::NodeError> {
        let metrics = self.lookup_metrics_service().await?;
        let durability = self.guest_durability().await;
        let service_locator_for_deploy = self.service_locator.clone();
        let shutdown_grace = self.configured_shutdown_grace().await;
        let wasm_runtime = self.ensure_wasm_runtime().await?;
        // Registered BEFORE the loader is spawned, so the checker exists whenever it finishes.
        let health = register_loader_health(self.health_reporter().await).await;
        let application_manager = self.application_manager();
        let loader = tokio::spawn(async move {
            let wasm_apps_dir = std::path::PathBuf::from(&wasm_apps_dir_str);
            tracing::info!(
                wasm_apps_directory = %wasm_apps_dir_str,
                "Starting background auto-deploy of WASM applications"
            );
            crate::wasm_apps_loader::deploy_all_from_directory(
                &wasm_apps_dir,
                service_locator_for_deploy,
                Some(node_connectivity),
                shutdown_grace,
                metrics,
                durability,
                wasm_runtime,
                application_manager,
            )
            .await
        });
        // Supervised: a panic of the loader task is recorded as degraded health too.
        tokio::spawn(async move { finish_loader_run(&health, loader.await) });
        Ok(())
    }
}
