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

//! The node's liveness: one heartbeat tick publishes liveness and capacity to the
//! `NodeRegistry`, and the stale-registration scan advances the health lifecycle of nodes whose
//! heartbeats stopped.
//!
//! The periodic loops that call these live in [`super::background`]; keeping the tick and the
//! scan separate lets tests drive one deterministically. The scan reads every stale node
//! registration, so it runs on its own task and can never delay the node's own heartbeat.
//!
//! ## Node death
//!
//! A registration is stale after [`STALE_THRESHOLD_HEARTBEATS`] heartbeat intervals of silence.
//! From then on each scan interval records one missed heartbeat against it, and the registry
//! marks it DEAD (and cascades to the objects it hosted) once `max_heartbeat_failures` have
//! been recorded. Every node scans, so exactly one of them must record each failure or death
//! would arrive N times too fast: the live node that follows the stale one in the sorted ring
//! of live node ids is elected, see [`elected_recorder`].
//!
//! ## Who is electable
//!
//! The ring is built from the object registry's node entries (every cluster sharing the
//! registry), paged with a keyset cursor ([`MAX_PAGE_SIZE`] at a time). A node is electable when
//! it is HEALTHY, sent a heartbeat younger than [`ELECTABLE_FRESHNESS_HEARTBEATS`] intervals
//! (so a dead node leaves the ring in about 1.5 intervals, not 3), runs a scan (thin nodes, see
//! [`is_thin_node_id`], do not) and is not in this scan's stale set. The
//! ring is built only when a stale peer exists; freshness is judged on this node's clock, so
//! skew shifts the bound by the skew.
//!
//! Decision: the scanning node always counts itself in the ring, whatever its own heartbeat age,
//! so the rings of two nodes can differ for up to 1.5 intervals and a stale node can be elected
//! twice. Rejected: applying the freshness rule to self too (a lone survivor, or a node whose
//! own row is absent, would never record and never declare its peers dead).
//!
//! The duplicate is harmless: the registry counts a failure at most once per (observed
//! heartbeat, interval slot), see [`stale_observation`] and
//! `ObjectRegistry::record_stale_heartbeat_failure`; later recorders get `AlreadyRecorded`.
//! Rejected: a compare-and-set on the failure count (it does not stop a recorder that reads
//! after the first write). A ring gap delays a death but never skips it, because slots only grow;
//! skew across a slot boundary can still record twice in one interval.
//!
//! ## Time
//!
//! One injected `Clock` (`ServiceLocator::clock()`) serves the node registry, the object registry
//! and the electability check. Rejected: each registry reading the system clock (the election
//! was untestable without an hour-long interval). Tests share one `ManualClock`.

use super::definition::Node;
use super::error::NodeError;
use plexspaces_actor::object_registrations::is_system_node_row;
use plexspaces_actor::{
    DiscoverCursor, DiscoverOptions, HeartbeatFailureOutcome, ObjectRegistration, ObjectRegistry,
    RequestContext, RequestContextExt, ServiceLocator as _, StaleObservation,
};
use plexspaces_common::is_thin_node_id;
use plexspaces_common::{Clock, MAX_PAGE_SIZE};
use plexspaces_proto::node::v1::NodeCapacity;
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectType};
use plexspaces_services::ServiceLocatorImpl;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

type RegistryError = Box<dyn std::error::Error + Send + Sync>;

/// Counter of idempotent failure records by `outcome` (`recorded` or `already_recorded`, a
/// fixed set): a rising `already_recorded` share means the election rings disagree.
const STALE_FAILURES_METRIC: &str = "plexspaces_node_stale_heartbeat_failures_total";

/// Heartbeat intervals without a heartbeat before a node registration is stale.
pub(super) const STALE_THRESHOLD_HEARTBEATS: u64 = 3;

/// A node whose last heartbeat is older than this many heartbeat intervals cannot be elected.
/// It is below [`STALE_THRESHOLD_HEARTBEATS`] so that a node found silent is replaced as a
/// recorder before it is itself recorded against, and above 1 so that a live node, which
/// heartbeats once per interval, is never dropped by scheduling jitter.
const ELECTABLE_FRESHNESS_HEARTBEATS: f64 = 1.5;

/// Whether the stale node registration `reg` belongs to a node other than `local_node_id`
/// (a node never records a missed heartbeat against itself).
fn is_peer(reg: &plexspaces_actor::ObjectRegistration, local_node_id: &str) -> bool {
    reg.node_id != local_node_id
}

/// The live node that records the missed heartbeat of `stale_node_id`: the first live node id
/// after it in sorted order, wrapping to the smallest. `live_node_ids` is sorted and unique.
///
/// Every node computes this from the same registry state, so they agree without talking to each
/// other. When membership changes between two scans the election simply runs again.
fn elected_recorder<'a>(live_node_ids: &'a [String], stale_node_id: &str) -> Option<&'a str> {
    live_node_ids
        .iter()
        .find(|id| id.as_str() > stale_node_id)
        .or_else(|| live_node_ids.first())
        .map(String::as_str)
}

/// Milliseconds since the last heartbeat of `entry`; `None` when it never sent one. A heartbeat
/// ahead of this clock (skew) counts as age zero.
fn heartbeat_age_ms(entry: &ObjectRegistration, now_ms: i64) -> Option<i64> {
    entry.last_heartbeat.as_ref().map(|heartbeat| {
        let heartbeat_ms = heartbeat
            .seconds
            .saturating_mul(1000)
            .saturating_add(i64::from(heartbeat.nanos) / 1_000_000);
        now_ms.saturating_sub(heartbeat_ms).max(0)
    })
}

/// Whether the node entry `entry` can be elected at `now_ms`: a row of the node table (the
/// system tenant), HEALTHY, heartbeat fresher than [`ELECTABLE_FRESHNESS_HEARTBEATS`] intervals
/// (a missing heartbeat is not fresh), and a node that runs a scan.
fn is_electable(entry: &ObjectRegistration, now_ms: i64, interval_ms: u64) -> bool {
    let max_age_ms = (interval_ms as f64 * ELECTABLE_FRESHNESS_HEARTBEATS) as i64;
    let fresh = heartbeat_age_ms(entry, now_ms).is_some_and(|age| age < max_age_ms);
    is_system_node_row(entry)
        && entry.health_status == HealthStatus::HealthStatusHealthy as i32
        && fresh
        && !is_thin_node_id(&entry.node_id)
}

/// Sorted, unique ids of the electable nodes among `entries` (see [`is_electable`]) that are not
/// in `stale_ids`, plus `local_id` unless it is stale itself. The same node id registered in
/// several namespaces counts once.
fn live_ids_from_entries(
    entries: &[ObjectRegistration],
    stale_ids: &HashSet<&str>,
    local_id: &str,
    now_ms: i64,
    interval_ms: u64,
) -> Vec<String> {
    let mut live: Vec<String> = entries
        .iter()
        .filter(|entry| is_electable(entry, now_ms, interval_ms))
        .map(|entry| entry.node_id.clone())
        .chain(std::iter::once(local_id.to_string()))
        .filter(|id| !stale_ids.contains(id.as_str()))
        .collect();
    live.sort();
    live.dedup();
    live
}

