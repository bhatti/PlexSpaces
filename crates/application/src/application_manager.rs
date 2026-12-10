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

//! Application Manager for Node
//!
//! ## Purpose
//! Manages application lifecycle within a node: registration, starting, stopping, health checks.
//! Follows Erlang/OTP application controller pattern.
//!
//! ## Architecture
//! ```text
//! Node
//!   └─ ApplicationManager
//!        ├─ Applications (HashMap<(tenant, name), ApplicationInstance>)
//!        ├─ Start applications in dependency order (ApplicationSpec.dependencies)
//!        ├─ Stop applications in reverse dependency order
//!        └─ Health checks
//! ```
//!
//! ## Tenant isolation
//! Application names are unique per tenant, not per node. Every operation that names an
//! application takes the caller's `RequestContext` and looks the name up under that context's
//! tenant only; an application of another tenant is `NotFound`, whatever the operation. Metric
//! series are labelled by the same `(tenant, application)` scope.
//!
//! ## Layout
//! - `state`: the table, its `(tenant, name)` key, node context and lookups
//! - `registration`: `register` / `unregister` and their object-registry entries
//! - `lifecycle`: `start` / `stop` / `stop_all` / `health_check`: the transition of one application
//! - `dependencies`: dependency lookup, stop order and cascade, batch ownership
//! - `start_batch`: batch start by dependency group, rollback per group
//! - `start_report`: the per-application result of a batch start
//! - `dependency_graph`: the pure ordering, cycle detection and grouping
//! - `metrics`: stored metrics, tracked counts and the bounded gauges
//! - `spec`: helpers reading an application's declared spec
//! - `introspection`: info / metrics views and the `ApplicationManager` trait impl

mod dependencies;
mod dependency_graph;
mod introspection;
mod lifecycle;
mod metrics;
mod registration;
mod spec;
mod start_batch;
mod start_report;
mod state;

#[cfg(test)]
mod tests;

pub use lifecycle::{ApplicationStopReport, DEFAULT_START_TIMEOUT, MAX_START_TIMEOUT};
pub use start_report::{AppStart, GroupReport, NotAttempted, StartOutcome, StartReport};
pub use state::ApplicationManagerImpl;
