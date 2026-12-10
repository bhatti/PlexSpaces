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

//! # PlexSpaces KeyValue Store
//!
//! ## Purpose
//! Tenant-scoped key-value storage behind one trait, [`KeyValueStore`] (defined in
//! `plexspaces_common` so actors, facets and the WASM host can use it without depending on a
//! backend), plus the [`locks`] module for lease-based distributed locks.
//!
//! ## Architecture Context
//! Used for the process-group registry, actor and WASM state, service discovery data and
//! configuration. Not a TupleSpace: reads are non-destructive and keys are addressed exactly.
//!
//! ## Multi-Tenancy
//! Every operation takes a [`plexspaces_common::RequestContext`]; keys are scoped to its
//! `(tenant_id, namespace)` in every backend, and nothing is visible across either boundary. A
//! context with an empty `tenant_id` is refused by every operation of every backend with the typed
//! `KeyValueStoreError::TenantRequired` (proto code `KEY_VALUE_STORE_ERROR_TENANT_REQUIRED`;
//! `LockError::TenantRequired` for the lock managers), not a generic storage error.
//!
//! ## Backends
//! All implement the same trait and pass the same conformance suite (`conformance.rs`):
//!
//! | Backend | Type | Feature |
//! |---------|------|---------|
//! | SQLite / PostgreSQL | [`sql::SqlKVStore`] | `sql-backend` |
//! | Redis | [`redis::RedisKVStore`] | `redis-backend` |
//! | DynamoDB | [`ddb::DynamoDBKVStore`] | `ddb-backend` |
//! | S3 / GCS / Azure / local files | [`blob::BlobKVStore`] | `blob-backend` |
//!
//! Choose one at runtime with [`create_keyvalue_store_from_runtime`] (`RuntimeConfig.db` and
//! `.keyvalue_provider`), or build a backend directly.
//!
//! ## Semantics
//! - `list_keys` matches a literal, case-sensitive prefix.
//! - TTLs have whole-second granularity (rounded up); a zero TTL is already expired and `put`
//!   clears any TTL.
//! - `increment` stores an 8-byte big-endian `i64` and is atomic; `cas` is atomic, with
//!   `expected = None` meaning "must not exist".
//!
//! ## Example
//! ```rust,no_run
//! use plexspaces_common::{KeyValueStore, RequestContext, RequestContextExt};
//! use plexspaces_keyvalue::sql::SqlKVStore;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let kv = SqlKVStore::new_sqlite("sqlite::memory:").await?;
//! let ctx = RequestContext::new_without_auth("tenant".into(), "default".into());
//!
//! kv.put(&ctx, "key", b"value".to_vec()).await?;
//! assert_eq!(kv.get(&ctx, "key").await?, Some(b"value".to_vec()));
//!
//! // Atomic claim and counter
//! assert!(kv.cas(&ctx, "lock:resource", None, b"node1".to_vec()).await?);
//! assert_eq!(kv.increment(&ctx, "metrics:requests", 1).await?, 1);
//! # Ok(())
//! # }
//! ```
//!
//! ## Testing
//! ```bash
//! cargo test -p plexspaces-keyvalue --features all-backends --lib
//! ```
//! PostgreSQL, Redis, DynamoDB and S3-compatible tests are `#[ignore]`d and read their endpoint
//! from `PLEXSPACES_TEST_POSTGRES_URL`, `PLEXSPACES_TEST_REDIS_URL`,
//! `PLEXSPACES_TEST_DYNAMODB_ENDPOINT` and the blob variables documented in `blob.rs`.

#![warn(missing_docs)]
#![warn(clippy::all)]

pub mod config;
pub mod error;
pub mod locks;

#[cfg(feature = "sql-backend")]
pub mod sql;

#[cfg(feature = "redis-backend")]
pub mod redis;

#[cfg(feature = "blob-backend")]
pub mod blob;

#[cfg(feature = "ddb-backend")]
mod ddb_client;

#[cfg(feature = "ddb-backend")]
pub mod ddb;

#[cfg(all(
    test,
    any(
        feature = "sql-backend",
        feature = "redis-backend",
        feature = "ddb-backend",
        feature = "blob-backend"
    )
))]
mod conformance;

pub use config::{
    create_keyvalue_store, create_keyvalue_store_from_runtime,
    create_keyvalue_store_from_storage_config, BackendType,
};
pub use plexspaces_common::{KeyValueStore, KeyValueStoreError, KeyValueStoreResult};
