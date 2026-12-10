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

//! PlexSpaces Blob Storage Service
//!
//! ## Purpose
//! Provides S3-compatible blob storage with metadata management for PlexSpaces.
//! Supports multiple backends: embedded S3-compatible store (default, auto-started), AWS S3, GCP Cloud Storage, Azure Blob Storage.
//!
//! ## Architecture
//! - **Blob Storage**: Actual binary data stored in an S3-compatible backend
//! - **Metadata Storage**: `BlobMetadata` stored in SQL (SQLite/PostgreSQL) or DynamoDB for querying
//! - **Multi-tenancy**: Every operation is scoped to exactly one `(tenant_id, namespace)`; an empty
//!   namespace is an ordinary scope of its own, never a wildcard
//! - **Path Structure**: `{prefix}/{tenant}/{namespace}/{blob_id}` with tenant, namespace and
//!   blob id encoded as storage-key segments (see [`helpers::get_storage_path`])
//! - **Presigned URLs**: only the `s3` and `embedded` backends, with the `s3-backend` feature

#[cfg(feature = "s3-backend")]
mod bucket;
pub mod config_ext;
pub mod embedded_object_store;
pub mod error;
pub mod helpers;
#[cfg(feature = "s3-backend")]
mod presigned;
pub mod repository;
#[cfg(feature = "s3-backend")]
mod s3_client;
pub mod service;

#[cfg(feature = "server")]
pub mod server;

// Re-export proto types (after buf generate)
pub use plexspaces_proto::storage::v1::{BlobConfig, BlobMetadata};

pub use config_ext::BlobConfigExt;
pub use error::{BlobError, BlobResult};
pub use helpers::get_storage_path;
pub use plexspaces_keyvalue::blob::blob_config_from_env;
pub use repository::BlobRepository;
#[cfg(feature = "ddb-backend")]
pub use repository::DynamoDBBlobRepository;
pub use repository::ListFilters;
pub use plexspaces_common::blob::{
    BlobServiceError, BlobServiceTrait, UploadBlobParams,
};
pub use service::BlobService;

#[cfg(feature = "server")]
pub use server::grpc::BlobServiceImpl;
#[cfg(feature = "server")]
pub use server::http_axum::{create_blob_router, BLOB_HTTP_ROUTES};
