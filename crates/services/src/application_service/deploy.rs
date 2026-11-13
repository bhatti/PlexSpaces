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

//! Deploy: WASM-module and native-spec deployment paths, each as named steps.

use super::{create_default_application_spec, ApplicationServiceImpl};
use plexspaces_actor::grpc_request_context::authorize;
use plexspaces_actor::RequestContextExt;
use plexspaces_proto::application::v1::{
    ApplicationSpec, ApplicationStatus, DeployApplicationRequest, DeployApplicationResponse,
};
use plexspaces_proto::wasm::v1::WasmModule;
use plexspaces_wasm_runtime::WasmDeploymentService;
use tonic::{Request, Response, Status};

/// Whether a WASM deployment starts the application it registers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StartMode {
    /// Register and start (the `DeployApplication` RPC).
    Immediate,
    /// Register only; the caller starts the registered applications together, so the manager
    /// can order them by their dependencies (the apps-directory loader at node boot).
    Deferred,
}

impl ApplicationServiceImpl {
    pub(super) async fn deploy(
        &self,
        request: Request<DeployApplicationRequest>,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        self.deploy_with(request, StartMode::Immediate)
            .await
            .map(|(response, _)| response)
    }

    /// Registers a WASM deployment WITHOUT starting it and returns the context to start it under
    /// (see [`Self::start_registered`]). Same validation, tenant resolution and registration as
    /// `DeployApplication`. A request without a WASM module is rejected.
    pub async fn register_wasm_deployment(
        &self,
        request: Request<DeployApplicationRequest>,
    ) -> Result<plexspaces_actor::RequestContext, Status> {
        self.deploy_with(request, StartMode::Deferred)
            .await
            .map(|(_, ctx)| ctx)
    }

    /// Starts applications registered by [`Self::register_wasm_deployment`] in one
    /// dependency-ordered batch (`ApplicationManager::start_many`). Each dependency group
    /// starts or rolls back on its own: a dependency cycle or a missing dependency keeps only
    /// its group from starting, and the report names every application and what happened.
    pub async fn start_registered(
        &self,
        targets: &[(plexspaces_actor::RequestContext, String)],
    ) -> Result<plexspaces_application::application_manager::StartReport, Status> {
        let application_manager = self.get_application_manager().await?;
        application_manager
            .start_many(targets)
            .await
            .map_err(|e| Status::internal(format!("Failed to start applications: {e}")))
    }

    /// Whether `ctx`'s tenant has an application called `name`. The apps-directory loader uses
    /// it to treat an already registered application as a start candidate when it runs again.
    pub async fn is_registered(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        name: &str,
    ) -> Result<bool, Status> {
        let application_manager = self.get_application_manager().await?;
        Ok(plexspaces_actor::ApplicationManager::get_state(application_manager.as_ref(), ctx, name)
            .await
            .is_some())
    }

