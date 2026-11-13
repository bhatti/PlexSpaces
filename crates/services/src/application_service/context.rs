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

// Decision: an application id IS a namespace (its actors, journal state and object registrations
// live in the namespace of that name, and undeploy purges it), so every RPC that names one
// authorizes it against the caller's grant (`authorize` where nothing is derived, `derive`
// where the application's context is used) before any read or side effect, even for RPCs only a
// tenant admin can reach (an admin covers its tenant's namespaces, so the check costs nothing
// there and cannot be forgotten later). The decision uses the grant and the name only: it is
// identical for an existing and a missing application. Rejected alternative: a one-line wrapper
// over `derive` (it hid that deploy discarded the derived context).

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
            plexspaces_actor::request_context_status(&e, plexspaces_actor::FallbackStatus::InvalidArgument, "Invalid request context: ")
        })
    }

    /// The request context a deployment runs under, and whether it came from an API call.
    ///
    /// An API call (a request the auth layer processed, so it carries its
    /// [`plexspaces_actor::AuthLayerApplied`] marker) belongs to the tenant the request context
    /// extraction resolves: the authenticated one, rejected when missing with auth enabled, or
    /// `NO_AUTH_TENANT_ID` with auth disabled. A file-copy or startup deploy runs in process
    /// without the marker; its tenant is the `tenant_id` of the operator-supplied
    /// app-config.toml (`spec_tenant`). Without one it belongs to `NO_AUTH_TENANT_ID` when auth
    /// is disabled and is rejected when auth is enabled, so no deployment ever has an empty
    /// tenant.
    ///
    /// Decision: the marker decides, not the presence of identity headers. The headers are
    /// client-controlled input until the layer vouches for them, so a header-based test would
    /// let a caller that skipped the layer pick the "API" or the "file-copy" path by what it
    /// sends. Rejected alternative: the header test (it also sent a layer-processed request on an
    /// authentication-off node that carried no headers down the file-copy path, with the tenant
    /// of the application's own config).
    pub(super) async fn deployment_context(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
        spec_tenant: &str,
    ) -> Result<(plexspaces_actor::RequestContext, bool), Status> {
        let is_api_deployment = plexspaces_actor::AuthLayerApplied::of(extensions).is_some();
        if is_api_deployment {
            let ctx = crate::request_context_from_grpc_request(
                metadata,
                extensions,
                &std::collections::HashMap::new(),
                &self.service_locator,
            )
            .await
            .map_err(|e| {
                plexspaces_actor::request_context_status(&e, plexspaces_actor::FallbackStatus::InvalidArgument, "Invalid request context: ")
            })?;
            return Ok((ctx, true));
        }
        let Some(tenant) = plexspaces_common::unauthenticated_deploy_tenant(
            spec_tenant,
            self.service_locator.is_auth_disabled().await,
        ) else {
            return Err(Status::failed_precondition(
                "deploying without an authenticated tenant requires `tenant_id` in the application config",
            ));
        };
        Ok((
            // system-scope: a file-copy or startup deploy has no caller; its tenant comes from
            // the operator-supplied app-config.toml, so there is no grant to apply.
            plexspaces_actor::RequestContext::new_without_auth(tenant, String::new()),
            false,
        ))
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
            .await;
        ApplicationServiceImpl::new(service_locator, None)
    }

    #[tokio::test]
    async fn a_file_deploy_without_a_tenant_belongs_to_the_no_auth_tenant_when_auth_is_off() {
        let service = service_with_auth(true).await;
        let metadata = tonic::metadata::MetadataMap::new();

        let (ctx, is_api) = service.deployment_context(&metadata, &no_marker(), "").await.unwrap();
        assert_eq!(ctx.tenant_id(), plexspaces_common::NO_AUTH_TENANT_ID);
        assert!(!is_api);

        let (ctx, _) = service.deployment_context(&metadata, &no_marker(), "acme").await.unwrap();
        assert_eq!(ctx.tenant_id(), "acme", "the operator's app-config.toml tenant wins");
    }

    #[tokio::test]
    async fn a_file_deploy_without_a_tenant_is_rejected_when_auth_is_on() {
        let service = service_with_auth(false).await;
        let metadata = tonic::metadata::MetadataMap::new();

        let status = service.deployment_context(&metadata, &no_marker(), "").await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);

        let (ctx, _) = service.deployment_context(&metadata, &no_marker(), "acme").await.unwrap();
        assert_eq!(ctx.tenant_id(), "acme");
    }

    #[tokio::test]
    async fn an_api_deploy_takes_the_request_tenant_and_ignores_the_spec() {
        let service = service_with_auth(false).await;
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.insert("x-tenant-id", MetadataValue::from_static("from-jwt"));

        let (ctx, is_api) = service.deployment_context(&metadata, &layer_marker(), "from-spec").await.unwrap();
        assert_eq!(ctx.tenant_id(), "from-jwt");
        assert!(is_api);

        let mut no_tenant = tonic::metadata::MetadataMap::new();
        no_tenant.insert("x-namespace", MetadataValue::from_static("ns"));
        let status = service.deployment_context(&no_tenant, &layer_marker(), "from-spec").await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);

        // A request that skipped the layer is an in-process deploy: the headers it carries are
        // not read, so they cannot choose the tenant.
        let (ctx, is_api) = service.deployment_context(&metadata, &no_marker(), "from-spec").await.unwrap();
        assert_eq!(ctx.tenant_id(), "from-spec");
        assert!(!is_api);
    }

    #[tokio::test]
    async fn a_marked_request_without_headers_on_a_node_without_auth_is_an_api_deploy() {
        let service = service_with_auth(true).await;
        let mut marked = tonic::codegen::http::Extensions::new();
        marked.insert(plexspaces_actor::AuthLayerApplied::new(false));

        let (ctx, is_api) = service
            .deployment_context(&tonic::metadata::MetadataMap::new(), &marked, "from-spec")
            .await
            .unwrap();

        assert_eq!(ctx.tenant_id(), plexspaces_common::NO_AUTH_TENANT_ID);
        assert!(is_api);
    }
}
