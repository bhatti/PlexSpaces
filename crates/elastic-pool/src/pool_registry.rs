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

//! Tenant- and namespace-scoped registry of elastic pools: the node's [`ElasticPoolService`].
//!
//! ## Design decisions
//! - A pool is keyed by (tenant, namespace, name), so two scopes can use the same pool name and
//!   never share a worker, a counter or a quota. Every call takes the caller's `RequestContext`.
//! - Pool definitions are node-level templates (`runtime.pools`); a scope's pool is created
//!   on its first checkout of a template's name. Rejected: pools created by whoever asks first
//!   under any name (a guest could choose behavior classes and sizes), and one shared pool per
//!   template (workers would be shared across tenants).
//! - Quotas bound one scope: pools alive at once and the workers they may grow to
//!   (the sum of `max_size`). Rejected: node-wide limits only (one tenant could starve others).
//! - Creation is serialized by one mutex so the quota check and the insert cannot race;
//!   lookups of existing pools take only a read lock.

use async_trait::async_trait;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::pool::v1::{ActorHandle, PoolConfig, PoolMetrics};
use plexspaces_service_traits::{ActorFactory, ElasticPoolService, PoolServiceError};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};

use crate::{ElasticPool, WorkerHost};

/// Pools one scope may hold when `max_pools` is 0.
pub const DEFAULT_MAX_POOLS: usize = 16;

/// Workers (summed `max_size`) one scope may hold when `max_workers` is 0.
pub const DEFAULT_MAX_WORKERS: usize = 256;

/// Longest pool name: worker names append a 26-character ULID to it within the 128-character
/// actor name limit.
const MAX_POOL_NAME_LEN: usize = 64;

/// What one (tenant, namespace) may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolQuota {
    /// Most pools alive at once in one scope.
    pub max_pools: usize,
    /// Most workers over all pools of one scope (each pool counts its `max_size`).
    pub max_workers: usize,
}

impl PoolQuota {
    /// The quota of `runtime.pool_quota`; a missing config or a 0 field takes the default.
    pub fn from_config(config: Option<&plexspaces_proto::node::v1::PoolQuotaConfig>) -> Self {
        let or_default =
            |value: u32, default: usize| if value == 0 { default } else { value as usize };
        Self {
            max_pools: or_default(config.map_or(0, |c| c.max_pools), DEFAULT_MAX_POOLS),
            max_workers: or_default(config.map_or(0, |c| c.max_workers), DEFAULT_MAX_WORKERS),
        }
    }
}

impl Default for PoolQuota {
    fn default() -> Self {
        Self::from_config(None)
    }
}

/// A pool's identity: its scope and name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    tenant: String,
    namespace: String,
    name: String,
}

impl PoolKey {
    fn new(ctx: &RequestContext, name: &str) -> Result<Self, PoolServiceError> {
        if ctx.tenant_id().is_empty() {
            return Err(PoolServiceError::InvalidConfig(
                "pool calls need a tenant".to_string(),
            ));
        }
        Ok(Self {
            tenant: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            name: name.to_string(),
        })
    }

    fn same_scope(&self, other: &PoolKey) -> bool {
        self.tenant == other.tenant && self.namespace == other.namespace
    }
}

/// Registry of the elastic pools of every scope of the node.
pub struct PoolRegistry {
    factory: Arc<dyn ActorFactory>,
    templates: HashMap<String, PoolConfig>,
    quota: PoolQuota,
    pools: RwLock<HashMap<PoolKey, (ElasticPool, u32)>>,
    /// One lock per (tenant, namespace), held while one of its pools is created: the quota check
    /// and the insert are one step for a scope, while other scopes (whose worker spawns may be
    /// slow) are never held up by it.
    creating: Mutex<HashMap<(String, String), Arc<Mutex<()>>>>,
    /// Set by `shutdown` before it snapshots the pools; `create` re-checks it under the pools
    /// write lock, so no pool can be inserted after the snapshot and outlive the node.
    closed: AtomicBool,
}

