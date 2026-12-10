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

//! The actor table (`GetActors`). Filtering runs first over the cheap registry inventory;
//! only the requested page is enriched with per-actor lookups (metrics, journal, created-at).

use std::collections::HashMap;
use std::sync::Arc;
use tonic::{Request, Response, Status};

use plexspaces_actor::{ActorId, ActorRegistry, RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::PageResponse;
use plexspaces_proto::dashboard::v1::{ActorInfo, GetActorsRequest, GetActorsResponse};
use plexspaces_proto::metrics::v1::ActorMetrics;
use plexspaces_proto::v1::actor::ActorState as ProtoActorState;

use super::scope::authorize_requested;
use super::service::DashboardServiceImpl;

/// An actor that passed every filter, before the expensive per-actor lookups.
struct ActorCandidate {
    actor_id: ActorId,
    actor_type: String,
    actor_group: String,
    namespace: String,
    tenant_id: String,
    node_id: String,
    status: String,
    behavior_kind: String,
}

/// Registry data read once per request instead of once per actor.
struct ActorInventory {
    configs: HashMap<(String, ActorId), plexspaces_proto::v1::actor::ActorConfig>,
    /// Type of every indexed actor, built once instead of scanning the index per actor.
    types: HashMap<(String, ActorId), String>,
}

impl ActorInventory {
    async fn load(actor_registry: &ActorRegistry) -> Self {
        let configs = actor_registry
            .actor_config_entries()
            .await
            .into_iter()
            .map(|(tenant, actor_id, config)| ((tenant, actor_id), config))
            .collect();
        let types = actor_registry
            .actor_type_entries()
            .await
            .into_iter()
            .flat_map(|(tenant, _namespace, actor_type, actor_ids)| {
                actor_ids
                    .into_iter()
                    .map(move |actor_id| ((tenant.clone(), actor_id), actor_type.clone()))
            })
            .collect();
        Self { configs, types }
    }
}

/// One `GetActors` query: the request, the registry it runs against and the caller's scope.
struct ActorScan<'a> {
    req: &'a GetActorsRequest,
    actor_registry: &'a ActorRegistry,
    inventory: ActorInventory,
    /// The caller, whose grant decides which namespaces' actors are listed.
    caller: &'a RequestContext,
    system_scope: bool,
    tenant_filter: Option<&'a str>,
}

/// Whether an actor of `entry_tenant` is inside the request's tenant filter: a non-system
/// request sees only the filter's tenant, the system scope sees all unless it names a tenant.
fn tenant_in_scope(system_scope: bool, tenant_filter: Option<&str>, entry_tenant: &str) -> bool {
    let named = tenant_filter.filter(|value| !value.is_empty());
    if system_scope {
        named.is_none_or(|filter_tenant| filter_tenant == entry_tenant)
    } else {
        named.is_some_and(|filter_tenant| filter_tenant == entry_tenant)
    }
}

/// Whether an actor of `entry_tenant` in `entry_namespace` is inside the scan's scope before any
/// lookup: its namespace is one the caller may see, and it matches the request's namespace and
/// tenant filters.
fn in_requested_scope(scan: &ActorScan<'_>, entry_tenant: &str, entry_namespace: &str) -> bool {
    scan.caller.can_see_namespace(entry_namespace)
        && (scan.req.namespace.is_empty() || entry_namespace == scan.req.namespace)
        && tenant_in_scope(scan.system_scope, scan.tenant_filter, entry_tenant)
}

/// Whether the actor runs on the node the request names. An id carrying a node
/// (`name@node`) is matched on it; one without is local.
fn actor_on_node(actor_id: &ActorId, requested_node: &str, local_node_id: &str) -> bool {
    let parts: Vec<&str> = actor_id.split('@').collect();
    if parts.len() == 2 {
        parts[1] == requested_node
    } else {
        requested_node == local_node_id
    }
}

/// What the per-actor metrics of one page read from this node, taken once per page.
struct ActorMetricSources {
    /// This node's id; `None` when the node has none, which leaves the rows without metrics.
    node_id: Option<String>,
    /// The node's Prometheus exposition; `None` without a recorder.
    exposition: Option<String>,
    /// `(tenant, namespace, actor)` of every live actor.
    live_actors: Vec<(String, String, ActorId)>,
}