/// Sorted ids of the live nodes of every cluster sharing `object_registry`, read in pages of
/// `page_size` with a keyset cursor in the system scope. Registrations that change health
/// while the sweep runs cannot make it skip or repeat the entries that follow.
async fn live_node_ids(
    object_registry: &Arc<dyn ObjectRegistry>,
    stale_ids: &HashSet<&str>,
    local_id: &str,
    now_ms: i64,
    interval_ms: u64,
    page_size: usize,
) -> Result<Vec<String>, RegistryError> {
    // system-scope: the live-node scan reads node registrations of every tenant for the
    // membership sweep and serves no request.
    let system = RequestContext::system_admin();
    let mut live = BTreeSet::new();
    let mut cursor = DiscoverCursor::First;
    loop {
        let page = object_registry
            .discover(
                &system,
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeNode),
                    health_statuses: vec![HealthStatus::HealthStatusHealthy],
                    cursor: Some(cursor),
                    limit: page_size,
                    ..Default::default()
                },
            )
            .await?;
        live.extend(live_ids_from_entries(
            &page,
            stale_ids,
            local_id,
            now_ms,
            interval_ms,
        ));
        match page.last() {
            Some(last) if page.len() >= page_size => cursor = DiscoverCursor::after(last),
            _ => return Ok(live.into_iter().collect()),
        }
    }
}

impl Node {
    /// Removes the thin-node rows this node or a dead node left behind (see
    /// [`sweep_orphaned_thin_nodes`]); a failure is logged and the node still starts, because the
    /// rows only show a stale connected client until the next restart.
    pub(super) async fn sweep_orphaned_thin_nodes(&self) {
        let Some(object_registry) = self.service_locator.get_object_registry().await else {
            return;
        };
        let interval_ms = super::config::heartbeat_interval_ms(&self.config);
        match sweep_orphaned_thin_nodes(
            self.id.as_str(),
            &object_registry,
            self.service_locator.clock().as_ref(),
            interval_ms,
            MAX_PAGE_SIZE,
            // Cancelled with the rest of the startup when a shutdown begins (`Node::start`).
            || tokio::time::sleep(std::time::Duration::from_millis(interval_ms)),
        )
        .await
        {
            Ok(removed) if removed > 0 => {
                tracing::info!(node_id = %self.id.as_str(), removed, "Removed orphaned thin-node rows");
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                node_id = %self.id.as_str(),
                error = %error,
                "Could not sweep orphaned thin-node rows"
            ),
        }
    }

    /// Send heartbeat with node capacity through NodeRegistry.
    pub(super) async fn send_heartbeat_with_capacity(&self) -> Result<(), NodeError> {
        // Use same context as registration (internal context, cluster_name as namespace if defined)
        let cluster_name = self.cluster_name().await;
        let ctx = self.system_context(cluster_name.as_deref()).await;

        // Send heartbeat immediately with no capacity so the timestamp advances without
        // waiting for sysinfo (which can take hundreds of ms on macOS).
        if let Some(node_registry) = self.service_locator.get_node_registry().await {
            if let Err(e) = node_registry
                .send_heartbeat(&ctx, self.id.as_str(), None)
                .await
            {
                return Err(NodeError::NetworkError(format!(
                    "NodeRegistry heartbeat failed: {}",
                    e
                )));
            }
        } else {
            return Err(NodeError::ConfigError(
                "NodeRegistry not found in ServiceLocator".to_string(),
            ));
        }

        // Compute capacity in the background (spawn_blocking for sysinfo) and update
        // metrics separately so the heartbeat timestamp is already visible.
        let node_capacity = self.calculate_node_capacity().await;
        self.send_capacity_heartbeat(&ctx, node_capacity).await;

        Ok(())
    }

    /// Update capacity metrics with a second heartbeat call that carries the capacity.
    async fn send_capacity_heartbeat(&self, ctx: &RequestContext, capacity: NodeCapacity) {
        if let Some(node_registry) = self.service_locator.get_node_registry().await {
            if let Err(e) = node_registry
                .send_heartbeat(ctx, self.id.as_str(), Some(capacity))
                .await
            {
                tracing::debug!(
                    node_id = %self.id.as_str(),
                    error = %e,
                    "NodeRegistry capacity update failed (non-critical)"
                );
            }
        }
    }
}

/// One stale-registration scan, run by the node `local_node_id`: reads the stale node
/// registrations (system scope, so cross-tenant) and records one missed heartbeat for each
/// stale peer this node is elected to record for.
///
/// The staleness threshold is [`STALE_THRESHOLD_HEARTBEATS`] times `heartbeat_interval_ms`. The
/// election ring spans every cluster of the registry (see the module docs), so each stale node
/// is recorded by exactly one node however many clusters share the registry.
pub(super) async fn scan_stale_node_registrations(
    local_node_id: &str,
    service_locator: &ServiceLocatorImpl,
    heartbeat_interval_ms: u64,
) {
    let Some(object_registry) = service_locator.get_object_registry().await else {
        return;
    };
    scan_with_registry(
        local_node_id,
        &object_registry,
        service_locator.clock().now_ms(),
        heartbeat_interval_ms,
        MAX_PAGE_SIZE,
    )
    .await;
}

/// [`scan_stale_node_registrations`] on a given registry, time and page size.
async fn scan_with_registry(
    local_node_id: &str,
    object_registry: &Arc<dyn ObjectRegistry>,
    now_ms: i64,
    heartbeat_interval_ms: u64,
    live_nodes_page_size: usize,
) {
    // system-scope: the stale-heartbeat scan reads node registrations of every tenant and
    // serves no request.
    let admin_ctx = RequestContext::system_admin();
    let threshold_secs = ((heartbeat_interval_ms * STALE_THRESHOLD_HEARTBEATS) / 1000) as i64;

    // The registry filters on the type before applying the limit: stale entries of other types
    // cannot crowd nodes out. The tenant and thin-node filters below run after the limit, so a
    // NODE row of a tenant or a thin node can use up part of one scan; the next scan sees the rest.
    let stale = match object_registry
        .find_stale_heartbeats(
            &admin_ctx,
            threshold_secs,
            Some(ObjectType::ObjectTypeNode),
            MAX_PAGE_SIZE,
        )
        .await
    {
        // A thin node's liveness is its socket (the WsRegistry), its row's heartbeat is never
        // refreshed, so its age says nothing and it is not scanned.
        Ok(v) => v
            .into_iter()
            .filter(|reg| is_system_node_row(reg) && !is_thin_node_id(&reg.node_id))
            .collect::<Vec<_>>(),
        Err(e) => {
            tracing::warn!(
                node_id = %local_node_id,
                error = %e,
                "Failed to scan stale object heartbeats"
            );
            return;
        }
    };
    if !stale.iter().any(|reg| is_peer(reg, local_node_id)) {
        return;
    }

    let stale_node_ids: HashSet<&str> = stale.iter().map(|reg| reg.node_id.as_str()).collect();
    let live = match live_node_ids(
        object_registry,
        &stale_node_ids,
        local_node_id,
        now_ms,
        heartbeat_interval_ms,
        live_nodes_page_size,
    )
    .await
    {
        Ok(live) => live,
        Err(e) => {
            // Without the live nodes nobody can tell who is elected; recording anyway could
            // make every node record.
            tracing::warn!(
                node_id = %local_node_id,
                error = %e,
                "Could not list nodes to elect the recorder of stale heartbeats; skipping the scan"
            );
            return;
        }
    };

    for reg in stale.iter().filter(|reg| is_peer(reg, local_node_id)) {
        if elected_recorder(&live, &reg.node_id) == Some(local_node_id) {
            let observed = stale_observation(reg, now_ms, heartbeat_interval_ms);
            record_stale_heartbeat(local_node_id, object_registry, reg, observed).await;
        }
    }
}

