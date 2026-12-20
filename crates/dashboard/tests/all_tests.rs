// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Main integration test entry point for plexspaces-dashboard
// Compiles into a single test binary instead of 2 separate binaries

// The deep async test futures of the dashboard suite exceed the default query depth with all features.
#![recursion_limit = "256"]

mod suite;
