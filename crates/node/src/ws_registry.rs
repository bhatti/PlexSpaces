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

//! WebSocket session registry.
//!
//! # Purpose
//! Tracks every active WebSocket connection by `node_id`. The `WsTransportClient`
//! queries this registry to decide whether to route through an active WS session
//! or fall back to gRPC.
//!
//! # Concurrency
//! All state lives in one `DashMap` keyed by node id; every operation holds only the lock of
//! one shard, briefly, and none holds it across an await.
//!
//! # No Global State
//! `WsRegistry` is constructed in `Node::start()` and injected into all consumers
//! via `Arc<WsRegistry>`. There are no thread-locals or statics.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use plexspaces_common::reachability::ReachabilitySink;
use plexspaces_proto::events::v1::NodeReachableSource;
use plexspaces_proto::node::v1::NodeRole;
use tokio::sync::mpsc;

// ─────────────────────────────────────────────────────────────────────────────
// WsSession
// ─────────────────────────────────────────────────────────────────────────────

/// A single active WebSocket connection from a remote node; each field is documented below.
pub struct WsSession {
    /// The authenticated user (`sub`) that opened the session; `None` when authentication is
    /// off. Only the same user may replace the session (see [`WsRegistry::register_or_replace`]).
    pub user_id: Option<String>,
    /// How the node ends this session and learns that it left the registry.
    pub lifecycle: SessionLifecycle,
    /// The remote node's identifier.
    pub node_id: String,
    /// Identifies this connection (a ULID); distinguishes it from a later session that holds
    /// the same `node_id`.
    pub session_id: String,
    /// Channel for sending pre-encoded frames to the remote node's WebSocket connection.
    pub sender: mpsc::Sender<Vec<u8>>,
    /// Role of the remote node in the cluster.
    pub role: NodeRole,
    /// Tenant ID extracted from the JWT on upgrade.
    pub tenant_id: String,
    /// Monotonic timestamp of the WebSocket upgrade.
    pub connected_at: Instant,
    /// Updated on each heartbeat frame; used for stale-session GC.
    pub last_heartbeat: Instant,
}

/// Why the node asks a live session to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    /// The reaper saw no heartbeat within the timeout.
    Stale,
    /// The same user opened a new session with this node id.
    Replaced,
}

/// The end signal of a session and the notice that it left the registry.
///
/// The registry never removes a live session itself: it signals the session, whose handler
/// closes it through the ordered path and then calls [`WsRegistry::unregister`]
/// (docs/security.md, "Thin node registration").
pub struct SessionLifecycle {
    end: tokio::sync::watch::Sender<Option<SessionEnd>>,
    removed: Arc<tokio::sync::Notify>,
    slot: Arc<PermitSlot>,
    /// The slot of the session that is replacing this one; it inherits this slot on removal.
    successor: std::sync::Mutex<Option<Arc<PermitSlot>>>,
}

impl Default for SessionLifecycle {
    /// A lifecycle that holds no admission slot.
    fn default() -> Self {
        Self::with_slot(Arc::new(PermitSlot::detached()))
    }
}

impl SessionLifecycle {
    fn with_slot(slot: Arc<PermitSlot>) -> Self {
        Self {
            end: tokio::sync::watch::channel(None).0,
            removed: Arc::default(),
            slot,
            successor: std::sync::Mutex::default(),
        }
    }

    /// A lifecycle for the session that holds `permit`, so a replacement can inherit its slot.
    pub fn for_permit(permit: &SessionPermit) -> Self {
        Self::with_slot(Arc::clone(&permit.slot))
    }

    fn successor_state(&self) -> std::sync::MutexGuard<'_, Option<Arc<PermitSlot>>> {
        self.successor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The receiver the session handler watches for its end signal.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Option<SessionEnd>> {
        self.end.subscribe()
    }

    /// Whether the session was already asked to end.
    fn is_signalled(&self) -> bool {
        self.end.borrow().is_some()
    }

    /// Asks the session to end; the first reason wins.
    fn signal(&self, reason: SessionEnd) {
        self.end.send_if_modified(|current| {
            let first = current.is_none();
            if first {
                *current = Some(reason);
            }
            first
        });
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WsRegistry
// ─────────────────────────────────────────────────────────────────────────────

/// Removes one session's registry entry when dropped; see [`WsRegistry::entry_guard`].
pub struct SessionEntryGuard {
    registry: Arc<WsRegistry>,
    node_id: String,
    session_id: String,
}

impl Drop for SessionEntryGuard {
    fn drop(&mut self) {
        self.registry.release(&self.node_id, &self.session_id);
    }
}

/// The successor slot a replacer set on the session it replaces. Dropped (on timeout, on
/// cancellation, or once the old session is gone), it clears the successor only when it still is
/// the replacer's own slot.
struct SuccessorClaim<'a> {
    registry: &'a WsRegistry,
    node_id: &'a str,
    slot: Arc<PermitSlot>,
}

impl Drop for SuccessorClaim<'_> {
    fn drop(&mut self) {
        let Some(held) = self.registry.sessions.get(self.node_id) else {
            return;
        };
        let mut successor = held.lifecycle.successor_state();
        if successor
            .as_ref()
            .is_some_and(|own| Arc::ptr_eq(own, &self.slot))
        {
            successor.take();
        }
    }
}

/// The most a worker's metrics report may weigh once its parts are joined; a leader holds one per
/// worker, so the bound keeps a hostile or runaway worker from filling its memory.
pub const MAX_WORKER_METRICS_BYTES: usize = 8 * 1024 * 1024;

/// What became of one part of a worker's metrics report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsPart {
    /// Kept; more parts follow.
    Stored,
    /// The last part: the report replaced the previous one.
    Complete,
    /// Not kept: out of sequence, or from a session that is gone.
    Dropped,
    /// Not kept: the report passed [`MAX_WORKER_METRICS_BYTES`].
    TooLarge,
}

/// Registry of active WebSocket sessions, keyed by `node_id`.
///
/// # Purpose
/// `WsActorTransportClient` checks `is_connected(node_id)` before choosing
/// between WS and gRPC routing. The sender retrieved via `get_route` is used to
/// enqueue outbound frames for an active session.
///
/// # Concurrency
/// Uses a sharded `DashMap` (rejected: one `RwLock<HashMap>`, which every heartbeat would
/// contend on); operations take one shard lock and hold none across an await.
///
/// # Lifecycle
/// - Created once in `Node::start()` and shared via `Arc<WsRegistry>`.
/// - `register_or_replace()` is called by the WS upgrade handler after a successful handshake.
/// - `unregister()` is called when the socket is closed (normal or abnormal) and removes only
///   the entry of the closing session.
/// - `update_heartbeat()` is called when a heartbeat frame arrives.
pub struct WsRegistry {
    sessions: DashMap<String, WsSession>,
    /// The latest metrics report of each worker session: node id → (session id, Prometheus text).
    worker_metrics: DashMap<String, (String, String)>,
    /// The report being received, part by part: node id → (session id, next part, text so far).
    worker_metrics_partial: DashMap<String, (String, u32, String)>,
    limits: SessionLimits,
    admitted: std::sync::Mutex<Admitted>,
    /// Tells the event bus when a node connects or is lost. Set once at node start; a registry
    /// without one (most tests) publishes nothing.
    reachability: std::sync::OnceLock<ReachabilitySink>,
    /// The session this node opened to its leader (a thin node); it carries every send for a node
    /// without a session of its own, because the leader routes onward.
    upstream: std::sync::RwLock<Option<Upstream>>,
    /// Set on a thin worker: sends for other nodes belong on the upstream session, whether it is
    /// up or not.
    upstream_expected: std::sync::atomic::AtomicBool,
}

/// The outbound session to the leader.
#[derive(Clone)]
pub struct Upstream {
    /// The leader's node id; asks sent through the session are filed under it.
    pub node_id: String,
    /// Tenant of the session.
    pub tenant_id: String,
    /// Frames for the session writer.
    pub sender: mpsc::Sender<Vec<u8>>,
}

/// Where a send to a node goes: the session's sender, its tenant and the node whose session it
/// is (`peer`, the key the answer of an ask is filed under).
#[derive(Clone)]
pub struct Route {
    /// Frames for the session writer.
    pub sender: mpsc::Sender<Vec<u8>>,
    /// Tenant of the session, which a delivery is authorized against.
    pub tenant_id: String,
    /// What the answer of an ask is filed under: the session's own key ([`session_peer`]), so
    /// the cancel when that session ends cannot touch a successor holding the same node id; the
    /// leader's id on the upstream route.
    pub peer: String,
    /// The session this route leads into; `None` on the upstream route.
    pub session_id: Option<String>,
}

