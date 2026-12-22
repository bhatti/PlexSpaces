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

//! Undeploy: graceful stop, unregistration, and tenant-scoped state cleanup.

use super::ApplicationServiceImpl;
use plexspaces_actor::grpc_request_context::{authorize, derive};
use plexspaces_actor::RequestContextExt;
use plexspaces_application::ApplicationError as AppError;
use plexspaces_common::release_config::{bounded_shutdown_limit, positive_duration};
use plexspaces_proto::application::v1::{UndeployApplicationRequest, UndeployApplicationResponse};
use std::time::Duration;
use tonic::{Request, Response, Status};

/// Refuses the whole undeploy of `application_id` unless the caller's grant covers every running
/// dependent the cascade would stop.
///
/// Decision: stopping an application stops its running dependents first, and those are other
/// application names, that is other namespaces, so each is authorized against the caller before
/// anything is stopped (a refusal after a partial stop would leave a half-undeployed cascade).
/// A missing application has no plan and is left to the caller's NotFound handling. Rejected
/// alternative: stopping only the dependents the caller covers (the dependency would then fail
/// to stop under a dependent that is still up).
async fn authorize_dependents(
    application_manager: &plexspaces_application::ApplicationManagerImpl,
    caller: &plexspaces_actor::RequestContext,
    scope: &plexspaces_actor::RequestContext,
    application_id: &str,
) -> Result<(), Status> {
    let Ok(plan) = application_manager.stop_plan(scope, application_id).await else {
        return Ok(());
    };
    plan.iter()
        .filter(|name| name.as_str() != application_id)
        .try_for_each(|name| authorize(caller, name))
}

/// The time an undeploy may take to stop the application: the request's `timeout` when it is
/// positive, else the limit the application declares, else the node's grace period; never more
/// than the shutdown maximum (a request of years would hold the application in `Stopping`).
///
/// Decision: the most specific limit wins and the last resort is the node's configured grace
/// period, handed to the service at build. Rejected: a constant here (it ignored the operator's
/// settings), a `ServiceLocator` accessor and a `NodeConfig` field (a new member or proto field
/// for one number the node already owns).
fn undeploy_limit(
    request: Option<&prost_types::Duration>,
    declared: Option<Duration>,
    node_grace: Duration,
) -> Duration {
    bounded_shutdown_limit(
        positive_duration(request)
            .or(declared)
            .unwrap_or(node_grace),
    )
}

impl ApplicationServiceImpl {
    pub(super) async fn undeploy(
        &self,
        request: Request<UndeployApplicationRequest>,
    ) -> Result<Response<UndeployApplicationResponse>, Status> {
        // Extract RequestContext for observability (tenant_id in logs)
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;
        let tenant_id = ctx.tenant_id().to_string();

        let req = request.into_inner();

        // OBSERVABILITY: Record metrics and log undeployment attempt
        self.count_application_event(
            "plexspaces_node_application_undeploy_attempts_total",
            &tenant_id,
            ctx.namespace(),
        );
        tracing::info!(
            application_id = %req.application_id,
            tenant_id = %tenant_id,
            "Undeploying application"
        );

        if req.application_id.is_empty() {
            return Err(Status::invalid_argument("application_id is required"));
        }
        // The id names a namespace to purge and a directory to delete; validate it before use.
        plexspaces_common::validate_application_id(&req.application_id)
            .map_err(|e| Status::invalid_argument(format!("application_id is invalid: {e}")))?;

        // The id names the namespace to stop and purge: authorize it before anything is touched.
        let scope = derive(&ctx, &req.application_id)?;

        // Get ApplicationManager from ServiceLocator
        let application_manager = self.get_application_manager().await?;
        authorize_dependents(&application_manager, &ctx, &scope, &req.application_id).await?;
        let declared = application_manager
            .declared_shutdown_timeout(&scope, &req.application_id)
            .await;
        let timeout = undeploy_limit(req.timeout.as_ref(), declared, self.shutdown_grace);
        tracing::info!(
            application_id = %req.application_id,
            timeout_seconds = timeout.as_secs_f64(),
            "Stopping application for undeploy"
        );
        let stopped = match self
            .stop_application(&application_manager, &scope, &req.application_id, timeout)
            .await
        {
            Ok(stopped) => stopped,
            Err(status) if status.code() == tonic::Code::NotFound => {
                return self.undeploy_stateless(&req, &scope, ctx.namespace()).await;
            }
            Err(status) => return Err(status),
        };

        let module_hash = self
            .unregister_application(&application_manager, &scope, &req.application_id)
            .await?;

        // Terminate all virtual actors and clean up namespace registrations.
        // Without this, CreateShardGroup workers accumulate in memory indefinitely.
        self.cleanup_namespace_for_undeploy(&scope).await?;

        self.evict_wasm_module(&req.application_id, module_hash.as_deref())
            .await;

        self.remove_wasm_app_directory(&tenant_id, &req.application_id)
            .await;

        // OBSERVABILITY: Log successful undeployment
        self.count_established_event(
            "plexspaces_node_application_undeploy_success_total",
            &tenant_id,
            ctx.namespace(),
        )
        .await;
        tracing::info!(
            application_id = %req.application_id,
            "Application undeployed successfully"
        );

        Ok(Response::new(UndeployApplicationResponse {
            request_id: req.request_id.clone(),
            success: true,
            error: None,
            stopped_applications: stopped,
        }))
    }

