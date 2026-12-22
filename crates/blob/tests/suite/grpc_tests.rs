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

//! gRPC-level tests of [`BlobServiceImpl`]: tenant isolation through request metadata, error
//! mapping and paging.

use super::service_tests::create_test_service;
use async_trait::async_trait;
use plexspaces_blob::server::grpc::BlobServiceImpl;
use plexspaces_blob::{BlobError, BlobRepository, BlobResult, BlobService, ListFilters};
use plexspaces_common::{AuthLayerApplied, RequestContext};
use plexspaces_proto::common::v1::PageRequest;
use plexspaces_proto::storage::v1::{
    blob_service_server::BlobService as _, BlobMetadata, DeleteBlobRequest, DownloadBlobRequest,
    GeneratePresignedUrlRequest, GetBlobMetadataRequest, ListBlobsRequest, UploadBlobRequest,
};
use std::sync::Arc;
use tokio_stream::StreamExt;
use tonic::{Code, Request};

/// Wrap `message` with the identity metadata the node's auth layer would have set on a node with
/// authentication off (the marker says so, so the request is unrestricted).
fn as_caller<T>(message: T, tenant: Option<&str>, namespace: Option<&str>) -> Request<T> {
    let mut request = Request::new(message);
    request
        .extensions_mut()
        .insert(AuthLayerApplied::new(false));
    if let Some(tenant) = tenant {
        request
            .metadata_mut()
            .insert("x-tenant-id", tenant.parse().unwrap());
    }
    if let Some(namespace) = namespace {
        request
            .metadata_mut()
            .insert("x-namespace", namespace.parse().unwrap());
    }
    request
}

/// A caller identity, applied to each request it sends.
struct Caller<'a>(&'a str, &'a str);

impl Caller<'_> {
    fn req<T>(&self, message: T) -> Request<T> {
        as_caller(message, Some(self.0), Some(self.1))
    }
}

async fn server() -> (BlobServiceImpl, tempfile::TempDir) {
    let (service, dir) = create_test_service().await;
    (BlobServiceImpl::new(service), dir)
}

async fn upload(
    server: &BlobServiceImpl,
    tenant: &str,
    namespace: &str,
    name: &str,
    data: &[u8],
) -> BlobMetadata {
    let request = UploadBlobRequest {
        name: name.to_string(),
        data: data.to_vec(),
        ..Default::default()
    };
    server
        .upload_blob(as_caller(request, Some(tenant), Some(namespace)))
        .await
        .unwrap()
        .into_inner()
        .metadata
        .unwrap()
}

