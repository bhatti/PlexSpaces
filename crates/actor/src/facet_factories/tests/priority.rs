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

//! Tests of priority extraction from the facet config.

use plexspaces_facet::FacetFactory;

use super::common::{lock_factory, process_group_factory, registry_factory};

#[tokio::test]
async fn test_factories_extract_priority_from_config() {
    let facet = lock_factory()
        .create(serde_json::json!({ "priority": 100 }))
        .await
        .unwrap();
    assert_eq!(facet.get_priority(), 100);

    let facet = registry_factory()
        .await
        .create(serde_json::json!({ "priority": 200 }))
        .await
        .unwrap();
    assert_eq!(facet.get_priority(), 200);

    let facet = process_group_factory()
        .create(serde_json::json!({ "priority": 150 }))
        .await
        .unwrap();
    assert_eq!(facet.get_priority(), 150);
}

#[tokio::test]
async fn test_factories_use_default_priority() {
    let facet = lock_factory().create(serde_json::json!({})).await.unwrap();
    assert_eq!(
        facet.get_priority(),
        plexspaces_facet::capabilities::locks::LOCK_FACET_DEFAULT_PRIORITY
    );

    let facet = registry_factory()
        .await
        .create(serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(
        facet.get_priority(),
        plexspaces_facet::capabilities::registry::REGISTRY_FACET_DEFAULT_PRIORITY
    );

    let facet = process_group_factory()
        .create(serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(
        facet.get_priority(),
        plexspaces_facet::capabilities::process_groups::PROCESS_GROUP_FACET_DEFAULT_PRIORITY
    );
}
