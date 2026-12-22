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

//! Registry-backed dashboard views, each served from this node or forwarded to the node the
//! request names: the object registry (`GetObjects`) and service links (`GetServiceLinks`).

use tonic::{Request, Response, Status};

use plexspaces_actor::grpc_connection_manager::ServiceType;
use plexspaces_actor::grpc_request_context::listable_namespaces;
use plexspaces_actor::{DiscoverOptions, RequestContext, RequestContextExt};
use plexspaces_common::MAX_PAGE_SIZE;
use plexspaces_proto::common::v1::PageResponse;
use plexspaces_proto::dashboard::v1::{
    GetObjectsRequest, GetObjectsResponse, GetServiceLinksRequest, GetServiceLinksResponse,
};
use plexspaces_proto::object_registry::v1::{
    DiscoverRequest, HealthStatus, ObjectRegistration, ObjectType,
};

use plexspaces_proto::node::v1::ServiceLinkConfig;

use super::remote::PEER_NODE_BUDGET;
use super::scope::authorize_requested;
use super::service::DashboardServiceImpl;

fn object_type_from_label(label: &str) -> Option<ObjectType> {
    if label.is_empty() {
        return None;
    }
    match label.to_uppercase().as_str() {
        "ACTOR" => Some(ObjectType::ObjectTypeActor),
        "TUPLESPACE" => Some(ObjectType::ObjectTypeTuplespace),
        "SERVICE" => Some(ObjectType::ObjectTypeService),
        "VM" => Some(ObjectType::ObjectTypeVm),
        "APPLICATION" => Some(ObjectType::ObjectTypeApplication),
        "WORKFLOW" => Some(ObjectType::ObjectTypeWorkflow),
        "NODE" => Some(ObjectType::ObjectTypeNode),
        _ => None,
    }
}

fn health_status_from_label(label: &str) -> Option<HealthStatus> {
    if label.is_empty() {
        return None;
    }
    match label.to_uppercase().as_str() {
        "HEALTHY" => Some(HealthStatus::HealthStatusHealthy),
        "DEGRADED" => Some(HealthStatus::HealthStatusDegraded),
        "DEAD" => Some(HealthStatus::HealthStatusDead),
        _ => None,
    }
}

/// The most pages one source (a namespace of a peer's listing, or the local registry) is
/// followed through; one more page is read to learn whether anything is left. A scan over
/// several namespaces makes at most this many calls plus one per namespace in total.
const MAX_SCANNED_PAGES: usize = 10;

/// The most rows a scanned listing reads from its source in total, matching or not: a full
/// page cap of [`MAX_PAGE_SIZE`] rows each. A row beyond it is `ResourceExhausted`; a source that
/// ends at the cap is read to its end (docs/services.md, "Peer calls, node table and scan caps").
pub(super) const MAX_SCANNED_ROWS: usize = MAX_SCANNED_PAGES * MAX_PAGE_SIZE;

/// The most `offset + limit` a scanned listing (forwarded, or local with an id pattern) accepts;
/// the page plus its look-ahead row is then at most [`MAX_SCANNED_ROWS`]. A larger one is
/// `InvalidArgument`.
const MAX_SCAN_WINDOW: usize = MAX_SCANNED_ROWS - 1;

/// The text of the status a scan returns when it reaches its page or row cap.
pub(super) const SCAN_CAP_MESSAGE: &str =
    "this listing reads too many rows to answer: narrow the id pattern or the namespace";

/// The text of the status returned when a source answers with a page token it already gave.
const REPEATED_TOKEN_MESSAGE: &str = "the listing source repeated a page token";

/// # Errors
/// `InvalidArgument` when `offset + limit` exceeds [`MAX_SCAN_WINDOW`].
fn check_scan_window(offset: usize, limit: usize) -> Result<(), Status> {
    if offset.saturating_add(limit) > MAX_SCAN_WINDOW {
        return Err(Status::invalid_argument(format!(
            "this listing reads up to {MAX_SCAN_WINDOW} rows: offset + limit is too large, \
             narrow the listing with a namespace, type or id pattern"
        )));
    }
    Ok(())
}

/// The offset a local scan token names: empty is the start. The scan mints its own tokens, so
/// one that is not an offset is a defect here, not bad input (`Internal`).
fn scanned_page_start(token: &str) -> Result<usize, Status> {
    if token.is_empty() {
        return Ok(0);
    }
    token
        .parse()
        .map_err(|_| Status::internal("the local scan produced a corrupt page token"))
}

/// One page of registrations from some source, with the token of the next page (empty on the
/// last).
struct SourcePage {
    rows: Vec<ObjectRegistration>,
    next_page_token: String,
}

