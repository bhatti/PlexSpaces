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

//! Blob dashboard views, each served from this node or forwarded to the node the request
//! names: the blob list (`GetBlobs`) and download links (`GetBlobPresignedUrl`).

use tonic::{Request, Response, Status};

use plexspaces_actor::RequestContext;
use plexspaces_proto::dashboard::v1::{
    GetBlobPresignedUrlRequest, GetBlobPresignedUrlResponse, GetBlobsRequest, GetBlobsResponse,
};

use super::scope::blob_scope;
use super::service::DashboardServiceImpl;

impl DashboardServiceImpl {
    /// List blobs for the dashboard.
    ///
    /// Blobs live in the exact `(tenant, namespace)` scope of the caller, so the scope is the
    /// verified tenant (`x-tenant-id`) and the caller's current namespace (`x-namespace`), the
    /// same as the blob REST and gRPC APIs. A remote node receives the same metadata, so it
    /// resolves the identical scope. The request carries no tenant or namespace.
    pub(super) async fn get_blobs_impl(
        &self,
        request: Request<GetBlobsRequest>,
    ) -> Result<Response<GetBlobsResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let local_id = self.local_node_id_string().await;
        let caller = self.dashboard_caller(&metadata, &extensions).await?;
        // Blobs live in the caller's current namespace, authorized before anything is read or
        // forwarded: a restricted token without a namespace is refused.
        let ctx = blob_scope(&caller)?;

