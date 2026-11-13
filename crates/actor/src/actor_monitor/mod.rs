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

//! Monitor and link state management.
//!
//! This module provides:
//! - [`CTRL_MSG_PREFIX`] / [`is_ctrl_message`]: control-message convention (`__` prefix)
//! - [`MonitorLink`]: records a monitoring relationship (who receives `__DOWN__`)
//! - [`ActorMonitor`]: owns all monitor and link state; CRUD operations for both
//! - [`create_down_message`]: builds the `__DOWN__` mailbox message
//! - [`create_exit_message`]: builds the `__EXIT__` mailbox message
//! - [`create_ping_message`] / [`create_pong_message`]: liveness probe messages
//! - [`exit_reason_to_string`]: converts `ExitReason` to header string
//! - [`LocalOnlyActorService`]: no-op ActorService for tests / early startup
//! - [`start_monitor_gc_task`]: background GC that prunes stale remote monitor entries
//!
//! # Design: Erlang-style semantics, message-passing delivery
//!
//! Monitor and link follow **Erlang/OTP** ideas (one-way watch vs bidirectional
//! propagation on abnormal exit), but **all** notifications are ordinary **mailbox
//! messages** (`__DOWN__`, `__EXIT__`) delivered through the same path as other
//! actor traffic — there is no separate OS signal or out-of-band “signal plane”
//! as in some Erlang implementations.
//!
//! A **monitor** is a one-way, unidirectional watch.  When the watched actor
//! terminates for *any* reason (normal, error, killed), a single `__DOWN__`
//! message is delivered to the monitoring actor's mailbox.  There is no default
//! kill behaviour — the monitoring actor decides what to do.
//!
//! Each monitor stores the [`RequestContext`] from the **call that established the
//! monitor** (gRPC metadata + JWT via [`crate::request_context_from_grpc_request`], or
//! an explicit caller context). That context is replayed on outbound delivery so
//! tenant and namespace follow the same design as other cross-node actor traffic.
//!
//! A **link** is bidirectional: when either linked actor terminates with an
//! *error* exit, the other receives an `__EXIT__` message.  Normal / Shutdown
//! exits do **not** propagate over links (Erlang semantics).
//!
//! All state (monitors map, links map) lives here in [`ActorMonitor`], keyed by tenant and actor
//! (`ScopedActorKey`): tenants that run actors with the same id never see, watch or receive
//! notifications for each other's actors. `ActorRegistry` delegates monitor/link CRUD
//! operations to an embedded `ActorMonitor` instance and owns the notification dispatch logic.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::actor_context::ActorService;
use crate::actor_registry::ScopedActorKey;
use crate::{ActorId, RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Message;
use plexspaces_service_traits::ActorRef;
use ulid::Ulid;

// ─── Control-message convention ──────────────────────────────────────────────

/// Message types whose names start with this prefix are **control messages**.
///
/// Control messages (`__DOWN__`, `__EXIT__`, `__PING__`, `__INFO__`, …) are
/// routed through the mailbox ctrl-queue, which is drained before the data
/// queue on every dequeue call.  This guarantees that lifecycle signals are
/// never buried behind application messages regardless of load.
pub const CTRL_MSG_PREFIX: &str = "__";

/// Returns `true` when `message_type` identifies a control message.
///
/// Inline so the hot-path check compiles to a single byte-comparison.
#[inline(always)]
pub fn is_ctrl_message(message_type: &str) -> bool {
    message_type.starts_with(CTRL_MSG_PREFIX)
}

// ─── Data types ──────────────────────────────────────────────────────────────

/// A single monitoring relationship.
///
/// Stored per monitored actor in [`ActorMonitor`].  When the monitored actor
/// terminates, a `__DOWN__` message is delivered to `monitoring_actor_id`.
#[derive(Clone, Debug)]
pub struct MonitorLink {
    /// Unique ULID for this monitor instance — used by `demonitor()` to remove
    /// a specific watch without affecting others on the same target.
    pub monitor_ref: String,
    /// Canonical ID of the actor that receives `__DOWN__` (may be remote).
    pub monitoring_actor_id: ActorId,
    /// Request scope from the monitor-establishing call (JWT tenant, request namespace, etc.).
    pub monitoring_context: RequestContext,
}

// ─── ActorMonitor ─────────────────────────────────────────────────────────────

/// Owns all monitor and link state for a node.
///
/// Create one instance per `ActorRegistry`; call the CRUD methods to manage
/// relationships.  The notification dispatch logic lives in `ActorRegistry`
/// which reads/mutates state via the public methods here.
pub struct ActorMonitor {
    /// Monitor relationships with their reverse index, under one lock so they cannot diverge.
    monitors: Arc<RwLock<MonitorTable>>,
    /// (tenant, actor) → bidirectionally linked actors of the same tenant. Links are stored in
    /// both directions, so an actor's peers are found without scanning the table.
    links: Arc<RwLock<HashMap<ScopedActorKey, Vec<ActorId>>>>,
}

/// Monitor table: watchers by target, and the targets each watcher watches.
///
/// The reverse index makes the cleanup of a terminated actor proportional to what it watches
/// instead of to every monitor on the node.
#[derive(Default)]
struct MonitorTable {
    /// (tenant, target actor) → watchers
    by_target: HashMap<ScopedActorKey, Vec<MonitorLink>>,
    /// (tenant, watching actor) → the targets it has a monitor on
    by_watcher: HashMap<ScopedActorKey, HashSet<ScopedActorKey>>,
}

impl MonitorTable {
    fn watcher_key(link: &MonitorLink) -> ScopedActorKey {
        ScopedActorKey::new(&link.monitoring_context, &link.monitoring_actor_id)
    }

    /// Drops `target` from the reverse index of every watcher in `removed`.
    fn forget_target(&mut self, target: &ScopedActorKey, removed: &[MonitorLink]) {
        for link in removed {
            let watcher = Self::watcher_key(link);
            if let Some(targets) = self.by_watcher.get_mut(&watcher) {
                targets.remove(target);
                if targets.is_empty() {
                    self.by_watcher.remove(&watcher);
                }
            }
        }
    }

    /// Removes every monitor on `target` and returns them.
    fn remove_target(&mut self, target: &ScopedActorKey) -> Vec<MonitorLink> {
        let removed = self.by_target.remove(target).unwrap_or_default();
        self.forget_target(target, &removed);
        removed
    }
}

/// One monitor, as listed for the stale-monitor GC. The tenant of a monitor is the tenant of
/// its `monitoring_context`.
#[derive(Clone, Debug)]
pub(crate) struct MonitorEntry {
    /// The watched actor.
    pub(crate) target_id: ActorId,
    /// Request scope of the call that established the monitor.
    pub(crate) monitoring_context: RequestContext,
}

impl ActorMonitor {
    /// Create a new `ActorMonitor` with empty monitor and link tables.
    pub fn new() -> Self {
        Self {
            monitors: Arc::new(RwLock::new(MonitorTable::default())),
            links: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    // ── Monitor CRUD ──────────────────────────────────────────────────────────

    /// Register a one-way watch: `monitor_id` will receive `__DOWN__` when
    /// `target_id` terminates. The watch lives in the tenant of `monitoring_context`.
    pub async fn add_monitor(
        &self,
        target_id: &ActorId,
        monitor_id: &ActorId,
        monitor_ref: String,
        monitoring_context: RequestContext,
    ) {
        let target = ScopedActorKey::new(&monitoring_context, target_id);
        let link = MonitorLink {
            monitor_ref: monitor_ref.clone(),
            monitoring_actor_id: monitor_id.clone(),
            monitoring_context,
        };
        let watcher = MonitorTable::watcher_key(&link);
        let mut table = self.monitors.write().await;
        table.by_target.entry(target.clone()).or_default().push(link);
        table.by_watcher.entry(watcher).or_default().insert(target);
        drop(table);
        tracing::debug!(
            target = %target_id,
            monitor = %monitor_id,
            monitor_ref = %monitor_ref,
            "Registered monitor"
        );
    }

    /// Remove a specific monitor of the tenant of `ctx` by its `monitor_ref`.
    pub async fn remove_monitor(&self, ctx: &RequestContext, target_id: &ActorId, monitor_ref: &str) {
        let target = ScopedActorKey::new(ctx, target_id);
        let mut table = self.monitors.write().await;
        let Some(links) = table.by_target.get_mut(&target) else {
            return;
        };
        let (removed, kept): (Vec<_>, Vec<_>) = std::mem::take(links)
            .into_iter()
            .partition(|link| link.monitor_ref == monitor_ref);
        *links = kept;
        if links.is_empty() {
            table.by_target.remove(&target);
        }
        // A watcher that still has another monitor on this target keeps its index entry.
        let still_watching: HashSet<ScopedActorKey> = table
            .by_target
            .get(&target)
            .into_iter()
            .flatten()
            .map(MonitorTable::watcher_key)
            .collect();
        let gone: Vec<MonitorLink> = removed
            .into_iter()
            .filter(|link| !still_watching.contains(&MonitorTable::watcher_key(link)))
            .collect();
        table.forget_target(&target, &gone);
    }

    /// Return all `MonitorLink`s for a target actor of the tenant of `ctx` (for notification
    /// dispatch).
    pub async fn get_monitors(&self, ctx: &RequestContext, actor_id: &ActorId) -> Vec<MonitorLink> {
        self.monitors
            .read()
            .await
            .by_target
            .get(&ScopedActorKey::new(ctx, actor_id))
            .cloned()
            .unwrap_or_default()
    }

    /// Remove the monitors on the actors `target_ids` of `tenant_id`. Used by the stale-monitor
    /// GC, whose liveness answer is per tenant and actor id: another tenant's monitors on an
    /// actor with the same id stay.
    pub(crate) async fn remove_monitors_for_targets(&self, tenant_id: &str, target_ids: &[ActorId]) {
        if target_ids.is_empty() {
            return;
        }
        let mut table = self.monitors.write().await;
        for target_id in target_ids {
            table.remove_target(&ScopedActorKey::for_tenant(tenant_id, target_id));
        }
    }

    /// Remove all monitor entries of the tenant of `ctx` where the terminated actor is involved,
    /// both as the **target** being watched and as the **watcher** receiving DOWN messages.
    /// Called on actor termination to prevent stale entries from accumulating; the work is
    /// proportional to the monitors of this actor, not to every monitor on the node.
    pub async fn cleanup_monitors_for_actor(&self, ctx: &RequestContext, actor_id: &ActorId) {
        let own = ScopedActorKey::new(ctx, actor_id);
        let mut table = self.monitors.write().await;
        // As the target (the common path).
        table.remove_target(&own);
        // As a watcher of other targets of its tenant.
        for target in table.by_watcher.remove(&own).unwrap_or_default() {
            if let Some(links) = table.by_target.get_mut(&target) {
                links.retain(|link| MonitorTable::watcher_key(link) != own);
                if links.is_empty() {
                    table.by_target.remove(&target);
                }
            }
        }
    }

    /// Every monitor on the node, for the stale-monitor GC.
    pub(crate) async fn all_monitor_entries(&self) -> Vec<MonitorEntry> {
        let table = self.monitors.read().await;
        table
            .by_target
            .iter()
            .flat_map(|(key, links)| {
                links.iter().map(|link| MonitorEntry {
                    target_id: key.actor_id.clone(),
                    monitoring_context: link.monitoring_context.clone(),
                })
            })
            .collect()
    }

    /// Number of watchers in the reverse index (tests assert it does not leak).
    #[cfg(test)]
    async fn indexed_watchers(&self) -> usize {
        self.monitors.read().await.by_watcher.len()
    }

    // ── Link CRUD ─────────────────────────────────────────────────────────────

    /// Add a bidirectional link between two actors of the tenant of `ctx`.
    pub async fn add_link(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<(), &'static str> {
        if actor1_id == actor2_id {
            return Err("Cannot link actor to itself");
        }
        let mut links = self.links.write().await;
        let a_links = links.entry(ScopedActorKey::new(ctx, actor1_id)).or_default();
        if !a_links.contains(actor2_id) {
            a_links.push(actor2_id.clone());
        }
        let b_links = links.entry(ScopedActorKey::new(ctx, actor2_id)).or_default();
        if !b_links.contains(actor1_id) {
            b_links.push(actor1_id.clone());
        }
        tracing::debug!(actor1 = %actor1_id, actor2 = %actor2_id, "Linked actors");
        Ok(())
    }

    /// Remove the bidirectional link between two actors of the tenant of `ctx`.
    pub async fn remove_link(&self, ctx: &RequestContext, actor1_id: &ActorId, actor2_id: &ActorId) {
        let mut links = self.links.write().await;
        for (actor, peer) in [(actor1_id, actor2_id), (actor2_id, actor1_id)] {
            let key = ScopedActorKey::new(ctx, actor);
            if let Some(v) = links.get_mut(&key) {
                v.retain(|id| id != peer);
                if v.is_empty() {
                    links.remove(&key);
                }
            }
        }
        tracing::debug!(actor1 = %actor1_id, actor2 = %actor2_id, "Unlinked actors");
    }

    /// Return all actors linked to `actor_id` in the tenant of `ctx`.
    pub async fn get_links(&self, ctx: &RequestContext, actor_id: &ActorId) -> Vec<ActorId> {
        self.links
            .read()
            .await
            .get(&ScopedActorKey::new(ctx, actor_id))
            .cloned()
            .unwrap_or_default()
    }

    /// Remove all link entries for a terminated actor of the tenant of `ctx`. Links are stored
    /// in both directions, so the actor's own peer list names every entry to update.
    pub async fn cleanup_links_for_actor(&self, ctx: &RequestContext, actor_id: &ActorId) {
        let mut links = self.links.write().await;
        let peers = links
            .remove(&ScopedActorKey::new(ctx, actor_id))
            .unwrap_or_default();
        for peer in peers {
            let peer_key = ScopedActorKey::for_tenant(ctx.tenant_id(), &peer);
            if let Some(peer_links) = links.get_mut(&peer_key) {
                peer_links.retain(|id| id != actor_id);
                if peer_links.is_empty() {
                    links.remove(&peer_key);
                }
            }
        }
    }
}

impl Default for ActorMonitor {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Message constructors ────────────────────────────────────────────────────

/// Build a `__DOWN__` message (Erlang-style `{'DOWN', Ref, process, Pid, Reason}`).
///
/// Delivered to the monitoring actor's mailbox when the monitored actor terminates.
///
/// | header        | value                               |
/// |---------------|-------------------------------------|
/// | `type`        | `"__DOWN__"`                        |
/// | `down_from`   | canonical ID of the terminated actor|
/// | `monitor_ref` | ULID from the original `monitor()`  |
/// | `down_reason` | exit-reason string                  |
///
/// The payload is a JSON object with the same fields for WASM/SDK actors:
/// `{"down_from": "...", "monitor_ref": "...", "down_reason": "..."}`
pub fn create_down_message(
    terminated_id: &ActorId,
    monitor_ref: &str,
    reason_str: &str,
) -> Message {
    let mut headers = HashMap::new();
    headers.insert("type".to_string(), "__DOWN__".to_string());
    headers.insert("down_from".to_string(), terminated_id.to_string());
    headers.insert("monitor_ref".to_string(), monitor_ref.to_string());
    headers.insert("down_reason".to_string(), reason_str.to_string());
    // JSON payload so WASM/SDK handlers (Python, Go, TypeScript, Rust WASM) can parse
    // the fields by name — headers are authoritative for native Rust actors.
    let payload = format!(
        r#"{{"down_from":{},"monitor_ref":{},"down_reason":{}}}"#,
        serde_json::to_string(&terminated_id.to_string()).unwrap_or_default(),
        serde_json::to_string(&monitor_ref).unwrap_or_default(),
        serde_json::to_string(&reason_str).unwrap_or_default(),
    );
    Message {
        id: Ulid::new().to_string(),
        sender_id: terminated_id.to_string(),
        message_type: "__DOWN__".to_string(),
        payload: payload.into_bytes(),
        headers,
        ..Default::default()
    }
}

/// Build an `__EXIT__` message for bidirectional link propagation.
///
/// | header        | value                              |
/// |---------------|------------------------------------|
/// | `type`        | `"__EXIT__"`                       |
/// | `exit_from`   | canonical ID of the exiting actor  |
/// | `exit_reason` | exit-reason string                 |
///
/// The payload is a JSON object with the same fields for WASM/SDK actors:
/// `{"exit_from": "...", "exit_reason": "..."}`
pub fn create_exit_message(from: String, reason_str: &str) -> Message {
    let mut headers = HashMap::new();
    headers.insert("type".to_string(), "__EXIT__".to_string());
    headers.insert("exit_from".to_string(), from.clone());
    headers.insert("exit_reason".to_string(), reason_str.to_string());
    // JSON payload so WASM/SDK handlers (Python, Go, TypeScript, Rust WASM) can parse
    // the fields by name — headers are authoritative for native Rust actors.
    let payload = format!(
        r#"{{"exit_from":{},"exit_reason":{}}}"#,
        serde_json::to_string(&from).unwrap_or_default(),
        serde_json::to_string(&reason_str).unwrap_or_default(),
    );
    Message {
        id: Ulid::new().to_string(),
        sender_id: from,
        message_type: "__EXIT__".to_string(),
        payload: payload.into_bytes(),
        headers,
        ..Default::default()
    }
}

/// Convert an [`crate::ExitReason`] to the canonical string form used in
/// `__DOWN__` / `__EXIT__` message headers.
pub fn exit_reason_to_string(reason: &crate::ExitReason) -> String {
    match reason {
        crate::ExitReason::Normal => "normal".to_string(),
        crate::ExitReason::Shutdown => "shutdown".to_string(),
        crate::ExitReason::Killed => "killed".to_string(),
        crate::ExitReason::Error(msg) => msg.clone(),
        crate::ExitReason::Linked {
            actor_id: linked_id,
            reason: linked_reason,
        } => {
            let inner = match linked_reason.as_ref() {
                crate::ExitReason::Normal => "normal",
                crate::ExitReason::Shutdown => "shutdown",
                crate::ExitReason::Killed => "killed",
                crate::ExitReason::Error(msg) => msg,
                crate::ExitReason::Linked { .. } => "linked",
            };
            format!("linked:{}:{}", linked_id, inner)
        }
    }
}

/// Build a `__PING__` control message directed at `target_id`.
///
/// The receiving actor's message loop automatically sends a `__PONG__` reply
/// (same `correlation_id`, sender/receiver swapped) without involving actor
/// code.  Callers use the `ask` pattern with a short timeout to measure
/// liveness.
///
/// | field            | value                  |
/// |------------------|------------------------|
/// | `message_type`   | `"__PING__"`           |
/// | `sender_id`      | `from_id`              |
/// | `receiver_id`    | `target_id`            |
/// | `correlation_id` | fresh ULID             |
pub fn create_ping_message(from_id: &str, target_id: &str) -> Message {
    let correlation_id = Ulid::new().to_string();
    let mut headers = HashMap::new();
    headers.insert("type".to_string(), "__PING__".to_string());
    Message {
        id: Ulid::new().to_string(),
        sender_id: from_id.to_string(),
        receiver_id: target_id.to_string(),
        message_type: "__PING__".to_string(),
        correlation_id: correlation_id.clone(),
        headers,
        ..Default::default()
    }
}

/// Build the `__PONG__` reply for a received `__PING__` message.
///
/// Mirrors `sender_id`/`receiver_id` and preserves `correlation_id` so the
/// original caller's `ask` future can match the reply.
pub fn create_pong_message(ping: &Message) -> Message {
    let mut headers = HashMap::new();
    headers.insert("type".to_string(), "__PONG__".to_string());
    Message {
        id: Ulid::new().to_string(),
        sender_id: ping.receiver_id.clone(),
        receiver_id: ping.sender_id.clone(),
        message_type: "__PONG__".to_string(),
        correlation_id: ping.correlation_id.clone(),
        headers,
        ..Default::default()
    }
}

// ─── LocalOnlyActorService ────────────────────────────────────────────────────

/// No-op `ActorService` used when no real service is available (tests, early startup).
///
/// All methods that require network access return an error with a clear message.
/// This allows `ActorRegistry` to hold a non-optional `Arc<dyn ActorService>` and
/// still be constructed in test contexts without a live gRPC service.
pub struct LocalOnlyActorService;

#[async_trait::async_trait]
impl ActorService for LocalOnlyActorService {
    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<ActorRef, Box<dyn std::error::Error + Send + Sync>> {
        let label = spec
            .identity
            .as_ref()
            .map(|i| i.name.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("(no name)");
        Err(format!(
            "LocalOnlyActorService: remote spawn not supported (actor '{}'). Inject a real ActorService.",
            label
        )
        .into())
    }

    async fn send(
        &self,
        _ctx: &RequestContext,
        actor_id: &str,
        _message: Message,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!(
            "LocalOnlyActorService: remote send not supported (actor '{}'). Inject a real ActorService.",
            actor_id
        )
        .into())
    }
}

mod remote_states;
pub use remote_states::{
    group_state_queries, inactive_actors, start_monitor_gc_task, ActorStateQuery,
    GrpcRemoteActorStates, RemoteActorStates, ACTOR_STATES_REQUEST_TIMEOUT,
    MAX_ACTOR_STATES_PER_REQUEST,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_ctrl_message_detects_double_underscore_prefix() {
        assert!(is_ctrl_message("__DOWN__"));
        assert!(is_ctrl_message("__EXIT__"));
        assert!(is_ctrl_message("__PING__"));
        assert!(is_ctrl_message("__PONG__"));
        assert!(is_ctrl_message("__INFO__"));
        assert!(is_ctrl_message("__CUSTOM__"));
    }

    #[test]
    fn test_is_ctrl_message_rejects_data_messages() {
        assert!(!is_ctrl_message("call"));
        assert!(!is_ctrl_message("cast"));
        assert!(!is_ctrl_message("timer"));
        assert!(!is_ctrl_message(""));
        assert!(!is_ctrl_message("_single_underscore"));
    }

    #[test]
    fn test_create_ping_message_fields() {
        let ping = create_ping_message("sender@node1", "target@node2");
        assert_eq!(ping.message_type, "__PING__");
        assert_eq!(ping.sender_id, "sender@node1");
        assert_eq!(ping.receiver_id, "target@node2");
        assert!(
            !ping.correlation_id.is_empty(),
            "correlation_id must be set"
        );
        assert_eq!(
            ping.headers.get("type").map(String::as_str),
            Some("__PING__")
        );
    }

    #[test]
    fn test_create_pong_message_mirrors_ping() {
        let ping = create_ping_message("sender@node1", "target@node2");
        let pong = create_pong_message(&ping);

        assert_eq!(pong.message_type, "__PONG__");
        assert_eq!(pong.sender_id, ping.receiver_id);
        assert_eq!(pong.receiver_id, ping.sender_id);
        assert_eq!(
            pong.correlation_id, ping.correlation_id,
            "correlation_id must be preserved"
        );
        assert_eq!(
            pong.headers.get("type").map(String::as_str),
            Some("__PONG__")
        );
    }

    #[test]
    fn test_ping_and_pong_are_ctrl_messages() {
        let ping = create_ping_message("a", "b");
        let pong = create_pong_message(&ping);
        assert!(is_ctrl_message(&ping.message_type));
        assert!(is_ctrl_message(&pong.message_type));
    }

    #[test]
    fn test_ctrl_msg_prefix_constant() {
        assert_eq!(CTRL_MSG_PREFIX, "__");
        assert!("__DOWN__".starts_with(CTRL_MSG_PREFIX));
    }

    pub(super) fn actor(name: &str, node: &str) -> ActorId {
        ActorId::new(name, "worker", "ns", node).unwrap()
    }

    pub(super) fn scope(tenant: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
    }

    #[tokio::test]
    async fn cleaning_up_a_terminated_actor_removes_it_as_target_and_as_watcher_only() {
        let monitor = ActorMonitor::new();
        let (a, b, c) = (actor("a", "n"), actor("b", "n"), actor("c", "n"));
        monitor.add_monitor(&b, &a, "a-watches-b".into(), scope("t1")).await;
        monitor.add_monitor(&c, &a, "a-watches-c".into(), scope("t1")).await;
        monitor.add_monitor(&c, &b, "b-watches-c".into(), scope("t1")).await;
        monitor.add_monitor(&a, &c, "c-watches-a".into(), scope("t1")).await;
        monitor.add_monitor(&a, &c, "other-tenant".into(), scope("t2")).await;

        monitor.cleanup_monitors_for_actor(&scope("t1"), &a).await;

        assert!(monitor.get_monitors(&scope("t1"), &a).await.is_empty(), "a as target");
        assert!(monitor.get_monitors(&scope("t1"), &b).await.is_empty(), "a no longer watches b");
        let on_c = monitor.get_monitors(&scope("t1"), &c).await;
        assert_eq!(on_c.len(), 1, "only b still watches c");
        assert_eq!(on_c[0].monitoring_actor_id, b);
        assert_eq!(monitor.get_monitors(&scope("t2"), &a).await.len(), 1, "other tenants are untouched");
    }

    #[tokio::test]
    async fn the_reverse_index_does_not_leak_after_demonitor_and_cleanup() {
        let monitor = ActorMonitor::new();
        let (a, b) = (actor("a", "n"), actor("b", "n"));
        monitor.add_monitor(&b, &a, "one".into(), scope("t1")).await;
        monitor.add_monitor(&b, &a, "two".into(), scope("t1")).await;

        monitor.remove_monitor(&scope("t1"), &b, "one").await;
        assert_eq!(monitor.indexed_watchers().await, 1, "a still watches b through the second monitor");
        monitor.remove_monitor(&scope("t1"), &b, "two").await;
        assert_eq!(monitor.indexed_watchers().await, 0);

        monitor.add_monitor(&b, &a, "three".into(), scope("t1")).await;
        monitor.cleanup_monitors_for_actor(&scope("t1"), &b).await;
        assert_eq!(monitor.indexed_watchers().await, 0, "removing the target drops its watchers' index entries");
    }

    #[tokio::test]
    async fn cleaning_up_links_updates_the_peers_of_the_actor_only() {
        let monitor = ActorMonitor::new();
        let (a, b, c) = (actor("a", "n"), actor("b", "n"), actor("c", "n"));
        monitor.add_link(&scope("t1"), &a, &b).await.unwrap();
        monitor.add_link(&scope("t1"), &b, &c).await.unwrap();
        monitor.add_link(&scope("t2"), &a, &b).await.unwrap();

        monitor.cleanup_links_for_actor(&scope("t1"), &a).await;

        assert!(monitor.get_links(&scope("t1"), &a).await.is_empty());
        assert_eq!(monitor.get_links(&scope("t1"), &b).await, vec![c.clone()]);
        assert_eq!(monitor.get_links(&scope("t1"), &c).await, vec![b.clone()]);
        assert_eq!(monitor.get_links(&scope("t2"), &b).await, vec![a], "other tenants are untouched");
    }
}
