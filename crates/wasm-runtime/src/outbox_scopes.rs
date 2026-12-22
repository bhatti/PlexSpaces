// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
//! Per-(tenant, namespace) outbox state shared by every WASM actor of a scope.
//!
//! ## Why
//! The AIMD concurrency limit must reflect how the *scope's* downstream behaves, so rejections
//! seen by one actor lower the limit for its peers and the learned limit survives actor
//! re-instantiation, while another tenant's dispatches stay unaffected. Stats served to guests
//! (`outbox_status`) are scoped the same way, so a guest never sees another tenant's traffic.
//!
//! ## Ownership
//! [`WasmRuntime`](crate::WasmRuntime) owns one [`OutboxScopes`] registry and injects it into each
//! instance's `HostFunctions`; there is no global state. The registry is bounded: when it is full,
//! the least recently used scope with no dispatch in flight is evicted and its AIMD state resets
//! the next time the scope dispatches, so the learned limit survives actor re-instantiation only
//! while fewer than the capacity of scopes are active; if every scope has a dispatch in flight the
//! new scope is refused. Metric series of evicted scopes stay in the recorder (the `metrics`
//! facade cannot remove them), bounded by the recorder's idle timeout.

use plexspaces_channel::outbox::concurrency_limiter::ConcurrencyLimiter;
use plexspaces_channel::{ChannelError, ChannelResult};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::outbox::v1::{ConcurrencyConfig, ConcurrencyStrategy};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Scopes tracked at once; each holds a limiter and a few counters (well under 1 KiB).
pub const DEFAULT_MAX_OUTBOX_SCOPES: usize = 1024;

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
            .fetch_add(total - accepted - queued, Ordering::Relaxed);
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

struct Slot {
    outbox: Arc<ScopeOutbox>,
    last_used: u64,
}

#[derive(Default)]
struct Scopes {
    /// tenant -> namespace -> slot, so a lookup by `&str` allocates nothing.
    by_tenant: HashMap<String, HashMap<String, Slot>>,
    len: usize,
    clock: u64,
}

impl Scopes {
    /// Removes the least recently used scope that no actor holds; `false` if every scope is held.
    fn evict_idle(&mut self) -> bool {
        let victim = self
            .by_tenant
            .iter()
            .flat_map(|(tenant, namespaces)| {
                namespaces
                    .iter()
                    .map(move |(namespace, slot)| (tenant, namespace, slot))
            })
            .filter(|(_, _, slot)| Arc::strong_count(&slot.outbox) == 1)
            .min_by_key(|(_, _, slot)| slot.last_used)
            .map(|(tenant, namespace, _)| (tenant.clone(), namespace.clone()));
        let Some((tenant, namespace)) = victim else {
            return false;
        };
        if let Some(namespaces) = self.by_tenant.get_mut(&tenant) {
            namespaces.remove(&namespace);
            if namespaces.is_empty() {
                self.by_tenant.remove(&tenant);
            }
        }
        self.len -= 1;
        true
    }
}

/// Bounded registry of [`ScopeOutbox`]es keyed by (tenant, namespace).
pub struct OutboxScopes {
    capacity: usize,
    scopes: Mutex<Scopes>,
}

impl Default for OutboxScopes {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_OUTBOX_SCOPES)
    }
}

