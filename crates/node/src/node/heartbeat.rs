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
//! The ring is built from the object registry's node entries, not from the cluster listing of
//! the node registry, so it covers every cluster (namespace) sharing the registry: one failure
//! per stale node per interval, however many clusters run. The entries are paged with a keyset
//! cursor ([`LIVE_NODES_PAGE_SIZE`] at a time), so a large registry is neither truncated nor
//! held in memory at once. A node is electable when it
//! - is HEALTHY (a DEAD or DEGRADED node is not; the registry filters on it),
//! - sent a heartbeat younger than [`ELECTABLE_FRESHNESS_HEARTBEATS`] intervals, so a node that
//!   died just now leaves the ring within about 1.5 intervals instead of waiting for the full
//!   stale threshold (3 intervals) to pass, and a stale peer is never left without a recorder
//!   for that long,
//! - runs a scan: thin nodes (see [`is_thin_node_id`]) and `_unknown_` placeholder ids do
//!   not,
//! - is not in the stale set of this scan.
//!
//! The scanning node is always in its own ring unless it is stale itself: the freshness rule is
//! applied to peers only. The ring is only built when at least one stale peer exists. Freshness
//! compares the heartbeat written by the peer with this node's clock, so clock skew between
//! nodes shifts the bound by the skew.
//!
//! Decision: the scanning node always counts itself in the ring, whatever its own heartbeat age.
//! A node whose own heartbeat is between [`ELECTABLE_FRESHNESS_HEARTBEATS`] and
//! [`STALE_THRESHOLD_HEARTBEATS`] intervals old therefore still counts itself while its peers
//! already leave it out, the rings differ for up to 1.5 intervals, and a stale node can be
//! elected twice in one interval. Rejected alternative: applying the freshness rule to self
//! too. With a single node, or a node registered late, nobody would record, and the
//! registration scanned for self may be absent (the unregistered-local tests rely on this), so
//! a lone survivor could never declare its peers dead.
//!
//! The duplicate is harmless because recording is idempotent: the registry counts a failure
//! at most once per (heartbeat the scanner observed, interval slot), where the slot is the
//! number of whole heartbeat intervals since that heartbeat (see [`stale_observation`] and
//! `ObjectRegistry::record_stale_heartbeat_failure`). The second recorder of an interval, or
//! one that raced a heartbeat, gets `AlreadyRecorded` and does nothing. Rejected alternative:
//! a compare-and-set on the failure count, which does not stop a recorder that reads after the
//! first one wrote.
//!
//! Other windows: two nodes can disagree about the ring for one interval while membership
//! changes (both or neither record once; a gap leaves that interval's failure unrecorded and
//! death is delayed, never skipped, because slots only grow). Slots are computed from each
//! scanner's own clock: skew across a slot boundary between two recorders can still record
//! twice in one interval.
//!
//! ## Time
//!
//! One `Clock` serves the whole path: the node registry stamps heartbeats from it, the object
//! registry stamps its own and judges staleness with it, and the scan judges electability with
//! it (`ServiceLocator::clock()`, injected through `Node::new_with_clock` /
//! `NodeBuilder::with_clock`). Rejected alternative: each registry reading the system clock,
//! which made the election untestable without an hour-long interval and a frozen real-time
//! hack. Tests share one `ManualClock` and age heartbeats against it.

use super::definition::Node;
use super::error::NodeError;
use plexspaces_actor::{
    DiscoverCursor, DiscoverOptions, HeartbeatFailureOutcome, ObjectRegistration, ObjectRegistry,
    RequestContext, RequestContextExt, ServiceLocator as _, StaleObservation,
};
use plexspaces_actor::object_registrations::is_system_node_row;
use plexspaces_proto::node::v1::NodeCapacity;
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectType};
use plexspaces_services::node_registry::{is_thin_node_id, NodeRegistry};
use plexspaces_services::ServiceLocatorImpl;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

type RegistryError = Box<dyn std::error::Error + Send + Sync>;