/// Removes the thin-node rows `local_node_id` cannot be serving: those it owned before a restart,
/// those without an owner and those whose owner is gone. Run once before the node serves; a row of
/// a live peer, or written after the sweep started, stays.
///
/// Decision: a peer owner is gone only when stale on two looks, one `between_looks` apart, with
/// an unchanged heartbeat (a skewed clock still advances it). Rejected: one look.
/// docs/security.md, "Thin node registration".
pub(super) async fn sweep_orphaned_thin_nodes<W, Fut>(
    local_node_id: &str,
    object_registry: &Arc<dyn ObjectRegistry>,
    clock: &dyn Clock,
    heartbeat_interval_ms: u64,
    page_size: usize,
    between_looks: W,
) -> Result<usize, RegistryError>
where
    W: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let sweep_started_ms = clock.now_ms();
    let mut removed = 0;
    let mut live_owners = HashSet::new();
    let mut suspects = BTreeMap::new();
    let mut cursor = Some(DiscoverCursor::First);
    while let Some(at) = cursor {
        let (rows, next) = thin_rows_page(object_registry, at, page_size).await?;
        for row in rows
            .iter()
            .filter(|row| !written_after(row, sweep_started_ms))
        {
            let owner = row.owner_node_id.as_str();
            if owner.is_empty() || owner == local_node_id {
                remove_thin_row(object_registry, row).await?;
                removed += 1;
            } else if !live_owners.contains(owner) && !suspects.contains_key(owner) {
                match look_at_owner(
                    object_registry,
                    owner,
                    clock.now_ms(),
                    heartbeat_interval_ms,
                )
                .await?
                {
                    OwnerLook::Live => {
                        live_owners.insert(owner.to_string());
                    }
                    OwnerLook::Stale { heartbeat } => {
                        suspects.insert(owner.to_string(), heartbeat);
                    }
                }
            }
        }
        cursor = next;
    }
    if suspects.is_empty() {
        return Ok(removed);
    }

    between_looks().await;
    let mut gone = BTreeSet::new();
    for (owner, first_heartbeat) in suspects {
        let look = look_at_owner(
            object_registry,
            &owner,
            clock.now_ms(),
            heartbeat_interval_ms,
        )
        .await?;
        if look
            == (OwnerLook::Stale {
                heartbeat: first_heartbeat,
            })
        {
            gone.insert(owner);
        }
    }
    let mut cursor = Some(DiscoverCursor::First);
    while let Some(at) = cursor {
        let (rows, next) = thin_rows_page(object_registry, at, page_size).await?;
        for row in rows
            .iter()
            .filter(|row| !written_after(row, sweep_started_ms))
        {
            if gone.contains(row.owner_node_id.as_str()) {
                remove_thin_row(object_registry, row).await?;
                removed += 1;
            }
        }
        cursor = next;
    }
    Ok(removed)
}

/// The thin-node rows of one page of node rows from `cursor`, and the cursor of the next page
/// (none after the last).
async fn thin_rows_page(
    object_registry: &Arc<dyn ObjectRegistry>,
    cursor: DiscoverCursor,
    page_size: usize,
) -> Result<(Vec<ObjectRegistration>, Option<DiscoverCursor>), RegistryError> {
    // system-scope: the sweep reads thin-node rows of every tenant and serves no request.
    let page = object_registry
        .discover(
            &RequestContext::system_admin(),
            DiscoverOptions {
                object_type: Some(ObjectType::ObjectTypeNode),
                cursor: Some(cursor),
                limit: page_size,
                ..Default::default()
            },
        )
        .await?;
    let next = match page.last() {
        Some(last) if page.len() >= page_size => Some(DiscoverCursor::after(last)),
        _ => None,
    };
    let thin = page
        .into_iter()
        .filter(|row| is_thin_node_id(&row.object_id))
        .collect();
    Ok((thin, next))
}

/// Whether `row` was created or updated after `instant_ms`.
fn written_after(row: &ObjectRegistration, instant_ms: i64) -> bool {
    let millis = |stamp: &prost_types::Timestamp| {
        stamp
            .seconds
            .saturating_mul(1000)
            .saturating_add(i64::from(stamp.nanos) / 1_000_000)
    };
    [row.created_at.as_ref(), row.updated_at.as_ref()]
        .into_iter()
        .flatten()
        .any(|stamp| millis(stamp) > instant_ms)
}

/// Longest heartbeat age, in ms, below which the sweep never calls an owner gone.
const SWEEP_MIN_STALE_MS: i64 = 30_000;

/// What one look at the node row of a thin-node owner found.
#[derive(Clone, Debug, PartialEq)]
enum OwnerLook {
    /// The owner has a row that is not DEAD and whose heartbeat is no older than
    /// max([`STALE_THRESHOLD_HEARTBEATS`] intervals, [`SWEEP_MIN_STALE_MS`]).
    Live,
    /// No such row; `heartbeat` is the newest heartbeat the owner's rows carry, if any.
    Stale {
        heartbeat: Option<prost_types::Timestamp>,
    },
}

