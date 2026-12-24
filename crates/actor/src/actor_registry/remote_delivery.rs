// SPDX-License-Identifier: AGPL-3.0-or-later

//! Delivery state of remote sends: a circuit breaker per node and spill order per scope.
//!
//! # Design
//! - The breaker sits in the registry's remote hop, so every remote `tell` (reliable send, outbox
//!   relay, plain `tell`) shares one verdict per node: an unreachable node fails in microseconds
//!   instead of a connect timeout per message, and the relay's next delivery after the open time
//!   is the half-open probe. It is per node because reachability is a fact about the node.
//! - Spill order is per (tenant, namespace, node): the backlog lives in the caller's outbox
//!   scope, so another tenant's empty outbox must not release it.
//! - Healthy path: while no node has failed, `admit` is one atomic load (no map, no lock), and
//!   a node gets an entry only on its first failure. Entries are dropped when the node recovers
//!   and capped at [`MAX_TRACKED_NODES`] (beyond it the node is sent to without a breaker rather
//!   than growing memory without bound for spoofed node ids).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use plexspaces_common::circuit_breaker::{
    CircuitBreaker, CircuitBreakerConfig, CircuitState, FailureStrategy,
};
use plexspaces_proto::outbox::v1::{DeliveryPolicy, SpillMode};

const DEFAULT_FAILURE_THRESHOLD: u32 = 5;
const DEFAULT_OPEN_SECONDS: i64 = 30;
const MAX_TRACKED_NODES: usize = 4096;

/// Breaker of a node that failed, until it proves healthy again.
struct NodeBreaker {
    breaker: CircuitBreaker,
}

/// One admitted remote send. Dropping it unsettled (a cancelled send) gives back a half-open
/// probe slot, so cancellation cannot keep the circuit from ever closing.
pub(super) struct Probe<'a> {
    owner: &'a RemoteDelivery,
    node_id: &'a str,
    /// The node's breaker and the epoch that admitted this send; `None` while the node has no
    /// breaker entry (it has not failed).
    tracked: Option<(Arc<NodeBreaker>, u64)>,
    settled: bool,
}

impl Probe<'_> {
    /// The node answered (even with an error about the actor).
    pub(super) async fn reachable(mut self) {
        self.settled = true;
        if let Some((node, _)) = &self.tracked {
            node.breaker.record_success().await;
            if node.breaker.get_state().await == CircuitState::CircuitStateClosed {
                self.owner.forget(self.node_id, node);
            }
        }
    }

    /// The node or the route to it could not be reached.
    pub(super) async fn unreachable(mut self) {
        self.settled = true;
        let node = self.tracked.as_ref().map(|(n, _)| n.clone());
        if let Some(node) = node.or_else(|| self.owner.track(self.node_id)) {
            node.breaker.record_failure().await;
        }
    }
}

impl Drop for Probe<'_> {
    fn drop(&mut self) {
        if let (false, Some((node, epoch))) = (self.settled, &self.tracked) {
            node.breaker.release_probe(*epoch);
        }
    }
}

/// Where a tenant's stored messages for a node are ordered: (tenant, namespace, node).
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct SpillKey(String, String, String);

impl SpillKey {
    pub(super) fn new(tenant_id: &str, namespace: &str, node_id: &str) -> Self {
        Self(tenant_id.into(), namespace.into(), node_id.into())
    }
}

/// Scopes with a backlog in the outbox. Each entry carries an epoch so a clear that was decided
/// on an old status read cannot erase a spill that happened since.
#[derive(Default)]
struct SpillOrder {
    active: AtomicUsize,
    scopes: Mutex<HashMap<SpillKey, u64>>,
}

impl SpillOrder {
    fn scopes(&self) -> MutexGuard<'_, HashMap<SpillKey, u64>> {
        self.scopes.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Delivery state of every remote node this registry sent to, built from one [`DeliveryPolicy`].
pub(super) struct RemoteDelivery {
    policy: DeliveryPolicy,
    /// Nodes with a breaker entry; 0 is the lock-free healthy path.
    degraded: AtomicUsize,
    nodes: RwLock<HashMap<String, Arc<NodeBreaker>>>,
    spill: SpillOrder,
}

impl RemoteDelivery {
    pub(super) fn new(policy: DeliveryPolicy) -> Self {
        Self {
            policy,
            degraded: AtomicUsize::new(0),
            nodes: RwLock::new(HashMap::new()),
            spill: SpillOrder::default(),
        }
    }

    /// Admits a send to `node_id`, or `None` when its circuit is open.
    pub(super) async fn admit<'a>(&'a self, node_id: &'a str) -> Option<Probe<'a>> {
        let node = if self.degraded.load(Ordering::Acquire) == 0 {
            None
        } else {
            self.nodes
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(node_id)
                .cloned()
        };
        let tracked = match node {
            Some(node) => match node.breaker.admit().await {
                Some(epoch) => Some((node.clone(), epoch)),
                None => {
                    // Sends refused without a network attempt: the breaker is doing its job.
                    metrics::counter!("plexspaces_actor_remote_breaker_rejected_total").increment(1);
                    return None;
                }
            },
            None => None,
        };
        Some(Probe {
            owner: self,
            node_id,
            tracked,
            settled: false,
        })
    }

