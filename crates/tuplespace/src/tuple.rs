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

//! Tuples and their field types.

use crate::lease::Lease;
use crate::pattern::Pattern;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;

/// A tuple in the space
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tuple {
    /// Tuple fields
    pub(crate) fields: Vec<TupleField>,
    /// Optional lease (for automatic expiry)
    lease: Option<Lease>,
    /// Metadata
    pub(crate) metadata: HashMap<String, String>,
}

impl std::hash::Hash for Tuple {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.fields.hash(state);
        self.lease.hash(state);
        // Don't hash metadata as it's not part of equality
    }
}

impl PartialOrd for Tuple {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Tuple {
    fn cmp(&self, other: &Self) -> Ordering {
        self.fields
            .cmp(&other.fields)
            .then_with(|| self.lease.cmp(&other.lease))
    }
}

impl Tuple {
    /// Create a new tuple from fields
    pub fn new(fields: Vec<TupleField>) -> Self {
        Tuple {
            fields,
            lease: None,
            metadata: HashMap::new(),
        }
    }

    /// Get the fields of the tuple
    pub fn fields(&self) -> &[TupleField] {
        &self.fields
    }

    /// Get the lease of the tuple
    pub fn lease(&self) -> Option<&Lease> {
        self.lease.as_ref()
    }

    /// Create a tuple with a lease
    pub fn with_lease(mut self, lease: Lease) -> Self {
        self.lease = Some(lease);
        self
    }

    /// Add metadata
    pub fn with_metadata(mut self, key: String, value: String) -> Self {
        self.metadata.insert(key, value);
        self
    }

    /// Check if tuple has expired
    pub fn is_expired(&self) -> bool {
        if let Some(lease) = &self.lease {
            lease.is_expired()
        } else {
            false
        }
    }

    /// Check if tuple matches a pattern
    pub fn matches(&self, pattern: &Pattern) -> bool {
        pattern.matches(self)
    }
}

/// Field in a tuple
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub enum TupleField {
    /// Integer value
    Integer(i64),
    /// String value
    String(String),
    /// Boolean value
    Boolean(bool),
    /// Binary data
    Binary(Vec<u8>),
    /// Floating point
    Float(OrderedFloat),
    /// Null value
    Null,
}

/// Ordered float for hashing
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderedFloat(pub(crate) f64);

impl OrderedFloat {
    /// Create a new OrderedFloat from a float value
    pub fn new(value: f64) -> Self {
        OrderedFloat(value)
    }

