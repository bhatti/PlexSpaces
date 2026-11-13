// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! gRPC TupleSpace service.
//!
//! ## Purpose
//! Implements `TupleSpaceService` so actors on other nodes and external clients can use a
//! tenant's tuple space.
//!
//! ## Tenant isolation
//! Every operation authenticates the request into a `RequestContext` (no fallback to an
//! internal context) and works on the space of that context's `(tenant, namespace)`, obtained
//! from the service locator's `TupleSpaceFactory`.
//!
//! ## Design Decisions
//! - **Tuple ids**: tuples have no addressable identity in a space (all operations match by
//!   pattern), so `WriteResponse.tuple_ids` are per-request receipts, not handles.
//! - **Not offered**: streaming subscriptions, transactions and lease renewal return
//!   `UNIMPLEMENTED`; watching is available in-process via `TupleSpace::watch`.
//! - **Error mapping**: `TupleSpaceError` becomes the matching gRPC status.

use plexspaces_proto::{
    tuplespace::v1::{
        tuple_space_service_server::TupleSpaceService, CountRequest, CountResponse, ExistsRequest,
        ExistsResponse, GetStatsResponse, ReadRequest, ReadResponse, StorageStats,
        Tuple as ProtoTuple, WriteRequest, WriteResponse,
    },
    v1::common::Empty,
};
use plexspaces_tuplespace::{
    proto_template_to_pattern, proto_tuple_to_tuple, tuple_to_proto_tuple, Pattern, Tuple,
    TupleSpaceError, TupleSpaceProvider,
};
use crate::metrics_service::admit_established_scope;
use plexspaces_actor::grpc_request_context::authorized_request_context;
use plexspaces_actor::{BoundedScopes, ScopeLabels};
use std::sync::Arc;
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status};

#[cfg(test)]
mod tests;

/// gRPC service implementation for TupleSpace operations
pub struct TupleSpaceServiceImpl {
    /// Authenticates requests and provides the `TupleSpaceFactory`
    service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
    /// Bounded `tenant_id`/`namespace` metric labels: the namespace of a request is caller
    /// input, so scopes beyond the caps share one `other` series.
    metric_scopes: BoundedScopes<ScopeLabels>,
}

impl TupleSpaceServiceImpl {
    /// Create new TupleSpace service
    pub fn new(service_locator: Arc<dyn plexspaces_actor::ServiceLocator>) -> Self {
        Self {
            service_locator,
            metric_scopes: BoundedScopes::new(ScopeLabels::new),
        }
    }