/// Reads `source` namespace by namespace, following each answer's page token, until `wanted`
/// registrations whose id matches `pattern_lowercase` are in hand or the source is exhausted.
///
/// `source(namespace, page_token, page_size)` returns one page. Decision: the pattern is applied
/// BEFORE the page is cut, by one loop for the forwarded and the local listing (docs/services.md,
/// "Scoping decisions").
async fn collect_matching<F, Fut>(
    namespaces: Vec<String>,
    wanted: usize,
    pattern_lowercase: &str,
    mut source: F,
) -> Result<Vec<ObjectRegistration>, Status>
where
    F: FnMut(String, String, usize) -> Fut,
    Fut: std::future::Future<Output = Result<SourcePage, Status>>,
{
    let mut fetched: Vec<ObjectRegistration> = Vec::new();
    let mut scanned = 0_usize;
    // Calls are bounded in total, whatever the pages hold: a page with no rows but a token
    // costs a call like any other.
    let mut calls_left = MAX_SCANNED_PAGES + namespaces.len();
    'namespaces: for namespace in namespaces {
        let mut page_token = String::new();
        let mut cursor = PageCursor::default();
        loop {
            calls_left = calls_left
                .checked_sub(1)
                .ok_or_else(|| Status::resource_exhausted(SCAN_CAP_MESSAGE))?;
            let page_size = if pattern_lowercase.is_empty() {
                (wanted - fetched.len()).clamp(1, MAX_PAGE_SIZE)
            } else {
                MAX_PAGE_SIZE
            };
            let answer = source(
                namespace.clone(),
                std::mem::take(&mut page_token),
                page_size,
            )
            .await?;
            scanned += answer.rows.len();
            if scanned > MAX_SCANNED_ROWS {
                return Err(Status::resource_exhausted(SCAN_CAP_MESSAGE));
            }
            fetched.extend(
                answer
                    .rows
                    .into_iter()
                    .filter(|registration| id_matches(&registration.object_id, pattern_lowercase)),
            );
            if fetched.len() >= wanted {
                break 'namespaces;
            }
            match cursor.advance(answer.next_page_token)? {
                Some(next) => page_token = next,
                None => break,
            }
        }
    }
    Ok(fetched)
}

/// Reads every page of `source` (`source(page_token)` returns one page of items and the token
/// of the next, empty on the last) through a [`PageCursor`], so the page cap and the
/// repeated-token check apply.
///
/// # Errors
/// The source's own status, or the cursor's (see [`PageCursor::advance`]).
async fn collect_all_pages<T, F, Fut>(mut source: F) -> Result<Vec<T>, Status>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<T>, String), Status>>,
{
    let mut items = Vec::new();
    let mut cursor = PageCursor::default();
    let mut page_token = String::new();
    loop {
        let (page, next_page_token) = source(std::mem::take(&mut page_token)).await?;
        items.extend(page);
        if items.len() > MAX_SCANNED_ROWS {
            return Err(Status::resource_exhausted(SCAN_CAP_MESSAGE));
        }
        match cursor.advance(next_page_token)? {
            Some(next) => page_token = next,
            None => return Ok(items),
        }
    }
}

/// Follows the page tokens of one source, a namespace of a listing.
///
/// Decision: it stops a repeated token (`Internal`) and pages beyond [`MAX_SCANNED_PAGES`] plus
/// the look-ahead page (`ResourceExhausted`), because a peer's paging is checked, not trusted
/// (docs/services.md, "Scoping decisions").
#[derive(Default)]
struct PageCursor {
    given: std::collections::HashSet<String>,
    pages: usize,
}

impl PageCursor {
    /// Notes one more page read and returns the token to ask for next, `None` after the last.
    ///
    /// # Errors
    /// `Internal` for a repeated token, `ResourceExhausted` when the page cap is reached.
    fn advance(&mut self, next_page_token: String) -> Result<Option<String>, Status> {
        self.pages += 1;
        if next_page_token.is_empty() {
            return Ok(None);
        }
        if !self.given.insert(next_page_token.clone()) {
            return Err(Status::internal(REPEATED_TOKEN_MESSAGE));
        }
        if self.pages > MAX_SCANNED_PAGES {
            return Err(Status::resource_exhausted(SCAN_CAP_MESSAGE));
        }
        Ok(Some(next_page_token))
    }
}

/// The dashboard row of a registration: identity, placement and health, without metadata.
///
/// Decision: ONE row shape for the local and the forwarded listing; below the system scope
/// `node_id` and `grpc_address` (cluster topology) are dropped (docs/services.md, "Scoping
/// decisions").
fn object_row(r: ObjectRegistration, caller: &RequestContext) -> ObjectRegistration {
    let topology_visible = caller.is_system_admin();
    ObjectRegistration {
        object_id: r.object_id,
        object_name: r.object_name,
        object_type: r.object_type,
        version: r.version,
        tenant_id: r.tenant_id,
        namespace: r.namespace,
        node_id: if topology_visible {
            r.node_id
        } else {
            String::new()
        },
        grpc_address: if topology_visible {
            r.grpc_address
        } else {
            String::new()
        },
        object_category: r.object_category,
        capabilities: r.capabilities,
        metadata: None,
        health_status: r.health_status,
        last_heartbeat: r.last_heartbeat,
        created_at: r.created_at,
        ..Default::default()
    }
}

/// Whether `object_id` contains `pattern_lowercase` (compared without case; empty matches all).
fn id_matches(object_id: &str, pattern_lowercase: &str) -> bool {
    pattern_lowercase.is_empty() || object_id.to_lowercase().contains(pattern_lowercase)
}

/// The namespaces a forwarded listing asks the peer about, in registry order: the one namespace
/// `ctx` is working in, else every namespace its grant lists, else (no restriction) the whole
/// tenant, which one tenant-wide call covers (`""`).
///
/// # Errors
/// `ResourceExhausted` for a grant that lists more namespaces than a token can carry
/// ([`plexspaces_common::MAX_NAMESPACE_ENTRIES`]); one call is issued per listed namespace, so
/// the bound is what keeps a listing's cost fixed.
fn peer_namespaces(ctx: &RequestContext) -> Result<Vec<String>, Status> {
    if !ctx.namespace().is_empty() {
        return Ok(vec![ctx.namespace().to_string()]);
    }
    let Some(mut allowed) = listable_namespaces(ctx) else {
        return Ok(vec![String::new()]);
    };
    if allowed.len() > plexspaces_common::MAX_NAMESPACE_ENTRIES {
        return Err(Status::resource_exhausted(
            "the grant lists more namespaces than one listing can query",
        ));
    }
    allowed.sort();
    allowed.dedup();
    Ok(allowed)
}

