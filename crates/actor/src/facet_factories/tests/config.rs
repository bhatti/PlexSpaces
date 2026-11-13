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

//! Tests of the shared config helpers.

use serde_json::json;

use crate::facet_factories::config::{config_priority, default_metadata};

#[test]
fn priority_comes_from_the_config_when_present() {
    assert_eq!(config_priority(&json!({ "priority": 250 }), 10), 250);
}

#[test]
fn priority_falls_back_when_absent_or_not_an_integer() {
    assert_eq!(config_priority(&json!({}), 10), 10);
    assert_eq!(config_priority(&json!({ "priority": "high" }), 10), 10);
    assert_eq!(config_priority(&json!(null), 10), 10);
}

#[test]
fn default_metadata_carries_type_and_priority_but_no_config() {
    let metadata = default_metadata("locks", 7);
    assert_eq!(metadata.facet_type, "locks");
    assert_eq!(metadata.priority, 7);
    assert!(metadata.config.is_null());
}
