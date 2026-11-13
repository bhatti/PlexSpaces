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

//! Patterns for matching tuples.

use crate::tuple::{Tuple, TupleField};
use std::sync::Arc;

/// Pattern for matching tuples
#[derive(Debug, Clone)]
pub struct Pattern {
    /// Pattern fields
    fields: Vec<PatternField>,
}

impl Pattern {
    /// Create a new pattern
    pub fn new(fields: Vec<PatternField>) -> Self {
        Pattern { fields }
    }

    /// Pattern fields (exact, wildcard, type, or predicate slots).
    pub fn fields(&self) -> &[PatternField] {
        &self.fields
    }

    /// Check if a tuple matches this pattern
    pub fn matches(&self, tuple: &Tuple) -> bool {
        if self.fields.len() != tuple.fields.len() {
            return false;
        }

        for (pattern_field, tuple_field) in self.fields.iter().zip(tuple.fields.iter()) {
            if !pattern_field.matches(tuple_field) {
                return false;
            }
        }

        true
    }
}

/// Field in a pattern
#[derive(Clone)]
pub enum PatternField {
    /// Exact match
    Exact(TupleField),
    /// Wildcard (matches any value)
    Wildcard,
    /// Type constraint
    Type(FieldType),
    /// Predicate function (cannot be serialized)
    Predicate(Arc<dyn Fn(&TupleField) -> bool + Send + Sync>),
}

impl std::fmt::Debug for PatternField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PatternField::Exact(field) => f.debug_tuple("Exact").field(field).finish(),
            PatternField::Wildcard => f.debug_tuple("Wildcard").finish(),
            PatternField::Type(ty) => f.debug_tuple("Type").field(ty).finish(),
            PatternField::Predicate(_) => f.debug_tuple("Predicate").field(&"<function>").finish(),
        }
    }
}

impl PatternField {
    /// Check if a field matches this pattern
    pub(crate) fn matches(&self, field: &TupleField) -> bool {
        match self {
            PatternField::Exact(expected) => field == expected,
            PatternField::Wildcard => true,
            PatternField::Type(field_type) => matches_type(field, field_type),
            PatternField::Predicate(pred) => pred(field),
        }
    }
}

/// Field type for pattern matching
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum FieldType {
    /// Integer type
    Integer,
    /// String type
    String,
    /// Boolean type
    Boolean,
    /// Binary data type
    Binary,
    /// Floating point type
    Float,
    /// Null/empty type
    Null,
}

fn matches_type(field: &TupleField, field_type: &FieldType) -> bool {
    matches!(
        (field, field_type),
        (TupleField::Integer(_), FieldType::Integer)
            | (TupleField::String(_), FieldType::String)
            | (TupleField::Boolean(_), FieldType::Boolean)
            | (TupleField::Binary(_), FieldType::Binary)
            | (TupleField::Float(_), FieldType::Float)
            | (TupleField::Null, FieldType::Null)
    )
}

/// Helper macro for creating patterns
///
/// # Examples
/// ```ignore
/// # use plexspaces_tuplespace::{pattern, PatternField};
/// let p = pattern!(1, _, "test");  // Matches tuples with specific first/third fields
/// ```
#[macro_export]
macro_rules! pattern {
    ($($field:expr),*) => {
        Pattern::new(vec![$(PatternField::from($field)),*])
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuple::OrderedFloat;
    use std::cmp::Ordering;

    #[test]
    fn test_pattern_field_type_matching() {
        // Test PatternField::Type matching (lines 196, 201)
        let int_field = TupleField::Integer(42);
        let str_field = TupleField::String("test".to_string());
        let bool_field = TupleField::Boolean(true);
        let float_field = TupleField::Float(OrderedFloat(3.14));
        let binary_field = TupleField::Binary(vec![1, 2, 3]);

        let int_pattern = PatternField::Type(FieldType::Integer);
        let str_pattern = PatternField::Type(FieldType::String);
        let bool_pattern = PatternField::Type(FieldType::Boolean);
        let float_pattern = PatternField::Type(FieldType::Float);
        let binary_pattern = PatternField::Type(FieldType::Binary);

        assert!(int_pattern.matches(&int_field));
        assert!(!int_pattern.matches(&str_field));

        assert!(str_pattern.matches(&str_field));
        assert!(!str_pattern.matches(&int_field));

        assert!(bool_pattern.matches(&bool_field));
        assert!(float_pattern.matches(&float_field));
        assert!(binary_pattern.matches(&binary_field));
    }

    #[test]
    fn test_field_type_ordering() {
        // Test FieldType Ord and PartialOrd (lines 395-396)
        use FieldType::*;

        assert!(Integer < String);
        assert_eq!(Integer.partial_cmp(&String), Some(Ordering::Less));
        assert_eq!(String.cmp(&Boolean), Ordering::Less);
    }

    #[test]
    fn test_pattern_field_exact_matching() {
        // Test PatternField::Exact matching edge cases (line 223-228)
        let field = TupleField::String("test".to_string());
        let pattern_exact = PatternField::Exact(TupleField::String("test".to_string()));
        let pattern_different = PatternField::Exact(TupleField::String("other".to_string()));

        assert!(pattern_exact.matches(&field));
        assert!(!pattern_different.matches(&field));
    }

    #[test]
    fn test_pattern_field_wildcard() {
        // Test PatternField::Wildcard always matches (line 240)
        let wildcard = PatternField::Wildcard;

        assert!(wildcard.matches(&TupleField::Integer(42)));
        assert!(wildcard.matches(&TupleField::String("test".to_string())));
        assert!(wildcard.matches(&TupleField::Boolean(true)));
        assert!(wildcard.matches(&TupleField::Float(OrderedFloat(3.14))));
        assert!(wildcard.matches(&TupleField::Binary(vec![1, 2, 3])));
    }
}
