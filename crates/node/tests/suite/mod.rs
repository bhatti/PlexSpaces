// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Consolidated test suite for plexspaces-node crate
// All test files are included as modules to compile into a single binary

// Shared test helpers (must be first for other modules to use)

pub mod test_helpers;

// Test modules
pub mod actor_context_integration;
pub mod application_deployment_supervisor_tests;
pub mod application_facet_comprehensive_tests;
pub mod application_facet_lifecycle_tests;
pub mod config_loader_tests;
pub mod distributed_supervision;
pub mod distributed_tuplespace_test;
pub mod facet_exit_down_tests;
pub mod embedder_auth_tests;
pub mod facet_helpers_tests;
pub mod facet_locks_tests;
pub mod facet_process_group_tests;
pub mod facet_registry_tests;
pub mod facet_tests;
pub mod firecracker_integration_test;
pub mod firecracker_service_test;
pub mod get_or_activate_tests;
pub mod grpc_auth_startup_tests;
pub mod grpc_auth_two_node_tests;
pub mod grpc_compression_startup_tests;
pub mod grpc_metrics_startup_tests;
pub mod grpc_mtls_two_node_tests;
pub mod grpc_rate_limit_startup_tests;
pub mod grpc_tests;
pub mod http_auth_startup_tests;
pub mod initialization_tests;
pub mod integration_health_metrics_tests;
pub mod lifecycle_observability;
pub mod link_semantics;
pub mod mailbox_durability_tests;
pub mod monitor_link_multinode_tests;
pub mod node_ready_tests;
pub mod node_service_locator_tests;
pub mod remote_spawn_test;
pub mod service_wrappers_tests;
pub mod supervisor_tree_spawning_tests;
pub mod system_service_test;
pub mod tuplespace_service_test;
pub mod virtual_actor_cleanup_tests;
pub mod virtual_actor_comprehensive_tests;
pub mod virtual_actor_get_or_activate_tests;
pub mod virtual_actor_named_definition_tests;
pub mod virtual_actor_supervisor_hierarchy_tests;
pub mod virtual_actor_suspension_tests;
pub mod wasm_application_integration;
pub mod wasm_application_spec_integration_tests;
pub mod wasm_apps_loader_tests;
pub mod wasm_ask_message_id_tests;
pub mod wasm_auth_deploy_tests;
pub mod wasm_chat_room_fanout_tests;
pub mod wasm_checkpoint_durability_tests;
pub mod wasm_durable_journal_tests;
pub mod workflow_control_actor_tests;
pub mod workflow_ref_test;
pub mod workflow_task_dispatch_tests;
pub mod thin_worker_tests;
pub mod ws_integration_tests;