impl ActorMetricSources {
    /// Metrics of one actor row from the unified Prometheus recorder: the row's own tenant and
    /// namespace series (a namespace name is only unique within a tenant). The shard counters
    /// are node-wide and aggregate every tenant, so they are reported only in the system scope.
    ///
    /// An actor is live when this node holds a live entry for the same tenant AND actor id: the
    /// same actor id can exist in two tenants, and another tenant's live actor must not mark
    /// this one live.
    fn actor_metrics(
        &self,
        (tenant_id, namespace): (&str, &str),
        actor_id: &ActorId,
        system_scope: bool,
    ) -> Option<ActorMetrics> {
        let node_id = self.node_id.as_deref()?;
        let exposition = self.exposition.as_deref()?;
        let is_live = self
            .live_actors
            .iter()
            .any(|(tenant, _, id)| tenant == tenant_id && id == actor_id);
        Some(plexspaces_actor::actor_metrics_from_exposition_for_namespace(
            exposition,
            Some(tenant_id),
            namespace,
            system_scope.then_some(node_id),
            is_live,
        ))
    }
}

impl DashboardServiceImpl {
    pub(super) async fn get_actors_impl(
        &self,
        request: Request<GetActorsRequest>,
    ) -> Result<Response<GetActorsResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let scope = self
            .scope_of_request(&metadata, &extensions, &req.tenant_id)
            .await?;
        // A namespace the caller names must be one it may see: denied, not an empty list.
        authorize_requested(&scope.caller, &req.namespace)?;
        let (system_scope, tenant_filter) = (scope.system_scope, scope.tenant_id.clone());

