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

//! # PlexSpaces Health Monitoring Service
//!
//! ## Purpose
//! Implements standard gRPC Health Checking Protocol + Kubernetes-style probes
//! for PlexSpaces nodes.
//!
//! ## Architecture Context
//! The reporter tracks node health and answers probes from a shared cache of the readiness
//! checkers' results. An optional background evaluator ([`PlexSpacesHealthReporter::run_evaluator`])
//! keeps the cache fresh and, with the lifecycle events, publishes status changes on a `watch`
//! channel ([`PlexSpacesHealthReporter::subscribe`]) that `Watch` streams follow; probes
//! re-run the checkers themselves when the cache is stale, so nothing depends on the evaluator
//! being alive (see the `evaluation` module for the decisions and rejected alternatives). It
//! provides:
//! - Standard `grpc.health.v1.Health` service for K8s integration
//! - Startup/Liveness/Readiness probe semantics
//! - Graceful shutdown with request draining
//! - Extended health diagnostics (PlexSpaces-specific)
//!
//! ## Design
//! Uses `tonic-health` crate for standard gRPC health protocol, extended with
//! PlexSpaces-specific health tracking via proto-defined `NodeHealthState`.
//!
//! ## Probe counters
//! `plexspaces_node_liveness_checks_total` and `plexspaces_node_readiness_checks_total` count
//! external probes (`Check`, the probe RPCs, detailed health; `source="probe"`) and background
//! evaluator runs (one of each per run; `source="background"`). A `Check` of the name
//! `liveness` counts a liveness probe, of `readiness` a readiness probe, of the empty name
//! both, of `startup` or a service name none ([`PlexSpacesHealthReporter::serving_status_of`]).
//! Publishing a status change, the internal `is_ready` and a read-through refresh do not
//! count; `checks::record_probe` is the only place that emits them. A circuit breaker around
//! a checker (the node's `CircuitBreakerHealthChecker`: 5 consecutive failures to open, 60 s
//! before a trial) therefore sees one call per evaluator run (about every 5 s) instead of one
//! per probe, and opens after about 20 s of continuous failure (the fifth failing run).
//!
//! ## Probe names
//! `Check` and `Watch` understand the service names `liveness`, `readiness` and `startup` in
//! addition to the empty (overall) name; see `HealthSnapshot::status_of`.
//!
//! ## Key Components
//! - [`PlexSpacesHealthReporter`]: Tracks node health state and reports to K8s
//! - Probe checks: Startup (initialization), Liveness (alive), Readiness (ready)
//!
//! ## See Also
//! - `plexspaces_node::Node`: the node this service monitors
//! - `proto/plexspaces/v1/system.proto`: Proto definitions for health messages
//!
//! ## Module map
//! - `reporter`: the [`PlexSpacesHealthReporter`] state, construction and `HealthReporter` impl.
//! - `checks`: liveness/readiness/startup probes and detailed health.
//! - `evaluation`: the dependency cache, the status channel and the evaluator loop.
//! - `in_flight`: the atomic count of requests being served and its guard.
//! - `lifecycle`: startup completion and graceful shutdown with draining.
//! - `service_status`: per-service serving status.

mod checks;
mod evaluation;
mod in_flight;
mod lifecycle;
mod reporter;
mod service_status;

#[cfg(test)]
mod tests;

pub use evaluation::HealthSnapshot;
pub use in_flight::{InFlightGuard, InFlightRequests};
pub use reporter::{PlexSpacesHealthReporter, ShutdownHook};
