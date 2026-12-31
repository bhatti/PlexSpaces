// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
//! Per-(tenant, namespace) outbox state shared by every WASM actor of a scope.
//!
//! ## Why
//! The AIMD concurrency limit must reflect how the *scope's* downstream behaves, so rejections
//! seen by one actor lower the limit for its peers and the learned limit survives
//! for as long as any actor of the scope is alive, while another tenant's dispatches stay unaffected. Stats served to guests
//! (`outbox_status`) are scoped the same way, so a guest never sees another tenant's traffic.
//!
//! ## Ownership
//! [`WasmRuntime`](crate::WasmRuntime) owns one [`OutboxScopes`] registry and injects it into each
//! instance's `HostFunctions`; there is no global state. Each actor fetches its scope once and
//! holds it for its whole life, and the registry keeps only weak references. A scope therefore
//! keeps its learned limit and stats exactly as long as one of its actors is alive, however many
//! other scopes exist, and is freed with its last actor. Metric series of freed scopes stay in the
//! recorder (the `metrics` facade cannot remove them), bounded by the recorder's idle timeout.

use plexspaces_channel::outbox::concurrency_limiter::ConcurrencyLimiter;
use plexspaces_channel::{ChannelError, ChannelResult};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::outbox::v1::{ConcurrencyConfig, ConcurrencyStrategy};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// Initial / minimum / maximum concurrent dispatches of a scope's AIMD limiter.
const INITIAL_LIMIT: u32 = 10;
const MIN_LIMIT: u32 = 1;
const MAX_LIMIT: u32 = 100;

/// Outbox flow control, stats and metric handles of one (tenant, namespace) scope.
pub struct ScopeOutbox {
    /// AIMD limiter shared by every dispatch of the scope.
    pub limiter: ConcurrencyLimiter,
    dispatched: AtomicU64,
    accepted: AtomicU64,
    queued: AtomicU64,
    rejected: AtomicU64,
    metrics: ScopeOutboxMetrics,
}

/// Metric handles resolved once per scope, labelled with the scope's tenant and namespace only.
struct ScopeOutboxMetrics {
    dispatch: metrics::Counter,
    dispatch_success: metrics::Counter,
    limiter_wait: metrics::Counter,
    backpressure: metrics::Counter,
    status: metrics::Counter,
}

/// Cumulative dispatch counts of a scope since its [`ScopeOutbox`] was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeOutboxStats {
    /// Messages handed to the outbox.
    pub dispatched: u64,
    /// Messages delivered.
    pub accepted: u64,
    /// Messages stored in the node outbox for relayed delivery (not counted in `accepted`).
    pub queued: u64,
    /// Messages given up on.
    pub rejected: u64,
}

impl ScopeOutbox {
    fn new(ctx: &RequestContext) -> ChannelResult<Self> {
        let limiter = ConcurrencyLimiter::new(
            ctx,
            &ConcurrencyConfig {
                initial_limit: INITIAL_LIMIT,
                min_limit: MIN_LIMIT,
                max_limit: MAX_LIMIT,
                strategy: ConcurrencyStrategy::ConcurrencyStrategyAimd as i32,
            },
        )?;
        let tenant_id = ctx.tenant_id().to_string();
        let namespace = ctx.namespace().to_string();
        let counter = |name: &'static str| metrics::counter!(name, "tenant_id" => tenant_id.clone(), "namespace" => namespace.clone());
        Ok(Self {
            limiter,
            dispatched: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
            queued: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            metrics: ScopeOutboxMetrics {
                dispatch: counter("plexspaces_wasm_outbox_dispatch_total"),
                dispatch_success: counter("plexspaces_wasm_outbox_dispatch_success_total"),
                limiter_wait: counter("plexspaces_wasm_outbox_limiter_wait_total"),
                backpressure: counter("plexspaces_wasm_outbox_backpressure_total"),
                status: counter("plexspaces_wasm_outbox_status_total"),
            },
        })
    }

    /// Records one dispatch request.
    pub fn record_dispatch(&self) {
        self.metrics.dispatch.increment(1);
    }

