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

//! Stateless worker capability facet: lease interchangeable pool workers.
//!
//! ## Purpose
//! Gives an actor access to the node's elastic pools (N interchangeable, state-free workers
//! per tenant and namespace): [`StatelessWorkerFacet::with_worker`] checks a worker out,
//! runs the caller's work against it and checks it back in, healthy or not.
//!
//! ## Design decisions
//! - A thin client of [`ElasticPoolService`]: the pool owns sizing, quotas, the circuit
//!   breaker and tenant scoping; the facet only pairs every checkout with a checkin. Rejected:
//!   transparent routing of one actor id over a pool (it needs registry and `ActorRef`
//!   routing changes in the actor crate) and pool logic in the facet.
//! - The facet hands out the worker's [`ActorHandle`], not a message API: a facet has no
//!   messaging service, the actor sends with its own context (`ctx.ask(handle.actor_id, ..)`).
//! - A checkin is guaranteed on every path of `with_worker`, including a failed task (the
//!   worker is then reported unhealthy so the pool can replace it). Holding a lease through
//!   [`StatelessWorkerFacet::checkout`] instead makes the caller responsible for `checkin`.
//! - Config narrows only: `pool_prefix` (must end in `/`, a naming partition) and
//!   `checkout_timeout_ms` (default 5 s, at most 1 min).
//!
//! ## Example
//! ```rust,ignore
//! let workers = container.facet::<StatelessWorkerFacet>()?;
//! let answer = workers
//!     .with_worker("inference", |worker| async move {
//!         ctx.ask(&worker.actor_id, request, Duration::from_secs(5)).await
//!     })
//!     .await?;
//! ```

use crate::capabilities::attach_scope;
use crate::{Facet, FacetError};
use async_trait::async_trait;
use plexspaces_common::elastic_pool::{ElasticPoolService, PoolServiceError};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::pool::v1::ActorHandle;
use serde::Deserialize;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// Default priority for the stateless worker facet.
pub const STATELESS_WORKER_FACET_DEFAULT_PRIORITY: i32 = 25;

/// Default wait for a worker: 5 s.
pub const DEFAULT_CHECKOUT_TIMEOUT_MS: u64 = 5_000;

/// Longest wait the config may ask for: 1 min.
pub const MAX_CHECKOUT_TIMEOUT_MS: u64 = 60_000;

/// Facet configuration; every key has a default, so `{}` is valid. An unknown key is refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatelessWorkerFacetConfig {
    /// Prepended to every pool name (empty: none); it must end in `/`.
    pub pool_prefix: String,
    /// Longest a checkout waits for a worker, in milliseconds.
    pub checkout_timeout_ms: u64,
}

impl Default for StatelessWorkerFacetConfig {
    fn default() -> Self {
        Self {
            pool_prefix: String::new(),
            checkout_timeout_ms: DEFAULT_CHECKOUT_TIMEOUT_MS,
        }
    }
}