/// The key under which asks to a session are filed and cancelled: node id and session id.
pub fn session_peer(node_id: &str, session_id: &str) -> String {
    format!("{node_id}#{session_id}")
}

/// Default for `NodeConfig.max_thin_sessions_per_tenant` (0 selects it).
pub const DEFAULT_MAX_THIN_SESSIONS_PER_TENANT: usize = 256;
/// Default for `NodeConfig.max_thin_sessions` (0 selects it).
pub const DEFAULT_MAX_THIN_SESSIONS: usize = 4096;

/// Caps on concurrent `/ws` sessions, per tenant and for the node.
///
/// Decision: caps are checked at the upgrade, before the handshake, so a tenant cannot fill the
/// node table with sessions that never register. Rejected: no cap (docs/security.md, "Thin node
/// registration").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionLimits {
    /// Sessions one tenant may hold.
    pub per_tenant: usize,
    /// Sessions across all tenants.
    pub global: usize,
}

impl SessionLimits {
    /// The limits of the `NodeConfig` fields, where 0 selects the default.
    pub fn from_config(per_tenant: u32, global: u32) -> Self {
        let or_default = |value: u32, default: usize| {
            if value == 0 {
                default
            } else {
                value as usize
            }
        };
        Self {
            per_tenant: or_default(per_tenant, DEFAULT_MAX_THIN_SESSIONS_PER_TENANT),
            global: or_default(global, DEFAULT_MAX_THIN_SESSIONS),
        }
    }
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self::from_config(0, 0)
    }
}

/// Which cap refused an upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionRefusal {
    /// The tenant holds its maximum.
    TenantCap,
    /// The node holds its maximum.
    GlobalCap,
}

/// The result of [`WsRegistry::register_or_replace`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registration {
    /// The session holds its node id.
    Registered,
    /// Another session, or another user's, holds the node id (or did not end in time).
    IdHeld,
    /// The session replaced nothing and the named cap is full.
    DoesNotFitCaps(AdmissionRefusal),
}

#[derive(Default)]
struct Admitted {
    total: usize,
    per_tenant: std::collections::HashMap<String, usize>,
    per_user: std::collections::HashMap<(String, String), UserSlots>,
}

/// The slots one user holds in one tenant.
#[derive(Default)]
struct UserSlots {
    /// Counted slots of the user.
    held: usize,
    /// Provisional slots of the user that are not yet settled.
    provisional: usize,
}

impl Admitted {
    fn refusal(&self, tenant_id: &str, limits: SessionLimits) -> Option<AdmissionRefusal> {
        if self.per_tenant.get(tenant_id).copied().unwrap_or(0) >= limits.per_tenant {
            Some(AdmissionRefusal::TenantCap)
        } else if self.total >= limits.global {
            Some(AdmissionRefusal::GlobalCap)
        } else {
            None
        }
    }

    fn user_key(slot: &PermitSlot) -> Option<(String, String)> {
        slot.user_id
            .clone()
            .map(|user| (slot.tenant_id.clone(), user))
    }

    fn count(&mut self, slot: &PermitSlot) {
        slot.counted.store(true, Ordering::SeqCst);
        self.total += 1;
        *self.per_tenant.entry(slot.tenant_id.clone()).or_default() += 1;
        if let Some(key) = Self::user_key(slot) {
            self.per_user.entry(key).or_default().held += 1;
        }
    }

    fn uncount(&mut self, slot: &PermitSlot) {
        slot.counted.store(false, Ordering::SeqCst);
        self.total = self.total.saturating_sub(1);
        if let Some(count) = self.per_tenant.get_mut(&slot.tenant_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.per_tenant.remove(&slot.tenant_id);
            }
        }
        if let Some(key) = Self::user_key(slot) {
            if let Some(slots) = self.per_user.get_mut(&key) {
                slots.held = slots.held.saturating_sub(1);
            }
            self.forget_idle_user(&key);
        }
    }

    /// Ends the provisional state of `slot`, if it is still provisional.
    fn settle(&mut self, slot: &PermitSlot) {
        if !slot.provisional.swap(false, Ordering::SeqCst) {
            return;
        }
        if let Some(key) = Self::user_key(slot) {
            if let Some(slots) = self.per_user.get_mut(&key) {
                slots.provisional = slots.provisional.saturating_sub(1);
            }
            self.forget_idle_user(&key);
        }
    }

    fn forget_idle_user(&mut self, key: &(String, String)) {
        if self
            .per_user
            .get(key)
            .is_some_and(|s| s.held == 0 && s.provisional == 0)
        {
            self.per_user.remove(key);
        }
    }
}

/// The admission state of one session, shared by its [`SessionPermit`] and its
/// [`SessionLifecycle`]. `counted` changes only under the registry's admission lock.
struct PermitSlot {
    tenant_id: String,
    /// The verified user; none when authentication is off.
    user_id: Option<String>,
    /// Admitted over a cap as the possible replacement of a session of the same user: it counts
    /// nothing until it inherits that session's slot or settles within the caps, then it is no
    /// longer provisional. Changes only under the registry's admission lock.
    provisional: AtomicBool,
    counted: AtomicBool,
}

impl PermitSlot {
    /// A slot that was never admitted and counts nothing.
    fn detached() -> Self {
        Self {
            tenant_id: String::new(),
            user_id: None,
            provisional: AtomicBool::new(false),
            counted: AtomicBool::new(false),
        }
    }
}

/// One admitted session slot; the slot is freed when this drops.
pub struct SessionPermit {
    registry: Arc<WsRegistry>,
    slot: Arc<PermitSlot>,
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        let mut admitted = self.registry.admitted_state();
        if self.slot.counted.load(Ordering::SeqCst) {
            admitted.uncount(&self.slot);
        }
        admitted.settle(&self.slot);
    }
}

impl WsRegistry {
    /// Create an empty registry with the default session limits.
    pub fn new() -> Self {
        Self::with_limits(SessionLimits::default())
    }