    async fn deploy_with(
        &self,
        request: Request<DeployApplicationRequest>,
        start: StartMode,
    ) -> Result<(Response<DeployApplicationResponse>, plexspaces_actor::RequestContext), Status> {
        let (metadata, extensions, mut req) = request.into_parts();
        let (ctx, is_api_deployment) = self
            .deployment_context(
                &metadata,
                &extensions,
                req.config.as_ref().map(|c| c.tenant_id.as_str()).unwrap_or_default(),
            )
            .await?;
        let tenant_id = ctx.tenant_id().to_string();
        let namespace = ctx.namespace().to_string();

        // OBSERVABILITY: Record metrics and log deployment attempt
        self.count_application_event("plexspaces_node_application_deploy_attempts_total", &tenant_id, &namespace);
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                application_id = %req.application_id,
                application_name = %req.name,
                tenant_id = %tenant_id,
                namespace = %namespace,
                version = %req.version,
                has_wasm_module = req.wasm_module.is_some(),
                has_config = req.config.is_some(),
                "Deploying application"
            );
        }

        validate_deploy_request(&req)?;
        // The application runs in the namespace of its id: refuse an id the caller's grant does
        // not cover before anything is registered. The deployment itself keeps the caller's
        // context (the manager keys applications by tenant and name, not by namespace), but the
        // module is stored under the application's namespace (see `register_wasm_module`).
        authorize(&ctx, &req.application_id)?;

        if let Some(wasm_module) = req.wasm_module.take() {
            let response = self
                .deploy_wasm(&ctx, is_api_deployment, &req, wasm_module, start)
                .await?;
            return Ok((response, ctx));
        }
        if start == StartMode::Deferred {
            return Err(Status::invalid_argument("a deferred start needs a WASM module"));
        }
        let response = self.deploy_native(&ctx, req).await?;
        Ok((response, ctx))
    }

    /// Deploys a WASM module and, unless the start is deferred, starts the application built
    /// around it.
    async fn deploy_wasm(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        is_api_deployment: bool,
        req: &DeployApplicationRequest,
        wasm_module: WasmModule,
        start: StartMode,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        let tenant_id = ctx.tenant_id().to_string();
        let namespace = ctx.namespace().to_string();
        let app_name = req.application_id.clone();
        let (application_manager, module_hash, spec) = self
            .register_wasm_module(ctx, is_api_deployment, req, &wasm_module)
            .await?;
        let seed_nodes = spec.seed_nodes.clone();

        if start == StartMode::Deferred {
            // Design decision: a deferred deployment is registered, not deployed-and-running, so
            // it answers `Loading` and does not count `deploy_success`; the caller's batch start
            // reports the outcome (the apps-directory loader counts it per application).
            self.connect_seed_nodes(&req.application_id, seed_nodes).await;
            tracing::info!(
                application_id = %req.application_id,
                application_name = %app_name,
                tenant_id = %tenant_id,
                "WASM application registered; start deferred to the caller"
            );
            return Ok(Response::new(registered_response(req)));
        }
        // Namespace is always derived from the application name (spec.name).
        self.start_wasm_application(ctx, &application_manager, req, &app_name, &tenant_id, &app_name, seed_nodes)
            .await?;

        // OBSERVABILITY: Log successful deployment with metrics
        self.count_established_event("plexspaces_node_application_deploy_success_total", &tenant_id, &namespace).await;
        tracing::info!(
            application_id = %req.application_id,
            application_name = %app_name,
            version = %req.version,
            module_hash = %module_hash,
            namespace = %app_name,
            tenant_id = %tenant_id,
            "WASM application deployed and started successfully"
        );

        Ok(Response::new(running_response(req)))
    }

    /// Deploys the module, registers the application built around it and saves it for an API
    /// deployment. Returns the manager, the module hash and the spec the application runs under.
    async fn register_wasm_module(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        is_api_deployment: bool,
        req: &DeployApplicationRequest,
        wasm_module: &WasmModule,
    ) -> Result<(std::sync::Arc<plexspaces_application::ApplicationManagerImpl>, String, ApplicationSpec), Status> {
        let tenant_id = ctx.tenant_id().to_string();
        let wasm_runtime = self.get_wasm_runtime().await?;
        // Decision: the module is scoped to the namespace of the application id (the one the
        // caller was authorized for), never to the caller's own namespace, which is empty for a
        // restricted token that sent no `x-namespace`. Rejected alternative: authorizing the
        // caller's context (it would refuse a legitimate deploy that names its target in the body).
        let module_hash = self
            .deploy_wasm_module(&wasm_runtime, wasm_module, req, &tenant_id, &req.application_id)
            .await?;

        // Store in ApplicationManager by application_id; use name (or application_id) as display name
        let app_name = req.application_id.clone();
        let (display_name, spec) = self.prepare_wasm_spec(req, &tenant_id).await?;
        let application_manager = self
            .register_wasm_application(
                ctx,
                req,
                WasmApplicationParts {
                    app_name: app_name.clone(),
                    display_name,
                    version: req.version.clone(),
                    module_hash: module_hash.clone(),
                    runtime: wasm_runtime,
                    spec: spec.clone(),
                },
            )
            .await?;
        self.save_wasm_app_if_api_deployment(
            is_api_deployment,
            &tenant_id,
            &app_name,
            &wasm_module.module_bytes,
            &spec,
        )
        .await;
        Ok((application_manager, module_hash, spec))
    }

    /// The display name and the validated spec a WASM deployment runs under.
    async fn prepare_wasm_spec(
        &self,
        req: &DeployApplicationRequest,
        tenant_id: &str,
    ) -> Result<(String, ApplicationSpec), Status> {
        let app_display_name = if req.name.is_empty() {
            req.application_id.clone()
        } else {
            req.name.clone()
        };
        let merged_config = wasm_application_spec(req, tenant_id, &app_display_name);
        self.validate_required_service_links(&merged_config).await?;
        Ok((app_display_name, merged_config))
    }

    /// Connects to the seed nodes, then starts the registered application.
    async fn start_wasm_application(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        application_manager: &plexspaces_application::ApplicationManagerImpl,
        req: &DeployApplicationRequest,
        app_name: &str,
        tenant_id: &str,
        final_namespace: &str,
        seed_nodes: Vec<String>,
    ) -> Result<(), Status> {
        let node_id_for_log = self
            .service_locator
            .get_node_config()
            .await
            .map(|c| c.id.clone())
            .unwrap_or_default();

        tracing::info!(
            application_id = %req.application_id,
            application_name = %app_name,
            node_id = %node_id_for_log,
            tenant_id = %tenant_id,
            namespace = %final_namespace,
            "Starting WASM application"
        );
        // Connect to ApplicationSpec.seed_nodes BEFORE start() so seeds are always
        // registered even if start() blocks for a long time (e.g. WASM compilation).
        self.connect_seed_nodes(&req.application_id, seed_nodes).await;

        // No rollback on failure: we return the first error so the client always sees the
        // original deploy/start failure, not any subsequent cleanup error.
        application_manager.start(ctx, app_name).await.map_err(|e| {
            tracing::error!(
                application_id = %req.application_id,
                application_name = %app_name,
                error = %e,
                "Failed to start WASM application"
            );
            start_error_status(&e)
        })?;
        Ok(())
    }

    /// Wraps the deployed module in a `WasmApplication` and registers it with the
    /// ApplicationManager, which is returned so the caller can start it.
    async fn register_wasm_application(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: &DeployApplicationRequest,
        parts: WasmApplicationParts,
    ) -> Result<std::sync::Arc<plexspaces_application::ApplicationManagerImpl>, Status> {
        let app_name = parts.app_name.clone();

        // Create WasmApplication from application crate
        use plexspaces_application::wasm_application::WasmApplication;
        let wasm_app = WasmApplication::new(
            parts.display_name,
            parts.app_name,
            parts.version,
            parts.module_hash,
            parts.runtime,
            Some(parts.spec),
        );
        let app: Box<dyn plexspaces_application::Application> = Box::new(wasm_app);

        // Register with ApplicationManager
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                application_id = %req.application_id,
                application_name = %app_name,
                deployment_type = "wasm",
                "Registering application with ApplicationManager"
            );
        }

        // Get ApplicationManager from ServiceLocator
        let application_manager = self.get_application_manager().await?;

        application_manager.register(ctx, app).await.map_err(|e| {
            tracing::error!(
                application_id = %req.application_id,
                application_name = %app_name,
                error = %e,
                "Failed to register WASM application"
            );
            Status::internal(format!("Failed to register application: {}", e))
        })?;
        Ok(application_manager)
    }

    /// Deploys the WASM module bytes into the runtime and returns the module hash.
    async fn deploy_wasm_module(
        &self,
        wasm_runtime: &std::sync::Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
        wasm_module: &WasmModule,
        req: &DeployApplicationRequest,
        tenant_id: &str,
        namespace: &str,
    ) -> Result<String, Status> {
        let deployment_service = WasmDeploymentService::new(wasm_runtime.clone());
        deployment_service
            .deploy_module_for_application(
                &wasm_module.name,
                &wasm_module.version,
                &wasm_module.module_bytes,
                tenant_id,
                namespace,
                req.config.is_some(),
            )
            .await
            .map_err(|e| {
                tracing::error!(
                    tenant_id = %tenant_id,
                    application_id = %req.application_id,
                    error = %e,
                    "Deploy failed: WASM module deployment"
                );
                Status::internal(format!("Failed to deploy WASM module: {}", e))
            })
    }

    /// Saves the WASM file to disk atomically ONLY if:
    /// 1. save_wasm_apps is enabled
    /// 2. This is an API deployment (HTTP/gRPC) - NOT auto-deploy on startup
    ///
    /// Auto-deploy should NOT save files (they're already on disk from previous API deployments).
    async fn save_wasm_app_if_api_deployment(
        &self,
        is_api_deployment: bool,
        tenant_id: &str,
        app_name: &str,
        wasm_bytes: &[u8],
        spec: &ApplicationSpec,
    ) {
        if is_api_deployment {
            if let Some(runtime_config) = self.service_locator.get_runtime_config().await {
                if runtime_config.save_wasm_apps && !runtime_config.wasm_apps_directory.is_empty() {
                    use crate::wasm_file_saver::save_wasm_app_atomically;
                    if let Err(e) = save_wasm_app_atomically(
                        &runtime_config.wasm_apps_directory,
                        tenant_id,
                        app_name,
                        wasm_bytes,
                        spec,
                        runtime_config.save_wasm_apps,
                    ) {
                        // Log error but don't fail deployment (non-fatal)
                        tracing::warn!(
                            app_name = %app_name,
                            error = %e,
                            "Failed to save WASM file and config to disk (deployment continues)"
                        );
                    }
                }
            }
        } else {
            tracing::debug!(
                app_name = %app_name,
                "Skipping WASM file save - this is an auto-deploy (file already on disk)"
            );
        }
    }

    /// Deploys an application described only by its `ApplicationSpec` (no WASM module).
    async fn deploy_native(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: DeployApplicationRequest,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        // Create Application from ApplicationSpec
        let config = req.config.clone().ok_or_else(|| {
            Status::invalid_argument("config is required (WASM deployment not yet implemented)")
        })?;

        let mut merged_config = config;
        merged_config.name = req.application_id.clone();
        merged_config.tenant_id = ctx.tenant_id().to_string();
        self.validate_required_service_links(&merged_config).await?;
        let seed_nodes = merged_config.seed_nodes.clone();

        self.register_and_start_native(ctx, &req, merged_config).await?;

        // Connect to ApplicationSpec.seed_nodes if configured (idempotent; already-connected are skipped)
        self.connect_seed_nodes(&req.application_id, seed_nodes).await;

        Ok(Response::new(running_response(&req)))
    }

    async fn register_and_start_native(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: &DeployApplicationRequest,
        merged_config: ApplicationSpec,
    ) -> Result<(), Status> {
        // Create Application instance from config; store by application_id
        let app_name = req.application_id.clone();
        use plexspaces_application::application_impl::SpecApplication;
        let spec_app = SpecApplication::new(merged_config);
        let app: Box<dyn plexspaces_application::Application> = Box::new(spec_app);

        // Get ApplicationManager from ServiceLocator
        let application_manager = self.get_application_manager().await?;

        // Register with ApplicationManager
        tracing::info!(
            application_id = %req.application_id,
            application_name = %app_name,
            "Registering native application with ApplicationManager"
        );
        application_manager.register(ctx, app).await.map_err(|e| {
            tracing::error!(
                application_id = %req.application_id,
                application_name = %app_name,
                error = %e,
                "Failed to register native application"
            );
            Status::internal(format!("Failed to register application: {}", e))
        })?;

        // Start application using ApplicationManager directly
        tracing::info!(
            application_id = %req.application_id,
            application_name = %app_name,
            "Starting native application"
        );
        application_manager.start(ctx, &app_name).await.map_err(|e| {
            tracing::error!(
                application_id = %req.application_id,
                application_name = %app_name,
                error = %e,
                "Failed to start native application"
            );
            start_error_status(&e)
        })?;

        tracing::info!(
            application_id = %req.application_id,
            application_name = %app_name,
            "Native application deployed and started successfully"
        );
        Ok(())
    }

    /// Rejects a spec whose `required_service_links` the runtime config cannot satisfy for the
    /// spec's tenant (unknown link or template, or a link whose `allowed_tenants` excludes it).
    async fn validate_required_service_links(&self, spec: &ApplicationSpec) -> Result<(), Status> {
        if spec.required_service_links.is_empty() {
            return Ok(());
        }
        let rt = self
            .service_locator
            .get_runtime_config()
            .await
            .ok_or_else(|| {
                Status::failed_precondition(
                    "ApplicationSpec.required_service_links set but RuntimeConfig not available",
                )
            })?;
        plexspaces_http_client::validate_application_service_links(
            &rt,
            &spec.tenant_id,
            &spec.required_service_links,
        )
        .map_err(Status::failed_precondition)
    }

    /// Connects to the spec's `seed_nodes` through the injected connectivity, if any.
    /// Failures are logged only: a deployment does not fail because a seed is unreachable.
    async fn connect_seed_nodes(&self, application_id: &str, seed_nodes: Vec<String>) {
        if seed_nodes.is_empty() {
            return;
        }
        if let Some(conn) = self.node_connectivity.clone() {
            match conn.connect_to_node_addresses(seed_nodes).await {
                Ok(r) => tracing::info!(
                    application_id = %application_id,
                    connected = r.connected.len(),
                    failed = r.failed.len(),
                    "Connected to application seed_nodes"
                ),
                Err(e) => tracing::warn!(
                    application_id = %application_id,
                    error = %e,
                    "Failed to connect to application seed_nodes"
                ),
            }
        }
    }
}

