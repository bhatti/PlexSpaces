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
}

impl ApplicationServiceImpl {
    /// Creates a new application service.
    ///
    /// ## Arguments
    /// * `service_locator` - ServiceLocator for ApplicationManager, WASM runtime, etc.
    /// * `node_connectivity` - Optional; when set (e.g. by node), deploy will connect to spec.seed_nodes.
    pub fn new(
        service_locator: Arc<dyn ServiceLocator>,
        node_connectivity: Option<Arc<dyn plexspaces_actor::NodeConnectivity>>,
    ) -> Self {
        Self {
            service_locator,
            node_connectivity,
            metric_scopes: Arc::new(BoundedScopes::new(ScopeLabels::new)),
        }
    }

    /// Get ApplicationManager from ServiceLocator (as concrete type)
    pub(super) async fn get_application_manager(
        &self,
    ) -> Result<Arc<plexspaces_application::ApplicationManagerImpl>, Status> {
        let manager_trait = self
            .service_locator
            .application_manager()
            .await
            .ok_or_else(|| {
                Status::failed_precondition("ApplicationManager not registered in ServiceLocator")
            })?;
        // Downcast to concrete type to access methods like register, start, stop
        // Note: as_any takes self: Arc<Self>, so we pass the cloned Arc
        let manager_any = plexspaces_actor::ApplicationManager::as_any(manager_trait.clone());
        manager_any
            .downcast::<plexspaces_application::ApplicationManagerImpl>()
            .map_err(|_| Status::internal("Failed to downcast ApplicationManager to concrete type"))
    }

    /// Get WASM runtime from ServiceLocator
    pub(super) async fn get_wasm_runtime(
        &self,
    ) -> Result<Arc<dyn plexspaces_actor::WasmRuntimeTrait>, Status> {
        self.service_locator
            .get_wasm_runtime()
            .await
            .ok_or_else(|| {
                Status::failed_precondition(
                    "WASM runtime not initialized - node may not be started",
                )
            })
    }
}

#[tonic::async_trait]
impl ApplicationService for ApplicationServiceImpl {
    async fn deploy_application(
        &self,
        request: Request<DeployApplicationRequest>,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        self.deploy(request).await
    }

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
