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

//! Facet factories for non-journaling facets
//!
//! ## Purpose
//! Provides factories for creating facet instances from configuration.
//! Each factory receives the one service its facet needs when the node registers it, so
//! facets use the services configured in RuntimeConfig without a service-locator lookup.
//!
//! ## Design Principles
//! - **Narrow dependencies**: one injected service per factory
//! - **Runtime Configuration**: Extract priority and config from proto/config
//! - **Consistent Pattern**: All factories follow the same structure
//!
//! ## Note
//! Journaling-related factories (VirtualActorFacetFactory, DurabilityFacetFactory,
//! TimerFacetFactory, ReminderFacetFactory) are in
//! the `plexspaces-journaling` crate to avoid circular dependencies.
//!
//! ## Module map
//! - `config`: priority and metadata helpers shared by all factories.
//! - `lock`, `registry`, `process_group`, `http_client`, `blob_storage`, `secrets`, `streaming`, `transaction`: factories that
//!   receive one node service (`blob_storage` and `secrets` look it up per facet: it registers later)
//!   (`http_client` also holds the forwarding client that follows service-link changes).
//! - `simple`: factories for facets without injected services.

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
pub use stateless_worker::StatelessWorkerFacetFactory;
pub use streaming::StreamingFacetFactory;
pub use transaction::TransactionFacetFactory;
pub use simple::{
    EventEmitterFacetFactory, KeyValueFacetFactory, LoggingFacetFactory, MetricsFacetFactory,
};
