// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! TracingControlService — runtime per-actor tracing toggle.
//!
//! Implements both the gRPC `TracingControlService` tonic trait and the
//! `TracingGate` trait from `plexspaces-actor`. Operators enable/disable
//! tracing per actor-type, actor-id, or globally via gRPC or the HTTP bridge.
//!
//! ## Default state
//! All actors start with tracing **disabled** — `is_enabled()` returns `false`,
//! the actor task sets `Dispatch::none()`, and zero span overhead is paid.
//!
//! ## Thread safety
//! All fields are lock-free (`AtomicBool` + `DashMap`). `is_enabled()` costs
//! ~two DashMap `get` operations (~10 ns total), safe to call on every message.

mod service;
#[cfg(test)]
mod tests;

pub use service::TracingControlServiceImpl;
