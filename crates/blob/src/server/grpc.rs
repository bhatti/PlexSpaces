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

//! gRPC Blob Service Implementation
//!
//! ## Purpose
//! Implements the BlobService gRPC interface for blob storage operations.
//!
//! ## Security
//! The caller's tenant comes from the `x-tenant-id` metadata, which the node's auth layer (`node::grpc_auth`)
//! strips from the client request and sets from the verified JWT (see [`super::context`]).
//! Every RPC maps [`BlobError`] to a gRPC status through [`BlobError::to_status`]:
//! `NOT_FOUND`, `INVALID_ARGUMENT` and `UNAUTHENTICATED` for the matching variants, `INTERNAL`
//! for everything else, so a storage outage never looks like a missing blob.

use super::context::authorized_blob_context;
use crate::helpers::{datetime_to_timestamp, duration_from_proto, expiry_from};
use crate::{repository::ListFilters, BlobError, BlobService, UploadBlobParams};
use chrono::{Duration, Utc};
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::PageResponse;
use plexspaces_proto::storage::v1::{
    blob_service_server::BlobService as BlobServiceTrait, DeleteBlobRequest, DeleteBlobResponse,
    DownloadBlobRequest, DownloadBlobResponse, GeneratePresignedUrlRequest,
    GeneratePresignedUrlResponse, GetBlobMetadataRequest, GetBlobMetadataResponse,
    ListBlobsRequest, ListBlobsResponse, UploadBlobRequest, UploadBlobResponse,
};
use std::sync::Arc;
use tokio_stream::{wrappers::ReceiverStream, StreamExt};
use tonic::{Request, Response, Status};

/// Largest payload of one `DownloadBlob` stream message.
const DOWNLOAD_CHUNK_SIZE: usize = 64 * 1024;
/// Validity of a presigned URL when the request names none.
const DEFAULT_PRESIGN_EXPIRY: Duration = Duration::hours(1);

/// gRPC service implementation for blob storage operations
pub struct BlobServiceImpl {
    /// Blob service for actual operations
    blob_service: Arc<BlobService>,
}

/// `Some(value)` unless `value` is empty.
fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

/// The client-supplied duration, or `None` when the request names none.
///
/// `INVALID_ARGUMENT` for a negative or out-of-range duration; client input never panics.
#[allow(clippy::result_large_err)] // tonic::Status is the canonical gRPC error type
fn requested_duration(d: Option<prost_types::Duration>) -> Result<Option<Duration>, Status> {
    d.as_ref()
        .map(duration_from_proto)
        .transpose()
        .map_err(|e| e.to_status())
}

impl BlobServiceImpl {
    /// Create new blob service implementation
    pub fn new(blob_service: Arc<BlobService>) -> Self {
        Self { blob_service }
    }

    /// Build the [`RequestContext`] from gRPC metadata and the auth layer's marker, authorized
    /// for the request's namespace (the chokepoint every RPC of this service calls).
    ///
    /// The identity and the grant are only trustworthy because the node's gRPC auth layer
    /// replaced any client-supplied values with the verified ones and marked the request; a
    /// request without the marker or with a missing or empty tenant is `UNAUTHENTICATED`, a
    /// namespace outside the grant `PERMISSION_DENIED`.
    #[allow(clippy::result_large_err)] // tonic::Status is the canonical gRPC error type
    fn extract_context<T>(request: &Request<T>) -> Result<RequestContext, Status> {
        let headers = request.metadata().clone().into_headers();
        authorized_blob_context(&headers, request.extensions()).map_err(|e| e.to_status())
    }
}

/// Resolve the requested page into `(limit, offset)`, rejecting values that cannot be served.
#[allow(clippy::result_large_err)] // tonic::Status is the canonical gRPC error type
fn page_window(
    page: Option<&plexspaces_proto::common::v1::PageRequest>,
) -> Result<(i64, i64), Status> {
    let (offset, limit) = page.map_or((0, 0), |p| (p.offset, p.limit));
    let (offset, limit) = plexspaces_common::page_window(offset, limit)
        .map_err(|e| Status::invalid_argument(e.to_string()))?;
    Ok((limit as i64, offset as i64))
}

#[cfg(test)]
mod page_window_tests {
    use super::page_window;
    use plexspaces_proto::common::v1::PageRequest;

    fn window(limit: i32, offset: i32) -> Result<(i64, i64), tonic::Code> {
        let page = PageRequest { limit, offset, ..Default::default() };
        page_window(Some(&page)).map_err(|status| status.code())
    }

    #[test]
    fn the_limit_follows_the_common_rule_and_a_negative_value_is_refused() {
        let default = plexspaces_common::DEFAULT_PAGE_SIZE as i64;
        let max = plexspaces_common::MAX_PAGE_SIZE as i64;
        assert_eq!(page_window(None).map_err(|status| status.code()), Ok((default, 0)));
        assert_eq!(window(0, 3), Ok((default, 3)));
        assert_eq!(window(max as i32 + 1, 0), Ok((max, 0)));
        assert_eq!(window(-1, 0), Err(tonic::Code::InvalidArgument));
        assert_eq!(window(5, -1), Err(tonic::Code::InvalidArgument));
    }
}

#[tonic::async_trait]
impl BlobServiceTrait for BlobServiceImpl {
    type DownloadBlobStream = ReceiverStream<Result<DownloadBlobResponse, Status>>;

