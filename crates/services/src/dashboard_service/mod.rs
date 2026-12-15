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

//! Dashboard Service Implementation
//!
//! ## Purpose
//! Provides aggregated metrics and metadata for dashboard visualization.
//! Aggregates data from all nodes in the cluster with filtering and pagination support.
//!
//! ## Architecture Context
//! - Aggregates metrics from local node and remote nodes (via ServiceLocator)
//! - Supports tenant filtering (admin vs non-admin)
//! - Provides pagination for large datasets
//! - Production-ready error handling and validation
//!
//! ## Layout
//! One file per concern, each adding an `impl DashboardServiceImpl` block:
//! - `service`: the type, its constructors (which take the shared workflow storage) and
//!   [`HealthReporterAccess`].
//! - `grpc`: the `DashboardService` routing table, delegating to the views below.
//! - `scope`: tenant scoping and the request context of dashboard reads.
//! - `paging`, `counts`: pagination and the tenant / actor-by-type counts.
//! - `remote`: forwarding to peers (identity metadata, pooled channels, locality).
//! - `summary`, `nodes`, `node_dashboard`, `applications`, `actors`, `workflows`, `metrics`:
//!   the core views.
//! - `objects`, `key_value_tuples`, `blobs`: registry and data-store views, local or forwarded.

mod actors;
mod applications;
mod blobs;
mod counts;
mod grpc;
mod key_value_tuples;
mod metrics;
mod node_dashboard;
mod nodes;
mod objects;
mod paging;
mod peer_health;
mod remote;
mod scope;
mod service;
mod summary;
mod workflows;

#[cfg(test)]
mod tests;

pub use scope::{blob_scope, point_ctx};
pub use service::{DashboardServiceImpl, HealthReporterAccess};
pub use workflows::open_workflow_storage;