impl PoolRegistry {
    /// Creates the registry. `templates` are the definitions scopes create pools from on first
    /// checkout (by `name`); `factory` spawns and stops every worker.
    ///
    /// # Errors
    /// `InvalidConfig` for a template that could never create a pool: a bad or repeated name,
    /// no behavior class, sizes that do not satisfy `min_size <= initial_size <= max_size` with
    /// `max_size >= 1`, or a `max_size` above the scope's worker quota. Checked here, at node
    /// start, not on some guest's first checkout.
    pub fn new(
        factory: Arc<dyn ActorFactory>,
        templates: Vec<PoolConfig>,
        quota: PoolQuota,
    ) -> Result<Self, PoolServiceError> {
        let mut by_name = HashMap::new();
        for template in templates {
            Self::validate_template(&template, &quota)?;
            if by_name.contains_key(&template.name) {
                return Err(PoolServiceError::InvalidConfig(format!(
                    "pool template {} is defined twice",
                    template.name
                )));
            }
            by_name.insert(template.name.clone(), template);
        }
        Ok(Self {
            factory,
            templates: by_name,
            quota,
            pools: RwLock::new(HashMap::new()),
            creating: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        })
    }

    fn validate_template(template: &PoolConfig, quota: &PoolQuota) -> Result<(), PoolServiceError> {
        Self::validate_name(&template.name)?;
        let name = &template.name;
        let has_class = template
            .actor_config
            .as_ref()
            .is_some_and(|a| !a.actor_type.is_empty());
        if !has_class {
            return Err(PoolServiceError::InvalidConfig(format!(
                "pool {name}: actor_config.actor_type is required"
            )));
        }
        let sizes_nest = template.max_size >= 1
            && template.min_size <= template.initial_size
            && template.initial_size <= template.max_size;
        if !sizes_nest {
            return Err(PoolServiceError::InvalidConfig(format!(
                "pool {name}: sizes must satisfy min_size <= initial_size <= max_size \
                 and max_size >= 1"
            )));
        }
        if template.max_size as usize > quota.max_workers {
            return Err(PoolServiceError::InvalidConfig(format!(
                "pool {name}: max_size {} exceeds the per-scope worker quota {}, so no \
                 scope could ever create it",
                template.max_size, quota.max_workers
            )));
        }
        Ok(())
    }

    fn validate_name(name: &str) -> Result<(), PoolServiceError> {
        let valid = !name.is_empty()
            && name.len() <= MAX_POOL_NAME_LEN
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if valid {
            Ok(())
        } else {
            Err(PoolServiceError::InvalidConfig(format!(
                "pool name {name:?} must be 1-{MAX_POOL_NAME_LEN} characters of letters, digits, \
                 '_' and '-', starting with a letter or digit"
            )))
        }
    }