        // Get ActorRegistry
        let actor_registry: Arc<ActorRegistry> = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| Status::internal("ActorRegistry not found in ServiceLocator"))?;

        // Phase 1: filter cheaply, collect candidates without expensive per-actor lookups.
        let candidates = self
            .actor_candidates(
                &req,
                &actor_registry,
                &scope.caller,
                system_scope,
                tenant_filter.as_deref(),
            )
            .await;

        // Phase 2: paginate on the cheap candidate list, then enrich only the page subset.
        let total_size = candidates.len();
        let (offset, limit) = Self::page_window(req.page.as_ref())?;
        let start = offset.min(total_size);
        let end = (start + limit).min(total_size);
        let has_next = end < total_size;
        let page_response = PageResponse {
            request_id: ulid::Ulid::new().to_string(),
            total_size: total_size as i32,
            total_size_known: true,
            offset: start as i32,
            limit: limit as i32,
            has_next,
        };
        let actors = self
            .actor_infos(&actor_registry, &candidates[start..end], system_scope)
            .await;

        Ok(Response::new(GetActorsResponse {
            request_id: req.request_id.clone(),
            actors,
            page: Some(page_response),
        }))
    }

    /// Every registered actor that passes the request's filters.
    ///
    /// Registered actor IDs come from the registry inventory. Behavior filtering is evaluated at
    /// query time so it can compose with status, tenant, namespace, and other runtime state.
    async fn actor_candidates(
        &self,
        req: &GetActorsRequest,
        actor_registry: &ActorRegistry,
        caller: &RequestContext,
        system_scope: bool,
        tenant_filter: Option<&str>,
    ) -> Vec<ActorCandidate> {
        let registered_entries = actor_registry.registered_actor_entries().await;
        let scan = ActorScan {
            req,
            actor_registry,
            inventory: ActorInventory::load(actor_registry).await,
            caller,
            system_scope,
            tenant_filter,
        };
        let mut candidates: Vec<ActorCandidate> = Vec::new();
        for entry in registered_entries {
            if let Some(candidate) = self.actor_candidate(&scan, entry).await {
                candidates.push(candidate);
            }
        }
        candidates
    }

    /// The candidate for one registry entry, or `None` when a filter rejects it.
    async fn actor_candidate(
        &self,
        scan: &ActorScan<'_>,
        (entry_tenant_id, entry_namespace, actor_id): (String, String, ActorId),
    ) -> Option<ActorCandidate> {
        let ActorScan {
            req,
            actor_registry,
            inventory,
            ..
        } = scan;
        // Visibility first: a row of a namespace the caller may not see is never inspected.
        if !in_requested_scope(scan, &entry_tenant_id, &entry_namespace) {
            return None;
        }

        // Apply filters (proto fields are String, not Option<String>, so check if empty)
        if !req.actor_id_pattern.is_empty() && !actor_id.contains(&req.actor_id_pattern) {
            return None;
        }

        if !req.node_id.is_empty() && !self.is_on_requested_node(&actor_id, &req.node_id).await {
            return None;
        }

        // The row's own tenant and namespace are required because the system scope has no
        // tenant of its own to derive from.
        // system-scope: read-only state lookups for a row the checks above admitted for the caller.
        let entry_ctx = RequestContext::new_without_auth(
            entry_tenant_id.clone(),
            entry_namespace.clone(),
        );
        let (actor_type, behavior_kind) = Self::type_and_behavior_if_matching(
            scan,
            &entry_tenant_id,
            &entry_ctx,
            &actor_id,
        )
        .await?;

        let current_status = Self::status_of(actor_registry, &entry_ctx, &actor_id).await;

        // Apply status filter
        if !Self::actor_status_matches(&req.status, &current_status) {
            return None;
        }

        let actor_group = inventory
            .configs
            .get(&(entry_tenant_id.clone(), actor_id.clone()))
            .and_then(|config| config.actor_groups.first())
            .cloned()
            .unwrap_or_default();

        if !req.actor_group.is_empty() && actor_group != req.actor_group {
            return None;
        }

        Some(ActorCandidate {
            node_id: actor_id.node_id().to_string(),
            actor_id,
            actor_type,
            actor_group,
            namespace: entry_namespace,
            tenant_id: entry_tenant_id,
            status: current_status,
            behavior_kind,
        })
    }

    /// The actor type (from the type index) and behavior kind of an entry, or `None` when the
    /// request's type or behavior filter rejects it.
    async fn type_and_behavior_if_matching(
        scan: &ActorScan<'_>,
        entry_tenant_id: &str,
        entry_ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<(String, String)> {
        // Get actor type from actor_type_index
        let actor_type = scan
            .inventory
            .types
            .get(&(entry_tenant_id.to_string(), actor_id.clone()))
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());

        if !scan.req.actor_type.is_empty() && actor_type != scan.req.actor_type {
            return None;
        }

        let behavior_kind =
            Self::behavior_kind_of(scan.actor_registry, entry_ctx, actor_id, &actor_type).await;
        if !Self::actor_behavior_matches(&scan.req.behavior_kind, &behavior_kind) {
            return None;
        }
        Some((actor_type, behavior_kind))
    }

    /// Whether the actor runs on `requested_node`, comparing against this node's id when the
    /// actor id names no node.
    async fn is_on_requested_node(&self, actor_id: &ActorId, requested_node: &str) -> bool {
        // Get local node ID from metrics
        let local_node_id = self
            .service_locator
            .get_node_config()
            .await
            .map(|c| c.id)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        actor_on_node(actor_id, requested_node, &local_node_id)
    }

    /// The status label of an actor from its registry state and activation.
    async fn status_of(
        actor_registry: &ActorRegistry,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> String {
        let is_activated = actor_registry.is_actor_activated(ctx, actor_id).await;
        let actor_state = actor_registry.get_actor_state(ctx, actor_id).await;
        Self::actor_state_label(actor_state, is_activated)
    }

    /// The registered behavior kind, or the kind implied by the actor type when none was
    /// registered.
    async fn behavior_kind_of(
        actor_registry: &ActorRegistry,
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_type: &str,
    ) -> String {
        actor_registry
            .get_behavior_kind(ctx, actor_id)
            .await
            .unwrap_or_else(|| {
                let behavior_type = match actor_type {
                    "gen_server" => plexspaces_actor::BehaviorType::GenServer,
                    "gen_event" => plexspaces_actor::BehaviorType::GenEvent,
                    "gen_state_machine" => plexspaces_actor::BehaviorType::GenStateMachine,
                    "workflow" => plexspaces_actor::BehaviorType::Workflow,
                    other => plexspaces_actor::BehaviorType::Custom(other.to_string()),
                };
                ActorRegistry::behavior_kind_key(&behavior_type)
            })
    }

    /// The page rows of the candidates, with journal, metrics and creation time looked up.
    async fn actor_infos(
        &self,
        actor_registry: &ActorRegistry,
        page_candidates: &[ActorCandidate],
        system_scope: bool,
    ) -> Vec<ActorInfo> {
        let mut actors = Vec::with_capacity(page_candidates.len());
        // Read once for the whole page, not once per actor.
        let metric_sources = self.metric_sources().await;
        for c in page_candidates {
            let actor_id_str = c.actor_id.to_string();

            // The row's own namespace (the candidate's), not the one parsed out of its id.
            let metrics = metric_sources.actor_metrics(
                (&c.tenant_id, &c.namespace),
                &c.actor_id,
                system_scope,
            );

            // Get created_at from the ActorRef (set at spawn time).
            // ActorRef::local() records SystemTime::now() at construction — always present for live actors.
            // tenant-source: the candidate's own tenant and namespace, a read-only lookup of a row
            // the listing already admitted for the caller; the caller's grant is not needed again.
            let scope = RequestContext::new_without_auth(c.tenant_id.clone(), c.namespace.clone());
            let created_at = actor_registry
                .lookup_actor(&scope, &c.actor_id)
                .await
                .and_then(|sender| sender.created_at());

            actors.push(ActorInfo {
                actor_id: actor_id_str,
                actor_type: c.actor_type.clone(),
                actor_group: c.actor_group.clone(),
                namespace: c.namespace.clone(),
                tenant_id: c.tenant_id.clone(),
                node_id: c.node_id.clone(),
                status: c.status.clone(),
                metrics,
                // The durability facet does not expose its journal size or last checkpoint, so
                // both stay unset for every actor.
                journal_size_bytes: 0,
                last_checkpoint: None,
                created_at,
                behavior_kind: c.behavior_kind.clone(),
            });
        }
        actors
    }

    /// What the per-actor metrics of a page read from this node, read once per page: the node's
    /// id, its Prometheus exposition and its live actors.
    async fn metric_sources(&self) -> ActorMetricSources {
        let node_id = self
            .service_locator
            .get_node_config()
            .await
            .map(|config| config.id)
            .filter(|id| !id.is_empty());
        let exposition = Some(self.prometheus_exposition().await);
        let live_actors = match self.service_locator.actor_registry().await {
            Some(registry) => registry.live_actor_entries().await,
            None => Vec::new(),
        };
        ActorMetricSources {
            node_id,
            exposition,
            live_actors,
        }
    }

    fn actor_state_label(state: Option<ProtoActorState>, activated: bool) -> String {
        match state {
            Some(ProtoActorState::ActorStateCreating) => "creating",
            Some(ProtoActorState::ActorStateActive) => "active",
            Some(ProtoActorState::ActorStateInactive) => "inactive",
            Some(ProtoActorState::ActorStateActivating) => "activating",
            Some(ProtoActorState::ActorStateDeactivating) => "deactivating",
            Some(ProtoActorState::ActorStateStopping) => "stopping",
            Some(ProtoActorState::ActorStateMigrating) => "migrating",
            Some(ProtoActorState::ActorStateFailed) => "failed",
            Some(ProtoActorState::ActorStateTerminated) => "terminated",
            Some(ProtoActorState::ActorStateUnspecified) | None => {
                if activated {
                    "active"
                } else {
                    "terminated"
                }
            }
        }
        .to_string()
    }

    fn actor_status_matches(filter: &str, current_status: &str) -> bool {
        match filter {
            "" => true,
            "running" => matches!(
                current_status,
                "active" | "activating" | "inactive" | "deactivating"
            ),
            "terminated" => matches!(current_status, "terminated" | "failed" | "stopping"),
            other => current_status == other,
        }
    }

    fn normalize_behavior_filter(value: &str) -> String {
        value.trim().to_ascii_lowercase().replace('-', "_")
    }

    fn is_builtin_behavior_kind(value: &str) -> bool {
        matches!(
            value,
            "gen_server" | "gen_event" | "gen_state_machine" | "workflow"
        )
    }

    fn actor_behavior_matches(filter: &str, behavior_kind: &str) -> bool {
        let filter = Self::normalize_behavior_filter(filter);
        if filter.is_empty() {
            return true;
        }
        match filter.as_str() {
            "builtin" => Self::is_builtin_behavior_kind(behavior_kind),
            "custom" => !behavior_kind.is_empty() && !Self::is_builtin_behavior_kind(behavior_kind),
            other => behavior_kind == other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources_with_live(tenant: &str, id: &ActorId) -> ActorMetricSources {
        ActorMetricSources {
            node_id: Some("n1".to_string()),
            exposition: Some(String::new()),
            live_actors: vec![(tenant.to_string(), id.namespace().to_string(), id.clone())],
        }
    }

    #[test]
    fn an_actor_is_live_only_when_its_own_tenant_has_a_live_entry_for_it() {
        // The same actor id exists in two tenants; only t2's is live.
        let id = ActorId::from_canonical("actor//worker::ns-a@n1").expect("canonical actor id");
        let sources = sources_with_live("t2", &id);

        let own = sources.actor_metrics(("t2", "ns-a"), &id, false).unwrap();
        let other = sources.actor_metrics(("t1", "ns-a"), &id, false).unwrap();

        assert_eq!((own.active, other.active), (1, 0));
    }

    #[test]
    fn a_node_without_an_id_or_a_recorder_leaves_the_row_without_metrics() {
        let id = ActorId::from_canonical("actor//worker::ns-a@n1").expect("canonical actor id");
        let mut sources = sources_with_live("t1", &id);
        sources.exposition = None;
        assert!(sources.actor_metrics(("t1", "ns-a"), &id, false).is_none());

        let mut sources = sources_with_live("t1", &id);
        sources.node_id = None;
        assert!(sources.actor_metrics(("t1", "ns-a"), &id, false).is_none());
    }
}