/// Looks at the full node `owner`, which serves the sockets of its thin rows if it is
/// [`OwnerLook::Live`]. An empty owner serves nothing. Every call reads the registry.
async fn look_at_owner(
    object_registry: &Arc<dyn ObjectRegistry>,
    owner: &str,
    now_ms: i64,
    heartbeat_interval_ms: u64,
) -> Result<OwnerLook, RegistryError> {
    if owner.is_empty() {
        return Ok(OwnerLook::Stale { heartbeat: None });
    }
    // system-scope: the owner's node row lives in its cluster's namespace, whichever tenant's
    // session the row being swept belongs to.
    let rows = object_registry
        .discover(
            &RequestContext::system_admin(),
            DiscoverOptions {
                object_type: Some(ObjectType::ObjectTypeNode),
                node_id: Some(owner.to_string()),
                limit: plexspaces_common::MAX_PAGE_SIZE,
                ..Default::default()
            },
        )
        .await?;
    let stale_after_ms =
        ((heartbeat_interval_ms * STALE_THRESHOLD_HEARTBEATS) as i64).max(SWEEP_MIN_STALE_MS);
    let owner_rows: Vec<_> = rows
        .iter()
        .filter(|row| is_system_node_row(row) && !is_thin_node_id(&row.node_id))
        .collect();
    let live = owner_rows.iter().any(|row| {
        row.health_status != HealthStatus::HealthStatusDead as i32
            && heartbeat_age_ms(row, now_ms).is_some_and(|age| age <= stale_after_ms)
    });
    if live {
        return Ok(OwnerLook::Live);
    }
    let heartbeat = owner_rows
        .iter()
        .filter_map(|row| row.last_heartbeat.clone())
        .max_by_key(|stamp| (stamp.seconds, stamp.nanos));
    Ok(OwnerLook::Stale { heartbeat })
}

/// Removes the thin-node `row` under its own scope, then marks the objects of the node dead.
///
/// Decision: unregister first, so a failure between the two steps never leaves dead objects
/// behind a row that still shows the node connected; a row already gone is not an error, so a
/// retry finishes the second step.
async fn remove_thin_row(
    object_registry: &Arc<dyn ObjectRegistry>,
    row: &ObjectRegistration,
) -> Result<(), RegistryError> {
    // tenant-source: the tenant and namespace of the registry row being removed.
    let row_scope = RequestContext::new_without_auth(row.tenant_id.clone(), row.namespace.clone())
        .with_admin(true);
    match object_registry
        .unregister(&row_scope, ObjectType::ObjectTypeNode, &row.object_id)
        .await
    {
        Err(error) if !crate::actor_liveness::is_not_found(error.as_ref()) => return Err(error),
        Ok(()) | Err(_) => {}
    }
    // system-scope: a thin node's objects are node-wide, across tenants and namespaces.
    object_registry
        .mark_objects_dead_by_node(&RequestContext::system_admin(), &row.object_id)
        .await?;
    Ok(())
}

/// What this scan saw of the stale registration `reg`: the heartbeat it read and how many
/// heartbeat intervals of silence had passed (the slot of the idempotent failure record).
/// Whole seconds, like the stored heartbeat; an interval under a second counts as one second.
fn stale_observation(
    reg: &ObjectRegistration,
    now_ms: i64,
    heartbeat_interval_ms: u64,
) -> StaleObservation {
    let last_heartbeat_secs = reg
        .last_heartbeat
        .as_ref()
        .map(|heartbeat| heartbeat.seconds);
    let interval_secs = i64::try_from(heartbeat_interval_ms / 1000)
        .unwrap_or(i64::MAX)
        .max(1);
    StaleObservation {
        last_heartbeat_secs,
        slot: (now_ms / 1000)
            .saturating_sub(last_heartbeat_secs.unwrap_or(0))
            .div_euclid(interval_secs),
    }
}

