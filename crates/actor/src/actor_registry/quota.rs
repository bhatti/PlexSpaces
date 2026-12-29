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

//! Per-tenant cap on the actors registered on a node (docs/security.md, "Actor quota").
//!
//! # Purpose
//! One tenant must not fill the node with actors. The cap counts every inventory entry of the
//! tenant, passivated virtual actors included.
//!
//! # Design
//! The registry admits a NEW inventory entry under its inventory lock, so every path that
//! registers an actor is covered (none can forget the check) and concurrent registrations cannot
//! overshoot. The count sits behind a std mutex that is never held across an await.
//! [`TenantActorQuota::check`] is a fast, non-holding pre-check for callers that would
//! otherwise start work first. Rejected: a reservation taken by each spawn path (a new path can
//! forget it) and counting the inventory at check time (O(actors), not atomic with the insert).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use plexspaces_proto::node::v1::ActorQuota;

use super::ActorRegistryError;

/// Cap of a node without an `ActorQuota` in its config: finite, never "unlimited".
pub const DEFAULT_MAX_ACTORS_PER_TENANT: u32 = 1_000_000;

/// The fixed refusal text: no counts and nothing about other tenants.
pub(super) const ACTOR_QUOTA_REACHED: &str = "the actor limit of the tenant is reached";

/// The caps of a node: one default and per-tenant overrides.
#[derive(Debug, Clone)]
pub struct ActorQuotaLimits {
    default_max: usize,
    overrides: HashMap<String, usize>,
}

impl Default for ActorQuotaLimits {
    fn default() -> Self {
        Self {
            default_max: DEFAULT_MAX_ACTORS_PER_TENANT as usize,
            overrides: HashMap::new(),
        }
    }
}

impl ActorQuotaLimits {
    /// The caps of a release config; an absent quota gives the finite default.
    ///
    /// # Errors
    /// A zero cap (default or override): the config has no "unlimited", and proto3 cannot tell an
    /// unset number from 0.
    pub fn from_config(quota: Option<&ActorQuota>) -> Result<Self, String> {
        let Some(quota) = quota else {
            return Ok(Self::default());
        };
        if quota.default_max_actors == 0 {
            return Err("actor_quota.default_max_actors must be positive".to_string());
        }
        if let Some((tenant, _)) = quota.tenant_overrides.iter().find(|(_, max)| **max == 0) {
            return Err(format!(
                "actor_quota.tenant_overrides['{tenant}'] must be positive"
            ));
        }
        Ok(Self {
            default_max: quota.default_max_actors as usize,
            overrides: quota
                .tenant_overrides
                .iter()
                .map(|(t, max)| (t.clone(), *max as usize))
                .collect(),
        })
    }

    fn max_for(&self, tenant: &str) -> usize {
        self.overrides
            .get(tenant)
            .copied()
            .unwrap_or(self.default_max)
    }
}

/// The caps and the per-tenant counts of inventory entries of one registry.
#[derive(Default)]
pub(super) struct TenantActorQuota {
    limits: ActorQuotaLimits,
    counts: Mutex<HashMap<String, usize>>,
}

impl TenantActorQuota {
    pub(super) fn new(limits: ActorQuotaLimits) -> Self {
        Self {
            limits,
            counts: Mutex::default(),
        }
    }