/// Why a [`StatelessWorkerFacet`] call failed.
#[derive(Debug, thiserror::Error)]
pub enum StatelessWorkerError<E: std::error::Error + 'static> {
    /// The facet was never attached to an actor, so it has no tenant to act for.
    #[error("stateless_worker facet is not attached")]
    NotAttached,

    /// The pool name is empty.
    #[error("pool name must not be empty")]
    EmptyName,

    /// The pool service refused or failed the checkout or the checkin.
    #[error(transparent)]
    Pool(#[from] PoolServiceError),

    /// The work itself failed (the worker was checked back in as unhealthy).
    #[error("worker task failed: {0}")]
    Task(#[source] E),
}

/// Facet that leases workers from the node's elastic pools.
pub struct StatelessWorkerFacet {
    pools: Arc<dyn ElasticPoolService>,
    config: serde_json::Value,
    settings: StatelessWorkerFacetConfig,
    priority: i32,
    /// The actor's scope, set on attach.
    ctx: Option<RequestContext>,
}

impl StatelessWorkerFacet {
    /// Creates the facet over the node's pool service.
    ///
    /// # Errors
    /// [`FacetError::InvalidConfig`] for an unknown key, a key of the wrong type, a
    /// `pool_prefix` that does not end in `/` or a timeout of 0 or above the maximum.
    pub fn new(
        pools: Arc<dyn ElasticPoolService>,
        config: serde_json::Value,
        priority: i32,
    ) -> Result<Self, FacetError> {
        let settings = crate::capabilities::parse_settings::<StatelessWorkerFacetConfig>(
            "stateless_worker",
            &config,
        )?;
        if !settings.pool_prefix.is_empty() && !settings.pool_prefix.ends_with('/') {
            return Err(FacetError::InvalidConfig(
                "stateless_worker config: pool_prefix must end in '/'".into(),
            ));
        }
        if settings.checkout_timeout_ms == 0
            || settings.checkout_timeout_ms > MAX_CHECKOUT_TIMEOUT_MS
        {
            return Err(FacetError::InvalidConfig(format!(
                "stateless_worker config: checkout_timeout_ms must be 1..={MAX_CHECKOUT_TIMEOUT_MS}"
            )));
        }
        Ok(Self {
            pools,
            config,
            settings,
            priority,
            ctx: None,
        })
    }

    fn scope<E: std::error::Error + 'static>(
        &self,
    ) -> Result<&RequestContext, StatelessWorkerError<E>> {
        self.ctx.as_ref().ok_or(StatelessWorkerError::NotAttached)
    }

    fn pool_name<E: std::error::Error + 'static>(
        &self,
        pool: &str,
    ) -> Result<String, StatelessWorkerError<E>> {
        if pool.is_empty() {
            return Err(StatelessWorkerError::EmptyName);
        }
        Ok(format!("{}{pool}", self.settings.pool_prefix))
    }

    /// Checks a worker out of `pool`. The caller must [`checkin`](Self::checkin) it; prefer
    /// [`with_worker`](Self::with_worker), which cannot forget.
    pub async fn checkout<E: std::error::Error + 'static>(
        &self,
        pool: &str,
    ) -> Result<ActorHandle, StatelessWorkerError<E>> {
        let ctx = self.scope()?;
        let name = self.pool_name(pool)?;
        let timeout = Duration::from_millis(self.settings.checkout_timeout_ms);
        Ok(self.pools.checkout(ctx, &name, timeout).await?)
    }

    /// Returns a worker obtained from [`checkout`](Self::checkout); `healthy: false` lets the
    /// pool replace it.
    pub async fn checkin<E: std::error::Error + 'static>(
        &self,
        pool: &str,
        worker: &ActorHandle,
        healthy: bool,
    ) -> Result<(), StatelessWorkerError<E>> {
        let ctx = self.scope()?;
        let name = self.pool_name(pool)?;
        let (id, checkout) = (&worker.actor_id, &worker.checkout_id);
        Ok(self
            .pools
            .checkin(ctx, &name, id, checkout, healthy)
            .await?)
    }

    /// Runs `task` against a worker of `pool` and checks the worker back in: healthy when the
    /// task returned `Ok`, unhealthy when it failed.
    ///
    /// # Errors
    /// `NotAttached`, `EmptyName`, `Pool` (checkout or checkin refused), `Task` (the task's
    /// own error, after the worker was returned).
    pub async fn with_worker<T, E, F, Fut>(
        &self,
        pool: &str,
        task: F,
    ) -> Result<T, StatelessWorkerError<E>>
    where
        E: std::error::Error + 'static,
        F: FnOnce(ActorHandle) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let worker = self.checkout::<E>(pool).await?;
        let outcome = task(worker.clone()).await;
        self.checkin::<E>(pool, &worker, outcome.is_ok()).await?;
        outcome.map_err(StatelessWorkerError::Task)
    }
}

#[async_trait]
impl Facet for StatelessWorkerFacet {
    fn facet_type(&self) -> &str {
        "stateless_worker"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        config: serde_json::Value,
    ) -> Result<(), FacetError> {
        let (tenant_id, namespace) = attach_scope("StatelessWorkerFacet", &config)?;
        self.ctx = Some(RequestContext::new_without_auth(tenant_id, namespace));
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.ctx = None;
        Ok(())
    }