    /// Create an empty registry that admits at most `limits` sessions.
    pub fn with_limits(limits: SessionLimits) -> Self {
        Self {
            sessions: DashMap::new(),
            worker_metrics: DashMap::new(),
            worker_metrics_partial: DashMap::new(),
            limits,
            admitted: std::sync::Mutex::default(),
            reachability: std::sync::OnceLock::new(),
            upstream: std::sync::RwLock::new(None),
            upstream_expected: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Marks this registry as a thin worker's: it reaches other nodes only through the upstream
    /// session, so a send while that session is down is unavailable, not a gRPC attempt.
    pub fn expect_upstream(&self) {
        self.upstream_expected
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether [`Self::expect_upstream`] was called.
    pub fn upstream_expected(&self) -> bool {
        self.upstream_expected
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Routes sends for nodes without a session through `upstream` until [`Self::clear_upstream`].
    pub fn set_upstream(&self, upstream: Upstream) {
        *self.upstream.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(upstream);
    }

    /// Ends the upstream route (the session to the leader is gone).
    pub fn clear_upstream(&self) {
        *self.upstream.write().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Publish node (un)reachability through `sink` from now on. Only the first call takes effect.
    pub fn set_reachability(&self, sink: ReachabilitySink) {
        let _ = self.reachability.set(sink);
    }

    fn admitted_state(&self) -> std::sync::MutexGuard<'_, Admitted> {
        self.admitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Takes a session slot for `tenant_id`, or says which cap refused it.
    /// Decision: at a cap, a user who holds a session gets an uncounted provisional slot; a
    /// replace inherits the old slot, anything else must fit. Rejected: refusing at the cap, or
    /// counting both sessions. docs/security.md, "Thin node registration".
    pub fn admit(
        self: &Arc<Self>,
        tenant_id: &str,
        user_id: Option<&str>,
    ) -> Result<SessionPermit, AdmissionRefusal> {
        let mut admitted = self.admitted_state();
        let provisional = match admitted.refusal(tenant_id, self.limits) {
            None => false,
            Some(refusal) => {
                let key = user_id.map(|user| (tenant_id.to_string(), user.to_string()));
                let slots = key
                    .as_ref()
                    .and_then(|key| admitted.per_user.get_mut(key))
                    .filter(|slots| slots.held > slots.provisional)
                    .ok_or(refusal)?;
                slots.provisional += 1;
                true
            }
        };
        let slot = Arc::new(PermitSlot {
            tenant_id: tenant_id.to_string(),
            user_id: user_id.map(str::to_string),
            provisional: AtomicBool::new(provisional),
            counted: AtomicBool::new(false),
        });
        if !provisional {
            admitted.count(&slot);
        }
        Ok(SessionPermit {
            registry: Arc::clone(self),
            slot,
        })
    }

    /// Moves the counted slot of `from` to `to` (same tenant and user), so the totals stay put.
    fn transfer_slot(&self, from: &PermitSlot, to: &PermitSlot) {
        let mut admitted = self.admitted_state();
        if from.counted.load(Ordering::SeqCst) && !to.counted.load(Ordering::SeqCst) {
            from.counted.store(false, Ordering::SeqCst);
            to.counted.store(true, Ordering::SeqCst);
            admitted.settle(to);
        }
    }

    /// Counts a provisional slot that replaced nothing if it fits the caps, else names the cap.
    fn settle_slot(&self, slot: &PermitSlot) -> Result<(), AdmissionRefusal> {
        let mut admitted = self.admitted_state();
        if !slot.provisional.load(Ordering::SeqCst) || slot.counted.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(refusal) = admitted.refusal(&slot.tenant_id, self.limits) {
            return Err(refusal);
        }
        admitted.count(slot);
        admitted.settle(slot);
        Ok(())
    }

    /// Remove the session of `node_id` when it is the session `session_id` and return whether
    /// it was removed. A session that ended after its id was taken over by a newer one leaves
    /// the newer one in place.
    pub async fn unregister(&self, node_id: &str, session_id: &str) -> bool {
        self.release(node_id, session_id)
    }

    /// The removal behind [`unregister`](Self::unregister), without an await point so a `Drop`
    /// can run it.
    fn release(&self, node_id: &str, session_id: &str) -> bool {
        self.worker_metrics
            .remove_if(node_id, |_, (session, _)| session == session_id);
        self.worker_metrics_partial
            .remove_if(node_id, |_, (session, _, _)| session == session_id);
        let removed = self
            .sessions
            .remove_if(node_id, |_, session| session.session_id == session_id);
        match removed {
            Some((_, session)) => {
                let successor = session.lifecycle.successor_state().take();
                let replaced = successor.is_some();
                if let Some(successor) = successor {
                    self.transfer_slot(&session.lifecycle.slot, &successor);
                }
                session.lifecycle.removed.notify_waiters();
                // A replaced session is not a lost node: its successor registers right after.
                // This is also the one place the stale-session reaper's sessions end up, since
                // the reaper only signals them.
                if !replaced {
                    if let Some(sink) = self.reachability.get() {
                        sink.unreachable(node_id);
                    }
                }
                true
            }
            None => false,
        }
    }

    /// Takes one part of a worker's metrics report. Part 0 starts a report, and the part marked
    /// `last` completes it: only then does it replace the session's previous report, so a report
    /// cut short never does. A part out of sequence, a report over [`MAX_WORKER_METRICS_BYTES`],
    /// or a session that is not the registered one (it ended, or a newer one took the id) drops
    /// what was gathered. Returns what became of the part.
    pub fn record_worker_metrics(
        &self,
        node_id: &str,
        session_id: &str,
        part: u32,
        last: bool,
        text: String,
    ) -> MetricsPart {
        if !self
            .sessions
            .get(node_id)
            .is_some_and(|s| s.session_id == session_id)
        {
            return MetricsPart::Dropped;
        }
        let mut buffer = if part == 0 {
            String::new()
        } else {
            match self.worker_metrics_partial.remove(node_id) {
                Some((_, (session, next, buffer))) if session == session_id && part == next => {
                    buffer
                }
                _ => return MetricsPart::Dropped,
            }
        };
        if buffer.len() + text.len() > MAX_WORKER_METRICS_BYTES {
            self.worker_metrics_partial.remove(node_id);
            return MetricsPart::TooLarge;
        }
        buffer.push_str(&text);
        if last {
            self.worker_metrics
                .insert(node_id.to_string(), (session_id.to_string(), buffer));
            MetricsPart::Complete
        } else {
            self.worker_metrics_partial
                .insert(node_id.to_string(), (session_id.to_string(), part + 1, buffer));
            MetricsPart::Stored
        }
    }

    /// The latest report of every connected worker: `(node id, Prometheus text)`.
    pub fn worker_metrics(&self) -> Vec<(String, String)> {
        self.worker_metrics
            .iter()
            .map(|e| (e.key().clone(), e.value().1.clone()))
            .collect()
    }

    /// Registers `session` unless its id is held (one atomic `entry`, so one concurrent upgrade
    /// wins). A session of the SAME authenticated user is ended first and awaited up to `wait`;
    /// others, and any session with auth off, are never replaced. The outcome says which of
    /// the two refusals applies: the id is held, or the session does not fit the caps.
    pub async fn register_or_replace(&self, session: WsSession, wait: Duration) -> Registration {
        let node_id = session.node_id.clone();
        loop {
            let (old_session_id, removed) = match self.sessions.entry(node_id.clone()) {
                Entry::Vacant(slot) => {
                    if let Err(refusal) = self.settle_slot(&session.lifecycle.slot) {
                        return Registration::DoesNotFitCaps(refusal);
                    }
                    slot.insert(session);
                    // After the insert is visible, so a woken relay finds the route.
                    if let Some(sink) = self.reachability.get() {
                        sink.reachable(
                            &node_id,
                            NodeReachableSource::NodeReachableSourceWebsocketConnect,
                        );
                    }
                    return Registration::Registered;
                }
                Entry::Occupied(held) => {
                    let held = held.get();
                    let same_user = held.tenant_id == session.tenant_id
                        && matches!(
                            (&held.user_id, &session.user_id),
                            (Some(old), Some(new)) if old == new
                        );
                    if !same_user {
                        return Registration::IdHeld;
                    }
                    *held.lifecycle.successor_state() = Some(Arc::clone(&session.lifecycle.slot));
                    held.lifecycle.signal(SessionEnd::Replaced);
                    (held.session_id.clone(), held.lifecycle.removed.clone())
                }
            };
            // Decision: the claim clears only this replacer's own successor, on timeout and on
            // cancellation alike; another concurrent replacer may have overwritten it
            // (docs/detailed-design.md, WebSocket sessions).
            let _claim = SuccessorClaim {
                registry: self,
                node_id: &node_id,
                slot: Arc::clone(&session.lifecycle.slot),
            };
            // Subscribe before the last check so a removal in between is not missed.
            let removed_signal = removed.notified();
            tokio::pin!(removed_signal);
            removed_signal.as_mut().enable();
            let still_held = self
                .sessions
                .get(&node_id)
                .is_some_and(|held| held.session_id == old_session_id);
            if still_held && tokio::time::timeout(wait, removed_signal).await.is_err() {
                return Registration::IdHeld;
            }
        }
    }

    /// A guard that frees the entry `(node_id, session_id)` when dropped, so a session task that
    /// panics or is aborted cannot leave its id taken. A no-op once the entry is gone.
    pub fn entry_guard(self: &Arc<Self>, node_id: &str, session_id: &str) -> SessionEntryGuard {
        SessionEntryGuard {
            registry: Arc::clone(self),
            node_id: node_id.to_string(),
            session_id: session_id.to_string(),
        }
    }

    /// Return the route to `node_id`: its own session, else the upstream session to the leader.
    /// Sender and tenant are read together so a delivery is authorized against the session it is
    /// sent through. A session asked to
    /// end is not routable: it holds the id until its close finishes, and an ask sent to it
    /// would outlive the cancellation of the asks of that id.
    pub async fn get_route(&self, node_id: &str) -> Option<Route> {
        let direct = self
            .sessions
            .get(node_id)
            .filter(|s| !s.lifecycle.is_signalled())
            .map(|s| Route {
                sender: s.sender.clone(),
                tenant_id: s.tenant_id.clone(),
                peer: session_peer(node_id, &s.session_id),
                session_id: Some(s.session_id.clone()),
            });
        direct.or_else(|| {
            let upstream = self.upstream.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            upstream.as_ref().map(|up| Route {
                sender: up.sender.clone(),
                tenant_id: up.tenant_id.clone(),
                peer: up.node_id.clone(),
                session_id: None,
            })
        })
    }

    /// Whether `route` still leads into a live session: its session is still registered (and not
    /// asked to end), or, for the upstream route, the upstream is still set. A caller that filed
    /// an ask under `route.peer` checks this afterwards: the end of a session removes it before it
    /// cancels its asks, so an ask that sees the route gone was either cancelled or must fail now.
    pub fn still_routes(&self, route: &Route, node_id: &str) -> bool {
        match &route.session_id {
            Some(session_id) => self
                .sessions
                .get(node_id)
                .is_some_and(|s| &s.session_id == session_id && !s.lifecycle.is_signalled()),
            None => self
                .upstream
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some(),
        }
    }

    /// Return `true` if `node_id` has an active WS session.
    pub async fn is_connected(&self, node_id: &str) -> bool {
        self.sessions.contains_key(node_id)
    }

    /// Return all node IDs connected with `NODE_ROLE_THIN`.
    pub async fn list_thin_nodes(&self) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|e| e.value().role == NodeRole::NodeRoleThin)
            .map(|e| e.key().clone())
            .collect()
    }

    /// Return all connected node IDs regardless of role.
    pub async fn list_all_nodes(&self) -> Vec<String> {
        self.sessions.iter().map(|e| e.key().clone()).collect()
    }

    /// Updates the heartbeat of the session `session_id` of `node_id`; a session that no longer
    /// holds the id (replaced, removed) is left alone. Returns whether it was updated.
    pub async fn update_heartbeat(&self, node_id: &str, session_id: &str) -> bool {
        match self.sessions.get_mut(node_id) {
            Some(mut session) if session.session_id == session_id => {
                session.last_heartbeat = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// Return the current session count.
    pub async fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Signal every session whose `last_heartbeat` is older than `stale_timeout` to end.
    ///
    /// The entries stay: each session's handler closes it (close frame 1008) and removes it
    /// through [`unregister`](Self::unregister) after the ordered cleanup, so a reconnect can
    /// never be unregistered by the old session's close. A session already signalled is skipped
    /// until it leaves, so it is counted and logged once. Returns the node IDs signalled.
    pub fn scan_and_reap_stale(&self, stale_timeout: Duration) -> Vec<String> {
        let stale: Vec<String> = self
            .sessions
            .iter()
            .filter(|e| {
                e.value().last_heartbeat.elapsed() > stale_timeout
                    && !e.value().lifecycle.is_signalled()
            })
            .map(|e| {
                e.value().lifecycle.signal(SessionEnd::Stale);
                e.key().clone()
            })
            .collect();

        for node_id in &stale {
            metrics::counter!("plexspaces_ws_stale_sessions_reaped_total").increment(1);
            tracing::warn!(node_id = %node_id, "Ending stale WS session (no heartbeat within timeout)");
        }
        stale
    }

    /// Spawn a background task that periodically reaps stale sessions.
    ///
    /// `stale_timeout` is 3 heartbeat intervals; a session past it is a half-open connection and
    /// is ended. The scan runs every 60 seconds.
    pub fn start_reaper(
        registry: Arc<WsRegistry>,
        stale_timeout: Duration,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let scan_interval = Duration::from_secs(60);
            loop {
                tokio::time::sleep(scan_interval).await;
                registry.scan_and_reap_stale(stale_timeout);
            }
        })
    }

    /// Spawn the reaper and detach it, logging an error if it ever exits unexpectedly.
    ///
    /// A panic inside the reaper is logged and does not crash the node.
    pub fn spawn_reaper(registry: Arc<WsRegistry>, stale_timeout: Duration) {
        let handle = Self::start_reaper(registry, stale_timeout);
        tokio::spawn(async move {
            if let Err(e) = handle.await {
                tracing::error!(error = %e, "WS session reaper task exited unexpectedly");
            }
        });
    }
}

impl Default for WsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// Each method below delegates to the identically-named inherent method.
// Rust resolves `self.method()` to the inherent impl first (not this trait),
// so there is no recursion. Adding a default method to WsRegistryTrait with
// the same name as an inherent method would silently shadow it — avoid that.
#[async_trait::async_trait]
impl plexspaces_actor::WsRegistryTrait for WsRegistry {
    async fn list_thin_nodes(&self) -> Vec<String> {
        self.list_thin_nodes().await
    }

    async fn list_all_nodes(&self) -> Vec<String> {
        self.list_all_nodes().await
    }

    async fn is_connected(&self, node_id: &str) -> bool {
        self.is_connected(node_id).await
    }

    async fn session_count(&self) -> usize {
        self.session_count().await
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::Registration::{DoesNotFitCaps, IdHeld, Registered};
    use super::*;
    use plexspaces_proto::node::v1::NodeRole;
    use tokio::sync::mpsc;

    fn make_session(node_id: &str, role: NodeRole) -> (WsSession, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel(16);
        let session = WsSession {
            user_id: None,
            lifecycle: SessionLifecycle::default(),
            node_id: node_id.to_string(),
            session_id: format!("session-of-{node_id}"),
            sender: tx,
            role,
            tenant_id: "tenant-1".to_string(),
            connected_at: Instant::now(),
            last_heartbeat: Instant::now(),
        };
        (session, rx)
    }

    #[tokio::test]
    async fn a_worker_report_replaces_the_previous_one_only_when_its_last_part_arrives() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("w", NodeRole::NodeRoleThin);
        let sid = session.session_id.clone();
        registry.register_or_replace(session, Duration::ZERO).await;

        assert_eq!(registry.record_worker_metrics("w", &sid, 0, true, "old 1\n".into()), MetricsPart::Complete);
        assert_eq!(registry.record_worker_metrics("w", &sid, 0, false, "new 1\n".into()), MetricsPart::Stored);
        assert_eq!(registry.worker_metrics(), [("w".to_string(), "old 1\n".to_string())], "half a report changes nothing");
        assert_eq!(registry.record_worker_metrics("w", &sid, 1, true, "new 2\n".into()), MetricsPart::Complete);
        assert_eq!(registry.worker_metrics(), [("w".to_string(), "new 1\nnew 2\n".to_string())]);
    }

    #[tokio::test]
    async fn a_worker_report_part_out_of_sequence_or_from_a_gone_session_is_dropped() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("w", NodeRole::NodeRoleThin);
        let sid = session.session_id.clone();
        registry.register_or_replace(session, Duration::ZERO).await;

        assert_eq!(registry.record_worker_metrics("w", &sid, 1, true, "x 1\n".into()), MetricsPart::Dropped, "no part 0 first");
        assert_eq!(registry.record_worker_metrics("w", &sid, 0, false, "a 1\n".into()), MetricsPart::Stored);
        assert_eq!(registry.record_worker_metrics("w", &sid, 2, true, "c 1\n".into()), MetricsPart::Dropped, "part 1 was lost");
        assert_eq!(registry.record_worker_metrics("w", "other-session", 0, true, "x 1\n".into()), MetricsPart::Dropped);
        assert!(registry.worker_metrics().is_empty());

        assert_eq!(registry.record_worker_metrics("w", &sid, 0, true, "a 1\n".into()), MetricsPart::Complete);
        registry.unregister("w", &sid).await;
        assert!(registry.worker_metrics().is_empty(), "a report does not outlive its session");
    }

    #[tokio::test]
    async fn a_worker_report_over_the_cap_is_refused() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("w", NodeRole::NodeRoleThin);
        let sid = session.session_id.clone();
        registry.register_or_replace(session, Duration::ZERO).await;
        let big = "m 1\n".repeat(MAX_WORKER_METRICS_BYTES / 4);
        assert_eq!(registry.record_worker_metrics("w", &sid, 0, false, big.clone()), MetricsPart::Stored);
        assert_eq!(registry.record_worker_metrics("w", &sid, 1, true, big), MetricsPart::TooLarge);
        assert!(registry.worker_metrics().is_empty());
    }

    #[tokio::test]
    async fn a_route_stops_routing_once_its_session_is_unregistered_and_never_for_its_successor() {
        let registry = WsRegistry::new();
        let (first, _rx1) = make_session("n", NodeRole::NodeRoleThin);
        let first_sid = first.session_id.clone();
        registry.register_or_replace(first, Duration::ZERO).await;
        let route = registry.get_route("n").await.unwrap();
        assert!(registry.still_routes(&route, "n"));

        registry.unregister("n", &first_sid).await;
        assert!(!registry.still_routes(&route, "n"), "an ask filed now must fail");

        let (mut second, _rx2) = make_session("n", NodeRole::NodeRoleThin);
        second.session_id = "second".to_string();
        registry.register_or_replace(second, Duration::ZERO).await;
        assert!(!registry.still_routes(&route, "n"), "the old route does not lead into the new session");
        assert_ne!(registry.get_route("n").await.unwrap().peer, route.peer, "asks of the two sessions are filed apart");
    }

    #[tokio::test]
    async fn test_register_and_is_connected() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-a", NodeRole::NodeRoleThin);

        assert!(!registry.is_connected("node-a").await);
        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registered
        );
        assert!(registry.is_connected("node-a").await);
    }

