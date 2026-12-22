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

//! Monitor and link state: who watches whom, and the messages sent when an actor ends.
//!
//! - A **monitor** is a one-way watch. When the watched actor ends for any reason, the watcher
//!   gets one `__DOWN__` message. Nothing else happens; the watcher decides what to do.
//! - A **link** is two-way. When either actor ends with an error, the other gets an `__EXIT__`
//!   message. Normal and shutdown exits do not travel over links (as in Erlang).
//!
//! Both notifications are ordinary mailbox messages (control messages, see [`CTRL_MSG_PREFIX`]),
//! not a separate signal channel. `ActorRegistry` owns one [`ActorMonitor`], delegates the
//! add/remove calls to it and runs the notification dispatch itself.
//!
//! Invariants:
//! - State is keyed by tenant and actor (`ScopedActorKey`), so tenants that reuse an actor id
//!   never see, watch or notify each other's actors.
//! - A monitor keeps the `RequestContext` of the call that created it and replays it when the
//!   `__DOWN__` is delivered, so tenant and namespace follow the same rules as other
//!   cross-node traffic.
//! - Every table is bounded (`MAX_*` constants) because watchers can be guest code or remote
//!   supervisors.
//!
//! Also here: builders for `__DOWN__`, `__EXIT__`, `__PING__` and `__PONG__` messages,
//! [`exit_reason_to_string`], a no-op [`LocalOnlyActorService`] for tests and early startup, and
//! the stale-monitor GC from `remote_states` ([`start_monitor_gc_task`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::actor_context::ActorService;
use crate::actor_registry::ScopedActorKey;
use crate::{ActorId, RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Message;
use plexspaces_service_traits::SpawnedActorRef;
use ulid::Ulid;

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

/// The most actors one watcher may monitor. A watcher is guest code or a remote supervisor, so
/// the table cannot be left to grow with what it asks for; 1,000 is far above a supervision
/// tree's fan-out.
pub const MAX_MONITORED_TARGETS_PER_WATCHER: usize = 1_000;

/// The most monitors one actor may carry, the other side of the same bound.
pub const MAX_WATCHERS_PER_TARGET: usize = 1_000;

/// The most links one actor may have, the same bound as the monitor caps.
pub const MAX_LINKS_PER_ACTOR: usize = 1_000;

const WATCHER_LIMIT_TEXT: &str = "the watcher monitors too many actors";
const TARGET_LIMIT_TEXT: &str = "too many monitors on the actor";
const SELF_LINK_TEXT: &str = "Cannot link actor to itself";
const LINK_LIMIT_TEXT: &str = "the actor has too many links";

/// Why a monitor is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MonitorError {
    /// The watcher monitors [`MAX_MONITORED_TARGETS_PER_WATCHER`] actors already.
    #[error("{}", WATCHER_LIMIT_TEXT)]
    WatcherLimit,
    /// The target carries [`MAX_WATCHERS_PER_TARGET`] monitors already.
    #[error("{}", TARGET_LIMIT_TEXT)]
    TargetLimit,
}

impl From<MonitorError> for crate::actor_registry::ActorRegistryError {
    fn from(error: MonitorError) -> Self {
        match error {
            MonitorError::WatcherLimit => Self::LimitReached(WATCHER_LIMIT_TEXT),
            MonitorError::TargetLimit => Self::LimitReached(TARGET_LIMIT_TEXT),
        }
    }
}

/// Why a link is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    /// An actor cannot be linked to itself.
    #[error("{}", SELF_LINK_TEXT)]
    SelfLink,
    /// One of the actors has [`MAX_LINKS_PER_ACTOR`] links already.
    #[error("{}", LINK_LIMIT_TEXT)]
    LimitReached,
}

