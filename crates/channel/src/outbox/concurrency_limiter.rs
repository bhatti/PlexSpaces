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

//! AIMD (Additive Increase Multiplicative Decrease) concurrency limiter.
//!
//! Controls how many messages the outbox relay sends concurrently.
//! On success the limit grows linearly; on rejection it halves (TCP-style).
//!
//! Used by `OutboxRelay` to adaptively pace message delivery.
//! Pure logic — no async, no I/O, independently testable.
//!
//! A limiter belongs to one `(tenant_id, namespace)` scope taken from the `RequestContext` it is
//! built with: its permits, limit and metrics are never shared with another scope's limiter.
//! Callers that serve several scopes (the WASM host) keep one limiter per scope.

use crate::outbox::metrics::{scope_from_context, LimiterMetrics};
use crate::ChannelResult;
use plexspaces_common::RequestContext;
use plexspaces_proto::outbox::v1::{ConcurrencyConfig, ConcurrencyStrategy, OutboxScope};
use std::sync::atomic::{AtomicU32, Ordering};

const DEFAULT_INITIAL_LIMIT: u32 = 100;
const DEFAULT_MIN_LIMIT: u32 = 1;
const DEFAULT_MAX_LIMIT: u32 = 10_000;

/// AIMD concurrency limiter with atomic state.
pub struct ConcurrencyLimiter {
    current_limit: AtomicU32,
    in_flight: AtomicU32,
    min_limit: u32,
    max_limit: u32,
    strategy: ConcurrencyStrategy,
    scope: OutboxScope,
    // Resolved once: recording on the acquire/release path is then a single atomic operation.
    metrics: LimiterMetrics,
}

/// A permit that must be returned after a send completes (success or failure).
pub struct Permit<'a> {
    limiter: &'a ConcurrencyLimiter,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.limiter.in_flight.fetch_sub(1, Ordering::Release);
    }
}

impl ConcurrencyLimiter {
    /// Create a limiter for the tenant scope of `ctx` from proto config.
    ///
    /// Zero fields of `config` select the defaults (initial 100, min 1, max 10 000, AIMD). Only
    /// the tenant and namespace are copied out of `ctx`; the context is not retained.
    ///
    /// # Errors
    /// `ChannelError::InvalidConfiguration` when `ctx` has an empty tenant.
    pub fn new(ctx: &RequestContext, config: &ConcurrencyConfig) -> ChannelResult<Self> {
        let scope = scope_from_context(ctx)?;
        let initial = if config.initial_limit == 0 {
            DEFAULT_INITIAL_LIMIT
        } else {
            config.initial_limit
        };
        let min = if config.min_limit == 0 {
            DEFAULT_MIN_LIMIT
        } else {
            config.min_limit
        };
        let max = if config.max_limit == 0 {
            DEFAULT_MAX_LIMIT
        } else {
            config.max_limit
        };
        let strategy = ConcurrencyStrategy::try_from(config.strategy)
            .unwrap_or(ConcurrencyStrategy::ConcurrencyStrategyAimd);
        let metrics = LimiterMetrics::new(&scope);
        let limit = initial.clamp(min, max);
        metrics.current_limit.set(limit as f64);
        Ok(Self {
            current_limit: AtomicU32::new(limit),
            in_flight: AtomicU32::new(0),
            min_limit: min,
            max_limit: max,
            strategy,
            scope,
            metrics,
        })
    }

    /// The tenant scope this limiter was built for.
    pub fn scope(&self) -> &OutboxScope {
        &self.scope
    }