/// What `WasmApplication::new` is built from once the module is deployed.
struct WasmApplicationParts {
    app_name: String,
    display_name: String,
    version: String,
    module_hash: String,
    runtime: std::sync::Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
    spec: ApplicationSpec,
}

/// Longest accepted application name or version, in bytes.
const MAX_LABEL_BYTES: usize = 128;

/// Checks the request fields that become a namespace, a directory name or persisted text.
/// The application id is the namespace and a path segment, so it gets the same validation as
/// the HTTP deploy path.
fn validate_deploy_request(req: &DeployApplicationRequest) -> Result<(), Status> {
    if req.application_id.is_empty() {
        return Err(Status::invalid_argument("application_id is required"));
    }
    plexspaces_common::validate_application_id(&req.application_id)
        .map_err(|e| Status::invalid_argument(format!("application_id is invalid: {e}")))?;
    if req.name.is_empty() {
        return Err(Status::invalid_argument("name is required"));
    }
    if req.version.is_empty() {
        return Err(Status::invalid_argument("version is required"));
    }
    for (field, value) in [("name", &req.name), ("version", &req.version)] {
        if value.len() > MAX_LABEL_BYTES || value.chars().any(char::is_control) {
            return Err(Status::invalid_argument(format!(
                "{field} must be at most {MAX_LABEL_BYTES} bytes without control characters"
            )));
        }
    }
    // The manager's own rule (one implementation), checked before the module is deployed so a
    // rejected request leaves nothing cached in the runtime.
    if let Some(config) = &req.config {
        plexspaces_application::ApplicationManagerImpl::resolve_start_timeout(
            &req.application_id,
            config.start_timeout.as_ref(),
        )
        .map_err(|e| Status::invalid_argument(e.to_string()))?;
        validate_dependencies(&config.dependencies)?;
    }
    Ok(())
}