    /// Undeploy of an application the manager does not know for this tenant: only its persisted
    /// state and on-disk files are left to remove. Everything touched is scoped to the caller's
    /// tenant; when the tenant has no state, registration or directory for the id, the
    /// application does not exist for it and the result is `NotFound`.
    async fn undeploy_stateless(
        &self,
        req: &UndeployApplicationRequest,
        scope: &plexspaces_actor::RequestContext,
        namespace: &str,
    ) -> Result<Response<UndeployApplicationResponse>, Status> {
        let tenant_id = scope.tenant_id();
        let cleaned = self.cleanup_namespace_for_undeploy(scope).await?;
        let removed_files = self
            .remove_wasm_app_directory(tenant_id, &req.application_id)
            .await;
        if cleaned == 0 && !removed_files {
            return Err(Status::not_found(format!(
                "application '{}' not found",
                req.application_id
            )));
        }

        self.count_established_event(
            "plexspaces_node_application_undeploy_success_total",
            tenant_id,
            namespace,
        )
        .await;
        tracing::info!(
            application_id = %req.application_id,
            "Application undeployed successfully (stateless cleanup)"
        );

        Ok(Response::new(UndeployApplicationResponse {
            request_id: req.request_id.clone(),
            success: true,
            error: None,
            stopped_applications: Vec::new(),
        }))
    }

    /// Stops the application gracefully using the ApplicationManager directly. A missing
    /// application maps to `NotFound` so the caller can fall back to stateless cleanup.
    async fn stop_application(
        &self,
        application_manager: &plexspaces_application::ApplicationManagerImpl,
        ctx: &plexspaces_actor::RequestContext,
        application_id: &str,
        timeout: Duration,
    ) -> Result<Vec<String>, Status> {
        let stopped = application_manager
            .stop(ctx, application_id, timeout)
            .await
            .map_err(|e| {
                // Only the manager's own NotFound means "no such application"; any other
                // failure (including an error that merely says "not found", such as a missing
                // actor) leaves the application registered and must not trigger the
                // destructive stateless cleanup.
                if matches!(e, AppError::NotFound(_)) {
                    Status::not_found(e.to_string())
                } else {
                    tracing::error!(
                        tenant_id = %ctx.tenant_id(),
                        application_id = %application_id,
                        error = %e,
                        "Undeploy failed: Failed to stop application"
                    );
                    crate::internal_failure::internal_failure("stop application", &e)
                }
            })?;
        // The manager stops running dependents before the application; they stay registered, and
        // the response lists them (`stopped_applications`).
        if stopped.len() > 1 {
            tracing::info!(
                tenant_id = %ctx.tenant_id(),
                application_id = %application_id,
                stopped = ?stopped,
                "Undeploy also stopped the running dependents of the application"
            );
        }
        Ok(stopped)
    }

