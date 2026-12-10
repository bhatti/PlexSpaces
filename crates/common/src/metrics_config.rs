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

//! Validation for `RuntimeConfig.metrics` (histogram quantiles).
//!
//! The metrics recorder and the release-file loader both need the same rules, so they live
//! here rather than in either consumer.

use plexspaces_proto::node::v1::MetricsConfig;

/// Rejects quantiles that are non-finite, outside `0.0..=1.0`, or repeated (duplicates render
/// as duplicate Prometheus series).
///
/// # Errors
///
/// Returns an error message naming the offending value.
pub fn validate_metrics_quantiles(quantiles: &[f64]) -> Result<(), String> {
    for (i, q) in quantiles.iter().enumerate() {
        if !(0.0..=1.0).contains(q) {
            return Err(format!(
                "runtime.metrics.quantiles: {q} is outside 0.0..=1.0"
            ));
        }
        if quantiles[..i].contains(q) {
            return Err(format!("runtime.metrics.quantiles: {q} is repeated"));
        }
    }
    Ok(())
}

/// Converts configured histogram quantiles; empty means "use the recorder defaults".
///
/// # Errors
///
/// See [`validate_metrics_quantiles`].
pub fn convert_metrics_quantiles(quantiles: Vec<f64>) -> Result<Option<MetricsConfig>, String> {
    if quantiles.is_empty() {
        return Ok(None);
    }
    validate_metrics_quantiles(&quantiles)?;
    Ok(Some(MetricsConfig { quantiles }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_quantiles_mean_defaults() {
        assert_eq!(convert_metrics_quantiles(vec![]).unwrap(), None);
    }

    #[test]
    fn valid_quantiles_are_kept_in_order() {
        let config = convert_metrics_quantiles(vec![0.5, 0.99, 1.0, 0.0])
            .unwrap()
            .unwrap();
        assert_eq!(config.quantiles, vec![0.5, 0.99, 1.0, 0.0]);
    }

    #[test]
    fn out_of_range_is_rejected() {
        for bad in [1.5, -0.1] {
            let err = convert_metrics_quantiles(vec![bad]).unwrap_err();
            assert!(err.contains("runtime.metrics.quantiles"), "{err}");
        }
    }

    #[test]
    fn duplicates_are_rejected() {
        let err = convert_metrics_quantiles(vec![0.5, 0.5]).unwrap_err();
        assert!(err.contains("repeated"), "{err}");
    }

    #[test]
    fn non_finite_is_rejected() {
        assert_eq!(
            validate_metrics_quantiles(&[f64::NAN]).unwrap_err(),
            "runtime.metrics.quantiles: NaN is outside 0.0..=1.0"
        );
        assert_eq!(
            validate_metrics_quantiles(&[f64::INFINITY]).unwrap_err(),
            "runtime.metrics.quantiles: inf is outside 0.0..=1.0"
        );
    }
}