/// Records one missed heartbeat for the stale registration of another node. Death of that
/// node cascades to the registrations it hosted.
///
/// Idempotent: the registry counts the failure at most once per (observed heartbeat, slot),
/// so a second elected recorder of the same interval (the rings of two nodes can differ, see
/// the module docs) gets `AlreadyRecorded`, which is a benign no-op here. Decision: the
/// guard lives in the registry write, not in the election, because only the write can be atomic
/// with the count; rejected: a count compare-and-set, which does not stop a recorder that
/// reads after the first one wrote.
///
/// The failure is counted on the row the scan read: a registration is keyed by its own tenant
/// and namespace, and a clustered node lives in its cluster's namespace, so the system scope
/// (empty namespace) would match no row there. The same node id registered in several
/// namespaces is stale per row and recorded once per row.
async fn record_stale_heartbeat(
    local_node_id: &str,
    object_registry: &Arc<dyn ObjectRegistry>,
    reg: &ObjectRegistration,
    observed: StaleObservation,
) {
    // tenant-source: the tenant and namespace of the stale registry row being recorded.
    let row_scope = RequestContext::new_without_auth(reg.tenant_id.clone(), reg.namespace.clone());
    match object_registry
        .record_stale_heartbeat_failure(
            &row_scope,
            ObjectType::ObjectTypeNode,
            &reg.object_id,
            observed,
        )
        .await
    {
        Ok(HeartbeatFailureOutcome::Recorded(new_status)) => {
            metrics::counter!(STALE_FAILURES_METRIC, "outcome" => "recorded").increment(1);
            tracing::debug!(
                node_id = %local_node_id,
                object_id = %reg.object_id,
                object_type = %reg.object_type,
                grpc_address = %reg.grpc_address,
                tenant_id = %reg.tenant_id,
                new_status = ?new_status,
                "Stale object heartbeat: recorded failure"
            );
        }
        Ok(HeartbeatFailureOutcome::AlreadyRecorded(status)) => {
            metrics::counter!(STALE_FAILURES_METRIC, "outcome" => "already_recorded").increment(1);
            tracing::debug!(
                node_id = %local_node_id,
                object_id = %reg.object_id,
                status = ?status,
                "Stale object heartbeat: failure already recorded (benign)"
            );
        }
        Err(e) => {
            // NotFound is benign — object removed between scan and failure record.
            if crate::actor_liveness::is_not_found(e.as_ref()) {
                tracing::debug!(
                    object_id = %reg.object_id,
                    "Stale object scan: object removed before failure recorded (benign)"
                );
            } else {
                tracing::warn!(
                    node_id = %local_node_id,
                    object_id = %reg.object_id,
                    error = %e,
                    "Stale object scan: record_stale_heartbeat_failure failed"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::ManualClock;
    use plexspaces_test_utils::faulty_object_registry::FaultyObjectRegistry;

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn recorder_is_the_next_live_node_on_the_ring() {
        let live = ids(&["a", "c", "e"]);
        assert_eq!(elected_recorder(&live, "b"), Some("c"));
        assert_eq!(elected_recorder(&live, "d"), Some("e"));
        // Past the last id the ring wraps to the first.
        assert_eq!(elected_recorder(&live, "f"), Some("a"));
        // A stale id that sorts before everyone is followed by the smallest live id.
        assert_eq!(elected_recorder(&live, "0"), Some("a"));
        assert_eq!(elected_recorder(&[], "b"), None);
    }

    #[test]
    fn exactly_one_node_is_elected_for_each_stale_peer() {
        let live = ids(&["n1", "n2", "n3", "n4"]);
        for stale in ["m", "n0", "n1x", "n4", "z"] {
            let recorders = live
                .iter()
                .filter(|local| elected_recorder(&live, stale) == Some(local.as_str()))
                .count();
            assert_eq!(recorders, 1, "stale node {stale}");
        }
    }

    /// Interval whose stale threshold is 30 s and electable freshness 15 s.
    const INTERVAL_MS: u64 = 10_000;
    const FRESHNESS_SECS: i64 = 15;
    const STALE_SECS: i64 = 30;

    /// Heartbeat age of a stale registration: just past the stale threshold (the registry's
    /// test is strictly "older than").
    const STALE_AGE_SECS: i64 = STALE_SECS + 1;
    /// Past the freshness bound but not yet stale: a node that just went silent.
    const SILENT_SECS: i64 = 20;
    /// A live node's heartbeat age.
    const RECENT_SECS: i64 = 1;

    /// One clock for a test: the object registry stamps and judges heartbeats with it, the
    /// test's fixtures are aged against it and its scans read their time from it, so nothing
    /// is stale or fresh unless the test says so.
    fn test_clock() -> Arc<ManualClock> {
        Arc::new(ManualClock::new())
    }

    fn node_entry(
        id: &str,
        health: HealthStatus,
        age_secs: Option<i64>,
        grpc_address: &str,
        now_ms: i64,
    ) -> ObjectRegistration {
        ObjectRegistration {
            object_type: ObjectType::ObjectTypeNode as i32,
            object_id: id.to_string(),
            node_id: id.to_string(),
            grpc_address: grpc_address.to_string(),
            health_status: health as i32,
            max_heartbeat_failures: 3,
            last_heartbeat: age_secs.map(|age| prost_types::Timestamp {
                seconds: now_ms / 1000 - age,
                nanos: 0,
            }),
            ..Default::default()
        }
    }

    fn live_entry(id: &str, age_secs: i64, now_ms: i64) -> ObjectRegistration {
        node_entry(
            id,
            HealthStatus::HealthStatusHealthy,
            Some(age_secs),
            "http://n:9000",
            now_ms,
        )
    }

    #[test]
    fn only_healthy_fresh_full_nodes_are_electable_deduplicated_and_sorted() {
        let now = 1_000_000_000_000;
        let healthy = || HealthStatus::HealthStatusHealthy;
        let entries = vec![
            live_entry("young", FRESHNESS_SECS - 1, now),
            live_entry("b", RECENT_SECS, now),
            // The same node registered in another namespace.
            live_entry("b", RECENT_SECS, now),
            node_entry(
                "dead",
                HealthStatus::HealthStatusDead,
                Some(RECENT_SECS),
                "http://n:9000",
                now,
            ),
            node_entry(
                "degraded",
                HealthStatus::HealthStatusDegraded,
                Some(RECENT_SECS),
                "http://n:9000",
                now,
            ),
            live_entry("in-stale-set", RECENT_SECS, now),
            node_entry(
                "thin:t:c1",
                healthy(),
                Some(RECENT_SECS),
                "http://n:9000",
                now,
            ),
            // Exactly at the bound is not younger than it.
            live_entry("at-bound", FRESHNESS_SECS, now),
            live_entry("silent", SILENT_SECS, now),
            node_entry("no-heartbeat", healthy(), None, "http://n:9000", now),
        ];
        let stale: HashSet<&str> = HashSet::from(["in-stale-set"]);

        assert_eq!(
            live_ids_from_entries(&entries, &stale, "a", now, INTERVAL_MS),
            ids(&["a", "b", "young"])
        );

        // The order of the entries does not matter.
        let reversed: Vec<ObjectRegistration> = entries.iter().rev().cloned().collect();
        assert_eq!(
            live_ids_from_entries(&reversed, &stale, "a", now, INTERVAL_MS),
            ids(&["a", "b", "young"])
        );
    }

    #[test]
    fn a_stale_local_node_is_not_in_the_ring_and_a_zero_interval_keeps_only_the_local_node() {
        let now = 1_000_000_000_000;
        let entries = vec![
            live_entry("b", RECENT_SECS, now),
            live_entry("local", RECENT_SECS, now),
        ];

        let stale: HashSet<&str> = HashSet::from(["local"]);
        assert_eq!(
            live_ids_from_entries(&entries, &stale, "local", now, INTERVAL_MS),
            ids(&["b"])
        );

        assert_eq!(
            live_ids_from_entries(&entries, &HashSet::new(), "local", now, 0),
            ids(&["local"])
        );
    }

    #[test]
    fn the_slot_counts_whole_intervals_of_silence_since_the_observed_heartbeat() {
        let now = 1_000_000_000_000;
        let at =
            |age_secs: i64| stale_observation(&live_entry("p", age_secs, now), now, INTERVAL_MS);

        assert_eq!(
            at(STALE_AGE_SECS),
            StaleObservation {
                last_heartbeat_secs: Some(now / 1000 - STALE_AGE_SECS),
                slot: 3
            }
        );
        assert_eq!(at(39).slot, 3);
        assert_eq!(at(40).slot, 4);

        // No heartbeat: counted from the epoch; an interval under a second counts as one second.
        let mut never = live_entry("p", 0, now);
        never.last_heartbeat = None;
        assert_eq!(
            stale_observation(&never, now, INTERVAL_MS).last_heartbeat_secs,
            None
        );
        assert_eq!(stale_observation(&live_entry("p", 7, now), now, 0).slot, 7);
    }

    #[test]
    fn a_heartbeat_ahead_of_the_clock_is_fresh() {
        let now = 1_000_000_000_000;
        let entries = vec![live_entry("skewed", -5, now)];

        assert_eq!(
            live_ids_from_entries(&entries, &HashSet::new(), "a", now, INTERVAL_MS),
            ids(&["a", "skewed"])
        );
    }

    /// An in-memory registry that counts the pages read; `fail_discover` makes listings fail.
    async fn counting_registry(
        clock: &Arc<ManualClock>,
        fail_discover: bool,
    ) -> Arc<FaultyObjectRegistry> {
        let inner = plexspaces_actor::in_memory_object_registry_with_clock(clock.clone()).await;
        let registry = FaultyObjectRegistry::over(inner);
        Arc::new(if fail_discover {
            registry.failing_discover()
        } else {
            registry
        })
    }

    /// The scope of a cluster: node registrations live in the system tenant, one namespace per
    /// cluster.
    fn cluster_scope(cluster: &str) -> RequestContext {
        RequestContext::system_admin().with_namespace(cluster.to_string())
    }

    async fn register_in(
        registry: &FaultyObjectRegistry,
        cluster: &str,
        id: &str,
        health: HealthStatus,
        age_secs: i64,
        now: i64,
    ) {
        registry
            .register(
                &cluster_scope(cluster),
                node_entry(id, health, Some(age_secs), "http://n:9000", now),
            )
            .await
            .unwrap();
    }

    async fn register_live(registry: &FaultyObjectRegistry, cluster: &str, id: &str, now: i64) {
        register_in(
            registry,
            cluster,
            id,
            HealthStatus::HealthStatusHealthy,
            RECENT_SECS,
            now,
        )
        .await;
    }

    async fn register_stale(registry: &FaultyObjectRegistry, cluster: &str, id: &str, now: i64) {
        register_in(
            registry,
            cluster,
            id,
            HealthStatus::HealthStatusHealthy,
            STALE_AGE_SECS,
            now,
        )
        .await;
    }

    async fn failures_in(registry: &FaultyObjectRegistry, cluster: &str, id: &str) -> u32 {
        registry
            .lookup_full(&cluster_scope(cluster), ObjectType::ObjectTypeNode, id)
            .await
            .unwrap()
            .expect("registered")
            .heartbeat_failure_count
    }

    /// One scan of `node_id`.
    async fn scan(registry: &Arc<FaultyObjectRegistry>, node_id: &str, now: i64, page_size: usize) {
        let registry: Arc<dyn ObjectRegistry> = registry.clone();
        scan_with_registry(node_id, &registry, now, INTERVAL_MS, page_size).await;
    }

    /// A registry whose repository is also returned, so a row can be written below the registry
    /// (which refuses a tenant's NODE row).
    async fn registry_with_repository(
        clock: &Arc<ManualClock>,
    ) -> (
        Arc<FaultyObjectRegistry>,
        Arc<plexspaces_actor::object_registry::SqliteObjectRegistryRepository>,
    ) {
        let repository = Arc::new(
            plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(
                ":memory:",
                clock.clone(),
            )
            .await
            .unwrap(),
        );
        let inner: Arc<dyn ObjectRegistry> = Arc::new(
            plexspaces_actor::object_registry::ObjectRegistryImpl::new(repository.clone()),
        );
        let registry = Arc::new(FaultyObjectRegistry::over(inner));
        (registry, repository)
    }

    async fn put_tenant_node_row(
        repository: &plexspaces_actor::object_registry::SqliteObjectRegistryRepository,
        id: &str,
        age_secs: i64,
        now: i64,
    ) -> RequestContext {
        use plexspaces_actor::object_registry::ObjectRegistryRepository;

        // tenant-source: the tenant and namespace of the row the test writes.
        let tenant = RequestContext::new_without_auth("tenant-a".to_string(), "east".to_string());
        let mut row = node_entry(
            id,
            HealthStatus::HealthStatusHealthy,
            Some(age_secs),
            "http://n:9000",
            now,
        );
        row.tenant_id = "tenant-a".to_string();
        row.namespace = "east".to_string();
        repository.put(&tenant, &row).await.unwrap();
        tenant
    }

    #[tokio::test]
    async fn a_tenant_scoped_node_row_is_not_on_the_election_ring() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        register_live(&registry, "east", "a3", now).await;
        register_stale(&registry, "east", "a15", now).await;
        // It would be elected for "a15" (the next id on the ring) and, running no scan, would
        // leave the stale node unrecorded.
        put_tenant_node_row(&repository, "a2", RECENT_SECS, now).await;

        scan(&registry, "a1", now, MAX_PAGE_SIZE).await;
        scan(&registry, "a3", now, MAX_PAGE_SIZE).await;

        assert_eq!(failures_in(&registry, "east", "a15").await, 1);
    }

    #[tokio::test]
    async fn a_stale_tenant_scoped_node_row_is_not_recorded_against() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        let tenant = put_tenant_node_row(&repository, "ghost", STALE_AGE_SECS, now).await;

        scan(&registry, "a1", now, MAX_PAGE_SIZE).await;

        let row = registry
            .lookup_full(&tenant, ObjectType::ObjectTypeNode, "ghost")
            .await
            .unwrap()
            .expect("the tenant row");
        assert_eq!(row.heartbeat_failure_count, 0);
        assert_eq!(registry.discovers(), 0, "no node of the table is stale");
    }

    #[tokio::test]
    async fn a_thin_nodes_row_is_not_recorded_against_however_old_its_heartbeat() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        // A thin node's liveness is its open socket: its row keeps the heartbeat of its
        // registration, so the scan must not read the age as silence.
        registry
            .register(
                &cluster_scope("east"),
                node_entry(
                    "thin:t:c1",
                    HealthStatus::HealthStatusHealthy,
                    Some(STALE_AGE_SECS),
                    "ws://thin:t:c1",
                    now,
                ),
            )
            .await
            .unwrap();

        scan(&registry, "a1", now, MAX_PAGE_SIZE).await;

        assert_eq!(failures_in(&registry, "east", "thin:t:c1").await, 0);
        assert_eq!(registry.discovers(), 0, "no full node is stale");
    }

    async fn register_thin(
        registry: &FaultyObjectRegistry,
        id: &str,
        owner_node_id: &str,
        now: i64,
    ) {
        let mut row = node_entry(
            id,
            HealthStatus::HealthStatusHealthy,
            Some(STALE_AGE_SECS),
            &format!("ws://{id}"),
            now,
        );
        row.owner_node_id = owner_node_id.to_string();
        registry
            .register(&cluster_scope("east"), row)
            .await
            .unwrap();
    }

    /// A sweep by `a1` whose wait between the two looks does nothing.
    async fn sweep(
        shared: &Arc<dyn ObjectRegistry>,
        clock: &ManualClock,
        page_size: usize,
    ) -> Result<usize, RegistryError> {
        sweep_orphaned_thin_nodes("a1", shared, clock, INTERVAL_MS, page_size, || async {}).await
    }

    async fn is_registered(registry: &FaultyObjectRegistry, id: &str) -> bool {
        registry
            .lookup_full(&cluster_scope("east"), ObjectType::ObjectTypeNode, id)
            .await
            .unwrap()
            .is_some()
    }

    #[tokio::test]
    async fn the_startup_sweep_removes_thin_rows_of_this_node_and_of_dead_owners_only() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        register_live(&registry, "east", "a2", now).await;
        register_thin(&registry, "thin:t:restarted", "a1", now).await;
        register_thin(&registry, "thin:t:orphaned", "gone", now).await;
        register_thin(&registry, "thin:t:no-owner", "", now).await;
        register_thin(&registry, "thin:t:held-by-a-peer", "a2", now).await;
        put_tenant_node_row(&repository, "a-tenants-node-row", RECENT_SECS, now).await;

        let shared: Arc<dyn ObjectRegistry> = registry.clone();
        let removed = sweep(&shared, &clock, MAX_PAGE_SIZE).await.unwrap();

        assert_eq!(removed, 3);
        for gone in ["thin:t:restarted", "thin:t:orphaned", "thin:t:no-owner"] {
            assert!(!is_registered(&registry, gone).await, "{gone} stayed");
        }
        for kept in ["thin:t:held-by-a-peer", "a1", "a2"] {
            assert!(is_registered(&registry, kept).await, "{kept} was removed");
        }
        let tenant = RequestContext::new_without_auth("tenant-a".to_string(), "east".to_string());
        let tenants_row = registry
            .lookup_full(&tenant, ObjectType::ObjectTypeNode, "a-tenants-node-row")
            .await
            .unwrap();
        assert!(tenants_row.is_some(), "another tenant's row stays");
    }

    #[tokio::test]
    async fn the_startup_sweep_pages_through_every_thin_row() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        for index in 0..5 {
            register_thin(&registry, &format!("thin:t:c{index}"), "gone", now).await;
        }

        let shared: Arc<dyn ObjectRegistry> = registry.clone();
        let removed = sweep(&shared, &clock, 2).await.unwrap();

        assert_eq!(removed, 5);
    }

    #[tokio::test]
    async fn the_sweep_keeps_the_rows_of_an_owner_that_is_silent_but_not_yet_stale() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        // Past the election freshness bound (15 s), under the stale threshold (30 s).
        register_in(
            &registry,
            "east",
            "slow",
            HealthStatus::HealthStatusHealthy,
            SILENT_SECS,
            now,
        )
        .await;
        register_in(
            &registry,
            "east",
            "lost",
            HealthStatus::HealthStatusHealthy,
            STALE_AGE_SECS,
            now,
        )
        .await;
        register_thin(&registry, "thin:t:of-slow", "slow", now).await;
        register_thin(&registry, "thin:t:of-lost", "lost", now).await;

        let shared: Arc<dyn ObjectRegistry> = registry.clone();
        let removed = sweep(&shared, &clock, MAX_PAGE_SIZE).await.unwrap();

        assert_eq!(removed, 1);
        assert!(
            is_registered(&registry, "thin:t:of-slow").await,
            "a peer under the threshold"
        );
        assert!(
            !is_registered(&registry, "thin:t:of-lost").await,
            "a peer past the threshold"
        );
    }

    #[tokio::test]
    async fn a_peer_is_not_gone_on_one_stale_look_but_on_two() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        register_in(
            &registry,
            "east",
            "lost",
            HealthStatus::HealthStatusHealthy,
            STALE_AGE_SECS,
            now,
        )
        .await;
        register_thin(&registry, "thin:t:of-lost", "lost", now).await;
        let shared: Arc<dyn ObjectRegistry> = registry.clone();

        // The wait ends before the second look: the rows are only suspect after the first look.
        let looks = std::sync::atomic::AtomicUsize::new(0);
        let removed_at_wait = sweep_orphaned_thin_nodes(
            "a1",
            &shared,
            &*clock,
            INTERVAL_MS,
            MAX_PAGE_SIZE,
            || async {
                looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(
                    is_registered(&registry, "thin:t:of-lost").await,
                    "nothing is deleted before the second look"
                );
            },
        )
        .await
        .unwrap();

        assert_eq!(looks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(removed_at_wait, 1, "stale on both looks");
        assert!(!is_registered(&registry, "thin:t:of-lost").await);
    }

    #[tokio::test]
    async fn an_owner_that_recovers_between_the_looks_keeps_its_rows() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        register_in(
            &registry,
            "east",
            "lagging",
            HealthStatus::HealthStatusHealthy,
            STALE_AGE_SECS,
            now,
        )
        .await;
        register_thin(&registry, "thin:t:of-lagging", "lagging", now).await;
        let shared: Arc<dyn ObjectRegistry> = registry.clone();

        let removed = sweep_orphaned_thin_nodes(
            "a1",
            &shared,
            &*clock,
            INTERVAL_MS,
            MAX_PAGE_SIZE,
            || async {
                // The owner heartbeats between the looks.
                register_live(&registry, "east", "lagging", now).await;
            },
        )
        .await
        .unwrap();

        assert_eq!(removed, 0);
        assert!(is_registered(&registry, "thin:t:of-lagging").await);
    }

    #[tokio::test]
    async fn the_stale_bound_is_at_least_thirty_seconds_whatever_the_interval() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        // 5 s interval: three intervals are 15 s, under the 30 s floor.
        register_in(
            &registry,
            "east",
            "quiet",
            HealthStatus::HealthStatusHealthy,
            20,
            now,
        )
        .await;
        let shared: Arc<dyn ObjectRegistry> = registry.clone();

        let live = look_at_owner(&shared, "quiet", now, 5_000).await.unwrap();
        let stale = look_at_owner(&shared, "quiet", now + 11_000, 5_000)
            .await
            .unwrap();
        assert_eq!(live, OwnerLook::Live);
        assert!(matches!(stale, OwnerLook::Stale { heartbeat: Some(_) }));
    }

    #[tokio::test]
    async fn an_owner_whose_heartbeat_advances_but_stays_stale_keeps_its_rows() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        register_in(
            &registry,
            "east",
            "skewed",
            HealthStatus::HealthStatusHealthy,
            STALE_AGE_SECS + 5,
            now,
        )
        .await;
        register_thin(&registry, "thin:t:of-skewed", "skewed", now).await;
        let shared: Arc<dyn ObjectRegistry> = registry.clone();

        let removed = sweep_orphaned_thin_nodes(
            "a1",
            &shared,
            &*clock,
            INTERVAL_MS,
            MAX_PAGE_SIZE,
            || async {
                // A live owner whose clock lags: its heartbeat moves but still reads as stale.
                register_in(
                    &registry,
                    "east",
                    "skewed",
                    HealthStatus::HealthStatusHealthy,
                    STALE_AGE_SECS,
                    now,
                )
                .await;
            },
        )
        .await
        .unwrap();

        assert_eq!(removed, 0);
        assert!(is_registered(&registry, "thin:t:of-skewed").await);
    }

    #[tokio::test]
    async fn the_sweep_skips_a_row_written_after_it_started() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        register_thin(&registry, "thin:t:fresh", "a1", now).await;

        let shared: Arc<dyn ObjectRegistry> = registry.clone();
        let started_before_the_row = ManualClock::at(now - 1_000);
        let removed = sweep(&shared, &started_before_the_row, MAX_PAGE_SIZE)
            .await
            .unwrap();

        assert_eq!(removed, 0);
        assert!(is_registered(&registry, "thin:t:fresh").await);
    }

    #[tokio::test]
    async fn a_failure_after_the_row_is_removed_leaves_no_dead_objects_behind_a_live_row() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        register_thin(&registry, "thin:t:orphaned", "gone", now).await;
        registry.set_marking_fails(true);

        let shared: Arc<dyn ObjectRegistry> = registry.clone();
        let failed = sweep(&shared, &clock, MAX_PAGE_SIZE).await;

        assert_eq!(failed.unwrap_err().to_string(), "registry unavailable");
        assert!(registry.marked_dead().is_empty(), "nothing was marked dead");
        assert!(
            !is_registered(&registry, "thin:t:orphaned").await,
            "the row was removed first"
        );

        // The retry finds the row gone and the marking works again: nothing to remove.
        registry.set_marking_fails(false);
        let retried = sweep(&shared, &clock, MAX_PAGE_SIZE).await;
        assert_eq!(retried.unwrap(), 0);
    }

    #[tokio::test]
    async fn removing_a_row_that_is_already_gone_still_marks_its_objects_dead() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, _repository) = registry_with_repository(&clock).await;
        register_thin(&registry, "thin:t:half-done", "gone", now).await;
        let shared: Arc<dyn ObjectRegistry> = registry.clone();
        let row = registry
            .lookup_full(
                &cluster_scope("east"),
                ObjectType::ObjectTypeNode,
                "thin:t:half-done",
            )
            .await
            .unwrap()
            .unwrap();
        registry
            .unregister(
                &cluster_scope("east"),
                ObjectType::ObjectTypeNode,
                "thin:t:half-done",
            )
            .await
            .unwrap();

        remove_thin_row(&shared, &row).await.unwrap();

        assert_eq!(registry.marked_dead(), ["thin:t:half-done"]);
    }

    #[tokio::test]
    async fn the_ring_is_complete_whatever_the_page_size() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = counting_registry(&clock, false).await;
        let mut expected = vec!["me".to_string()];
        for n in 0..7 {
            let (cluster, id) = (if n % 2 == 0 { "east" } else { "west" }, format!("n{n}"));
            register_live(&registry, cluster, &id, now).await;
            expected.push(id);
        }
        expected.sort();
        let object_registry: Arc<dyn ObjectRegistry> = registry.clone();

        for (page_size, pages) in [(1, 8), (2, 4), (3, 3), (7, 2), (100, 1)] {
            let before = registry.discovers();
            let live = live_node_ids(
                &object_registry,
                &HashSet::new(),
                "me",
                now,
                INTERVAL_MS,
                page_size,
            )
            .await
            .unwrap();
            assert_eq!(live, expected, "page size {page_size}");
            assert_eq!(
                registry.discovers() - before,
                pages,
                "pages read at page size {page_size}"
            );
        }
    }

    /// Two clusters share one registry. Every live node of both runs one scan; each stale node
    /// (one per cluster) must collect exactly one failure, not one per node or per cluster.
    async fn assert_one_failure_for_two_clusters(live_per_cluster: usize) {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = counting_registry(&clock, false).await;
        let mut live_ids = Vec::new();
        for cluster in ["east", "west"] {
            for n in 1..=live_per_cluster {
                let id = format!("{cluster}-{n}");
                register_live(&registry, cluster, &id, now).await;
                live_ids.push(id);
            }
            register_stale(&registry, cluster, &format!("{cluster}-stale"), now).await;
        }

        for id in &live_ids {
            scan(&registry, id, now, MAX_PAGE_SIZE).await;
        }

        for cluster in ["east", "west"] {
            assert_eq!(
                failures_in(&registry, cluster, &format!("{cluster}-stale")).await,
                1,
                "{live_per_cluster} live nodes per cluster, stale node of {cluster}"
            );
            for id in live_ids.iter().filter(|id| id.starts_with(cluster)) {
                assert_eq!(failures_in(&registry, cluster, id).await, 0, "{id}");
            }
        }
    }

    #[tokio::test]
    async fn two_clusters_with_one_live_node_each_record_one_failure_per_stale_node() {
        assert_one_failure_for_two_clusters(1).await;
    }

    #[tokio::test]
    async fn two_clusters_with_three_live_nodes_each_record_one_failure_per_stale_node() {
        assert_one_failure_for_two_clusters(3).await;
    }

    #[tokio::test]
    async fn two_clusters_with_five_live_nodes_each_record_one_failure_per_stale_node() {
        assert_one_failure_for_two_clusters(5).await;
    }

    #[tokio::test]
    async fn a_stale_node_registered_in_two_clusters_counts_one_failure_per_row() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = counting_registry(&clock, false).await;
        for cluster in ["east", "west"] {
            register_live(&registry, cluster, "live", now).await;
            register_stale(&registry, cluster, "twin", now).await;
        }

        scan(&registry, "live", now, MAX_PAGE_SIZE).await;

        for cluster in ["east", "west"] {
            assert_eq!(
                failures_in(&registry, cluster, "twin").await,
                1,
                "{cluster}"
            );
        }
    }

    #[tokio::test]
    async fn another_node_records_when_the_elected_recorder_has_just_gone_silent() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = counting_registry(&clock, false).await;
        register_live(&registry, "east", "a1", now).await;
        register_live(&registry, "east", "a3", now).await;
        // Between the stale peer "a15" and "a3" on the ring: it would be elected, but its
        // heartbeat is past the freshness bound while still under the stale threshold.
        register_in(
            &registry,
            "east",
            "a2",
            HealthStatus::HealthStatusHealthy,
            SILENT_SECS,
            now,
        )
        .await;
        register_stale(&registry, "east", "a15", now).await;
        assert!(SILENT_SECS > FRESHNESS_SECS && SILENT_SECS < STALE_SECS);

        // The silent node runs no scan.
        scan(&registry, "a1", now, MAX_PAGE_SIZE).await;
        scan(&registry, "a3", now, MAX_PAGE_SIZE).await;

        assert_eq!(failures_in(&registry, "east", "a15").await, 1);
    }

    #[tokio::test]
    async fn a_dead_node_is_not_elected_even_with_a_recent_heartbeat() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = counting_registry(&clock, false).await;
        register_live(&registry, "east", "a1", now).await;
        register_live(&registry, "east", "a3", now).await;
        register_in(
            &registry,
            "east",
            "a2",
            HealthStatus::HealthStatusDead,
            RECENT_SECS,
            now,
        )
        .await;
        register_stale(&registry, "east", "a15", now).await;

        scan(&registry, "a1", now, MAX_PAGE_SIZE).await;
        scan(&registry, "a3", now, MAX_PAGE_SIZE).await;

        assert_eq!(failures_in(&registry, "east", "a15").await, 1);
    }

    #[tokio::test]
    async fn nothing_is_recorded_when_the_live_nodes_cannot_be_listed() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = counting_registry(&clock, true).await;
        register_live(&registry, "east", "a1", now).await;
        register_stale(&registry, "east", "peer", now).await;

        scan(&registry, "a1", now, MAX_PAGE_SIZE).await;

        assert_eq!(registry.discovers(), 1, "the listing was attempted");
        assert_eq!(failures_in(&registry, "east", "peer").await, 0);
    }

    #[tokio::test]
    async fn the_live_nodes_are_not_listed_while_no_peer_is_stale() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = counting_registry(&clock, false).await;
        register_live(&registry, "east", "a1", now).await;
        register_live(&registry, "west", "b1", now).await;

        scan(&registry, "a1", now, MAX_PAGE_SIZE).await;
        assert_eq!(registry.discovers(), 0, "no stale node at all");

        // A scanning node's own stale registration is nobody's peer either.
        register_stale(&registry, "east", "a2", now).await;
        scan(&registry, "a2", now, MAX_PAGE_SIZE).await;
        assert_eq!(
            registry.discovers(),
            0,
            "only the node's own registration is stale"
        );
        assert_eq!(failures_in(&registry, "east", "a2").await, 0);
    }
}
