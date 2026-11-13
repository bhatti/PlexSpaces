// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Consolidated test suite for plexspaces-firecracker crate

pub mod api_client_unit_tests;
pub mod fake_firecracker_tests;
pub mod health_monitor_tests;
pub mod integration;
pub mod integration_comprehensive;
pub mod object_registry_integration_tests;
pub mod real_firecracker_tests;
pub mod simplified_deployment_tests;
pub mod vm_registry_tests;
