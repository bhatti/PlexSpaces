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

use super::context::DeployOrigin;
#[cfg(feature = "wasm")]
use super::create_default_application_spec;
use super::ApplicationServiceImpl;
use plexspaces_actor::grpc_request_context::authorize;
use plexspaces_actor::RequestContextExt;
use plexspaces_proto::application::v1::{
    ApplicationSpec, ApplicationStatus, DeployApplicationRequest, DeployApplicationResponse,
};
use plexspaces_proto::wasm::v1::WasmModule;
#[cfg(feature = "wasm")]
use plexspaces_wasm_runtime::WasmDeploymentService;
use tonic::{Request, Response, Status};

impl ApplicationServiceImpl {
    pub(super) async fn deploy(
        &self,
        request: Request<DeployApplicationRequest>,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let origin = self.api_deploy_origin(&metadata, &extensions).await?;
        self.deploy_with(origin, req)
            .await
            .map(|(response, _)| response)
    }

    /// Registers the WASM deployment of an operator-owned spec (the apps directory) of
    /// `tenant_id` WITHOUT starting it and returns the context to start it under (see
    /// [`Self::start_registered`]). Same validation and registration as `DeployApplication`; the
    /// spec may name any namespace of its tenant in `allowed_namespaces`, and `seed_nodes`. A
    /// request without a WASM module is rejected.
    pub async fn register_wasm_deployment(
        &self,
        tenant_id: &str,
        request: DeployApplicationRequest,
    ) -> Result<plexspaces_actor::RequestContext, Status> {
        let origin = self.operator_deploy_origin(tenant_id).await?;
        self.deploy_with(origin, request).await.map(|(_, ctx)| ctx)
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
        application_manager.start_many(targets).await.map_err(|e| {
            tracing::debug!(error = %e, "starting applications failed");
            Status::internal("Failed to start applications")
        })
    }

    /// Whether `ctx`'s tenant has an application called `name`. The apps-directory loader uses
    /// it to treat an already registered application as a start candidate when it runs again.
    pub async fn is_registered(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        name: &str,
    ) -> Result<bool, Status> {
        let application_manager = self.get_application_manager().await?;
        Ok(
            plexspaces_actor::ApplicationManager::get_state(
                application_manager.as_ref(),
                ctx,
                name,
            )
            .await
            .is_some(),
        )
    }

    async fn deploy_with(
        &self,
        origin: DeployOrigin,
        mut req: DeployApplicationRequest,
    ) -> Result<
        (
            Response<DeployApplicationResponse>,
            plexspaces_actor::RequestContext,
        ),
        Status,
    > {
        let ctx = origin.context().clone();
        let tenant_id = ctx.tenant_id().to_string();
        let namespace = ctx.namespace().to_string();

        // OBSERVABILITY: Record metrics and log deployment attempt
        self.count_application_event(
            "plexspaces_node_application_deploy_attempts_total",
            &tenant_id,
            &namespace,
        );
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                application_id = %req.application_id,
                tenant_id = %tenant_id,
                namespace = %namespace,
                version = %req.version,
                has_wasm_module = req.wasm_module.is_some(),
                has_config = req.config.is_some(),
                "Deploying application"
            );
        }

        validate_deploy_request(&req)?;
        // The application's name, namespace, registry key and behavior-class owner all come from
        // this one authorized id.
        authorize(&ctx, &req.application_id)?;
        authorize_extra_namespaces(&origin, &req)?;
        let seed_allowlist = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.security)
            .map(|security| security.application_seed_node_allowlist)
            .unwrap_or_default();
        authorize_seed_nodes(&origin, &req, &seed_allowlist)?;

        if let Some(wasm_module) = req.wasm_module.take() {
            let response = self.deploy_wasm(&origin, &req, wasm_module).await?;
            return Ok((response, ctx));
        }
        if !origin.is_api() {
            return Err(Status::invalid_argument(DEFERRED_START_NEEDS_MODULE));
        }
        let response = self.deploy_native(&ctx, req).await?;
        Ok((response, ctx))
    }

}

/// Without the `wasm` feature the node has no guest runtime, so a module deploy is refused.
#[cfg(not(feature = "wasm"))]
impl ApplicationServiceImpl {
    async fn deploy_wasm(
        &self,
        _origin: &DeployOrigin,
        _req: &DeployApplicationRequest,
        _wasm_module: WasmModule,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        Err(Status::failed_precondition(WASM_NOT_COMPILED_IN))
    }
}

