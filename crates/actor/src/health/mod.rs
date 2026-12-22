// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Health checking, reporting and the node health service.
//!
//! Used by the node and its gRPC server to answer Kubernetes probes and `grpc.health.v1`, and
//! to drain requests on shutdown. Checkers are plugged in from other crates through the traits in
//! `plexspaces-service-traits`. Invariant: a probe never depends on a background task being
//! alive (see `service`).
//!
//! - `checker`: the [`HealthChecker`] trait (re-exported from `plexspaces-service-traits`) and
//!   the built-in checkers.
//! - `reporter`: the [`HealthReporter`] trait.
//! - `service`: [`PlexSpacesHealthReporter`], the Kubernetes-style startup, liveness and
//!   readiness probes with graceful shutdown draining.

pub mod checker;
pub mod reporter;
pub mod service;

pub use checker::{
    run_health_check, HealthCheckContext, HealthCheckError, HealthCheckResult, HealthChecker,
    PingChecker, ShutdownChecker,
};
pub use reporter::HealthReporter;
pub use service::{
    HealthSnapshot, InFlightGuard, InFlightRequests, PlexSpacesHealthReporter, ShutdownHook,
};