    /// Upload a blob
    async fn upload_blob(
        &self,
        request: Request<UploadBlobRequest>,
    ) -> Result<Response<UploadBlobResponse>, Status> {
        let ctx = Self::extract_context(&request)?;
        let req = request.into_inner();

        let metadata = self
            .blob_service
            .upload_blob(
                &ctx,
                UploadBlobParams {
                    name: req.name,
                    data: req.data.into(),
                    content_type: non_empty(req.content_type),
                    blob_group: non_empty(req.blob_group),
                    kind: non_empty(req.kind),
                    metadata: req.metadata,
                    tags: req.tags,
                    expires_after: requested_duration(req.expires_after)?,
                },
            )
            .await
            .map_err(|e| e.to_status())?;

        Ok(Response::new(UploadBlobResponse {
            request_id: req.request_id,
            metadata: Some(metadata),
        }))
    }

    /// Download a blob (streaming): the metadata first, then the content in chunks
    async fn download_blob(
        &self,
        request: Request<DownloadBlobRequest>,
    ) -> Result<Response<Self::DownloadBlobStream>, Status> {
        let ctx = Self::extract_context(&request)?;
        let req = request.into_inner();
        if req.blob_id.is_empty() {
            return Err(Status::invalid_argument("blob_id is required"));
        }

        let (metadata, object) = self
            .blob_service
            .open_blob(&ctx, &req.blob_id)
            .await
            .map_err(|e| e.to_status())?;

        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let request_id = req.request_id;
        tokio::spawn(async move {
            let head = DownloadBlobResponse {
                request_id: request_id.clone(),
                metadata: Some(metadata),
                data: vec![],
            };
            if tx.send(Ok(head)).await.is_err() {
                return;
            }
            let mut content = object.into_stream();
            while let Some(chunk) = content.next().await {
                match chunk {
                    Ok(bytes) => {
                        for part in bytes.chunks(DOWNLOAD_CHUNK_SIZE) {
                            let message = DownloadBlobResponse {
                                request_id: request_id.clone(),
                                metadata: None,
                                data: part.to_vec(),
                            };
                            if tx.send(Ok(message)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(BlobError::from(e).to_status())).await;
                        return;
                    }
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    /// Get blob metadata
    async fn get_blob_metadata(
        &self,
        request: Request<GetBlobMetadataRequest>,
    ) -> Result<Response<GetBlobMetadataResponse>, Status> {
        let ctx = Self::extract_context(&request)?;
        let req = request.into_inner();
        if req.blob_id.is_empty() {
            return Err(Status::invalid_argument("blob_id is required"));
        }

        let metadata = self
            .blob_service
            .get_metadata(&ctx, &req.blob_id)
            .await
            .map_err(|e| e.to_status())?;

        Ok(Response::new(GetBlobMetadataResponse {
            request_id: req.request_id,
            metadata: Some(metadata),
        }))
    }

    /// List blobs, newest first
    async fn list_blobs(
        &self,
        request: Request<ListBlobsRequest>,
    ) -> Result<Response<ListBlobsResponse>, Status> {
        let ctx = Self::extract_context(&request)?;
        let req = request.into_inner();

        let filters = ListFilters {
            name: None,
            name_prefix: non_empty(req.name_prefix),
            blob_group: non_empty(req.blob_group),
            kind: non_empty(req.kind),
            sha256: non_empty(req.sha256),
        };
        let (limit, offset) = page_window(req.page.as_ref())?;

        let (blobs, total_count) = self
            .blob_service
            .list_blobs(&ctx, &filters, limit, offset)
            .await
            .map_err(|e| e.to_status())?;

        let page = PageResponse {
            request_id: ulid::Ulid::new().to_string(),
            total_size: i32::try_from(total_count).unwrap_or(i32::MAX),
            total_size_known: true,
            offset: offset as i32,
            limit: limit as i32,
            has_next: offset + limit < total_count,
        };
        Ok(Response::new(ListBlobsResponse {
            request_id: req.request_id,
            blobs,
            page: Some(page),
        }))
    }

    /// Delete a blob
    async fn delete_blob(
        &self,
        request: Request<DeleteBlobRequest>,
    ) -> Result<Response<DeleteBlobResponse>, Status> {
        let ctx = Self::extract_context(&request)?;
        let req = request.into_inner();
        if req.blob_id.is_empty() {
            return Err(Status::invalid_argument("blob_id is required"));
        }

        self.blob_service
            .delete_blob(&ctx, &req.blob_id)
            .await
            .map_err(|e| e.to_status())?;

        Ok(Response::new(DeleteBlobResponse {
            request_id: req.request_id,
        }))
    }

    /// Generate presigned URL (`s3` and `embedded` backends only)
    async fn generate_presigned_url(
        &self,
        request: Request<GeneratePresignedUrlRequest>,
    ) -> Result<Response<GeneratePresignedUrlResponse>, Status> {
        let ctx = Self::extract_context(&request)?;
        let req = request.into_inner();
        if req.blob_id.is_empty() {
            return Err(Status::invalid_argument("blob_id is required"));
        }
        if req.operation.is_empty() {
            return Err(Status::invalid_argument("operation is required"));
        }

        let expires_after =
            requested_duration(req.expires_after)?.unwrap_or(DEFAULT_PRESIGN_EXPIRY);
        let expires_at = expiry_from(Utc::now(), expires_after).map_err(|e| e.to_status())?;
        let url = self
            .blob_service
            .generate_presigned_url(&ctx, &req.blob_id, &req.operation, expires_after)
            .await
            .map_err(|e| e.to_status())?
            .ok_or_else(|| {
                Status::failed_precondition(
                    "presigned URLs are not supported by the configured blob backend",
                )
            })?;

        Ok(Response::new(GeneratePresignedUrlResponse {
            request_id: req.request_id,
            url,
            expires_at: Some(datetime_to_timestamp(expires_at)),
        }))
    }
}
