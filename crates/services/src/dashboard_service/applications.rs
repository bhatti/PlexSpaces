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

//! The application table: rows from the object registry, enriched with live status from the
//! local application manager or the owning peer, and the `GetApplications` RPC.

use futures::StreamExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use tonic::{Request, Response, Status};

use plexspaces_actor::grpc_request_context::listable_namespaces;
use plexspaces_actor::{
    max_histogram_bucket_upper_bound_for_labels, sum_counter_for_labels,
    sum_sample_values_for_labels, DiscoverOptions, RequestContextExt,
};
use plexspaces_proto::application::v1::application_service_client::ApplicationServiceClient;
use plexspaces_proto::application::v1::{ApplicationInfo, ApplicationMetrics};
use plexspaces_proto::common::v1::PageResponse;
use plexspaces_proto::dashboard::v1::{GetApplicationsRequest, GetApplicationsResponse};
use plexspaces_proto::node::v1::NodeRegistration;
use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};

use super::objects::{MAX_SCANNED_ROWS, SCAN_CAP_MESSAGE};
use super::remote::{PEER_CALL_CONCURRENCY, PEER_CALL_TIMEOUT};
use super::scope::{authorize_requested, RequestScope};
use super::service::DashboardServiceImpl;

/// The slice of the application list a request asks for. Without a page request the whole
/// list is returned (`limit == usize::MAX`).
struct ApplicationWindow {
    offset: usize,
    limit: usize,
    batch_size: usize,
}

impl ApplicationWindow {
    #[allow(clippy::result_large_err)] // tonic::Status is the canonical gRPC error type
    fn of(req: &GetApplicationsRequest) -> Result<Self, Status> {
        let page_request = req.page.as_ref();
        let (offset, limit) = if page_request.is_some() {
            DashboardServiceImpl::page_window(page_request)?
        } else {
            (0, usize::MAX)
        };
        let batch_size = if limit == usize::MAX {
            500
        } else {
            limit.max(100)
        };
        Ok(Self {
            offset,
            limit,
            batch_size,
        })
    }

    /// A window that admits no row: only the total of the matching rows is of interest.
    fn count_only() -> Self {
        Self {
            offset: 0,
            limit: 0,
            batch_size: 500,
        }
    }

    fn page_response(&self, total_size: usize) -> PageResponse {
        PageResponse {
            request_id: ulid::Ulid::new().to_string(),
            total_size: total_size as i32,
            total_size_known: true,
            offset: self.offset.min(total_size) as i32,
            limit: if self.limit == usize::MAX {
                total_size as i32
            } else {
                self.limit as i32
            },
            has_next: self.limit != usize::MAX && self.offset + self.limit < total_size,
        }
    }
}

/// Collects the rows of one window while the registry is scanned in batches.
struct ApplicationPager {
    window: ApplicationWindow,
    /// Every row that matched the filters, in or out of the page.
    total_size: usize,
    /// The matching rows admitted to the window so far (their status may still be pending).
    admitted: usize,
    /// The matching rows inside the window.
    applications: Vec<ApplicationInfo>,
    /// The tenants of every matching row, in or out of the page.
    tenants: HashSet<String>,
}

/// What one scan of the application registrations found.
struct ApplicationScan {
    /// The rows inside the window, sorted by application id.
    applications: Vec<ApplicationInfo>,
    /// Paging metadata; `total_size` counts every matching row.
    page: PageResponse,
    /// The tenants of every matching row (empty names left out).
    tenants: HashSet<String>,
}

/// How many applications a scope lists and which tenants own them.
pub(super) struct ApplicationTotals {
    /// Number of matching applications.
    pub(super) count: u32,
    /// Tenants of the matching applications.
    pub(super) tenants: HashSet<String>,
}

impl ApplicationPager {
    fn new(window: ApplicationWindow) -> Self {
        Self {
            window,
            total_size: 0,
            admitted: 0,
            applications: Vec::new(),
            tenants: HashSet::new(),
        }
    }

    /// Notes the tenant of one matching row.
    fn note_tenant(&mut self, tenant_id: &str) {
        if !tenant_id.is_empty() {
            self.tenants.insert(tenant_id.to_string());
        }
    }