/// Most dependencies one application may declare.
const MAX_DEPENDENCIES: usize = 64;

/// Dependencies are application names of the caller's tenant: a bounded number of valid ids.
fn validate_dependencies(dependencies: &[String]) -> Result<(), Status> {
    if dependencies.len() > MAX_DEPENDENCIES {
        return Err(Status::invalid_argument(format!(
            "dependencies has {} entries; at most {MAX_DEPENDENCIES} are accepted",
            dependencies.len()
        )));
    }
    for dependency in dependencies {
        if dependency.len() > MAX_LABEL_BYTES {
            return Err(Status::invalid_argument(format!(
                "a dependency name is longer than {MAX_LABEL_BYTES} bytes"
            )));
        }
        plexspaces_common::validate_application_id(dependency)
            .map_err(|e| Status::invalid_argument(format!("dependency '{dependency}' is invalid: {e}")))?;
    }
    Ok(())
}

/// The spec a WASM deployment runs under: the request's config, or the default
/// supervisor-tree spec, always with a supervisor and the resolved tenant.
fn wasm_application_spec(
    req: &DeployApplicationRequest,
    tenant_id: &str,
    app_display_name: &str,
) -> ApplicationSpec {
    // Get or create ApplicationSpec with default supervisor tree
    // This ensures consistent behavior with HTTP deployment path
    let mut merged_config = req.config.clone().unwrap_or_else(|| {
        // No config provided - create default spec with supervisor tree
        // This ensures at least one actor is spawned for every deployed application
        tracing::info!(
            application_id = %req.application_id,
            application_name = %req.name,
            "No ApplicationSpec provided - creating default with supervisor tree"
        );
        create_default_application_spec(&req.name, &req.version, None)
    });

    // If config was provided but has no supervisor, add default supervisor
    // This handles the case where client passes minimal config without supervisor
    if merged_config.supervisor.is_none() {
        tracing::info!(
            application_id = %req.application_id,
            application_name = %req.name,
            "ApplicationSpec has no supervisor - adding default supervisor tree"
        );
        let default_spec = create_default_application_spec(&req.name, &req.version, None);
        merged_config.supervisor = default_spec.supervisor;
    }

    // `deployment_context` already resolved the tenant: the authenticated one for API
    // deployments, the app-config.toml one (or NO_AUTH_TENANT_ID) for file-copy deploys.
    merged_config.tenant_id = tenant_id.to_string();
    merged_config.name = app_display_name.to_string();
    merged_config
}