#[cfg(feature = "wasm")]
impl ApplicationServiceImpl {
    /// Deploys a WASM module and, unless the start is deferred, starts the application built
    /// around it.
    async fn deploy_wasm(
        &self,
        origin: &DeployOrigin,
        req: &DeployApplicationRequest,
        wasm_module: WasmModule,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        let ctx = origin.context();
        let tenant_id = ctx.tenant_id().to_string();
        let namespace = ctx.namespace().to_string();
        let (application_manager, module_hash, spec) = self
            .register_wasm_module(ctx, origin.is_api(), req, &wasm_module)
            .await?;
        let seed_nodes = spec.seed_nodes.clone();

        if !origin.is_api() {
            // Design decision: a deferred deployment is registered, not deployed-and-running, so
            // it answers `Loading` and does not count `deploy_success`; the caller's batch start
            // reports the outcome (the apps-directory loader counts it per application).
            self.connect_seed_nodes(&req.application_id, seed_nodes)
                .await;
            tracing::info!(
                application_id = %req.application_id,
                tenant_id = %tenant_id,
                "WASM application registered; start deferred to the caller"
            );
            return Ok(Response::new(registered_response(req)));
        }
        self.start_wasm_application(ctx, &application_manager, req, &tenant_id, seed_nodes)
            .await?;

        // OBSERVABILITY: Log successful deployment with metrics
        self.count_established_event(
            "plexspaces_node_application_deploy_success_total",
            &tenant_id,
            &namespace,
        )
        .await;
        tracing::info!(
            application_id = %req.application_id,
            version = %req.version,
            module_hash = %module_hash,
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
    ) -> Result<
        (
            std::sync::Arc<plexspaces_application::ApplicationManagerImpl>,
            String,
            ApplicationSpec,
        ),
        Status,
    > {
        let tenant_id = ctx.tenant_id().to_string();
        // A duplicate is refused before the module is compiled and cached (the runtime keys
        // modules by content hash, so a refused duplicate never replaces the running module).
        if self.is_registered(ctx, &req.application_id).await? {
            return Err(Status::already_exists(DUPLICATE_APPLICATION));
        }
        let wasm_runtime = self.get_wasm_runtime()?;
        // Decision: the module is scoped to the namespace of the application id (the one the
        // caller was authorized for), never to the caller's own namespace, which is empty for a
        // restricted token that sent no `x-namespace`. Rejected alternative: authorizing the
        // caller's context (it would refuse a legitimate deploy that names its target in the body).
        let module_hash = self
            .deploy_wasm_module(
                &wasm_runtime,
                wasm_module,
                req,
                &tenant_id,
                &req.application_id,
            )
            .await?;

        // Store in ApplicationManager by application_id
        let spec = self.prepare_wasm_spec(req, &tenant_id).await?;
        let application_manager = self
            .register_wasm_application(
                ctx,
                req,
                WasmApplicationParts {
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
            &req.application_id,
            &wasm_module.module_bytes,
            &spec,
        )
        .await;
        Ok((application_manager, module_hash, spec))
    }

    /// The validated spec a WASM deployment runs under.
    async fn prepare_wasm_spec(
        &self,
        req: &DeployApplicationRequest,
        tenant_id: &str,
    ) -> Result<ApplicationSpec, Status> {
        let merged_config = wasm_application_spec(req, tenant_id);
        self.validate_required_service_links(&merged_config).await?;
        Ok(merged_config)
    }

    /// Connects to the seed nodes, then starts the registered application.
    async fn start_wasm_application(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        application_manager: &plexspaces_application::ApplicationManagerImpl,
        req: &DeployApplicationRequest,
        tenant_id: &str,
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
            node_id = %node_id_for_log,
            tenant_id = %tenant_id,
            "Starting WASM application"
        );
        // Connect to ApplicationSpec.seed_nodes BEFORE start() so seeds are always
        // registered even if start() blocks for a long time (e.g. WASM compilation).
        self.connect_seed_nodes(&req.application_id, seed_nodes)
            .await;

        // No rollback here: the caller must see the start failure, not a later cleanup error.
        application_manager
            .start(ctx, &req.application_id)
            .await
            .map_err(|e| {
                tracing::error!(
                    application_id = %req.application_id,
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
        // Create WasmApplication from application crate
        use plexspaces_application::wasm_application::WasmApplication;
        let wasm_app = WasmApplication::new(
            req.application_id.clone(),
            parts.version,
            parts.module_hash,
            parts.runtime,
            Some(parts.spec),
        )
        .with_durability(self.durability.clone());
        let app: Box<dyn plexspaces_application::Application> = Box::new(wasm_app);

        // Register with ApplicationManager
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                application_id = %req.application_id,
                deployment_type = "wasm",
                "Registering application with ApplicationManager"
            );
        }

        // Get ApplicationManager from ServiceLocator
        let application_manager = self.get_application_manager().await?;

        application_manager.register(ctx, app).await.map_err(|e| {
            tracing::error!(
                application_id = %req.application_id,
                error = %e,
                "Failed to register WASM application"
            );
            Status::internal(REGISTER_FAILED)
        })?;
        Ok(application_manager)
    }

    /// Deploys the WASM module bytes into the runtime and returns the module hash.
    async fn deploy_wasm_module(
        &self,
        wasm_runtime: &std::sync::Arc<plexspaces_wasm_runtime::WasmRuntime>,
        wasm_module: &WasmModule,
        req: &DeployApplicationRequest,
        tenant_id: &str,
        namespace: &str,
    ) -> Result<String, Status> {
        let deployment_service = WasmDeploymentService::new(wasm_runtime.clone());
        deployment_service
            // The module is named by the validated request, never by the unvalidated fields of
            // `wasm_module`.
            .deploy_module_for_application(
                &req.application_id,
                &req.version,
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
                Status::internal(MODULE_DEPLOY_FAILED)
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
        application_id: &str,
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
                        application_id,
                        wasm_bytes,
                        spec,
                        runtime_config.save_wasm_apps,
                    ) {
                        // Log error but don't fail deployment (non-fatal)
                        tracing::warn!(
                            application_id = %application_id,
                            error = %e,
                            "Failed to save WASM file and config to disk (deployment continues)"
                        );
                    }
                }
            }
        } else {
            tracing::debug!(
                application_id = %application_id,
                "Skipping WASM file save - this is an auto-deploy (file already on disk)"
            );
        }
    }

}

