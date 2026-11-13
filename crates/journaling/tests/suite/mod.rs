// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Consolidated test suite for plexspaces-journaling crate

pub mod actor_replay_integration;
pub mod checkpoint_recovery;
pub mod ctx_run_integration;
pub mod ddb_integration_tests;
pub mod debug_tests;
pub mod deterministic_replay;
pub mod durable_promises;
pub mod facet_interceptor_journal;
pub mod persistence_integration;
pub mod postgres_replay_integration;
pub mod reminder_facet_tests;
pub mod reminder_sql_integration;
pub mod replay_integration;
pub mod replay_isolation;
pub mod side_effect_caching;
pub mod sqlite_persistence;
pub mod timer_facet_tests;
pub mod truncation_tests;
pub mod storage_contract;

/// Tenant used by every journaling integration test (storage ctx and facet attach scope).
pub const TEST_TENANT: &str = "tenant";
/// Namespace used by every journaling integration test (storage ctx and facet attach scope).
pub const TEST_NAMESPACE: &str = "ns";

/// Request context for direct storage calls; matches [`attach_config`].
pub fn test_ctx() -> plexspaces_common::RequestContext {
    use plexspaces_common::RequestContextExt;
    plexspaces_common::RequestContext::new_without_auth(
        TEST_TENANT.to_string(),
        TEST_NAMESPACE.to_string(),
    )
}

/// Facet attach config carrying the same tenant/namespace scope as [`test_ctx`].
pub fn attach_config() -> serde_json::Value {
    serde_json::json!({ "_tenant_id": TEST_TENANT, "_namespace": TEST_NAMESPACE })
}
