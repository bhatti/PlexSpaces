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

//! gRPC `PoolService`: a thin wrapper over the node's [`ElasticPoolService`].
//!
//! Lets remote clients and operators manage and use the same pools guests and actors use.
//! Each RPC maps to one service call; there is no pool logic here.
//!
//! ## Tenant isolation
//! The scope is the authenticated context's tenant and namespace (`scoped`, the one
//! chokepoint); request bodies carry neither. Who may call what is the auth table's job:
//! members check out, check in and read; changing a pool needs a tenant admin.
//!
//! ## Error mapping
//! The five checkout failures a client acts on travel in `CheckoutResponse.error`; every other
//! failure is a gRPC status (see `status`).

use plexspaces_actor::grpc_request_context::authorized_request_context;
use plexspaces_actor::{FallbackStatus, RequestContext, RequestContextExt, ServiceLocator};
use plexspaces_proto::pool::v1::{
    checkout_error::ErrorType, checkout_response, pool_service_server::PoolService,
    scale_request::ScaleType, CheckinRequest, CheckinResponse, CheckoutError, CheckoutRequest,
    CheckoutResponse, CreatePoolRequest, CreatePoolResponse, DeletePoolRequest, DeletePoolResponse,
    DrainRequest, DrainResponse, GetStatsRequest, GetStatsResponse, PauseScalingRequest,
    PauseScalingResponse, PoolMetrics, ResumeScalingRequest, ResumeScalingResponse, ScaleRequest,
    ScaleResponse, StreamMetricsRequest,
};
use plexspaces_service_traits::elastic_pool::{ElasticPoolService, PoolServiceError};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

#[cfg(test)]
mod tests;

/// Longest `request_id` (`buf.validate` in `pool.proto`).
const MAX_REQUEST_ID_LEN: usize = 40;
/// Wait of a checkout or drain that names none; the pool's own `checkout_timeout` still caps a
/// checkout.
const DEFAULT_WAIT: Duration = Duration::from_secs(30);
/// Longest wait a request may ask for (checkout, drain): a larger one would park a request,
/// and the pool slot behind it, for as long as the caller likes.
const MAX_WAIT: Duration = Duration::from_secs(300);
/// Metrics stream period when the request names none, and its floor: a client cannot make the
/// node poll a pool in a tight loop.
const DEFAULT_STREAM_INTERVAL: Duration = Duration::from_secs(5);
const MIN_STREAM_INTERVAL: Duration = Duration::from_secs(1);
/// Its ceiling: an interval near `Duration::MAX` would overflow the timer's deadline.
const MAX_STREAM_INTERVAL: Duration = Duration::from_secs(3600);

/// gRPC server for [`ElasticPoolService`] operations.
pub struct PoolServiceImpl {
    /// Authenticates requests and provides the registered pool service.
    service_locator: Arc<dyn ServiceLocator>,
}

impl PoolServiceImpl {
    /// Creates the service; the pool service is looked up on each request.
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }

    /// The authenticated caller's context and the node's pool service.
    async fn scoped(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<(RequestContext, Arc<dyn ElasticPoolService>), Status> {
        // The one chokepoint of every RPC: the scope is the context's namespace alone, so an
        // empty one (a restricted token that sent no `x-namespace`) is refused here.
        let ctx = authorized_request_context(
            metadata,
            extensions,
            &std::collections::HashMap::new(),
            &self.service_locator,
            FallbackStatus::Unauthenticated,
            "",
        )
        .await?;
        if ctx.tenant_id().is_empty() {
            return Err(Status::unauthenticated("a tenant is required"));
        }
        let pools = self
            .service_locator
            .get_elastic_pool_service()
            .await
            .ok_or_else(|| Status::unavailable("ElasticPoolService not available"))?;
        Ok((ctx, pools))
    }
}

fn request_id(id: &str) -> Result<(), Status> {
    if id.len() > MAX_REQUEST_ID_LEN {
        return Err(Status::invalid_argument(format!(
            "request_id is longer than {MAX_REQUEST_ID_LEN} characters"
        )));
    }
    Ok(())
}

/// A protobuf duration as a wait; absent means `default`, negative is a client error.
fn wait(duration: Option<prost_types::Duration>, default: Duration) -> Result<Duration, Status> {
    parse_duration(duration, default, None)
}

