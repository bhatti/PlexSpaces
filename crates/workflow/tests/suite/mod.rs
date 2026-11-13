// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Consolidated test suite for plexspaces-workflow crate

#[cfg(feature = "ddb-backend")]
pub mod ddb_conformance_tests;
pub mod ddb_storage_integration_test;
pub mod error_handling_test;
pub mod integration_workflow_test;
pub mod paged;
pub mod sqlite_conformance_tests;
pub mod step_execution_test;
pub mod storage_integration_test;
pub mod storage_scenarios;
pub mod tenant_isolation_test;
pub mod workflow_actor_test;
pub mod workflow_types_tests;
