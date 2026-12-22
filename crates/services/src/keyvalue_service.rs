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

//! gRPC `KeyValueService`: a thin wrapper over the node's local `KeyValueStore`.
//!
//! Lets remote clients use the same store actors and WASM modules use. Each RPC maps to one
//! store call; there is no logic here beyond request/response conversion.
//!
//! ## Tenant isolation
//! Tenant and namespace both come from the authenticated request context (`x-tenant-id`,
//! `x-namespace`); request bodies carry neither, so a caller can only address its own scope. A
//! request without a tenant is rejected with `UNAUTHENTICATED`.
//!
//! ## Limits
//! The `buf.validate` limits in `keyvalue.proto` are enforced here by `validate`, after
//! authentication, before the store is touched; violations are `INVALID_ARGUMENT`.
//!
//! ## Error mapping
//! `NotFound` → `NOT_FOUND`, `CasConflict` → `ABORTED`, `SerializationError` (incrementing a value
//! that is not a counter, or a counter that would overflow `i64`) → `FAILED_PRECONDITION`,
//! anything else → `INTERNAL`.
//!
//! ## Honest responses
//! The store cannot say whether a delete removed anything, so `Delete` only acknowledges, and
//! `GetTtl` reports a TTL only for a key that exists and expires (use `Exists` to tell a missing
//! key from a permanent one). Each RPC is exactly one store call.

use plexspaces_actor::grpc_request_context::authorized_request_context;
use plexspaces_actor::{FallbackStatus, RequestContext, RequestContextExt, ServiceLocator};
use plexspaces_common::{KeyValueStore, KeyValueStoreError};
use plexspaces_proto::keyvalue::v1::{
    key_value_service_server::KeyValueService, CasRequest, CasResponse, DecrementRequest,
    DecrementResponse, DeleteRequest, DeleteResponse, ExistsRequest, ExistsResponse, GetRequest,
    GetResponse, GetTtlRequest, GetTtlResponse, IncrementRequest, IncrementResponse, KeyValueEntry,
    ListRequest, ListResponse, MultiGetRequest, MultiGetResponse, MultiPutRequest,
    MultiPutResponse, PutRequest, PutResponse, PutWithTtlRequest, PutWithTtlResponse,
};
use std::sync::Arc;
use tonic::{Request, Response, Status};

mod validate;

#[cfg(test)]
mod tests;

/// gRPC server for [`KeyValueStore`] operations.
pub struct KeyValueServiceImpl {
    /// Authenticates requests and provides the registered `KeyValueStore`
    service_locator: Arc<dyn ServiceLocator>,
}

impl KeyValueServiceImpl {
    /// Creates the service; the store is looked up on each request.
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }

    /// The authenticated caller's context and the node's store.
    async fn scoped(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<(RequestContext, Arc<dyn KeyValueStore>), Status> {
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
        let store = self
            .service_locator
            .get_keyvalue_store()
            .await
            .ok_or_else(|| Status::unavailable("KeyValueStore not available"))?;
        Ok((ctx, store))
    }
}

fn status(error: KeyValueStoreError) -> Status {
    match error {
        KeyValueStoreError::NotFound(key) => Status::not_found(format!("Key not found: {key}")),
        KeyValueStoreError::CasConflict => Status::aborted("compare-and-swap conflict"),
        KeyValueStoreError::SerializationError(message) => Status::failed_precondition(message),
        KeyValueStoreError::StorageError(message) => Status::internal(message),
        KeyValueStoreError::TenantRequired => Status::unauthenticated("a tenant is required"),
    }
}