    fn counts(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        // Every critical section is a plain counter update, so a poisoned lock is still consistent.
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn refuse(tenant: &str) -> ActorRegistryError {
        metrics::counter!("plexspaces_actor_quota_refusals_total", "tenant_id" => tenant.to_string())
            .increment(1);
        ActorRegistryError::LimitReached(ACTOR_QUOTA_REACHED)
    }

    /// Counts one new inventory entry of `tenant`, or refuses when the cap is reached. Call it
    /// under the inventory lock, right before the insert.
    pub(super) fn admit(&self, tenant: &str) -> Result<(), ActorRegistryError> {
        let mut counts = self.counts();
        let max = self.limits.max_for(tenant);
        match counts.get_mut(tenant) {
            Some(held) if *held >= max => return Err(Self::refuse(tenant)),
            Some(held) => *held += 1,
            None => {
                counts.insert(tenant.to_string(), 1);
            }
        }
        Ok(())
    }

    /// Refuses when `new_entries` more entries would exceed the cap of `tenant`, counting nothing.
    pub(super) fn check(&self, tenant: &str, new_entries: usize) -> Result<(), ActorRegistryError> {
        let held = self.counts().get(tenant).copied().unwrap_or(0);
        if held + new_entries > self.limits.max_for(tenant) {
            return Err(Self::refuse(tenant));
        }
        Ok(())
    }

    /// An inventory entry of `tenant` is gone.
    pub(super) fn note_removed(&self, tenant: &str) {
        let mut counts = self.counts();
        // A removal without a counted entry means the count drifted from the inventory: loud in
        // debug builds, clamped in release so a drift never wraps the cap open.
        debug_assert!(
            counts.contains_key(tenant),
            "removed an entry the quota never counted"
        );
        if let Some(held) = counts.get_mut(tenant) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                counts.remove(tenant);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn quota(default_max: u32, overrides: &[(&str, u32)]) -> TenantActorQuota {
        let config = ActorQuota {
            default_max_actors: default_max,
            tenant_overrides: overrides.iter().map(|(t, m)| (t.to_string(), *m)).collect(),
        };
        TenantActorQuota::new(ActorQuotaLimits::from_config(Some(&config)).unwrap())
    }

    fn refused(result: Result<(), ActorRegistryError>) -> bool {
        matches!(
            result,
            Err(ActorRegistryError::LimitReached(ACTOR_QUOTA_REACHED))
        )
    }

    #[test]
    fn an_entry_over_the_cap_is_refused_with_the_fixed_text_and_a_removal_frees_a_slot() {
        let quota = quota(2, &[]);
        quota.admit("t").unwrap();
        quota.admit("t").unwrap();

        assert!(refused(quota.admit("t")));
        quota.note_removed("t");
        assert!(quota.admit("t").is_ok());
    }

    #[test]
    fn a_check_counts_nothing_and_refuses_a_batch_that_does_not_fit() {
        let quota = quota(2, &[]);
        quota.admit("t").unwrap();

        assert!(refused(quota.check("t", 2)));
        assert!(quota.check("t", 1).is_ok());
        assert!(quota.check("t", 1).is_ok(), "the check held nothing");
    }

    #[test]
    fn one_tenant_at_its_cap_does_not_limit_another() {
        let quota = quota(1, &[]);
        quota.admit("a").unwrap();

        assert!(refused(quota.admit("a")));
        assert!(quota.admit("b").is_ok());
    }

    #[test]
    fn an_override_replaces_the_default_for_its_tenant_only() {
        let quota = quota(1, &[("big", 3)]);

        assert!(quota.check("big", 3).is_ok());
        assert!(refused(quota.check("other", 2)));
    }

    #[test]
    fn concurrent_admissions_never_exceed_the_cap() {
        let quota = quota(10, &[]);
        let admitted = std::thread::scope(|scope| {
            let attempts: Vec<_> = (0..50).map(|_| scope.spawn(|| quota.admit("t"))).collect();
            attempts
                .into_iter()
                .map(|attempt| attempt.join().unwrap())
                .filter(Result::is_ok)
                .count()
        });

        assert_eq!(admitted, 10);
    }

    #[test]
    fn a_missing_quota_gives_the_finite_default_and_a_zero_cap_is_rejected() {
        let limits = ActorQuotaLimits::from_config(None).unwrap();
        assert_eq!(
            limits.max_for("any"),
            DEFAULT_MAX_ACTORS_PER_TENANT as usize
        );

        let zero_default = ActorQuota {
            default_max_actors: 0,
            tenant_overrides: HashMap::new(),
        };
        assert_eq!(
            ActorQuotaLimits::from_config(Some(&zero_default)).unwrap_err(),
            "actor_quota.default_max_actors must be positive"
        );
        let zero_override = ActorQuota {
            default_max_actors: 5,
            tenant_overrides: HashMap::from([("t".to_string(), 0)]),
        };
        assert_eq!(
            ActorQuotaLimits::from_config(Some(&zero_override)).unwrap_err(),
            "actor_quota.tenant_overrides['t'] must be positive"
        );
    }

    #[test]
    fn a_tenant_without_entries_leaves_no_count_behind() {
        let quota = quota(1, &[]);
        quota.admit("t").unwrap();
        quota.note_removed("t");

        assert!(quota.counts().is_empty());
    }

    struct NoopSender;

    #[async_trait::async_trait]
    impl crate::MessageSender for NoopSender {
        async fn tell(
            &self,
            _ctx: &crate::RequestContext,
            _message: plexspaces_proto::common::v1::Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    async fn registry_with_cap(cap: u32) -> super::super::ActorRegistry {
        let limits = ActorQuotaLimits::from_config(Some(&ActorQuota {
            default_max_actors: cap,
            tenant_overrides: HashMap::new(),
        }))
        .unwrap();
        super::super::ActorRegistry::new(
            "n".to_string(),
            crate::in_memory_object_registry().await,
            Arc::new(crate::NoMetricScopes),
        )
        .with_actor_quota(limits)
    }

    fn actor(name: &str) -> crate::ActorId {
        crate::ActorId::new(name, "counter", "ns", "n").unwrap()
    }

    fn scope(tenant: &str) -> crate::RequestContext {
        use crate::RequestContextExt;
        crate::RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
    }

    async fn register(
        registry: &super::super::ActorRegistry,
        ctx: &crate::RequestContext,
        id: &crate::ActorId,
    ) -> Result<(), ActorRegistryError> {
        registry
            .register_actor(
                ctx,
                super::super::ActorRegistrationParams {
                    actor_id: id.clone(),
                    sender: Arc::new(NoopSender),
                    actor_type: "counter".to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
    }

    #[tokio::test]
    async fn a_registration_over_the_cap_is_refused_and_leaves_no_trace_until_a_slot_is_freed() {
        let registry = registry_with_cap(1).await;
        let ctx = scope("t");
        register(&registry, &ctx, &actor("a")).await.unwrap();

        assert!(refused(register(&registry, &ctx, &actor("b")).await));
        assert!(
            !registry.registered_actor_ids().await.contains(&actor("b")),
            "the refused actor is not registered"
        );
        registry
            .unregister_with_cleanup(&ctx, &actor("a"))
            .await
            .unwrap();
        assert!(register(&registry, &ctx, &actor("b")).await.is_ok());
    }

    #[tokio::test]
    async fn re_registering_an_actor_takes_no_new_slot() {
        let registry = registry_with_cap(1).await;
        let ctx = scope("t");
        register(&registry, &ctx, &actor("a")).await.unwrap();

        assert!(register(&registry, &ctx, &actor("a")).await.is_ok());
        assert!(refused(register(&registry, &ctx, &actor("b")).await));
    }

    #[tokio::test]
    async fn a_passivated_virtual_actor_holds_its_slot_and_its_activation_takes_none() {
        let registry = registry_with_cap(1).await;
        let ctx = scope("t");
        registry
            .register_virtual_actor_index(&ctx, actor("v"), "counter".to_string())
            .await
            .unwrap();

        assert!(refused(register(&registry, &ctx, &actor("b")).await));
        assert!(
            register(&registry, &ctx, &actor("v")).await.is_ok(),
            "activation"
        );
        assert!(
            refused(register(&registry, &ctx, &actor("b")).await),
            "still one entry"
        );
    }

    #[tokio::test]
    async fn a_passivated_virtual_actor_over_the_cap_is_refused() {
        let registry = registry_with_cap(1).await;
        let ctx = scope("t");
        register(&registry, &ctx, &actor("a")).await.unwrap();

        let refusal = registry
            .register_virtual_actor_index(&ctx, actor("v"), "counter".to_string())
            .await;

        assert!(refused(refusal));
    }

    #[tokio::test]
    async fn the_capacity_check_ignores_actors_already_in_the_inventory() {
        let registry = registry_with_cap(1).await;
        let ctx = scope("t");
        register(&registry, &ctx, &actor("a")).await.unwrap();

        assert!(registry
            .ensure_actor_capacity_for(&ctx, &[actor("a")])
            .await
            .is_ok());
        assert!(refused(
            registry
                .ensure_actor_capacity_for(&ctx, &[actor("a"), actor("b")])
                .await
        ));
    }
}