        if Self::is_local_node_id(&local_id, &req.node_id) {
            self.local_blobs(&req, &ctx).await
        } else {
            self.remote_blobs(req, &ctx).await
        }
    }

    async fn local_blobs(
        &self,
        req: &GetBlobsRequest,
        ctx: &RequestContext,
    ) -> Result<Response<GetBlobsResponse>, Status> {
        let blob_svc = self
            .service_locator
            .get_blob_service()
            .await
            .ok_or_else(|| Status::unavailable("Blob service not available"))?;

        let (offset, limit) = Self::page_window(req.page.as_ref())?;
        let filters = plexspaces_common::blob::ListFilters {
            name_prefix: (!req.prefix.is_empty()).then(|| req.prefix.clone()),
            kind: (!req.kind.is_empty()).then(|| req.kind.clone()),
            ..Default::default()
        };
        let (blobs, total) = blob_svc
            .list_blobs(ctx, &filters, limit as i64, offset as i64)
            .await
            .map_err(|e| Self::local_failure("Blob list", &e))?;
        let has_next = has_next_page(offset as i64, blobs.len(), total);

        let page_response = plexspaces_proto::common::v1::PageResponse {
            request_id: ulid::Ulid::new().to_string(),
            total_size: i32::try_from(total).unwrap_or(i32::MAX),
            total_size_known: true,
            offset: offset as i32,
            limit: limit as i32,
            has_next,
        };

        Ok(Response::new(GetBlobsResponse {
            request_id: req.request_id.clone(),
            blobs,
            page: Some(page_response),
        }))
    }

    /// Remote node — forward via Blob gRPC client
    async fn remote_blobs(
        &self,
        req: GetBlobsRequest,
        ctx: &RequestContext,
    ) -> Result<Response<GetBlobsResponse>, Status> {
        let channel = self
            .get_remote_channel(
                &req.node_id,
                plexspaces_actor::grpc_connection_manager::ServiceType::ServiceNameBlobService,
            )
            .await?;
        let mut client = plexspaces_actor::grpc_client!(
            plexspaces_proto::storage::v1::blob_service_client::BlobServiceClient,
            channel
        );
        let (offset, limit) = Self::page_window(req.page.as_ref())?;
        let list_req = plexspaces_proto::storage::v1::ListBlobsRequest {
            name_prefix: req.prefix,
            kind: req.kind,
            page: Some(plexspaces_proto::common::v1::PageRequest {
                offset: offset as i32,
                limit: limit as i32,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut remote_req = tonic::Request::new(list_req);
        *remote_req.metadata_mut() = Self::remote_metadata(ctx);
        let resp = self
            .peer_call(
                "Remote blob list",
                &req.node_id,
                client.list_blobs(remote_req),
            )
            .await?;
        let inner = resp.into_inner();
        let page = inner.page;
        Ok(Response::new(GetBlobsResponse {
            request_id: req.request_id.clone(),
            blobs: inner.blobs,
            page,
        }))
    }

    /// Presigned download URL for a blob in the caller's scope (see [`Self::get_blobs_impl`]).
    pub(super) async fn get_blob_presigned_url_impl(
        &self,
        request: Request<GetBlobPresignedUrlRequest>,
    ) -> Result<Response<GetBlobPresignedUrlResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let local_id = self.local_node_id_string().await;
        let caller = self.dashboard_caller(&metadata, &extensions).await?;
        let ctx = blob_scope(&caller)?;

        if Self::is_local_node_id(&local_id, &req.node_id) {
            self.local_presigned_url(&req, &ctx).await
        } else {
            self.remote_presigned_url(req, &ctx).await
        }
    }

    async fn local_presigned_url(
        &self,
        req: &GetBlobPresignedUrlRequest,
        ctx: &RequestContext,
    ) -> Result<Response<GetBlobPresignedUrlResponse>, Status> {
        let blob_svc = self
            .service_locator
            .get_blob_service()
            .await
            .ok_or_else(|| Status::unavailable("Blob service not available"))?;

        match blob_svc
            .generate_presigned_url(ctx, &req.blob_id, "GET", chrono::Duration::seconds(3600))
            .await
        {
            Ok(Some(url)) => Ok(Response::new(GetBlobPresignedUrlResponse {
                request_id: req.request_id.clone(),
                url,
                error: String::new(),
                expires_at: Some(prost_types::Timestamp {
                    seconds: (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp(),
                    nanos: 0,
                }),
            })),
            Ok(None) => Ok(Response::new(GetBlobPresignedUrlResponse {
                request_id: req.request_id.clone(),
                url: String::new(),
                error: "Presigned URLs not supported by this blob backend".to_string(),
                expires_at: None,
            })),
            Err(e) => {
                let msg = e.to_string();
                let user_msg = if msg.contains("Access key")
                    || msg.contains("credentials")
                    || msg.contains("Configuration error")
                {
                    "Download unavailable: blob storage not configured for presigned URLs"
                        .to_string()
                } else {
                    Self::local_failure("Download", &e).message().to_string()
                };
                Ok(Response::new(GetBlobPresignedUrlResponse {
                    request_id: req.request_id.clone(),
                    url: String::new(),
                    error: user_msg,
                    expires_at: None,
                }))
            }
        }
    }

    /// Remote node — forward via Blob gRPC client
    async fn remote_presigned_url(
        &self,
        req: GetBlobPresignedUrlRequest,
        ctx: &RequestContext,
    ) -> Result<Response<GetBlobPresignedUrlResponse>, Status> {
        let channel = self
            .get_remote_channel(
                &req.node_id,
                plexspaces_actor::grpc_connection_manager::ServiceType::ServiceNameBlobService,
            )
            .await?;
        let mut client = plexspaces_actor::grpc_client!(
            plexspaces_proto::storage::v1::blob_service_client::BlobServiceClient,
            channel
        );
        let presign_req = plexspaces_proto::storage::v1::GeneratePresignedUrlRequest {
            blob_id: req.blob_id,
            operation: "GET".to_string(),
            ..Default::default()
        };
        let mut remote_req = tonic::Request::new(presign_req);
        *remote_req.metadata_mut() = Self::remote_metadata(ctx);
        let answer = self
            .peer_call(
                "Remote presigned URL",
                &req.node_id,
                client.generate_presigned_url(remote_req),
            )
            .await;
        match answer {
            Ok(resp) => {
                let inner = resp.into_inner();
                Ok(Response::new(GetBlobPresignedUrlResponse {
                    request_id: req.request_id.clone(),
                    url: inner.url,
                    expires_at: inner.expires_at,
                    error: String::new(),
                }))
            }
            Err(failure) => Ok(Response::new(GetBlobPresignedUrlResponse {
                request_id: req.request_id.clone(),
                url: String::new(),
                error: failure.message().to_string(),
                expires_at: None,
            })),
        }
    }
}

/// Whether rows follow a page of `len` rows that starts at `offset`, out of `total`.
fn has_next_page(offset: i64, len: usize, total: i64) -> bool {
    offset.saturating_add(len as i64) < total
}

#[cfg(test)]
mod paging_tests {
    use super::has_next_page;

    #[test]
    fn a_page_has_a_next_one_only_while_rows_remain_after_it() {
        assert!(has_next_page(0, 2, 3));
        assert!(!has_next_page(0, 3, 3));
        assert!(!has_next_page(2, 1, 3));
        assert!(
            !has_next_page(5, 0, 3),
            "an offset past the end is an empty last page"
        );
    }
}