    /// The caller's context and the tuple space of its tenant and namespace.
    ///
    /// # Errors
    /// `UNAUTHENTICATED` without a valid tenant context; `INTERNAL` if no factory is registered.
    async fn scoped_space(
        &self,
        metadata: &MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<(plexspaces_actor::RequestContext, Arc<dyn TupleSpaceProvider>), Status> {
        // The one chokepoint of every RPC: the space is the context's tenant and namespace, so
        // an empty namespace (a restricted token that sent no `x-namespace`) is refused here,
        // before a space is opened or its scope admitted to the metrics.
        let ctx = authorized_request_context(
            metadata,
            extensions,
            &std::collections::HashMap::new(),
            &self.service_locator,
            plexspaces_actor::FallbackStatus::Unauthenticated,
            "",
        )
        .await?;
        let factory = self
            .service_locator
            .get_tuplespace_factory()
            .await
            .ok_or_else(|| Status::internal("TupleSpaceFactory not available"))?;
        let space = factory.space(&ctx.tenant_id, &ctx.namespace);
        self.admit_scope(&ctx).await;
        Ok((ctx, space))
    }

    /// Gives the scope of a tuple space that was opened for an authenticated tenant its own
    /// series, here and in the metrics service. This is the only place a request's namespace
    /// is admitted, and only once the tenant was verified and the space exists: a request that
    /// fails authentication never reaches it, and the per-tenant and global caps bound the rest.
    async fn admit_scope(&self, ctx: &plexspaces_actor::RequestContext) {
        admit_established_scope(
            &self.metric_scopes,
            self.service_locator.as_ref(),
            &ctx.tenant_id,
            &ctx.namespace,
        )
        .await;
    }

    /// The pattern a request's template describes.
    fn pattern_of(template: Option<ProtoTuple>, operation: &str) -> Result<Pattern, Status> {
        let template = template.ok_or_else(|| {
            Status::invalid_argument(format!("Template is required for {operation} operation"))
        })?;
        proto_template_to_pattern(&template).map_err(|e| Status::invalid_argument(e.to_string()))
    }

    /// Counts one request, labelled with the caller's scope.
    fn record(&self, operation: &'static str, ctx: &plexspaces_actor::RequestContext) {
        let scope = self.metric_scopes.get(&ctx.tenant_id, &ctx.namespace);
        metrics::counter!(
            "plexspaces_tuplespace_requests_total",
            "operation" => operation,
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone(),
        )
        .increment(1);
    }

    /// Convert TupleSpaceError to gRPC Status
    fn tuplespace_error_to_status(error: TupleSpaceError) -> Status {
        match error {
            TupleSpaceError::NotFound => Status::not_found("Tuple not found"),
            TupleSpaceError::PatternError(msg) => {
                Status::invalid_argument(format!("Pattern error: {}", msg))
            }
            TupleSpaceError::LeaseError(msg) => {
                Status::failed_precondition(format!("Lease error: {}", msg))
            }
            TupleSpaceError::InvalidConfiguration(msg) => {
                Status::invalid_argument(format!("Invalid configuration: {}", msg))
            }
            TupleSpaceError::NotImplemented(msg) => Status::unimplemented(msg),
            _ => Status::internal(format!("TupleSpace error: {}", error)),
        }
    }
}

#[tonic::async_trait]
impl TupleSpaceService for TupleSpaceServiceImpl {
    /// Write tuples to the caller's tuple space
    async fn write(
        &self,
        request: Request<WriteRequest>,
    ) -> Result<Response<WriteResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        if req.tuples.is_empty() {
            return Err(Status::invalid_argument("At least one tuple required"));
        }
        let tuples: Vec<Tuple> = req
            .tuples
            .iter()
            .map(|t| proto_tuple_to_tuple(t).map_err(|e| Status::invalid_argument(e.to_string())))
            .collect::<Result<_, _>>()?;

        let (ctx, space) = self.scoped_space(&metadata, &extensions).await?;
        self.record("write", &ctx);
        let mut tuple_ids = Vec::with_capacity(tuples.len());
        for (tuple, proto) in tuples.into_iter().zip(&req.tuples) {
            space.write(tuple).await.map_err(Self::tuplespace_error_to_status)?;
            tuple_ids.push(if proto.id.is_empty() {
                ulid::Ulid::new().to_string()
            } else {
                proto.id.clone()
            });
        }
        Ok(Response::new(WriteResponse {
            request_id: req.request_id,
            tuple_ids,
        }))
    }

    /// Read tuples from the caller's tuple space (non-destructive)
    async fn read(&self, request: Request<ReadRequest>) -> Result<Response<ReadResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let pattern = Self::pattern_of(req.template, "read")?;