impl ApplicationServiceImpl {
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

        self.register_and_start_native(ctx, &req, merged_config)
            .await?;

        // Connect to ApplicationSpec.seed_nodes if configured (idempotent; already-connected are skipped)
        self.connect_seed_nodes(&req.application_id, seed_nodes)
            .await;

        Ok(Response::new(running_response(&req)))
    }

    async fn register_and_start_native(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: &DeployApplicationRequest,
        merged_config: ApplicationSpec,
    ) -> Result<(), Status> {
        // Create Application instance from config; store by application_id
        use plexspaces_application::application_impl::SpecApplication;
        let spec_app = SpecApplication::new(merged_config);
        let app: Box<dyn plexspaces_application::Application> = Box::new(spec_app);

        // Get ApplicationManager from ServiceLocator
        let application_manager = self.get_application_manager().await?;

        // Register with ApplicationManager
        tracing::info!(
            application_id = %req.application_id,
            "Registering native application with ApplicationManager"
        );
        application_manager.register(ctx, app).await.map_err(|e| {
            tracing::error!(
                application_id = %req.application_id,
                error = %e,
                "Failed to register native application"
            );
            Status::internal(REGISTER_FAILED)
        })?;

        // Start application using ApplicationManager directly
        tracing::info!(
            application_id = %req.application_id,
            "Starting native application"
        );
        application_manager
            .start(ctx, &req.application_id)
            .await
            .map_err(|e| {
                tracing::error!(
                    application_id = %req.application_id,
                    error = %e,
                    "Failed to start native application"
                );
                start_error_status(&e)
            })?;

        tracing::info!(
            application_id = %req.application_id,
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
#[cfg(feature = "wasm")]
struct WasmApplicationParts {
    version: String,
    module_hash: String,
    runtime: std::sync::Arc<plexspaces_wasm_runtime::WasmRuntime>,
    spec: ApplicationSpec,
}

/// Longest accepted version or dependency name, in bytes.
const MAX_LABEL_BYTES: usize = 128;

/// Why a deploy of an already registered application id is refused.
#[cfg(feature = "wasm")]
const DUPLICATE_APPLICATION: &str = "an application with this id is already registered";

/// Why an operator-origin deployment without a WASM module is refused: only an API deployment
/// may register a native spec.
const DEFERRED_START_NEEDS_MODULE: &str = "a deferred start needs a WASM module";

/// The fixed text of an internal registration failure; the cause is logged.
const REGISTER_FAILED: &str = "Failed to register application";

/// Why a module deploy is refused by a node built without the `wasm` feature.
#[cfg(not(feature = "wasm"))]
const WASM_NOT_COMPILED_IN: &str = "WASM support is not compiled into this node";

/// The fixed text of an internal module deployment failure; the cause is logged.
#[cfg(feature = "wasm")]
const MODULE_DEPLOY_FAILED: &str = "Failed to deploy WASM module";

/// Checks the request fields that become a namespace, a directory name or persisted text.
/// The application id is the namespace and a path segment, so it gets the same validation as
/// the HTTP deploy path.
fn validate_deploy_request(req: &DeployApplicationRequest) -> Result<(), Status> {
    if req.application_id.is_empty() {
        return Err(Status::invalid_argument("application_id is required"));
    }
    plexspaces_common::validate_application_id(&req.application_id)
        .map_err(|e| Status::invalid_argument(format!("application_id is invalid: {e}")))?;
    if req.version.is_empty() {
        return Err(Status::invalid_argument("version is required"));
    }
    if req.version.len() > MAX_LABEL_BYTES || req.version.chars().any(char::is_control) {
        return Err(Status::invalid_argument(format!(
            "version must be at most {MAX_LABEL_BYTES} bytes without control characters"
        )));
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
        plexspaces_common::validate_explicit_namespaces(&config.allowed_namespaces)
            .map_err(|e| Status::invalid_argument(format!("allowed_namespaces is invalid: {e}")))?;
    }
    Ok(())
}

/// Refuses `seed_nodes` a tenant API caller may not name: a tenant deployer may list only
/// addresses the operator vetted in `SecurityConfig.application_seed_node_allowlist`; a system
/// admin, the operator and any caller of a node with authentication off may name any address.
/// Authentication is read from the request's own marker (`ctx.auth_enabled`), the layer's
/// decision for this call. Decision and rejected alternatives: docs/security.md "Application
/// seed nodes".
fn authorize_seed_nodes(
    origin: &DeployOrigin,
    req: &DeployApplicationRequest,
    allowlist: &[String],
) -> Result<(), Status> {
    let seeds = req
        .config
        .as_ref()
        .map(|c| c.seed_nodes.as_slice())
        .unwrap_or_default();
    match origin {
        DeployOrigin::Api(ctx) if ctx.is_scoped_to_tenant() => {
            match seeds.iter().find(|seed| !allowlist.contains(seed)) {
                Some(seed) => Err(Status::permission_denied(format!(
                    "seed node '{seed}' is not in the node's application_seed_node_allowlist; \
                     only a system administrator or the node operator may name other addresses"
                ))),
                None => Ok(()),
            }
        }
        DeployOrigin::Api(_) | DeployOrigin::Operator(_) => Ok(()),
    }
}

/// Refuses `allowed_namespaces` an API deployer's own grant does not cover, so a deployer cannot
/// give code more reach than it holds. An operator spec may name any namespace of its tenant
/// (syntax is checked in [`validate_deploy_request`]). The names are namespaces of the
/// deployment's own tenant: the grant never carries a tenant. Decision and rejected alternatives:
/// docs/security.md "Namespaces confine API callers and deployed code".
fn authorize_extra_namespaces(
    origin: &DeployOrigin,
    req: &DeployApplicationRequest,
) -> Result<(), Status> {
    let (DeployOrigin::Api(ctx), Some(config)) = (origin, &req.config) else {
        return Ok(());
    };
    config
        .allowed_namespaces
        .iter()
        .try_for_each(|namespace| authorize(ctx, namespace))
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
        plexspaces_common::validate_application_id(dependency).map_err(|e| {
            Status::invalid_argument(format!("dependency '{dependency}' is invalid: {e}"))
        })?;
    }
    Ok(())
}

/// The spec a WASM deployment runs under: the request's config, or the default
/// supervisor-tree spec, always with a supervisor and the resolved tenant.
#[cfg(feature = "wasm")]
fn wasm_application_spec(req: &DeployApplicationRequest, tenant_id: &str) -> ApplicationSpec {
    // Get or create ApplicationSpec with default supervisor tree
    // This ensures consistent behavior with HTTP deployment path
    let mut merged_config = req.config.clone().unwrap_or_else(|| {
        // No config provided - create default spec with supervisor tree
        // This ensures at least one actor is spawned for every deployed application
        tracing::info!(
            application_id = %req.application_id,
            "No ApplicationSpec provided - creating default with supervisor tree"
        );
        create_default_application_spec(&req.application_id, &req.version, None)
    });

    // If config was provided but has no supervisor, add default supervisor
    // This handles the case where client passes minimal config without supervisor
    if merged_config.supervisor.is_none() {
        tracing::info!(
            application_id = %req.application_id,
            "ApplicationSpec has no supervisor - adding default supervisor tree"
        );
        let default_spec = create_default_application_spec(&req.application_id, &req.version, None);
        merged_config.supervisor = default_spec.supervisor;
    }

    // `deployment_context` already resolved the tenant: the authenticated one for API
    // deployments, the app-config.toml one (or NO_AUTH_TENANT_ID) for file-copy deploys.
    merged_config.tenant_id = tenant_id.to_string();
    merged_config.name = req.application_id.clone();
    merged_config
}

fn running_response(req: &DeployApplicationRequest) -> DeployApplicationResponse {
    deployed_response(req, ApplicationStatus::ApplicationStatusRunning)
}

/// The text of a failed start; an internal failure carries nothing else.
const START_FAILED: &str = "Failed to start application";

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
            E::AlreadyRegistered(_) => tonic::Code::AlreadyExists,
            // The caller can free actors or ask for a higher cap; the text is the registry's
            // fixed one.
            E::ActorLimitReached(_) => tonic::Code::ResourceExhausted,
            E::ShuttingDown => tonic::Code::Unavailable,
            E::StartTimeout(_) | E::ShutdownTimeout(_) => tonic::Code::DeadlineExceeded,
            E::StartupFailed(_)
            | E::ShutdownFailed(_)
            | E::ActorSpawnFailed(..)
            | E::ActorStopFailed(..)
            | E::NodeContextNotSet
            | E::LifecycleTaskFailed(_)
            | E::Other(_) => tonic::Code::Internal,
        }
    }
    let code = code(error);
    if code == tonic::Code::Internal {
        // An internal failure may carry paths or store errors; only its class reaches the caller.
        tracing::debug!(error = %error, "application start failed");
        return Status::new(code, START_FAILED);
    }
    Status::new(code, format!("{START_FAILED}: {error}"))
}