impl OutboxScopes {
    /// Creates a registry that tracks at most `capacity` scopes.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            scopes: Mutex::new(Scopes::default()),
        }
    }

    /// The outbox state of the scope of `ctx`, created on first use.
    ///
    /// The lock is held only for map operations, never across an await.
    ///
    /// # Errors
    /// - `InvalidConfiguration` when `ctx` has no tenant.
    /// - `ChannelFull` when the registry is full and every tracked scope is in use.
    pub fn outbox_for(&self, ctx: &RequestContext) -> ChannelResult<Arc<ScopeOutbox>> {
        // Reject an invalid context first so a request that cannot create a scope never evicts one.
        if ctx.tenant_id().is_empty() {
            return Err(ChannelError::InvalidConfiguration(
                "outbox scope: tenant_id must not be empty".to_string(),
            ));
        }
        let mut scopes = self
            .scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        scopes.clock += 1;
        let now = scopes.clock;
        if let Some(slot) = scopes
            .by_tenant
            .get_mut(ctx.tenant_id())
            .and_then(|namespaces| namespaces.get_mut(ctx.namespace()))
        {
            slot.last_used = now;
            return Ok(slot.outbox.clone());
        }

        // Make room before building the scope: building registers its metric series, which must
        // not happen for a scope that is then refused.
        if scopes.len >= self.capacity && !scopes.evict_idle() {
            return Err(ChannelError::ChannelFull(format!(
                "outbox scope registry is full ({} scopes in use)",
                self.capacity
            )));
        }
        let outbox = Arc::new(ScopeOutbox::new(ctx)?);
        scopes
            .by_tenant
            .entry(ctx.tenant_id().to_string())
            .or_default()
            .insert(
                ctx.namespace().to_string(),
                Slot {
                    outbox: outbox.clone(),
                    last_used: now,
                },
            );
        scopes.len += 1;
        Ok(outbox)
    }

    /// Number of scopes currently tracked.
    pub fn len(&self) -> usize {
        self.scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len
    }

    /// Whether no scope is tracked.
    pub fn is_empty(&self) -> bool {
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
        let scopes = OutboxScopes::default();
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
        let scopes = OutboxScopes::default();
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
            OutboxScopes::default().outbox_for(&ctx("", "ns")),
            Err(ChannelError::InvalidConfiguration(m)) if m == EMPTY_TENANT
        ));
    }

    #[test]
    fn full_registry_evicts_the_least_recently_used_idle_scope() {
        let scopes = OutboxScopes::new(2);
        drop(scopes.outbox_for(&ctx("t", "old")).unwrap());
        drop(scopes.outbox_for(&ctx("t", "recent")).unwrap());
        drop(scopes.outbox_for(&ctx("t", "old")).unwrap()); // "recent" is now the oldest
        scopes.outbox_for(&ctx("t", "new")).unwrap();
        assert_eq!(scopes.len(), 2);

        let old = scopes.outbox_for(&ctx("t", "old")).unwrap();
        old.record_outcome(1, 1, 0);
        assert_eq!(old.stats().dispatched, 1, "kept scope retains its state");
        // "recent" was evicted, so re-creating it started from zero and evicted another scope.
        assert_eq!(
            scopes
                .outbox_for(&ctx("t", "recent"))
                .unwrap()
                .stats()
                .dispatched,
            0
        );
    }

    #[test]
    fn an_invalid_context_does_not_evict_a_scope() {
        let scopes = OutboxScopes::new(1);
        let kept = scopes.outbox_for(&ctx("t", "a")).unwrap();
        kept.record_outcome(1, 1, 0);
        drop(kept);
        assert!(matches!(
            scopes.outbox_for(&ctx("", "b")),
            Err(ChannelError::InvalidConfiguration(m)) if m == EMPTY_TENANT
        ));
        assert_eq!(scopes.len(), 1);
        assert_eq!(
            scopes
                .outbox_for(&ctx("t", "a"))
                .unwrap()
                .stats()
                .dispatched,
            1
        );
    }

    #[test]
    fn full_registry_refuses_a_new_scope_when_every_scope_is_in_use() {
        let scopes = OutboxScopes::new(1);
        let held = scopes.outbox_for(&ctx("t", "a")).unwrap();
        let err = scopes.outbox_for(&ctx("t", "b")).err().unwrap();
        assert!(matches!(err, ChannelError::ChannelFull(_)), "{err}");
        drop(held);
        scopes.outbox_for(&ctx("t", "b")).unwrap();
        assert_eq!(scopes.len(), 1);
    }
}
