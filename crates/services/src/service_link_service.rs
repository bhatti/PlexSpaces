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

//! `ServiceLinkService`: gRPC service for runtime management of outbound service links.
//!
//! Adds, removes and reads service links at runtime without restarting the node. When a link is
//! added or removed, the `OutboundHttpClient` registered in the service locator is rebuilt and
//! re-registered.
//!
//! - Holds the service locator to register the rebuilt client.
//! - Keeps the live link catalog (`RwLock<HashMap<String, ServiceLinkConfig>>`), seeded from
//!   `RuntimeConfig.service_links` at construction; the catalog is the only source every reader
//!   (this gRPC service and, through `ServiceLinkAccess`, the dashboard) sees.
//! - Every reader but the system scope gets a `ServiceLinkView`, never the stored link.

use crate::service_locator::ServiceLocatorImpl;
use plexspaces_actor::ServiceLocator as _;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::node::v1::{
    service_link_service_server::ServiceLinkService, AddServiceLinkRequest, AddServiceLinkResponse,
    GetServiceLinkRequest, GetServiceLinkResponse, ListServiceLinksRequest,
    ListServiceLinksResponse, RemoveServiceLinkRequest, RuntimeConfig, ServiceLinkConfig,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tonic::{Request, Response, Status};

/// gRPC implementation of ServiceLinkService.
#[derive(Clone)]
pub struct ServiceLinkServiceImpl {
    service_locator: Arc<ServiceLocatorImpl>,
    /// Live catalog of service links (may differ from RuntimeConfig if changed at runtime).
    links: Arc<RwLock<HashMap<String, ServiceLinkConfig>>>,
    /// Held from the catalog change to the client rebuild's end, so two changes cannot register
    /// clients out of order. Rejected: a version stamp (the locator would need to know it).
    change: Arc<tokio::sync::Mutex<()>>,
}

/// Catalog bounds against a runaway caller. Seeded config links count: a config over the
/// limit accepts replacements only.
const MAX_LINKS: usize = 1_000;
const MAX_LINK_NAME_BYTES: usize = 255;
const MAX_LINK_URL_BYTES: usize = 2_048;

impl ServiceLinkServiceImpl {
    /// Create a new ServiceLinkServiceImpl.
    ///
    /// Seeds the in-memory link catalog from `RuntimeConfig.service_links` if a
    /// RuntimeConfig is already registered in the ServiceLocator.
    pub async fn new(service_locator: Arc<ServiceLocatorImpl>) -> Self {
        let mut initial: HashMap<String, ServiceLinkConfig> = HashMap::new();
        if let Some(rc) = service_locator.get_runtime_config().await {
            for link in rc.service_links {
                if !link.name.is_empty() {
                    initial.insert(link.name.clone(), link);
                }
            }
        }
        Self {
            service_locator,
            links: Arc::new(RwLock::new(initial)),
            change: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Rebuild and re-register the OutboundHttpClient from the current link catalog.
    ///
    /// When the catalog is empty (last link removed), the existing client is explicitly
    /// unregistered by registering a no-op empty client, so callers get a clear
    /// "no client" signal on the next `http_fetch` call.
    async fn rebuild_client(&self) {
        let links: Vec<ServiceLinkConfig> = {
            let guard = self.links.read().await;
            guard.values().cloned().collect()
        };
        if links.is_empty() {
            // Unregister the stale client so callers get "unavailable" on the next call.
            if let Some(clients) = self.service_locator.get_clients_manager().await {
                clients.unregister_outbound_http_client().await;
            }
            return;
        }
        let runtime = RuntimeConfig {
            service_links: links,
            ..Default::default()
        };
        match plexspaces_http_client::ResilientOutboundHttpClient::from_runtime_config(&runtime) {
            Ok(client) if !client.is_empty() => {
                match self.service_locator.get_clients_manager().await {
                    Some(clients) => {
                        clients
                            .register_outbound_http_client(Arc::new(client))
                            .await;
                        tracing::info!("ServiceLinkService: rebuilt OutboundHttpClient");
                    }
                    None => tracing::warn!(
                        "ServiceLinkService: no ClientsManager to hold the rebuilt client"
                    ),
                }
            }
            Ok(_) => {
                tracing::warn!("ServiceLinkService: rebuilt client is empty (no HTTP links)");
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "ServiceLinkService: failed to rebuild OutboundHttpClient"
                );
            }
        }
    }
}

impl ServiceLinkServiceImpl {
    /// The verified context of a request (it only proves who is asking; a link belongs to no
    /// namespace).
    async fn caller_context(
        &self,
        request_metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<RequestContext, Status> {
        let service_locator: Arc<dyn plexspaces_actor::ServiceLocator> =
            self.service_locator.clone();
        crate::request_context_from_grpc_request(
            request_metadata,
            extensions,
            &std::collections::HashMap::new(),
            &service_locator,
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

    /// Whether `ctx` reads the stored links as they are: the system scope, or any caller of a node
    /// without authentication. Every other reader gets the [`ServiceLinkView`] of a link.
    async fn reads_stored_links(&self, ctx: &RequestContext) -> bool {
        ctx.is_system_admin() || self.service_locator.is_auth_disabled().await
    }

    /// `link` as `ctx` may see it, or `None` when the caller's tenant may not use it;
    /// `unredacted` is [`Self::reads_stored_links`], asked once per call.
    fn visible_to(
        unredacted: bool,
        ctx: &RequestContext,
        link: ServiceLinkConfig,
    ) -> Option<ServiceLinkConfig> {
        if unredacted {
            return Some(link);
        }
        redacted_for_tenant(&link, ctx.tenant_id())
    }

    /// The links `ctx` may see, sorted by name.
    ///
    /// Decision: ONE rule for every reader. The gRPC `Get`/`List` and the dashboard (through
    /// `ServiceLinkAccess::list_links`) all read through this function (`Get` through
    /// [`Self::visible_to`], the same rule), so a reader added later cannot skip the redaction.
    /// Rejected alternatives: redacting in each reader (a reader could return the stored link)
    /// and a second, static copy of the links from the configuration (it would bypass the live
    /// catalog and its redaction).
    async fn visible_links(&self, ctx: &RequestContext) -> Vec<ServiceLinkConfig> {
        let unredacted = self.reads_stored_links(ctx).await;
        let mut all: Vec<ServiceLinkConfig> = self.links.read().await.values().cloned().collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all.into_iter()
            .filter_map(|link| Self::visible_to(unredacted, ctx, link))
            .collect()
    }
}

/// What a reader that is not the system scope may learn of a service link: an ALLOW-LIST of
/// fields, built from the stored link for one tenant.
///
/// Decision: a link is node-wide operator configuration shared by every tenant. A tenant (admin
/// or member) may see which links exist and where they point, to declare
/// `required_service_links`, but not the default headers (often an API credential), the names of
/// the key and token environment variables, the userinfo or query of the URL, or which OTHER
/// tenants may use the link. The most `allowed_tenants` can say is whether the caller's own
/// tenant is allowed: an empty list stays empty (every tenant), a list naming the caller's
/// tenant becomes just that tenant, and a link the caller's tenant may not use reads as absent
/// (an empty list would say "everyone" and any other value would be a false statement).
///
/// Design: the view is built by destructuring the stored link WITHOUT a rest pattern, so a field
/// added to `ServiceLinkConfig` stops this file from compiling until someone decides whether
/// readers may see it, and it is hidden until then (the view lists the visible fields, the
/// others are never copied). Rejected alternatives: clearing the credential fields of a copy
/// (a deny-list: a new sensitive field is shown by default, and a guard test only catches the
/// fields it already knows) and refusing the read for tenant admins.
struct ServiceLinkView {
    name: String,
    transport: i32,
    base_url: String,
    publish_to_registry: bool,
    policy_template: Option<String>,
    allowed_tenants: Vec<String>,
}

impl ServiceLinkView {
    /// The view of `link` for `tenant_id`; `None` when that tenant may not use the link.
    fn of(link: &ServiceLinkConfig, tenant_id: &str) -> Option<Self> {
        let ServiceLinkConfig {
            name,
            transport,
            base_url,
            publish_to_registry,
            default_headers: _,
            api_key_header_name: _,
            api_key_env_var: _,
            bearer_token_env_var: _,
            optional_credential: _,
            policy_template,
            allowed_tenants,
        } = link;
        if !plexspaces_http_client::tenant_allowed(allowed_tenants, tenant_id) {
            return None;
        }
        Some(Self {
            name: name.clone(),
            transport: *transport,
            base_url: plexspaces_common::without_userinfo_and_query(base_url),
            publish_to_registry: *publish_to_registry,
            policy_template: policy_template.clone(),
            allowed_tenants: if allowed_tenants.is_empty() {
                Vec::new()
            } else {
                vec![tenant_id.to_string()]
            },
        })
    }

    /// The wire message of this view; every field it does not list stays at its default.
    fn into_config(self) -> ServiceLinkConfig {
        ServiceLinkConfig {
            name: self.name,
            transport: self.transport,
            base_url: self.base_url,
            publish_to_registry: self.publish_to_registry,
            policy_template: self.policy_template,
            allowed_tenants: self.allowed_tenants,
            ..Default::default()
        }
    }
}

/// `link` as a reader of `tenant_id` that is not the system scope may see it ([`ServiceLinkView`]
/// as a wire message), or `None` when that tenant may not use the link. The one redaction of a
/// link: the local listing and the dashboard's check of a peer's answer both call it.
pub(crate) fn redacted_for_tenant(
    link: &ServiceLinkConfig,
    tenant_id: &str,
) -> Option<ServiceLinkConfig> {
    ServiceLinkView::of(link, tenant_id).map(ServiceLinkView::into_config)
}

// Namespace exemption (decision): service links are node-wide outbound configuration, not data of
// a tenant's namespace. Adding and removing them is `SystemOnly`; reading them is `TenantAdmin`
// (an admin reaches every namespace of its tenant) and shows everyone but the system scope the
// [`ServiceLinkView`] of a link. The request context only proves the caller is authenticated, so
// the final namespace is not authorized here.
#[async_trait::async_trait]
impl ServiceLinkService for ServiceLinkServiceImpl {
    async fn add_service_link(
        &self,
        request: Request<AddServiceLinkRequest>,
    ) -> Result<Response<AddServiceLinkResponse>, Status> {
        self.caller_context(request.metadata(), request.extensions())
            .await?;

        let mut link = request
            .into_inner()
            .link
            .ok_or_else(|| Status::invalid_argument("link is required"))?;
        if link.name.is_empty() {
            return Err(Status::invalid_argument("link.name must not be empty"));
        }
        if link.base_url.trim().is_empty() {
            return Err(Status::invalid_argument("link.base_url must not be empty"));
        }
        if link.name.len() > MAX_LINK_NAME_BYTES || link.base_url.len() > MAX_LINK_URL_BYTES {
            return Err(Status::invalid_argument(format!(
                "link.name is at most {MAX_LINK_NAME_BYTES} bytes and link.base_url at most \
                 {MAX_LINK_URL_BYTES}"
            )));
        }
        // Readers below the system scope are shown the base_url, so it holds no credential; the
        // link is stored in the canonical form of the URL that was judged.
        link.base_url = plexspaces_common::canonical_service_link_base_url(&link.base_url)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let _change = self.change.lock().await;
        {
            let mut guard = self.links.write().await;
            if !guard.contains_key(&link.name) && guard.len() >= MAX_LINKS {
                return Err(Status::resource_exhausted(format!(
                    "a node holds at most {MAX_LINKS} service links"
                )));
            }
            guard.insert(link.name.clone(), link.clone());
        }
        self.rebuild_client().await;
        tracing::info!(name = %link.name, "ServiceLinkService: added service link");
        Ok(Response::new(AddServiceLinkResponse {
            request_id: ulid::Ulid::new().to_string(),
            link: Some(link),
        }))
    }

    async fn remove_service_link(
        &self,
        request: Request<RemoveServiceLinkRequest>,
    ) -> Result<Response<()>, Status> {
        self.caller_context(request.metadata(), request.extensions())
            .await?;

        let name = request.into_inner().name;
        if name.is_empty() {
            return Err(Status::invalid_argument("name must not be empty"));
        }
        let _change = self.change.lock().await;
        let removed = {
            let mut guard = self.links.write().await;
            guard.remove(&name).is_some()
        };
        if !removed {
            return Err(Status::not_found(format!(
                "service link '{}' not found",
                name
            )));
        }
        self.rebuild_client().await;
        tracing::info!(%name, "ServiceLinkService: removed service link");
        Ok(Response::new(()))
    }

    async fn get_service_link(
        &self,
        request: Request<GetServiceLinkRequest>,
    ) -> Result<Response<GetServiceLinkResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;

        let name = request.into_inner().name;
        let unredacted = self.reads_stored_links(&ctx).await;
        let guard = self.links.read().await;
        // A link the caller's tenant may not use reads as absent, like a missing one.
        let link = guard
            .get(&name)
            .and_then(|link| Self::visible_to(unredacted, &ctx, link.clone()));
        match link {
            Some(link) => Ok(Response::new(GetServiceLinkResponse {
                request_id: ulid::Ulid::new().to_string(),
                link: Some(link),
            })),
            None => Err(Status::not_found(format!(
                "service link '{}' not found",
                name
            ))),
        }
    }

    async fn list_service_links(
        &self,
        request: Request<ListServiceLinksRequest>,
    ) -> Result<Response<ListServiceLinksResponse>, Status> {
        let ctx = self
            .caller_context(request.metadata(), request.extensions())
            .await?;

        let req = request.into_inner();
        let all = self.visible_links(&ctx).await;

        // Decision: the common page rule (docs/detailed-design.md "Page size"); a caller that wants
        // every link follows the tokens. Rejected: a per-endpoint default of the cap.
        let page_size = plexspaces_common::clamp_page_size(req.page_size)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let start = if req.page_token.is_empty() {
            0usize
        } else {
            all.iter()
                .position(|l| l.name > req.page_token)
                .unwrap_or(all.len())
        };
        let page: Vec<ServiceLinkConfig> =
            all.iter().skip(start).take(page_size).cloned().collect();
        let next_page_token = if page.len() == page_size && start + page_size < all.len() {
            page.last().map(|l| l.name.clone()).unwrap_or_default()
        } else {
            String::new()
        };
        Ok(Response::new(ListServiceLinksResponse {
            request_id: req.request_id.clone(),
            links: page,
            next_page_token,
        }))
    }
}

#[async_trait::async_trait]
impl plexspaces_service_traits::ServiceLinkAccess for ServiceLinkServiceImpl {
    /// The links `ctx` may see, through the same rule as `ListServiceLinks` (`visible_links`):
    /// the dashboard reads them through this method, and a reader that skipped the rule would
    /// show a member or tenant admin the credential-bearing fields the RPC hides.
    async fn list_links(
        &self,
        ctx: &RequestContext,
    ) -> Result<Vec<ServiceLinkConfig>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.visible_links(ctx).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::node::v1::OutboundTransport;

    /// A locator whose authentication switch is frozen off, as the node freezes it at startup, so
    /// no test depends on (or changes) the process environment.
    async fn make_service_locator() -> Arc<ServiceLocatorImpl> {
        let locator = crate::service_locator::ServiceLocatorImpl::new();
        locator.freeze_auth_disabled(true).unwrap();
        let objects = plexspaces_actor::in_memory_object_registry().await;
        let nodes = Arc::new(crate::node_registry::NodeRegistry::new(
            objects.clone(),
            "test-node".to_string(),
            String::new(),
            crate::node_registry::NodeRegistryRuntimeConfig::default(),
            None,
            Arc::new(plexspaces_common::SystemClock),
        ));
        locator
            .register_clients_manager(Arc::new(plexspaces_actor::ClientsManager::new(
                objects,
                nodes,
                Arc::new(plexspaces_actor::GrpcConnectionManager::new(None)),
            )))
            .await;
        Arc::new(locator)
    }

    /// A request to a node without authentication: it needs no identity, and every reader is
    /// shown the stored link.
    fn authed_request<T>(inner: T) -> Request<T> {
        Request::new(inner)
    }

    fn weather_link(name: &str) -> ServiceLinkConfig {
        ServiceLinkConfig {
            name: name.to_string(),
            transport: OutboundTransport::OutboundTransportHttp as i32,
            base_url: format!("https://{}.example.com", name),
            ..Default::default()
        }
    }

    fn credentialed_link(name: &str) -> ServiceLinkConfig {
        ServiceLinkConfig {
            default_headers: HashMap::from([("authorization".to_string(), "secret".to_string())]),
            api_key_header_name: Some("X-Api-Key".to_string()),
            api_key_env_var: Some("PAYMENTS_API_KEY".to_string()),
            bearer_token_env_var: Some("PAYMENTS_BEARER_TOKEN".to_string()),
            ..weather_link(name)
        }
    }

    /// A service seeded with one credentialed link, authentication frozen on or off.
    async fn service_with_credentialed_link(auth_disabled: bool) -> ServiceLinkServiceImpl {
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(auth_disabled).unwrap();
        locator
            .register_runtime_config(RuntimeConfig {
                service_links: vec![credentialed_link("payments")],
                ..Default::default()
            })
            .await;
        ServiceLinkServiceImpl::new(locator).await
    }

    #[tokio::test]
    async fn a_tenant_admin_reads_links_without_their_credential_fields() {
        use plexspaces_actor::namespace_test_callers::{request, Case, CALLERS};
        let svc = service_with_credentialed_link(false).await;
        let admin = &CALLERS[2];

        let get_payments = GetServiceLinkRequest {
            name: "payments".to_string(),
            ..Default::default()
        };
        let got = svc
            .get_service_link(request(admin, Case::Empty, get_payments))
            .await
            .unwrap()
            .into_inner()
            .link
            .unwrap();
        let listed = svc
            .list_service_links(request(
                admin,
                Case::Empty,
                ListServiceLinksRequest::default(),
            ))
            .await
            .unwrap()
            .into_inner()
            .links;

        let expected = ServiceLinkConfig {
            default_headers: HashMap::new(),
            api_key_header_name: None,
            api_key_env_var: None,
            bearer_token_env_var: None,
            ..credentialed_link("payments")
        };
        assert_eq!(got, expected);
        assert_eq!(listed, vec![expected]);
    }

    /// A service seeded with links that allow `allowed` (one link per entry, named by it).
    async fn service_with_restricted_links(
        auth_disabled: bool,
        allowed: &[&[&str]],
    ) -> ServiceLinkServiceImpl {
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(auth_disabled).unwrap();
        let service_links = allowed
            .iter()
            .enumerate()
            .map(|(index, tenants)| ServiceLinkConfig {
                allowed_tenants: tenants.iter().map(|t| t.to_string()).collect(),
                ..weather_link(&format!("link-{index}"))
            })
            .collect();
        locator
            .register_runtime_config(RuntimeConfig {
                service_links,
                ..Default::default()
            })
            .await;
        ServiceLinkServiceImpl::new(locator).await
    }

    #[tokio::test]
    async fn a_tenant_admin_learns_at_most_whether_its_own_tenant_is_allowed() {
        use plexspaces_actor::namespace_test_callers::{request, Case, CALLERS, TENANT};
        // link-0 allows everyone, link-1 names the admin's tenant among others, link-2 not at all.
        let allowed: &[&[&str]] = &[&[], &[TENANT, "t-secret"], &["t-secret"]];
        let svc = service_with_restricted_links(false, allowed).await;
        let admin = &CALLERS[2];
        let get = |index: usize| {
            let svc = svc.clone();
            async move {
                let name = format!("link-{index}");
                let get_link = GetServiceLinkRequest {
                    name,
                    ..Default::default()
                };
                svc.get_service_link(request(admin, Case::Empty, get_link))
                    .await
            }
        };

        let tenants_of_0 = get(0)
            .await
            .unwrap()
            .into_inner()
            .link
            .unwrap()
            .allowed_tenants;
        assert_eq!(tenants_of_0, Vec::<String>::new());
        assert_eq!(
            get(1)
                .await
                .unwrap()
                .into_inner()
                .link
                .unwrap()
                .allowed_tenants,
            [TENANT]
        );
        // A link the tenant may not use reads as absent: nothing true can be said about it
        // without naming other tenants.
        assert_eq!(get(2).await.unwrap_err().code(), tonic::Code::NotFound);

        let listed = svc
            .list_service_links(request(
                admin,
                Case::Empty,
                ListServiceLinksRequest::default(),
            ))
            .await
            .unwrap()
            .into_inner()
            .links;
        let shown: Vec<_> = listed
            .iter()
            .map(|l| (l.name.as_str(), l.allowed_tenants.clone()))
            .collect();
        assert_eq!(
            shown,
            [("link-0", vec![]), ("link-1", vec![TENANT.to_string()])]
        );
    }

    #[tokio::test]
    async fn a_node_without_authentication_shows_every_tenant_of_a_link() {
        let svc = service_with_restricted_links(true, &[&["t1", "t-secret"]]).await;

        let listed = svc
            .list_service_links(authed_request(ListServiceLinksRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .links;

        assert_eq!(listed[0].allowed_tenants, ["t1", "t-secret"]);
    }

    #[tokio::test]
    async fn a_node_without_authentication_shows_the_whole_link() {
        let svc = service_with_credentialed_link(true).await;

        let get_payments = GetServiceLinkRequest {
            name: "payments".to_string(),
            ..Default::default()
        };
        let got = svc
            .get_service_link(authed_request(get_payments))
            .await
            .unwrap()
            .into_inner()
            .link
            .unwrap();

        assert_eq!(got, credentialed_link("payments"));
    }

    /// A service on a node that authenticates, holding exactly `links` (stored as given, without
    /// the checks of `AddServiceLink`, so a test can hold a value the entry points refuse).
    async fn authenticating_service_with(links: Vec<ServiceLinkConfig>) -> ServiceLinkServiceImpl {
        let locator = crate::service_locator::ServiceLocatorImpl::new();
        locator.freeze_auth_disabled(false).unwrap();
        locator
            .register_runtime_config(RuntimeConfig {
                service_links: links,
                ..Default::default()
            })
            .await;
        ServiceLinkServiceImpl::new(Arc::new(locator)).await
    }

    /// The links one reader of tenant `TENANT` is shown by the dashboard path and by the
    /// `ListServiceLinks` RPC, which must agree.
    async fn shown_to(
        svc: &ServiceLinkServiceImpl,
        reader: &RequestContext,
        rpc_caller: &plexspaces_actor::namespace_test_callers::Caller,
    ) -> Vec<ServiceLinkConfig> {
        use plexspaces_actor::namespace_test_callers::{request, Case};
        use plexspaces_service_traits::ServiceLinkAccess;
        let dashboard = svc.list_links(reader).await.unwrap();
        let list_all = ListServiceLinksRequest::default();
        let rpc = svc
            .list_service_links(request(rpc_caller, Case::Empty, list_all))
            .await
            .unwrap()
            .into_inner()
            .links;
        assert_eq!(
            dashboard, rpc,
            "the dashboard and the RPC show the same links"
        );
        dashboard
    }

    #[tokio::test]
    async fn a_member_and_a_tenant_admin_of_a_tenant_the_link_excludes_see_nothing_of_it() {
        use plexspaces_actor::namespace_test_callers::{CALLERS, TENANT};
        let svc = authenticating_service_with(vec![
            ServiceLinkConfig {
                allowed_tenants: vec!["t-secret".to_string()],
                ..credentialed_link("secret-link")
            },
            weather_link("open-link"),
        ])
        .await;
        let member = RequestContext::new_without_auth(TENANT.to_string(), "ns-a".to_string());
        let admin = member.clone().with_admin(true);

        let readers = [
            ("member", &member, &CALLERS[0]),
            ("admin", &admin, &CALLERS[2]),
        ];
        for (label, reader, rpc_caller) in readers {
            let shown = shown_to(&svc, reader, rpc_caller).await;
            let names: Vec<_> = shown.iter().map(|link| link.name.as_str()).collect();
            assert_eq!(names, ["open-link"], "{label}");
        }
        for caller in [&CALLERS[0], &CALLERS[2]] {
            let get = |name: &str| {
                let request = plexspaces_actor::namespace_test_callers::request(
                    caller,
                    plexspaces_actor::namespace_test_callers::Case::Empty,
                    GetServiceLinkRequest {
                        name: name.to_string(),
                        ..Default::default()
                    },
                );
                svc.get_service_link(request)
            };
            assert_eq!(
                get("secret-link").await.unwrap_err().code(),
                tonic::Code::NotFound
            );
            assert!(get("open-link").await.is_ok());
        }
    }

    #[tokio::test]
    async fn a_reader_below_the_system_scope_sees_only_the_allow_listed_fields() {
        use plexspaces_actor::namespace_test_callers::{CALLERS, TENANT};
        let stored = ServiceLinkConfig {
            base_url: "https://user:pw@api.example.com/v1?token=abc".to_string(),
            publish_to_registry: true,
            policy_template: Some("strict".to_string()),
            allowed_tenants: vec![TENANT.to_string(), "t-secret".to_string()],
            ..credentialed_link("payments")
        };
        let svc = authenticating_service_with(vec![stored.clone()]).await;
        let member = RequestContext::new_without_auth(TENANT.to_string(), "ns-a".to_string());

        let shown = shown_to(&svc, &member, &CALLERS[0]).await;

        assert_eq!(
            shown,
            [ServiceLinkConfig {
                name: "payments".to_string(),
                transport: stored.transport,
                base_url: "https://api.example.com/v1".to_string(),
                publish_to_registry: true,
                policy_template: Some("strict".to_string()),
                allowed_tenants: vec![TENANT.to_string()],
                ..Default::default()
            }]
        );
    }

    #[tokio::test]
    async fn the_system_scope_reads_the_stored_link_through_the_dashboard_path() {
        use plexspaces_service_traits::ServiceLinkAccess;
        let svc = authenticating_service_with(vec![credentialed_link("payments")]).await;

        let shown = svc
            .list_links(&RequestContext::system_admin())
            .await
            .unwrap();

        assert_eq!(shown, [credentialed_link("payments")]);
    }

    #[tokio::test]
    async fn a_base_url_with_credentials_is_refused_and_stores_nothing() {
        let svc = ServiceLinkServiceImpl::new(make_service_locator().await).await;
        let refused = [
            "https://user:pw@api.example.com",
            "https://api.example.com/v1?key=1",
            "https:/u:p@h",
            "https:\\\\u:p@h",
            "//u:p@h",
            "u:p@h/x",
        ];
        for base_url in refused {
            let err = svc
                .add_service_link(authed_request(AddServiceLinkRequest {
                    link: Some(ServiceLinkConfig {
                        base_url: base_url.to_string(),
                        ..weather_link("x")
                    }),
                    request_id: String::new(),
                }))
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{base_url}");
        }
        let missing = svc
            .get_service_link(authed_request(GetServiceLinkRequest {
                name: "x".to_string(),
                request_id: String::new(),
            }))
            .await
            .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn test_add_and_get_service_link() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl).await;

        let req = authed_request(AddServiceLinkRequest {
            link: Some(weather_link("payments-api")),
            request_id: ulid::Ulid::new().to_string(),
        });
        let resp = svc.add_service_link(req).await.unwrap();
        assert_eq!(resp.into_inner().link.unwrap().name, "payments-api");

        let get_req = authed_request(GetServiceLinkRequest {
            name: "payments-api".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        });
        let get_resp = svc.get_service_link(get_req).await.unwrap();
        assert_eq!(
            get_resp.into_inner().link.unwrap().base_url,
            "https://payments-api.example.com"
        );
    }

    #[tokio::test]
    async fn a_link_is_stored_and_answered_in_the_canonical_form_of_its_url() {
        let svc = ServiceLinkServiceImpl::new(make_service_locator().await).await;
        let added = svc
            .add_service_link(authed_request(AddServiceLinkRequest {
                link: Some(ServiceLinkConfig {
                    base_url: "  HTTPS://Pay.Example.com:443/v1/ ".to_string(),
                    ..weather_link("pay")
                }),
                request_id: String::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .link
            .unwrap();
        assert_eq!(added.base_url, "https://pay.example.com/v1/");

        let stored = svc
            .get_service_link(authed_request(GetServiceLinkRequest {
                name: "pay".to_string(),
                request_id: String::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .link
            .unwrap();
        assert_eq!(stored.base_url, "https://pay.example.com/v1/");

        let blank = svc
            .add_service_link(authed_request(AddServiceLinkRequest {
                link: Some(ServiceLinkConfig {
                    base_url: "   ".to_string(),
                    ..weather_link("b")
                }),
                request_id: String::new(),
            }))
            .await
            .unwrap_err();
        assert_eq!(blank.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn a_list_page_follows_the_common_rule_and_a_negative_size_is_refused() {
        use plexspaces_common::MAX_PAGE_SIZE;
        let locator = crate::service_locator::ServiceLocatorImpl::new();
        locator.freeze_auth_disabled(true).unwrap();
        let links = (0..MAX_PAGE_SIZE + 5)
            .map(|index| weather_link(&format!("link-{index:05}")))
            .collect();
        locator
            .register_runtime_config(RuntimeConfig {
                service_links: links,
                ..Default::default()
            })
            .await;
        let svc = ServiceLinkServiceImpl::new(Arc::new(locator)).await;
        let list = |asked| {
            svc.list_service_links(authed_request(ListServiceLinksRequest {
                page_size: asked,
                ..Default::default()
            }))
        };

        for (asked, expected) in [
            (0, plexspaces_common::DEFAULT_PAGE_SIZE),
            (5000, MAX_PAGE_SIZE),
            (i32::MAX, MAX_PAGE_SIZE),
        ] {
            let page = list(asked).await.unwrap().into_inner();
            assert_eq!(page.links.len(), expected, "page_size {asked}");
            assert!(
                !page.next_page_token.is_empty(),
                "page_size {asked}: more pages follow"
            );
        }
        let refused = list(-5).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn test_remove_service_link() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl).await;

        svc.add_service_link(authed_request(AddServiceLinkRequest {
            link: Some(weather_link("svc-a")),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap();
        svc.remove_service_link(authed_request(RemoveServiceLinkRequest {
            name: "svc-a".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap();

        let err = svc
            .get_service_link(authed_request(GetServiceLinkRequest {
                name: "svc-a".to_string(),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn test_remove_unregisters_client_when_catalog_empty() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl.clone()).await;

        // Add a link so a client gets registered
        svc.add_service_link(authed_request(AddServiceLinkRequest {
            link: Some(weather_link("temp-link")),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap();
        assert!(sl
            .get_clients_manager()
            .await
            .unwrap()
            .outbound_http_client()
            .await
            .is_some());

        // Remove it — client must be unregistered
        svc.remove_service_link(authed_request(RemoveServiceLinkRequest {
            name: "temp-link".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap();
        assert!(sl
            .get_clients_manager()
            .await
            .unwrap()
            .outbound_http_client()
            .await
            .is_none());
    }

    #[tokio::test]
    async fn test_remove_nonexistent_returns_not_found() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl).await;
        let err = svc
            .remove_service_link(authed_request(RemoveServiceLinkRequest {
                name: "no-such".to_string(),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn test_list_service_links() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl).await;

        for name in &["svc-z", "svc-a", "svc-m"] {
            svc.add_service_link(authed_request(AddServiceLinkRequest {
                link: Some(weather_link(name)),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap();
        }

        let resp = svc
            .list_service_links(authed_request(ListServiceLinksRequest {
                page_size: 0,
                page_token: String::new(),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.links.len(), 3);
        // Sorted by name
        assert_eq!(resp.links[0].name, "svc-a");
        assert_eq!(resp.links[1].name, "svc-m");
        assert_eq!(resp.links[2].name, "svc-z");
    }

    #[tokio::test]
    async fn test_list_pagination() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl).await;

        for name in &["alpha", "beta", "gamma", "delta", "epsilon"] {
            svc.add_service_link(authed_request(AddServiceLinkRequest {
                link: Some(weather_link(name)),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap();
        }

        // Page 1: first 2 entries (sorted: alpha, beta, delta, epsilon, gamma)
        let page1 = svc
            .list_service_links(authed_request(ListServiceLinksRequest {
                page_size: 2,
                page_token: String::new(),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(page1.links.len(), 2);
        assert_eq!(page1.links[0].name, "alpha");
        assert_eq!(page1.links[1].name, "beta");
        assert!(!page1.next_page_token.is_empty());

        // Page 2: next 2 entries
        let page2 = svc
            .list_service_links(authed_request(ListServiceLinksRequest {
                page_size: 2,
                page_token: page1.next_page_token,
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(page2.links.len(), 2);
    }

    #[tokio::test]
    async fn test_add_invalid_link_missing_name() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl).await;
        let err = svc
            .add_service_link(authed_request(AddServiceLinkRequest {
                link: Some(ServiceLinkConfig {
                    name: String::new(),
                    base_url: "https://example.com".to_string(),
                    ..Default::default()
                }),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn a_link_name_or_url_over_the_bound_is_refused() {
        let svc = ServiceLinkServiceImpl::new(make_service_locator().await).await;
        for (name, base_url) in [
            (
                "n".repeat(MAX_LINK_NAME_BYTES + 1),
                "http://example.com".to_string(),
            ),
            (
                "ok".to_string(),
                format!("http://example.com/{}", "p".repeat(MAX_LINK_URL_BYTES)),
            ),
        ] {
            let err = svc
                .add_service_link(authed_request(AddServiceLinkRequest {
                    link: Some(ServiceLinkConfig {
                        name,
                        base_url,
                        ..Default::default()
                    }),
                    request_id: ulid::Ulid::new().to_string(),
                }))
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument);
        }
    }

    #[tokio::test]
    async fn a_full_catalog_refuses_a_new_link_but_still_replaces_an_existing_one() {
        let svc = ServiceLinkServiceImpl::new(make_service_locator().await).await;
        {
            let mut links = svc.links.write().await;
            for i in 0..MAX_LINKS {
                links.insert(
                    format!("l{i}"),
                    ServiceLinkConfig {
                        name: format!("l{i}"),
                        ..Default::default()
                    },
                );
            }
        }
        let add = |name: &str| {
            authed_request(AddServiceLinkRequest {
                link: Some(ServiceLinkConfig {
                    name: name.to_string(),
                    base_url: "http://example.com".to_string(),
                    ..Default::default()
                }),
                request_id: ulid::Ulid::new().to_string(),
            })
        };

        let refused = svc.add_service_link(add("one-too-many")).await.unwrap_err();
        let replaced = svc.add_service_link(add("l0")).await;

        assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
        assert!(replaced.is_ok(), "{replaced:?}");
    }

    #[tokio::test]
    async fn a_link_change_waits_while_another_change_holds_the_lock() {
        let svc = ServiceLinkServiceImpl::new(make_service_locator().await).await;
        let held = svc.change.lock().await;
        let add = tokio::spawn({
            let svc = svc.clone();
            async move {
                svc.add_service_link(authed_request(AddServiceLinkRequest {
                    link: Some(ServiceLinkConfig {
                        name: "waits".to_string(),
                        base_url: "http://example.com".to_string(),
                        ..Default::default()
                    }),
                    request_id: ulid::Ulid::new().to_string(),
                }))
                .await
            }
        });

        // Everything the add does before the lock is non-blocking, so this many turns is ample.
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(!add.is_finished(), "the add must wait for the change lock");
        assert!(
            svc.links.read().await.is_empty(),
            "and must not touch the catalog before it"
        );

        drop(held);
        add.await.unwrap().unwrap();
        assert!(svc.links.read().await.contains_key("waits"));
    }

    #[tokio::test]
    async fn test_add_invalid_link_missing_base_url() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl).await;
        let err = svc
            .add_service_link(authed_request(AddServiceLinkRequest {
                link: Some(ServiceLinkConfig {
                    name: "my-link".to_string(),
                    base_url: String::new(),
                    ..Default::default()
                }),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn test_add_no_link_returns_invalid_argument() {
        let sl = make_service_locator().await;
        let svc = ServiceLinkServiceImpl::new(sl).await;
        let err = svc
            .add_service_link(authed_request(AddServiceLinkRequest {
                link: None,
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn test_seeded_from_runtime_config() {
        // Use ServiceLocatorImpl to register a RuntimeConfig with one link before creating the
        // service.
        let sl = crate::service_locator::ServiceLocatorImpl::new();
        sl.freeze_auth_disabled(true).unwrap();
        let rc = RuntimeConfig {
            service_links: vec![weather_link("pre-seeded")],
            ..Default::default()
        };
        sl.register_runtime_config(rc).await;
        let svc = ServiceLinkServiceImpl::new(Arc::new(sl)).await;

        let get = authed_request(GetServiceLinkRequest {
            name: "pre-seeded".to_string(),
            request_id: ulid::Ulid::new().to_string(),
        });
        let resp = svc.get_service_link(get).await.unwrap();
        assert_eq!(resp.into_inner().link.unwrap().name, "pre-seeded");
    }
}