    #[tokio::test]
    async fn test_unregister_removes_session() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-b", NodeRole::NodeRoleFull);

        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registered
        );
        assert!(registry.is_connected("node-b").await);

        assert!(registry.unregister("node-b", "session-of-node-b").await);
        assert!(!registry.is_connected("node-b").await);
    }

    #[tokio::test]
    async fn an_ended_session_does_not_remove_the_session_that_holds_the_id_now() {
        let registry = WsRegistry::new();
        let (first, _rx1) = make_session("node-x", NodeRole::NodeRoleThin);
        let (mut second, _rx2) = make_session("node-x", NodeRole::NodeRoleThin);
        second.session_id = "second".to_string();

        assert_eq!(
            registry.register_or_replace(first, Duration::ZERO).await,
            Registered
        );
        assert!(registry.unregister("node-x", "session-of-node-x").await);
        assert_eq!(
            registry.register_or_replace(second, Duration::ZERO).await,
            Registered
        );

        assert!(!registry.unregister("node-x", "session-of-node-x").await);
        assert!(
            registry.is_connected("node-x").await,
            "the newer session stays"
        );
        assert!(registry.unregister("node-x", "second").await);
        assert!(
            !registry.unregister("node-x", "second").await,
            "second removal is a no-op"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn of_concurrent_registrations_of_one_id_exactly_one_wins() {
        let registry = Arc::new(WsRegistry::new());
        let mut attempts = Vec::new();
        for n in 0..16 {
            let registry = registry.clone();
            attempts.push(tokio::spawn(async move {
                let (mut session, rx) = make_session("contended", NodeRole::NodeRoleThin);
                session.session_id = format!("session-{n}");
                (
                    registry.register_or_replace(session, Duration::ZERO).await,
                    rx,
                )
            }));
        }
        let mut winners = 0;
        for attempt in attempts {
            let (won, _rx) = attempt.await.unwrap();
            winners += usize::from(won == Registered);
        }
        assert_eq!(winners, 1);
        assert_eq!(registry.session_count().await, 1);
    }

    #[tokio::test]
    async fn test_get_route_returns_sender_and_tenant() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-c", NodeRole::NodeRoleThin);

        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registered
        );
        let route = registry.get_route("node-c").await;
        assert_eq!(
            route.map(|route| route.tenant_id),
            Some("tenant-1".to_string())
        );
        assert!(registry.get_route("node-nonexistent").await.is_none());
    }

    #[tokio::test]
    async fn the_upstream_route_serves_nodes_without_a_session_and_a_session_wins() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-c", NodeRole::NodeRoleThin);
        registry.register_or_replace(session, Duration::ZERO).await;
        let (tx, _upstream_rx) = mpsc::channel(1);
        registry.set_upstream(Upstream {
            node_id: "leader".into(),
            tenant_id: "tenant-9".into(),
            sender: tx,
        });

        let direct = registry.get_route("node-c").await.unwrap();
        let via_leader = registry.get_route("node-elsewhere").await.unwrap();

        assert_eq!(
            (direct.peer.as_str(), direct.tenant_id.as_str()),
            ("node-c#session-of-node-c", "tenant-1")
        );
        assert_eq!(
            (via_leader.peer.as_str(), via_leader.tenant_id.as_str()),
            ("leader", "tenant-9"),
            "the ask is filed under the leader, whose session carries the answer"
        );

        registry.clear_upstream();
        assert!(registry.get_route("node-elsewhere").await.is_none());
    }

    #[tokio::test]
    async fn a_session_asked_to_end_is_not_routable_while_it_still_holds_the_id() {
        let registry = WsRegistry::new();
        let (mut session, _rx) = make_session("node-c", NodeRole::NodeRoleThin);
        session.last_heartbeat = Instant::now() - Duration::from_secs(600);
        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registered
        );
        assert!(registry.get_route("node-c").await.is_some());

        registry.scan_and_reap_stale(Duration::from_secs(30));

        assert!(
            registry.is_connected("node-c").await,
            "the session still holds the id"
        );
        assert!(registry.get_route("node-c").await.is_none());
    }

    #[tokio::test]
    async fn test_list_thin_nodes_filters_by_role() {
        let registry = WsRegistry::new();
        let (thin1, _) = make_session("thin-1", NodeRole::NodeRoleThin);
        let (thin2, _) = make_session("thin-2", NodeRole::NodeRoleThin);
        let (full1, _) = make_session("full-1", NodeRole::NodeRoleFull);

        assert_eq!(
            registry.register_or_replace(thin1, Duration::ZERO).await,
            Registered
        );
        assert_eq!(
            registry.register_or_replace(thin2, Duration::ZERO).await,
            Registered
        );
        assert_eq!(
            registry.register_or_replace(full1, Duration::ZERO).await,
            Registered
        );

        let mut thin_nodes = registry.list_thin_nodes().await;
        thin_nodes.sort();
        assert_eq!(thin_nodes, vec!["thin-1", "thin-2"]);
    }

    #[tokio::test]
    async fn test_list_all_nodes() {
        let registry = WsRegistry::new();
        let (s1, _) = make_session("node-1", NodeRole::NodeRoleThin);
        let (s2, _) = make_session("node-2", NodeRole::NodeRoleFull);

        assert_eq!(
            registry.register_or_replace(s1, Duration::ZERO).await,
            Registered
        );
        assert_eq!(
            registry.register_or_replace(s2, Duration::ZERO).await,
            Registered
        );

        let mut all = registry.list_all_nodes().await;
        all.sort();
        assert_eq!(all, vec!["node-1", "node-2"]);
    }

    #[tokio::test]
    async fn test_update_heartbeat_updates_timestamp() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-d", NodeRole::NodeRoleThin);

        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registered
        );

        assert!(
            registry
                .update_heartbeat("node-d", "session-of-node-d")
                .await
        );
        assert!(
            !registry
                .update_heartbeat("no-such-node", "session-of-node-d")
                .await
        );
        assert!(
            !registry.update_heartbeat("node-d", "another-session").await,
            "a session that does not hold the id leaves the entry alone"
        );
    }

    #[tokio::test]
    async fn a_session_of_another_tenant_never_replaces_the_session_of_the_same_user() {
        let registry = WsRegistry::new();
        let (mut held, _rx1) = make_session("node-t", NodeRole::NodeRoleThin);
        held.user_id = Some("user".to_string());
        let (mut other, _rx2) = make_session("node-t", NodeRole::NodeRoleThin);
        other.user_id = Some("user".to_string());
        other.tenant_id = "tenant-2".to_string();

        assert_eq!(
            registry.register_or_replace(held, Duration::ZERO).await,
            Registered
        );
        assert_eq!(
            registry.register_or_replace(other, Duration::ZERO).await,
            IdHeld
        );
    }

    #[tokio::test]
    async fn the_reaper_signals_a_stale_session_once() {
        let registry = WsRegistry::new();
        let (mut session, _rx) = make_session("node-s", NodeRole::NodeRoleThin);
        session.last_heartbeat = Instant::now() - Duration::from_secs(120);
        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registered
        );

        assert_eq!(
            registry.scan_and_reap_stale(Duration::from_secs(60)),
            vec!["node-s"]
        );
        assert!(
            registry
                .scan_and_reap_stale(Duration::from_secs(60))
                .is_empty(),
            "a session already signalled is not signalled, counted or logged again"
        );
    }

    #[test]
    fn limits_use_the_defaults_for_zero_and_the_configured_value_otherwise() {
        assert_eq!(
            SessionLimits::from_config(0, 0),
            SessionLimits {
                per_tenant: DEFAULT_MAX_THIN_SESSIONS_PER_TENANT,
                global: DEFAULT_MAX_THIN_SESSIONS
            }
        );
        assert_eq!(
            SessionLimits::from_config(3, 7),
            SessionLimits {
                per_tenant: 3,
                global: 7
            }
        );
    }

    #[test]
    fn a_tenant_cannot_hold_more_sessions_than_its_cap_and_a_freed_slot_is_reusable() {
        let registry = Arc::new(WsRegistry::with_limits(SessionLimits {
            per_tenant: 2,
            global: 10,
        }));
        let first = registry.admit("a", None).unwrap();
        let _second = registry.admit("a", None).unwrap();

        assert_eq!(
            registry.admit("a", None).err(),
            Some(AdmissionRefusal::TenantCap)
        );
        assert!(
            registry.admit("b", None).is_ok(),
            "another tenant is not affected"
        );

        drop(first);
        assert!(registry.admit("a", None).is_ok());
    }

    fn registry_at_tenant_cap() -> (Arc<WsRegistry>, SessionPermit) {
        let registry = Arc::new(WsRegistry::with_limits(SessionLimits {
            per_tenant: 1,
            global: 5,
        }));
        let permit = registry.admit("tenant-1", Some("user-1")).unwrap();
        (registry, permit)
    }

    fn owned_session(
        permit: &SessionPermit,
        node_id: &str,
        session_id: &str,
    ) -> (WsSession, mpsc::Receiver<Vec<u8>>) {
        let (mut session, rx) = make_session(node_id, NodeRole::NodeRoleThin);
        session.user_id = Some("user-1".to_string());
        session.session_id = session_id.to_string();
        session.lifecycle = SessionLifecycle::for_permit(permit);
        (session, rx)
    }

    #[tokio::test]
    async fn at_the_cap_the_same_user_replaces_its_session_and_the_count_does_not_change() {
        let (registry, old_permit) = registry_at_tenant_cap();
        let (old, _rx_old) = owned_session(&old_permit, "node-u", "old");
        let mut old_end = old.lifecycle.subscribe();
        assert_eq!(
            registry.register_or_replace(old, Duration::ZERO).await,
            Registered
        );

        let new_permit = registry
            .admit("tenant-1", Some("user-1"))
            .expect("a reconnect is admitted");
        let (new, _rx_new) = owned_session(&new_permit, "node-u", "new");
        let old_handler = {
            let registry = registry.clone();
            tokio::spawn(async move {
                old_end.wait_for(|end| end.is_some()).await.unwrap();
                assert!(registry.unregister("node-u", "old").await);
                drop(old_permit);
            })
        };
        assert_eq!(
            registry
                .register_or_replace(new, Duration::from_secs(5))
                .await,
            Registered
        );
        old_handler.await.unwrap();

        assert_eq!(
            registry.admit("tenant-1", None).err(),
            Some(AdmissionRefusal::TenantCap)
        );
        assert!(registry.unregister("node-u", "new").await);
        drop(new_permit);
        assert!(
            registry.admit("tenant-1", None).is_ok(),
            "every slot was released"
        );
    }

    #[tokio::test]
    async fn at_the_cap_the_same_user_can_reconnect_again_after_a_replace() {
        let (registry, first_permit) = registry_at_tenant_cap();
        let (first, _rx_first) = owned_session(&first_permit, "node-u", "first");
        assert_eq!(
            registry.register_or_replace(first, Duration::ZERO).await,
            Registered
        );
        let mut current = (first_permit, "first");
        for next in ["second", "third"] {
            let permit = registry
                .admit("tenant-1", Some("user-1"))
                .expect("reconnect at the cap");
            let (session, _rx) = owned_session(&permit, "node-u", next);
            let mut end = {
                let held = registry.sessions.get("node-u").unwrap();
                held.lifecycle.subscribe()
            };
            let (old_permit, old_id) = current;
            let handler = {
                let registry = registry.clone();
                tokio::spawn(async move {
                    end.wait_for(|end| end.is_some()).await.unwrap();
                    assert!(registry.unregister("node-u", old_id).await);
                    drop(old_permit);
                })
            };
            assert_eq!(
                registry
                    .register_or_replace(session, Duration::from_secs(5))
                    .await,
                Registered
            );
            handler.await.unwrap();
            current = (permit, next);
        }
        let (permit, id) = current;
        assert!(registry.unregister("node-u", id).await);
        drop(permit);
        assert!(
            registry.admitted_state().per_user.is_empty(),
            "no slot is left behind"
        );
        assert!(registry.admit("tenant-1", None).is_ok());
    }

    #[test]
    fn a_settled_provisional_slot_stops_counting_as_provisional() {
        let (registry, held) = registry_at_tenant_cap();
        let provisional = registry.admit("tenant-1", Some("user-1")).unwrap();
        drop(held);

        assert_eq!(
            registry.settle_slot(&provisional.slot),
            Ok(()),
            "it fits once the cap has room"
        );
        let key = ("tenant-1".to_string(), "user-1".to_string());
        assert_eq!(registry.admitted_state().per_user[&key].provisional, 0);
        assert!(
            registry.admit("tenant-1", Some("user-1")).is_ok(),
            "it can be replaced again"
        );
        drop(provisional);
        assert!(registry.admitted_state().per_user.is_empty());
    }

    #[tokio::test]
    async fn at_the_cap_a_session_of_another_tenant_is_not_replaced_and_slots_are_released() {
        let registry = Arc::new(WsRegistry::with_limits(SessionLimits {
            per_tenant: 1,
            global: 5,
        }));
        let permit_a = registry.admit("tenant-1", Some("user-1")).unwrap();
        let (held, _rx) = owned_session(&permit_a, "node-u", "held");
        assert_eq!(
            registry.register_or_replace(held, Duration::ZERO).await,
            Registered
        );
        let permit_b = registry.admit("tenant-2", Some("user-1")).unwrap();
        let (mut other, _rx_other) = owned_session(&permit_b, "node-u", "other");
        other.tenant_id = "tenant-2".to_string();

        assert_eq!(
            registry.register_or_replace(other, Duration::ZERO).await,
            IdHeld
        );
        drop(permit_b);
        assert!(
            registry.admit("tenant-2", None).is_ok(),
            "tenant-2 holds nothing"
        );
        assert_eq!(
            registry.admit("tenant-1", None).err(),
            Some(AdmissionRefusal::TenantCap)
        );
        assert!(registry.unregister("node-u", "held").await);
        drop(permit_a);
        assert!(registry.admitted_state().per_user.is_empty());
    }

    #[tokio::test]
    async fn at_the_cap_a_different_client_id_or_user_is_refused() {
        let (registry, held_permit) = registry_at_tenant_cap();
        let (held, _rx) = owned_session(&held_permit, "node-u", "held");
        assert_eq!(
            registry.register_or_replace(held, Duration::ZERO).await,
            Registered
        );

        assert_eq!(
            registry.admit("tenant-1", Some("user-2")).err(),
            Some(AdmissionRefusal::TenantCap),
            "another user holds no session to replace"
        );
        let other_id = registry.admit("tenant-1", Some("user-1")).unwrap();
        let (other, _rx_other) = owned_session(&other_id, "node-other", "other");
        assert_eq!(
            registry.register_or_replace(other, Duration::ZERO).await,
            DoesNotFitCaps(AdmissionRefusal::TenantCap),
            "a new id needs a slot"
        );
        drop(other_id);

        assert_eq!(
            registry.admit("tenant-1", None).err(),
            Some(AdmissionRefusal::TenantCap)
        );
        assert!(registry.unregister("node-u", "held").await);
        drop(held_permit);
        assert!(registry.admit("tenant-1", None).is_ok());
    }

    #[test]
    fn a_user_gets_one_provisional_slot_per_held_session() {
        let (registry, _held) = registry_at_tenant_cap();
        let first = registry.admit("tenant-1", Some("user-1")).unwrap();
        assert_eq!(
            registry.admit("tenant-1", Some("user-1")).err(),
            Some(AdmissionRefusal::TenantCap)
        );
        drop(first);
        assert!(
            registry.admit("tenant-1", Some("user-1")).is_ok(),
            "released on drop"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_that_times_out_leaves_the_old_slot_counted() {
        let (registry, old_permit) = registry_at_tenant_cap();
        let (old, _rx_old) = owned_session(&old_permit, "node-u", "stuck");
        assert_eq!(
            registry.register_or_replace(old, Duration::ZERO).await,
            Registered
        );

        let new_permit = registry.admit("tenant-1", Some("user-1")).unwrap();
        let (new, _rx_new) = owned_session(&new_permit, "node-u", "new");
        assert_eq!(
            registry
                .register_or_replace(new, Duration::from_secs(30))
                .await,
            IdHeld
        );
        drop(new_permit);

        assert_eq!(
            registry.admit("tenant-1", None).err(),
            Some(AdmissionRefusal::TenantCap)
        );
        assert!(registry.unregister("node-u", "stuck").await);
        drop(old_permit);
        assert!(registry.admit("tenant-1", None).is_ok());
    }

    /// The successor slot currently set on the session held under `node_id`.
    fn successor_of(registry: &WsRegistry, node_id: &str) -> Option<Arc<PermitSlot>> {
        let held = registry.sessions.get(node_id)?;
        let successor = held.lifecycle.successor_state().clone();
        successor
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacer_that_times_out_leaves_the_successor_of_a_later_replacer_alone() {
        let registry = Arc::new(WsRegistry::with_limits(SessionLimits {
            per_tenant: 5,
            global: 10,
        }));
        let old_permit = registry.admit("tenant-1", Some("user-1")).unwrap();
        let (old, _rx_old) = owned_session(&old_permit, "node-u", "old");
        assert_eq!(
            registry.register_or_replace(old, Duration::ZERO).await,
            Registered
        );
        let permit_a = registry.admit("tenant-1", Some("user-1")).unwrap();
        let permit_b = registry.admit("tenant-1", Some("user-1")).unwrap();
        let (session_a, _rx_a) = owned_session(&permit_a, "node-u", "a");
        let (session_b, _rx_b) = owned_session(&permit_b, "node-u", "b");
        let slot_a = Arc::clone(&session_a.lifecycle.slot);
        let slot_b = Arc::clone(&session_b.lifecycle.slot);

        let replacer_a = {
            let registry = registry.clone();
            tokio::spawn(async move {
                registry
                    .register_or_replace(session_a, Duration::from_secs(10))
                    .await
            })
        };
        while !successor_of(&registry, "node-u").is_some_and(|s| Arc::ptr_eq(&s, &slot_a)) {
            tokio::task::yield_now().await;
        }
        let replacer_b = {
            let registry = registry.clone();
            tokio::spawn(async move {
                registry
                    .register_or_replace(session_b, Duration::from_secs(30))
                    .await
            })
        };
        while !successor_of(&registry, "node-u").is_some_and(|s| Arc::ptr_eq(&s, &slot_b)) {
            tokio::task::yield_now().await;
        }

        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(replacer_a.await.unwrap(), IdHeld);
        assert!(
            successor_of(&registry, "node-u").is_some_and(|s| Arc::ptr_eq(&s, &slot_b)),
            "the timed-out replacer took the successor of the other one"
        );

        assert!(registry.unregister("node-u", "old").await);
        drop(old_permit);
        assert_eq!(replacer_b.await.unwrap(), Registered);
        drop(permit_a);
        assert!(registry.unregister("node-u", "b").await);
        drop(permit_b);
        assert!(
            registry.admitted_state().per_user.is_empty(),
            "no slot is left behind"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_replacer_clears_its_own_successor() {
        let (registry, old_permit) = registry_at_tenant_cap();
        let (old, _rx_old) = owned_session(&old_permit, "node-u", "stuck");
        assert_eq!(
            registry.register_or_replace(old, Duration::ZERO).await,
            Registered
        );
        let new_permit = registry.admit("tenant-1", Some("user-1")).unwrap();
        let (new, _rx_new) = owned_session(&new_permit, "node-u", "new");
        let slot_new = Arc::clone(&new.lifecycle.slot);

        let replacer = {
            let registry = registry.clone();
            tokio::spawn(async move {
                registry
                    .register_or_replace(new, Duration::from_secs(30))
                    .await
            })
        };
        while !successor_of(&registry, "node-u").is_some_and(|s| Arc::ptr_eq(&s, &slot_new)) {
            tokio::task::yield_now().await;
        }
        replacer.abort();
        assert!(replacer.await.unwrap_err().is_cancelled());

        assert!(successor_of(&registry, "node-u").is_none());
        drop(new_permit);
        assert!(registry.unregister("node-u", "stuck").await);
        drop(old_permit);
        assert!(
            registry.admitted_state().per_user.is_empty(),
            "no slot is left behind"
        );
    }

    #[test]
    fn the_node_wide_cap_stays_a_hard_bound_for_a_reconnect() {
        let registry = Arc::new(WsRegistry::with_limits(SessionLimits {
            per_tenant: 5,
            global: 1,
        }));
        let _held = registry.admit("tenant-1", Some("user-1")).unwrap();
        let provisional = registry.admit("tenant-1", Some("user-1")).unwrap();

        assert_eq!(
            registry.admit("tenant-2", Some("user-2")).err(),
            Some(AdmissionRefusal::GlobalCap)
        );
        assert_eq!(
            registry.settle_slot(&provisional.slot),
            Err(AdmissionRefusal::GlobalCap),
            "a provisional slot cannot exceed the cap"
        );
    }

    #[test]
    fn the_node_wide_cap_refuses_every_tenant_and_frees_with_the_permits() {
        let registry = Arc::new(WsRegistry::with_limits(SessionLimits {
            per_tenant: 5,
            global: 2,
        }));
        let a = registry.admit("a", None).unwrap();
        let _b = registry.admit("b", None).unwrap();

        assert_eq!(
            registry.admit("c", None).err(),
            Some(AdmissionRefusal::GlobalCap)
        );
        assert_eq!(
            registry.admit("a", None).err(),
            Some(AdmissionRefusal::GlobalCap)
        );

        drop(a);
        assert!(registry.admit("c", None).is_ok());
    }

    #[tokio::test]
    async fn test_second_session_with_the_same_id_is_refused() {
        let registry = WsRegistry::new();
        let (session1, _rx1) = make_session("node-e", NodeRole::NodeRoleThin);
        let (session2, _rx2) = make_session("node-e", NodeRole::NodeRoleFull);

        assert_eq!(
            registry.register_or_replace(session1, Duration::ZERO).await,
            Registered
        );
        assert_eq!(registry.session_count().await, 1);

        assert_eq!(
            registry.register_or_replace(session2, Duration::ZERO).await,
            IdHeld
        );
        assert_eq!(registry.session_count().await, 1);

        let thin = registry.list_thin_nodes().await;
        assert_eq!(thin, vec!["node-e"], "the first (thin) session is kept");
    }

    #[tokio::test]
    async fn the_reaper_signals_stale_sessions_and_leaves_their_entries_to_the_session() {
        let registry = WsRegistry::new();

        // Register two sessions with a heartbeat far in the past and one fresh one.
        let (mut old1, _rx1) = make_session("stale-1", NodeRole::NodeRoleThin);
        let (mut old2, _rx2) = make_session("stale-2", NodeRole::NodeRoleThin);
        let (fresh, _rx3) = make_session("fresh-1", NodeRole::NodeRoleThin);

        // Force last_heartbeat to be 10 minutes ago so they exceed any reasonable stale_timeout.
        let ten_minutes_ago = Instant::now() - Duration::from_secs(600);
        old1.last_heartbeat = ten_minutes_ago;
        old2.last_heartbeat = ten_minutes_ago;

        assert_eq!(
            registry.register_or_replace(old1, Duration::ZERO).await,
            Registered
        );
        assert_eq!(
            registry.register_or_replace(old2, Duration::ZERO).await,
            Registered
        );
        assert_eq!(
            registry.register_or_replace(fresh, Duration::ZERO).await,
            Registered
        );

        assert_eq!(registry.session_count().await, 3);

        // Reap with a 30-second timeout — only the two old sessions qualify.
        let reaped = registry.scan_and_reap_stale(Duration::from_secs(30));
        let mut reaped_sorted = reaped.clone();
        reaped_sorted.sort();
        assert_eq!(reaped_sorted, vec!["stale-1", "stale-2"]);
        assert_eq!(
            registry.session_count().await,
            3,
            "the sessions remove themselves"
        );
        assert!(registry.is_connected("stale-1").await);
    }

    #[tokio::test]
    async fn reaping_ends_the_stale_session_and_a_reconnect_keeps_its_session() {
        let registry = WsRegistry::new();
        let (mut old, _rx_old) = make_session("node-r", NodeRole::NodeRoleThin);
        old.last_heartbeat = Instant::now() - Duration::from_secs(600);
        let old_end = old.lifecycle.subscribe();
        assert_eq!(
            registry.register_or_replace(old, Duration::ZERO).await,
            Registered
        );

        registry.scan_and_reap_stale(Duration::from_secs(30));
        assert_eq!(*old_end.borrow(), Some(SessionEnd::Stale));
        assert_eq!(
            registry
                .register_or_replace(
                    make_session("node-r", NodeRole::NodeRoleThin).0,
                    Duration::ZERO
                )
                .await,
            IdHeld
        );

        // The old handler finishes its ordered close; only then can the id be taken again.
        assert!(registry.unregister("node-r", "session-of-node-r").await);
        let (mut reconnect, _rx_new) = make_session("node-r", NodeRole::NodeRoleThin);
        reconnect.session_id = "reconnect".to_string();
        assert_eq!(
            registry
                .register_or_replace(reconnect, Duration::ZERO)
                .await,
            Registered
        );

        registry.scan_and_reap_stale(Duration::from_secs(30));
        assert!(!registry.unregister("node-r", "session-of-node-r").await);
        assert!(registry.is_connected("node-r").await, "the reconnect stays");
    }

    fn session_of(user: Option<&str>, session_id: &str) -> (WsSession, mpsc::Receiver<Vec<u8>>) {
        let (mut session, rx) = make_session("node-u", NodeRole::NodeRoleThin);
        session.user_id = user.map(str::to_string);
        session.session_id = session_id.to_string();
        (session, rx)
    }

    #[tokio::test]
    async fn the_same_user_replaces_its_session_after_the_old_one_has_left_the_registry() {
        let registry = Arc::new(WsRegistry::new());
        let (old, _rx_old) = session_of(Some("user-1"), "old");
        let mut old_end = old.lifecycle.subscribe();
        assert_eq!(
            registry.register_or_replace(old, Duration::ZERO).await,
            Registered
        );
        // Stands for the handler of the old session: it closes after the end signal.
        let old_handler = {
            let registry = registry.clone();
            tokio::spawn(async move {
                old_end.wait_for(|end| end.is_some()).await.unwrap();
                assert!(registry.unregister("node-u", "old").await);
            })
        };

        let (new, _rx_new) = session_of(Some("user-1"), "new");
        assert_eq!(
            registry
                .register_or_replace(new, Duration::from_secs(5))
                .await,
            Registered
        );
        old_handler.await.unwrap();

        assert!(
            registry.unregister("node-u", "new").await,
            "the new session holds the id"
        );
    }

    #[tokio::test]
    async fn another_user_or_no_user_never_replaces_a_session() {
        let registry = WsRegistry::new();
        let (held, _rx) = session_of(Some("user-1"), "held");
        let held_end = held.lifecycle.subscribe();
        assert_eq!(
            registry.register_or_replace(held, Duration::ZERO).await,
            Registered
        );

        for user in [Some("user-2"), None] {
            let (intruder, _rx) = session_of(user, "intruder");
            assert_eq!(
                registry
                    .register_or_replace(intruder, Duration::from_secs(5))
                    .await,
                IdHeld
            );
        }
        assert_eq!(
            *held_end.borrow(),
            None,
            "the held session was not signalled"
        );

        let (no_user, _rx) = session_of(None, "no-user");
        let no_user_end = no_user.lifecycle.subscribe();
        let other = WsRegistry::new();
        assert_eq!(
            other.register_or_replace(no_user, Duration::ZERO).await,
            Registered
        );
        let (again, _rx) = session_of(None, "again");
        assert_eq!(
            other
                .register_or_replace(again, Duration::from_secs(5))
                .await,
            IdHeld
        );
        assert_eq!(
            *no_user_end.borrow(),
            None,
            "authentication off: refused, not replaced"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_gives_up_when_the_old_session_never_leaves() {
        let registry = WsRegistry::new();
        let (held, _rx) = session_of(Some("user-1"), "stuck");
        assert_eq!(
            registry.register_or_replace(held, Duration::ZERO).await,
            Registered
        );

        let (new, _rx_new) = session_of(Some("user-1"), "new");
        assert_eq!(
            registry
                .register_or_replace(new, Duration::from_secs(30))
                .await,
            IdHeld
        );
        assert!(
            registry.unregister("node-u", "stuck").await,
            "the old session was kept"
        );
    }

    #[tokio::test]
    async fn a_dropped_entry_guard_frees_its_own_session_only() {
        let registry = Arc::new(WsRegistry::new());
        let (first, _rx_first) = session_of(None, "first");
        assert_eq!(
            registry.register_or_replace(first, Duration::ZERO).await,
            Registered
        );
        drop(registry.entry_guard("node-u", "first"));
        assert!(
            !registry.is_connected("node-u").await,
            "the guard freed the id"
        );

        let (second, _rx_second) = session_of(None, "second");
        assert_eq!(
            registry.register_or_replace(second, Duration::ZERO).await,
            Registered
        );
        drop(registry.entry_guard("node-u", "first"));
        assert!(
            registry.is_connected("node-u").await,
            "a guard of an older session spares it"
        );
    }

    #[tokio::test]
    async fn test_scan_and_reap_stale_noop_when_all_fresh() {
        let registry = WsRegistry::new();
        let (s1, _) = make_session("node-a", NodeRole::NodeRoleThin);
        let (s2, _) = make_session("node-b", NodeRole::NodeRoleFull);
        assert_eq!(
            registry.register_or_replace(s1, Duration::ZERO).await,
            Registered
        );
        assert_eq!(
            registry.register_or_replace(s2, Duration::ZERO).await,
            Registered
        );

        // Very long timeout — nothing should be reaped.
        let reaped = registry.scan_and_reap_stale(Duration::from_secs(3600));
        assert!(reaped.is_empty());
        assert_eq!(registry.session_count().await, 2);
    }

    #[tokio::test]
    async fn test_concurrent_access() {
        use std::sync::Arc;
        let registry = Arc::new(WsRegistry::default());
        let mut handles = Vec::new();

        for i in 0..8usize {
            let reg = registry.clone();
            let handle = tokio::spawn(async move {
                let node_id = format!("node-{}", i);
                let (session, _rx) = make_session(&node_id, NodeRole::NodeRoleThin);
                assert_eq!(
                    reg.register_or_replace(session, Duration::ZERO).await,
                    Registered
                );
                reg.is_connected(&node_id).await
            });
            handles.push(handle);
        }

        for handle in handles {
            let connected = handle.await.unwrap();
            assert!(connected);
        }

        assert_eq!(registry.session_count().await, 8);
    }

    /// A registry whose reachability events can be read back from a real bus.
    async fn registry_with_bus() -> (
        Arc<WsRegistry>,
        futures::stream::BoxStream<'static, plexspaces_proto::events::v1::NodeReachableEvent>,
        futures::stream::BoxStream<'static, plexspaces_proto::events::v1::NodeUnreachableEvent>,
    ) {
        let bus = Arc::new(plexspaces_common::event_bus::EventBus::new(Arc::new(
            plexspaces_channel::ChannelServiceImpl::new(),
        )));
        let reachable = bus.subscribe_system().await.unwrap();
        let unreachable = bus.subscribe_system().await.unwrap();
        let registry = Arc::new(WsRegistry::new());
        registry.set_reachability(ReachabilitySink::spawn(bus));
        (registry, reachable, unreachable)
    }

    #[tokio::test]
    async fn a_connect_publishes_one_reachable_event_with_the_node_and_source() {
        use futures::StreamExt;
        let (registry, mut reachable, _unreachable) = registry_with_bus().await;
        let (session, _rx) = make_session("node-r", NodeRole::NodeRoleThin);
        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registered
        );

        let event = reachable.next().await.unwrap();
        assert_eq!(event.node_id, "node-r");
        assert_eq!(
            event.source,
            NodeReachableSource::NodeReachableSourceWebsocketConnect as i32
        );
    }

    #[tokio::test]
    async fn a_refused_connect_publishes_nothing() {
        use futures::StreamExt;
        let (registry, mut reachable, _unreachable) = registry_with_bus().await;
        let (held, _rx1) = make_session("node-h", NodeRole::NodeRoleThin);
        assert_eq!(
            registry.register_or_replace(held, Duration::ZERO).await,
            Registered
        );
        let (mut intruder, _rx2) = make_session("node-h", NodeRole::NodeRoleThin);
        intruder.session_id = "intruder".into();
        assert_eq!(
            registry.register_or_replace(intruder, Duration::ZERO).await,
            IdHeld
        );
        let (other, _rx3) = make_session("node-next", NodeRole::NodeRoleThin);
        assert_eq!(
            registry.register_or_replace(other, Duration::ZERO).await,
            Registered
        );

        assert_eq!(reachable.next().await.unwrap().node_id, "node-h");
        assert_eq!(
            reachable.next().await.unwrap().node_id,
            "node-next",
            "the refused one published nothing"
        );
    }

    #[tokio::test]
    async fn unregistering_publishes_unreachable_and_a_replaced_session_does_not() {
        use futures::StreamExt;
        let (registry, mut reachable, mut unreachable) = registry_with_bus().await;
        let permit = registry.admit("tenant-1", Some("user-1")).unwrap();
        let (old, _rx_old) = owned_session(&permit, "node-u", "old");
        let mut old_end = old.lifecycle.subscribe();
        assert_eq!(
            registry.register_or_replace(old, Duration::ZERO).await,
            Registered
        );
        let (new, _rx_new) = owned_session(&permit, "node-u", "new");
        let old_handler = {
            let registry = registry.clone();
            tokio::spawn(async move {
                old_end.wait_for(|end| end.is_some()).await.unwrap();
                assert!(registry.unregister("node-u", "old").await);
            })
        };
        assert_eq!(
            registry
                .register_or_replace(new, Duration::from_secs(5))
                .await,
            Registered
        );
        old_handler.await.unwrap();

        assert!(registry.unregister("node-u", "new").await);
        let (sentinel, _rx_s) = make_session("sentinel", NodeRole::NodeRoleThin);
        assert_eq!(
            registry.register_or_replace(sentinel, Duration::ZERO).await,
            Registered
        );
        assert!(registry.unregister("sentinel", "session-of-sentinel").await);

        assert_eq!(reachable.next().await.unwrap().node_id, "node-u");
        assert_eq!(
            reachable.next().await.unwrap().node_id,
            "node-u",
            "the replacement connected"
        );
        assert_eq!(
            unreachable.next().await.unwrap().node_id,
            "node-u",
            "only the final removal"
        );
        assert_eq!(
            unreachable.next().await.unwrap().node_id,
            "sentinel",
            "the replaced session published no unreachable event"
        );
    }

    #[tokio::test]
    async fn a_registry_with_no_bus_does_not_panic() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("quiet", NodeRole::NodeRoleThin);
        assert_eq!(
            registry.register_or_replace(session, Duration::ZERO).await,
            Registered
        );
        assert!(registry.unregister("quiet", "session-of-quiet").await);
    }
}