/// One page of a scanned listing (forwarded, or local with an id pattern), cut from the matching
/// registrations [`collect_matching`] returned.
///
/// `fetched` holds the matching rows in registry order (namespaces ascending, which the
/// per-namespace answers are concatenated in), at least `offset + limit + 1` of them when that
/// many exist. The page is rows `offset..offset + limit` of the rows `ctx` may see; `has_next`
/// is exact because a row beyond the page was fetched when one exists. The total is not
/// computed (a peer's `total_count` is only its own page size), so it is reported unknown.
///
/// Decision: pure, and the visibility check runs here too, because a peer answers delegated
/// calls with the whole tenant (docs/services.md, "Object listing decisions").
fn objects_page(
    fetched: Vec<ObjectRegistration>,
    ctx: &RequestContext,
    offset: usize,
    limit: usize,
) -> (Vec<ObjectRegistration>, PageResponse) {
    let visible: Vec<ObjectRegistration> = fetched
        .into_iter()
        .filter(|registration| {
            (ctx.is_system_admin() || registration.tenant_id == ctx.tenant_id())
                && ctx.can_see_namespace(&registration.namespace)
        })
        .collect();
    let has_next = visible.len() > offset.saturating_add(limit);
    let objects = visible
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|registration| object_row(registration, ctx))
        .collect();
    let page = PageResponse {
        request_id: ulid::Ulid::new().to_string(),
        total_size: 0,
        total_size_known: false,
        offset: offset as i32,
        limit: limit as i32,
        has_next,
    };
    (objects, page)
}

/// The filters of one listing of this node's own object registry, and the registry to read.
struct LocalObjectQuery<'a> {
    registry: std::sync::Arc<dyn plexspaces_actor::ObjectRegistry>,
    ctx: &'a RequestContext,
    object_type: Option<ObjectType>,
    health_status: Option<HealthStatus>,
    namespaces: Option<Vec<String>>,
}

impl LocalObjectQuery<'_> {
    /// `limit` registrations from `offset`, in the registry's order.
    async fn read(&self, offset: usize, limit: usize) -> Result<Vec<ObjectRegistration>, Status> {
        self.registry
            .discover(
                self.ctx,
                DiscoverOptions {
                    object_type: self.object_type.clone(),
                    health_status: self.health_status.clone(),
                    namespaces: self.namespaces.clone(),
                    offset,
                    limit,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| DashboardServiceImpl::local_failure("Object registry query", &e))
    }

    /// The page `offset..offset + limit`, with one look-ahead row that decides `has_next`.
    async fn page(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<ObjectRegistration>, PageResponse), Status> {
        let registrations = self.read(offset, limit + 1).await?;
        let has_next = registrations.len() > limit;
        let objects = registrations
            .into_iter()
            .take(limit)
            .map(|registration| object_row(registration, self.ctx))
            .collect();
        let page = PageResponse {
            request_id: ulid::Ulid::new().to_string(),
            total_size: 0,
            total_size_known: false,
            offset: offset as i32,
            limit: limit as i32,
            has_next,
        };
        Ok((objects, page))
    }

    /// The page `offset..offset + limit` of the registrations whose id contains
    /// `pattern_lowercase`, scanned with [`collect_matching`] (so the scan caps apply).
    async fn scanned_page(
        &self,
        pattern_lowercase: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<ObjectRegistration>, PageResponse), Status> {
        check_scan_window(offset, limit)?;
        let wanted = offset.saturating_add(limit).saturating_add(1);
        let source = |_namespace: String, token: String, size: usize| async move {
            let start = scanned_page_start(&token)?;
            let rows = self.read(start, size).await?;
            // The token is the offset of the next page; a short page is the last.
            let next_page_token = if rows.len() == size {
                (start + size).to_string()
            } else {
                String::new()
            };
            Ok(SourcePage {
                rows,
                next_page_token,
            })
        };
        let fetched =
            collect_matching(vec![String::new()], wanted, pattern_lowercase, source).await?;
        Ok(objects_page(fetched, self.ctx, offset, limit))
    }
}

impl DashboardServiceImpl {
    /// `GetObjects`: the registry rows of this node or of the node the request names.
    ///
    /// Decision: with no namespace named, this view lists the caller's CURRENT namespace, unlike
    /// `GetApplications` and `GetActors` (docs/services.md, "Object listing decisions").
    pub(super) async fn get_objects_impl(
        &self,
        request: Request<GetObjectsRequest>,
    ) -> Result<Response<GetObjectsResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let local_id = self.local_node_id_string().await;
        let caller = self.dashboard_caller(&metadata, &extensions).await?;
        // A namespace the caller names must be one it may see: denied, not an empty list.
        authorize_requested(&caller, &req.namespace)?;
        // The namespace the list is limited to: the one the request names, else the caller's
        // current one; empty lists every namespace the caller may see.
        let namespace = if req.namespace.is_empty() {
            caller.namespace().to_string()
        } else {
            req.namespace.clone()
        };
        let ctx = caller.clone().with_namespace(namespace);