fn running_response(req: &DeployApplicationRequest) -> DeployApplicationResponse {
    deployed_response(req, ApplicationStatus::ApplicationStatusRunning)
}

/// The gRPC status of a failed start: one mapping for every deploy path. A failed batch
/// (`StartAborted`, `StopAborted`) takes the code of its cause. The message carries the whole
/// error, which names the failing application, so it is the same text whatever the code.
///
/// Design decision: the codes say what the caller can do. A dependency cycle, a missing
/// dependency or an invalid setting is a problem of the request (`INVALID_ARGUMENT`); a
/// dependency that is not running, an application that may not be started again or one in the
/// wrong state needs something else to change first (`FAILED_PRECONDITION`); a node that is
/// shutting down is `UNAVAILABLE` (retry elsewhere); a timeout is `DEADLINE_EXCEEDED`.
/// `ApplicationError::code()` is the proto error code of the application, which has no such
/// distinction, so it is not reused. Rejected alternative: `INTERNAL` for everything, which
/// tells a client to retry a request that can never succeed.
pub(super) fn start_error_status(error: &plexspaces_application::ApplicationError) -> Status {
    use plexspaces_application::ApplicationError as E;
    fn code(error: &E) -> tonic::Code {
        match error {
            E::StartAborted { cause, .. } | E::StopAborted { cause, .. } => code(cause),
            E::DependencyCycle(_) | E::MissingDependency { .. } | E::ConfigError(_) => {
                tonic::Code::InvalidArgument
            }
            E::DependencyFailed(_) | E::NotRestartable { .. } | E::InvalidState { .. } => {
                tonic::Code::FailedPrecondition
            }
            E::NotFound(_) => tonic::Code::NotFound,
            E::ShuttingDown => tonic::Code::Unavailable,
            E::StartTimeout(_) | E::ShutdownTimeout(_) => tonic::Code::DeadlineExceeded,
            _ => tonic::Code::Internal,
        }
    }
    Status::new(code(error), format!("Failed to start application: {error}"))
}

