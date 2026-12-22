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

//! Tests for the gRPC pool service: the caller's scope reaches the pool service, errors map to
//! the documented statuses, and the metrics stream ends with its pool.

use super::*;
use crate::service_locator::ServiceLocatorImpl;
use async_trait::async_trait;
use plexspaces_proto::pool::v1::PoolConfig;
use plexspaces_service_traits::elastic_pool::PoolServiceError as E;
use std::sync::Mutex;
use tokio_stream::StreamExt;
use tonic::Code;

/// Records the scope of every call and answers from fields the test sets.
#[derive(Default)]
struct FakePools {
    scopes: Mutex<Vec<(String, String)>>,
    /// The error `checkout` returns, if any.
    checkout_error: Mutex<Option<fn() -> E>>,
    /// Pool size `get_metrics` reports; `scale_to` sets it.
    size: Mutex<u32>,
    /// `get_metrics` fails with `PoolNotFound` once set.
    gone: Mutex<bool>,
}

impl FakePools {
    fn note(&self, ctx: &RequestContext) {
        let scope = (ctx.tenant_id().to_string(), ctx.namespace().to_string());
        self.scopes.lock().unwrap().push(scope);
    }
}

#[async_trait]
impl ElasticPoolService for FakePools {
    async fn create_pool(&self, ctx: &RequestContext, config: PoolConfig) -> Result<String, E> {
        self.note(ctx);
        Ok(config.name)
    }
    async fn checkout(
        &self,
        ctx: &RequestContext,
        pool_name: &str,
        _timeout: Duration,
    ) -> Result<plexspaces_proto::pool::v1::ActorHandle, E> {
        self.note(ctx);
        if let Some(error) = *self.checkout_error.lock().unwrap() {
            return Err(error());
        }
        Ok(plexspaces_proto::pool::v1::ActorHandle {
            actor_id: "w1".into(),
            pool_name: pool_name.into(),
            checkout_id: "c1".into(),
            ..Default::default()
        })
    }
    async fn checkin(
        &self,
        ctx: &RequestContext,
        _pool_name: &str,
        _actor_id: &str,
        checkout_id: &str,
        _healthy: bool,
    ) -> Result<(), E> {
        self.note(ctx);
        match checkout_id {
            "c1" => Ok(()),
            other => Err(E::InvalidCheckout(other.to_string())),
        }
    }
    async fn get_metrics(&self, ctx: &RequestContext, name: &str) -> Result<PoolMetrics, E> {
        self.note(ctx);
        if *self.gone.lock().unwrap() {
            return Err(E::PoolNotFound(name.to_string()));
        }
        Ok(PoolMetrics {
            name: name.to_string(),
            total_actors: *self.size.lock().unwrap(),
            ..Default::default()
        })
    }
    async fn scale_to(&self, _: &RequestContext, _: &str, size: u32) -> Result<(), E> {
        *self.size.lock().unwrap() = size;
        Ok(())
    }
    async fn scale_by(&self, _: &RequestContext, _: &str, delta: i32) -> Result<(), E> {
        let mut size = self.size.lock().unwrap();
        *size = size.saturating_add_signed(delta);
        Ok(())
    }
    async fn pause_scaling(&self, _: &RequestContext, _: &str) -> Result<(), E> {
        Ok(())
    }
    async fn resume_scaling(&self, _: &RequestContext, _: &str) -> Result<(), E> {
        Ok(())
    }
    async fn drain(&self, _: &RequestContext, name: &str, _: Duration) -> Result<u32, E> {
        match name {
            "busy" => Err(E::CheckoutTimeout(Duration::from_secs(1))),
            _ => Ok(3),
        }
    }
    async fn delete_pool(&self, _: &RequestContext, name: &str, force: bool) -> Result<(), E> {
        match (name, force) {
            ("held", false) => Err(E::PoolBusy("held".into())),
            _ => Ok(()),
        }
    }
    async fn shutdown(&self, _: Duration) {}
}

async fn service() -> (PoolServiceImpl, Arc<FakePools>) {
    service_with_auth(false).await
}

