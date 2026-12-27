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

//! Per-tenant token-bucket limit of user gRPC calls (`runtime.grpc.rate_limit`).
//!
//! One tenant must not be able to starve the others of a node's capacity. A tenant over its
//! rate gets `RESOURCE_EXHAUSTED` and a `grpc-retry-pushback-ms` hint instead of queueing work.
//!
//! ## Design decisions
//! - **Keyed by the verified tenant.** The layer sits inside the authentication layer, which
//!   removes client-sent identity headers and stamps the verified ones, so a caller cannot pick
//!   its bucket. With authentication off there is no identity and all callers share one bucket.
//!   Keying by client address was rejected: tenants behind one proxy would share a bucket and
//!   one tenant behind many addresses would escape it (the failed-auth limiter covers addresses).
//! - **Peer-node calls are exempt**: they carry cluster work (placement, replication) that must
//!   not fail because a tenant's traffic fanned out. So are the public methods (the liveness
//!   check): they have no caller, and an anonymous flood must not be able to starve the probes
//!   of the orchestrator; the failed-auth limiter and the body limit already bound them.
//! - **A small bucket on the injected `Clock`, not `governor`**: tests move a `ManualClock`
//!   instead of sleeping, and the node gains no dependency.
//! - **Bounded memory.** At most `max_tenants` buckets; a new tenant beyond that replaces the
//!   least recently used one (found by a scan, which only runs on a new tenant at capacity).
//!   The replaced tenant restarts with a full bucket, a bounded leniency.
//! - **Node-local**: a cluster of N nodes admits up to N times the rate.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use crate::grpc_auth::AccessPolicies;
use plexspaces_actor::{AuthLayerApplied, AuthenticatedNodeCall};
use plexspaces_common::{Clock, TENANT_HEADER};
use plexspaces_proto::node::v1::GrpcRateLimitConfig;
use tonic::Status;

/// Tenants tracked when the config leaves `max_tenants` at 0.
const DEFAULT_MAX_TENANTS: usize = 10_000;

/// gRPC server push-back header (gRPC retry design): how long a client should wait.
const RETRY_PUSHBACK_HEADER: &str = "grpc-retry-pushback-ms";

struct Bucket {
    tokens: f64,
    updated_ms: i64,
}

/// What the limiter decided for one call.
#[derive(Debug, PartialEq)]
pub(super) enum Admission {
    Allowed,
    /// Refused; the bucket holds a whole token again after this many milliseconds.
    Refused {
        retry_after_ms: u64,
    },
}