    fn get_config(&self) -> serde_json::Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::pool::v1::{PoolConfig, PoolMetrics};
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Debug, thiserror::Error)]
    #[error("task failed")]
    struct TaskFailed;

    /// Pool double: records every checkout and checkin and can refuse a checkout.
    #[derive(Default)]
    struct Pools {
        calls: Mutex<Vec<String>>,
        refuse: bool,
    }

    impl Pools {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ElasticPoolService for Pools {
        async fn create_pool(
            &self,
            _: &RequestContext,
            _: PoolConfig,
        ) -> Result<String, PoolServiceError> {
            unreachable!()
        }
        async fn checkout(
            &self,
            ctx: &RequestContext,
            pool_name: &str,
            timeout: Duration,
        ) -> Result<ActorHandle, PoolServiceError> {
            if self.refuse {
                return Err(PoolServiceError::PoolExhausted);
            }
            let call = format!(
                "checkout {}/{pool_name} {}ms",
                ctx.tenant_id(),
                timeout.as_millis()
            );
            self.calls.lock().unwrap().push(call);
            Ok(ActorHandle {
                actor_id: "w1".into(),
                pool_name: pool_name.into(),
                checkout_id: "c1".into(),
                ..Default::default()
            })
        }
        async fn checkin(
            &self,
            ctx: &RequestContext,
            pool_name: &str,
            actor_id: &str,
            checkout_id: &str,
            healthy: bool,
        ) -> Result<(), PoolServiceError> {
            let call = format!(
                "checkin {}/{pool_name} {actor_id} {checkout_id} healthy={healthy}",
                ctx.tenant_id()
            );
            self.calls.lock().unwrap().push(call);
            Ok(())
        }
        async fn get_metrics(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> Result<PoolMetrics, PoolServiceError> {
            unreachable!()
        }
        async fn scale_to(
            &self,
            _: &RequestContext,
            _: &str,
            _: u32,
        ) -> Result<(), PoolServiceError> {
            unreachable!()
        }
        async fn scale_by(
            &self,
            _: &RequestContext,
            _: &str,
            _: i32,
        ) -> Result<(), PoolServiceError> {
            unreachable!()
        }
        async fn pause_scaling(&self, _: &RequestContext, _: &str) -> Result<(), PoolServiceError> {
            unreachable!()
        }
        async fn resume_scaling(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> Result<(), PoolServiceError> {
            unreachable!()
        }
        async fn drain(
            &self,
            _: &RequestContext,
            _: &str,
            _: Duration,
        ) -> Result<u32, PoolServiceError> {
            unreachable!()
        }
        async fn delete_pool(
            &self,
            _: &RequestContext,
            _: &str,
            _: bool,
        ) -> Result<(), PoolServiceError> {
            unreachable!()
        }
        async fn shutdown(&self, _: Duration) {}
    }

    async fn attached(pools: Arc<Pools>, config: serde_json::Value) -> StatelessWorkerFacet {
        let mut facet = StatelessWorkerFacet::new(pools, config, 25).unwrap();
        facet
            .on_attach("a@n", json!({"_tenant_id": "acme", "_namespace": "ns"}))
            .await
            .unwrap();
        facet
    }

    #[tokio::test]
    async fn a_successful_task_returns_the_worker_healthy_in_the_actors_scope() {
        let pools = Arc::new(Pools::default());
        let facet = attached(
            pools.clone(),
            json!({"pool_prefix": "app/", "checkout_timeout_ms": 250}),
        )
        .await;
        let answer = facet
            .with_worker("infer", |worker| async move {
                Ok::<_, TaskFailed>(worker.actor_id)
            })
            .await
            .unwrap();
        assert_eq!(answer, "w1");
        assert_eq!(
            pools.calls(),
            [
                "checkout acme/app/infer 250ms",
                "checkin acme/app/infer w1 c1 healthy=true"
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_task_still_checks_the_worker_in_as_unhealthy() {
        let pools = Arc::new(Pools::default());
        let facet = attached(pools.clone(), json!({})).await;
        let error = facet
            .with_worker("infer", |_| async { Err::<(), _>(TaskFailed) })
            .await
            .unwrap_err();
        assert!(
            matches!(error, StatelessWorkerError::Task(TaskFailed)),
            "{error:?}"
        );
        assert_eq!(
            pools.calls().last().unwrap(),
            "checkin acme/infer w1 c1 healthy=false"
        );
    }

    #[tokio::test]
    async fn a_refused_checkout_runs_no_task_and_surfaces_the_pool_error() {
        let pools = Arc::new(Pools {
            refuse: true,
            ..Default::default()
        });
        let facet = attached(pools.clone(), json!({})).await;
        let ran = Mutex::new(false);
        let error = facet
            .with_worker("infer", |_| async {
                *ran.lock().unwrap() = true;
                Ok::<_, TaskFailed>(())
            })
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                StatelessWorkerError::Pool(PoolServiceError::PoolExhausted)
            ),
            "{error:?}"
        );
        assert!(!*ran.lock().unwrap());
    }

    #[tokio::test]
    async fn calls_outside_attach_and_bad_input_are_refused() {
        let pools = Arc::new(Pools::default());
        let mut facet = StatelessWorkerFacet::new(pools.clone(), json!({}), 25).unwrap();
        let error = facet.checkout::<TaskFailed>("p").await.unwrap_err();
        assert!(
            matches!(error, StatelessWorkerError::NotAttached),
            "{error:?}"
        );
        facet
            .on_attach("a@n", json!({"_tenant_id": "t", "_namespace": ""}))
            .await
            .unwrap();
        let error = facet.checkout::<TaskFailed>("").await.unwrap_err();
        assert!(
            matches!(error, StatelessWorkerError::EmptyName),
            "{error:?}"
        );
        facet.on_detach("a@n").await.unwrap();
        let error = facet.checkout::<TaskFailed>("p").await.unwrap_err();
        assert!(
            matches!(error, StatelessWorkerError::NotAttached),
            "{error:?}"
        );
        assert!(pools.calls().is_empty());
        for bad in [
            json!({"pool_prefx": "a/"}),
            json!({"pool_prefix": "a"}),
            json!({"checkout_timeout_ms": 0}),
            json!({"checkout_timeout_ms": 60_001}),
        ] {
            let error = StatelessWorkerFacet::new(pools.clone(), bad, 25)
                .err()
                .unwrap();
            assert!(matches!(error, FacetError::InvalidConfig(_)), "{error:?}");
        }
    }
}