        let (ctx, space) = self.scoped_space(&metadata, &extensions).await?;
        self.record("read", &ctx);
        let tuples = space.read(&pattern).await.map_err(Self::tuplespace_error_to_status)?;
        Ok(Response::new(ReadResponse {
            request_id: req.request_id,
            tuples: tuples.iter().map(tuple_to_proto_tuple).collect(),
            has_more: false,
        }))
    }

    /// Take one matching tuple from the caller's tuple space (destructive)
    async fn take(&self, request: Request<ReadRequest>) -> Result<Response<ReadResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let pattern = Self::pattern_of(req.template, "take")?;

        let (ctx, space) = self.scoped_space(&metadata, &extensions).await?;
        self.record("take", &ctx);
        let taken = space.take(&pattern).await.map_err(Self::tuplespace_error_to_status)?;
        Ok(Response::new(ReadResponse {
            request_id: req.request_id,
            tuples: taken.iter().map(tuple_to_proto_tuple).collect(),
            has_more: false,
        }))
    }

    /// Count matching tuples
    async fn count(
        &self,
        request: Request<CountRequest>,
    ) -> Result<Response<CountResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let pattern = Self::pattern_of(req.template, "count")?;

        let (ctx, space) = self.scoped_space(&metadata, &extensions).await?;
        self.record("count", &ctx);
        let count = space.count(&pattern).await.map_err(Self::tuplespace_error_to_status)?;
        Ok(Response::new(CountResponse {
            request_id: req.request_id,
            count: count as i64,
        }))
    }

    /// Check if matching tuples exist
    async fn exists(
        &self,
        request: Request<ExistsRequest>,
    ) -> Result<Response<ExistsResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let pattern = Self::pattern_of(req.template, "exists")?;

        let (ctx, space) = self.scoped_space(&metadata, &extensions).await?;
        self.record("exists", &ctx);
        let count = space.count(&pattern).await.map_err(Self::tuplespace_error_to_status)?;
        Ok(Response::new(ExistsResponse {
            request_id: req.request_id,
            exists: count > 0,
        }))
    }

    /// Streaming subscriptions are not offered over gRPC.
    async fn subscribe(
        &self,
        _request: Request<plexspaces_proto::tuplespace::v1::SubscribeRequest>,
    ) -> Result<Response<plexspaces_proto::tuplespace::v1::SubscribeResponse>, Status> {
        Err(Status::unimplemented("Subscribe is not supported"))
    }

    /// Streaming subscriptions are not offered over gRPC.
    async fn unsubscribe(
        &self,
        _request: Request<plexspaces_proto::tuplespace::v1::UnsubscribeRequest>,
    ) -> Result<Response<Empty>, Status> {
        Err(Status::unimplemented("Unsubscribe is not supported"))
    }

    /// Transactions are not offered.
    async fn begin_transaction(
        &self,
        _request: Request<plexspaces_proto::tuplespace::v1::BeginTransactionRequest>,
    ) -> Result<Response<plexspaces_proto::tuplespace::v1::BeginTransactionResponse>, Status> {
        Err(Status::unimplemented("Transactions are not supported"))
    }

    /// Transactions are not offered.
    async fn commit_transaction(
        &self,
        _request: Request<plexspaces_proto::tuplespace::v1::CommitTransactionRequest>,
    ) -> Result<Response<plexspaces_proto::tuplespace::v1::CommitTransactionResponse>, Status> {
        Err(Status::unimplemented("Transactions are not supported"))
    }

    /// Transactions are not offered.
    async fn abort_transaction(
        &self,
        _request: Request<plexspaces_proto::tuplespace::v1::AbortTransactionRequest>,
    ) -> Result<Response<plexspaces_proto::tuplespace::v1::AbortTransactionResponse>, Status> {
        Err(Status::unimplemented("Transactions are not supported"))
    }

    /// Clear every tuple in the caller's tuple space
    async fn clear(&self, request: Request<Empty>) -> Result<Response<Empty>, Status> {
        let (ctx, space) = self.scoped_space(request.metadata(), request.extensions()).await?;
        self.record("clear", &ctx);
        space.clear().await.map_err(Self::tuplespace_error_to_status)?;
        Ok(Response::new(Empty {}))
    }

    /// Leases are fixed when a tuple is written; renewal is not supported.
    async fn renew_lease(
        &self,
        _request: Request<plexspaces_proto::tuplespace::v1::RenewLeaseRequest>,
    ) -> Result<Response<plexspaces_proto::tuplespace::v1::RenewLeaseResponse>, Status> {
        Err(Status::unimplemented("Lease renewal is not supported"))
    }

    /// Usage statistics of the caller's tuple space
    async fn get_stats(
        &self,
        request: Request<Empty>,
    ) -> Result<Response<GetStatsResponse>, Status> {
        let (ctx, space) = self.scoped_space(request.metadata(), request.extensions()).await?;
        self.record("get_stats", &ctx);
        let stats = space.stats().await.map_err(Self::tuplespace_error_to_status)?;
        Ok(Response::new(GetStatsResponse {
            request_id: ulid::Ulid::new().to_string(),
            stats: Some(StorageStats {
                tuple_count: stats.current_size() as u64,
                memory_bytes: 0,
                write_operations: stats.total_writes(),
                read_operations: stats.total_reads(),
                take_operations: stats.total_takes(),
                total_operations: stats.total_writes() + stats.total_reads() + stats.total_takes(),
                avg_latency_ms: 0.0,
            }),
        }))
    }
}