    /// Unregisters the application after a successful stop; returns the module hash of WASM apps.
    async fn unregister_application(
        &self,
        application_manager: &plexspaces_application::ApplicationManagerImpl,
        ctx: &plexspaces_actor::RequestContext,
        application_id: &str,
    ) -> Result<Option<String>, Status> {
        application_manager
            .unregister(ctx, application_id)
            .await
            .map_err(|e| {
                tracing::error!(
                    tenant_id = %ctx.tenant_id(),
                    application_id = %application_id,
                    error = %e,
                    "Undeploy failed: Failed to unregister application"
                );
                crate::internal_failure::internal_failure("unregister application", &e)
            })
    }

    /// Evicts the WASM module from the runtime cache to avoid memory leaks.
    async fn evict_wasm_module(&self, application_id: &str, module_hash: Option<&str>) {
        if let Some(hash) = module_hash {
            #[cfg(feature = "wasm")]
            if let Ok(wasm_runtime) = self.get_wasm_runtime() {
                if wasm_runtime.evict_module(hash).await {
                    tracing::debug!(
                        application_id = %application_id,
                        module_hash = %hash,
                        "WASM module evicted from cache on undeploy"
                    );
                }
            }
            #[cfg(not(feature = "wasm"))]
            let _ = (application_id, hash);
        }
    }

    /// Removes the tenant's on-disk app directory `<wasm_apps_directory>/<tenant>/<application_id>`
    /// and returns whether one was removed. Non-fatal: a failure is logged so undeploy still
    /// succeeds. Another tenant's directory of the same application id is never touched.
    async fn remove_wasm_app_directory(&self, tenant_id: &str, application_id: &str) -> bool {
        let wasm_apps_dir = self
            .service_locator
            .get_runtime_config()
            .await
            .map(|rc| rc.wasm_apps_directory)
            .unwrap_or_default();

        if wasm_apps_dir.is_empty() {
            return false;
        }

        match plexspaces_common::remove_app_storage_dir(
            std::path::Path::new(&wasm_apps_dir),
            tenant_id,
            application_id,
        ) {
            Ok(removed) => {
                if removed {
                    tracing::info!(
                        tenant_id = %tenant_id,
                        application_id = %application_id,
                        "Removed WASM app directory on undeploy"
                    );
                }
                removed
            }
            Err(e) => {
                tracing::warn!(
                    tenant_id = %tenant_id,
                    application_id = %application_id,
                    error = %e,
                    "Failed to remove WASM app directory on undeploy"
                );
                false
            }
        }
    }

