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

//! Conversion between `serde_json::Value` and `prost_types::Value`.
//!
//! This is the single definition of the rules; do not re-implement them elsewhere.
//!
//! ## Rules
//! - Every JSON value, including top-level arrays and scalars, maps to a `Value` one to one.
//! - A protobuf message field of type `Value` is optional: `None` means the field was never
//!   set, `Some(null)` means it was set to JSON `null`. Callers that need a plain JSON value
//!   read `None` as `null`.
//! - `prost_types::Value` only has `f64`. JSON integers with magnitude up to 2^53 are written
//!   exactly; larger `i64`/`u64` values are rejected with [`JsonValueError`] rather than rounded.
//!   [`check_json`] applies the same rule to values that are stored as JSON text.
//! - Reading a number with no fractional part and magnitude up to 2^53 yields a JSON integer,
//!   so `3.0` written becomes `3` when read back. Other numbers stay floats.
//! - Non-finite numbers (NaN, infinities) read as JSON `null`.
//! - An absent `Value` kind reads as `null`.

use prost_types::value::Kind;

/// Largest integer magnitude an `f64` represents exactly.
const MAX_EXACT_INTEGER: i64 = 1 << 53;

/// Error converting JSON to protobuf values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonValueError {
    /// An integer beyond +/-2^53 cannot be stored exactly in a protobuf number.
    IntegerNotExact(i128),
    /// A number that has no `f64` representation (the text is kept for diagnostics).
    NumberNotRepresentable(String),
}

impl std::fmt::Display for JsonValueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JsonValueError::IntegerNotExact(n) => write!(
                f,
                "integer {n} is outside the exactly representable range of +/-2^53"
            ),
            JsonValueError::NumberNotRepresentable(n) => {
                write!(f, "number {n} cannot be represented as a 64-bit float")
            }
        }
    }
}

impl std::error::Error for JsonValueError {}

/// Converts JSON to a `Value`.
pub fn json_to_prost_value(
    value: &serde_json::Value,
) -> Result<prost_types::Value, JsonValueError> {
    let kind = match value {
        serde_json::Value::Null => Kind::NullValue(0),
        serde_json::Value::Bool(b) => Kind::BoolValue(*b),
        serde_json::Value::Number(n) => Kind::NumberValue(number_to_f64(n)?),
        serde_json::Value::String(s) => Kind::StringValue(s.clone()),
        serde_json::Value::Array(items) => Kind::ListValue(prost_types::ListValue {
            values: items
                .iter()
                .map(json_to_prost_value)
                .collect::<Result<_, _>>()?,
        }),
        serde_json::Value::Object(map) => Kind::StructValue(prost_types::Struct {
            fields: map
                .iter()
                .map(|(k, v)| Ok((k.clone(), json_to_prost_value(v)?)))
                .collect::<Result<_, JsonValueError>>()?,
        }),
    };
    Ok(prost_types::Value { kind: Some(kind) })
}

/// Converts a `Value` to JSON.
pub fn prost_value_to_json(value: &prost_types::Value) -> serde_json::Value {
    match &value.kind {
        None | Some(Kind::NullValue(_)) => serde_json::Value::Null,
        Some(Kind::BoolValue(b)) => serde_json::Value::Bool(*b),
        Some(Kind::NumberValue(n)) => f64_to_json(*n),
        Some(Kind::StringValue(s)) => serde_json::Value::String(s.clone()),
        Some(Kind::ListValue(list)) => {
            serde_json::Value::Array(list.values.iter().map(prost_value_to_json).collect())
        }
        Some(Kind::StructValue(s)) => serde_json::Value::Object(
            s.fields
                .iter()
                .map(|(k, v)| (k.clone(), prost_value_to_json(v)))
                .collect(),
        ),
    }
}

/// Fails if `value` could not be converted by [`json_to_prost_value`], without building the
/// converted value. Writers that store JSON as text call this so that nothing is stored that
/// reads back as an error.
pub fn check_json(value: &serde_json::Value) -> Result<(), JsonValueError> {
    match value {
        serde_json::Value::Number(n) => number_to_f64(n).map(|_| ()),
        serde_json::Value::Array(items) => items.iter().try_for_each(check_json),
        serde_json::Value::Object(map) => map.values().try_for_each(check_json),
        _ => Ok(()),
    }
}

fn number_to_f64(n: &serde_json::Number) -> Result<f64, JsonValueError> {
    if let Some(i) = n.as_i64() {
        check_exact(i128::from(i))?;
        return Ok(i as f64);
    }
    if let Some(u) = n.as_u64() {
        check_exact(i128::from(u))?;
        return Ok(u as f64);
    }
    n.as_f64()
        .ok_or_else(|| JsonValueError::NumberNotRepresentable(n.to_string()))
}

fn check_exact(n: i128) -> Result<(), JsonValueError> {
    if n.unsigned_abs() > MAX_EXACT_INTEGER as u128 {
        return Err(JsonValueError::IntegerNotExact(n));
    }
    Ok(())
}