        if Self::is_local_node_id(&local_id, &req.node_id) {
            self.local_objects(&req, &ctx).await
        } else {
            self.remote_objects(&req, &ctx).await
        }
    }

    /// The objects of this node's registry that `ctx` (the caller, narrowed to the requested
    /// namespace when one is named) may see.
    ///
    /// Decision: the caller's namespaces go into the registry QUERY, so pages and offsets count
    /// visible rows only (docs/services.md, "Object listing decisions").
    async fn local_objects(
        &self,
        req: &GetObjectsRequest,
        ctx: &RequestContext,
    ) -> Result<Response<GetObjectsResponse>, Status> {
        let registry = self
            .service_locator
            .get_object_registry()
            .await
            .ok_or_else(|| Status::unavailable("Object registry not available"))?;

        let query = LocalObjectQuery {
            registry,
            ctx,
            object_type: object_type_from_label(&req.object_type),
            health_status: health_status_from_label(&req.health_status),
            namespaces: listable_namespaces(ctx),
        };
        let (offset, limit) = Self::page_window(req.page.as_ref())?;
        let pattern = req.id_pattern.to_lowercase();

        // Without a pattern the registry pages for us: fetch one look-ahead row to decide
        // `has_next` without a separate count query. With a pattern the rows to skip are the
        // MATCHING ones, which the registry cannot count, so the listing scans (see
        // `collect_matching`) and cuts the page after filtering.
        let (objects, page) = if pattern.is_empty() {
            query.page(offset, limit).await?
        } else {
            query.scanned_page(&pattern, offset, limit).await?
        };

        Ok(Response::new(GetObjectsResponse {
            request_id: req.request_id.clone(),
            objects,
            page: Some(page),
        }))
    }

    /// Remote node: forward through the object registry gRPC client, one `Discover` per
    /// namespace the caller may list, and cut an exact page from the merged answers.
    ///
    /// Decision: one `Discover` per namespace ([`peer_namespaces`]), pages cut by
    /// [`objects_page`] (docs/services.md, "Object listing decisions"). Cost: one call per
    /// listed namespace, plus one per further 1000 rows up to the page boundary.
    async fn remote_objects(
        &self,
        req: &GetObjectsRequest,
        ctx: &RequestContext,
    ) -> Result<Response<GetObjectsResponse>, Status> {
        let (offset, limit) = Self::page_window(req.page.as_ref())?;
        check_scan_window(offset, limit)?;
        let namespaces = peer_namespaces(ctx)?;
        let wanted = offset.saturating_add(limit).saturating_add(1);
        let mut fetched = Vec::new();
        // The channel setup and every call share the node budget (docs/services.md, "Peer calls,
        // node table and scan caps").
        self.within_node_budget(
            "Remote object registry",
            &req.node_id,
            PEER_NODE_BUDGET,
            async {
                fetched = self
                    .fetch_remote_objects(req, ctx, namespaces, wanted)
                    .await?;
                Ok(())
            },
        )
        .await?;
        let (objects, page) = objects_page(fetched, ctx, offset, limit);
        Ok(Response::new(GetObjectsResponse {
            request_id: req.request_id.clone(),
            objects,
            page: Some(page),
        }))
    }

    /// The first `wanted` rows of the node `req.node_id`'s registry matching the request in
    /// `namespaces`, one `Discover` per namespace.
    async fn fetch_remote_objects(
        &self,
        req: &GetObjectsRequest,
        ctx: &RequestContext,
        namespaces: Vec<String>,
        wanted: usize,
    ) -> Result<Vec<ObjectRegistration>, Status> {
        let channel = self
            .get_remote_channel(&req.node_id, ServiceType::ServiceNameObjectRegistry)
            .await?;
        let client = plexspaces_actor::grpc_client!(
            plexspaces_proto::object_registry::v1::object_registry_client::ObjectRegistryClient,
            channel
        );
        let pattern = req.id_pattern.to_lowercase();
        let object_type = object_type_from_label(&req.object_type).map_or(0, |t| t as i32);
        let health_status = health_status_from_label(&req.health_status).map_or(0, |s| s as i32);
        let node_id = req.node_id.as_str();
        let source = |namespace: String, page_token: String, page_size: usize| {
            let scope = ctx.clone().with_namespace(namespace);
            let mut client = client.clone();
            async move {
                let mut remote_req = tonic::Request::new(DiscoverRequest {
                    object_type,
                    health_status,
                    tenant_id: scope.tenant_id().to_string(),
                    namespace: scope.namespace().to_string(),
                    page_size: page_size as i32,
                    page_token,
                    ..Default::default()
                });
                *remote_req.metadata_mut() = Self::remote_metadata(&scope);
                let answer = self
                    .peer_call(
                        "Remote object registry",
                        node_id,
                        client.discover(remote_req),
                    )
                    .await?
                    .into_inner();
                let next_page_token = if answer.has_more {
                    answer.next_page_token
                } else {
                    String::new()
                };
                Ok(SourcePage {
                    rows: answer.registrations,
                    next_page_token,
                })
            }
        };
        collect_matching(namespaces, wanted, &pattern, source).await
    }

    pub(super) async fn get_service_links_impl(
        &self,
        request: Request<GetServiceLinksRequest>,
    ) -> Result<Response<GetServiceLinksResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let local_id = self.local_node_id_string().await;
        let caller = self.dashboard_caller(&metadata, &extensions).await?;
        // Decision: the service-link view is for tenant administrators, local or forwarded
        // (docs/services.md, "Object listing decisions").
        if !caller.is_admin() {
            return Err(Status::permission_denied(
                "service links are visible to tenant administrators",
            ));
        }

        if Self::is_local_node_id(&local_id, &req.node_id) {
            // Decision: the live catalog is the only source (docs/services.md, "Object listing
            // decisions").
            let service_links = match self.service_locator.get_service_link_service().await {
                Some(links) => links
                    .list_links(&caller)
                    .await
                    .map_err(|e| Self::local_failure("Service link list", &e))?,
                None => Vec::new(),
            };
            Ok(Response::new(GetServiceLinksResponse {
                request_id: req.request_id.clone(),
                service_links,
            }))
        } else {
            self.remote_service_links(&req, &caller).await
        }
    }

    /// Remote node: forward via the ServiceLink gRPC client, following the page tokens until the
    /// peer has no further page (the peer's answer is cut into pages of
    /// [`MAX_PAGE_SIZE`] links). At most [`MAX_SCANNED_PAGES`] pages are followed and a
    /// repeated token ends the read (see [`collect_all_pages`]).
    async fn remote_service_links(
        &self,
        req: &GetServiceLinksRequest,
        caller: &RequestContext,
    ) -> Result<Response<GetServiceLinksResponse>, Status> {
        let node_id = req.node_id.as_str();
        let mut service_links = Vec::new();
        self.within_node_budget("Remote service links", node_id, PEER_NODE_BUDGET, async {
            let channel = self
                .get_remote_channel(&req.node_id, ServiceType::ServiceNameServiceLinkService)
                .await?;
            let client = plexspaces_actor::grpc_client!(
                plexspaces_proto::node::v1::service_link_service_client::ServiceLinkServiceClient,
                channel
            );
            service_links = collect_all_pages(|page_token| {
                let mut client = client.clone();
                async move {
                    let list_req = plexspaces_proto::node::v1::ListServiceLinksRequest {
                        page_size: MAX_PAGE_SIZE as i32,
                        page_token,
                        ..Default::default()
                    };
                    let mut remote_req = tonic::Request::new(list_req);
                    *remote_req.metadata_mut() = Self::remote_metadata(caller);
                    let answer = self
                        .peer_call(
                            "Remote service links",
                            node_id,
                            client.list_service_links(remote_req),
                        )
                        .await?
                        .into_inner();
                    Ok((answer.links, answer.next_page_token))
                }
            })
            .await?;
            Ok(())
        })
        .await?;
        // Decision: the peer applies its own link visibility to the delegated call; this node
        // checks the answer again, as it does the rows of `GetObjects` (docs/services.md,
        // "Object listing decisions").
        let sees_every_link =
            caller.is_system_admin() || self.service_locator.is_auth_disabled().await;
        Ok(Response::new(GetServiceLinksResponse {
            request_id: req.request_id.clone(),
            service_links: links_for_caller(service_links, caller, sees_every_link),
        }))
    }
}

