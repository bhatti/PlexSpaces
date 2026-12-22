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

//! Factories that build facets (optional actor features) from a JSON config.
//!
//! Each factory gets the one node service its facet needs, so a facet never searches for
//! services itself. Factories whose service registers after the factories do (blob storage,
//! secrets, streaming, stateless worker, transaction) hold the `ServiceLocator` and look the
//! service up when a facet is created. Every factory reads `"priority"` from the config, else
//! uses the facet's default.
//!
//! Journaling facets (virtual actor, durability, timer, reminder) live in `plexspaces-journaling`
//! to avoid a dependency cycle.
//!
//! - `config`: priority and metadata helpers shared by all factories.
//! - `lock`, `registry`, `process_group`, `http_client`, `blob_storage`, `secrets`, `streaming`,
//!   `stateless_worker`, `transaction`: facets over one node service. `http_client` also holds
//!   the forwarding client that follows service-link changes.
//! - `simple`: facets with no injected service, plus the event emitter.

mod blob_storage;
mod config;
mod http_client;
mod lock;
mod process_group;
mod registry;
mod secrets;
mod simple;
mod stateless_worker;
mod streaming;
mod transaction;

#[cfg(test)]
mod tests;

pub use blob_storage::BlobStorageFacetFactory;
pub use http_client::{HttpClientFacetFactory, LocatorOutboundHttpClient};
pub use lock::LockFacetFactory;
pub use process_group::ProcessGroupFacetFactory;
pub use registry::RegistryFacetFactory;
pub use secrets::SecretsFacetFactory;
pub use simple::{
    EventEmitterFacetFactory, KeyValueFacetFactory, LoggingFacetFactory, MetricsFacetFactory,
};
pub use stateless_worker::StatelessWorkerFacetFactory;
pub use streaming::StreamingFacetFactory;
pub use transaction::TransactionFacetFactory;
