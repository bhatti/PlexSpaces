// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Health module - node-side health checkers, circuit breaker and registration helpers.
// The health reporter itself is `plexspaces_actor::PlexSpacesHealthReporter`.

pub mod circuit_breaker;
pub mod helpers;

// Re-export main types for convenience
pub use circuit_breaker::*;
pub use helpers::*;