    /// Records the outcome of a dispatch of `total` messages: `accepted` were delivered,
    /// `queued` were stored in the node outbox, the rest were given up on.
    pub fn record_outcome(&self, total: u64, accepted: u64, queued: u64) {
        self.dispatched.fetch_add(total, Ordering::Relaxed);
        self.accepted.fetch_add(accepted, Ordering::Relaxed);
        self.queued.fetch_add(queued, Ordering::Relaxed);
        self.rejected
            .fetch_add(total.saturating_sub(accepted).saturating_sub(queued), Ordering::Relaxed);
        self.metrics.dispatch_success.increment(accepted);
    }

    /// Records that a dispatch waited because the limiter was at capacity.
    pub fn record_limiter_wait(&self) {
        self.metrics.limiter_wait.increment(1);
    }

    /// Records that the downstream rejected a dispatch for lack of capacity.
    pub fn record_backpressure(&self) {
        self.metrics.backpressure.increment(1);
    }

    /// Records a status request and returns the scope's cumulative counts.
    pub fn stats(&self) -> ScopeOutboxStats {
        self.metrics.status.increment(1);
        ScopeOutboxStats {
            dispatched: self.dispatched.load(Ordering::Relaxed),
            accepted: self.accepted.load(Ordering::Relaxed),
            queued: self.queued.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
        }
    }
}

/// Smallest number of tracked entries that triggers a sweep of dead ones.
const MIN_SWEEP_THRESHOLD: usize = 1024;

struct Scopes {
    /// tenant -> namespace -> scope, so a lookup by `&str` allocates nothing. Weak: the actors
    /// of a scope own it, so it is freed with its last actor.
    by_tenant: HashMap<String, HashMap<String, Weak<ScopeOutbox>>>,
    /// Entry count (live or dead) at which the next insert sweeps dead entries first.
    sweep_threshold: usize,
    entries: usize,
}

impl Default for Scopes {
    fn default() -> Self {
        Self {
            by_tenant: HashMap::new(),
            sweep_threshold: MIN_SWEEP_THRESHOLD,
            entries: 0,
        }
    }
}

impl Scopes {
    /// Drops entries whose scope has no actor left. The threshold doubles the live count, so a
    /// sweep costs O(entries) at most once per that many inserts.
    fn sweep(&mut self) {
        self.by_tenant.retain(|_, namespaces| {
            namespaces.retain(|_, scope| scope.strong_count() > 0);
            !namespaces.is_empty()
        });
        self.entries = self.by_tenant.values().map(HashMap::len).sum();
        self.sweep_threshold = MIN_SWEEP_THRESHOLD.max(self.entries * 2);
    }
}

/// Registry of the [`ScopeOutbox`]es of the running actors, keyed by (tenant, namespace).
///
/// Actors hold their scope for their whole life; the registry only finds it for the next actor
/// of the same scope. Memory therefore follows the live actors (themselves bounded by the
/// tenant actor quota) and a scope's learned state is never dropped while an actor uses it.
#[derive(Default)]
pub struct OutboxScopes {
    scopes: Mutex<Scopes>,
}

impl OutboxScopes {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// The outbox state of the scope of `ctx`, created when no actor of the scope is alive.
    ///
    /// The lock is held only for map operations, never across an await.
    ///
    /// # Errors
    /// `InvalidConfiguration` when `ctx` has no tenant.
    pub fn outbox_for(&self, ctx: &RequestContext) -> ChannelResult<Arc<ScopeOutbox>> {
        if ctx.tenant_id().is_empty() {
            return Err(ChannelError::InvalidConfiguration(
                "outbox scope: tenant_id must not be empty".to_string(),
            ));
        }
        let mut scopes = self
            .scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(live) = scopes
            .by_tenant
            .get(ctx.tenant_id())
            .and_then(|namespaces| namespaces.get(ctx.namespace()))
            .and_then(Weak::upgrade)
        {
            return Ok(live);
        }

        let outbox = Arc::new(ScopeOutbox::new(ctx)?);
        if scopes.entries >= scopes.sweep_threshold {
            scopes.sweep();
        }
        let replaced = scopes
            .by_tenant
            .entry(ctx.tenant_id().to_string())
            .or_default()
            .insert(ctx.namespace().to_string(), Arc::downgrade(&outbox));
        if replaced.is_none() {
            scopes.entries += 1;
        }
        Ok(outbox)
    }