async fn service_with_auth(enabled: bool) -> (PoolServiceImpl, Arc<FakePools>) {
    let locator = Arc::new(ServiceLocatorImpl::new());
    if enabled {
        // Frozen as the node does at start, so another test's PLEXSPACES_DISABLE_AUTH cannot
        // switch authentication off under this one.
        locator.freeze_auth_disabled(false).unwrap();
    }
    locator
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: !enabled,
            oidc: None,
            ..Default::default()
        })
        .await.expect("valid security config");
    let pools = Arc::new(FakePools::default());
    locator.register_elastic_pool_service(pools.clone()).await;
    (PoolServiceImpl::new(locator), pools)
}

/// Tags a request with the caller's tenant and namespace, as the auth interceptor would.
fn as_tenant<T>(body: T, tenant: &str, namespace: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", namespace.parse().unwrap());
    request
}

fn checkout_request(pool: &str) -> CheckoutRequest {
    CheckoutRequest {
        pool_name: pool.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn the_callers_scope_reaches_the_pool_service_and_the_body_cannot_change_it() {
    let (service, pools) = service().await;
    service
        .checkout(as_tenant(checkout_request("w"), "acme", "prod"))
        .await
        .unwrap();
    service
        .checkout(as_tenant(checkout_request("w"), "globex", "dev"))
        .await
        .unwrap();
    let scopes = pools.scopes.lock().unwrap().clone();
    assert_eq!(
        scopes,
        [
            ("acme".into(), "prod".into()),
            ("globex".into(), "dev".into())
        ]
    );
}

#[tokio::test]
async fn checkout_failures_a_client_retries_are_a_body_and_the_rest_a_status() {
    let (service, pools) = service().await;
    let cases: [(fn() -> E, ErrorType); 5] = [
        (
            || E::CheckoutTimeout(Duration::from_secs(1)),
            ErrorType::ErrorTypeTimeout,
        ),
        (|| E::PoolExhausted, ErrorType::ErrorTypePoolExhausted),
        (|| E::CircuitOpen, ErrorType::ErrorTypeCircuitOpen),
        (|| E::PoolDraining, ErrorType::ErrorTypePoolDraining),
        (
            || E::PoolNotFound("w".into()),
            ErrorType::ErrorTypePoolNotFound,
        ),
    ];
    for (error, expected) in cases {
        *pools.checkout_error.lock().unwrap() = Some(error);
        let reply = service
            .checkout(as_tenant(checkout_request("w"), "t", "n"))
            .await
            .unwrap()
            .into_inner();
        match reply.result {
            Some(checkout_response::Result::Error(body)) => {
                assert_eq!(body.r#type, expected as i32, "{}", body.message)
            }
            other => panic!("expected an error body, got {other:?}"),
        }
    }
    *pools.checkout_error.lock().unwrap() = Some(|| E::QuotaExceeded("full".into()));
    let err = service
        .checkout(as_tenant(checkout_request("w"), "t", "n"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);

    *pools.checkout_error.lock().unwrap() = None;
    let reply = service
        .checkout(as_tenant(checkout_request("w"), "t", "n"))
        .await
        .unwrap()
        .into_inner();
    let granted = matches!(
        reply.result,
        Some(checkout_response::Result::Actor(handle)) if handle.actor_id == "w1"
    );
    assert!(granted);
}

#[tokio::test]
async fn statuses_follow_the_error_kind() {
    let (service, _) = service().await;
    let checkin = |id: &str| {
        as_tenant(
            CheckinRequest {
                pool_name: "w".into(),
                checkout_id: id.into(),
                ..Default::default()
            },
            "t",
            "n",
        )
    };
    assert!(
        service
            .checkin(checkin("c1"))
            .await
            .unwrap()
            .into_inner()
            .checked_in
    );
    let err = service.checkin(checkin("stale")).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    // A drain that times out fails the call instead of answering `drained: false`.
    let drain = DrainRequest {
        pool_name: "busy".into(),
        ..Default::default()
    };
    let err = service.drain(as_tenant(drain, "t", "n")).await.unwrap_err();
    assert_eq!(err.code(), Code::DeadlineExceeded);
}

#[tokio::test]
async fn scale_reports_what_changed_not_what_was_asked() {
    let (service, pools) = service().await;
    *pools.size.lock().unwrap() = 2;
    let scale = |scale_type| ScaleRequest {
        pool_name: "w".into(),
        scale_type: Some(scale_type),
        ..Default::default()
    };
    let up = scale(ScaleType::AbsoluteSize(5));
    let reply = service
        .scale(as_tenant(up, "t", "n"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        (reply.new_size, reply.actors_added, reply.actors_removed),
        (5, 3, 0)
    );
    let down = scale(ScaleType::RelativeSize(-2));
    let reply = service
        .scale(as_tenant(down, "t", "n"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        (reply.new_size, reply.actors_added, reply.actors_removed),
        (3, 0, 2)
    );
    let none = ScaleRequest {
        pool_name: "w".into(),
        ..Default::default()
    };
    let err = service.scale(as_tenant(none, "t", "n")).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn malformed_requests_are_refused_before_the_pool_service_is_called() {
    let (service, pools) = service().await;
    let err = service
        .create_pool(as_tenant(CreatePoolRequest::default(), "t", "n"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "a pool needs a config");
    let long = CheckoutRequest {
        request_id: "x".repeat(41),
        ..checkout_request("w")
    };
    let err = service
        .checkout(as_tenant(long, "t", "n"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    let negative = CheckoutRequest {
        timeout: Some(prost_types::Duration {
            seconds: -1,
            nanos: 0,
        }),
        ..checkout_request("w")
    };
    let err = service
        .checkout(as_tenant(negative, "t", "n"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    let endless = CheckoutRequest {
        timeout: Some(prost_types::Duration {
            seconds: 301,
            nanos: 0,
        }),
        ..checkout_request("w")
    };
    let err = service
        .checkout(as_tenant(endless, "t", "n"))
        .await
        .unwrap_err();
    assert_eq!(
        err.code(),
        Code::InvalidArgument,
        "a wait above the ceiling is refused"
    );
    assert!(pools.scopes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_node_without_a_pool_service_answers_unavailable() {
    let locator = Arc::new(ServiceLocatorImpl::new());
    locator
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: true,
            oidc: None,
            ..Default::default()
        })
        .await.expect("valid security config");
    let service = PoolServiceImpl::new(locator);
    let err = service
        .checkout(as_tenant(checkout_request("w"), "t", "n"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
}

#[tokio::test(start_paused = true)]
async fn the_metrics_stream_starts_at_once_floors_the_interval_and_ends_with_the_pool() {
    let (service, pools) = service().await;
    let request = StreamMetricsRequest {
        pool_name: "w".into(),
        // Below the floor: the node polls once a second at most.
        interval: Some(prost_types::Duration {
            seconds: 0,
            nanos: 10_000_000,
        }),
        ..Default::default()
    };
    let mut stream = service
        .stream_metrics(as_tenant(request, "t", "n"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stream.next().await.unwrap().unwrap().name, "w");
    let polled_before = pools.scopes.lock().unwrap().len();
    let started = tokio::time::Instant::now();
    assert!(stream.next().await.unwrap().is_ok());
    assert!(
        started.elapsed() >= MIN_STREAM_INTERVAL,
        "{:?}",
        started.elapsed()
    );
    assert_eq!(pools.scopes.lock().unwrap().len(), polled_before + 1);

    *pools.gone.lock().unwrap() = true;
    let err = stream.next().await.unwrap().unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert!(
        stream.next().await.is_none(),
        "the stream ends after the error"
    );

    // A pool that does not exist fails the call itself.
    let missing = StreamMetricsRequest {
        pool_name: "w".into(),
        ..Default::default()
    };
    let err = service
        .stream_metrics(as_tenant(missing, "t", "n"))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Code::NotFound);
}

#[tokio::test]
async fn every_admin_and_read_call_reaches_the_pool_service_with_its_result() {
    let (service, _) = service().await;
    let created = service
        .create_pool(as_tenant(
            CreatePoolRequest {
                config: Some(PoolConfig {
                    name: "p".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            "t",
            "n",
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(created.pool_id, "p");
    let drained = service
        .drain(as_tenant(
            DrainRequest {
                pool_name: "w".into(),
                ..Default::default()
            },
            "t",
            "n",
        ))
        .await
        .unwrap()
        .into_inner();
    assert!((drained.drained, drained.actors_drained) == (true, 3));
    let stats = service
        .get_stats(as_tenant(
            GetStatsRequest {
                pool_name: "w".into(),
                ..Default::default()
            },
            "t",
            "n",
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stats.metrics.unwrap().name, "w");
    let pause = PauseScalingRequest {
        pool_name: "w".into(),
        ..Default::default()
    };
    assert!(
        service
            .pause_scaling(as_tenant(pause, "t", "n"))
            .await
            .unwrap()
            .into_inner()
            .paused
    );
    let resume = ResumeScalingRequest {
        pool_name: "w".into(),
        ..Default::default()
    };
    let resumed = service
        .resume_scaling(as_tenant(resume, "t", "n"))
        .await
        .unwrap();
    assert!(resumed.into_inner().resumed);

    // A delete with workers out is a precondition failure, not an internal error; force wins.
    let delete = |force| {
        let body = DeletePoolRequest {
            pool_name: "held".into(),
            force,
            ..Default::default()
        };
        as_tenant(body, "t", "n")
    };
    let err = service.delete_pool(delete(false)).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(
        service
            .delete_pool(delete(true))
            .await
            .unwrap()
            .into_inner()
            .deleted
    );
}

#[tokio::test]
async fn pool_errors_map_to_their_grpc_codes() {
    let cases = [
        (E::PoolNotFound("p".into()), Code::NotFound),
        (
            E::CheckoutTimeout(Duration::from_secs(1)),
            Code::DeadlineExceeded,
        ),
        (E::PoolExhausted, Code::ResourceExhausted),
        (E::QuotaExceeded("q".into()), Code::ResourceExhausted),
        (E::CircuitOpen, Code::Unavailable),
        (E::PoolDraining, Code::Unavailable),
        (E::InvalidConfig("c".into()), Code::InvalidArgument),
        (E::InvalidCheckout("c".into()), Code::FailedPrecondition),
        (E::PoolBusy("p".into()), Code::FailedPrecondition),
        (E::PoolAlreadyExists("p".into()), Code::AlreadyExists),
        (E::ActorError("a".into()), Code::Internal),
    ];
    for (error, code) in cases {
        let shown = format!("{error:?}");
        assert_eq!(status(error).code(), code, "{shown}");
    }
}

#[tokio::test]
async fn a_request_without_a_tenant_is_refused_and_a_negative_drain_wait_is_invalid() {
    let (enforcing, pools) = service_with_auth(true).await;
    let err = enforcing
        .checkout(Request::new(checkout_request("w")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
    let (service, _) = service().await;
    let negative = DrainRequest {
        pool_name: "w".into(),
        timeout: Some(prost_types::Duration {
            seconds: -1,
            nanos: 0,
        }),
        ..Default::default()
    };
    let err = service
        .drain(as_tenant(negative, "t", "n"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(
        pools.scopes.lock().unwrap().is_empty(),
        "the pool service was never reached"
    );
}

#[tokio::test(start_paused = true)]
async fn an_absurd_stream_interval_is_clamped_to_an_hour() {
    let (service, _) = service().await;
    let request = StreamMetricsRequest {
        pool_name: "w".into(),
        interval: Some(prost_types::Duration {
            seconds: i64::MAX / 2,
            nanos: 0,
        }),
        ..Default::default()
    };
    let mut stream = service
        .stream_metrics(as_tenant(request, "t", "n"))
        .await
        .unwrap()
        .into_inner();
    stream.next().await.unwrap().unwrap();
    let started = tokio::time::Instant::now();
    stream.next().await.unwrap().unwrap();
    assert_eq!(started.elapsed(), MAX_STREAM_INTERVAL);
}
