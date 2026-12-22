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

//! Test helpers shared by the workspace's crates, so none re-defines them. Use it only from
//! `[dev-dependencies]` (`plexspaces-test-utils = { workspace = true }`).
//!
//! It depends only on `plexspaces-proto`, `plexspaces-common`, `plexspaces-service-traits`,
//! `tonic`/`tokio-stream` (stub peers) and `syn` (source scans), so any crate above those can use it without a dependency cycle. Waits use explicit
//! conditions or paused time (see [`wait`]), never real sleeps.
//!
//! ```rust,no_run
//! use plexspaces_test_utils::messages::create_test_message;
//! use plexspaces_test_utils::env::setup_aws_local_env;
//! ```

pub mod actors;
pub mod blob_stub;
pub mod env;
pub mod faulty_object_registry;
pub mod fixtures;
pub mod messages;
pub mod net;
pub mod object_registry_stub;
pub mod purge_failures;
pub mod route_scan;
pub mod service_guards;
pub mod source_scan;
pub mod stub_peers;
pub mod test_db;
pub mod wait;