impl From<LinkError> for crate::actor_registry::ActorRegistryError {
    fn from(error: LinkError) -> Self {
        match error {
            LinkError::SelfLink => Self::InvalidOperation(SELF_LINK_TEXT),
            LinkError::LimitReached => Self::LimitReached(LINK_LIMIT_TEXT),
        }
    }
}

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
    /// (tenant, local watcher) → the (target, monitor_ref) pairs of monitors it set on actors of
    /// other nodes; a `NotifyActorDown` DOWN is accepted only for one of them.
    /// Std mutex, never held across an await: closing a remote monitor call (take the announcement,
    /// record the monitor) is one sync step, so a cancelled task cannot leave it half done.
    outgoing: Arc<std::sync::Mutex<HashMap<ScopedActorKey, HashSet<(ActorId, String)>>>>,
    /// (tenant, local watcher) → monitors whose remote call is still running; each accepts at most
    /// one DOWN that overtakes its reply (the peer picks the reference; docs/security.md).
    /// Std mutex, never held across an await. Lock order: `outgoing` first.
    pending_outgoing:
        Arc<std::sync::Mutex<HashMap<ScopedActorKey, HashMap<ActorId, PendingMonitors>>>>,
}

/// The remote monitor calls of one (watcher, target) that have not returned yet.
#[derive(Default)]
struct PendingMonitors {
    /// Calls in flight.
    calls: usize,
    /// References answered by a DOWN before their call returned; never more than `calls`, so the
    /// announcements bound it.
    downed: Vec<String>,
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
            outgoing: Arc::new(std::sync::Mutex::new(HashMap::new())),
            pending_outgoing: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Locks the recorded outgoing monitors; a poisoned lock still holds consistent data (every
    /// critical section is a plain map update).
    fn lock_outgoing(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<ScopedActorKey, HashSet<(ActorId, String)>>> {
        self.outgoing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Announces a remote monitor call of `watcher_id` on `target_id` before it is made, so a DOWN
    /// that arrives before the reply is not lost. Counts against the same bound as a recorded
    /// monitor. Every call is closed with [`Self::finish_outgoing_monitor`] or
    /// [`Self::abandon_outgoing_monitor`].
    pub fn begin_outgoing_monitor(
        &self,
        ctx: &RequestContext,
        watcher_id: &ActorId,
        target_id: &ActorId,
    ) -> Result<(), MonitorError> {
        let key = ScopedActorKey::new(ctx, watcher_id);
        let outgoing = self.lock_outgoing();
        let mut pending = self
            .pending_outgoing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recorded = outgoing.get(&key).map_or(0, HashSet::len);
        let announced = pending
            .get(&key)
            .map_or(0, |targets| targets.values().map(|p| p.calls).sum());
        if recorded + announced >= MAX_MONITORED_TARGETS_PER_WATCHER {
            return Err(MonitorError::WatcherLimit);
        }
        pending
            .entry(key)
            .or_default()
            .entry(target_id.clone())
            .or_default()
            .calls += 1;
        Ok(())
    }

    /// Closes a call announced by [`Self::begin_outgoing_monitor`]: `monitor_ref` is the peer's
    /// reference when the call succeeded (recorded unless a DOWN already answered it), `None`
    /// when it failed (nothing is recorded).
    pub fn finish_outgoing_monitor(
        &self,
        ctx: &RequestContext,
        watcher_id: &ActorId,
        target_id: &ActorId,
        monitor_ref: Option<&str>,
    ) {
        let key = ScopedActorKey::new(ctx, watcher_id);
        let mut outgoing = self.lock_outgoing();
        let (announced, answered) = self.close_call(&key, target_id, monitor_ref);
        // Nothing is recorded for a call whose announcement is gone (the watcher stopped) or that
        // a DOWN already answered, whatever reference the reply carries.
        if let (Some(monitor_ref), true, false) = (monitor_ref, announced, answered) {
            outgoing
                .entry(key)
                .or_default()
                .insert((target_id.clone(), monitor_ref.to_string()));
        }
    }

    /// Closes a call announced by [`Self::begin_outgoing_monitor`] whose peer call failed, so
    /// nothing is recorded.
    pub fn abandon_outgoing_monitor(
        &self,
        ctx: &RequestContext,
        watcher_id: &ActorId,
        target_id: &ActorId,
    ) {
        self.close_call(&ScopedActorKey::new(ctx, watcher_id), target_id, None);
    }

    /// Takes one call out of the announcement of (`key`, `target_id`). Returns whether the
    /// announcement existed and whether a DOWN had answered this call: the one with the reply's
    /// reference, or else any DOWN beyond what the remaining calls can own.
    fn close_call(
        &self,
        key: &ScopedActorKey,
        target_id: &ActorId,
        monitor_ref: Option<&str>,
    ) -> (bool, bool) {
        let mut pending = self
            .pending_outgoing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut announced, mut answered) = (false, false);
        if let Some(targets) = pending.get_mut(key) {
            if let Some(entry) = targets.get_mut(target_id) {
                announced = true;
                entry.calls = entry.calls.saturating_sub(1);
                let index = monitor_ref
                    .and_then(|r| entry.downed.iter().position(|d| d == r))
                    .or_else(|| (entry.downed.len() > entry.calls).then(|| entry.downed.len() - 1));
                if let Some(index) = index {
                    entry.downed.swap_remove(index);
                    answered = true;
                }
                if entry.calls == 0 {
                    targets.remove(target_id);
                }
            }
            if targets.is_empty() {
                pending.remove(key);
            }
        }
        (announced, answered)
    }

    /// Removes the recorded monitor of a demonitor. It never touches the DOWN window: a
    /// demonitor names a reference the caller chose, which must not become an accepted DOWN.
    pub fn cancel_outgoing_monitor(
        &self,
        ctx: &RequestContext,
        watcher_id: &ActorId,
        target_id: &ActorId,
        monitor_ref: &str,
    ) {
        let key = ScopedActorKey::new(ctx, watcher_id);
        let mut outgoing = self.lock_outgoing();
        if let Some(entries) = outgoing.get_mut(&key) {
            entries.remove(&(target_id.clone(), monitor_ref.to_string()));
            if entries.is_empty() {
                outgoing.remove(&key);
            }
        }
    }

    /// Removes the recorded monitor and says whether it existed, so a DOWN is accepted once.
    /// While a call for the pair is still running, a DOWN is accepted once per running call and
    /// never twice with the same reference.
    pub fn forget_outgoing_monitor(
        &self,
        ctx: &RequestContext,
        watcher_id: &ActorId,
        target_id: &ActorId,
        monitor_ref: &str,
    ) -> bool {
        let key = ScopedActorKey::new(ctx, watcher_id);
        let mut outgoing = self.lock_outgoing();
        if let Some(entries) = outgoing.get_mut(&key) {
            let removed = entries.remove(&(target_id.clone(), monitor_ref.to_string()));
            if entries.is_empty() {
                outgoing.remove(&key);
            }
            if removed {
                return true;
            }
        }
        // A DOWN that overtook the reply of a monitor call still running for this pair.
        let mut pending = self
            .pending_outgoing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending
            .get_mut(&key)
            .and_then(|targets| targets.get_mut(target_id))
            .is_some_and(|entry| {
                let seen = entry.downed.iter().any(|r| r == monitor_ref);
                if seen || entry.downed.len() >= entry.calls {
                    return false;
                }
                entry.downed.push(monitor_ref.to_string());
                true
            })
    }

    /// Register a one-way watch: `monitor_id` will receive `__DOWN__` when
    /// `target_id` terminates. The watch lives in the tenant of `monitoring_context`.
    ///
    /// A watch with the same reference by the same watcher is registered once. The table is
    /// bounded by [`MAX_MONITORED_TARGETS_PER_WATCHER`] and [`MAX_WATCHERS_PER_TARGET`], so no
    /// caller can grow it without limit.
    pub async fn add_monitor(
        &self,
        target_id: &ActorId,
        monitor_id: &ActorId,
        monitor_ref: String,
        monitoring_context: RequestContext,
    ) -> Result<(), MonitorError> {
        let target = ScopedActorKey::new(&monitoring_context, target_id);
        let link = MonitorLink {
            monitor_ref: monitor_ref.clone(),
            monitoring_actor_id: monitor_id.clone(),
            monitoring_context,
        };
        let watcher = MonitorTable::watcher_key(&link);
        let mut table = self.monitors.write().await;
        let watchers = table.by_target.get(&target).map_or(&[][..], Vec::as_slice);
        if watchers
            .iter()
            .any(|l| l.monitor_ref == monitor_ref && l.monitoring_actor_id == *monitor_id)
        {
            return Ok(());
        }
        if watchers.len() >= MAX_WATCHERS_PER_TARGET {
            return Err(MonitorError::TargetLimit);
        }
        let watched = table.by_watcher.get(&watcher);
        if watched.is_some_and(|targets| {
            !targets.contains(&target) && targets.len() >= MAX_MONITORED_TARGETS_PER_WATCHER
        }) {
            return Err(MonitorError::WatcherLimit);
        }
        table
            .by_target
            .entry(target.clone())
            .or_default()
            .push(link);
        table.by_watcher.entry(watcher).or_default().insert(target);
        drop(table);
        tracing::debug!(
            target = %target_id,
            monitor = %monitor_id,
            monitor_ref = %monitor_ref,
            "Registered monitor"
        );
        Ok(())
    }

    /// Remove the monitor of the tenant of `ctx` that `watcher_id` set with `monitor_ref`; a
    /// watcher cannot cancel another actor's monitor, whatever reference it names.
    pub async fn remove_monitor(
        &self,
        ctx: &RequestContext,
        target_id: &ActorId,
        watcher_id: &ActorId,
        monitor_ref: &str,
    ) {
        let target = ScopedActorKey::new(ctx, target_id);
        let mut table = self.monitors.write().await;
        let Some(links) = table.by_target.get_mut(&target) else {
            return;
        };
        let (removed, kept): (Vec<_>, Vec<_>) =
            std::mem::take(links).into_iter().partition(|link| {
                link.monitor_ref == monitor_ref && link.monitoring_actor_id == *watcher_id
            });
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
    pub(crate) async fn remove_monitors_for_targets(
        &self,
        tenant_id: &str,
        target_ids: &[ActorId],
    ) {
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
        self.lock_outgoing().remove(&own);
        self.pending_outgoing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&own);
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

    /// Add a bidirectional link between two actors of the tenant of `ctx`, bounded by
    /// [`MAX_LINKS_PER_ACTOR`]. Returns whether this call added a link (`false`: it existed).
    pub async fn add_link(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<bool, LinkError> {
        if actor1_id == actor2_id {
            return Err(LinkError::SelfLink);
        }
        let mut links = self.links.write().await;
        let key1 = ScopedActorKey::new(ctx, actor1_id);
        let key2 = ScopedActorKey::new(ctx, actor2_id);
        let has =
            |links: &HashMap<ScopedActorKey, Vec<ActorId>>,
             key: &ScopedActorKey,
             peer: &ActorId| { links.get(key).is_some_and(|v| v.contains(peer)) };
        let full = |links: &HashMap<ScopedActorKey, Vec<ActorId>>, key: &ScopedActorKey| {
            links
                .get(key)
                .is_some_and(|v| v.len() >= MAX_LINKS_PER_ACTOR)
        };
        let add1 = !has(&links, &key1, actor2_id);
        let add2 = !has(&links, &key2, actor1_id);
        if (add1 && full(&links, &key1)) || (add2 && full(&links, &key2)) {
            return Err(LinkError::LimitReached);
        }
        if add1 {
            links.entry(key1).or_default().push(actor2_id.clone());
        }
        if add2 {
            links.entry(key2).or_default().push(actor1_id.clone());
        }
        tracing::debug!(actor1 = %actor1_id, actor2 = %actor2_id, "Linked actors");
        Ok(add1 || add2)
    }

    /// Remove the bidirectional link between two actors of the tenant of `ctx`. Returns whether
    /// a link existed.
    pub async fn remove_link(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> bool {
        let mut links = self.links.write().await;
        let mut removed = false;
        for (actor, peer) in [(actor1_id, actor2_id), (actor2_id, actor1_id)] {
            let key = ScopedActorKey::new(ctx, actor);
            if let Some(v) = links.get_mut(&key) {
                let before = v.len();
                v.retain(|id| id != peer);
                removed |= v.len() != before;
                if v.is_empty() {
                    links.remove(&key);
                }
            }
        }
        tracing::debug!(actor1 = %actor1_id, actor2 = %actor2_id, "Unlinked actors");
        removed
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
    ) -> Result<SpawnedActorRef, Box<dyn std::error::Error + Send + Sync>> {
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
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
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

    // The producers here and the mailbox's own parser live in two crates; a mailbox that
    // delivers their signals before queued data proves both sides use the same prefix.
    #[tokio::test]
    async fn control_messages_are_delivered_before_queued_data() {
        let terminated = actor("worker", "n");
        let down = create_down_message(&terminated, "ref-1", "normal");
        let exit = create_exit_message(terminated.to_string(), "boom");
        assert!(down.message_type.starts_with(CTRL_MSG_PREFIX));
        assert!(exit.message_type.starts_with(CTRL_MSG_PREFIX));

        let (mailbox, mut receiver) = plexspaces_channel::mailbox::Mailbox::new(
            plexspaces_channel::mailbox::mailbox_config_default(),
            "receiver@n".to_string(),
            String::new(),
            String::new(),
            None,
            None,
        )
        .await
        .unwrap();
        let data = Message {
            id: Ulid::new().to_string(),
            message_type: "call".to_string(),
            ..Default::default()
        };
        mailbox.enqueue(data).await.unwrap();
        mailbox.enqueue(down).await.unwrap();
        mailbox.enqueue(exit).await.unwrap();

        assert_eq!(receiver.dequeue().await.unwrap().message_type, "__DOWN__");
        assert_eq!(receiver.dequeue().await.unwrap().message_type, "__EXIT__");
        assert_eq!(receiver.dequeue().await.unwrap().message_type, "call");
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
        monitor
            .add_monitor(&b, &a, "a-watches-b".into(), scope("t1"))
            .await
            .unwrap();
        monitor
            .add_monitor(&c, &a, "a-watches-c".into(), scope("t1"))
            .await
            .unwrap();
        monitor
            .add_monitor(&c, &b, "b-watches-c".into(), scope("t1"))
            .await
            .unwrap();
        monitor
            .add_monitor(&a, &c, "c-watches-a".into(), scope("t1"))
            .await
            .unwrap();
        monitor
            .add_monitor(&a, &c, "other-tenant".into(), scope("t2"))
            .await
            .unwrap();

        monitor.cleanup_monitors_for_actor(&scope("t1"), &a).await;

        assert!(
            monitor.get_monitors(&scope("t1"), &a).await.is_empty(),
            "a as target"
        );
        assert!(
            monitor.get_monitors(&scope("t1"), &b).await.is_empty(),
            "a no longer watches b"
        );
        let on_c = monitor.get_monitors(&scope("t1"), &c).await;
        assert_eq!(on_c.len(), 1, "only b still watches c");
        assert_eq!(on_c[0].monitoring_actor_id, b);
        assert_eq!(
            monitor.get_monitors(&scope("t2"), &a).await.len(),
            1,
            "other tenants are untouched"
        );
    }

    #[tokio::test]
    async fn only_the_watcher_that_set_a_monitor_can_remove_it() {
        let monitor = ActorMonitor::new();
        let (a, b, c) = (actor("a", "n"), actor("b", "n"), actor("c", "n"));
        monitor
            .add_monitor(&b, &a, "one".into(), scope("t1"))
            .await
            .unwrap();

        monitor.remove_monitor(&scope("t1"), &b, &c, "one").await;
        assert_eq!(
            monitor.get_monitors(&scope("t1"), &b).await.len(),
            1,
            "c is not the watcher"
        );

        monitor.remove_monitor(&scope("t1"), &b, &a, "one").await;
        assert!(monitor.get_monitors(&scope("t1"), &b).await.is_empty());
    }

    #[tokio::test]
    async fn the_reverse_index_does_not_leak_after_demonitor_and_cleanup() {
        let monitor = ActorMonitor::new();
        let (a, b) = (actor("a", "n"), actor("b", "n"));
        monitor
            .add_monitor(&b, &a, "one".into(), scope("t1"))
            .await
            .unwrap();
        monitor
            .add_monitor(&b, &a, "two".into(), scope("t1"))
            .await
            .unwrap();

        monitor.remove_monitor(&scope("t1"), &b, &a, "one").await;
        assert_eq!(
            monitor.indexed_watchers().await,
            1,
            "a still watches b through the second monitor"
        );
        monitor.remove_monitor(&scope("t1"), &b, &a, "two").await;
        assert_eq!(monitor.indexed_watchers().await, 0);

        monitor
            .add_monitor(&b, &a, "three".into(), scope("t1"))
            .await
            .unwrap();
        monitor.cleanup_monitors_for_actor(&scope("t1"), &b).await;
        assert_eq!(
            monitor.indexed_watchers().await,
            0,
            "removing the target drops its watchers' index entries"
        );
    }

    #[tokio::test]
    async fn the_same_watch_is_registered_once() {
        let monitor = ActorMonitor::new();
        let (a, b) = (actor("a", "n"), actor("b", "n"));
        for _ in 0..3 {
            monitor
                .add_monitor(&b, &a, "one".into(), scope("t1"))
                .await
                .unwrap();
        }
        assert_eq!(monitor.get_monitors(&scope("t1"), &b).await.len(), 1);
    }

    #[tokio::test]
    async fn a_watcher_and_a_target_are_bounded() {
        let monitor = ActorMonitor::new();
        let watcher = actor("watcher", "n");
        for i in 0..MAX_MONITORED_TARGETS_PER_WATCHER {
            monitor
                .add_monitor(
                    &actor(&format!("t{i}"), "n"),
                    &watcher,
                    "r".into(),
                    scope("t1"),
                )
                .await
                .unwrap();
        }
        let refused = monitor
            .add_monitor(&actor("one-more", "n"), &watcher, "r".into(), scope("t1"))
            .await;
        assert_eq!(refused, Err(MonitorError::WatcherLimit));
        // A further watch on a target it already watches is not a new target.
        monitor
            .add_monitor(&actor("t0", "n"), &watcher, "r2".into(), scope("t1"))
            .await
            .unwrap();

        let target = actor("popular", "n");
        for i in 0..MAX_WATCHERS_PER_TARGET {
            monitor
                .add_monitor(
                    &target,
                    &actor(&format!("w{i}"), "n"),
                    "r".into(),
                    scope("t1"),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            monitor
                .add_monitor(&target, &actor("late", "n"), "r".into(), scope("t1"))
                .await,
            Err(MonitorError::TargetLimit)
        );
    }

    #[tokio::test]
    async fn an_outgoing_monitor_is_consumed_once_and_only_by_its_own_triple() {
        let monitor = ActorMonitor::new();
        let (watcher, target, other) = (actor("w", "n"), actor("t", "n"), actor("o", "n"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r1"));

        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &other, "r1"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r2"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t2"), &watcher, &target, "r1"));
        assert!(monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
    }

    /// A plain `#[test]`: announcing, closing and consuming a remote monitor never await, so no
    /// cancellation point can sit between taking the announcement and recording the monitor.
    #[test]
    fn announcing_closing_and_consuming_a_monitor_has_no_await_point() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "n"));

        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r1"));

        assert!(monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
    }

    #[tokio::test]
    async fn outgoing_monitors_are_bounded_per_watcher_and_dropped_with_the_watcher() {
        let monitor = ActorMonitor::new();
        let watcher = actor("w", "n");
        for i in 0..MAX_MONITORED_TARGETS_PER_WATCHER {
            let target = actor(&format!("t{i}"), "n");
            monitor
                .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
                .unwrap();
            monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r"));
        }
        assert_eq!(
            monitor.begin_outgoing_monitor(&scope("t1"), &watcher, &actor("more", "n")),
            Err(MonitorError::WatcherLimit)
        );

        monitor
            .cleanup_monitors_for_actor(&scope("t1"), &watcher)
            .await;
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &actor("more", "n"))
            .unwrap();
    }

    #[tokio::test]
    async fn a_second_down_with_the_same_reference_in_the_reply_window_is_refused() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "other"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        assert!(monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
    }

    #[tokio::test]
    async fn one_announced_call_accepts_one_overtaking_down_whatever_its_reference() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "other"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        assert!(monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "forged"));
        // The reply carries another reference, but the call was already answered by a DOWN.
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r2"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r2"));
    }