/// The answer for a deployment that is registered but whose start is deferred to the caller:
/// `Loading` (loaded, not started), never `Running`.
fn registered_response(req: &DeployApplicationRequest) -> DeployApplicationResponse {
    deployed_response(req, ApplicationStatus::ApplicationStatusLoading)
}

fn deployed_response(req: &DeployApplicationRequest, status: ApplicationStatus) -> DeployApplicationResponse {
    DeployApplicationResponse {
        request_id: req.request_id.clone(),
        success: true,
        application_id: req.application_id.clone(),
        status: status.into(),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceLocatorImpl;
    use plexspaces_actor::NodeConnectivity;
    use plexspaces_application::ApplicationManagerImpl;
    use plexspaces_proto::node::v1::NodeConfig;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tonic::metadata::MetadataValue;

    use plexspaces_proto::application::v1::application_service_server::ApplicationService;

    struct TestNode {
        service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
    }
    impl plexspaces_application::ApplicationNode for TestNode {
        fn id(&self) -> &str {
            "test-node"
        }
        fn listen_addr(&self) -> &str {
            "127.0.0.1:0"
        }
        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.service_locator.clone())
        }
    }

    #[derive(Default)]
    struct RecordingNodeConnectivity {
        calls: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl NodeConnectivity for RecordingNodeConnectivity {
        async fn connect_to_nodes(
            &self,
            node_addresses: Vec<String>,
            _timeout_secs: Option<u64>,
        ) -> Result<plexspaces_actor::ConnectNodesResult, String> {
            self.calls
                .lock()
                .expect("recording connectivity lock poisoned")
                .push(node_addresses.clone());
            Ok(plexspaces_actor::ConnectNodesResult {
                connected: node_addresses
                    .into_iter()
                    .map(|address| (address.clone(), address))
                    .collect(),
                failed: HashMap::new(),
            })
        }
    }

    #[tokio::test]
    async fn deploy_application_connects_seed_nodes_for_native_specs() {
        let service_locator = Arc::new(ServiceLocatorImpl::new());
        service_locator
            .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
                disable_auth: true,
                oidc: None,
                ..Default::default()
            })
            .await;
        service_locator
            .register_node_config(NodeConfig {
                id: "node-a".to_string(),
                listen_addr: "127.0.0.1:50051".to_string(),
                ..Default::default()
            })
            .await;

        let app_manager = Arc::new(ApplicationManagerImpl::new());
        app_manager
            .set_node_context(Arc::new(TestNode {
                service_locator: service_locator.clone(),
            }))
            .await;
        service_locator
            .register_application_manager(app_manager)
            .await;

        let connectivity = Arc::new(RecordingNodeConnectivity::default());
        let service = ApplicationServiceImpl::new(
            service_locator,
            Some(connectivity.clone() as Arc<dyn NodeConnectivity>),
        );

        // Use a minimal spec with no supervisor so start() doesn't try to spawn actors.
        let mut spec = ApplicationSpec {
            name: "seeded-app".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        };
        spec.seed_nodes = vec!["127.0.0.1:8091".to_string(), "127.0.0.1:8093".to_string()];

        let mut request = Request::new(DeployApplicationRequest {
            application_id: "seeded-app".to_string(),
            name: "seeded-app".to_string(),
            version: "1.0.0".to_string(),
            wasm_module: None,
            config: Some(spec),
            initial_state: vec![],
            request_id: ulid::Ulid::new().to_string(),
        });
        request
            .metadata_mut()
            .insert("x-tenant-id", MetadataValue::from_static(""));
        request
            .metadata_mut()
            .insert("x-namespace", MetadataValue::from_static("seeded-app"));

        let response = service
            .deploy_application(request)
            .await
            .unwrap()
            .into_inner();
        assert!(response.success);

        let calls = connectivity
            .calls
            .lock()
            .expect("recording connectivity lock poisoned");
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0],
            vec!["127.0.0.1:8091".to_string(), "127.0.0.1:8093".to_string()]
        );
    }

    #[tokio::test]
    async fn a_registered_application_admits_its_scope_to_the_metrics_service() {
        let metrics = Arc::new(crate::metrics_service::RecordingMetricsAccess::default());
        let service_locator = Arc::new(ServiceLocatorImpl::new());
        service_locator
            .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
                disable_auth: true,
                oidc: None,
                ..Default::default()
            })
            .await;
        service_locator
            .register_node_config(NodeConfig {
                id: "node-a".to_string(),
                listen_addr: "127.0.0.1:50051".to_string(),
                ..Default::default()
            })
            .await;
        service_locator.register_metrics_service_access(metrics.clone()).await;
        let app_manager = Arc::new(ApplicationManagerImpl::new());
        app_manager
            .set_node_context(Arc::new(TestNode {
                service_locator: service_locator.clone(),
            }))
            .await;
        service_locator.register_application_manager(app_manager).await;
        let service = ApplicationServiceImpl::new(service_locator, None);

        let mut request = Request::new(DeployApplicationRequest {
            application_id: "metered-app".to_string(),
            name: "metered-app".to_string(),
            version: "1.0.0".to_string(),
            wasm_module: None,
            config: Some(ApplicationSpec {
                name: "metered-app".to_string(),
                version: "1.0.0".to_string(),
                ..Default::default()
            }),
            initial_state: vec![],
            request_id: ulid::Ulid::new().to_string(),
        });
        request
            .metadata_mut()
            .insert("x-tenant-id", MetadataValue::from_static("acme"));
        request
            .metadata_mut()
            .insert("x-namespace", MetadataValue::from_static("metered-app"));
        // An API deployment is a request the auth layer processed (here: a node without auth).
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(false));

        assert!(service.deploy_application(request).await.unwrap().into_inner().success);

        assert!(
            metrics
                .admitted()
                .contains(&("acme".to_string(), "metered-app".to_string())),
            "{:?}",
            metrics.admitted()
        );
    }

    fn request_with_start_timeout(seconds: i64) -> DeployApplicationRequest {
        DeployApplicationRequest {
            application_id: "timed-app".to_string(),
            name: "timed-app".to_string(),
            version: "1.0.0".to_string(),
            config: Some(ApplicationSpec {
                start_timeout: Some(prost_types::Duration { seconds, nanos: 0 }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The same rule the manager applies at registration, checked before the module is deployed.
    #[test]
    fn an_invalid_start_timeout_is_rejected_as_an_invalid_argument() {
        for seconds in [-1, 3601] {
            let status = validate_deploy_request(&request_with_start_timeout(seconds)).unwrap_err();
            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{seconds}");
            assert!(status.message().contains("start_timeout"), "{}", status.message());
        }
        for seconds in [0, 1, 3600] {
            assert!(validate_deploy_request(&request_with_start_timeout(seconds)).is_ok(), "{seconds}");
        }
    }

    #[test]
    fn a_deferred_deployment_answers_loading_and_a_started_one_running() {
        let request = request_with_start_timeout(0);
        assert_eq!(registered_response(&request).status, ApplicationStatus::ApplicationStatusLoading as i32);
        assert_eq!(running_response(&request).status, ApplicationStatus::ApplicationStatusRunning as i32);
    }

    #[tokio::test]
    async fn a_deferred_deployment_without_a_wasm_module_is_refused() {
        let locator = Arc::new(ServiceLocatorImpl::new());
        let service = ApplicationServiceImpl::new(locator, None);
        let mut request = Request::new(request_with_start_timeout(0));
        request
            .metadata_mut()
            .insert("x-tenant-id", MetadataValue::from_static("acme"));
        // The grant the auth layer stamps for a wildcard token.
        request
            .metadata_mut()
            .insert("x-allowed-namespaces", MetadataValue::from_static("*"));
        request.extensions_mut().insert(plexspaces_actor::AuthLayerApplied::new(true));

        let status = service.register_wasm_deployment(request).await.unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn an_application_registered_before_is_reported_as_registered() {
        let locator = Arc::new(ServiceLocatorImpl::new());
        let manager = Arc::new(ApplicationManagerImpl::new());
        locator.register_application_manager(manager.clone()).await;
        let service = ApplicationServiceImpl::new(locator, None);
        let ctx = plexspaces_actor::RequestContext::new_without_auth("acme".to_string(), "chat".to_string());

        assert!(!service.is_registered(&ctx, "chat").await.unwrap());
        manager
            .register(&ctx, Box::new(plexspaces_application::SpecApplication::new(ApplicationSpec {
                name: "chat".to_string(),
                version: "1.0.0".to_string(),
                ..Default::default()
            })))
            .await
            .unwrap();

        assert!(service.is_registered(&ctx, "chat").await.unwrap());
        let other_tenant = plexspaces_actor::RequestContext::new_without_auth("globex".to_string(), "chat".to_string());
        assert!(!service.is_registered(&other_tenant, "chat").await.unwrap());
    }

    #[test]
    fn start_failures_map_to_the_code_that_tells_the_caller_what_to_do() {
        use plexspaces_application::{ApplicationError as E, FailureCause};
        let duration = prost_types::Duration { seconds: 5, nanos: 0 };
        let cases = [
            (E::DependencyCycle(vec!["a".into(), "a".into()]), tonic::Code::InvalidArgument),
            (E::MissingDependency { application: "a".into(), dependency: "b".into() }, tonic::Code::InvalidArgument),
            (E::ConfigError("x".into()), tonic::Code::InvalidArgument),
            (E::DependencyFailed("x".into()), tonic::Code::FailedPrecondition),
            (E::NotRestartable { application: "a".into(), cause: FailureCause::StopFailed }, tonic::Code::FailedPrecondition),
            (E::NotFound("a".into()), tonic::Code::NotFound),
            (E::ShuttingDown, tonic::Code::Unavailable),
            (E::StartTimeout(duration.clone()), tonic::Code::DeadlineExceeded),
            (E::StartupFailed("x".into()), tonic::Code::Internal),
        ];
        for (error, expected) in cases {
            assert_eq!(start_error_status(&error).code(), expected, "{error:?}");
        }
    }

    #[test]
    fn a_failed_batch_takes_the_code_of_its_cause_and_names_the_failing_application() {
        use plexspaces_application::ApplicationError as E;
        let aborted = E::StartAborted {
            application: "db".into(),
            cause: Box::new(E::StartTimeout(prost_types::Duration { seconds: 5, nanos: 0 })),
            rolled_back: vec![],
            rollback_failed: vec![],
        };

        let status = start_error_status(&aborted);

        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
        assert!(status.message().contains("'db'"), "{}", status.message());
    }

    #[test]
    fn declared_dependencies_are_bounded_and_must_be_valid_application_names() {
        let with = |dependencies: Vec<String>| DeployApplicationRequest {
            config: Some(ApplicationSpec { dependencies, ..Default::default() }),
            ..request_with_start_timeout(0)
        };
        let invalid = |dependencies: Vec<String>| {
            validate_deploy_request(&with(dependencies)).unwrap_err().code()
        };

        assert!(validate_deploy_request(&with(vec!["db".into(), "cache".into()])).is_ok());
        assert_eq!(invalid((0..=MAX_DEPENDENCIES).map(|n| format!("dep-{n}")).collect()), tonic::Code::InvalidArgument);
        assert_eq!(invalid(vec!["../etc".into()]), tonic::Code::InvalidArgument);
        assert_eq!(invalid(vec![String::new()]), tonic::Code::InvalidArgument);
        assert_eq!(invalid(vec!["x".repeat(MAX_LABEL_BYTES + 1)]), tonic::Code::InvalidArgument);
    }
}