/// Counter of idempotent failure records by `outcome` (`recorded` or `already_recorded`, a
/// fixed set): a rising `already_recorded` share means the election rings disagree.
const STALE_FAILURES_METRIC: &str = "plexspaces_node_stale_heartbeat_failures_total";

/// Most stale node registrations one scan reads; the next scan reads the rest.
const STALE_SCAN_LIMIT: usize = 1000;

/// Node entries read from the object registry per page while building the ring of live nodes.
const LIVE_NODES_PAGE_SIZE: usize = 1000;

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

/// Whether the node entry `entry` can be elected at `now_ms`: a row of the node table (the
/// system tenant), HEALTHY, heartbeat fresher than [`ELECTABLE_FRESHNESS_HEARTBEATS`] intervals
/// (a missing heartbeat is not fresh), and a node that runs a scan.
fn is_electable(entry: &ObjectRegistration, now_ms: i64, interval_ms: u64) -> bool {
    let max_age_ms = (interval_ms as f64 * ELECTABLE_FRESHNESS_HEARTBEATS) as i64;
    let fresh = entry.last_heartbeat.as_ref().is_some_and(|heartbeat| {
        let heartbeat_ms = heartbeat
            .seconds
            .saturating_mul(1000)
            .saturating_add(i64::from(heartbeat.nanos) / 1_000_000);
        // A heartbeat ahead of this clock (skew) counts as age zero.
        now_ms.saturating_sub(heartbeat_ms).max(0) < max_age_ms
    });
    is_system_node_row(entry)
        && entry.health_status == HealthStatus::HealthStatusHealthy as i32
        && fresh
        && !is_thin_node_id(&entry.node_id)
        && !NodeRegistry::is_unknown_node_id(&entry.node_id)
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
        live.extend(live_ids_from_entries(&page, stale_ids, local_id, now_ms, interval_ms));
        match page.last() {
            Some(last) if page.len() >= page_size => cursor = DiscoverCursor::after(last),
            _ => return Ok(live.into_iter().collect()),
        }
    }
}

