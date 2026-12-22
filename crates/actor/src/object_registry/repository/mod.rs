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

//! Storage layer of the object registry. Indexed columns serve queries and the full registration
//! is kept as a protobuf blob. `ObjectRegistryImpl` talks to the
//! `ObjectRegistryRepository` trait only; each backend must give the same results (the shared
//! conformance tests check this).
//!
//! ```text
//! ObjectRegistryImpl  ->  ObjectRegistryRepository (trait)
//!                              |-- SQLite / PostgreSQL   (feature `sql-backend`)
//!                              `-- DynamoDB              (feature `ddb-backend`)
//! ```
//! Every operation is scoped by the tenant and namespace of the caller's `RequestContext`.

#[cfg(test)]
mod conformance;
#[cfg(feature = "ddb-backend")]
pub mod ddb;
#[cfg(any(feature = "sql-backend", feature = "ddb-backend"))]
mod scope;
#[cfg(feature = "sql-backend")]
pub mod sql;
mod store;
mod types;

#[cfg(feature = "ddb-backend")]
pub use ddb::DynamoDBObjectRegistryRepository;
#[cfg(feature = "sql-backend")]
pub use sql::{PostgresObjectRegistryRepository, SqliteObjectRegistryRepository};
pub use store::ObjectRegistryRepository;
#[cfg(any(feature = "sql-backend", feature = "ddb-backend"))]
pub(crate) use types::grpc_address_key;
#[cfg(any(feature = "sql-backend", feature = "ddb-backend"))]
use types::{fill_keyset_page, keyset_cursor, KeysetBatch};
pub use types::{
    max_heartbeat_failures, DiscoverFilter, HeartbeatFailure, RepositoryError, RepositoryResult,
};
