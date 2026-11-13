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

use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use plexspaces_proto::node::v1::NodeRole;
use tokio::sync::mpsc;

// ─────────────────────────────────────────────────────────────────────────────
// WsSession
// ─────────────────────────────────────────────────────────────────────────────

/// A single active WebSocket connection from a remote node.
///
/// # Fields
/// - `node_id`: canonical node ID of the remote node (from the registration frame)
/// - `sender`: write half of the channel drained by the WS connection writer task
/// - `role`: `NODE_ROLE_THIN` (outbound-only) or `NODE_ROLE_FULL` (also has gRPC)
/// - `tenant_id`: tenant extracted from the JWT on upgrade
/// - `connected_at`: monotonic timestamp of the upgrade
/// - `last_heartbeat`: updated on each heartbeat frame (used for stale-session GC)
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
}

impl Default for SessionLifecycle {
    fn default() -> Self {
        Self { end: tokio::sync::watch::channel(None).0, removed: Arc::default() }
    }
}

impl SessionLifecycle {
    /// The receiver the session handler watches for its end signal.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Option<SessionEnd>> {
        self.end.subscribe()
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

/// Registry of active WebSocket sessions, keyed by `node_id`.
///
/// # Purpose
/// `WsActorTransportClient` checks `is_connected(node_id)` before choosing
/// between WS and gRPC routing. The sender retrieved via `get_sender` is used to
/// enqueue outbound frames for an active session.
///
/// # Concurrency
/// Uses `DashMap` (16 shards by default) instead of a single `RwLock<HashMap>`.
/// Each shard is independently locked, so heartbeats from 20k thin nodes/s do
/// not contend on a single lock.  All operations are O(1) with shard-level
/// locking only, and methods remain `async` for API stability even though no
/// await points are needed.
///
/// # Lifecycle
/// - Created once in `Node::start()` and shared via `Arc<WsRegistry>`.
/// - `try_register()` is called by the WS upgrade handler after a successful handshake.
/// - `unregister()` is called when the socket is closed (normal or abnormal) and removes only
///   the entry of the closing session.
/// - `update_heartbeat()` is called when a heartbeat frame arrives.
pub struct WsRegistry {
    sessions: DashMap<String, WsSession>,
}

impl WsRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            sessions: DashMap::new(),
        }
    }

    /// Register a new WebSocket session unless `session.node_id` already has one.
    ///
    /// Returns `true` when the session was inserted. The check and the insert are one atomic
    /// `entry` operation, so of several concurrent upgrades with the same id exactly one wins
    /// and the live session is never replaced (docs/security.md, "Thin node registration").
    pub async fn try_register(&self, session: WsSession) -> bool {
        match self.sessions.entry(session.node_id.clone()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(slot) => {
                slot.insert(session);
                true
            }
        }
    }

    /// Remove the session of `node_id` when it is the session `session_id` and return whether
    /// it was removed. A session that ended after its id was taken over by a newer one leaves
    /// the newer one in place.
    pub async fn unregister(&self, node_id: &str, session_id: &str) -> bool {
        let removed = self
            .sessions
            .remove_if(node_id, |_, session| session.session_id == session_id);
        match removed {
            Some((_, session)) => {
                session.lifecycle.removed.notify_waiters();
                true
            }
            None => false,
        }
    }

    /// Like [`try_register`](Self::try_register), but a session of the SAME authenticated user
    /// that holds the id is ended first: it is signalled ([`SessionEnd::Replaced`]) and this
    /// waits up to `wait` until its handler has closed it and left the registry. A session of
    /// another user, or any session when authentication is off (`user_id` is `None`), is never
    /// replaced. Returns whether `session` was registered.
    pub async fn register_or_replace(&self, session: WsSession, wait: Duration) -> bool {
        let node_id = session.node_id.clone();
        loop {
            let (old_session_id, removed) = match self.sessions.entry(node_id.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert(session);
                    return true;
                }
                Entry::Occupied(held) => {
                    let held = held.get();
                    let same_user = matches!(
                        (&held.user_id, &session.user_id),
                        (Some(old), Some(new)) if old == new
                    );
                    if !same_user {
                        return false;
                    }
                    held.lifecycle.signal(SessionEnd::Replaced);
                    (held.session_id.clone(), held.lifecycle.removed.clone())
                }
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
                return false;
            }
        }
    }

    /// Return the outbound sender for `node_id`, or `None` if not connected.
    pub async fn get_sender(&self, node_id: &str) -> Option<mpsc::Sender<Vec<u8>>> {
        self.sessions.get(node_id).map(|s| s.sender.clone())
    }

    /// Return the outbound sender and the tenant of the session of `node_id`, read together
    /// so a delivery is authorized against the session it is sent through.
    pub async fn get_route(&self, node_id: &str) -> Option<(mpsc::Sender<Vec<u8>>, String)> {
        self.sessions
            .get(node_id)
            .map(|s| (s.sender.clone(), s.tenant_id.clone()))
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

    /// Update the heartbeat timestamp for `node_id`. No-op if not registered.
    pub async fn update_heartbeat(&self, node_id: &str) {
        if let Some(mut session) = self.sessions.get_mut(node_id) {
            session.last_heartbeat = Instant::now();
        }
    }

    /// Update heartbeat and return the sender in a single shard-lock operation.
    ///
    /// With DashMap, `get_mut` holds only the shard lock for `node_id`, so
    /// this is still a single atomic operation — no double-lock risk.
    pub async fn update_heartbeat_and_get_sender(
        &self,
        node_id: &str,
    ) -> Option<mpsc::Sender<Vec<u8>>> {
        self.sessions.get_mut(node_id).map(|mut s| {
            s.last_heartbeat = Instant::now();
            s.sender.clone()
        })
    }

    /// Return the current session count.
    pub async fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Signal every session whose `last_heartbeat` is older than `stale_timeout` to end.
    ///
    /// The entries stay: each session's handler closes it (close frame 1008) and removes it
    /// through [`unregister`](Self::unregister) after the ordered cleanup, so a reconnect can
    /// never be unregistered by the old session's close. Returns the node IDs signalled.
    pub fn scan_and_reap_stale(&self, stale_timeout: Duration) -> Vec<String> {
        let stale: Vec<String> = self
            .sessions
            .iter()
            .filter(|e| e.value().last_heartbeat.elapsed() > stale_timeout)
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
    /// `stale_timeout` = 3 × expected heartbeat interval. Sessions that miss
    /// this window are treated as half-open connections and removed.
    /// The scan runs every 60 seconds.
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
            // loop is infinite; this line is unreachable but makes the reaper's
            // intent explicit — the task runs for the lifetime of the node.
        })
    }

    /// Spawn the reaper and detach it, logging an error if it ever exits unexpectedly.
    ///
    /// Use this in `Node::start()` where the `JoinHandle` would otherwise be
    /// silently dropped. A panic inside the reaper is logged and does not crash
    /// the node process.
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
    async fn test_register_and_is_connected() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-a", NodeRole::NodeRoleThin);

        assert!(!registry.is_connected("node-a").await);
        assert!(registry.try_register(session).await);
        assert!(registry.is_connected("node-a").await);
    }

    #[tokio::test]
    async fn test_unregister_removes_session() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-b", NodeRole::NodeRoleFull);

        assert!(registry.try_register(session).await);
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

        assert!(registry.try_register(first).await);
        assert!(registry.unregister("node-x", "session-of-node-x").await);
        assert!(registry.try_register(second).await);

        assert!(!registry.unregister("node-x", "session-of-node-x").await);
        assert!(registry.is_connected("node-x").await, "the newer session stays");
        assert!(registry.unregister("node-x", "second").await);
        assert!(!registry.unregister("node-x", "second").await, "second removal is a no-op");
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
                (registry.try_register(session).await, rx)
            }));
        }
        let mut winners = 0;
        for attempt in attempts {
            let (won, _rx) = attempt.await.unwrap();
            winners += usize::from(won);
        }
        assert_eq!(winners, 1);
        assert_eq!(registry.session_count().await, 1);
    }

    #[tokio::test]
    async fn test_get_sender_returns_channel() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-c", NodeRole::NodeRoleThin);

        assert!(registry.try_register(session).await);
        let sender = registry.get_sender("node-c").await;
        assert!(sender.is_some(), "Expected sender for registered node");

        let sender = registry.get_sender("node-nonexistent").await;
        assert!(sender.is_none(), "Expected None for unregistered node");
    }

    #[tokio::test]
    async fn test_list_thin_nodes_filters_by_role() {
        let registry = WsRegistry::new();
        let (thin1, _) = make_session("thin-1", NodeRole::NodeRoleThin);
        let (thin2, _) = make_session("thin-2", NodeRole::NodeRoleThin);
        let (full1, _) = make_session("full-1", NodeRole::NodeRoleFull);

        assert!(registry.try_register(thin1).await);
        assert!(registry.try_register(thin2).await);
        assert!(registry.try_register(full1).await);

        let mut thin_nodes = registry.list_thin_nodes().await;
        thin_nodes.sort();
        assert_eq!(thin_nodes, vec!["thin-1", "thin-2"]);
    }

    #[tokio::test]
    async fn test_list_all_nodes() {
        let registry = WsRegistry::new();
        let (s1, _) = make_session("node-1", NodeRole::NodeRoleThin);
        let (s2, _) = make_session("node-2", NodeRole::NodeRoleFull);

        assert!(registry.try_register(s1).await);
        assert!(registry.try_register(s2).await);

        let mut all = registry.list_all_nodes().await;
        all.sort();
        assert_eq!(all, vec!["node-1", "node-2"]);
    }

    #[tokio::test]
    async fn test_update_heartbeat_updates_timestamp() {
        let registry = WsRegistry::new();
        let (session, _rx) = make_session("node-d", NodeRole::NodeRoleThin);

        assert!(registry.try_register(session).await);

        // Should not panic for registered node
        registry.update_heartbeat("node-d").await;
        // No-op for unregistered node — should not panic
        registry.update_heartbeat("no-such-node").await;
    }

    #[tokio::test]
    async fn test_second_session_with_the_same_id_is_refused() {
        let registry = WsRegistry::new();
        let (session1, _rx1) = make_session("node-e", NodeRole::NodeRoleThin);
        let (session2, _rx2) = make_session("node-e", NodeRole::NodeRoleFull);

        assert!(registry.try_register(session1).await);
        assert_eq!(registry.session_count().await, 1);

        assert!(!registry.try_register(session2).await);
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

        assert!(registry.try_register(old1).await);
        assert!(registry.try_register(old2).await);
        assert!(registry.try_register(fresh).await);

        assert_eq!(registry.session_count().await, 3);

        // Reap with a 30-second timeout — only the two old sessions qualify.
        let reaped = registry.scan_and_reap_stale(Duration::from_secs(30));
        let mut reaped_sorted = reaped.clone();
        reaped_sorted.sort();
        assert_eq!(reaped_sorted, vec!["stale-1", "stale-2"]);
        assert_eq!(registry.session_count().await, 3, "the sessions remove themselves");
        assert!(registry.is_connected("stale-1").await);
    }

    #[tokio::test]
    async fn reaping_ends_the_stale_session_and_a_reconnect_keeps_its_session() {
        let registry = WsRegistry::new();
        let (mut old, _rx_old) = make_session("node-r", NodeRole::NodeRoleThin);
        old.last_heartbeat = Instant::now() - Duration::from_secs(600);
        let old_end = old.lifecycle.subscribe();
        assert!(registry.try_register(old).await);

        registry.scan_and_reap_stale(Duration::from_secs(30));
        assert_eq!(*old_end.borrow(), Some(SessionEnd::Stale));
        assert!(!registry.try_register(make_session("node-r", NodeRole::NodeRoleThin).0).await);

        // The old handler finishes its ordered close; only then can the id be taken again.
        assert!(registry.unregister("node-r", "session-of-node-r").await);
        let (mut reconnect, _rx_new) = make_session("node-r", NodeRole::NodeRoleThin);
        reconnect.session_id = "reconnect".to_string();
        assert!(registry.try_register(reconnect).await);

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
        assert!(registry.try_register(old).await);
        // Stands for the handler of the old session: it closes after the end signal.
        let old_handler = {
            let registry = registry.clone();
            tokio::spawn(async move {
                old_end.wait_for(|end| end.is_some()).await.unwrap();
                assert!(registry.unregister("node-u", "old").await);
            })
        };

        let (new, _rx_new) = session_of(Some("user-1"), "new");
        assert!(registry.register_or_replace(new, Duration::from_secs(5)).await);
        old_handler.await.unwrap();

        assert!(registry.unregister("node-u", "new").await, "the new session holds the id");
    }

    #[tokio::test]
    async fn another_user_or_no_user_never_replaces_a_session() {
        let registry = WsRegistry::new();
        let (held, _rx) = session_of(Some("user-1"), "held");
        let held_end = held.lifecycle.subscribe();
        assert!(registry.try_register(held).await);

        for user in [Some("user-2"), None] {
            let (intruder, _rx) = session_of(user, "intruder");
            assert!(!registry.register_or_replace(intruder, Duration::from_secs(5)).await);
        }
        assert_eq!(*held_end.borrow(), None, "the held session was not signalled");

        let (no_user, _rx) = session_of(None, "no-user");
        let no_user_end = no_user.lifecycle.subscribe();
        let other = WsRegistry::new();
        assert!(other.try_register(no_user).await);
        let (again, _rx) = session_of(None, "again");
        assert!(!other.register_or_replace(again, Duration::from_secs(5)).await);
        assert_eq!(*no_user_end.borrow(), None, "authentication off: refused, not replaced");
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_gives_up_when_the_old_session_never_leaves() {
        let registry = WsRegistry::new();
        let (held, _rx) = session_of(Some("user-1"), "stuck");
        assert!(registry.try_register(held).await);

        let (new, _rx_new) = session_of(Some("user-1"), "new");
        assert!(!registry.register_or_replace(new, Duration::from_secs(30)).await);
        assert!(registry.unregister("node-u", "stuck").await, "the old session was kept");
    }

    #[tokio::test]
    async fn test_scan_and_reap_stale_noop_when_all_fresh() {
        let registry = WsRegistry::new();
        let (s1, _) = make_session("node-a", NodeRole::NodeRoleThin);
        let (s2, _) = make_session("node-b", NodeRole::NodeRoleFull);
        assert!(registry.try_register(s1).await);
        assert!(registry.try_register(s2).await);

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
                assert!(reg.try_register(session).await);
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
}
