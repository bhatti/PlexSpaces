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

//! Tests for helper functions

use chrono::Utc;
use plexspaces_blob::helpers::*;
use plexspaces_proto::storage::v1::BlobMetadata;

#[test]
fn test_datetime_to_timestamp() {
    let dt = Utc::now();
    let ts = datetime_to_timestamp(dt);

    assert!(ts.seconds > 0);
    assert!(ts.nanos >= 0);
}

#[test]
fn test_timestamp_to_datetime() {
    let dt = Utc::now();
    let ts = datetime_to_timestamp(dt);

    let converted = timestamp_to_datetime(Some(ts));
    assert!(converted.is_some());

    let converted_dt = converted.unwrap();
    // Should be within 1 second (allowing for rounding)
    assert!((converted_dt.timestamp() - dt.timestamp()).abs() <= 1);
}

#[test]
fn test_timestamp_to_datetime_none() {
    assert!(timestamp_to_datetime(None).is_none());
}

fn metadata(tenant: &str, namespace: &str) -> BlobMetadata {
    BlobMetadata {
        blob_id: "id1".to_string(),
        tenant_id: tenant.to_string(),
        namespace: namespace.to_string(),
        ..Default::default()
    }
}

#[test]
fn test_get_storage_path_layout() {
    let path = get_storage_path(&metadata("t", "ns"), "/data/blob/");
    assert_eq!(path.as_ref(), "data/blob/t/ns/id1");
    assert_eq!(get_storage_path(&metadata("t", "ns"), "/data/blob"), path);
}

#[test]
fn test_storage_path_separators_cannot_alias_another_scope() {
    let nested = get_storage_path(&metadata("a", "b/c"), "p");
    let other = get_storage_path(&metadata("a/b", "c"), "p");
    assert_ne!(nested, other);
    assert_eq!(nested.parts().count(), 4);
    assert_eq!(other.parts().count(), 4);
    let traversal = get_storage_path(&metadata("..", ".."), "p");
    assert!(traversal.parts().all(|p| p.as_ref() != ".."));
}

#[test]
fn test_storage_path_empty_namespace_is_a_distinct_scope() {
    let empty = get_storage_path(&metadata("t", ""), "p");
    let named = get_storage_path(&metadata("t", "ns"), "p");
    assert_ne!(empty, named);
    assert_eq!(empty.as_ref(), "p/t/id1");
}