    /// Number of scopes with at least one actor holding them.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_tenant
            .values()
            .flat_map(HashMap::values)
            .filter(|scope| scope.strong_count() > 0)
            .count()
    }

    /// Whether no scope is held.
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY_TENANT: &str = "outbox scope: tenant_id must not be empty";

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    #[test]
    fn actors_of_one_scope_share_limiter_and_stats() {
        let scopes = OutboxScopes::new();
        let a = scopes.outbox_for(&ctx("t", "ns")).unwrap();
        let b = scopes.outbox_for(&ctx("t", "ns")).unwrap();
        assert!(Arc::ptr_eq(&a, &b));

        let permit = a.limiter.try_acquire().unwrap();
        a.limiter.on_rejection(permit);
        assert_eq!(
            b.limiter.current_limit(),
            INITIAL_LIMIT / 2,
            "peer sees the halved limit"
        );

        a.record_outcome(5, 3, 0);
        assert_eq!(
            b.stats(),
            ScopeOutboxStats {
                dispatched: 5,
                accepted: 3,
                queued: 0,
                rejected: 2
            }
        );
    }

    #[test]
    fn scopes_do_not_share_state() {
        let scopes = OutboxScopes::new();
        let a = scopes.outbox_for(&ctx("tenant-a", "ns")).unwrap();
        let other_namespace = scopes.outbox_for(&ctx("tenant-a", "other")).unwrap();
        let other_tenant = scopes.outbox_for(&ctx("tenant-b", "ns")).unwrap();

        let permit = a.limiter.try_acquire().unwrap();
        a.limiter.on_rejection(permit);
        a.record_outcome(4, 4, 0);

        for other in [&other_namespace, &other_tenant] {
            assert!(!Arc::ptr_eq(&a, other));
            assert_eq!(other.limiter.current_limit(), INITIAL_LIMIT);
            assert_eq!(other.stats().dispatched, 0);
        }
        assert_eq!(scopes.len(), 3);
    }

    #[test]
    fn a_scope_needs_a_tenant() {
        assert!(matches!(
            OutboxScopes::new().outbox_for(&ctx("", "ns")),
            Err(ChannelError::InvalidConfiguration(m)) if m == EMPTY_TENANT
        ));
    }

    #[test]
    fn a_scope_keeps_its_learned_limit_while_an_actor_holds_it_however_many_scopes_exist() {
        let scopes = OutboxScopes::new();
        let held = scopes.outbox_for(&ctx("t", "a")).unwrap();
        let permit = held.limiter.try_acquire().unwrap();
        held.limiter.on_rejection(permit);
        held.record_outcome(1, 1, 0);

        let others: Vec<_> = (0..MIN_SWEEP_THRESHOLD * 3)
            .map(|i| scopes.outbox_for(&ctx("t", &format!("ns-{i}"))).unwrap())
            .collect();
        drop(others);

        let again = scopes.outbox_for(&ctx("t", "a")).unwrap();
        assert!(Arc::ptr_eq(&held, &again));
        assert_eq!(again.limiter.current_limit(), INITIAL_LIMIT / 2);
        assert_eq!(again.stats().dispatched, 1);
    }

    #[test]
    fn a_scope_is_freed_with_its_last_actor_and_starts_fresh_afterwards() {
        let scopes = OutboxScopes::new();
        let first = scopes.outbox_for(&ctx("t", "a")).unwrap();
        first.record_outcome(1, 1, 0);
        assert_eq!(scopes.len(), 1);
        drop(first);
        assert!(scopes.is_empty());
        assert_eq!(scopes.outbox_for(&ctx("t", "a")).unwrap().stats().dispatched, 0);
    }

    #[test]
    fn sweeping_bounds_the_entries_to_the_live_scopes() {
        let scopes = OutboxScopes::new();
        let kept = scopes.outbox_for(&ctx("t", "kept")).unwrap();
        for i in 0..MIN_SWEEP_THRESHOLD * 4 {
            drop(scopes.outbox_for(&ctx("t", &format!("ns-{i}"))).unwrap());
        }
        let entries = scopes.scopes.lock().unwrap().entries;
        assert!(entries <= MIN_SWEEP_THRESHOLD + 1, "dead entries were swept: {entries}");
        assert_eq!(scopes.len(), 1);
        drop(kept);
    }

    #[test]
    fn an_invalid_context_creates_no_scope() {
        let scopes = OutboxScopes::new();
        assert!(matches!(
            scopes.outbox_for(&ctx("", "b")),
            Err(ChannelError::InvalidConfiguration(m)) if m == EMPTY_TENANT
        ));
        assert!(scopes.is_empty());
    }
}