    #[tokio::test]
    async fn a_call_finishing_after_its_watcher_stopped_records_nothing() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "other"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        monitor
            .cleanup_monitors_for_actor(&scope("t1"), &watcher)
            .await;
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r1"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
        assert!(monitor.lock_outgoing().is_empty());
    }

    #[tokio::test]
    async fn cancelling_an_outgoing_monitor_removes_only_a_recorded_one_and_opens_no_down_window() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "other"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        // A call is running: a demonitor must not take the call's one DOWN slot.
        monitor.cancel_outgoing_monitor(&scope("t1"), &watcher, &target, "r9");
        assert!(
            monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"),
            "the slot is free"
        );
        assert!(
            !monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r2"),
            "and was one"
        );
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r1"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r1"));
        monitor.cancel_outgoing_monitor(&scope("t1"), &watcher, &target, "r1");
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
    }

    #[tokio::test]
    async fn an_abandoned_announcement_is_closed_without_recording() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "other"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        monitor.abandon_outgoing_monitor(&scope("t1"), &watcher, &target);
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
        assert!(monitor.pending_outgoing.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_window_of_one_pair_does_not_accept_a_down_of_another_pair() {
        let monitor = ActorMonitor::new();
        let (watcher, target, other) = (actor("w", "n"), actor("t", "other"), actor("o", "other"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &other, "r1"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &actor("w2", "n"), &target, "r1"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t2"), &watcher, &target, "r1"));
    }

    #[tokio::test]
    async fn the_downs_accepted_in_a_window_never_exceed_its_announced_calls() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "other"));
        for _ in 0..2 {
            monitor
                .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
                .unwrap();
        }
        let accepted = |reference: &'static str| {
            let (monitor, watcher, target) = (&monitor, &watcher, &target);
            async move { monitor.forget_outgoing_monitor(&scope("t1"), watcher, target, reference) }
        };
        assert!(accepted("a").await);
        assert!(accepted("b").await);
        assert!(!accepted("c").await);
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("a"));
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("b"));
        assert!(!accepted("a").await, "the window is closed with its calls");
    }

    #[tokio::test]
    async fn a_down_that_overtakes_the_monitor_reply_is_accepted_once_and_not_recorded() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "other"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        // The DOWN arrives before the call returns the reference.
        assert!(monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r1"));
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));
    }

    #[tokio::test]
    async fn a_failed_monitor_call_leaves_nothing_behind_and_a_finished_one_is_recorded() {
        let monitor = ActorMonitor::new();
        let (watcher, target) = (actor("w", "n"), actor("t", "other"));
        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, None);
        assert!(!monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r1"));

        monitor
            .begin_outgoing_monitor(&scope("t1"), &watcher, &target)
            .unwrap();
        monitor.finish_outgoing_monitor(&scope("t1"), &watcher, &target, Some("r2"));
        assert!(monitor.forget_outgoing_monitor(&scope("t1"), &watcher, &target, "r2"));
    }

    #[tokio::test]
    async fn announced_monitor_calls_count_against_the_watcher_bound() {
        let monitor = ActorMonitor::new();
        let watcher = actor("w", "n");
        for i in 0..MAX_MONITORED_TARGETS_PER_WATCHER {
            monitor
                .begin_outgoing_monitor(&scope("t1"), &watcher, &actor(&format!("t{i}"), "x"))
                .unwrap();
        }
        assert_eq!(
            monitor.begin_outgoing_monitor(&scope("t1"), &watcher, &actor("more", "x")),
            Err(MonitorError::WatcherLimit)
        );
    }

    #[tokio::test]
    async fn a_link_is_bounded_per_actor_and_reports_whether_it_was_added() {
        let monitor = ActorMonitor::new();
        let hub = actor("hub", "n");
        for i in 0..MAX_LINKS_PER_ACTOR {
            assert!(monitor
                .add_link(&scope("t1"), &hub, &actor(&format!("p{i}"), "n"))
                .await
                .unwrap());
        }
        assert!(!monitor
            .add_link(&scope("t1"), &hub, &actor("p0", "n"))
            .await
            .unwrap());
        assert_eq!(
            monitor
                .add_link(&scope("t1"), &hub, &actor("late", "n"))
                .await,
            Err(LinkError::LimitReached)
        );
        assert_eq!(
            monitor.add_link(&scope("t1"), &hub, &hub).await,
            Err(LinkError::SelfLink)
        );
        assert!(
            monitor
                .remove_link(&scope("t1"), &hub, &actor("p0", "n"))
                .await
        );
        assert!(
            !monitor
                .remove_link(&scope("t1"), &hub, &actor("p0", "n"))
                .await
        );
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
        assert_eq!(
            monitor.get_links(&scope("t2"), &b).await,
            vec![a],
            "other tenants are untouched"
        );
    }
}