/// [`wait`] for a request that parks the caller (checkout, drain): above [`MAX_WAIT`] is refused.
fn bounded_wait(duration: Option<prost_types::Duration>) -> Result<Duration, Status> {
    parse_duration(duration, DEFAULT_WAIT, Some(MAX_WAIT))
}

fn parse_duration(
    duration: Option<prost_types::Duration>,
    default: Duration,
    ceiling: Option<Duration>,
) -> Result<Duration, Status> {
    match duration {
        None => Ok(default),
        Some(d) => {
            let wait = Duration::try_from(d)
                .map_err(|_| Status::invalid_argument("durations must not be negative"))?;
            if let Some(ceiling) = ceiling.filter(|ceiling| wait > *ceiling) {
                return Err(Status::invalid_argument(format!(
                    "durations must not exceed {} seconds",
                    ceiling.as_secs()
                )));
            }
            Ok(wait)
        }
    }
}

/// The gRPC status of a pool failure.
fn status(error: PoolServiceError) -> Status {
    let message = error.to_string();
    match error {
        PoolServiceError::PoolNotFound(_) => Status::not_found(message),
        PoolServiceError::CheckoutTimeout(_) => Status::deadline_exceeded(message),
        PoolServiceError::PoolExhausted | PoolServiceError::QuotaExceeded(_) => {
            Status::resource_exhausted(message)
        }
        PoolServiceError::CircuitOpen | PoolServiceError::PoolDraining => {
            Status::unavailable(message)
        }
        PoolServiceError::InvalidConfig(_) => Status::invalid_argument(message),
        PoolServiceError::InvalidCheckout(_) | PoolServiceError::PoolBusy(_) => {
            Status::failed_precondition(message)
        }
        PoolServiceError::PoolAlreadyExists(_) => Status::already_exists(message),
        PoolServiceError::ActorError(_) => Status::internal(message),
    }
}

/// The failures a checkout caller handles by retrying or backing off, as a response body.
fn checkout_error(error: &PoolServiceError) -> Option<CheckoutError> {
    let error_type = match error {
        PoolServiceError::CheckoutTimeout(_) => ErrorType::ErrorTypeTimeout,
        PoolServiceError::PoolExhausted => ErrorType::ErrorTypePoolExhausted,
        PoolServiceError::CircuitOpen => ErrorType::ErrorTypeCircuitOpen,
        PoolServiceError::PoolDraining => ErrorType::ErrorTypePoolDraining,
        PoolServiceError::PoolNotFound(_) => ErrorType::ErrorTypePoolNotFound,
        _ => return None,
    };
    Some(CheckoutError {
        r#type: error_type as i32,
        message: error.to_string(),
    })
}

type MetricsStream = Pin<Box<dyn Stream<Item = Result<PoolMetrics, Status>> + Send>>;

