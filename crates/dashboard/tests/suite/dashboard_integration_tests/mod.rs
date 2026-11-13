// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Comprehensive Integration Tests for Dashboard Service
//!
//! Tests all dashboard methods with real node instances, applications, actors, and clusters.
//! One module per concern: `summary_tests`, `nodes_tests`, `applications_tests`,
//! `actors_tests`, `workflows_tests`, `tenant_scope_tests` (tenant isolation) and
//! `empty_node_tests`; `support` holds the shared fixtures.
//!
//! To run:
//!   cargo test -p plexspaces-dashboard --test all_tests dashboard_integration_tests -- --test-threads=1

mod actors_tests;
mod applications_tests;
mod empty_node_tests;
mod nodes_tests;
mod summary_tests;
mod support;
mod tenant_scope_tests;
mod workflows_tests;
