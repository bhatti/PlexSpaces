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

//! Data-store dashboard views, each served from this node or forwarded to the node the request
//! names: key/value entries (`GetKeyValues`) and tuple spaces (`GetTupleSpaces`).

use std::sync::Arc;
use tonic::{Request, Response, Status};

use plexspaces_proto::dashboard::v1::{
    GetKeyValuesRequest, GetKeyValuesResponse, GetTupleSpacesRequest, GetTupleSpacesResponse,
    KeyValueDashboardEntry, TupleSpaceSummary,
};

use plexspaces_actor::RequestContextExt;

use super::scope::point_ctx;
use super::service::DashboardServiceImpl;

impl DashboardServiceImpl {
    pub(super) async fn get_key_values_impl(
        &self,
        request: Request<GetKeyValuesRequest>,
    ) -> Result<Response<GetKeyValuesResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let local_id = self.local_node_id_string().await;
        let caller = self.dashboard_caller(&metadata, &extensions).await?;
        // Key/value data lives in one (tenant, namespace): the namespace the request names, else
        // the caller's current one, authorized against the grant (a restricted token that names
        // none is refused) before anything is read or forwarded.
        let ctx = point_ctx(&caller, &req.namespace)?;

        if Self::is_local_node_id(&local_id, &req.node_id) {
            self.local_key_values(&req, &ctx).await
        } else {
            self.remote_key_values(req, &ctx).await
        }
    }

    async fn local_key_values(
        &self,
        req: &GetKeyValuesRequest,
        ctx: &plexspaces_actor::RequestContext,
    ) -> Result<Response<GetKeyValuesResponse>, Status> {
        let kv = self
            .service_locator
            .get_keyvalue_store()
            .await
            .ok_or_else(|| Status::unavailable("Key/value store not available"))?;

        let all_keys = kv
            .list_keys(ctx, &req.prefix)
            .await
            .map_err(|e| Self::local_failure("Key/value list", &e))?;

        let (offset, limit) = Self::page_window(req.page.as_ref())?;
        let total_size = all_keys.len();
        let has_next = (offset + limit) < total_size;
        let page_keys: Vec<String> = all_keys.into_iter().skip(offset).take(limit).collect();

        let mut entries = Vec::with_capacity(page_keys.len());
        for key in &page_keys {
            let value_bytes = kv
                .get(ctx, key)
                .await
                .unwrap_or_default()
                .unwrap_or_default();
            let size_bytes = value_bytes.len() as u64;
            let value_preview =
                String::from_utf8_lossy(&value_bytes[..value_bytes.len().min(100)]).to_string();
            entries.push(KeyValueDashboardEntry {
                key: key.clone(),
                value_preview,
                size_bytes,
            });
        }

        Ok(Response::new(GetKeyValuesResponse {
            request_id: req.request_id.clone(),
            entries,
            page: Some(plexspaces_proto::common::v1::PageResponse {
                request_id: ulid::Ulid::new().to_string(),
                total_size: total_size as i32,
                total_size_known: true,
                offset: offset as i32,
                limit: limit as i32,
                has_next,
            }),
        }))
    }

    /// Remote node — forward via KeyValue gRPC client
    async fn remote_key_values(
        &self,
        req: GetKeyValuesRequest,
        ctx: &plexspaces_actor::RequestContext,
    ) -> Result<Response<GetKeyValuesResponse>, Status> {
        let channel = self
            .get_remote_channel(
                &req.node_id,
                plexspaces_actor::grpc_connection_manager::ServiceType::ServiceNameKeyValueService,
            )
            .await?;
        let mut client = plexspaces_actor::grpc_client!(
            plexspaces_proto::keyvalue::v1::key_value_service_client::KeyValueServiceClient,
            channel
        );
        let list_req = plexspaces_proto::keyvalue::v1::ListRequest {
            request_id: ulid::Ulid::new().to_string(),
            prefix: req.prefix,
        };
        let mut remote_req = tonic::Request::new(list_req);
        *remote_req.metadata_mut() = Self::remote_metadata(ctx);
        let resp = self
            .peer_call(
                "Remote key/value list",
                &req.node_id,
                client.list(remote_req),
            )
            .await?;
        let (offset, limit) = Self::page_window(req.page.as_ref())?;
        let keys = resp.into_inner().keys;
        let total_size = keys.len();
        let has_next = (offset + limit) < total_size;
        let page_keys: Vec<String> = keys.into_iter().skip(offset).take(limit).collect();
        let entries = page_keys
            .into_iter()
            .map(|key| KeyValueDashboardEntry {
                key,
                value_preview: String::new(),
                size_bytes: 0,
            })
            .collect();
        Ok(Response::new(GetKeyValuesResponse {
            request_id: req.request_id.clone(),
            entries,
            page: Some(plexspaces_proto::common::v1::PageResponse {
                request_id: ulid::Ulid::new().to_string(),
                total_size: total_size as i32,
                total_size_known: true,
                offset: offset as i32,
                limit: limit as i32,
                has_next,
            }),
        }))
    }

    pub(super) async fn get_tuple_spaces_impl(
        &self,
        request: Request<GetTupleSpacesRequest>,
    ) -> Result<Response<GetTupleSpacesResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let local_id = self.local_node_id_string().await;
        let caller = self.dashboard_caller(&metadata, &extensions).await?;
        // The tuple space shown: the request body's namespace wins over the header's, and with
        // neither the shared `default` space. Whichever one it is gets authorized, the fallback
        // included (a restricted token that holds no `default` is refused, not shown it).
        let namespace = if !req.namespace.is_empty() {
            req.namespace.clone()
        } else if !caller.namespace().is_empty() {
            caller.namespace().to_string()
        } else {
            "default".to_string()
        };
        let ctx = point_ctx(&caller, &namespace)?;

        if Self::is_local_node_id(&local_id, &req.node_id) {
            self.local_tuple_spaces(req, &ctx).await
        } else {
            self.remote_tuple_spaces(req, &ctx).await
        }
    }

    async fn local_tuple_spaces(
        &self,
        req: GetTupleSpacesRequest,
        ctx: &plexspaces_actor::RequestContext,
    ) -> Result<Response<GetTupleSpacesResponse>, Status> {
        let namespace = ctx.namespace().to_string();
        let factory = self
            .service_locator
            .get_tuplespace_factory()
            .await
            .ok_or_else(|| Status::unavailable("TupleSpaceFactory not available"))?;
        let provider: Arc<dyn plexspaces_tuplespace::TupleSpaceProvider> =
            factory.space(&ctx.tenant_id, &namespace);

        use plexspaces_tuplespace::{Pattern, PatternField};
        let wildcard = Pattern::new(vec![PatternField::Wildcard]);
        let count = provider
            .count(&wildcard)
            .await
            .map_err(|e| Self::local_failure("Tuple count", &e))?;
        let raw_tuples = provider
            .read(&wildcard)
            .await
            .map_err(|e| Self::local_failure("Tuple read", &e))?;
        // Convert to proto Tuple and take up to 20 as sample
        let sample_tuples: Vec<plexspaces_proto::tuplespace::v1::Tuple> = raw_tuples
            .into_iter()
            .take(20)
            .map(|t| plexspaces_tuplespace::proto_conversion::tuple_to_proto_tuple(&t))
            .collect();

        let summary = TupleSpaceSummary {
            namespace,
            pattern: req.pattern.clone(),
            tuple_count: count as u64,
            sample_tuples,
        };

        Ok(Response::new(GetTupleSpacesResponse {
            request_id: req.request_id.clone(),
            spaces: vec![summary],
        }))
    }

    /// Remote node — forward via TupleSpace gRPC count call
    async fn remote_tuple_spaces(
        &self,
        req: GetTupleSpacesRequest,
        ctx: &plexspaces_actor::RequestContext,
    ) -> Result<Response<GetTupleSpacesResponse>, Status> {
        let channel = self
            .get_remote_channel(
                &req.node_id,
                plexspaces_actor::grpc_connection_manager::ServiceType::ServiceNameTuplespaceService,
            )
            .await?;
        let mut client = plexspaces_actor::grpc_client!(
            plexspaces_proto::tuplespace::v1::tuple_space_service_client::TupleSpaceServiceClient,
            channel
        );
        let count_req = plexspaces_proto::tuplespace::v1::CountRequest {
            template: None,
            ..Default::default()
        };
        let mut remote_req = tonic::Request::new(count_req);
        *remote_req.metadata_mut() = Self::remote_metadata(ctx);
        // A failed count is an error, not a space with no tuples: a count of 0 would read as
        // "empty" on the page.
        let count = self
            .peer_call("Remote tuple count", &req.node_id, client.count(remote_req))
            .await
            .map(|r| r.into_inner().count)?;
        Ok(Response::new(GetTupleSpacesResponse {
            request_id: req.request_id.clone(),
            spaces: vec![TupleSpaceSummary {
                namespace: ctx.namespace().to_string(),
                pattern: req.pattern,
                tuple_count: count as u64,
                sample_tuples: vec![],
            }],
        }))
    }
}