    /// Counts one matching row and says whether it falls inside the window.
    fn admit(&mut self) -> bool {
        let in_page = self.total_size >= self.window.offset
            && (self.window.limit == usize::MAX || self.admitted < self.window.limit);
        self.total_size += 1;
        self.admitted += usize::from(in_page);
        in_page
    }

    /// The page, sorted by application id, and its paging metadata.
    fn finish(mut self) -> (Vec<ApplicationInfo>, PageResponse) {
        self.applications
            .sort_by(|left, right| left.application_id.cmp(&right.application_id));
        let page = self.window.page_response(self.total_size);
        (self.applications, page)
    }

    /// The scan result: the page of [`Self::finish`] and the tenants seen.
    fn into_scan(mut self) -> ApplicationScan {
        let tenants = std::mem::take(&mut self.tenants);
        let (applications, page) = self.finish();
        ApplicationScan {
            applications,
            page,
            tenants,
        }
    }
}

/// A request for every application on `node_id` (any node when empty) of `tenant_id`.
pub(super) fn unpaged_applications_request(
    node_id: String,
    tenant_id: Option<&str>,
) -> GetApplicationsRequest {
    GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id,
        tenant_id: tenant_id.unwrap_or_default().to_string(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    }
}

/// An application row from its registry entry, before live status is merged in.
///
/// The row's namespace is the registration's, which is what the caller's grant was checked
/// against; it need not equal the application name.
fn application_row(registration: &ObjectRegistration) -> ApplicationInfo {
    use plexspaces_proto::application::v1::ApplicationStatus;
    ApplicationInfo {
        application_id: registration.object_id.clone(),
        name: registration.object_name.clone(),
        tenant_id: registration.tenant_id.clone(),
        version: registration.version.clone(),
        status: ApplicationStatus::ApplicationStatusRunning as i32,
        deployed_at: registration.created_at,
        metrics: None,
        namespace: registration.namespace.clone(),
    }
}

/// Adds the routing latency of the application's namespace (`ns`) to `metrics`, using the same
/// histogram as `record_message_routing_red` / `record_message_routing_metrics`.
fn merge_routing_latency(metrics: &mut ApplicationMetrics, exposition: &str, ns: &[(&str, &str)]) {
    let route_sum_sec = sum_sample_values_for_labels(
        exposition,
        "plexspaces_actor_message_routing_duration_seconds_sum",
        ns,
    );
    let route_count = sum_counter_for_labels(
        exposition,
        "plexspaces_actor_message_routing_duration_seconds_count",
        ns,
    );
    if route_count > 0 {
        let total_ms = (route_sum_sec * 1000.0).ceil() as u64;
        metrics
            .latency_totals_ms
            .insert("message_routing".to_string(), total_ms);
        metrics
            .latency_samples
            .insert("message_routing".to_string(), route_count);
    }
    if let Some(max_secs) = max_histogram_bucket_upper_bound_for_labels(
        exposition,
        "plexspaces_actor_message_routing_duration_seconds",
        ns,
    ) {
        let max_ms = (max_secs * 1000.0).ceil() as u64;
        metrics
            .latency_max_ms
            .insert("message_routing".to_string(), max_ms.max(1));
    }
}

impl DashboardServiceImpl {
    pub(super) async fn get_applications_impl(
        &self,
        request: Request<GetApplicationsRequest>,
    ) -> Result<Response<GetApplicationsResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        // A node without authentication lists every tenant (the system scope) unless the request
        // names one; with authentication the verified tenant is authoritative and a different
        // `tenant_id` is refused (see `resolve_tenant_scope`).
        let scope = self
            .scope_of_request(&metadata, &extensions, &req.tenant_id)
            .await?;
        // A namespace the caller names must be one it may see: denied, not an empty list.
        authorize_requested(&scope.caller, &req.namespace)?;

        let scan = self
            .scan_applications(&req, &scope, ApplicationWindow::of(&req)?)
            .await?;

