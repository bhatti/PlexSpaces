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

//! Application Service gRPC implementation
//!
//! ## Purpose
//! gRPC service for deploying, undeploying, and managing applications on a node.
//! Enables AWS Lambda-like deployment model where applications (not individual actors)
//! are the unit of deployment.
//!
//! ## Design Philosophy
//! - Application as unit: Deploy entire applications (supervisors + actors + config)
//! - Multi-tenant: Multiple applications per node
//! - Graceful shutdown: Undeploy performs graceful shutdown
//! - WASM support: Applications can be deployed as WASM modules
//! - Release config support: Can pass release-level configuration
//!
//! ## Architecture
//! Uses ServiceLocator for dependency injection instead of direct Node references.
//! This enables clean separation and avoids circular dependencies.
//!
//! ## Layout
//! `service` holds the [`ApplicationServiceImpl`] state, the gRPC trait routing and the thin
//! [`ApplicationDeployServiceImpl`] that serves the deploy method; the other
//! files are one concern each, adding an `impl ApplicationServiceImpl` block:
//! - `default_spec`: [`create_default_application_spec`].
//! - `context`: tenant resolution of a deployment (API call versus file-copy or startup deploy).
//! - `metrics`: deploy/undeploy counters under bounded `tenant_id`/`namespace` labels.
//! - `deploy`: the WASM-module and native-spec deployment paths.
//! - `undeploy`: graceful stop, unregistration and tenant-scoped cleanup.
//! - `status`: listing applications and the status of one.

mod context;
mod default_spec;
mod deploy;
mod metrics;
#[cfg(test)]
mod namespace_tests;
mod service;
mod status;
mod undeploy;

pub use default_spec::create_default_application_spec;
pub use service::{ApplicationDeployServiceImpl, ApplicationServiceImpl};
