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

//! Helpers shared by the facet factories: config priority and default metadata.

use plexspaces_facet::FacetMetadata;
use serde_json::Value;

/// The facet priority a config asks for (`"priority"`), or `default` when absent or not an
/// integer.
pub(super) fn config_priority(config: &Value, default: i32) -> i32 {
    config
        .get("priority")
        .and_then(Value::as_i64)
        .map(|p| p as i32)
        .unwrap_or(default)
}

/// The metadata a factory advertises before any facet is created: no config, the default
/// priority of the facet type.
pub(super) fn default_metadata(facet_type: &str, priority: i32) -> FacetMetadata {
    FacetMetadata {
        facet_type: facet_type.to_string(),
        attached_at: std::time::Instant::now(),
        config: Value::Null,
        priority,
    }
}