fn metadata_request(blob_id: &str) -> GetBlobMetadataRequest {
    GetBlobMetadataRequest {
        blob_id: blob_id.to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn missing_or_empty_tenant_is_unauthenticated_on_every_rpc() {
    let (server, _dir) = server().await;
    for tenant in [None, Some("")] {
        let upload = server
            .upload_blob(as_caller(
                UploadBlobRequest {
                    name: "a".into(),
                    data: vec![1],
                    ..Default::default()
                },
                tenant,
                None,
            ))
            .await;
        let get = server
            .get_blob_metadata(as_caller(metadata_request("x"), tenant, None))
            .await;
        let list = server
            .list_blobs(as_caller(ListBlobsRequest::default(), tenant, None))
            .await;
        let delete = server
            .delete_blob(as_caller(
                DeleteBlobRequest {
                    blob_id: "x".into(),
                    ..Default::default()
                },
                tenant,
                None,
            ))
            .await;
        for code in [
            upload.unwrap_err().code(),
            get.unwrap_err().code(),
            list.unwrap_err().code(),
            delete.unwrap_err().code(),
        ] {
            assert_eq!(code, Code::Unauthenticated);
        }
    }
}

#[tokio::test]
async fn blobs_are_invisible_to_other_tenants_and_namespaces() {
    let (server, _dir) = server().await;
    let blob = upload(&server, "alice", "ns", "file.txt", b"secret").await;

    let own = server
        .get_blob_metadata(as_caller(
            metadata_request(&blob.blob_id),
            Some("alice"),
            Some("ns"),
        ))
        .await;
    assert!(own.is_ok());

    for (tenant, namespace) in [("mallory", "ns"), ("alice", "other"), ("alice", "")] {
        let caller = Caller(tenant, namespace);
        let get = server
            .get_blob_metadata(caller.req(metadata_request(&blob.blob_id)))
            .await;
        assert_eq!(
            get.unwrap_err().code(),
            Code::NotFound,
            "{tenant}/{namespace}"
        );
        let delete = server
            .delete_blob(caller.req(DeleteBlobRequest {
                blob_id: blob.blob_id.clone(),
                ..Default::default()
            }))
            .await;
        assert_eq!(delete.unwrap_err().code(), Code::NotFound);
        let download = server
            .download_blob(caller.req(DownloadBlobRequest {
                blob_id: blob.blob_id.clone(),
                ..Default::default()
            }))
            .await;
        assert_eq!(download.err().unwrap().code(), Code::NotFound);
        let list = server
            .list_blobs(caller.req(ListBlobsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(
            list.blobs.is_empty(),
            "{tenant}/{namespace} listed foreign blobs"
        );
    }
    // None of the foreign deletes removed the blob.
    assert!(server
        .get_blob_metadata(as_caller(
            metadata_request(&blob.blob_id),
            Some("alice"),
            Some("ns")
        ))
        .await
        .is_ok());
}

#[tokio::test]
async fn delete_in_the_empty_namespace_removes_the_blob() {
    let (server, _dir) = server().await;
    let blob = upload(&server, "alice", "", "file.txt", b"data").await;

    server
        .delete_blob(as_caller(
            DeleteBlobRequest {
                blob_id: blob.blob_id.clone(),
                ..Default::default()
            },
            Some("alice"),
            None,
        ))
        .await
        .unwrap();

    let list = server
        .list_blobs(as_caller(ListBlobsRequest::default(), Some("alice"), None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(list.page.unwrap().total_size, 0);
}

#[tokio::test]
async fn download_streams_metadata_then_the_content_in_bounded_chunks() {
    let (server, _dir) = server().await;
    let data = vec![9u8; 200_000];
    let blob = upload(&server, "alice", "ns", "big.bin", &data).await;

    let mut stream = server
        .download_blob(as_caller(
            DownloadBlobRequest {
                blob_id: blob.blob_id.clone(),
                ..Default::default()
            },
            Some("alice"),
            Some("ns"),
        ))
        .await
        .unwrap()
        .into_inner();

    let head = stream.next().await.unwrap().unwrap();
    assert_eq!(head.metadata.unwrap().blob_id, blob.blob_id);
    let mut received = Vec::new();
    while let Some(message) = stream.next().await {
        let message = message.unwrap();
        assert!(message.data.len() <= 64 * 1024);
        received.extend(message.data);
    }
    assert_eq!(received, data);
}

#[tokio::test]
async fn list_pages_use_offset_and_limit_directly() {
    let (server, _dir) = server().await;
    for i in 0..5 {
        upload(
            &server,
            "alice",
            "ns",
            &format!("f{i}"),
            format!("c{i}").as_bytes(),
        )
        .await;
    }
    let list = |limit, offset| {
        let request = ListBlobsRequest {
            page: Some(PageRequest {
                limit,
                offset,
                ..Default::default()
            }),
            ..Default::default()
        };
        server.list_blobs(as_caller(request, Some("alice"), Some("ns")))
    };

    let all = list(10, 0).await.unwrap().into_inner().blobs;
    let window = list(2, 1).await.unwrap().into_inner();
    assert_eq!(
        window.blobs.iter().map(|b| &b.blob_id).collect::<Vec<_>>(),
        [&all[1].blob_id, &all[2].blob_id]
    );
    let page = window.page.unwrap();
    assert_eq!(
        (page.total_size, page.offset, page.limit, page.has_next),
        (5, 1, 2, true)
    );
    assert!(
        !list(2, 4)
            .await
            .unwrap()
            .into_inner()
            .page
            .unwrap()
            .has_next
    );
    assert_eq!(list(2, -1).await.unwrap_err().code(), Code::InvalidArgument);
    assert_eq!(list(-1, 0).await.unwrap_err().code(), Code::InvalidArgument);
}

#[tokio::test]
async fn errors_map_to_their_grpc_codes() {
    let (server, _dir) = server().await;
    let blob = upload(&server, "alice", "ns", "file.txt", b"data").await;
    let alice = Caller("alice", "ns");

    let missing = server
        .delete_blob(alice.req(DeleteBlobRequest {
            blob_id: "nope".into(),
            ..Default::default()
        }))
        .await;
    assert_eq!(missing.unwrap_err().code(), Code::NotFound);

    let empty_name = server
        .upload_blob(alice.req(UploadBlobRequest {
            data: vec![1],
            ..Default::default()
        }))
        .await;
    assert_eq!(empty_name.unwrap_err().code(), Code::InvalidArgument);

    let presign = |blob_id: &str| {
        alice.req(GeneratePresignedUrlRequest {
            blob_id: blob_id.to_string(),
            operation: "GET".into(),
            ..Default::default()
        })
    };
    let unsupported = server.generate_presigned_url(presign(&blob.blob_id)).await;
    assert_eq!(unsupported.unwrap_err().code(), Code::FailedPrecondition);
    let absent = server.generate_presigned_url(presign("nope")).await;
    assert_eq!(absent.unwrap_err().code(), Code::NotFound);
}

/// Repository whose every operation fails, like a database outage.
struct DownRepository;

#[async_trait]
impl BlobRepository for DownRepository {
    async fn get(&self, _: &RequestContext, _: &str) -> BlobResult<Option<BlobMetadata>> {
        Err(BlobError::RepositoryError("database down".into()))
    }
    async fn save(&self, _: &RequestContext, _: &BlobMetadata) -> BlobResult<Vec<BlobMetadata>> {
        Err(BlobError::RepositoryError("database down".into()))
    }
    async fn delete(&self, _: &RequestContext, _: &str) -> BlobResult<()> {
        Err(BlobError::RepositoryError("database down".into()))
    }
    async fn list(
        &self,
        _: &RequestContext,
        _: &ListFilters,
        _: i64,
        _: i64,
    ) -> BlobResult<(Vec<BlobMetadata>, i64)> {
        Err(BlobError::RepositoryError("database down".into()))
    }
    async fn list_expired(
        &self,
        _: chrono::DateTime<chrono::Utc>,
        _: i64,
    ) -> BlobResult<Vec<BlobMetadata>> {
        Err(BlobError::RepositoryError("database down".into()))
    }
}

#[tokio::test]
async fn a_database_outage_is_internal_not_not_found() {
    let service = Arc::new(BlobService::with_object_store(
        plexspaces_proto::storage::v1::BlobConfig {
            backend: "local".into(),
            ..Default::default()
        },
        Arc::new(object_store::memory::InMemory::new()),
        Arc::new(DownRepository),
    ));
    let server = BlobServiceImpl::new(service);
    let alice = Caller("alice", "ns");

    let get = server
        .get_blob_metadata(alice.req(metadata_request("x")))
        .await;
    let status = get.unwrap_err();
    assert_eq!(status.code(), Code::Internal);
    assert!(
        !status.message().contains("database down"),
        "backend detail leaked: {}",
        status.message()
    );
    let delete = server
        .delete_blob(alice.req(DeleteBlobRequest {
            blob_id: "x".into(),
            ..Default::default()
        }))
        .await;
    assert_eq!(delete.unwrap_err().code(), Code::Internal);
    let download = server
        .download_blob(alice.req(DownloadBlobRequest {
            blob_id: "x".into(),
            ..Default::default()
        }))
        .await;
    assert_eq!(download.err().unwrap().code(), Code::Internal);
}

#[tokio::test]
async fn out_of_range_or_negative_durations_are_invalid_argument() {
    let (server, _dir) = server().await;
    let alice = Caller("alice", "ns");
    let blob = upload(&server, "alice", "ns", "a", b"x").await;

    let durations = [
        prost_types::Duration {
            seconds: i64::MAX,
            nanos: 0,
        },
        prost_types::Duration {
            seconds: i64::MIN,
            nanos: 0,
        },
        prost_types::Duration {
            seconds: -1,
            nanos: 0,
        },
        prost_types::Duration {
            seconds: 1,
            nanos: -1,
        },
        // Representable by chrono but beyond year 9999.
        prost_types::Duration {
            seconds: 300_000_000_000,
            nanos: 0,
        },
    ];
    for duration in durations {
        let upload = server
            .upload_blob(alice.req(UploadBlobRequest {
                name: "b".into(),
                data: vec![1],
                expires_after: Some(duration.clone()),
                ..Default::default()
            }))
            .await;
        assert_eq!(
            upload.unwrap_err().code(),
            Code::InvalidArgument,
            "{duration:?}"
        );

        let presign = server
            .generate_presigned_url(alice.req(GeneratePresignedUrlRequest {
                blob_id: blob.blob_id.clone(),
                operation: "GET".into(),
                expires_after: Some(duration.clone()),
                ..Default::default()
            }))
            .await;
        assert_eq!(
            presign.unwrap_err().code(),
            Code::InvalidArgument,
            "{duration:?}"
        );
    }
}

/// How a request reaches the server: through an authenticating layer with a grant, or around it.
#[derive(Clone, Copy)]
enum Arrival<'a> {
    /// The layer authenticated tenant `alice` with this `x-allowed-namespaces` value and, when
    /// non-empty, this `x-namespace`.
    Layered { grant: &'a str, namespace: &'a str },
    /// The layer never ran: no marker, whatever the metadata says.
    Skipped,
}

fn arriving<T>(message: T, arrival: Arrival) -> Request<T> {
    let mut request = Request::new(message);
    let metadata = request.metadata_mut();
    metadata.insert("x-tenant-id", "alice".parse().unwrap());
    metadata.insert("x-allowed-namespaces", "*".parse().unwrap());
    if let Arrival::Layered { grant, namespace } = arrival {
        metadata.insert("x-allowed-namespaces", grant.parse().unwrap());
        if !namespace.is_empty() {
            metadata.insert("x-namespace", namespace.parse().unwrap());
        }
        request.extensions_mut().insert(AuthLayerApplied::new(true));
    }
    request
}

/// The status code of each of the six RPCs for a request that arrives as `arrival`.
async fn codes_of_every_rpc(arrival: Arrival<'_>) -> Vec<Code> {
    let (server, _dir) = server().await;
    let blob_id = "01HZZZZZZZZZZZZZZZZZZZZZZZ".to_string();
    let upload = UploadBlobRequest {
        name: "a".into(),
        data: vec![1],
        ..Default::default()
    };
    let download = DownloadBlobRequest {
        blob_id: blob_id.clone(),
        ..Default::default()
    };
    let delete = DeleteBlobRequest {
        blob_id: blob_id.clone(),
        ..Default::default()
    };
    let presign = GeneratePresignedUrlRequest {
        blob_id: blob_id.clone(),
        operation: "GET".into(),
        ..Default::default()
    };
    let code = |status: Result<(), tonic::Status>| status.err().map_or(Code::Ok, |s| s.code());
    vec![
        code(
            server
                .upload_blob(arriving(upload, arrival))
                .await
                .map(drop),
        ),
        code(
            server
                .download_blob(arriving(download, arrival))
                .await
                .map(drop),
        ),
        code(
            server
                .delete_blob(arriving(delete, arrival))
                .await
                .map(drop),
        ),
        code(
            server
                .get_blob_metadata(arriving(metadata_request(&blob_id), arrival))
                .await
                .map(drop),
        ),
        code(
            server
                .list_blobs(arriving(ListBlobsRequest::default(), arrival))
                .await
                .map(drop),
        ),
        code(
            server
                .generate_presigned_url(arriving(presign, arrival))
                .await
                .map(drop),
        ),
    ]
}

#[tokio::test]
async fn every_rpc_refuses_a_namespace_outside_the_grant() {
    let outside = Arrival::Layered {
        grant: "ns",
        namespace: "other",
    };
    assert_eq!(
        codes_of_every_rpc(outside).await,
        vec![Code::PermissionDenied; 6]
    );
    // The empty namespace is a scope of its own that a restricted grant does not cover.
    let empty = Arrival::Layered {
        grant: "ns",
        namespace: "",
    };
    assert_eq!(
        codes_of_every_rpc(empty).await,
        vec![Code::PermissionDenied; 6]
    );
}

#[tokio::test]
async fn every_rpc_authorizes_a_namespace_inside_the_grant_or_a_wildcard() {
    for arrival in [
        Arrival::Layered {
            grant: "ns",
            namespace: "ns",
        },
        Arrival::Layered {
            grant: "*",
            namespace: "any",
        },
        Arrival::Layered {
            grant: "*",
            namespace: "",
        },
    ] {
        // Past the authorization the fixed blob id does not exist (or the call succeeds), but it
        // is never a denial.
        let codes = codes_of_every_rpc(arrival).await;
        assert!(
            codes
                .iter()
                .all(|c| !matches!(c, Code::PermissionDenied | Code::Unauthenticated)),
            "{codes:?}"
        );
    }
}

#[tokio::test]
async fn every_rpc_refuses_a_request_that_skipped_the_auth_layer() {
    assert_eq!(
        codes_of_every_rpc(Arrival::Skipped).await,
        vec![Code::Unauthenticated; 6]
    );
}