    /// Try to acquire a permit. Returns `None` if at capacity.
    pub fn try_acquire(&self) -> Option<Permit<'_>> {
        loop {
            let current = self.in_flight.load(Ordering::Acquire);
            let limit = self.current_limit.load(Ordering::Acquire);
            if current >= limit {
                self.metrics.acquire_rejected.increment(1);
                return None;
            }
            if self
                .in_flight
                .compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.metrics.in_flight.set((current + 1) as f64);
                return Some(Permit { limiter: self });
            }
        }
    }

    /// Signal that a send succeeded. Increases limit by 1 (additive increase).
    /// The permit is consumed.
    pub fn on_success(&self, _permit: Permit<'_>) {
        self.metrics.success.increment(1);
        if matches!(self.strategy, ConcurrencyStrategy::ConcurrencyStrategyAimd) {
            loop {
                let current = self.current_limit.load(Ordering::Acquire);
                let new = (current + 1).min(self.max_limit);
                if self
                    .current_limit
                    .compare_exchange_weak(current, new, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    self.metrics.current_limit.set(new as f64);
                    break;
                }
            }
        }
    }

    /// Signal that a send was rejected. Halves the limit (multiplicative decrease).
    /// The permit is consumed.
    pub fn on_rejection(&self, _permit: Permit<'_>) {
        self.metrics.rejection.increment(1);
        if matches!(self.strategy, ConcurrencyStrategy::ConcurrencyStrategyAimd) {
            loop {
                let current = self.current_limit.load(Ordering::Acquire);
                let new = (current / 2).max(self.min_limit);
                if self
                    .current_limit
                    .compare_exchange_weak(current, new, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    self.metrics.current_limit.set(new as f64);
                    break;
                }
            }
        }
    }

    /// Current concurrency limit.
    pub fn current_limit(&self) -> u32 {
        self.current_limit.load(Ordering::Acquire)
    }

    /// Number of permits currently in flight.
    pub fn in_flight(&self) -> u32 {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Available capacity (limit - in_flight).
    pub fn available(&self) -> u32 {
        let limit = self.current_limit.load(Ordering::Acquire);
        let flight = self.in_flight.load(Ordering::Acquire);
        limit.saturating_sub(flight)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use metrics_util::MetricKind;
    use plexspaces_common::RequestContextExt;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    /// A limiter for a fixed test scope.
    fn new_limiter(config: &ConcurrencyConfig) -> ConcurrencyLimiter {
        ConcurrencyLimiter::new(&ctx("tenant", "ns"), config).unwrap()
    }

    fn default_config() -> ConcurrencyConfig {
        ConcurrencyConfig {
            initial_limit: 10,
            min_limit: 1,
            max_limit: 100,
            strategy: ConcurrencyStrategy::ConcurrencyStrategyAimd as i32,
        }
    }

    #[test]
    fn test_new_from_config() {
        let limiter = new_limiter(&default_config());
        assert_eq!(limiter.current_limit(), 10);
        assert_eq!(limiter.in_flight(), 0);
        assert_eq!(limiter.available(), 10);
    }

    #[test]
    fn test_try_acquire_within_limit() {
        let limiter = new_limiter(&default_config());
        let permit = limiter.try_acquire();
        assert!(permit.is_some());
        assert_eq!(limiter.in_flight(), 1);
        assert_eq!(limiter.available(), 9);
    }

    #[test]
    fn test_try_acquire_at_capacity_fails() {
        let config = ConcurrencyConfig {
            initial_limit: 2,
            min_limit: 1,
            max_limit: 100,
            strategy: ConcurrencyStrategy::ConcurrencyStrategyAimd as i32,
        };
        let limiter = new_limiter(&config);
        let _p1 = limiter.try_acquire().unwrap();
        let _p2 = limiter.try_acquire().unwrap();
        assert!(limiter.try_acquire().is_none());
        assert_eq!(limiter.in_flight(), 2);
    }

    #[test]
    fn test_permit_drop_releases_slot() {
        let limiter = new_limiter(&default_config());
        {
            let _permit = limiter.try_acquire().unwrap();
            assert_eq!(limiter.in_flight(), 1);
        }
        assert_eq!(limiter.in_flight(), 0);
    }

    #[test]
    fn test_on_success_increases_limit() {
        let limiter = new_limiter(&default_config());
        let permit = limiter.try_acquire().unwrap();
        limiter.on_success(permit);
        assert_eq!(limiter.current_limit(), 11);
        assert_eq!(limiter.in_flight(), 0);
    }

    #[test]
    fn test_on_rejection_halves_limit() {
        let limiter = new_limiter(&default_config());
        let permit = limiter.try_acquire().unwrap();
        limiter.on_rejection(permit);
        assert_eq!(limiter.current_limit(), 5);
    }

    #[test]
    fn test_limit_capped_at_max() {
        let config = ConcurrencyConfig {
            initial_limit: 99,
            min_limit: 1,
            max_limit: 100,
            strategy: ConcurrencyStrategy::ConcurrencyStrategyAimd as i32,
        };
        let limiter = new_limiter(&config);
        let p1 = limiter.try_acquire().unwrap();
        limiter.on_success(p1);
        assert_eq!(limiter.current_limit(), 100);
        let p2 = limiter.try_acquire().unwrap();
        limiter.on_success(p2);
        assert_eq!(limiter.current_limit(), 100);
    }

    #[test]
    fn test_limit_floored_at_min() {
        let config = ConcurrencyConfig {
            initial_limit: 2,
            min_limit: 1,
            max_limit: 100,
            strategy: ConcurrencyStrategy::ConcurrencyStrategyAimd as i32,
        };
        let limiter = new_limiter(&config);
        let p = limiter.try_acquire().unwrap();
        limiter.on_rejection(p);
        assert_eq!(limiter.current_limit(), 1);
        let p = limiter.try_acquire().unwrap();
        limiter.on_rejection(p);
        assert_eq!(limiter.current_limit(), 1);
    }

    #[test]
    fn test_fixed_strategy_no_adjustment() {
        let config = ConcurrencyConfig {
            initial_limit: 10,
            min_limit: 1,
            max_limit: 100,
            strategy: ConcurrencyStrategy::ConcurrencyStrategyFixed as i32,
        };
        let limiter = new_limiter(&config);
        let p1 = limiter.try_acquire().unwrap();
        limiter.on_success(p1);
        assert_eq!(limiter.current_limit(), 10);
        let p2 = limiter.try_acquire().unwrap();
        limiter.on_rejection(p2);
        assert_eq!(limiter.current_limit(), 10);
    }

    #[test]
    fn test_aimd_convergence() {
        let config = ConcurrencyConfig {
            initial_limit: 50,
            min_limit: 1,
            max_limit: 100,
            strategy: ConcurrencyStrategy::ConcurrencyStrategyAimd as i32,
        };
        let limiter = new_limiter(&config);
        for _ in 0..10 {
            let p = limiter.try_acquire().unwrap();
            limiter.on_success(p);
        }
        assert_eq!(limiter.current_limit(), 60);
        let p = limiter.try_acquire().unwrap();
        limiter.on_rejection(p);
        assert_eq!(limiter.current_limit(), 30);
    }

    #[test]
    fn test_zero_config_uses_defaults() {
        let config = ConcurrencyConfig {
            initial_limit: 0,
            min_limit: 0,
            max_limit: 0,
            strategy: 0,
        };
        let limiter = new_limiter(&config);
        assert_eq!(limiter.current_limit(), 100);
    }

    #[test]
    fn test_initial_clamped_to_range() {
        let config = ConcurrencyConfig {
            initial_limit: 200,
            min_limit: 5,
            max_limit: 50,
            strategy: ConcurrencyStrategy::ConcurrencyStrategyAimd as i32,
        };
        let limiter = new_limiter(&config);
        assert_eq!(limiter.current_limit(), 50);
    }

    #[test]
    fn test_concurrent_acquire_respects_limit() {
        let config = ConcurrencyConfig {
            initial_limit: 5,
            min_limit: 1,
            max_limit: 100,
            strategy: ConcurrencyStrategy::ConcurrencyStrategyAimd as i32,
        };
        let limiter = new_limiter(&config);
        let mut permits = Vec::new();
        for _ in 0..5 {
            permits.push(limiter.try_acquire().unwrap());
        }
        assert!(limiter.try_acquire().is_none());
        assert_eq!(limiter.in_flight(), 5);
        drop(permits);
        assert_eq!(limiter.in_flight(), 0);
    }

    #[test]
    fn test_on_rejection_and_on_success_release_permit() {
        let limiter = new_limiter(&default_config());
        let p = limiter.try_acquire().unwrap();
        limiter.on_rejection(p);
        assert_eq!(limiter.in_flight(), 0);
        let p = limiter.try_acquire().unwrap();
        limiter.on_success(p);
        assert_eq!(limiter.in_flight(), 0);
    }

    #[test]
    fn test_dropped_permit_leaves_limit_unchanged() {
        let limiter = new_limiter(&default_config());
        drop(limiter.try_acquire().unwrap());
        assert_eq!(limiter.current_limit(), 10);
        assert_eq!(limiter.in_flight(), 0);
    }

    #[test]
    fn test_released_permit_can_be_reacquired_at_capacity() {
        let config = ConcurrencyConfig {
            initial_limit: 1,
            ..default_config()
        };
        let limiter = new_limiter(&config);
        let held = limiter.try_acquire().unwrap();
        assert!(limiter.try_acquire().is_none());
        drop(held);
        assert!(limiter.try_acquire().is_some());
    }

    #[test]
    fn test_empty_tenant_is_rejected() {
        let err = ConcurrencyLimiter::new(&ctx("", "ns"), &default_config())
            .err()
            .unwrap();
        assert!(
            matches!(err, crate::ChannelError::InvalidConfiguration(m) if m.contains("tenant_id"))
        );
    }

    #[test]
    fn test_scope_is_copied_from_the_context() {
        let l = ConcurrencyLimiter::new(&ctx("acme", "prod"), &default_config()).unwrap();
        assert_eq!(
            (l.scope().tenant_id.as_str(), l.scope().namespace.as_str()),
            ("acme", "prod")
        );
    }

    #[test]
    fn test_scopes_never_share_limits_or_permits() {
        let a = ConcurrencyLimiter::new(&ctx("a", "ns"), &default_config()).unwrap();
        let b = ConcurrencyLimiter::new(&ctx("b", "ns"), &default_config()).unwrap();
        let p = a.try_acquire().unwrap();
        a.on_rejection(p);
        assert_eq!(a.current_limit(), 5);
        assert_eq!(
            b.current_limit(),
            10,
            "a rejection in scope a must not shrink scope b"
        );
        let _held = a.try_acquire().unwrap();
        assert_eq!((a.in_flight(), b.in_flight()), (1, 0));
    }

    #[test]
    fn test_metrics_are_labelled_per_scope_and_only_by_scope() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let a = ConcurrencyLimiter::new(&ctx("a", "x"), &default_config()).unwrap();
        let b = ConcurrencyLimiter::new(&ctx("b", "x"), &default_config()).unwrap();
        for _ in 0..3 {
            let p = a.try_acquire().unwrap();
            a.on_success(p);
        }
        let p = b.try_acquire().unwrap();
        b.on_rejection(p);

        let mut successes = std::collections::BTreeMap::new();
        let mut rejections = std::collections::BTreeMap::new();
        for (key, _, _, value) in snapshotter.snapshot().into_vec() {
            let labels: Vec<_> = key
                .key()
                .labels()
                .map(|l| (l.key().to_string(), l.value().to_string()))
                .collect();
            assert!(
                labels
                    .iter()
                    .all(|(k, _)| k == "tenant_id" || k == "namespace"),
                "unbounded label on {}: {labels:?}",
                key.key().name()
            );
            let tenant = labels
                .iter()
                .find(|(k, _)| k == "tenant_id")
                .unwrap()
                .1
                .clone();
            if let (MetricKind::Counter, DebugValue::Counter(n)) = (key.kind(), value) {
                match key.key().name() {
                    "plexspaces_outbox_limiter_success_total" => successes.insert(tenant, n),
                    "plexspaces_outbox_limiter_rejection_total" => rejections.insert(tenant, n),
                    _ => None,
                };
            }
        }
        assert_eq!(successes.get("a"), Some(&3));
        assert_eq!(successes.get("b"), Some(&0));
        assert_eq!(rejections.get("a"), Some(&0));
        assert_eq!(rejections.get("b"), Some(&1));
    }
}