    /// The breaker entry of `node_id`, created on its first failure. `None` at the cap.
    fn track(&self, node_id: &str) -> Option<Arc<NodeBreaker>> {
        let mut nodes = self
            .nodes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = nodes.get(node_id) {
            return Some(existing.clone());
        }
        if nodes.len() >= MAX_TRACKED_NODES {
            return None;
        }
        let node = Arc::new(NodeBreaker {
            breaker: CircuitBreaker::new(self.breaker_config(node_id)),
        });
        nodes.insert(node_id.to_string(), node.clone());
        self.set_degraded(nodes.len());
        Some(node)
    }

    /// Drops the entry of a node whose circuit closed.
    fn forget(&self, node_id: &str, node: &Arc<NodeBreaker>) {
        let mut nodes = self
            .nodes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if nodes.get(node_id).is_some_and(|n| Arc::ptr_eq(n, node)) {
            nodes.remove(node_id);
            self.set_degraded(nodes.len());
        }
    }

    /// Whether any scope has stored messages that new sends must queue behind (one load).
    pub(super) fn spill_active(&self) -> bool {
        self.spill.active.load(Ordering::Acquire) > 0
    }

    /// The epoch of `key`'s backlog, if it has one.
    pub(super) fn spill_epoch(&self, key: &SpillKey) -> Option<u64> {
        self.spill.scopes().get(key).copied()
    }

    /// Records that a message of `key` was stored.
    pub(super) fn mark_spilled(&self, key: SpillKey) {
        let mut scopes = self.spill.scopes();
        *scopes.entry(key).or_insert(0) += 1;
        self.set_spilled_scopes(scopes.len());
    }

    /// Clears `key`'s backlog flag, unless a message was stored after `epoch` was read.
    pub(super) fn clear_spilled(&self, key: &SpillKey, epoch: u64) {
        let mut scopes = self.spill.scopes();
        if scopes.get(key) == Some(&epoch) {
            scopes.remove(key);
            self.set_spilled_scopes(scopes.len());
        }
    }

    /// Publishes the number of nodes with breaker state (label-free: a node id would be an
    /// unbounded label).
    fn set_degraded(&self, count: usize) {
        self.degraded.store(count, Ordering::Release);
        metrics::gauge!("plexspaces_actor_remote_nodes_degraded").set(count as f64);
    }

    fn set_spilled_scopes(&self, count: usize) {
        self.spill.active.store(count, Ordering::Release);
        metrics::gauge!("plexspaces_actor_spilled_scopes").set(count as f64);
    }

    /// Longest a stored message may wait before the receiving actor drops it as expired.
    pub(super) fn max_spill_age(&self) -> Option<std::time::Duration> {
        self.policy
            .max_spill_age
            .clone()
            .and_then(|d| std::time::Duration::try_from(d).ok())
            .filter(|d| !d.is_zero())
    }

    /// Whether the policy lets unreachable-node messages be stored.
    pub(super) fn spill_allowed(&self) -> bool {
        self.policy.spill() != SpillMode::SpillModeNever
    }

    /// Pending-message cap for storing; `None` when the policy sets none.
    pub(super) fn max_spill_messages(&self) -> Option<u64> {
        (self.policy.max_spill_messages > 0).then_some(u64::from(self.policy.max_spill_messages))
    }

    fn breaker_config(&self, node_id: &str) -> CircuitBreakerConfig {
        let mut config = self
            .policy
            .circuit_breaker
            .clone()
            .unwrap_or_else(|| CircuitBreakerConfig {
                failure_strategy: FailureStrategy::FailureStrategyConsecutive as i32,
                failure_threshold: DEFAULT_FAILURE_THRESHOLD,
                success_threshold: 1,
                timeout: Some(prost_types::Duration {
                    seconds: DEFAULT_OPEN_SECONDS,
                    nanos: 0,
                }),
                max_half_open_requests: 1,
                ..Default::default()
            });
        // A partial config must still be able to close again: without an open timeout the
        // circuit never probes, and fewer probe slots than successes needed never closes it.
        config.timeout.get_or_insert(prost_types::Duration {
            seconds: DEFAULT_OPEN_SECONDS,
            nanos: 0,
        });
        config.success_threshold = config.success_threshold.max(1);
        config.max_half_open_requests = config
            .max_half_open_requests
            .max(config.success_threshold);
        if config.failure_threshold == 0 {
            config.failure_threshold = DEFAULT_FAILURE_THRESHOLD;
        }
        config.name = format!("remote-node:{node_id}");
        config
    }
}

impl Default for RemoteDelivery {
    fn default() -> Self {
        Self::new(DeliveryPolicy::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_breaker_config_still_gets_a_timeout_and_enough_probe_slots() {
        let policy = DeliveryPolicy {
            circuit_breaker: Some(CircuitBreakerConfig {
                failure_threshold: 2,
                success_threshold: 3,
                ..Default::default()
            }),
            ..Default::default()
        };

        let config = RemoteDelivery::new(policy).breaker_config("node-b");

        assert_eq!(config.failure_threshold, 2);
        assert_eq!(config.timeout.unwrap().seconds, DEFAULT_OPEN_SECONDS);
        assert_eq!(config.max_half_open_requests, 3);
    }
}