#[tonic::async_trait]
impl KeyValueService for KeyValueServiceImpl {
    async fn get(&self, request: Request<GetRequest>) -> Result<Response<GetResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        let value = store.get(&ctx, &req.key).await.map_err(status)?;
        Ok(Response::new(GetResponse {
            request_id: req.request_id,
            exists: value.is_some(),
            value: value.unwrap_or_default(),
        }))
    }

    async fn put(&self, request: Request<PutRequest>) -> Result<Response<PutResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        store.put(&ctx, &req.key, req.value).await.map_err(status)?;
        Ok(Response::new(PutResponse {
            request_id: req.request_id,
            success: true,
        }))
    }

    async fn delete(
        &self,
        request: Request<DeleteRequest>,
    ) -> Result<Response<DeleteResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        store.delete(&ctx, &req.key).await.map_err(status)?;
        Ok(Response::new(DeleteResponse {
            request_id: req.request_id,
        }))
    }

    async fn exists(
        &self,
        request: Request<ExistsRequest>,
    ) -> Result<Response<ExistsResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        let exists = store.exists(&ctx, &req.key).await.map_err(status)?;
        Ok(Response::new(ExistsResponse {
            request_id: req.request_id,
            exists,
        }))
    }

    async fn list(&self, request: Request<ListRequest>) -> Result<Response<ListResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::prefix(&req.prefix)?;
        let keys = store.list_keys(&ctx, &req.prefix).await.map_err(status)?;
        Ok(Response::new(ListResponse {
            request_id: req.request_id,
            keys,
        }))
    }

    async fn multi_get(
        &self,
        request: Request<MultiGetRequest>,
    ) -> Result<Response<MultiGetResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::keys(&req.keys)?;
        let keys: Vec<&str> = req.keys.iter().map(String::as_str).collect();
        let values = store.multi_get(&ctx, &keys).await.map_err(status)?;
        let entries = req
            .keys
            .iter()
            .zip(values)
            .map(|(key, value)| KeyValueEntry {
                key: key.clone(),
                exists: value.is_some(),
                value: value.unwrap_or_default(),
            })
            .collect();
        Ok(Response::new(MultiGetResponse {
            request_id: req.request_id,
            entries,
        }))
    }

    async fn multi_put(
        &self,
        request: Request<MultiPutRequest>,
    ) -> Result<Response<MultiPutResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::pairs(&req.pairs)?;
        let pairs: Vec<(&str, Vec<u8>)> = req
            .pairs
            .iter()
            .map(|pair| (pair.key.as_str(), pair.value.clone()))
            .collect();
        store.multi_put(&ctx, &pairs).await.map_err(status)?;
        Ok(Response::new(MultiPutResponse {
            request_id: req.request_id,
            success: true,
        }))
    }

    async fn put_with_ttl(
        &self,
        request: Request<PutWithTtlRequest>,
    ) -> Result<Response<PutWithTtlResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        let ttl = validate::ttl(req.ttl)?;
        store
            .put_with_ttl(&ctx, &req.key, req.value, ttl)
            .await
            .map_err(status)?;
        Ok(Response::new(PutWithTtlResponse {
            request_id: req.request_id,
            success: true,
        }))
    }

    async fn get_ttl(
        &self,
        request: Request<GetTtlRequest>,
    ) -> Result<Response<GetTtlResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        let ttl = store.get_ttl(&ctx, &req.key).await.map_err(status)?;
        Ok(Response::new(GetTtlResponse {
            request_id: req.request_id,
            ttl: ttl.map(|ttl| prost_types::Duration {
                seconds: i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX),
                nanos: i32::try_from(ttl.subsec_nanos()).unwrap_or(0),
            }),
        }))
    }

    async fn cas(&self, request: Request<CasRequest>) -> Result<Response<CasResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        // Empty bytes mean "the key must not exist".
        let expected = (!req.expected_value.is_empty()).then_some(req.expected_value);
        let success = store
            .cas(&ctx, &req.key, expected, req.new_value)
            .await
            .map_err(status)?;
        Ok(Response::new(CasResponse {
            request_id: req.request_id,
            success,
        }))
    }

    async fn increment(
        &self,
        request: Request<IncrementRequest>,
    ) -> Result<Response<IncrementResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        let value = store
            .increment(&ctx, &req.key, req.delta)
            .await
            .map_err(status)?;
        Ok(Response::new(IncrementResponse {
            request_id: req.request_id,
            value,
        }))
    }

    async fn decrement(
        &self,
        request: Request<DecrementRequest>,
    ) -> Result<Response<DecrementResponse>, Status> {
        let (ctx, store) = self
            .scoped(request.metadata(), request.extensions())
            .await?;
        let req = request.into_inner();
        validate::request_id(&req.request_id)?;
        validate::key(&req.key)?;
        let delta = req
            .delta
            .checked_neg()
            .ok_or_else(|| Status::invalid_argument("delta out of range"))?;
        let value = store
            .increment(&ctx, &req.key, delta)
            .await
            .map_err(status)?;
        Ok(Response::new(DecrementResponse {
            request_id: req.request_id,
            value,
        }))
    }
}