        Ok(Response::new(GetApplicationsResponse {
            request_id: req.request_id.clone(),
            applications: scan.applications,
            page: Some(scan.page),
        }))
    }

    /// Whether a registry entry is a row of this listing: it matches the request's name,
    /// namespace and tenant filters and its namespace is one the caller may see.
    ///
    /// Decision: the namespace filter and the visibility check use the REGISTRATION's namespace,
    /// never the application name (the registered namespace need not equal the name, so a
    /// name-based check could show or hide the wrong rows).
    fn application_matches_filters(
        registration: &ObjectRegistration,
        req: &GetApplicationsRequest,
        tenant_id: Option<&str>,
        caller: &plexspaces_actor::RequestContext,
    ) -> bool {
        if !caller.can_see_namespace(&registration.namespace) {
            return false;
        }

        if !req.name_pattern.is_empty()
            && !registration.object_name.contains(&req.name_pattern)
            && !registration.object_id.contains(&req.name_pattern)
        {
            return false;
        }

        if !req.namespace.is_empty() && registration.namespace != req.namespace {
            return false;
        }

        // The system scope and a tenant scope filter the same way: by the tenant when one is
        // given, else not at all (the registry context already limits what is scanned).
        tenant_id
            .filter(|value| !value.is_empty())
            .is_none_or(|filter_tenant| registration.tenant_id == filter_tenant)
    }

    /// The number of applications the request's scope lists and their tenants, for the summary
    /// and the node dashboard.
    ///
    /// Decision: the totals are the pager's own over an empty window: the list's filters, no live
    /// status read (docs/services.md, "Peer calls, node table and scan caps").
    pub(super) async fn application_totals_from_registry(
        &self,
        req: &GetApplicationsRequest,
        scope: &RequestScope,
    ) -> Result<ApplicationTotals, Status> {
        let scan = self
            .scan_applications(req, scope, ApplicationWindow::count_only())
            .await?;
        Ok(ApplicationTotals {
            count: scan.page.total_size as u32,
            tenants: scan.tenants,
        })
    }

    /// Scans the registry for the applications of the request's scope and cuts `window`.
    async fn scan_applications(
        &self,
        req: &GetApplicationsRequest,
        scope: &RequestScope,
        window: ApplicationWindow,
    ) -> Result<ApplicationScan, Status> {
        let ctx = self.registry_scan_context(scope).await;
        // The namespaces the caller may list go into the registry query, so a scan never reads
        // the rows of namespaces it may not see; the row check in the matcher stays as the rule
        // for registries that do not filter.
        let namespaces = listable_namespaces(&scope.caller);
        let object_registry = self
            .service_locator
            .get_object_registry()
            .await
            .ok_or_else(|| Status::internal("ObjectRegistry not available in ServiceLocator"))?;

        let mut pager = ApplicationPager::new(window);
        // Read on the first row that needs live status, then shared by the rest of the page.
        let mut live: Option<LiveSources> = None;
        let mut registry_offset = 0;

        loop {
            // One row past the cap is enough to tell that the registry holds more than it.
            let size = pager
                .window
                .batch_size
                .min(MAX_SCANNED_ROWS + 1 - registry_offset);
            let registrations = Self::discover_applications(
                object_registry.as_ref(),
                &ctx,
                namespaces.clone(),
                registry_offset,
                size,
            )
            .await?;
            if registrations.is_empty() {
                break;
            }
            let fetched_count = registrations.len();
            registry_offset += fetched_count;
            if registry_offset > MAX_SCANNED_ROWS {
                return Err(Status::resource_exhausted(SCAN_CAP_MESSAGE));
            }
            self.admit_registrations(registrations, req, scope, &mut pager, &mut live)
                .await;

            if fetched_count < size {
                break;
            }
        }
        Ok(pager.into_scan())
    }

    /// Feeds one batch of registry entries through the filters into `pager`; the rows inside the
    /// window get their live status (read into `live` on the first such row).
    async fn admit_registrations(
        &self,
        registrations: Vec<ObjectRegistration>,
        req: &GetApplicationsRequest,
        scope: &RequestScope,
        pager: &mut ApplicationPager,
        live: &mut Option<LiveSources>,
    ) {
        let tenant_id = scope.tenant_id.as_deref();
        let mut in_page = Vec::new();
        for registration in registrations {
            if !req.node_id.is_empty() && registration.node_id != req.node_id {
                continue;
            }
            if !Self::application_matches_filters(&registration, req, tenant_id, &scope.caller) {
                continue;
            }
            pager.note_tenant(&registration.tenant_id);

            // Only rows in the page are built and get the costly live status.
            if pager.admit() {
                in_page.push((application_row(&registration), registration));
            }
        }
        if in_page.is_empty() {
            return;
        }
        let sources = match live {
            Some(sources) => sources,
            None => live.insert(self.live_sources().await),
        };
        let rows = self.with_live_statuses(in_page, sources).await;
        pager.applications.extend(rows);
    }

    /// One batch of application registrations from the object registry.
    async fn discover_applications(
        object_registry: &dyn plexspaces_actor::ObjectRegistry,
        ctx: &plexspaces_actor::RequestContext,
        namespaces: Option<Vec<String>>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ObjectRegistration>, Status> {
        object_registry
            .discover(
                ctx,
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeApplication),
                    namespaces,
                    offset,
                    limit,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| Self::local_failure("Application list", &e))
    }

    /// Replaces the registry's guess for each row of the page with its live status: from the
    /// local application manager, or from the owning peer when it runs elsewhere. Peers are asked
    /// concurrently, one task per node.
    ///
    /// The peer is dialled at its address in the cluster node table, never at the row's own
    /// `grpc_address`, and a row naming a node outside the table keeps its registry status
    /// (docs/security.md, "Application registrations").
    async fn with_live_statuses(
        &self,
        rows: Vec<(ApplicationInfo, ObjectRegistration)>,
        live: &mut LiveSources,
    ) -> Vec<ApplicationInfo> {
        let mut by_node: BTreeMap<String, Vec<PeerQuery>> = BTreeMap::new();
        for (index, (_, registration)) in rows.iter().enumerate() {
            if registration.node_id == live.local_node_id {
                continue;
            }
            if let Some(address) = self.peer_address(registration, live).await {
                by_node
                    .entry(registration.node_id.clone())
                    .or_default()
                    .push(PeerQuery {
                        index,
                        address,
                        name: registration.object_name.clone(),
                        scope: row_scope(registration),
                    });
            }
        }
        let mut answers = self.query_peers(by_node, live).await;

        let mut merged = Vec::with_capacity(rows.len());
        for (index, (info, registration)) in rows.into_iter().enumerate() {
            merged.push(match answers.remove(&index) {
                Some(remote_info) => peer_row(remote_info, &registration),
                None if registration.node_id == live.local_node_id => {
                    self.with_local_status(info, &registration, live).await
                }
                None => info,
            });
        }
        merged
    }

    /// `info` with the status the local application manager holds, in the scope the row was
    /// registered in (applications are named per tenant, and the system scope has no tenant).
    async fn with_local_status(
        &self,
        mut info: ApplicationInfo,
        registration: &ObjectRegistration,
        live: &LiveSources,
    ) -> ApplicationInfo {
        if let Some(app_manager) = self.service_locator.application_manager().await {
            if let Some(local_info) = app_manager
                .get_application_info(&row_scope(registration), &registration.object_name)
                .await
            {
                info.version = local_info.version;
                info.status = local_info.status;
                info.deployed_at = local_info.deployed_at;
                info.metrics = local_info.metrics;
                live.merge_into(&mut info);
            }
        }
        info
    }

    /// The address of the node of `registration` in the cluster node table, or `None`
    /// (noted once per scan, at debug level: the row keeps its registry status) when the node
    /// already failed in this scan, the table cannot be read, or the node is not in it.
    async fn peer_address(
        &self,
        registration: &ObjectRegistration,
        live: &mut LiveSources,
    ) -> Option<String> {
        let node_id = registration.node_id.as_str();
        if live.unreachable.contains(node_id) || live.node_table_failed {
            return None;
        }
        if live.node_table.is_none() {
            match self.registered_nodes().await {
                Ok(table) => live.node_table = Some(table),
                Err(error) => {
                    // The table is read once per scan, so its failure is noted once too.
                    live.node_table_failed = true;
                    tracing::debug!(error = %error.message(), "node table unavailable for live status");
                    return None;
                }
            }
        }
        let node = live
            .node_table
            .iter()
            .flatten()
            .find(|node| node.node_id == node_id);
        match node {
            Some(node) => Some(plexspaces_common::dialable_node_address(&node.node_address)),
            None => {
                live.note_unreachable(node_id, &"the node is not in the node table");
                None
            }
        }
    }

    /// The statuses of `by_node`'s rows by row index: the nodes are asked concurrently, the rows
    /// of one node in turn within [`PEER_CALL_TIMEOUT`] for the whole page, and a node that
    /// fails or runs out of time stops being asked in this scan (its remaining rows keep their
    /// registry status). Decision: docs/services.md, "Peer calls, node table and scan caps".
    async fn query_peers(
        &self,
        by_node: BTreeMap<String, Vec<PeerQuery>>,
        live: &mut LiveSources,
    ) -> HashMap<usize, ApplicationInfo> {
        let results: Vec<PeerAnswers> = futures::stream::iter(by_node)
            .map(|(node_id, queries)| async move {
                let mut answered = Vec::new();
                let outcome = self
                    .within_node_budget(
                        "Remote application status",
                        &node_id,
                        PEER_CALL_TIMEOUT,
                        self.ask_node(&node_id, &queries, &mut answered),
                    )
                    .await;
                let failure = outcome.err().map(|error| error.message().to_string());
                PeerAnswers {
                    node_id,
                    answered,
                    failure,
                }
            })
            .buffer_unordered(PEER_CALL_CONCURRENCY)
            .collect()
            .await;
        let mut answers = HashMap::new();
        for result in results {
            answers.extend(result.answered);
            if let Some(reason) = result.failure {
                live.note_unreachable(&result.node_id, &reason);
            }
        }
        answers
    }

    /// What the live-status merge reads from this node, read once per list request.
    async fn live_sources(&self) -> LiveSources {
        let local_node_id = self
            .service_locator
            .get_node_config()
            .await
            .map(|cfg| cfg.id)
            .unwrap_or_default();
        let exposition = Some(self.prometheus_exposition().await);
        let actors = match self.service_locator.actor_registry().await {
            Some(registry) => Some(registry.registered_actor_entries().await),
            None => None,
        };
        LiveSources {
            local_node_id,
            exposition,
            actors,
            node_table: None,
            node_table_failed: false,
            unreachable: HashSet::new(),
        }
    }

    /// Asks the node `node_id` for the status of each of `queries` in turn over one pooled
    /// channel, pushing each answer to `answered` as it arrives. A node's rows share its address
    /// (the node table does not depend on the tenant).
    async fn ask_node(
        &self,
        node_id: &str,
        queries: &[PeerQuery],
        answered: &mut Vec<(usize, ApplicationInfo)>,
    ) -> Result<(), Status> {
        let Some(first) = queries.first() else {
            return Ok(());
        };
        let conn_mgr = self
            .service_locator
            .get_grpc_connection_manager()
            .await
            .ok_or_else(|| Status::internal("GrpcConnectionManager not available"))?;
        let channel = self
            .peer_connect(
                node_id,
                conn_mgr.get_application_service_connection(node_id, &first.address),
            )
            .await?;
        let mut client = plexspaces_actor::grpc_client!(ApplicationServiceClient, channel);
        for query in queries {
            match self
                .remote_application_status(&mut client, node_id, query)
                .await
            {
                Ok(status) => answered.push((query.index, status)),
                // The peer answered for this row only: it keeps its registry status and the
                // node's other rows are still asked.
                Err(error)
                    if matches!(
                        error.code(),
                        tonic::Code::NotFound | tonic::Code::PermissionDenied
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// One application status from a peer, in the scope the row is registered under, sent as a
    /// node-to-node call so the peer applies exactly that scope.
    async fn remote_application_status(
        &self,
        client: &mut ApplicationServiceClient<plexspaces_actor::NodeChannel>,
        node_id: &str,
        query: &PeerQuery,
    ) -> Result<ApplicationInfo, Status> {
        let mut request = tonic::Request::new(
            plexspaces_proto::application::v1::GetApplicationStatusRequest {
                request_id: ulid::Ulid::new().to_string(),
                application_id: query.name.clone(),
            },
        );
        *request.metadata_mut() = Self::remote_metadata(&query.scope);
        let response = self
            .peer_call(
                "Remote application status",
                node_id,
                client.get_application_status(request),
            )
            .await?;
        response
            .into_inner()
            .application
            .ok_or_else(|| Status::not_found(format!("Application not found: {}", query.name)))
    }
}

/// One status query to a peer: the page row it answers, where to ask and in which scope.
struct PeerQuery {
    index: usize,
    address: String,
    name: String,
    scope: plexspaces_actor::RequestContext,
}

/// What asking one node returned: the answers by row index and why it stopped, if it failed.
struct PeerAnswers {
    node_id: String,
    answered: Vec<(usize, ApplicationInfo)>,
    failure: Option<String>,
}

/// The scope a registry row was registered in, for asking its status.
fn row_scope(registration: &ObjectRegistration) -> plexspaces_actor::RequestContext {
    // tenant-source: the tenant and namespace stored in the row, which the listing already
    // admitted for the caller (docs/security.md).
    plexspaces_actor::RequestContext::new_without_auth(
        registration.tenant_id.clone(),
        registration.namespace.clone(),
    )
}

/// The row of `registration` with the status its owning peer answered.
fn peer_row(
    mut remote_info: ApplicationInfo,
    registration: &ObjectRegistration,
) -> ApplicationInfo {
    remote_info.application_id = registration.object_id.clone();
    remote_info.name = registration.object_name.clone();
    remote_info.tenant_id = registration.tenant_id.clone();
    remote_info.namespace = registration.namespace.clone();
    remote_info
}

/// What the live-status merge needs from this node, read once per request instead of once per
/// application row: the node's own id, its Prometheus exposition and its registered actors.
struct LiveSources {
    local_node_id: String,
    /// `None` when the node has no recorder.
    exposition: Option<String>,
    /// `(tenant, namespace, actor)` of every registered actor; `None` without an actor registry.
    actors: Option<Vec<(String, String, plexspaces_actor::ActorId)>>,
    /// The cluster node table, read on the first row that runs on a peer.
    node_table: Option<Vec<NodeRegistration>>,
    /// Whether reading the node table failed in this scan (it is not read again).
    node_table_failed: bool,
    /// The peers that could not answer during this scan.
    unreachable: HashSet<String>,
}

impl LiveSources {
    /// Remembers that `node_id` cannot answer in this scan and logs it the first time.
    fn note_unreachable(&mut self, node_id: &str, reason: &dyn std::fmt::Display) {
        if self.unreachable.insert(node_id.to_string()) {
            tracing::debug!(node_id, %reason, "live application status unavailable from the node");
        }
    }

    /// Adds the figures of the application's registered scope to its metrics. Nothing is
    /// added when the node has no recorder.
    fn merge_into(&self, info: &mut ApplicationInfo) {
        if let Some(exposition) = &self.exposition {
            merge_exposition_into(info, exposition, self.actors.as_deref());
        }
    }
}

/// Applies exposition text and the registered actors to one application row.
fn merge_exposition_into(
    info: &mut ApplicationInfo,
    exposition: &str,
    registered_actors: Option<&[(String, String, plexspaces_actor::ActorId)]>,
) {
    // The series of an application are those of its registered tenant and namespace. A
    // namespace name is only unique within a tenant, so both labels are required: summing by
    // the namespace alone would add another tenant's application of the same name.
    let namespace = info.namespace.as_str();
    let tenant = info.tenant_id.as_str();
    if namespace.is_empty() || tenant.is_empty() {
        return;
    }
    let ns = [("tenant_id", tenant), ("namespace", namespace)];
    let mut metrics = info.metrics.take().unwrap_or_default();
    metrics.message_count = metrics.message_count.saturating_add(sum_counter_for_labels(
        exposition,
        "plexspaces_actor_messages_routed_total",
        &ns,
    ));
    metrics.error_count = metrics.error_count.saturating_add(sum_counter_for_labels(
        exposition,
        "plexspaces_actor_messages_failed_total",
        &ns,
    ));
    merge_routing_latency(&mut metrics, exposition, &ns);

    if let Some(actors) = registered_actors {
        let n = actors
            .iter()
            .filter(|(tenant_entry, ns_entry, _)| tenant_entry == tenant && ns_entry == namespace)
            .count() as u64;
        metrics.actor_counts.insert("registered".to_string(), n);
    }
    info.metrics = Some(metrics);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(application_id: &str) -> ApplicationInfo {
        ApplicationInfo {
            application_id: application_id.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_batch_admitted_before_any_row_is_stored_still_respects_the_limit() {
        let mut pager = ApplicationPager::new(ApplicationWindow {
            offset: 2,
            limit: 3,
            batch_size: 100,
        });
        let admitted: Vec<bool> = (0..10).map(|_| pager.admit()).collect();
        assert_eq!(
            admitted,
            [false, false, true, true, true, false, false, false, false, false]
        );
    }

    /// Feeds `ids` (the matching rows, in scan order) through a pager over the window.
    fn page_of(offset: usize, limit: usize, ids: &[&str]) -> (Vec<String>, PageResponse) {
        let mut pager = ApplicationPager::new(ApplicationWindow {
            offset,
            limit,
            batch_size: 100,
        });
        for id in ids {
            if pager.admit() {
                pager.applications.push(row(id));
            }
        }
        let (applications, page) = pager.finish();
        (
            applications.into_iter().map(|a| a.application_id).collect(),
            page,
        )
    }

    #[test]
    fn a_window_admits_its_rows_sorts_them_by_id_and_counts_every_match() {
        let (ids, page) = page_of(1, 2, &["e", "d", "c", "b", "a"]);

        assert_eq!(ids, ["c", "d"], "rows 1 and 2 of the scan, sorted by id");
        assert_eq!(
            (page.total_size, page.offset, page.limit, page.has_next),
            (5, 1, 2, true),
            "total_size counts the matches outside the window too"
        );
    }

    #[test]
    fn an_unpaged_window_returns_every_row_sorted_and_has_no_next_page() {
        let (ids, page) = page_of(0, usize::MAX, &["b", "c", "a"]);

        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(
            (page.total_size, page.offset, page.limit, page.has_next),
            (3, 0, 3, false)
        );
    }

    #[test]
    fn a_window_past_the_end_is_empty_and_reports_the_clamped_offset() {
        let (ids, page) = page_of(9, 2, &["a", "b", "c"]);

        assert!(ids.is_empty());
        assert_eq!(
            (page.total_size, page.offset, page.limit, page.has_next),
            (3, 3, 2, false)
        );
    }

    fn registration(name: &str, namespace: &str) -> ObjectRegistration {
        ObjectRegistration {
            object_id: format!("{name}@node-1"),
            object_name: name.to_string(),
            tenant_id: "acme".to_string(),
            namespace: namespace.to_string(),
            ..Default::default()
        }
    }

    fn caller_holding(grant: &[&str]) -> plexspaces_actor::RequestContext {
        let mut skeleton =
            plexspaces_actor::RequestContext::new_without_auth("acme".to_string(), String::new());
        skeleton.allowed_namespaces = grant.iter().map(|ns| ns.to_string()).collect();
        plexspaces_actor::RequestContext::from_auth(skeleton, true, None).unwrap()
    }

    #[test]
    fn the_filter_matches_by_tenant_only_when_one_is_given() {
        let app = registration("a", "ns-a");
        let req = unpaged_applications_request(String::new(), None);
        let caller = caller_holding(&["*"]);

        let cases = [
            (None, true),
            (Some(""), true),
            (Some("acme"), true),
            (Some("globex"), false),
        ];
        for (tenant, expected) in cases {
            assert_eq!(
                DashboardServiceImpl::application_matches_filters(&app, &req, tenant, &caller),
                expected,
                "{tenant:?}"
            );
        }
    }

    #[test]
    fn a_row_needs_a_registered_namespace_the_caller_may_see_whatever_the_application_is_called() {
        let req = unpaged_applications_request(String::new(), None);
        // The application name equals ANOTHER namespace than the one it is registered in.
        let app = registration("ns-b", "ns-a");

        let holds_a = caller_holding(&["ns-a"]);
        let holds_b = caller_holding(&["ns-b"]);
        let none = caller_holding(&[]);
        let wildcard = caller_holding(&["*"]);
        let system = plexspaces_actor::RequestContext::system_admin();
        let matches = |caller: &plexspaces_actor::RequestContext| {
            DashboardServiceImpl::application_matches_filters(&app, &req, None, caller)
        };
        assert!(
            matches(&holds_a),
            "the registered namespace decides, not the name"
        );
        assert!(!matches(&holds_b), "the name is not the namespace");
        assert!(!matches(&none));
        assert!(matches(&wildcard));
        // An unrestricted caller (no authentication, system scope) sees every row.
        assert!(matches(&system));

        // The requested namespace filter compares the registered namespace as well.
        let mut named = unpaged_applications_request(String::new(), None);
        named.namespace = "ns-a".to_string();
        assert!(DashboardServiceImpl::application_matches_filters(
            &app, &named, None, &holds_a
        ));
        named.namespace = "ns-b".to_string();
        assert!(!DashboardServiceImpl::application_matches_filters(
            &app,
            &named,
            None,
            &caller_holding(&["*"])
        ));
    }

    #[test]
    fn the_row_carries_the_registered_namespace() {
        assert_eq!(
            application_row(&registration("ns-b", "ns-a")).namespace,
            "ns-a"
        );
    }

    const EXPOSITION: &str = "\
plexspaces_actor_messages_routed_total{tenant_id=\"acme\",namespace=\"ns-a\"} 3\n\
plexspaces_actor_messages_routed_total{tenant_id=\"globex\",namespace=\"ns-a\"} 100\n\
plexspaces_actor_messages_routed_total{tenant_id=\"acme\",namespace=\"ns-b\"} 50\n";

    #[test]
    fn application_metrics_sum_only_the_tenant_and_namespace_of_the_row() {
        let mut info = application_row(&registration("billing", "ns-a"));
        merge_exposition_into(&mut info, EXPOSITION, None);
        assert_eq!(info.metrics.unwrap().message_count, 3);

        // A row without a registered namespace gets no namespace-labelled figures.
        let mut unnamed = application_row(&registration("billing", ""));
        merge_exposition_into(&mut unnamed, EXPOSITION, None);
        assert!(unnamed.metrics.is_none());
    }

    #[test]
    fn the_registered_actor_count_follows_the_tenant_and_namespace_of_the_row() {
        let actor = |tenant: &str, namespace: &str, name: &str| {
            (
                tenant.to_string(),
                namespace.to_string(),
                plexspaces_actor::ActorId::from_canonical(&format!(
                    "actor//{name}::{namespace}@n1"
                ))
                .expect("canonical actor id"),
            )
        };
        let actors = [
            actor("acme", "ns-a", "one"),
            actor("acme", "ns-a", "two"),
            actor("acme", "ns-b", "three"),
            actor("globex", "ns-a", "four"),
        ];
        let mut info = application_row(&registration("billing", "ns-a"));

        merge_exposition_into(&mut info, EXPOSITION, Some(&actors));

        assert_eq!(info.metrics.unwrap().actor_counts["registered"], 2);
    }

    #[test]
    fn a_count_window_admits_no_row_and_counts_every_match() {
        let mut pager = ApplicationPager::new(ApplicationWindow::count_only());
        for id in ["a", "b", "c"] {
            if pager.admit() {
                pager.applications.push(row(id));
            }
        }
        let (applications, page) = pager.finish();

        assert!(applications.is_empty(), "no row is read for live status");
        assert_eq!(page.total_size, 3);
    }
}
