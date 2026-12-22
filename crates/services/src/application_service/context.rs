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

//! Tenant resolution of a deployment: API calls versus file-copy and startup deploys.

use super::ApplicationServiceImpl;
use plexspaces_actor::RequestContextExt;
use tonic::Status;

// Decision: an application id IS a namespace, so every RPC naming one authorizes it against the
// caller's grant before any side effect, even for admin-only RPCs (it cannot be forgotten later
// and answers the same for an existing and a missing application).

impl ApplicationServiceImpl {
    /// The request context of the caller of an RPC (the verified tenant and namespace), for
    /// operations on applications that exist already: list, status and undeploy.
    pub(super) async fn caller_context(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<plexspaces_actor::RequestContext, Status> {
        crate::request_context_from_grpc_request(
            metadata,
            extensions,
            &std::collections::HashMap::new(),
            &self.service_locator,
        )
        .await
        .map_err(|e| {
            plexspaces_actor::request_context_status(
                &e,
                plexspaces_actor::FallbackStatus::InvalidArgument,
                "Invalid request context: ",
            )
        })
    }

    /// The origin of a `DeployApplication` RPC: the caller's context, `Unauthenticated` without
    /// the [`plexspaces_actor::AuthLayerApplied`] marker. Rejected: "no marker = operator" (one
    /// forgotten layer would turn every caller into the operator).
    pub(super) async fn api_deploy_origin(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<DeployOrigin, Status> {
        if plexspaces_actor::AuthLayerApplied::of(extensions).is_none() {
            return Err(Status::unauthenticated(
                "the request did not pass the authentication layer",
            ));
        }
        Ok(DeployOrigin::Api(
            self.caller_context(metadata, extensions).await?,
        ))
    }

    /// The origin of an operator deploy of `spec_tenant`: `NO_AUTH_TENANT_ID` when empty with
    /// auth off, rejected when empty with auth on, so no deployment has an empty tenant.
    pub(super) async fn operator_deploy_origin(
        &self,
        spec_tenant: &str,
    ) -> Result<DeployOrigin, Status> {
        let Some(tenant) = plexspaces_common::unauthenticated_deploy_tenant(
            spec_tenant,
            self.service_locator.is_auth_disabled().await,
        ) else {
            return Err(Status::failed_precondition(
                "deploying without an authenticated tenant requires `tenant_id` in the application config",
            ));
        };
        // system-scope: the operator scope of the tenant has no caller and so no grant.
        Ok(DeployOrigin::Operator(
            plexspaces_actor::RequestContext::new_without_auth(tenant, String::new()),
        ))
    }
}

/// Who deploys, with the context the deployment runs under. The origin decides whether the
/// application starts at once, so an API deploy that defers or an operator deploy that starts
/// at once cannot be built. The deployer's grant is checked at API deploy time only, not at
/// restart or on revocation.
pub(super) enum DeployOrigin {
    /// A caller the auth layer processed; the context is theirs. Registers and starts.
    Api(plexspaces_actor::RequestContext),
    /// The node operator (apps directory, release config), with the operator scope of the
    /// tenant. Registers only: the loader starts the applications together in dependency order.
    Operator(plexspaces_actor::RequestContext),
}

impl DeployOrigin {
    /// Whether this is an API deployment: saved to the apps directory when configured, and started
    /// by the deploy itself (an operator deploy is started later by the loader).
    pub(super) fn is_api(&self) -> bool {
        matches!(self, Self::Api(_))
    }

    /// The context the deployment runs under.
    pub(super) fn context(&self) -> &plexspaces_actor::RequestContext {
        match self {
            Self::Api(ctx) | Self::Operator(ctx) => ctx,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceLocatorImpl;
    use std::sync::Arc;
    use tonic::metadata::MetadataValue;

    /// The extensions of a request that skipped the auth layer (an in-process caller).
    fn no_marker() -> tonic::codegen::http::Extensions {
        tonic::codegen::http::Extensions::new()
    }

    /// The extensions of a request the auth layer processed on a node that authenticates.
    fn layer_marker() -> tonic::codegen::http::Extensions {
        let mut extensions = no_marker();
        extensions.insert(plexspaces_actor::AuthLayerApplied::new(true));
        extensions
    }

    async fn service_with_auth(disable_auth: bool) -> ApplicationServiceImpl {
        let service_locator = Arc::new(ServiceLocatorImpl::new());
        service_locator
            .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
                disable_auth,
                oidc: None,
                ..Default::default()
            })
            .await.expect("valid security config");
        ApplicationServiceImpl::new(
            service_locator,
            None,
            std::time::Duration::from_secs(25),
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        )
    }

    #[tokio::test]
    async fn an_operator_deploy_without_a_tenant_belongs_to_the_no_auth_tenant_when_auth_is_off() {
        let service = service_with_auth(true).await;

        let origin = service.operator_deploy_origin("").await.unwrap();
        assert_eq!(
            origin.context().tenant_id(),
            plexspaces_common::NO_AUTH_TENANT_ID
        );
        assert!(matches!(origin, DeployOrigin::Operator(_)));

        let origin = service.operator_deploy_origin("acme").await.unwrap();
        assert_eq!(
            origin.context().tenant_id(),
            "acme",
            "the operator's tenant wins"
        );
    }

    #[tokio::test]
    async fn an_operator_deploy_without_a_tenant_is_rejected_when_auth_is_on() {
        let service = service_with_auth(false).await;

        let status = service.operator_deploy_origin("").await.err().unwrap();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);

        let origin = service.operator_deploy_origin("acme").await.unwrap();
        assert_eq!(origin.context().tenant_id(), "acme");
    }

    #[tokio::test]
    async fn an_api_deploy_takes_the_request_tenant() {
        let service = service_with_auth(false).await;
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.insert("x-tenant-id", MetadataValue::from_static("from-jwt"));

        let origin = service
            .api_deploy_origin(&metadata, &layer_marker())
            .await
            .unwrap();
        assert_eq!(origin.context().tenant_id(), "from-jwt");
        assert!(matches!(origin, DeployOrigin::Api(_)));

        let mut no_tenant = tonic::metadata::MetadataMap::new();
        no_tenant.insert("x-namespace", MetadataValue::from_static("ns"));
        let status = service
            .api_deploy_origin(&no_tenant, &layer_marker())
            .await
            .err()
            .unwrap();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn a_request_without_the_layer_marker_is_unauthenticated_never_an_operator() {
        for disable_auth in [false, true] {
            let service = service_with_auth(disable_auth).await;
            let mut metadata = tonic::metadata::MetadataMap::new();
            metadata.insert("x-tenant-id", MetadataValue::from_static("acme"));

            let status = service
                .api_deploy_origin(&metadata, &no_marker())
                .await
                .err()
                .unwrap();

            assert_eq!(
                status.code(),
                tonic::Code::Unauthenticated,
                "disable_auth {disable_auth}"
            );
        }
    }

    #[tokio::test]
    async fn a_marked_request_without_headers_on_a_node_without_auth_is_an_api_deploy() {
        let service = service_with_auth(true).await;
        let mut marked = tonic::codegen::http::Extensions::new();
        marked.insert(plexspaces_actor::AuthLayerApplied::new(false));

        let origin = service
            .api_deploy_origin(&tonic::metadata::MetadataMap::new(), &marked)
            .await
            .unwrap();

        assert_eq!(
            origin.context().tenant_id(),
            plexspaces_common::NO_AUTH_TENANT_ID
        );
        assert!(matches!(origin, DeployOrigin::Api(_)));
    }
}