    /// Terminates the tenant's virtual actors of the application namespace and purges its
    /// journal state and object registrations. Returns how many items existed, so a caller can
    /// tell "nothing there" from "cleaned up".
    async fn cleanup_namespace_for_undeploy(
        &self,
        ctx: &plexspaces_actor::RequestContext,
    ) -> Result<u64, Status> {
        // `ctx` is the application scope: the caller's context derived into the application's
        // namespace (see `derive` in `undeploy`), so the purge stays within the caller's grant.
        let namespace = ctx.namespace().to_string();
        let application_id = namespace.as_str();

        let virtual_cleanup =
            if let Some(manager) = self.service_locator.virtual_actor_manager().await {
                manager
                    .unregister_namespace(ctx.tenant_id(), &namespace)
                    .await
            } else {
                plexspaces_actor::virtual_actor_manager::VirtualActorNamespaceCleanup::default()
            };

        // Both steps run even when the first fails, so a failed journal purge does not leave
        // object registrations of the dead application behind; the failures are reported together.
        let mut cleanup_errors: Vec<String> = Vec::new();
        let mut purged_records = 0_u64;
        if let Some(journal_storage) = self.service_locator.get_scoped_purge().await {
            // One scoped purge covers every actor of the application's tenant and namespace.
            match journal_storage.purge_namespace(&ctx).await {
                Ok(purged) => purged_records += purged,
                Err(e) => cleanup_errors.push(format!("purge namespace state: {e}")),
            }
        }

        let removed_registrations =
            if let Some(object_registry) = self.service_locator.get_object_registry().await {
                match object_registry.unregister_all(&ctx).await {
                    Ok(removed) => removed,
                    Err(e) => {
                        cleanup_errors.push(format!("purge object registrations: {e}"));
                        0
                    }
                }
            } else {
                0
            };

        tracing::info!(
            application_id = %application_id,
            namespace = %namespace,
            removed_virtual_types = virtual_cleanup.actor_types.len(),
            removed_virtual_instances = virtual_cleanup.actor_ids.len(),
            purged_records = purged_records,
            removed_registrations = removed_registrations,
            failed_steps = cleanup_errors.len(),
            "Stateless undeploy cleanup completed"
        );

        if cleanup_errors.is_empty() {
            Ok(virtual_cleanup.actor_types.len() as u64
                + virtual_cleanup.actor_ids.len() as u64
                + purged_records
                + removed_registrations as u64)
        } else {
            Err(crate::internal_failure::internal_failure(
                "undeploy cleanup",
                &format!(
                    "'{}' had failed steps: {}",
                    application_id,
                    cleanup_errors.join("; ")
                ),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceLocatorImpl;
    use async_trait::async_trait;
    use plexspaces_application::{Application, ApplicationManagerImpl, ApplicationNode};
    use plexspaces_proto::application::v1::application_service_server::ApplicationService;
    use plexspaces_proto::node::v1::RuntimeConfig;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tonic::metadata::MetadataValue;

    fn proto_secs(seconds: i64) -> Option<prost_types::Duration> {
        Some(prost_types::Duration { seconds, nanos: 0 })
    }

    const GRACE: Duration = Duration::from_secs(25);

    #[test]
    fn a_positive_request_timeout_wins_over_the_spec_and_the_node_grace() {
        let limit = undeploy_limit(proto_secs(5).as_ref(), Some(Duration::from_secs(40)), GRACE);
        assert_eq!(limit, Duration::from_secs(5));
    }

    #[test]
    fn a_zero_or_missing_request_timeout_falls_to_the_spec() {
        let declared = Some(Duration::from_secs(40));
        assert_eq!(
            undeploy_limit(proto_secs(0).as_ref(), declared, GRACE),
            Duration::from_secs(40)
        );
        assert_eq!(
            undeploy_limit(proto_secs(-1).as_ref(), declared, GRACE),
            Duration::from_secs(40)
        );
        assert_eq!(
            undeploy_limit(None, declared, GRACE),
            Duration::from_secs(40)
        );
    }

    #[test]
    fn an_unset_spec_limit_falls_to_the_node_grace() {
        assert_eq!(undeploy_limit(None, None, GRACE), GRACE);
        assert_eq!(undeploy_limit(proto_secs(0).as_ref(), None, GRACE), GRACE);
    }

    #[test]
    fn a_limit_beyond_the_shutdown_maximum_is_cut_to_it() {
        let maximum =
            Duration::from_secs(plexspaces_common::release_config::MAX_SHUTDOWN_TIMEOUT_SECONDS);
        let one_year = 365 * 24 * 60 * 60;
        for request in [
            proto_secs(i64::MAX),
            proto_secs(one_year),
            proto_secs(1 << 61),
        ] {
            assert_eq!(
                undeploy_limit(request.as_ref(), None, GRACE),
                maximum,
                "{request:?}"
            );
        }
        // A declared or node limit too large for the clamp at its source is cut here as well.
        assert_eq!(undeploy_limit(None, Some(Duration::MAX), GRACE), maximum);
        assert_eq!(undeploy_limit(None, None, Duration::MAX), maximum);
    }

    /// An application that declares `declared` as its stop limit and records the limit it is
    /// stopped with.
    struct RecordsStopLimit {
        name: &'static str,
        declared: Option<prost_types::Duration>,
        limits: Arc<std::sync::Mutex<Vec<Duration>>>,
    }
    #[async_trait]
    impl Application for RecordsStopLimit {
        fn name(&self) -> &str {
            self.name
        }
        fn version(&self) -> &str {
            "1.0.0"
        }
        fn settings(&self) -> plexspaces_application::ApplicationSettings<'_> {
            plexspaces_application::ApplicationSettings {
                dependencies: &[],
                start_timeout: None,
                shutdown_timeout: self.declared.as_ref(),
                restart_policy: None,
            }
        }
        async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), AppError> {
            Ok(())
        }
        async fn stop(&mut self, limit: Duration) -> Result<(), AppError> {
            self.limits.lock().unwrap().push(limit);
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn undeploy_stops_the_application_with_the_resolved_limit() {
        let apps = TempDir::new().unwrap();
        let (service, manager) = service(apps.path()).await;
        // (request, declared, expected): the request wins, else the declared limit, else the
        // grace. The application is handed that limit less a fifth (at most 5 s) kept for its
        // force-stop.
        let cases = [
            (
                "by-request",
                proto_secs(7),
                proto_secs(40),
                Duration::from_millis(5_600),
            ),
            ("by-declared", None, proto_secs(40), Duration::from_secs(35)),
            ("by-grace", None, None, Duration::from_secs(20)),
        ];
        for (name, request, declared, expected) in cases {
            let limits = Arc::new(std::sync::Mutex::new(Vec::new()));
            let ctx = plexspaces_actor::RequestContext::new_without_auth(
                "acme".to_string(),
                name.to_string(),
            );
            manager
                .register(
                    &ctx,
                    Box::new(RecordsStopLimit {
                        name,
                        declared,
                        limits: limits.clone(),
                    }),
                )
                .await
                .unwrap();
            manager.start(&ctx, name).await.unwrap();
            let mut undeploy = undeploy_request("acme", name);
            undeploy.get_mut().timeout = request;

            service.undeploy_application(undeploy).await.unwrap();

            assert_eq!(*limits.lock().unwrap(), [expected], "{name}");
        }
    }

    struct NoopNode;
    impl ApplicationNode for NoopNode {
        fn id(&self) -> &str {
            "test-node"
        }
        fn listen_addr(&self) -> &str {
            "127.0.0.1:0"
        }
    }

    /// An application whose stop fails with an error that merely mentions "not found".
    struct StopFailsWithNotFoundText;
    #[async_trait]
    impl Application for StopFailsWithNotFoundText {
        fn name(&self) -> &str {
            "chat"
        }
        fn version(&self) -> &str {
            "1.0.0"
        }
        async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), AppError> {
            Ok(())
        }
        async fn stop(&mut self, _limit: Duration) -> Result<(), AppError> {
            Err(AppError::ActorStopFailed(
                "worker".to_string(),
                "actor worker not found".to_string(),
            ))
        }
    }

    async fn service(apps_dir: &Path) -> (ApplicationServiceImpl, Arc<ApplicationManagerImpl>) {
        let locator = Arc::new(ServiceLocatorImpl::new());
        locator
            .register_runtime_config(RuntimeConfig {
                wasm_apps_directory: apps_dir.to_string_lossy().into_owned(),
                security: Some(plexspaces_proto::node::v1::SecurityConfig {
                    disable_auth: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await;
        let manager = Arc::new(ApplicationManagerImpl::new());
        manager.set_node_context(Arc::new(NoopNode)).await;
        locator.register_application_manager(manager.clone()).await;
        (
            ApplicationServiceImpl::new(
                locator,
                None,
                GRACE,
                std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
            )
            .with_application_manager(manager.clone()),
            manager,
        )
    }

    fn undeploy_request(tenant: &str, application_id: &str) -> Request<UndeployApplicationRequest> {
        let mut request = Request::new(UndeployApplicationRequest {
            request_id: "r".to_string(),
            application_id: application_id.to_string(),
            timeout: None,
        });
        request
            .metadata_mut()
            .insert("x-tenant-id", MetadataValue::try_from(tenant).unwrap());
        request
    }

    fn write_app_dir(apps_dir: &Path, tenant: &str, application_id: &str) {
        let dir = apps_dir.join(tenant).join(application_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.wasm"), b"\0asm\x01\0\0\0").unwrap();
    }

    #[tokio::test]
    async fn a_traversal_application_id_is_rejected_before_anything_is_deleted() {
        let apps = TempDir::new().unwrap();
        let victim = apps.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        let (service, _) = service(&apps.path().join("apps")).await;

        for id in ["../victim", "..", "/etc", "a/b"] {
            let status = service
                .undeploy_application(undeploy_request("acme", id))
                .await
                .unwrap_err();
            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{id}");
        }
        assert!(victim.exists());
    }

    #[tokio::test]
    async fn stateless_undeploy_removes_only_the_callers_tenant_directory() {
        let apps = TempDir::new().unwrap();
        write_app_dir(apps.path(), "acme", "chat");
        write_app_dir(apps.path(), "globex", "chat");
        let (service, _) = service(apps.path()).await;

        service
            .undeploy_application(undeploy_request("acme", "chat"))
            .await
            .unwrap();

        assert!(!apps.path().join("acme/chat").exists());
        assert!(apps.path().join("globex/chat/app.wasm").exists());
    }

    #[tokio::test]
    async fn undeploying_an_application_the_tenant_does_not_have_is_not_found() {
        let apps = TempDir::new().unwrap();
        write_app_dir(apps.path(), "globex", "chat");
        let (service, _) = service(apps.path()).await;

        let status = service
            .undeploy_application(undeploy_request("acme", "chat"))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::NotFound);
        assert!(apps.path().join("globex/chat/app.wasm").exists());
    }

    #[tokio::test]
    async fn a_stop_error_that_mentions_not_found_leaves_the_application_and_its_files() {
        let apps = TempDir::new().unwrap();
        write_app_dir(apps.path(), "acme", "chat");
        let (service, manager) = service(apps.path()).await;
        let ctx = plexspaces_actor::RequestContext::new_without_auth(
            "acme".to_string(),
            "chat".to_string(),
        );
        manager
            .register(&ctx, Box::new(StopFailsWithNotFoundText))
            .await
            .unwrap();
        manager.start(&ctx, "chat").await.unwrap();

        let status = service
            .undeploy_application(undeploy_request("acme", "chat"))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::Internal);
        assert!(
            apps.path().join("acme/chat/app.wasm").exists(),
            "a failed stop must not run the destructive cleanup"
        );
    }

    /// An application that declares dependencies and nothing else.
    struct Dependent {
        name: &'static str,
        dependencies: Vec<String>,
    }

    #[async_trait::async_trait]
    impl plexspaces_application::Application for Dependent {
        fn name(&self) -> &str {
            self.name
        }
        fn version(&self) -> &str {
            "1.0.0"
        }
        fn settings(&self) -> plexspaces_application::ApplicationSettings<'_> {
            plexspaces_application::ApplicationSettings {
                dependencies: &self.dependencies,
                start_timeout: None,
                shutdown_timeout: None,
                restart_policy: None,
            }
        }
        async fn start(
            &mut self,
            _node: Arc<dyn plexspaces_application::ApplicationNode>,
        ) -> Result<(), plexspaces_application::ApplicationError> {
            Ok(())
        }
        async fn stop(
            &mut self,
            _limit: Duration,
        ) -> Result<(), plexspaces_application::ApplicationError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn undeploying_a_dependency_lists_the_dependents_it_stopped_first() {
        let apps = TempDir::new().unwrap();
        let (service, manager) = service(apps.path()).await;
        let ctx = |name: &str| {
            plexspaces_actor::RequestContext::new_without_auth("acme".to_string(), name.to_string())
        };
        manager
            .register(
                &ctx("db"),
                Box::new(Dependent {
                    name: "db",
                    dependencies: vec![],
                }),
            )
            .await
            .unwrap();
        manager
            .register(
                &ctx("web"),
                Box::new(Dependent {
                    name: "web",
                    dependencies: vec!["db".to_string()],
                }),
            )
            .await
            .unwrap();
        manager.start(&ctx("web"), "web").await.unwrap();

        let response = service
            .undeploy_application(undeploy_request("acme", "db"))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(response.stopped_applications, ["web", "db"]);
        // Only the undeployed application is unregistered; its dependent stays, stopped.
        assert_eq!(
            plexspaces_actor::ApplicationManager::get_state(manager.as_ref(), &ctx("web"), "web")
                .await,
            Some(plexspaces_proto::v1::application::ApplicationState::ApplicationStateStopped)
        );
        assert_eq!(
            plexspaces_actor::ApplicationManager::get_state(manager.as_ref(), &ctx("db"), "db")
                .await,
            None
        );
    }
}
