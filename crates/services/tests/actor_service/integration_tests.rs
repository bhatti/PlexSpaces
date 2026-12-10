// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Integration Tests for Multi-Node ActorService
//!
//! These tests spawn actual ActorService processes and test real gRPC communication.
//!
//! To run (this target requires the `test-support` feature; `make test` passes `--all-features`):
//!   cargo test -p plexspaces-services --features test-support --test integration_tests
//!
//! Cargo builds `node_runner` first; each harness reserves its own port range.

#[path = "integration/harness.rs"]
mod harness;

#[path = "integration/span_cloning_panic_test.rs"]
mod span_cloning_panic_test;

#[path = "integration/helpers.rs"]
mod helpers;

#[path = "integration/multi_node_tests.rs"]
mod multi_node_tests;

#[path = "integration/ask_reply_grpc_tests.rs"]
mod ask_reply_grpc_tests;

pub use harness::{NodeProcess, TestHarness};
pub use helpers::*;
