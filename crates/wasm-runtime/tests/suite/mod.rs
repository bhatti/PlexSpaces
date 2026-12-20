// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Consolidated test suite for plexspaces-wasm-runtime crate

pub mod calculator_support;
pub mod behavior_routing_tests;
pub mod blob_host_functions_integration;
pub mod channel_host_functions_tests;
pub mod component_host_functions_tests;
pub mod comprehensive_coverage_tests;
pub mod comprehensive_host_functions_integration;
pub mod durability_host_functions_integration;
pub mod grpc_integration;
pub mod integration_tests;
pub mod messaging_host_functions_integration;
pub mod new_host_functions_integration;
pub mod application_status_golden_wire_tests;
pub mod registry_golden_wire_tests;
pub mod concurrent_messages_tests;
pub mod sequential_calls_tests;
pub mod simple_host_elastic_pool_integration;
pub mod simple_host_lock_integration;
pub mod tuplespace_host_functions_tests;
pub mod wasm_actor_implementation_tests;
pub mod wasm_component_integration;
pub mod wasm_fuel_limit_tests;
pub mod wasm_fuel_per_call_tests;
pub mod wasm_reentrance_safety_tests;
pub mod wasm_state_persistence_tests;
