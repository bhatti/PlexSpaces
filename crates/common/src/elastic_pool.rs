// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Elastic pool service trait for actor pooling operations.
//!
//! Provides checkout/checkin, metrics, and scale operations over actor pools.
//! Implemented by `plexspaces-elastic-pool`. Lives in `plexspaces-common` because the
//! STATELESS_WORKER facet, which sits below service-traits, uses it.

use crate::RequestContext;
use async_trait::async_trait;
use std::time::Duration;

/// Errors from elastic pool service operations.
#[derive(Debug, thiserror::Error)]
pub enum PoolServiceError {
    /// No pool of that name exists in the caller's scope and no template defines it.
    #[error("Pool not found: {0}")]
    PoolNotFound(String),

    /// No worker became available within the checkout timeout.
    #[error("Checkout timeout after {0:?}")]
    CheckoutTimeout(Duration),

    /// Every worker is busy and the pool is at its maximum size.
    #[error("Pool exhausted: all actors busy")]
    PoolExhausted,

    /// The pool's circuit breaker is open after repeated failures.
    #[error("Circuit open: too many failures")]
    CircuitOpen,

    /// The pool is draining and takes no new checkouts.
    #[error("Pool draining")]
    PoolDraining,

    /// The pool configuration is invalid.
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    /// A worker actor could not be started, stopped or reached.
    #[error("Actor/service error: {0}")]
    ActorError(String),

    /// A checkin names a checkout that does not exist or belongs to another worker.
    #[error("Invalid checkout: {0}")]
    InvalidCheckout(String),

    /// The scope already holds its configured maximum of pools or workers.
    #[error("Pool quota exceeded: {0}")]
    QuotaExceeded(String),

    /// A pool of that name already exists in the caller's scope.
    #[error("Pool already exists: {0}")]
    PoolAlreadyExists(String),

    /// The pool has workers checked out, so a delete without `force` is refused.
    #[error("Pool busy: {0}")]
    PoolBusy(String),
}

impl PoolServiceError {
    /// Returns the proto error code for this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::PoolServiceErrorCode {
        use plexspaces_proto::actor::v1::PoolServiceErrorCode;
        match self {
            PoolServiceError::PoolNotFound(_) => PoolServiceErrorCode::PoolServiceErrorPoolNotFound,
            PoolServiceError::CheckoutTimeout(_) => {
                PoolServiceErrorCode::PoolServiceErrorCheckoutTimeout
            }
            PoolServiceError::PoolExhausted => PoolServiceErrorCode::PoolServiceErrorPoolExhausted,
            PoolServiceError::CircuitOpen => PoolServiceErrorCode::PoolServiceErrorCircuitOpen,
            PoolServiceError::PoolDraining => PoolServiceErrorCode::PoolServiceErrorPoolDraining,
            PoolServiceError::InvalidConfig(_) => {
                PoolServiceErrorCode::PoolServiceErrorInvalidConfig
            }
            PoolServiceError::ActorError(_) => PoolServiceErrorCode::PoolServiceErrorActorError,
            PoolServiceError::InvalidCheckout(_) => {
                PoolServiceErrorCode::PoolServiceErrorInvalidCheckout
            }
            PoolServiceError::QuotaExceeded(_) => {
                PoolServiceErrorCode::PoolServiceErrorQuotaExceeded
            }
            PoolServiceError::PoolAlreadyExists(_) => {
                PoolServiceErrorCode::PoolServiceErrorPoolAlreadyExists
            }
            PoolServiceError::PoolBusy(_) => PoolServiceErrorCode::PoolServiceErrorPoolBusy,
        }
    }
}

/// Elastic pool service: tenant- and namespace-scoped worker pools.
///
/// Every call acts in the tenant and namespace of `ctx`: pools of different scopes never
/// share a name, a worker or a quota. A pool is created explicitly (`create_pool`) or, when the
/// node defines a template of that name, on the scope's first checkout.
///
/// Implemented by `plexspaces-elastic-pool`; the node registers it in the service locator.
#[async_trait]
pub trait ElasticPoolService: Send + Sync {
    /// Create a pool in the caller's scope. Returns the pool name.
    async fn create_pool(
        &self,
        ctx: &RequestContext,
        config: plexspaces_proto::pool::v1::PoolConfig,
    ) -> Result<String, PoolServiceError>;

    /// Checkout a worker (waits up to `timeout`).
    async fn checkout(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        timeout: Duration,
    ) -> Result<plexspaces_proto::pool::v1::ActorHandle, PoolServiceError>;

    /// Checkin a worker. `checkout_id` must be the one `checkout` returned for `actor_id`;
    /// an unhealthy worker is replaced.
    async fn checkin(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        actor_id: &str,
        checkout_id: &str,
        healthy: bool,
    ) -> Result<(), PoolServiceError>;

    /// Get pool metrics.
    async fn get_metrics(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
    ) -> Result<plexspaces_proto::pool::v1::PoolMetrics, PoolServiceError>;

    /// Scale pool to absolute size.
    async fn scale_to(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        size: u32,
    ) -> Result<(), PoolServiceError>;

    /// Scale pool by relative delta.
    async fn scale_by(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        delta: i32,
    ) -> Result<(), PoolServiceError>;

    /// Pause auto-scaling.
    async fn pause_scaling(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
    ) -> Result<(), PoolServiceError>;

    /// Resume auto-scaling.
    async fn resume_scaling(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
    ) -> Result<(), PoolServiceError>;

    /// Drain pool (stop new checkouts, wait up to timeout).
    async fn drain(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        timeout: Duration,
    ) -> Result<u32, PoolServiceError>;

    /// Delete pool (optionally force with busy actors).
    async fn delete_pool(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        force: bool,
    ) -> Result<(), PoolServiceError>;

    /// Stops every pool of every scope at node shutdown: new checkouts and creations are
    /// refused, holders get up to `timeout` to check in, then all workers are stopped (a late
    /// holder's next call fails). `timeout` bounds the holders' wait only; the forced stop runs
    /// after it, so callers under a deadline leave room for it. Never fails.
    async fn shutdown(&self, timeout: Duration);
}