/// The answer for a deployment that is registered but whose start is deferred to the caller:
/// `Loading` (loaded, not started), never `Running`.
#[cfg(feature = "wasm")]
fn registered_response(req: &DeployApplicationRequest) -> DeployApplicationResponse {
    deployed_response(req, ApplicationStatus::ApplicationStatusLoading)
}

fn deployed_response(
    req: &DeployApplicationRequest,
    status: ApplicationStatus,
) -> DeployApplicationResponse {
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

    use super::super::ApplicationDeployServiceImpl;
    use plexspaces_proto::application::v1::application_deploy_service_server::ApplicationDeployService;

    fn deployer(service: &ApplicationServiceImpl) -> ApplicationDeployServiceImpl {
        ApplicationDeployServiceImpl::new(service.clone())
    }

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
            .await.expect("valid security config");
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
            .register_application_manager(app_manager.clone())
            .await;

        let connectivity = Arc::new(RecordingNodeConnectivity::default());
        let service = ApplicationServiceImpl::new(
            service_locator,
            Some(connectivity.clone() as Arc<dyn NodeConnectivity>),
            std::time::Duration::from_secs(25),
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        )
        .with_application_manager(app_manager);

        // Use a minimal spec with no supervisor so start() doesn't try to spawn actors.
        let mut spec = ApplicationSpec {
            name: "seeded-app".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        };
        spec.seed_nodes = vec!["127.0.0.1:8091".to_string(), "127.0.0.1:8093".to_string()];

        let mut request = Request::new(DeployApplicationRequest {
            application_id: "seeded-app".to_string(),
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
        // With authentication off an API caller may name seed nodes (docs/security.md).
        request
            .extensions_mut()
            .insert(plexspaces_actor::AuthLayerApplied::new(false));

        let response = deployer(&service)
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
    async fn a_tenant_api_deploy_with_seed_nodes_is_refused_and_dials_nothing() {
        let service_locator = Arc::new(ServiceLocatorImpl::new());
        service_locator
            .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
                disable_auth: false,
                oidc: None,
                ..Default::default()
            })
            .await.expect("valid security config");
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
            .register_application_manager(app_manager.clone())
            .await;
        let connectivity = Arc::new(RecordingNodeConnectivity::default());
        let service = ApplicationServiceImpl::new(
            service_locator,
            Some(connectivity.clone() as Arc<dyn NodeConnectivity>),
            std::time::Duration::from_secs(25),
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        )
        .with_application_manager(app_manager.clone());

        let mut request = Request::new(DeployApplicationRequest {
            application_id: "ssrf-app".to_string(),
            version: "1.0.0".to_string(),
            wasm_module: None,
            config: Some(ApplicationSpec {
                name: "ssrf-app".to_string(),
                version: "1.0.0".to_string(),
                seed_nodes: vec!["169.254.169.254:80".to_string()],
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
            .insert("x-namespace", MetadataValue::from_static("ssrf-app"));
        request
            .metadata_mut()
            .insert("x-allowed-namespaces", MetadataValue::from_static("*"));
        request
            .extensions_mut()
            .insert(plexspaces_actor::AuthLayerApplied::new(true));

        let status = deployer(&service)
            .deploy_application(request)
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        assert!(connectivity
            .calls
            .lock()
            .expect("recording connectivity lock poisoned")
            .is_empty());
        let ctx =
            plexspaces_actor::RequestContext::new_without_auth("acme".into(), "ssrf-app".into());
        assert!(plexspaces_actor::ApplicationManager::get_state(
            app_manager.as_ref(),
            &ctx,
            "ssrf-app"
        )
        .await
        .is_none());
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
            .await.expect("valid security config");
        service_locator
            .register_node_config(NodeConfig {
                id: "node-a".to_string(),
                listen_addr: "127.0.0.1:50051".to_string(),
                ..Default::default()
            })
            .await;
        let app_manager = Arc::new(ApplicationManagerImpl::new());
        app_manager.set_metric_admission(metrics.clone());
        app_manager
            .set_node_context(Arc::new(TestNode {
                service_locator: service_locator.clone(),
            }))
            .await;
        service_locator
            .register_application_manager(app_manager.clone())
            .await;
        let service = ApplicationServiceImpl::new(
            service_locator,
            None,
            std::time::Duration::from_secs(25),
            metrics.clone(),
        )
        .with_application_manager(app_manager);

        let mut request = Request::new(DeployApplicationRequest {
            application_id: "metered-app".to_string(),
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
        request
            .extensions_mut()
            .insert(plexspaces_actor::AuthLayerApplied::new(false));

        assert!(
            deployer(&service)
                .deploy_application(request)
                .await
                .unwrap()
                .into_inner()
                .success
        );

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
            assert!(
                status.message().contains("start_timeout"),
                "{}",
                status.message()
            );
        }
        for seconds in [0, 1, 3600] {
            assert!(
                validate_deploy_request(&request_with_start_timeout(seconds)).is_ok(),
                "{seconds}"
            );
        }
    }

    #[test]
    fn a_deferred_deployment_answers_loading_and_a_started_one_running() {
        let request = request_with_start_timeout(0);
        assert_eq!(
            registered_response(&request).status,
            ApplicationStatus::ApplicationStatusLoading as i32
        );
        assert_eq!(
            running_response(&request).status,
            ApplicationStatus::ApplicationStatusRunning as i32
        );
    }

    #[tokio::test]
    async fn a_deferred_deployment_without_a_wasm_module_is_refused() {
        let locator = Arc::new(ServiceLocatorImpl::new());
        let service = ApplicationServiceImpl::new(
            locator,
            None,
            std::time::Duration::from_secs(25),
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        );

        let status = service
            .register_wasm_deployment("acme", request_with_start_timeout(0))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    /// A node that authenticates (or not) with an application manager.
    async fn native_fixture(
        disable_auth: bool,
    ) -> (ApplicationServiceImpl, Arc<ApplicationManagerImpl>) {
        let service_locator = Arc::new(ServiceLocatorImpl::new());
        service_locator
            .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
                disable_auth,
                oidc: None,
                ..Default::default()
            })
            .await.expect("valid security config");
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
            .register_application_manager(app_manager.clone())
            .await;
        (
            ApplicationServiceImpl::new(
                service_locator,
                None,
                std::time::Duration::from_secs(25),
                std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
            )
            .with_application_manager(app_manager.clone()),
            app_manager,
        )
    }

    /// An API request of tenant `acme` in namespace `app` holding the namespace grant `grant`,
    /// deploying `app` with `extras` and a spec that claims `spec_tenant`.
    fn api_request(
        app: &str,
        grant: &'static str,
        extras: &[&str],
        spec_tenant: &str,
    ) -> Request<DeployApplicationRequest> {
        let mut request = Request::new(DeployApplicationRequest {
            application_id: app.to_string(),
            version: "1.0.0".to_string(),
            config: Some(ApplicationSpec {
                name: app.to_string(),
                version: "1.0.0".to_string(),
                tenant_id: spec_tenant.to_string(),
                allowed_namespaces: extras.iter().map(|e| e.to_string()).collect(),
                ..Default::default()
            }),
            request_id: ulid::Ulid::new().to_string(),
            ..Default::default()
        });
        let metadata = request.metadata_mut();
        metadata.insert("x-tenant-id", MetadataValue::from_static("acme"));
        metadata.insert("x-namespace", MetadataValue::try_from(app).unwrap());
        metadata.insert("x-allowed-namespaces", MetadataValue::from_static(grant));
        request
            .extensions_mut()
            .insert(plexspaces_actor::AuthLayerApplied::new(true));
        request
    }

    #[tokio::test]
    async fn a_wasm_application_runs_under_its_application_id() {
        use plexspaces_actor::{ApplicationManager, RequestContextExt};
        let (service, manager) = native_fixture(false).await;
        let request = api_request("mine", "mine", &[], "").into_inner();
        let ctx = plexspaces_actor::RequestContext::new_without_auth("acme".into(), "mine".into());
        let runtime = Arc::new(plexspaces_wasm_runtime::WasmRuntime::new().await.unwrap());
        let parts = WasmApplicationParts {
            version: request.version.clone(),
            module_hash: "hash".to_string(),
            runtime,
            spec: wasm_application_spec(&request, "acme"),
        };
        assert_eq!(parts.spec.name, "mine");

        service
            .register_wasm_application(&ctx, &request, parts)
            .await
            .unwrap();

        assert!(manager.get_state(&ctx, "mine").await.is_some());
        let victim =
            plexspaces_actor::RequestContext::new_without_auth("acme".into(), "victim-ns".into());
        assert!(manager.get_state(&victim, "victim-ns").await.is_none());
    }

    #[tokio::test]
    async fn a_restricted_deploy_is_confined_to_its_application_id() {
        use plexspaces_actor::{ApplicationManager, RequestContextExt};
        let (service, manager) = native_fixture(false).await;
        let request = api_request("mine", "mine", &[], "");

        assert!(
            deployer(&service)
                .deploy_application(request)
                .await
                .unwrap()
                .into_inner()
                .success
        );

        let own = plexspaces_actor::RequestContext::new_without_auth("acme".into(), "mine".into());
        assert!(manager.get_state(&own, "mine").await.is_some());
        let victim =
            plexspaces_actor::RequestContext::new_without_auth("acme".into(), "victim-ns".into());
        assert!(manager.get_state(&victim, "victim-ns").await.is_none());
    }

    #[tokio::test]
    async fn a_restricted_token_cannot_deploy_under_an_application_id_outside_its_grant() {
        use plexspaces_actor::ApplicationManager;
        let (service, manager) = native_fixture(false).await;
        let mut request = api_request("mine", "mine", &[], "");
        request.get_mut().application_id = "victim-ns".to_string();
        request.get_mut().config.as_mut().unwrap().name = "victim-ns".to_string();

        let status = deployer(&service)
            .deploy_application(request)
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        let victim =
            plexspaces_actor::RequestContext::new_without_auth("acme".into(), "victim-ns".into());
        assert!(manager.get_state(&victim, "victim-ns").await.is_none());
    }

    #[tokio::test]
    async fn an_api_deploy_with_an_extra_namespace_the_deployer_does_not_hold_is_denied() {
        let (service, manager) = native_fixture(false).await;

        let status = deployer(&service)
            .deploy_application(api_request("app-a", "app-a", &["other"], ""))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        let ctx = plexspaces_actor::RequestContext::new_without_auth("acme".into(), "app-a".into());
        assert!(
            plexspaces_actor::ApplicationManager::get_state(manager.as_ref(), &ctx, "app-a")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_api_deploy_with_extras_inside_the_deployers_grant_is_accepted() {
        let (service, _manager) = native_fixture(false).await;

        let response = deployer(&service)
            .deploy_application(api_request("app-a", "app-a,shared", &["shared"], ""))
            .await
            .unwrap()
            .into_inner();

        assert!(response.success);
    }

    #[tokio::test]
    async fn an_api_deploy_always_belongs_to_the_tenant_of_the_token_not_of_the_spec() {
        let (service, manager) = native_fixture(false).await;

        deployer(&service)
            .deploy_application(api_request("app-a", "*", &["shared"], "globex"))
            .await
            .unwrap();

        let own = plexspaces_actor::RequestContext::new_without_auth("acme".into(), "app-a".into());
        let other =
            plexspaces_actor::RequestContext::new_without_auth("globex".into(), "app-a".into());
        let state =
            |ctx| plexspaces_actor::ApplicationManager::get_state(manager.as_ref(), ctx, "app-a");
        assert!(state(&own).await.is_some());
        assert!(
            state(&other).await.is_none(),
            "an extra namespace never carries a tenant"
        );
    }

    #[tokio::test]
    async fn a_deploy_request_without_the_layer_marker_is_unauthenticated() {
        let (service, _manager) = native_fixture(true).await;
        let mut request = api_request("app-a", "*", &[], "");
        request
            .extensions_mut()
            .remove::<plexspaces_actor::AuthLayerApplied>();

        let status = deployer(&service)
            .deploy_application(request)
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }

    #[test]
    fn extra_namespaces_must_be_explicit_valid_names() {
        for bad in ["*", "", "a/b", "tenant:ns"] {
            let mut request = request_with_start_timeout(0);
            request.config.as_mut().unwrap().allowed_namespaces = vec![bad.to_string()];
            let status = validate_deploy_request(&request).unwrap_err();
            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{bad:?}");
        }
    }

    #[test]
    fn an_operator_spec_may_name_any_namespace_of_its_tenant_but_an_api_deployer_only_its_own() {
        let mut request = request_with_start_timeout(0);
        request.config.as_mut().unwrap().allowed_namespaces = vec!["anything".to_string()];
        let restricted =
            plexspaces_actor::RequestContext::deployed_code("acme".into(), "timed-app".into(), &[]);
        let operator = DeployOrigin::Operator(plexspaces_actor::RequestContext::new_without_auth(
            "acme".into(),
            String::new(),
        ));

        assert!(authorize_extra_namespaces(&operator, &request).is_ok());
        let denied =
            authorize_extra_namespaces(&DeployOrigin::Api(restricted), &request).unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    }

    #[test]
    fn seed_nodes_are_for_vetted_addresses_a_system_admin_the_operator_or_a_node_without_authentication(
    ) {
        let mut request = request_with_start_timeout(0);
        request.config.as_mut().unwrap().seed_nodes = vec!["10.0.0.1:8091".to_string()];
        let tenant = || {
            DeployOrigin::Api(plexspaces_actor::RequestContext::deployed_code(
                "acme".into(),
                "timed-app".into(),
                &[],
            ))
        };
        let admin = DeployOrigin::Api(plexspaces_actor::RequestContext::system_admin());
        let operator = DeployOrigin::Operator(plexspaces_actor::RequestContext::new_without_auth(
            "acme".into(),
            String::new(),
        ));

        let auth_off = DeployOrigin::Api(plexspaces_actor::RequestContext::new_without_auth(
            "acme".into(),
            "timed-app".into(),
        ));
        // A tenant admin covers its tenant's namespaces but is not the system scope.
        let tenant_admin = DeployOrigin::Api(
            plexspaces_actor::RequestContext::deployed_code("acme".into(), "timed-app".into(), &[])
                .with_admin(true),
        );

        let none: &[String] = &[];
        let denied = authorize_seed_nodes(&tenant(), &request, none).unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        let denied = authorize_seed_nodes(&tenant_admin, &request, none).unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(authorize_seed_nodes(&admin, &request, none).is_ok());
        assert!(authorize_seed_nodes(&operator, &request, none).is_ok());
        assert!(authorize_seed_nodes(&auth_off, &request, none).is_ok());
        assert!(authorize_seed_nodes(&tenant(), &request_with_start_timeout(0), none).is_ok());

        // An address the operator vetted is allowed for a tenant deployer; any other is not.
        let vetted = vec!["10.0.0.1:8091".to_string()];
        assert!(authorize_seed_nodes(&tenant(), &request, &vetted).is_ok());
        request
            .config
            .as_mut()
            .unwrap()
            .seed_nodes
            .push("10.9.9.9:1".to_string());
        let denied = authorize_seed_nodes(&tenant(), &request, &vetted).unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(denied.message().contains("10.9.9.9:1"));
    }

    #[tokio::test]
    async fn an_application_registered_before_is_reported_as_registered() {
        let locator = Arc::new(ServiceLocatorImpl::new());
        let manager = Arc::new(ApplicationManagerImpl::new());
        locator.register_application_manager(manager.clone()).await;
        let service = ApplicationServiceImpl::new(
            locator,
            None,
            std::time::Duration::from_secs(25),
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        )
        .with_application_manager(manager.clone());
        let ctx = plexspaces_actor::RequestContext::new_without_auth(
            "acme".to_string(),
            "chat".to_string(),
        );

        assert!(!service.is_registered(&ctx, "chat").await.unwrap());
        manager
            .register(
                &ctx,
                Box::new(plexspaces_application::SpecApplication::new(
                    ApplicationSpec {
                        name: "chat".to_string(),
                        version: "1.0.0".to_string(),
                        ..Default::default()
                    },
                )),
            )
            .await
            .unwrap();

        assert!(service.is_registered(&ctx, "chat").await.unwrap());
        let other_tenant = plexspaces_actor::RequestContext::new_without_auth(
            "globex".to_string(),
            "chat".to_string(),
        );
        assert!(!service.is_registered(&other_tenant, "chat").await.unwrap());
    }

    #[test]
    fn start_failures_map_to_the_code_that_tells_the_caller_what_to_do() {
        use plexspaces_application::{ApplicationError as E, FailureCause};
        let duration = prost_types::Duration {
            seconds: 5,
            nanos: 0,
        };
        let cases = [
            (
                E::DependencyCycle(vec!["a".into(), "a".into()]),
                tonic::Code::InvalidArgument,
            ),
            (
                E::MissingDependency {
                    application: "a".into(),
                    dependency: "b".into(),
                },
                tonic::Code::InvalidArgument,
            ),
            (E::ConfigError("x".into()), tonic::Code::InvalidArgument),
            (
                E::DependencyFailed("x".into()),
                tonic::Code::FailedPrecondition,
            ),
            (
                E::NotRestartable {
                    application: "a".into(),
                    cause: FailureCause::StopFailed,
                },
                tonic::Code::FailedPrecondition,
            ),
            (E::NotFound("a".into()), tonic::Code::NotFound),
            (E::ShuttingDown, tonic::Code::Unavailable),
            (
                E::StartTimeout(duration.clone()),
                tonic::Code::DeadlineExceeded,
            ),
            (E::StartupFailed("x".into()), tonic::Code::Internal),
            (
                E::ActorLimitReached("the actor limit of the tenant is reached"),
                tonic::Code::ResourceExhausted,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(start_error_status(&error).code(), expected, "{error:?}");
        }
    }

    #[test]
    fn a_refused_actor_cap_reaches_the_caller_with_the_fixed_text_even_inside_a_failed_batch() {
        use plexspaces_application::ApplicationError as E;
        let refusal = E::ActorLimitReached("the actor limit of the tenant is reached");
        let aborted = E::StartAborted {
            application: "app".into(),
            cause: Box::new(E::ActorLimitReached(
                "the actor limit of the tenant is reached",
            )),
            rolled_back: vec![],
            rollback_failed: vec![],
        };

        for error in [refusal, aborted] {
            let status = start_error_status(&error);
            assert_eq!(status.code(), tonic::Code::ResourceExhausted, "{error:?}");
            assert!(
                status
                    .message()
                    .contains("the actor limit of the tenant is reached"),
                "{}",
                status.message()
            );
        }
    }

    #[test]
    fn a_failed_batch_takes_the_code_of_its_cause_and_names_the_failing_application() {
        use plexspaces_application::ApplicationError as E;
        let aborted = E::StartAborted {
            application: "db".into(),
            cause: Box::new(E::StartTimeout(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            })),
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
            config: Some(ApplicationSpec {
                dependencies,
                ..Default::default()
            }),
            ..request_with_start_timeout(0)
        };
        let invalid = |dependencies: Vec<String>| {
            validate_deploy_request(&with(dependencies))
                .unwrap_err()
                .code()
        };

        assert!(validate_deploy_request(&with(vec!["db".into(), "cache".into()])).is_ok());
        assert_eq!(
            invalid((0..=MAX_DEPENDENCIES).map(|n| format!("dep-{n}")).collect()),
            tonic::Code::InvalidArgument
        );
        assert_eq!(invalid(vec!["../etc".into()]), tonic::Code::InvalidArgument);
        assert_eq!(invalid(vec![String::new()]), tonic::Code::InvalidArgument);
        assert_eq!(
            invalid(vec!["x".repeat(MAX_LABEL_BYTES + 1)]),
            tonic::Code::InvalidArgument
        );
    }
}
