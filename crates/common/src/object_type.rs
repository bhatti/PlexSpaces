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

//! The object type names callers pass to the object registry.

use plexspaces_proto::object_registry::v1::ObjectType;

/// Parses the object type name a facet or an SDK passes to the registry.
///
/// An unknown name is an error: silently treating it as an actor would let a typo register,
/// unregister or look up the wrong object. Both the `Pascal` and the lower-case spelling are
/// accepted.
///
/// ## Examples
/// ```
/// use plexspaces_common::parse_object_type;
/// use plexspaces_proto::object_registry::v1::ObjectType;
///
/// assert_eq!(parse_object_type("service"), Ok(ObjectType::ObjectTypeService));
/// assert!(parse_object_type("Servce").is_err());
/// ```
pub fn parse_object_type(name: &str) -> Result<ObjectType, String> {
    match name {
        "Actor" | "actor" => Ok(ObjectType::ObjectTypeActor),
        "TupleSpace" | "tuplespace" => Ok(ObjectType::ObjectTypeTuplespace),
        "Service" | "service" => Ok(ObjectType::ObjectTypeService),
        other => Err(format!("unknown object type '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_object_types_parse_in_both_spellings() {
        assert_eq!(parse_object_type("Actor"), Ok(ObjectType::ObjectTypeActor));
        assert_eq!(parse_object_type("actor"), Ok(ObjectType::ObjectTypeActor));
        assert_eq!(
            parse_object_type("tuplespace"),
            Ok(ObjectType::ObjectTypeTuplespace)
        );
        assert_eq!(
            parse_object_type("Service"),
            Ok(ObjectType::ObjectTypeService)
        );
    }

    #[test]
    fn unknown_object_type_is_an_error_not_an_actor() {
        let error = parse_object_type("Servce").unwrap_err();
        assert!(error.contains("Servce"), "{error}");
    }
}