impl Node {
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
        LIVE_NODES_PAGE_SIZE,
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
        .find_stale_heartbeats(&admin_ctx, threshold_secs, Some(ObjectType::ObjectTypeNode), STALE_SCAN_LIMIT)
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

/// What this scan saw of the stale registration `reg`: the heartbeat it read and how many
/// heartbeat intervals of silence had passed (the slot of the idempotent failure record).
/// Whole seconds, like the stored heartbeat; an interval under a second counts as one second.
fn stale_observation(reg: &ObjectRegistration, now_ms: i64, heartbeat_interval_ms: u64) -> StaleObservation {
    let last_heartbeat_secs = reg.last_heartbeat.as_ref().map(|heartbeat| heartbeat.seconds);
    let interval_secs = i64::try_from(heartbeat_interval_ms / 1000).unwrap_or(i64::MAX).max(1);
    StaleObservation {
        last_heartbeat_secs,
        slot: (now_ms / 1000).saturating_sub(last_heartbeat_secs.unwrap_or(0)).div_euclid(interval_secs),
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
        .record_stale_heartbeat_failure(&row_scope, ObjectType::ObjectTypeNode, &reg.object_id, observed)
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
    use plexspaces_common::{Clock as _, ManualClock};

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
        node_entry(id, HealthStatus::HealthStatusHealthy, Some(age_secs), "http://n:9000", now_ms)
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
            node_entry("dead", HealthStatus::HealthStatusDead, Some(RECENT_SECS), "http://n:9000", now),
            node_entry("degraded", HealthStatus::HealthStatusDegraded, Some(RECENT_SECS), "http://n:9000", now),
            live_entry("in-stale-set", RECENT_SECS, now),
            live_entry("_unknown_01", RECENT_SECS, now),
            node_entry("thin:t:c1", healthy(), Some(RECENT_SECS), "http://n:9000", now),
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
        let entries = vec![live_entry("b", RECENT_SECS, now), live_entry("local", RECENT_SECS, now)];

        let stale: HashSet<&str> = HashSet::from(["local"]);
        assert_eq!(live_ids_from_entries(&entries, &stale, "local", now, INTERVAL_MS), ids(&["b"]));

        assert_eq!(
            live_ids_from_entries(&entries, &HashSet::new(), "local", now, 0),
            ids(&["local"])
        );
    }

    #[test]
    fn the_slot_counts_whole_intervals_of_silence_since_the_observed_heartbeat() {
        let now = 1_000_000_000_000;
        let at = |age_secs: i64| stale_observation(&live_entry("p", age_secs, now), now, INTERVAL_MS);

        assert_eq!(at(STALE_AGE_SECS), StaleObservation { last_heartbeat_secs: Some(now / 1000 - STALE_AGE_SECS), slot: 3 });
        assert_eq!(at(39).slot, 3);
        assert_eq!(at(40).slot, 4);

        // No heartbeat: counted from the epoch; an interval under a second counts as one second.
        let mut never = live_entry("p", 0, now);
        never.last_heartbeat = None;
        assert_eq!(stale_observation(&never, now, INTERVAL_MS).last_heartbeat_secs, None);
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

    /// Delegates to a real registry and counts the pages read; can be told to fail listings.
    struct CountingRegistry {
        inner: Arc<dyn ObjectRegistry>,
        discovers: std::sync::atomic::AtomicUsize,
        fail_discover: bool,
    }

    impl CountingRegistry {
        async fn new(clock: &Arc<ManualClock>, fail_discover: bool) -> Arc<Self> {
            Arc::new(Self {
                inner: plexspaces_actor::in_memory_object_registry_with_clock(clock.clone()).await,
                discovers: std::sync::atomic::AtomicUsize::new(0),
                fail_discover,
            })
        }

        fn discovers(&self) -> usize {
            self.discovers.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl ObjectRegistry for CountingRegistry {
        async fn lookup(
            &self,
            ctx: &RequestContext,
            object_id: &str,
            object_type: Option<ObjectType>,
        ) -> Result<Option<ObjectRegistration>, RegistryError> {
            self.inner.lookup(ctx, object_id, object_type).await
        }

        async fn lookup_full(
            &self,
            ctx: &RequestContext,
            object_type: ObjectType,
            object_id: &str,
        ) -> Result<Option<ObjectRegistration>, RegistryError> {
            self.inner.lookup_full(ctx, object_type, object_id).await
        }

        async fn register(
            &self,
            ctx: &RequestContext,
            registration: ObjectRegistration,
        ) -> Result<(), RegistryError> {
            self.inner.register(ctx, registration).await
        }

        async fn discover(
            &self,
            ctx: &RequestContext,
            opts: DiscoverOptions,
        ) -> Result<Vec<ObjectRegistration>, RegistryError> {
            self.discovers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_discover {
                return Err("registry unavailable".into());
            }
            self.inner.discover(ctx, opts).await
        }

        async fn unregister(
            &self,
            ctx: &RequestContext,
            object_type: ObjectType,
            object_id: &str,
        ) -> Result<(), RegistryError> {
            self.inner.unregister(ctx, object_type, object_id).await
        }

        async fn heartbeat(
            &self,
            ctx: &RequestContext,
            object_type: ObjectType,
            object_id: &str,
        ) -> Result<(), RegistryError> {
            self.inner.heartbeat(ctx, object_type, object_id).await
        }

        async fn record_heartbeat_failure(
            &self,
            ctx: &RequestContext,
            object_type: ObjectType,
            object_id: &str,
        ) -> Result<HealthStatus, RegistryError> {
            self.inner.record_heartbeat_failure(ctx, object_type, object_id).await
        }

        async fn record_stale_heartbeat_failure(
            &self,
            ctx: &RequestContext,
            object_type: ObjectType,
            object_id: &str,
            observed: StaleObservation,
        ) -> Result<HeartbeatFailureOutcome, RegistryError> {
            self.inner.record_stale_heartbeat_failure(ctx, object_type, object_id, observed).await
        }

        async fn find_stale_heartbeats(
            &self,
            ctx: &RequestContext,
            threshold_seconds: i64,
            object_type: Option<ObjectType>,
            limit: usize,
        ) -> Result<Vec<ObjectRegistration>, RegistryError> {
            self.inner.find_stale_heartbeats(ctx, threshold_seconds, object_type, limit).await
        }
    }

    /// The scope of a cluster: node registrations live in the system tenant, one namespace per
    /// cluster.
    fn cluster_scope(cluster: &str) -> RequestContext {
        RequestContext::system_admin().with_namespace(cluster.to_string())
    }

    async fn register_in(
        registry: &CountingRegistry,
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

    async fn register_live(registry: &CountingRegistry, cluster: &str, id: &str, now: i64) {
        register_in(registry, cluster, id, HealthStatus::HealthStatusHealthy, RECENT_SECS, now).await;
    }

    async fn register_stale(registry: &CountingRegistry, cluster: &str, id: &str, now: i64) {
        register_in(registry, cluster, id, HealthStatus::HealthStatusHealthy, STALE_AGE_SECS, now)
            .await;
    }

    async fn failures_in(registry: &CountingRegistry, cluster: &str, id: &str) -> u32 {
        registry
            .lookup_full(&cluster_scope(cluster), ObjectType::ObjectTypeNode, id)
            .await
            .unwrap()
            .expect("registered")
            .heartbeat_failure_count
    }

    /// One scan of `node_id`.
    async fn scan(registry: &Arc<CountingRegistry>, node_id: &str, now: i64, page_size: usize) {
        let registry: Arc<dyn ObjectRegistry> = registry.clone();
        scan_with_registry(node_id, &registry, now, INTERVAL_MS, page_size).await;
    }

    /// A registry whose repository is also returned, so a row can be written below the registry
    /// (which refuses a tenant's NODE row).
    async fn registry_with_repository(
        clock: &Arc<ManualClock>,
    ) -> (Arc<CountingRegistry>, Arc<plexspaces_actor::object_registry::SqliteObjectRegistryRepository>)
    {
        let repository = Arc::new(
            plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(
                ":memory:",
                clock.clone(),
            )
            .await
            .unwrap(),
        );
        let inner: Arc<dyn ObjectRegistry> =
            Arc::new(plexspaces_actor::object_registry::ObjectRegistryImpl::new(repository.clone()));
        let registry = Arc::new(CountingRegistry {
            inner,
            discovers: std::sync::atomic::AtomicUsize::new(0),
            fail_discover: false,
        });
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

        scan(&registry, "a1", now, LIVE_NODES_PAGE_SIZE).await;
        scan(&registry, "a3", now, LIVE_NODES_PAGE_SIZE).await;

        assert_eq!(failures_in(&registry, "east", "a15").await, 1);
    }

    #[tokio::test]
    async fn a_stale_tenant_scoped_node_row_is_not_recorded_against() {
        let clock = test_clock();
        let now = clock.now_ms();
        let (registry, repository) = registry_with_repository(&clock).await;
        register_live(&registry, "east", "a1", now).await;
        let tenant = put_tenant_node_row(&repository, "ghost", STALE_AGE_SECS, now).await;

        scan(&registry, "a1", now, LIVE_NODES_PAGE_SIZE).await;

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

        scan(&registry, "a1", now, LIVE_NODES_PAGE_SIZE).await;

        assert_eq!(failures_in(&registry, "east", "thin:t:c1").await, 0);
        assert_eq!(registry.discovers(), 0, "no full node is stale");
    }

    #[tokio::test]
    async fn the_ring_is_complete_whatever_the_page_size() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = CountingRegistry::new(&clock, false).await;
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
            let live =
                live_node_ids(&object_registry, &HashSet::new(), "me", now, INTERVAL_MS, page_size)
                    .await
                    .unwrap();
            assert_eq!(live, expected, "page size {page_size}");
            assert_eq!(registry.discovers() - before, pages, "pages read at page size {page_size}");
        }
    }

    /// Two clusters share one registry. Every live node of both runs one scan; each stale node
    /// (one per cluster) must collect exactly one failure, not one per node or per cluster.
    async fn assert_one_failure_for_two_clusters(live_per_cluster: usize) {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = CountingRegistry::new(&clock, false).await;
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
            scan(&registry, id, now, LIVE_NODES_PAGE_SIZE).await;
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
        let registry = CountingRegistry::new(&clock, false).await;
        for cluster in ["east", "west"] {
            register_live(&registry, cluster, "live", now).await;
            register_stale(&registry, cluster, "twin", now).await;
        }

        scan(&registry, "live", now, LIVE_NODES_PAGE_SIZE).await;

        for cluster in ["east", "west"] {
            assert_eq!(failures_in(&registry, cluster, "twin").await, 1, "{cluster}");
        }
    }

    #[tokio::test]
    async fn another_node_records_when_the_elected_recorder_has_just_gone_silent() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = CountingRegistry::new(&clock, false).await;
        register_live(&registry, "east", "a1", now).await;
        register_live(&registry, "east", "a3", now).await;
        // Between the stale peer "a15" and "a3" on the ring: it would be elected, but its
        // heartbeat is past the freshness bound while still under the stale threshold.
        register_in(&registry, "east", "a2", HealthStatus::HealthStatusHealthy, SILENT_SECS, now).await;
        register_stale(&registry, "east", "a15", now).await;
        assert!(SILENT_SECS > FRESHNESS_SECS && SILENT_SECS < STALE_SECS);

        // The silent node runs no scan.
        scan(&registry, "a1", now, LIVE_NODES_PAGE_SIZE).await;
        scan(&registry, "a3", now, LIVE_NODES_PAGE_SIZE).await;

        assert_eq!(failures_in(&registry, "east", "a15").await, 1);
    }

    #[tokio::test]
    async fn a_dead_node_is_not_elected_even_with_a_recent_heartbeat() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = CountingRegistry::new(&clock, false).await;
        register_live(&registry, "east", "a1", now).await;
        register_live(&registry, "east", "a3", now).await;
        register_in(&registry, "east", "a2", HealthStatus::HealthStatusDead, RECENT_SECS, now).await;
        register_stale(&registry, "east", "a15", now).await;

        scan(&registry, "a1", now, LIVE_NODES_PAGE_SIZE).await;
        scan(&registry, "a3", now, LIVE_NODES_PAGE_SIZE).await;

        assert_eq!(failures_in(&registry, "east", "a15").await, 1);
    }

    #[tokio::test]
    async fn nothing_is_recorded_when_the_live_nodes_cannot_be_listed() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = CountingRegistry::new(&clock, true).await;
        register_live(&registry, "east", "a1", now).await;
        register_stale(&registry, "east", "peer", now).await;

        scan(&registry, "a1", now, LIVE_NODES_PAGE_SIZE).await;

        assert_eq!(registry.discovers(), 1, "the listing was attempted");
        assert_eq!(failures_in(&registry, "east", "peer").await, 0);
    }

    #[tokio::test]
    async fn the_live_nodes_are_not_listed_while_no_peer_is_stale() {
        let clock = test_clock();
        let now = clock.now_ms();
        let registry = CountingRegistry::new(&clock, false).await;
        register_live(&registry, "east", "a1", now).await;
        register_live(&registry, "west", "b1", now).await;

        scan(&registry, "a1", now, LIVE_NODES_PAGE_SIZE).await;
        assert_eq!(registry.discovers(), 0, "no stale node at all");

        // A scanning node's own stale registration is nobody's peer either.
        register_stale(&registry, "east", "a2", now).await;
        scan(&registry, "a2", now, LIVE_NODES_PAGE_SIZE).await;
        assert_eq!(registry.discovers(), 0, "only the node's own registration is stale");
        assert_eq!(failures_in(&registry, "east", "a2").await, 0);
    }
}
