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

//! Read side: listing applications and reporting the status of one.

use super::ApplicationServiceImpl;
use plexspaces_actor::grpc_request_context::derive;
use plexspaces_actor::{ApplicationManager as ApplicationManagerTrait, RequestContextExt};
use plexspaces_proto::application::v1::{
    ApplicationRuntimeState, GetApplicationStatusRequest, GetApplicationStatusResponse,
    ListApplicationsRequest, ListApplicationsResponse,
};
use std::sync::Arc;
use tonic::{Request, Response, Status};

/// Environment variables from the ApplicationSpec, if it is available.
async fn application_env(
    application_manager: &Arc<plexspaces_application::ApplicationManager>,
    ctx: &plexspaces_actor::RequestContext,
    application_id: &str,
) -> std::collections::HashMap<String, String> {
    use plexspaces_application::application_manager_ext::ApplicationManagerExt;
    ApplicationManagerExt::get_application_spec(application_manager, ctx, application_id)
        .await
        .map(|spec| spec.env)
        .unwrap_or_default()
}

fn runtime_state(
    app_info: &plexspaces_proto::application::v1::ApplicationInfo,
    env: std::collections::HashMap<String, String>,
) -> ApplicationRuntimeState {
    ApplicationRuntimeState {
        name: app_info.name.clone(),
        status: app_info.status,
        start_timestamp_ms: app_info
            .deployed_at
            .as_ref()
            .map(|ts| ts.seconds * 1000)
            .unwrap_or(0),
        supervisor_pid: None, // Supervisor PID not tracked yet
        env,
    }
}

impl ApplicationServiceImpl {
    pub(super) async fn list(
        &self,
        request: Request<ListApplicationsRequest>,
    ) -> Result<Response<ListApplicationsResponse>, Status> {
        // Only the caller's own tenant's applications are listed.
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;
        self.count_application_event(
            "plexspaces_node_application_list_requests_total",
            ctx.tenant_id(),
            ctx.namespace(),
        );
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!("Listing applications");
        }
        let application_manager = self.get_application_manager().await?;
        let applications = application_manager.list_application_infos(&ctx).await;

        Ok(Response::new(ListApplicationsResponse {
            request_id: ulid::Ulid::new().to_string(),
            applications,
        }))
    }

    pub(super) async fn status(
        &self,
        request: Request<GetApplicationStatusRequest>,
    ) -> Result<Response<GetApplicationStatusResponse>, Status> {
        // A peer node asks in the tenant of its caller; an application of another tenant is
        // reported as not found.
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();

        if req.application_id.is_empty() {
            return Err(Status::invalid_argument("application_id is required"));
        }

        // Authorized before the manager is asked, so an application of a namespace the caller
        // cannot reach answers like a missing one would.
        let ctx = derive(&ctx, &req.application_id)?;

        // Get ApplicationManager from ServiceLocator
        let application_manager = self.get_application_manager().await?;

        // Get application status from ApplicationManager
        let app_manager: &dyn ApplicationManagerTrait = application_manager.as_ref();
        let state = app_manager.get_state(&ctx, &req.application_id).await;

        match state {
            Some(_) => {
                // Get full ApplicationInfo from ApplicationManager
                let application = app_manager
                    .get_application_info(&ctx, &req.application_id)
                    .await;

                let env = application_env(&application_manager, &ctx, &req.application_id).await;

                // Build runtime state from application info if available
                let state = application
                    .as_ref()
                    .map(|app_info| runtime_state(app_info, env));
                let (node_id, node_address) = self.local_status_endpoint().await?;

                Ok(Response::new(GetApplicationStatusResponse {
                    request_id: req.request_id.clone(),
                    application,
                    state,
                    error: None,
                    node_id,
                    node_address,
                }))
            }
            // Return self-identifying metadata even for not-found responses so callers probing
            // candidate endpoints can reconcile the responding node deterministically.
            None => {
                let (node_id, node_address) = self.local_status_endpoint().await?;
                Ok(Response::new(GetApplicationStatusResponse {
                    request_id: req.request_id.clone(),
                    application: None,
                    state: None,
                    error: Some("Application not found".to_string()),
                    node_id,
                    node_address,
                }))
            }
        }
    }

    async fn local_status_endpoint(&self) -> Result<(String, String), Status> {
        let node_id = self
            .service_locator
            .get_node_config()
            .await
            .filter(|c| !c.id.is_empty())
            .map(|c| c.id)
            .unwrap_or_default();

        let node_address = if node_id.is_empty() {
            String::new()
        } else {
            let ctx = self
                .service_locator
                .request_context_for_system_operations()
                .await;
            match self.service_locator.get_node_registry().await {
                Some(node_registry) => node_registry
                    .lookup_node(&ctx, &node_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|r| r.node_address)
                    .unwrap_or_default(),
                None => String::new(),
            }
        };
        Ok((node_id, node_address))
    }
}
