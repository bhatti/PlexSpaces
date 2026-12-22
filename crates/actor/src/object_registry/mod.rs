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

//! Object registry: the cluster-wide directory of named things (actors, tuplespaces, services,
//! nodes, workflows, applications). Each entry says where an object lives (its node's gRPC
//! address) so any node can find it. An optional human-readable alias can point at an object.
//!
//! The registry is the shared source of truth for "where is X". `ActorRegistry` and the node
//! register into it and look up remote actors through it.
//!
//! Invariants:
//! - Every call is scoped to the tenant and namespace of the caller's `RequestContext`.
//! - Entries are only as live as their last heartbeat; see `health` for expiry and for what
//!   happens to a node's objects when the node is declared dead.
//!
//! ```text
//! ObjectRegistry trait (service locator)  <-  ObjectRegistryImpl
//!                                                  |
//!                                      ObjectRegistryRepository (trait)
//!                                      |-- SQLite / PostgreSQL   (feature `sql-backend`, default)
//!                                      `-- DynamoDB              (feature `ddb-backend`)
//! ```
//! The [`ObjectRegistry`](crate::ObjectRegistry) trait and its `DiscoverOptions` and
//! `RegisterResult` types are defined in `plexspaces-service-traits` and re-exported at the
//! crate root; this module provides the implementation. Data models come from
//! `object_registry.proto`.
//!
//! Layout:
//! - `registry`: registration, lookup, discovery, removal ([`ObjectRegistryImpl`])
//! - `health`: heartbeats, failure counting, health transitions, node-death cascade
//! - `alias`: cached alias lookup and unique-alias registration
//! - `service`: the `Service` and `ObjectRegistry` trait implementations
//! - `config`: backend selection from shared-database / storage-provider config
//! - `repository`: the storage trait and its backends
//! - `metrics`: `plexspaces_object_registry_operations_total`
//!
//! Only the system scope (an admin context with no tenant) reads across tenants.
//!
//! Example:
//! ```rust,no_run
//! use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
//! use plexspaces_common::{RequestContext, RequestContextExt};
//! use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
//! use std::sync::Arc;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let clock = Arc::new(plexspaces_common::SystemClock);
//! let repo = Arc::new(SqliteObjectRegistryRepository::new(":memory:", clock).await?);
//! let registry = ObjectRegistryImpl::new(repo);
//! let ctx = RequestContext::new_without_auth("default".to_string(), "production".to_string());
//! let registration = ObjectRegistration {
//!     object_id: "counter@node1".to_string(),
//!     object_type: ObjectType::ObjectTypeActor as i32,
//!     grpc_address: "http://node1:8000".to_string(),
//!     ..Default::default()
//! };
//! registry.register(&ctx, registration).await?;
//! # Ok(())
//! # }
//! ```

mod alias;
pub mod config;
mod error;
mod health;
mod metrics;
mod registry;
pub mod repository;
mod service;

#[cfg(test)]
mod tests;

pub use config::{create_repository_from_shared_db, create_repository_from_storage_config};
pub use error::ObjectRegistryError;
pub use registry::ObjectRegistryImpl;
#[cfg(feature = "ddb-backend")]
pub use repository::DynamoDBObjectRegistryRepository;
pub use repository::{DiscoverFilter, ObjectRegistryRepository, RepositoryError, RepositoryResult};
#[cfg(feature = "sql-backend")]
pub use repository::{PostgresObjectRegistryRepository, SqliteObjectRegistryRepository};
