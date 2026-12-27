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

//! The PlexSpaces node: one process that hosts actors, the gRPC and HTTP servers, auth, health and
//! the optional services (see `docs/architecture.md`).
//!
//! Start here: [`NodeBuilder`] builds a node, [`Node`] runs it, [`ConfigBootstrap`] loads the
//! release config. Remote calls go through [`grpc_client`] or the WebSocket clients in
//! [`ws_transport_client`], so actors do not care whether a peer is local or remote.

#![warn(missing_docs)]
#![warn(clippy::all)]

// Node lifecycle and the gRPC service wiring

mod node;
pub use node::*;

mod actor_liveness;

pub mod cluster;
pub use cluster::{ClusterConfig, ClusterManager};

pub mod grpc_client;

pub mod blob_http_router;
pub mod blob_startup;

// JWT validation for the HTTP gateway: tenant comes from the claims when auth is on
pub mod http_jwt;

// Auth layer in front of every gRPC service
mod failed_auth_limiter;
pub mod grpc_auth;
pub mod embedder;
mod grpc_request_limit;
mod grpc_stream_expiry;
mod http_serve;

// Guard test: every gRPC method authorizes its namespace
#[cfg(test)]
mod namespace_gate;

// Guard test: identity header names are spelled once, as constants
#[cfg(test)]
mod header_literals;

// Guard tests: the route tables of the crates against their routers and the gateway
#[cfg(test)]
mod route_tables;

// HTTP gateway: actor ask/tell over HTTP
pub mod http_gateway;

pub mod http_routes;

// Wrapper so NodeServiceServer and NodeConnectivity share the same Arc<NodeServiceImpl>
mod node_service_handler;

/// Health module - consolidated health checking and service functionality
pub mod health;
pub use health::circuit_breaker as health_checker_circuit_breaker;

// OpenTelemetry tracing setup
pub mod tracing_setup;

// Standard gRPC health service
pub mod standard_health_service;

pub mod dependency_registration;

// Health checkers for external dependencies (embedded object store, DynamoDB, SQS)
pub mod external_dependency_checkers;

pub mod node_builder;
pub mod service_wrappers;
pub use node_builder::NodeBuilder;
pub use plexspaces_db::{
    connection_string_in_schema, run_migrations, run_migrations_in_schema, MigrationError,
};

/// Config module - consolidated configuration loading and bootstrapping
pub mod config;
pub use config::bootstrap::{ConfigBootstrap, ConfigError};
pub use config::loader::ConfigLoader;
// Short aliases for the config modules
pub use config::bootstrap as config_bootstrap;
pub use config::loader as config_loader;

// Auto-deploys WASM apps found in the apps directory (Tomcat-style webapps)
pub mod wasm_apps_loader;

pub mod metrics_helper;
pub mod service_locator_helpers;
pub use metrics_helper::CoordinationComputeTracker;
pub use service_locator_helpers::create_default_service_locator;

pub use health::helpers as health_service_helpers;
pub use health::helpers::{create_and_register_health_service, create_default_health_service};

pub mod object_registry_helpers;

// WebSocket session registry, keyed by node id
pub mod ws_registry;
pub use ws_registry::WsRegistry;

// Transport clients that try WebSocket first and fall back to gRPC
pub(crate) mod ws_gateway;
pub(crate) mod ws_peer;
pub mod ws_transport_client;
pub mod ws_worker_metrics;
pub use ws_transport_client::{WsActorTransportClient, WsNodeTransportClient, WsPendingAsks};

pub use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec};
