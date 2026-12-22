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

//! The [`ApplicationServiceImpl`] state, its constructor and the gRPC trait routing to the
//! per-concern `impl` blocks in the sibling modules.

use plexspaces_actor::{BoundedScopes, ScopeLabels, ServiceLocator};
use plexspaces_proto::application::v1::{
    application_deploy_service_server::ApplicationDeployService,
    application_service_server::ApplicationService, DeployApplicationRequest,
    DeployApplicationResponse, GetApplicationStatusRequest, GetApplicationStatusResponse,
    ListApplicationsRequest, ListApplicationsResponse, UndeployApplicationRequest,
    UndeployApplicationResponse,
};
use std::sync::Arc;
use tonic::{Request, Response, Status};

/// Application service implementation
#[derive(Clone)]
pub struct ApplicationServiceImpl {
    pub(super) service_locator: Arc<dyn ServiceLocator>,
    /// Injected NodeConnectivity for connecting to ApplicationSpec.seed_nodes on deploy (set by node).
    pub(super) node_connectivity: Option<Arc<dyn plexspaces_actor::NodeConnectivity>>,
    /// Bounded `tenant_id`/`namespace` metric labels. A scope gets its own series once an
    /// application deployed or undeployed in it for an authenticated tenant; application names
    /// and ids are never labels.
    pub(super) metric_scopes: Arc<BoundedScopes<ScopeLabels>>,
    /// The node's configured grace period for stopping applications: what an undeploy may take
    /// when neither the request nor the application states a limit.
    pub(super) shutdown_grace: std::time::Duration,
    /// The metrics service a scope is admitted to after a successful deploy or undeploy.
    pub(super) metric_admission: Arc<dyn plexspaces_actor::MetricScopeAdmission>,
    /// The journal and reminder wake handed to the guests of the WASM applications this
    /// service deploys (empty until [`Self::with_durability`]).
    #[cfg(feature = "wasm")]
    pub(super) durability: plexspaces_application::GuestDurability,
    /// The runtime that compiles and instantiates the guests this service deploys (none until
    /// [`Self::with_wasm_runtime`]; a WASM deploy then fails as not ready). It is the concrete
    /// type, not the locator's module-management trait: instantiation needs the module,
    /// config and instance types.
    #[cfg(feature = "wasm")]
    pub(super) wasm_runtime: Option<Arc<plexspaces_wasm_runtime::WasmRuntime>>,
    /// The node's concrete application manager. The locator holds only the introspection
    /// trait; deploy, start and stop need `register` and friends, so the node hands the
    /// concrete type over (no `Any` downcast).
    pub(super) application_manager: Option<Arc<plexspaces_application::ApplicationManagerImpl>>,
}

impl ApplicationServiceImpl {
    /// `node_connectivity`, when set, lets deploy connect to `spec.seed_nodes`.
    /// `shutdown_grace` is the node's grace period, the undeploy limit of last resort.
    /// `metric_admission` gives an established tenant scope its own metric series.
    pub fn new(
        service_locator: Arc<dyn ServiceLocator>,
        node_connectivity: Option<Arc<dyn plexspaces_actor::NodeConnectivity>>,
        shutdown_grace: std::time::Duration,
        metric_admission: Arc<dyn plexspaces_actor::MetricScopeAdmission>,
    ) -> Self {
        Self {
            service_locator,
            node_connectivity,
            metric_scopes: Arc::new(BoundedScopes::new(ScopeLabels::new)),
            shutdown_grace,
            metric_admission,
            #[cfg(feature = "wasm")]
            durability: plexspaces_application::GuestDurability::default(),
            #[cfg(feature = "wasm")]
            wasm_runtime: None,
            application_manager: None,
        }
    }

    /// Hands the node's WASM runtime to the service. The node calls it once; without it a WASM
    /// deploy is refused.
    #[cfg(feature = "wasm")]
    pub fn with_wasm_runtime(mut self, runtime: Arc<plexspaces_wasm_runtime::WasmRuntime>) -> Self {
        self.wasm_runtime = Some(runtime);
        self
    }

    /// Hands the node's application manager to the service. The node calls it once; without it
    /// every application call is refused with `failed_precondition`.
    pub fn with_application_manager(
        mut self,
        manager: Arc<plexspaces_application::ApplicationManagerImpl>,
    ) -> Self {
        self.application_manager = Some(manager);
        self
    }

    /// Hands the node's journal storage and reminder wake handle to the guests of the
    /// applications this service deploys. The node calls it once; a service without it deploys
    /// guests that have no durable journal.
    #[cfg(feature = "wasm")]
    pub fn with_durability(mut self, durability: plexspaces_application::GuestDurability) -> Self {
        self.durability = durability;
        self
    }

    /// The node's application manager, or `failed_precondition` when the node did not hand it over.
    pub(super) async fn get_application_manager(
        &self,
    ) -> Result<Arc<plexspaces_application::ApplicationManagerImpl>, Status> {
        self.application_manager.clone().ok_or_else(|| {
            Status::failed_precondition("ApplicationManager not registered in ApplicationService")
        })
    }

    /// The WASM runtime this service deploys into.
    #[cfg(feature = "wasm")]
    pub(super) fn get_wasm_runtime(
        &self,
    ) -> Result<Arc<plexspaces_wasm_runtime::WasmRuntime>, Status> {
        self.wasm_runtime.clone().ok_or_else(|| {
            Status::failed_precondition("WASM runtime not initialized - node may not be started")
        })
    }
}

/// The admin-only deploy endpoint: the single method of its own gRPC service, so the service's
/// module-sized decode limit does not apply to the other application methods. All logic and
/// checks are those of `ApplicationServiceImpl::deploy`.
#[derive(Clone)]
pub struct ApplicationDeployServiceImpl {
    application: ApplicationServiceImpl,
}

impl ApplicationDeployServiceImpl {
    /// Creates the deploy service on top of the application service whose state it shares.
    pub fn new(application: ApplicationServiceImpl) -> Self {
        Self { application }
    }
}

#[tonic::async_trait]
impl ApplicationDeployService for ApplicationDeployServiceImpl {
    async fn deploy_application(
        &self,
        request: Request<DeployApplicationRequest>,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        self.application.deploy(request).await
    }
}

#[tonic::async_trait]
impl ApplicationService for ApplicationServiceImpl {
    async fn undeploy_application(
        &self,
        request: Request<UndeployApplicationRequest>,
    ) -> Result<Response<UndeployApplicationResponse>, Status> {
        self.undeploy(request).await
    }

    async fn list_applications(
        &self,
        request: Request<ListApplicationsRequest>,
    ) -> Result<Response<ListApplicationsResponse>, Status> {
        self.list(request).await
    }

    async fn get_application_status(
        &self,
        request: Request<GetApplicationStatusRequest>,
    ) -> Result<Response<GetApplicationStatusResponse>, Status> {
        self.status(request).await
    }
}