fn f64_to_json(n: f64) -> serde_json::Value {
    if n.fract() == 0.0 && n.abs() <= MAX_EXACT_INTEGER as f64 {
        return serde_json::Value::from(n as i64);
    }
    serde_json::Number::from_f64(n)
        .map(serde_json::Value::Number)
        .unwrap_or(serde_json::Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn num(n: f64) -> prost_types::Value {
        prost_types::Value {
            kind: Some(Kind::NumberValue(n)),
        }
    }

    fn round_trip(value: serde_json::Value) -> serde_json::Value {
        prost_value_to_json(&json_to_prost_value(&value).unwrap())
    }

    #[test]
    fn non_finite_numbers_read_as_null() {
        for n in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(prost_value_to_json(&num(n)), json!(null));
        }
    }

    #[test]
    fn top_level_null_is_a_null_value() {
        let value = json_to_prost_value(&json!(null)).unwrap();
        assert_eq!(value.kind, Some(Kind::NullValue(0)));
        assert_eq!(prost_value_to_json(&value), json!(null));
    }

    #[test]
    fn nested_null_is_kept() {
        assert_eq!(
            round_trip(json!({"a": null, "b": [null]})),
            json!({"a": null, "b": [null]})
        );
    }

    #[test]
    fn top_level_arrays_and_scalars_round_trip() {
        for v in [
            json!([1, "x", null]),
            json!(7),
            json!("s"),
            json!(true),
            json!(1.5),
        ] {
            assert_eq!(round_trip(v.clone()), v);
        }
    }

    #[test]
    fn objects_with_any_keys_round_trip_unchanged() {
        for v in [
            json!({"__value__": 1}),
            json!({"__value__": null}),
            json!({"a": {"__value__": 1}, "b": [{"__value__": 2}]}),
        ] {
            assert_eq!(round_trip(v.clone()), v);
        }
    }

    #[test]
    fn integers_up_to_2_pow_53_are_exact() {
        let max = 1i64 << 53;
        assert_eq!(round_trip(json!({"n": max})), json!({"n": max}));
        assert_eq!(round_trip(json!({"n": -max})), json!({"n": -max}));
        assert_eq!(round_trip(json!({"n": -5})), json!({"n": -5}));
        assert_eq!(round_trip(json!({"n": 0})), json!({"n": 0}));
        assert_eq!(round_trip(json!(max as u64)), json!(max));
    }

    #[test]
    fn integers_beyond_2_pow_53_are_rejected() {
        let beyond = (1i64 << 53) + 1;
        assert_eq!(
            json_to_prost_value(&json!({"n": beyond})),
            Err(JsonValueError::IntegerNotExact(i128::from(beyond)))
        );
        assert_eq!(
            json_to_prost_value(&json!(-beyond)),
            Err(JsonValueError::IntegerNotExact(-i128::from(beyond)))
        );
        assert_eq!(
            json_to_prost_value(&json!({"n": i64::MAX})),
            Err(JsonValueError::IntegerNotExact(i128::from(i64::MAX)))
        );
        assert_eq!(
            json_to_prost_value(&json!({"n": i64::MIN})),
            Err(JsonValueError::IntegerNotExact(i128::from(i64::MIN)))
        );
        assert_eq!(
            json_to_prost_value(&json!([u64::MAX])),
            Err(JsonValueError::IntegerNotExact(i128::from(u64::MAX)))
        );
        assert_eq!(
            json_to_prost_value(&json!({"a": {"b": [i64::MAX]}})),
            Err(JsonValueError::IntegerNotExact(i128::from(i64::MAX)))
        );
    }

    #[test]
    fn check_json_applies_the_conversion_rule() {
        assert!(check_json(&json!({"a": [1, 2.5, "x", null, true], "b": {}})).is_ok());
        assert!(check_json(&json!(1u64 << 53)).is_ok());
        assert_eq!(
            check_json(&json!(i64::MAX)),
            Err(JsonValueError::IntegerNotExact(i128::from(i64::MAX)))
        );
        assert_eq!(
            check_json(&json!({"a": {"b": [u64::MAX]}})),
            Err(JsonValueError::IntegerNotExact(i128::from(u64::MAX)))
        );
    }

    #[test]
    fn error_display_names_the_value() {
        let err = json_to_prost_value(&json!(i64::MAX)).unwrap_err();
        assert!(err.to_string().contains(&i64::MAX.to_string()));
        let err = JsonValueError::NumberNotRepresentable("1e999".to_string());
        assert!(err.to_string().contains("1e999"));
    }

    #[test]
    fn floats_stay_floats() {
        assert_eq!(round_trip(json!({"x": 1.5})), json!({"x": 1.5}));
        assert_eq!(round_trip(json!({"x": -0.25})), json!({"x": -0.25}));
        assert_eq!(prost_value_to_json(&num(1e300)), json!(1e300));
        assert!(prost_value_to_json(&num(2.5)).is_f64());
    }

    #[test]
    fn whole_floats_read_as_integers() {
        let v = prost_value_to_json(&num(3.0));
        assert!(v.is_i64());
        assert_eq!(v, json!(3));
    }

    #[test]
    fn negative_zero_reads_as_integer_zero() {
        let v = prost_value_to_json(&num(-0.0));
        assert!(v.is_i64());
        assert_eq!(v, json!(0));
        assert_eq!(round_trip(json!(-0.0)), json!(0));
    }

    #[test]
    fn whole_floats_beyond_2_pow_53_stay_floats() {
        assert!(prost_value_to_json(&num(1e20)).is_f64());
    }

    #[test]
    fn empty_containers_round_trip() {
        assert_eq!(round_trip(json!({})), json!({}));
        assert_eq!(round_trip(json!([])), json!([]));
    }

    #[test]
    fn nested_lists_and_objects_round_trip() {
        let v = json!({"a": [1, {"b": [true, "x", null, 2.5]}], "c": {"d": {}}});
        assert_eq!(round_trip(v.clone()), v);
    }

    #[test]
    fn absent_kind_reads_as_null() {
        assert_eq!(
            prost_value_to_json(&prost_types::Value { kind: None }),
            json!(null)
        );
        let s = prost_types::Value {
            kind: Some(Kind::StructValue(prost_types::Struct {
                fields: BTreeMap::from([("a".to_string(), prost_types::Value { kind: None })]),
            })),
        };
        assert_eq!(prost_value_to_json(&s), json!({"a": null}));
    }
}