    /// Get the inner float value
    pub fn get(&self) -> f64 {
        self.0
    }
}

impl PartialEq for OrderedFloat {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for OrderedFloat {}

impl PartialOrd for OrderedFloat {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedFloat {
    fn cmp(&self, other: &Self) -> Ordering {
        // Handle NaN consistently
        match (self.0.is_nan(), other.0.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater, // NaN > numbers
            (false, true) => Ordering::Less,
            (false, false) => self.0.partial_cmp(&other.0).unwrap(),
        }
    }
}

impl std::hash::Hash for OrderedFloat {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

/// Helper macro for creating tuples from values
///
/// # Examples
/// ```ignore
/// # use plexspaces_tuplespace::{tuple, TupleField};
/// let t = tuple!(1, "hello", true);
/// ```
#[macro_export]
macro_rules! tuple {
    ($($field:expr),*) => {
        Tuple::new(vec![$(TupleField::from($field)),*])
    };
}

// Conversion traits
impl From<i64> for TupleField {
    fn from(val: i64) -> Self {
        TupleField::Integer(val)
    }
}

impl From<String> for TupleField {
    fn from(val: String) -> Self {
        TupleField::String(val)
    }
}

impl From<&str> for TupleField {
    fn from(val: &str) -> Self {
        TupleField::String(val.to_string())
    }
}

impl From<bool> for TupleField {
    fn from(val: bool) -> Self {
        TupleField::Boolean(val)
    }
}

impl From<Vec<u8>> for TupleField {
    fn from(val: Vec<u8>) -> Self {
        TupleField::Binary(val)
    }
}

impl From<f64> for TupleField {
    fn from(val: f64) -> Self {
        TupleField::Float(OrderedFloat(val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::PatternField;
    use std::cmp::Ordering;

    #[test]
    fn test_tuple_ordering() {
        // Test Ord and PartialOrd implementations (lines 58-59, 64-66)
        let tuple1 = Tuple::new(vec![TupleField::Integer(1)]);
        let tuple2 = Tuple::new(vec![TupleField::Integer(2)]);
        let tuple3 = Tuple::new(vec![TupleField::Integer(1)]);

        assert!(tuple1 < tuple2);
        assert!(tuple1 == tuple3);
        assert!(tuple2 > tuple1);
        assert_eq!(tuple1.partial_cmp(&tuple2), Some(Ordering::Less));
        assert_eq!(tuple1.cmp(&tuple3), Ordering::Equal);
    }

    #[test]
    fn test_tuple_with_metadata() {
        // Test with_metadata (lines 97-99)
        let tuple = Tuple::new(vec![TupleField::String("test".to_string())])
            .with_metadata("key1".to_string(), "value1".to_string())
            .with_metadata("key2".to_string(), "value2".to_string());

        assert_eq!(tuple.metadata.get("key1"), Some(&"value1".to_string()));
        assert_eq!(tuple.metadata.get("key2"), Some(&"value2".to_string()));
    }

    #[test]
    fn test_tuple_field_ordering() {
        // Test TupleField Ord and PartialOrd (lines 149-150, 157-158, 163, 165-169)
        let int1 = TupleField::Integer(1);
        let int2 = TupleField::Integer(2);
        let str1 = TupleField::String("a".to_string());
        let str2 = TupleField::String("b".to_string());
        let bool1 = TupleField::Boolean(false);
        let bool2 = TupleField::Boolean(true);

        // Integer ordering
        assert!(int1 < int2);
        assert_eq!(int1.partial_cmp(&int2), Some(Ordering::Less));

        // String ordering
        assert!(str1 < str2);
        assert_eq!(str1.cmp(&str2), Ordering::Less);

        // Boolean ordering
        assert!(bool1 < bool2);

        // Different types - discriminant ordering
        assert!(int1 < str1); // Integer discriminant < String discriminant
    }

    #[test]
    fn test_tuple_field_hash() {
        // Test TupleField Hash implementation (lines 175-176)
        use std::collections::HashSet;

        let mut set = HashSet::new();
        set.insert(TupleField::Integer(1));
        set.insert(TupleField::String("test".to_string()));
        set.insert(TupleField::Boolean(true));

        assert!(set.contains(&TupleField::Integer(1)));
        assert!(set.contains(&TupleField::String("test".to_string())));
        assert!(set.contains(&TupleField::Boolean(true)));
        assert!(!set.contains(&TupleField::Integer(2)));
    }

    #[test]
    fn test_tuple_field_from_conversions() {
        // Test From implementations (lines 703-704, 715-716, 721-722, 727-728)
        let from_str: TupleField = "test".into();
        assert_eq!(from_str, TupleField::String("test".to_string()));

        let from_string: TupleField = String::from("hello").into();
        assert_eq!(from_string, TupleField::String("hello".to_string()));

        let from_bool: TupleField = true.into();
        assert_eq!(from_bool, TupleField::Boolean(true));

        let from_bytes: TupleField = vec![1u8, 2, 3].into();
        assert_eq!(from_bytes, TupleField::Binary(vec![1, 2, 3]));

        let from_float: TupleField = 3.14.into();
        assert_eq!(from_float, TupleField::Float(OrderedFloat(3.14)));

        let from_int: TupleField = 42i64.into();
        assert_eq!(from_int, TupleField::Integer(42));
    }

    #[test]
    fn test_tuple_matches_wrong_length() {
        // Test tuple matching with wrong pattern length (line 114)
        let tuple = Tuple::new(vec![
            TupleField::Integer(1),
            TupleField::String("test".to_string()),
        ]);

        let pattern_too_short = Pattern::new(vec![PatternField::Wildcard]);
        let pattern_too_long = Pattern::new(vec![
            PatternField::Wildcard,
            PatternField::Wildcard,
            PatternField::Wildcard,
        ]);

        assert!(!tuple.matches(&pattern_too_short));
        assert!(!tuple.matches(&pattern_too_long));
    }
}
