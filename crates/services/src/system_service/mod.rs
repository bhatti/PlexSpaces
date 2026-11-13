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

//! # System Service Implementation
//!
//! ## Purpose
//! Implements the SystemService gRPC service for system administration,
//! health checks, and observability.
//!
//! ## Architecture Context
//! This service provides:
//! - System information
//! - Health checks (detailed and probe endpoints)
//! - Configuration management
//! - Metrics and logs
//!
//! ## Design Notes
//! - All RPCs are gRPC-based with HTTP access via gRPC-Gateway
//! - Health probe endpoints return HTTP status codes for Kubernetes
//! - Integrates with PlexSpacesHealthReporter for dependency checks
//!
//! ## Layout
//! - `service`: [`SystemServiceImpl`] and the RPC handlers.
//! - `system_info`, `shutdown_status`: the builders behind `GetSystemInfo` and
//!   `GetShutdownStatus`, kept out of the handlers.
//! - `GetMetrics` reads the node-wide [`crate::host_metrics::HostMetricsSampler`] that the node
//!   injects, the same instance the dashboard uses.

mod service;
mod shutdown_status;
mod system_info;

#[cfg(test)]
pub(crate) mod tests;

pub use service::SystemServiceImpl;