/// The links of a peer's answer as the caller's tenant may see them (the redaction of the local
/// listing): a link naming other tenants only is dropped. `sees_every_link` is the system scope or
/// a node without authentication, which read the links as stored, like the local listing.
fn links_for_caller(
    links: Vec<ServiceLinkConfig>,
    caller: &RequestContext,
    sees_every_link: bool,
) -> Vec<ServiceLinkConfig> {
    if sees_every_link {
        return links;
    }
    links
        .iter()
        .filter_map(|link| {
            crate::service_link_service::redacted_for_tenant(link, caller.tenant_id())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A caller of tenant `t1` holding exactly the namespaces `grant`.
    fn caller_holding(grant: &[&str]) -> RequestContext {
        let skeleton = RequestContext {
            tenant_id: "t1".to_string(),
            allowed_namespaces: grant.iter().map(|ns| ns.to_string()).collect(),
            ..Default::default()
        };
        RequestContext::from_auth(skeleton, true, None).unwrap()
    }

    fn registration(object_id: &str, namespace: &str) -> ObjectRegistration {
        ObjectRegistration {
            object_id: object_id.to_string(),
            tenant_id: "t1".to_string(),
            namespace: namespace.to_string(),
            node_id: "node-1".to_string(),
            grpc_address: "http://node-1:9000".to_string(),
            metadata: Some(Default::default()),
            ..Default::default()
        }
    }

    fn ids(objects: &[ObjectRegistration]) -> Vec<&str> {
        objects.iter().map(|o| o.object_id.as_str()).collect()
    }

    fn link(name: &str, tenants: &[&str]) -> ServiceLinkConfig {
        ServiceLinkConfig {
            name: name.to_string(),
            allowed_tenants: tenants.iter().map(|t| t.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_peers_links_of_other_tenants_never_reach_the_caller() {
        let answer = vec![
            link("open", &[]),
            link("mine", &["t1", "t2"]),
            link("theirs", &["t9"]),
        ];
        let names = |links: &[ServiceLinkConfig]| -> Vec<String> {
            links.iter().map(|l| l.name.clone()).collect()
        };

        let tenant_admin = caller_holding(&["*"]);
        let kept = links_for_caller(answer.clone(), &tenant_admin, false);
        assert_eq!(names(&kept), ["open", "mine"]);

        // The system scope and a node without authentication read the links as stored.
        let all = links_for_caller(answer, &tenant_admin, true);
        assert_eq!(names(&all), ["open", "mine", "theirs"]);
    }

    #[test]
    fn a_peers_links_are_redacted_like_the_local_view() {
        let mut secret = link("mine", &["t1", "t2"]);
        secret.base_url = "https://user:pw@peer.example/api?key=1".to_string();
        secret
            .default_headers
            .insert("authorization".to_string(), "Bearer x".to_string());
        secret.api_key_header_name = Some("x-api-key".to_string());
        secret.api_key_env_var = Some("PEER_KEY".to_string());
        secret.bearer_token_env_var = Some("PEER_TOKEN".to_string());
        let caller = caller_holding(&["*"]);

        let kept = links_for_caller(vec![secret.clone()], &caller, false);

        assert_eq!(kept.len(), 1);
        let shown = &kept[0];
        assert!(shown.default_headers.is_empty());
        assert!(shown.api_key_header_name.is_none() && shown.api_key_env_var.is_none());
        assert!(shown.bearer_token_env_var.is_none());
        assert_eq!(shown.base_url, "https://peer.example/api");
        assert_eq!(shown.allowed_tenants, ["t1"], "other tenants are not named");

        // The system scope reads the link as stored.
        let stored = links_for_caller(vec![secret.clone()], &caller, true);
        assert_eq!(stored, vec![secret]);
    }

    #[test]
    fn a_peer_is_asked_about_the_namespaces_the_caller_may_list_in_registry_order() {
        let named = caller_holding(&["*"]).with_namespace("ns-b".to_string());
        assert_eq!(
            peer_namespaces(&named).unwrap(),
            ["ns-b"],
            "the namespace it works in"
        );

        let restricted = caller_holding(&["ns-b", "ns-a", "ns-b"]);
        assert_eq!(
            peer_namespaces(&restricted).unwrap(),
            ["ns-a", "ns-b"],
            "sorted, once each"
        );

        // Whoever may name the empty namespace is served by one tenant-wide call.
        assert_eq!(peer_namespaces(&caller_holding(&["*"])).unwrap(), [""]);
        assert_eq!(
            peer_namespaces(&RequestContext::system_admin()).unwrap(),
            [""]
        );

        // A token with no grant lists nothing, so the peer is not asked at all.
        assert!(peer_namespaces(&caller_holding(&[])).unwrap().is_empty());
    }

    #[test]
    fn a_grant_beyond_the_token_cap_is_refused_instead_of_queried() {
        let names: Vec<String> = (0..=plexspaces_common::MAX_NAMESPACE_ENTRIES)
            .map(|index| format!("ns-{index:03}"))
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();

        let status = peer_namespaces(&caller_holding(&refs)).unwrap_err();

        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
    }

    #[test]
    fn a_forwarded_page_is_exact_over_the_rows_the_caller_may_see() {
        let caller = caller_holding(&["ns-a"]);
        // The peer's rows in registry order; `b1` is a namespace the caller does not hold.
        let fetched = vec![
            registration("a1", "ns-a"),
            registration("a2", "ns-a"),
            registration("b1", "ns-b"),
            registration("a3", "ns-a"),
        ];

        let (first, page) = objects_page(fetched.clone(), &caller, 0, 2);
        assert_eq!(ids(&first), ["a1", "a2"]);
        assert!(page.has_next, "a3 follows the page");
        assert!(
            !page.total_size_known && page.total_size == 0,
            "the registry is not counted"
        );
        assert_eq!((page.offset, page.limit), (0, 2));

        let (last, page) = objects_page(fetched.clone(), &caller, 2, 2);
        assert_eq!(
            ids(&last),
            ["a3"],
            "the hidden row neither counts nor shows"
        );
        assert!(!page.has_next);

        let (none, page) = objects_page(fetched, &caller, 9, 2);
        assert!(none.is_empty() && !page.has_next);
    }

    #[test]
    fn a_forwarded_row_is_the_dashboard_row_without_topology_below_the_system_scope() {
        let rows = || vec![registration("a1", "ns-a")];

        let (tenant_rows, _) = objects_page(rows(), &caller_holding(&["*"]), 0, 10);
        let row = &tenant_rows[0];
        assert!(row.metadata.is_none(), "metadata is never shown");
        assert!(
            row.node_id.is_empty() && row.grpc_address.is_empty(),
            "topology is hidden"
        );
        assert_eq!(
            (row.object_id.as_str(), row.tenant_id.as_str()),
            ("a1", "t1")
        );

        let (system_rows, _) = objects_page(rows(), &RequestContext::system_admin(), 0, 10);
        assert_eq!(system_rows[0].node_id, "node-1");
        assert_eq!(system_rows[0].grpc_address, "http://node-1:9000");
    }

    #[test]
    fn a_row_of_another_tenant_never_reaches_the_page() {
        let mut foreign = registration("x1", "ns-a");
        foreign.tenant_id = "t2".to_string();
        let fetched = vec![registration("a1", "ns-a"), foreign];

        let (tenant_rows, _) = objects_page(fetched.clone(), &caller_holding(&["*"]), 0, 10);
        assert_eq!(ids(&tenant_rows), ["a1"]);

        let (system_rows, _) = objects_page(fetched, &RequestContext::system_admin(), 0, 10);
        assert_eq!(
            ids(&system_rows),
            ["a1", "x1"],
            "the system scope spans tenants"
        );
    }

    #[test]
    fn a_scan_window_beyond_the_cap_is_refused() {
        assert!(check_scan_window(0, 50).is_ok());
        assert!(check_scan_window(MAX_SCAN_WINDOW - 50, 50).is_ok());
        let status = check_scan_window(MAX_SCAN_WINDOW - 49, 50).unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        let overflow = check_scan_window(usize::MAX, 1000).unwrap_err();
        assert_eq!(overflow.code(), tonic::Code::InvalidArgument);
    }

    /// A stub source over `pages[namespace]`, two rows to a page: the token is the index of the
    /// next page. It records every `(namespace, token, page_size)` it is asked.
    fn stub_source(
        pages: Vec<(&'static str, Vec<Vec<ObjectRegistration>>)>,
        asked: std::sync::Arc<std::sync::Mutex<Vec<(String, String, usize)>>>,
    ) -> impl FnMut(String, String, usize) -> std::future::Ready<Result<SourcePage, Status>> {
        move |namespace, token, size| {
            asked
                .lock()
                .unwrap()
                .push((namespace.clone(), token.clone(), size));
            let index: usize = token.parse().unwrap_or(0);
            let (_, namespace_pages) = pages
                .iter()
                .find(|(name, _)| *name == namespace)
                .expect("the stub knows the namespace");
            let rows = namespace_pages.get(index).cloned().unwrap_or_default();
            let next_page_token = if index + 1 < namespace_pages.len() {
                (index + 1).to_string()
            } else {
                String::new()
            };
            std::future::ready(Ok(SourcePage {
                rows,
                next_page_token,
            }))
        }
    }

    #[tokio::test]
    async fn a_pattern_matching_only_rows_beyond_the_first_page_still_fills_the_page() {
        // Three pages of two rows; only the rows of the last page match "needle".
        let pages = vec![(
            "",
            vec![
                vec![registration("hay-1", "ns-a"), registration("hay-2", "ns-a")],
                vec![registration("hay-3", "ns-a"), registration("hay-4", "ns-a")],
                vec![
                    registration("NEEDLE-1", "ns-a"),
                    registration("needle-2", "ns-a"),
                ],
            ],
        )];
        let asked = Default::default();
        let source = stub_source(pages, std::sync::Arc::clone(&asked));

        let fetched = collect_matching(vec![String::new()], 3, "needle", source)
            .await
            .unwrap();

        assert_eq!(ids(&fetched), ["NEEDLE-1", "needle-2"]);
        let tokens: Vec<String> = asked.lock().unwrap().iter().map(|a| a.1.clone()).collect();
        assert_eq!(tokens, ["", "1", "2"], "every page was followed to the end");
        assert!(
            asked.lock().unwrap().iter().all(|a| a.2 == MAX_PAGE_SIZE),
            "full pages"
        );

        let (page, info) = objects_page(fetched, &caller_holding(&["*"]), 0, 1);
        assert_eq!(ids(&page), ["NEEDLE-1"]);
        assert!(info.has_next, "needle-2 follows the page");
    }

    #[tokio::test]
    async fn the_scan_stops_once_the_wanted_rows_are_in_hand() {
        let pages = vec![
            (
                "ns-a",
                vec![vec![registration("a1", "ns-a"), registration("a2", "ns-a")]],
            ),
            ("ns-b", vec![vec![registration("b1", "ns-b")]]),
        ];
        let asked = Default::default();

        let fetched = collect_matching(
            vec!["ns-a".to_string(), "ns-b".to_string()],
            2,
            "",
            stub_source(pages, std::sync::Arc::clone(&asked)),
        )
        .await
        .unwrap();

        assert_eq!(ids(&fetched), ["a1", "a2"]);
        let namespaces: Vec<String> = asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        assert_eq!(namespaces, ["ns-a"], "ns-b is not asked");
        assert_eq!(
            asked.lock().unwrap()[0].2,
            2,
            "without a pattern only missing rows are asked"
        );
    }

    #[tokio::test]
    async fn a_failing_source_fails_the_scan_with_its_status() {
        let source = |_: String, _: String, _: usize| {
            std::future::ready(Err::<SourcePage, Status>(Status::permission_denied("no")))
        };

        let status = collect_matching(vec![String::new()], 1, "", source)
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::PermissionDenied);
    }

    /// A stub peer whose pages are `pages[i]` (token `i`, the first page has the empty token)
    /// and whose next token is `next[i]`.
    fn paged(
        pages: Vec<Vec<u32>>,
        next: Vec<&'static str>,
    ) -> impl FnMut(String) -> std::future::Ready<Result<(Vec<u32>, String), Status>> {
        move |token| {
            let index: usize = if token.is_empty() {
                0
            } else {
                token.parse().unwrap()
            };
            std::future::ready(Ok((pages[index].clone(), next[index].to_string())))
        }
    }

    #[tokio::test]
    async fn every_page_of_a_source_is_followed_to_the_last() {
        let source = paged(vec![vec![1, 2], vec![3], vec![4, 5]], vec!["1", "2", ""]);

        assert_eq!(collect_all_pages(source).await.unwrap(), [1, 2, 3, 4, 5]);
    }

    #[tokio::test]
    async fn a_source_that_repeats_a_token_ends_the_read_with_a_fixed_internal_status() {
        // Page 0 points at 1, page 1 points at 1 again.
        let source = paged(vec![vec![1], vec![2]], vec!["1", "1"]);

        let status = collect_all_pages(source).await.unwrap_err();

        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), REPEATED_TOKEN_MESSAGE);
    }

    #[tokio::test]
    async fn a_source_with_more_pages_than_the_cap_is_exhausted_with_a_fixed_status() {
        // Every page has a new token, so only the page cap ends the read.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let source = |_token: String| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Ok::<_, Status>((vec![n], format!("token-{n}"))))
        };

        let status = collect_all_pages(source).await.unwrap_err();

        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert_eq!(status.message(), SCAN_CAP_MESSAGE);
        // The cap is ten pages plus the look-ahead page that shows whether anything is left.
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            MAX_SCANNED_PAGES + 1
        );
    }

    #[test]
    fn a_local_scan_token_is_an_offset_and_a_corrupt_one_is_internal() {
        assert_eq!(scanned_page_start("").unwrap(), 0);
        assert_eq!(scanned_page_start("1000").unwrap(), 1000);
        for corrupt in ["abc", "-1", "1.5"] {
            assert_eq!(
                scanned_page_start(corrupt).unwrap_err().code(),
                tonic::Code::Internal
            );
        }
    }

    #[tokio::test]
    async fn pages_without_rows_but_with_a_token_are_bounded_across_namespaces() {
        // Every namespace answers 8 empty pages with a fresh token: each stays under its own
        // page cap, so only the total call bound ends the scan.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let source = |_ns: String, token: String, _size: usize| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let page: usize = token.parse().unwrap_or(0);
            let next_page_token = if page < 8 {
                (page + 1).to_string()
            } else {
                String::new()
            };
            std::future::ready(Ok::<_, Status>(SourcePage {
                rows: Vec::new(),
                next_page_token,
            }))
        };
        let namespaces: Vec<String> = (0..3).map(|n| format!("ns-{n}")).collect();
        let total_bound = MAX_SCANNED_PAGES + namespaces.len();

        let status = collect_matching(namespaces, 1, "needle", source)
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert_eq!(status.message(), SCAN_CAP_MESSAGE);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), total_bound);
    }

    #[tokio::test]
    async fn a_pattern_scan_that_reads_the_row_cap_without_enough_matches_is_exhausted() {
        // Every page is full (1000 rows) and none matches; the source never runs out.
        let source = |_ns: String, token: String, size: usize| {
            let start: usize = token.parse().unwrap_or(0);
            let rows = (0..size).map(|i| registration(&format!("hay-{}", start + i), "ns-a"));
            std::future::ready(Ok::<_, Status>(SourcePage {
                rows: rows.collect(),
                next_page_token: (start + size).to_string(),
            }))
        };

        let status = collect_matching(vec![String::new()], 3, "needle", source)
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert_eq!(status.message(), SCAN_CAP_MESSAGE);
    }

    #[tokio::test]
    async fn a_scan_that_finds_its_rows_before_the_caps_is_not_limited_by_them() {
        let source = |_ns: String, token: String, size: usize| {
            let start: usize = token.parse().unwrap_or(0);
            let rows = (0..size).map(|i| registration(&format!("needle-{}", start + i), "ns-a"));
            std::future::ready(Ok::<_, Status>(SourcePage {
                rows: rows.collect(),
                next_page_token: (start + size).to_string(),
            }))
        };

        let fetched = collect_matching(vec![String::new()], 3, "needle", source)
            .await
            .unwrap();

        assert_eq!(fetched.len(), MAX_PAGE_SIZE);
    }

    /// A source of `total` rows named `hay-N`, `size` rows to a page, that hands out a next-page
    /// token after every page that holds rows, the last one included.
    fn source_of_rows(
        total: usize,
    ) -> impl FnMut(String, String, usize) -> std::future::Ready<Result<SourcePage, Status>> {
        move |_ns, token, size| {
            let start: usize = token.parse().unwrap_or(0);
            let end = (start + size).min(total);
            let rows = (start..end)
                .map(|i| registration(&format!("hay-{i}"), "ns-a"))
                .collect();
            let next_page_token = if end > start {
                end.to_string()
            } else {
                String::new()
            };
            std::future::ready(Ok(SourcePage {
                rows,
                next_page_token,
            }))
        }
    }

    #[tokio::test]
    async fn a_source_that_ends_exactly_at_the_row_cap_is_read_to_its_end() {
        // 10 full pages, a token after the tenth, and an empty eleventh page: nothing is left.
        let fetched = collect_matching(
            vec![String::new()],
            3,
            "needle",
            source_of_rows(MAX_SCANNED_ROWS),
        )
        .await
        .unwrap();

        assert!(fetched.is_empty());
    }

    #[tokio::test]
    async fn a_source_with_one_row_beyond_the_row_cap_is_exhausted() {
        let status = collect_matching(
            vec![String::new()],
            3,
            "needle",
            source_of_rows(MAX_SCANNED_ROWS + 1),
        )
        .await
        .unwrap_err();

        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert_eq!(status.message(), SCAN_CAP_MESSAGE);
    }

    #[tokio::test]
    async fn a_source_whose_tenth_page_names_a_token_but_has_no_more_is_read_to_its_end() {
        // Page 10 carries a token; the eleventh page is empty and ends the read.
        let source = |token: String| {
            let index: usize = token.parse().unwrap_or(0);
            let (rows, next) = if index < MAX_SCANNED_PAGES {
                (vec![index as u32], (index + 1).to_string())
            } else {
                (Vec::new(), String::new())
            };
            std::future::ready(Ok::<_, Status>((rows, next)))
        };

        assert_eq!(
            collect_all_pages(source).await.unwrap().len(),
            MAX_SCANNED_PAGES
        );
    }

    #[tokio::test]
    async fn more_rows_than_the_row_cap_are_exhausted_even_when_the_source_ends() {
        let source = |token: String| {
            let index: usize = token.parse().unwrap_or(0);
            let rows = vec![0_u32; if index < 10 { MAX_PAGE_SIZE } else { 1 }];
            let next = if index < 10 {
                (index + 1).to_string()
            } else {
                String::new()
            };
            std::future::ready(Ok::<_, Status>((rows, next)))
        };

        let status = collect_all_pages(source).await.unwrap_err();

        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
    }

    #[tokio::test]
    async fn the_largest_accepted_window_can_be_read_without_reaching_the_row_cap() {
        check_scan_window(MAX_SCAN_WINDOW - 1, 1).unwrap();
        let source = |_ns: String, token: String, size: usize| {
            let start: usize = token.parse().unwrap_or(0);
            let rows = (0..size).map(|i| registration(&format!("row-{}", start + i), "ns-a"));
            std::future::ready(Ok::<_, Status>(SourcePage {
                rows: rows.collect(),
                next_page_token: (start + size).to_string(),
            }))
        };

        // The page plus its look-ahead row: `offset + limit + 1` rows.
        let wanted = MAX_SCAN_WINDOW + 1;
        let fetched = collect_matching(vec![String::new()], wanted, "", source)
            .await
            .unwrap();

        assert_eq!(fetched.len(), MAX_SCANNED_ROWS);
    }

    #[test]
    fn the_id_filter_ignores_case_and_an_empty_pattern_matches_all() {
        assert!(id_matches("Worker-7@node", "worker"));
        assert!(id_matches("anything", ""));
        assert!(!id_matches("cache-1", "worker"));
    }
}