    /// The existing pool of the caller's scope.
    async fn pool(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<ElasticPool, PoolServiceError> {
        let key = PoolKey::new(ctx, name)?;
        self.pools
            .read()
            .await
            .get(&key)
            .map(|(pool, _)| pool.clone())
            .ok_or_else(|| PoolServiceError::PoolNotFound(name.to_string()))
    }

    /// The creation lock of the caller's scope.
    async fn scope_lock(&self, key: &PoolKey) -> Arc<Mutex<()>> {
        let mut locks = self.creating.lock().await;
        Arc::clone(
            locks
                .entry((key.tenant.clone(), key.namespace.clone()))
                .or_default(),
        )
    }

    /// Creates the pool of `config` in the caller's scope if it does not exist and the quota
    /// allows. Returns the pool and whether this call created it.
    async fn create(
        &self,
        ctx: &RequestContext,
        config: PoolConfig,
    ) -> Result<(ElasticPool, bool), PoolServiceError> {
        Self::validate_name(&config.name)?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(PoolServiceError::PoolDraining);
        }
        let key = PoolKey::new(ctx, &config.name)?;
        let scope_lock = self.scope_lock(&key).await;
        let _creating = scope_lock.lock().await;
        let (pools, workers) = {
            let pools = self.pools.read().await;
            if let Some((existing, _)) = pools.get(&key) {
                return Ok((existing.clone(), false));
            }
            let in_scope = pools.iter().filter(|(k, _)| k.same_scope(&key));
            in_scope.fold((0usize, 0usize), |(n, w), (_, (_, max))| {
                (n + 1, w + *max as usize)
            })
        };
        if pools >= self.quota.max_pools {
            return Err(PoolServiceError::QuotaExceeded(format!(
                "the scope already has {pools} pools (limit {})",
                self.quota.max_pools
            )));
        }
        if workers + config.max_size as usize > self.quota.max_workers {
            return Err(PoolServiceError::QuotaExceeded(format!(
                "{} more workers would exceed the scope's limit of {} (it holds up to {workers})",
                config.max_size, self.quota.max_workers
            )));
        }
        let max_size = config.max_size;
        let host = WorkerHost {
            factory: Arc::clone(&self.factory),
            tenant_id: key.tenant.clone(),
            namespace: key.namespace.clone(),
        };
        let pool = ElasticPool::new(config, host).await?;
        let mut pools = self.pools.write().await;
        if self.closed.load(Ordering::SeqCst) {
            drop(pools);
            // Shutdown began while the workers spawned: stop them rather than leak them.
            if let Err(error) = pool.delete(true).await {
                warn!(%error, "could not stop a pool created during shutdown");
            }
            return Err(PoolServiceError::PoolDraining);
        }
        pools.insert(key, (pool.clone(), max_size));
        Ok((pool, true))
    }
}

#[async_trait]
impl ElasticPoolService for PoolRegistry {
    async fn create_pool(
        &self,
        ctx: &RequestContext,
        config: PoolConfig,
    ) -> Result<String, PoolServiceError> {
        // The same rules and quota as a template; the worker class needs no allow-list because
        // the caller (tenant admin) may already spawn any registered class as an actor.
        Self::validate_template(&config, &self.quota)?;
        let name = config.name.clone();
        let (_pool, created) = self.create(ctx, config).await?;
        if !created {
            return Err(PoolServiceError::PoolAlreadyExists(name));
        }
        Ok(name)
    }

    async fn checkout(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        timeout: Duration,
    ) -> Result<ActorHandle, PoolServiceError> {
        let pool = match self.pool(ctx, pool_name).await {
            Ok(pool) => pool,
            Err(PoolServiceError::PoolNotFound(_)) => {
                let template = self
                    .templates
                    .get(pool_name)
                    .cloned()
                    .ok_or_else(|| PoolServiceError::PoolNotFound(pool_name.to_string()))?;
                // Concurrent first checkouts of one scope share the pool the first one made.
                self.create(ctx, template).await?.0
            }
            Err(other) => return Err(other),
        };
        pool.checkout(timeout).await
    }

    async fn checkin(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        actor_id: &str,
        checkout_id: &str,
        healthy: bool,
    ) -> Result<(), PoolServiceError> {
        let handle = ActorHandle {
            actor_id: actor_id.to_string(),
            pool_name: pool_name.to_string(),
            checkout_id: checkout_id.to_string(),
            ..Default::default()
        };
        self.pool(ctx, pool_name)
            .await?
            .checkin(handle, healthy)
            .await
    }

    async fn get_metrics(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
    ) -> Result<PoolMetrics, PoolServiceError> {
        self.pool(ctx, pool_name).await?.get_metrics().await
    }

    async fn scale_to(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        size: u32,
    ) -> Result<(), PoolServiceError> {
        self.pool(ctx, pool_name).await?.scale_to(size).await
    }

    async fn scale_by(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        delta: i32,
    ) -> Result<(), PoolServiceError> {
        self.pool(ctx, pool_name).await?.scale_by(delta).await
    }

    async fn pause_scaling(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
    ) -> Result<(), PoolServiceError> {
        self.pool(ctx, pool_name).await?.pause_scaling().await
    }

