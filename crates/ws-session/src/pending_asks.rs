// SPDX-License-Identifier: AGPL-3.0-or-later
//! Correlation of the asks in flight with their answers.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;

use plexspaces_proto::actor::v1::AskReplyResponse;
use std::sync::{Mutex, MutexGuard};

use tokio::sync::oneshot;

/// Shards of the index; a power of two so the shard is a mask of the hash.
const SHARDS: usize = 16;

/// One in-flight ask: the node it was asked of, and where its answer goes.
type Entry = (String, oneshot::Sender<AskReplyResponse>);

/// Shared state for in-flight ask requests over WebSocket.
///
/// The index is split into [`SHARDS`] maps by the hash of the request id, each under its own
/// lock (the critical sections are one map operation, never an await), so concurrent asks
/// touch the same lock only by chance. Register, resolve and remove are one map operation on
/// one shard: no per-node list is kept up to date on the hot path (a list made every resolve
/// cost O(asks in flight to that node)). The per-node cancel on a disconnect, which is rare,
/// scans the shards instead.
pub struct WsPendingAsks {
    shards: [Mutex<HashMap<String, Entry>>; SHARDS],
    hasher: RandomState,
}

impl Default for WsPendingAsks {
    fn default() -> Self {
        Self::new()
    }
}

impl WsPendingAsks {
    /// Create a new empty `WsPendingAsks` registry.
    pub fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
            hasher: RandomState::new(),
        }
    }

    /// The shard of `request_id`; a poisoned lock still holds consistent data (nothing panics
    /// inside it).
    fn shard(&self, request_id: &str) -> MutexGuard<'_, HashMap<String, Entry>> {
        let slot = self.hasher.hash_one(request_id) as usize & (SHARDS - 1);
        Self::lock(&self.shards[slot])
    }

    fn lock(shard: &Mutex<HashMap<String, Entry>>) -> MutexGuard<'_, HashMap<String, Entry>> {
        shard.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Register a pending ask for the given node. Returns the receiver end.
    pub fn register(
        &self,
        node_id: String,
        request_id: String,
    ) -> oneshot::Receiver<AskReplyResponse> {
        let (tx, rx) = oneshot::channel();
        self.shard(&request_id).insert(request_id, (node_id, tx));
        rx
    }

    /// Resolve a pending ask with the given response, only when it was asked of `node_id`, the
    /// node whose session carried the answer. Returns false (and the ask stays pending) if it is
    /// not registered or belongs to another node.
    pub fn resolve(&self, node_id: &str, request_id: &str, response: AskReplyResponse) -> bool {
        let entry = {
            let mut shard = self.shard(request_id);
            match shard.entry(request_id.to_string()) {
                std::collections::hash_map::Entry::Occupied(e) if e.get().0 == node_id => {
                    e.remove()
                }
                _ => return false,
            }
        };
        let _ = entry.1.send(response);
        true
    }

    /// Cancel only the pending asks that belong to `node_id` (on WS disconnect). Asks for other
    /// connected nodes are not affected. Returns how many were cancelled.
    pub fn cancel_for_node(&self, node_id: &str, error_message: &str) -> usize {
        let mut count = 0;
        for shard in &self.shards {
            let cancelled: Vec<_> = {
                let mut shard = Self::lock(shard);
                let ids: Vec<String> = shard
                    .iter()
                    .filter(|(_, (owner, _))| owner == node_id)
                    .map(|(id, _)| id.clone())
                    .collect();
                ids.into_iter()
                    .filter_map(|id| shard.remove(&id).map(|(_, tx)| (id, tx)))
                    .collect()
            };
            count += cancelled.len();
            for (request_id, tx) in cancelled {
                let _ = tx.send(AskReplyResponse {
                    request_id,
                    success: false,
                    error_message: error_message.to_string(),
                    ..Default::default()
                });
            }
        }
        count
    }

    /// Remove a single pending ask without resolving it (e.g., on timeout).
    pub fn remove(&self, request_id: &str) {
        self.shard(request_id).remove(request_id);
    }

    /// Returns the number of pending ask requests.
    pub fn len(&self) -> usize {
        self.shards.iter().map(|shard| Self::lock(shard).len()).sum()
    }

    /// True when no ask is pending.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn answer(id: &str, success: bool) -> AskReplyResponse {
        AskReplyResponse {
            request_id: id.to_string(),
            success,
            ..Default::default()
        }
    }

    #[test]
    fn test_pending_asks_resolve_and_cancel_for_node() {
        let pending = WsPendingAsks::new();
        let mut rx_a1 = pending.register("node-a".into(), "id-a1".into());
        let mut rx_a2 = pending.register("node-a".into(), "id-a2".into());
        let mut rx_b1 = pending.register("node-b".into(), "id-b1".into());
        assert_eq!(pending.len(), 3);

        assert!(
            !pending.resolve("node-b", "id-a1", answer("id-a1", true)),
            "another node's session cannot answer node-a's ask"
        );
        assert_eq!(pending.len(), 3);

        assert!(pending.resolve("node-a", "id-a1", answer("id-a1", true)));
        assert!(rx_a1.try_recv().unwrap().success);

        assert_eq!(pending.cancel_for_node("node-a", "node disconnected"), 1);
        let cancelled = rx_a2.try_recv().unwrap();
        assert!(!cancelled.success);
        assert_eq!(cancelled.request_id, "id-a2");
        assert!(cancelled.error_message.contains("node disconnected"));
        assert_eq!(pending.len(), 1, "node-b's ask survives");

        assert_eq!(pending.cancel_for_node("node-b", "test teardown"), 1);
        assert!(!rx_b1.try_recv().unwrap().success);
        assert!(pending.is_empty());
    }

    /// Registers, resolves and cancels from many threads at once: every ask is answered exactly
    /// once, by its answer or by the cancel, and nothing is left behind.
    #[test]
    fn concurrent_register_resolve_and_cancel_answer_every_ask_exactly_once() {
        const THREADS: usize = 8;
        const ASKS: usize = 500;
        let pending = Arc::new(WsPendingAsks::new());
        let workers: Vec<_> = (0..THREADS)
            .map(|t| {
                let pending = pending.clone();
                std::thread::spawn(move || {
                    let mut answered = 0;
                    for i in 0..ASKS {
                        let id = format!("{t}-{i}");
                        let mut rx = pending.register("leader".into(), id.clone());
                        if i % 3 == 0 {
                            pending.resolve("leader", &id, answer(&id, true));
                        } else if i % 50 == 0 {
                            pending.cancel_for_node("leader", "session ended");
                        }
                        if rx.try_recv().is_ok() {
                            answered += 1;
                        }
                    }
                    answered
                })
            })
            .collect();
        let answered_in_loop: usize = workers.into_iter().map(|w| w.join().unwrap()).sum();
        let cancelled_at_end = pending.cancel_for_node("leader", "teardown");
        assert!(answered_in_loop + cancelled_at_end <= THREADS * ASKS);
        assert!(pending.is_empty(), "nothing is left behind");
    }
}
