// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Consolidated test suite for plexspaces-blob crate

pub mod config_tests;
pub mod helpers_tests;

// Feature-gated test modules
#[cfg(feature = "sql-backend")]
pub mod integration_tests;
#[cfg(feature = "sql-backend")]
pub mod repository_scenarios;
#[cfg(feature = "sql-backend")]
pub mod repository_tests;
#[cfg(feature = "sql-backend")]
pub mod postgres_tests;
#[cfg(feature = "sql-backend")]
pub mod service_scenarios;
#[cfg(feature = "sql-backend")]
pub mod service_tests;

#[cfg(feature = "ddb-backend")]
pub mod ddb_repository_integration_tests;

#[cfg(all(feature = "server", feature = "sql-backend"))]
pub mod grpc_tests;
#[cfg(all(feature = "server", feature = "sql-backend"))]
pub mod http_axum_tests;