/// Token buckets per tenant.
pub(super) struct TenantRateLimiter {
    refill_per_ms: f64,
    burst: f64,
    max_tenants: usize,
    clock: Arc<dyn Clock>,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl TenantRateLimiter {
    /// A limiter for a validated config (`requests_per_second > 0`, `burst >= 1`, see
    /// `config::convert`).
    pub(super) fn new(config: &GrpcRateLimitConfig, clock: Arc<dyn Clock>) -> Self {
        let max_tenants = match config.max_tenants {
            0 => DEFAULT_MAX_TENANTS,
            n => n as usize,
        };
        Self {
            refill_per_ms: config.requests_per_second / 1000.0,
            burst: f64::from(config.burst),
            max_tenants,
            clock,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn admit(&self, tenant: &str) -> Admission {
        let now = self.clock.now_ms();
        // The critical section is a few arithmetic operations, so a std mutex is enough.
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !buckets.contains_key(tenant) && buckets.len() >= self.max_tenants {
            let least_recent = buckets
                .iter()
                .min_by_key(|(_, bucket)| bucket.updated_ms)
                .map(|(name, _)| name.clone());
            if let Some(name) = least_recent {
                buckets.remove(&name);
            }
        }
        let bucket = buckets.entry(tenant.to_string()).or_insert(Bucket {
            tokens: self.burst,
            updated_ms: now,
        });
        // A wall clock can step back: no tokens are removed, and the bucket keeps its later
        // stamp so the same wall time is not credited twice when the clock moves forward again.
        let elapsed_ms = now.saturating_sub(bucket.updated_ms).max(0) as f64;
        bucket.tokens = (bucket.tokens + elapsed_ms * self.refill_per_ms).min(self.burst);
        bucket.updated_ms = bucket.updated_ms.max(now);
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            return Admission::Allowed;
        }
        let missing = 1.0 - bucket.tokens;
        Admission::Refused {
            retry_after_ms: (missing / self.refill_per_ms).ceil() as u64,
        }
    }
}

/// Wraps every route of `routes` in the limiter. Apply it BEFORE the authentication layer so it
/// runs after it and sees the verified identity.
pub(super) fn limit_tenant_calls(
    routes: Router,
    limiter: Arc<TenantRateLimiter>,
    policies: AccessPolicies,
) -> Router {
    routes.layer(from_fn_with_state((limiter, policies), limit))
}

async fn limit(
    State((limiter, policies)): State<(Arc<TenantRateLimiter>, AccessPolicies)>,
    request: Request,
    next: Next,
) -> Response {
    if request
        .extensions()
        .get::<AuthenticatedNodeCall>()
        .is_some()
        || policies.is_public(request.uri().path())
    {
        return next.run(request).await;
    }
    // Only a stamped identity is a tenant; anything else (auth off, no marker) is one bucket.
    let authenticated =
        AuthLayerApplied::of(request.extensions()).is_some_and(|marker| marker.auth_enabled());
    let tenant = authenticated
        .then(|| {
            request
                .headers()
                .get(TENANT_HEADER)
                .and_then(|value| value.to_str().ok())
        })
        .flatten()
        .unwrap_or_default()
        .to_string();
    match limiter.admit(&tenant) {
        Admission::Allowed => next.run(request).await,
        Admission::Refused { retry_after_ms } => {
            metrics::counter!("grpc_server_rate_limited_total").increment(1);
            let mut response = crate::grpc_auth::rejection_response(
                Status::resource_exhausted("rate limit exceeded"),
                false,
            );
            if let Ok(value) = retry_after_ms.to_string().parse() {
                response.headers_mut().insert(RETRY_PUSHBACK_HEADER, value);
            }
            response
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::post;
    use plexspaces_actor::NodeCallKind;
    use plexspaces_common::ManualClock;
    use std::time::Duration;
    use tower::ServiceExt;

    const METHOD: &str = "/plexspaces.test.v1.TestService/Ok";
    const PUBLIC_METHOD: &str = "/grpc.health.v1.Health/Check";

    fn config(rate: f64, burst: u32, max_tenants: u32) -> GrpcRateLimitConfig {
        GrpcRateLimitConfig {
            requests_per_second: rate,
            burst,
            max_tenants,
        }
    }

    /// Stands in for the auth layer: stamps the marker and the tenant the way it does.
    fn app(limiter: Arc<TenantRateLimiter>, auth_enabled: bool) -> Router {
        let routes = Router::new()
            .route(METHOD, post(|| async { "ok" }))
            .route(PUBLIC_METHOD, post(|| async { "ok" }));
        let limited = limit_tenant_calls(routes, limiter, crate::grpc_auth::AccessPolicies::default());
        limited.layer(axum::middleware::from_fn(
            move |mut req: Request, next: Next| async move {
                req.extensions_mut()
                    .insert(AuthLayerApplied::new(auth_enabled));
                if req.headers().contains_key("x-test-node-call") {
                    req.extensions_mut()
                        .insert(AuthenticatedNodeCall::new("peer", NodeCallKind::Internal));
                }
                next.run(req).await
            },
        ))
    }

    async fn call(app: &Router, tenant: &str) -> Response {
        call_method(app, METHOD, tenant).await
    }

    async fn call_method(app: &Router, method: &str, tenant: &str) -> Response {
        let mut request = Request::post(method).header(TENANT_HEADER, tenant);
        if tenant == "peer" {
            request = request.header("x-test-node-call", "1");
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    fn grpc_status(response: &Response) -> Option<&str> {
        response
            .headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok())
    }

    #[tokio::test]
    async fn a_tenant_over_its_burst_is_refused_with_a_pushback_hint() {
        let clock = Arc::new(ManualClock::new());
        let app = app(
            Arc::new(TenantRateLimiter::new(&config(1.0, 2, 0), clock)),
            true,
        );
        assert!(grpc_status(&call(&app, "t1").await).is_none());
        assert!(grpc_status(&call(&app, "t1").await).is_none());
        let refused = call(&app, "t1").await;
        assert_eq!(grpc_status(&refused), Some("8"));
        assert_eq!(refused.headers()[RETRY_PUSHBACK_HEADER], "1000");
    }

    #[tokio::test]
    async fn the_bucket_refills_with_the_clock() {
        let clock = Arc::new(ManualClock::new());
        let app = app(
            Arc::new(TenantRateLimiter::new(&config(2.0, 1, 0), clock.clone())),
            true,
        );
        assert!(grpc_status(&call(&app, "t1").await).is_none());
        assert_eq!(grpc_status(&call(&app, "t1").await), Some("8"));
        clock.advance(Duration::from_millis(499));
        assert_eq!(grpc_status(&call(&app, "t1").await), Some("8"));
        clock.advance(Duration::from_millis(1));
        assert!(grpc_status(&call(&app, "t1").await).is_none());
    }

    #[tokio::test]
    async fn tenants_have_separate_buckets() {
        let clock = Arc::new(ManualClock::new());
        let app = app(
            Arc::new(TenantRateLimiter::new(&config(1.0, 1, 0), clock)),
            true,
        );
        assert!(grpc_status(&call(&app, "t1").await).is_none());
        assert_eq!(grpc_status(&call(&app, "t1").await), Some("8"));
        assert!(grpc_status(&call(&app, "t2").await).is_none());
    }

    #[tokio::test]
    async fn peer_node_calls_are_never_limited() {
        let clock = Arc::new(ManualClock::new());
        let app = app(
            Arc::new(TenantRateLimiter::new(&config(1.0, 1, 0), clock)),
            true,
        );
        for _ in 0..5 {
            assert!(grpc_status(&call(&app, "peer").await).is_none());
        }
    }

    #[tokio::test]
    async fn the_public_liveness_check_is_never_limited() {
        let clock = Arc::new(ManualClock::new());
        let app = app(
            Arc::new(TenantRateLimiter::new(&config(1.0, 1, 0), clock)),
            true,
        );
        // An anonymous flood drains nothing a probe needs, and costs no tenant its bucket.
        for _ in 0..5 {
            assert!(grpc_status(&call_method(&app, PUBLIC_METHOD, "").await).is_none());
        }
        assert!(grpc_status(&call(&app, "").await).is_none());
    }

    #[tokio::test]
    async fn with_authentication_off_every_caller_shares_one_bucket() {
        let clock = Arc::new(ManualClock::new());
        let app = app(
            Arc::new(TenantRateLimiter::new(&config(1.0, 1, 0), clock)),
            false,
        );
        assert!(grpc_status(&call(&app, "t1").await).is_none());
        // An unverified header cannot buy a fresh bucket.
        assert_eq!(grpc_status(&call(&app, "t2").await), Some("8"));
    }

    #[test]
    fn at_capacity_the_least_recently_used_tenant_is_replaced() {
        let clock = Arc::new(ManualClock::new());
        let limiter = TenantRateLimiter::new(&config(1.0, 1, 2), clock.clone());
        assert_eq!(limiter.admit("a"), Admission::Allowed);
        clock.advance(Duration::from_millis(1));
        assert_eq!(limiter.admit("b"), Admission::Allowed);
        clock.advance(Duration::from_millis(1));
        // "a" is the oldest, so "c" replaces it and "b" keeps its empty bucket; "a" then starts
        // over with a full one.
        assert_eq!(limiter.admit("c"), Admission::Allowed);
        assert!(matches!(limiter.admit("b"), Admission::Refused { .. }));
        assert_eq!(limiter.admit("a"), Admission::Allowed);
    }

    #[test]
    fn a_clock_that_steps_back_does_not_remove_tokens() {
        let clock = Arc::new(ManualClock::new());
        let limiter = TenantRateLimiter::new(&config(1.0, 1, 0), clock.clone());
        assert_eq!(limiter.admit("a"), Admission::Allowed);
        clock.set(ManualClock::DEFAULT_START_MS - 10_000);
        assert_eq!(
            limiter.admit("a"),
            Admission::Refused {
                retry_after_ms: 1000
            }
        );
        // Back at the original time nothing has elapsed since the bucket's stamp, so the
        // 10 s the clock went back and forth are not credited as a refill.
        clock.set(ManualClock::DEFAULT_START_MS);
        assert_eq!(
            limiter.admit("a"),
            Admission::Refused {
                retry_after_ms: 1000
            }
        );
    }
}
