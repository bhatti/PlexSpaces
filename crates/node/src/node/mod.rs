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

//! Node module for distribution and clustering
//!
//! Provides location transparency and distribution capabilities,
//! inspired by Erlang's node system but elevated for modern needs.
//!
//! [`Node`] is defined in `definition`; every other module adds one concern to it as an
//! `impl Node` block, so each file stays small and a change to one concern does not touch the
//! others:
//!
//! | Module | Concern |
//! |---|---|
//! | `types`, `error` | `NodeId`, `ActorLocation`, `NodeError` |
//! | `definition` | the `Node` struct, constructors and accessors |
//! | `config`, `release` | `NodeConfig` defaults; the `ReleaseSpec` and what is read from it |
//! | `initialization` | `ServiceLocator` population and the effective `NodeConfig` |
//! | `auth` | authentication snapshot and startup validation |
//! | `start` | `Node::start`, the ordered startup sequence |
//! | `registration` | node registry registration, peer lookup, seed nodes |
//! | `grpc_services`, `grpc_server`, `dashboard` | gRPC service creation and server assembly |
//! | `http_assembly` | HTTP routes, WebSocket transport, auth middleware |
//! | `in_flight_layer` | counts the requests the server handles, for the shutdown drain |
//! | `services_profile` | `runtime.services` resolved into the flags `start` reads |
//! | `scheduling`, `blob`, `app_deploy` | scheduler and task router, blob storage, applications |
//! | `heartbeat`, `background`, `metrics` | heartbeat tick, periodic tasks, node metrics |
//! | `monitoring` | actor monitors, links, lifecycle subscriptions |
//! | `shutdown`, `shutdown_budget`, `traits` | graceful shutdown and its time budget; trait implementations |

mod app_deploy;
mod auth;
mod background;
mod blob;
mod config;
mod dashboard;
mod definition;
mod error;
mod grpc_metrics_layer;
mod grpc_rate_limit_layer;
mod grpc_server;
mod grpc_services;
mod grpc_tracing;
mod heartbeat;
mod http_assembly;
mod in_flight_layer;
mod initialization;
mod metrics;
mod monitoring;
mod outbox;
mod readiness;
mod registration;
mod release;
mod scheduling;
mod shutdown;
mod services_profile;
mod shutdown_budget;
mod start;
mod tasks;
mod tls_reload;
mod traits;
mod types;
mod workflow_runner;

#[cfg(test)]
mod tests;

pub use config::default_node_config;
pub use definition::Node;
pub use error::NodeError;
// MonitorLink and VirtualActorMetadata are defined in ActorRegistry (core crate);
// re-exported for convenience.
pub use plexspaces_actor::{MonitorLink, VirtualActorMetadata};
pub use types::{ActorLocation, MonitorRef, NodeId, TerminationSender};
