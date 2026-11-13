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

//! Mapping of repository failures onto registry errors.

use super::*;

#[test]
fn repository_errors_map_to_registry_errors() {
    let cases = [
        (
            RepositoryError::NotFound("a".into()),
            "Object not found: a",
        ),
        (
            RepositoryError::AlreadyExists("b".into()),
            "Object already registered: b",
        ),
        (RepositoryError::Storage("c".into()), "Storage error: c"),
        (RepositoryError::Connection("d".into()), "Storage error: d"),
        (
            RepositoryError::Serialization("e".into()),
            "Serialization error: e",
        ),
        (
            RepositoryError::InvalidInput("f".into()),
            "Invalid input: f",
        ),
    ];
    for (repository_error, expected) in cases {
        assert_eq!(ObjectRegistryError::from(repository_error).to_string(), expected);
    }
}