    async fn resume_scaling(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
    ) -> Result<(), PoolServiceError> {
        self.pool(ctx, pool_name).await?.resume_scaling().await
    }

    async fn drain(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        timeout: Duration,
    ) -> Result<u32, PoolServiceError> {
        self.pool(ctx, pool_name).await?.drain(timeout).await
    }

    async fn delete_pool(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        force: bool,
    ) -> Result<(), PoolServiceError> {
        let pool = self.pool(ctx, pool_name).await?;
        // Only a pool that deleted cleanly leaves the registry: a refused delete keeps it.
        pool.delete(force).await?;
        self.pools
            .write()
            .await
            .remove(&PoolKey::new(ctx, pool_name)?);
        Ok(())
    }

    async fn shutdown(&self, timeout: Duration) {
        self.closed.store(true, Ordering::SeqCst);
        // The pools stay registered while they drain: a holder must still find its pool to
        // check in.
        let pools: Vec<ElasticPool> = self
            .pools
            .read()
            .await
            .values()
            .map(|(pool, _)| pool.clone())
            .collect();
        // Concurrent, so the holders' grace period is shared, not paid once per pool.
        let mut stopping = tokio::task::JoinSet::new();
        for pool in pools {
            stopping.spawn(async move {
                // A holder that misses the deadline is cut off by the forced delete.
                if let Err(error) = pool.drain(timeout).await {
                    debug!(%error, "pool still checked out at shutdown; forcing it down");
                }
                if let Err(error) = pool.delete(true).await {
                    warn!(%error, "could not stop a pool at shutdown");
                }
            });
        }
        while let Some(joined) = stopping.join_next().await {
            if let Err(error) = joined {
                warn!(%error, "pool shutdown task failed");
            }
        }
        self.pools.write().await.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::FakeFactory;
    use plexspaces_proto::pool::v1::ActorConfig;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    fn template(name: &str, max_size: u32) -> PoolConfig {
        PoolConfig {
            name: name.to_string(),
            min_size: 1,
            max_size,
            initial_size: 2.min(max_size),
            actor_config: Some(ActorConfig {
                actor_type: "Worker".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn registry(templates: Vec<PoolConfig>, quota: PoolQuota) -> (PoolRegistry, Arc<FakeFactory>) {
        let factory = Arc::new(FakeFactory::default());
        (
            PoolRegistry::new(factory.clone(), templates, quota).unwrap(),
            factory,
        )
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[tokio::test(start_paused = true)]
    async fn the_first_checkout_of_a_template_creates_the_pool_of_that_scope() {
        let (registry, factory) = registry(vec![template("workers", 4)], PoolQuota::default());
        let acme = ctx("acme", "prod");

        let handle = registry.checkout(&acme, "workers", SECOND).await.unwrap();

        assert!(handle.actor_id.contains("workers-"), "{}", handle.actor_id);
        assert_eq!(
            factory.next.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "initial workers"
        );
        let metrics = registry.get_metrics(&acme, "workers").await.unwrap();
        assert_eq!((metrics.busy_actors, metrics.available_actors), (1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn scopes_never_share_a_pool_a_worker_or_a_checkout() {
        let (registry, _) = registry(vec![template("workers", 4)], PoolQuota::default());
        let (acme, globex, acme_dev) = (
            ctx("acme", "prod"),
            ctx("globex", "prod"),
            ctx("acme", "dev"),
        );

        let held = registry.checkout(&acme, "workers", SECOND).await.unwrap();

        // Another tenant and another namespace see no pool until they create their own.
        for other in [&globex, &acme_dev] {
            let err = registry.get_metrics(other, "workers").await.unwrap_err();
            assert!(matches!(err, PoolServiceError::PoolNotFound(_)), "{err:?}");
            let err = registry
                .checkin(other, "workers", &held.actor_id, &held.checkout_id, true)
                .await
                .unwrap_err();
            assert!(matches!(err, PoolServiceError::PoolNotFound(_)), "{err:?}");
        }
        let theirs = registry.checkout(&globex, "workers", SECOND).await.unwrap();
        assert_ne!(theirs.actor_id, held.actor_id);
        // The owner can still return its own checkout.
        registry
            .checkin(&acme, "workers", &held.actor_id, &held.checkout_id, true)
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_first_checkouts_of_a_scope_share_one_pool() {
        let (registry, factory) = registry(vec![template("workers", 4)], PoolQuota::default());
        let registry = Arc::new(registry);
        let acme = ctx("acme", "prod");

        let (a, b) = tokio::join!(
            registry.checkout(&acme, "workers", SECOND),
            registry.checkout(&acme, "workers", SECOND)
        );

        assert_ne!(a.unwrap().actor_id, b.unwrap().actor_id);
        assert_eq!(
            factory.next.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one pool of two"
        );
    }

    #[test]
    fn a_template_that_could_never_create_a_pool_is_refused_at_construction() {
        let quota = PoolQuota {
            max_pools: 2,
            max_workers: 4,
        };
        let mut no_class = template("a", 2);
        no_class.actor_config = None;
        let mut bad_sizes = template("b", 2);
        bad_sizes.min_size = 3;
        let mut empty = template("c", 2);
        empty.max_size = 0;
        empty.initial_size = 0;
        let too_big_for_the_quota = template("d", 5);
        for (bad, why) in [
            (vec![no_class], "actor_type"),
            (vec![bad_sizes], "sizes"),
            (vec![empty], "sizes"),
            (vec![too_big_for_the_quota], "quota"),
            (vec![template("-x", 2)], "pool name"),
            (vec![template("e", 2), template("e", 2)], "twice"),
        ] {
            let factory: Arc<dyn ActorFactory> = Arc::new(FakeFactory::default());
            let err = PoolRegistry::new(factory, bad, quota).err().expect(why);
            assert!(
                matches!(&err, PoolServiceError::InvalidConfig(m) if m.contains(why)),
                "{why}: {err:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_name_without_a_template_is_not_found_and_an_explicit_create_works() {
        let (registry, _) = registry(vec![], PoolQuota::default());
        let acme = ctx("acme", "prod");
        let err = registry.checkout(&acme, "adhoc", SECOND).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::PoolNotFound(_)), "{err:?}");

        assert_eq!(
            registry
                .create_pool(&acme, template("adhoc", 2))
                .await
                .unwrap(),
            "adhoc"
        );
        registry.checkout(&acme, "adhoc", SECOND).await.unwrap();
        let err = registry
            .create_pool(&acme, template("adhoc", 2))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, PoolServiceError::PoolAlreadyExists(n) if n == "adhoc"),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_quota_bounds_pools_and_workers_per_scope_not_per_node() {
        let quota = PoolQuota {
            max_pools: 2,
            max_workers: 6,
        };
        let (registry, _) = registry(vec![], quota);
        let acme = ctx("acme", "prod");

        registry.create_pool(&acme, template("a", 4)).await.unwrap();
        // 4 + 4 workers would exceed 6.
        let err = registry
            .create_pool(&acme, template("b", 4))
            .await
            .unwrap_err();
        assert!(matches!(err, PoolServiceError::QuotaExceeded(_)), "{err:?}");
        registry.create_pool(&acme, template("b", 2)).await.unwrap();
        // Two pools is the limit.
        let err = registry
            .create_pool(&acme, template("c", 1))
            .await
            .unwrap_err();
        assert!(matches!(err, PoolServiceError::QuotaExceeded(_)), "{err:?}");

        // Another scope has its own quota.
        registry
            .create_pool(&ctx("globex", "prod"), template("a", 4))
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_pool_name_the_actor_names_cannot_carry_is_refused() {
        let (registry, _) = registry(vec![], PoolQuota::default());
        for bad in ["", "-x", "a b", "a/b", &"x".repeat(65)] {
            let err = registry
                .create_pool(&ctx("t", "n"), template(bad, 2))
                .await
                .unwrap_err();
            assert!(
                matches!(err, PoolServiceError::InvalidConfig(_)),
                "{bad:?}: {err:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_without_a_tenant_is_refused() {
        let (registry, _) = registry(vec![template("w", 2)], PoolQuota::default());
        let err = registry
            .checkout(&ctx("", "n"), "w", SECOND)
            .await
            .unwrap_err();
        assert!(matches!(err, PoolServiceError::InvalidConfig(_)), "{err:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_delete_keeps_the_pool_and_a_clean_one_removes_it_and_stops_workers() {
        let (registry, factory) = registry(vec![template("w", 3)], PoolQuota::default());
        let acme = ctx("acme", "prod");
        let held = registry.checkout(&acme, "w", SECOND).await.unwrap();

        let err = registry.delete_pool(&acme, "w", false).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::PoolBusy(_)), "{err:?}");
        assert!(
            registry.get_metrics(&acme, "w").await.is_ok(),
            "the pool is still registered"
        );

        registry
            .checkin(&acme, "w", &held.actor_id, &held.checkout_id, true)
            .await
            .unwrap();
        registry.delete_pool(&acme, "w", false).await.unwrap();
        assert_eq!(factory.stopped.lock().unwrap().len(), 2);
        let err = registry.get_metrics(&acme, "w").await.unwrap_err();
        assert!(matches!(err, PoolServiceError::PoolNotFound(_)), "{err:?}");
        // The name is free again: the template creates a new pool.
        registry.checkout(&acme, "w", SECOND).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_holders_then_stops_every_worker_and_refuses_new_work() {
        let (registry, factory) = registry(vec![template("w", 3)], PoolQuota::default());
        let (acme, globex) = (ctx("acme", "prod"), ctx("globex", "prod"));
        let held = registry.checkout(&acme, "w", SECOND).await.unwrap();
        registry.checkout(&globex, "w", SECOND).await.unwrap();

        // A holder that checks in before the deadline is waited for, not cut off.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let registry = Arc::new(registry);
        let stopper = Arc::clone(&registry);
        tokio::spawn(async move {
            stopper.shutdown(Duration::from_secs(30)).await;
            done_tx.send(()).ok();
        });
        // Paused time advances only when every task is idle, so after this sleep the shutdown
        // task is parked in `drain` waiting for the holders (its 30 s deadline is later).
        tokio::time::sleep(SECOND).await;
        assert!(
            factory.stopped.lock().unwrap().is_empty(),
            "holders are waited for"
        );
        registry
            .checkin(&acme, "w", &held.actor_id, &held.checkout_id, true)
            .await
            .unwrap();
        // globex's holder never returns: the deadline forces its pool down.
        done_rx.await.unwrap();
        assert_eq!(
            factory.stopped.lock().unwrap().len(),
            4,
            "2 pools x 2 workers"
        );
        let err = registry.checkout(&acme, "w", SECOND).await.unwrap_err();
        assert!(matches!(err, PoolServiceError::PoolDraining), "{err:?}");
        let err = registry
            .create_pool(&acme, template("new", 2))
            .await
            .unwrap_err();
        assert!(matches!(err, PoolServiceError::PoolDraining), "{err:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_explicit_create_is_validated_like_a_template() {
        let (registry, _) = registry(vec![], PoolQuota::default());
        let acme = ctx("acme", "prod");
        let mut classless = template("p", 2);
        classless.actor_config = None;
        for bad in [classless, template("p", 0), template("bad name", 2)] {
            let err = registry.create_pool(&acme, bad).await.unwrap_err();
            assert!(matches!(err, PoolServiceError::InvalidConfig(_)), "{err:?}");
        }
    }

    #[test]
    fn the_quota_defaults_apply_to_a_missing_config_and_to_zero_fields() {
        let default = PoolQuota::from_config(None);
        assert_eq!((default.max_pools, default.max_workers), (16, 256));
        let config = plexspaces_proto::node::v1::PoolQuotaConfig {
            max_pools: 3,
            max_workers: 0,
        };
        let set = PoolQuota::from_config(Some(&config));
        assert_eq!((set.max_pools, set.max_workers), (3, 256));
    }
}