#[tonic::async_trait]
impl PoolService for PoolServiceImpl {
    async fn create_pool(
        &self,
        request: Request<CreatePoolRequest>,
    ) -> Result<Response<CreatePoolResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let config = req
            .config
            .ok_or_else(|| Status::invalid_argument("config is required"))?;
        let pool_id = pools.create_pool(&ctx, config).await.map_err(status)?;
        Ok(Response::new(CreatePoolResponse {
            request_id: req.request_id,
            pool_id,
        }))
    }

    async fn checkout(
        &self,
        request: Request<CheckoutRequest>,
    ) -> Result<Response<CheckoutResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let timeout = bounded_wait(req.timeout)?;
        let result = match pools.checkout(&ctx, &req.pool_name, timeout).await {
            Ok(handle) => checkout_response::Result::Actor(handle),
            Err(error) => match checkout_error(&error) {
                Some(body) => checkout_response::Result::Error(body),
                None => return Err(status(error)),
            },
        };
        Ok(Response::new(CheckoutResponse {
            request_id: req.request_id,
            result: Some(result),
        }))
    }

    async fn checkin(
        &self,
        request: Request<CheckinRequest>,
    ) -> Result<Response<CheckinResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        pools
            .checkin(
                &ctx,
                &req.pool_name,
                &req.actor_id,
                &req.checkout_id,
                req.healthy,
            )
            .await
            .map_err(status)?;
        Ok(Response::new(CheckinResponse {
            request_id: req.request_id,
            checked_in: true,
        }))
    }

    async fn get_stats(
        &self,
        request: Request<GetStatsRequest>,
    ) -> Result<Response<GetStatsResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let metrics = pools
            .get_metrics(&ctx, &req.pool_name)
            .await
            .map_err(status)?;
        Ok(Response::new(GetStatsResponse {
            request_id: req.request_id,
            metrics: Some(metrics),
        }))
    }

    async fn scale(
        &self,
        request: Request<ScaleRequest>,
    ) -> Result<Response<ScaleResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let before = pools
            .get_metrics(&ctx, &req.pool_name)
            .await
            .map_err(status)?;
        match req.scale_type {
            Some(ScaleType::AbsoluteSize(size)) => pools.scale_to(&ctx, &req.pool_name, size).await,
            Some(ScaleType::RelativeSize(delta)) => {
                pools.scale_by(&ctx, &req.pool_name, delta).await
            }
            None => return Err(Status::invalid_argument("scale_type is required")),
        }
        .map_err(status)?;
        let after = pools
            .get_metrics(&ctx, &req.pool_name)
            .await
            .map_err(status)?;
        // The pool clamps the target to its bounds, so the change is what happened, not what
        // was asked.
        Ok(Response::new(ScaleResponse {
            request_id: req.request_id,
            new_size: after.total_actors,
            actors_added: after.total_actors.saturating_sub(before.total_actors),
            actors_removed: before.total_actors.saturating_sub(after.total_actors),
        }))
    }

    async fn pause_scaling(
        &self,
        request: Request<PauseScalingRequest>,
    ) -> Result<Response<PauseScalingResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        pools
            .pause_scaling(&ctx, &req.pool_name)
            .await
            .map_err(status)?;
        Ok(Response::new(PauseScalingResponse {
            request_id: req.request_id,
            paused: true,
        }))
    }

    async fn resume_scaling(
        &self,
        request: Request<ResumeScalingRequest>,
    ) -> Result<Response<ResumeScalingResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        pools
            .resume_scaling(&ctx, &req.pool_name)
            .await
            .map_err(status)?;
        Ok(Response::new(ResumeScalingResponse {
            request_id: req.request_id,
            resumed: true,
        }))
    }

    async fn drain(
        &self,
        request: Request<DrainRequest>,
    ) -> Result<Response<DrainResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let timeout = bounded_wait(req.timeout)?;
        // A drain that times out is a failed RPC (DEADLINE_EXCEEDED), never `drained: false`:
        // the pool already refuses new checkouts and the caller must retry or force a delete.
        let drained = pools
            .drain(&ctx, &req.pool_name, timeout)
            .await
            .map_err(status)?;
        Ok(Response::new(DrainResponse {
            request_id: req.request_id,
            drained: true,
            actors_drained: drained,
        }))
    }

    async fn delete_pool(
        &self,
        request: Request<DeletePoolRequest>,
    ) -> Result<Response<DeletePoolResponse>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        pools
            .delete_pool(&ctx, &req.pool_name, req.force)
            .await
            .map_err(status)?;
        Ok(Response::new(DeletePoolResponse {
            request_id: req.request_id,
            deleted: true,
        }))
    }

    type StreamMetricsStream = MetricsStream;

    async fn stream_metrics(
        &self,
        request: Request<StreamMetricsRequest>,
    ) -> Result<Response<Self::StreamMetricsStream>, Status> {
        let (ctx, pools) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        request_id(&req.request_id)?;
        let interval = wait(req.interval, DEFAULT_STREAM_INTERVAL)?
            .clamp(MIN_STREAM_INTERVAL, MAX_STREAM_INTERVAL);
        // Fails now, not on the first tick, for a pool that does not exist.
        let first = pools
            .get_metrics(&ctx, &req.pool_name)
            .await
            .map_err(status)?;
        let pool_name = req.pool_name;
        let stream = async_stream::stream! {
            yield Ok(first);
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                // The stream ends with the pool (deleted, or stopped at shutdown) and with
                // the client (the stream is dropped).
                match pools.get_metrics(&ctx, &pool_name).await {
                    Ok(metrics) => yield Ok(metrics),
                    Err(error) => {
                        yield Err(status(error));
                        break;
                    }
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }
}
