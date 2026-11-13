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

//! Helpers that read an application's declared spec: supervisor-tree counting.

use super::lifecycle::{DEFAULT_START_TIMEOUT, MAX_START_TIMEOUT};
use super::state::ApplicationManagerImpl;
use crate::{Application, ApplicationError};
use plexspaces_common::RequestContext;
use plexspaces_proto::supervision::v1::SupervisorSpec;

impl ApplicationManagerImpl {
    fn count_supervisors_in_tree(supervisor_spec: &SupervisorSpec) -> u32 {
        supervisor_spec
            .children
            .iter()
            .map(|child| {
                let is_supervisor = child.role == "supervisor";
                let nested_count = child
                    .supervisor
                    .as_ref()
                    .map(Self::count_supervisors_in_tree)
                    .unwrap_or(0);

                u32::from(is_supervisor) + nested_count
            })
            .sum()
    }

    /// Root supervisor plus nested supervisor children (matches a loaded `SupervisorSpec` root).
    pub fn supervisor_count_from_tree_spec(supervisor_spec: &SupervisorSpec) -> u32 {
        1 + Self::count_supervisors_in_tree(supervisor_spec)
    }

    /// The limit for one start of `application`: its declared `start_timeout`, or
    /// [`DEFAULT_START_TIMEOUT`] when unset or 0. A negative value, one with a fraction of a
    /// second or one above [`MAX_START_TIMEOUT`] is a `ConfigError`, so a bad value fails the
    /// registration instead of a start hours later.
    pub fn resolve_start_timeout(
        application: &str,
        declared: Option<&prost_types::Duration>,
    ) -> Result<std::time::Duration, ApplicationError> {
        let Some(declared) = declared else {
            return Ok(DEFAULT_START_TIMEOUT);
        };
        // Whole seconds only: the TOML and YAML keys are `start_timeout_seconds`, so a value with
        // a fraction could not be saved and reloaded without changing.
        let valid = declared.nanos == 0
            && (0..=MAX_START_TIMEOUT.as_secs() as i64).contains(&declared.seconds);
        if !valid {
            return Err(ApplicationError::ConfigError(format!(
                "application '{application}': start_timeout must be a whole number of seconds \
                 between 0 and {}",
                MAX_START_TIMEOUT.as_secs()
            )));
        }
        let limit = std::time::Duration::from_secs(declared.seconds as u64);
        Ok(if limit.is_zero() { DEFAULT_START_TIMEOUT } else { limit })
    }

    pub(super) fn tracked_supervisor_count_for_app(app: &dyn Application) -> u32 {
        app.supervisor_spec()
            .map(Self::supervisor_count_from_tree_spec)
            .unwrap_or(0)
    }

    /// Get ApplicationSpec from application (if available)
    ///
    /// ## Purpose
    /// Attempts to extract ApplicationSpec from the application instance.
    /// This is a convenience method that works with node-specific application types.
    ///
    /// ## Returns
    /// ApplicationSpec if available, None otherwise
    ///
    /// ## Note
    /// This method requires node-specific types (SpecApplication, WasmApplication).
    /// For core crate, this always returns None. Node crate provides an extension
    /// method that handles the downcasting.
    pub async fn get_application_spec(
        &self,
        _ctx: &RequestContext,
        _name: &str,
    ) -> Option<plexspaces_proto::application::v1::ApplicationSpec> {
        // Core crate doesn't know about node-specific application types
        // Node crate can provide an extension trait for this functionality
        None
    }
}
