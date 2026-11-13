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

//! Configuration for Matrix-Vector MPI Example

use serde::Deserialize;

/// Matrix-Vector MPI Configuration
#[derive(Debug, Clone, Deserialize)]
pub struct MatrixVectorConfig {
    /// Number of matrix rows
    #[serde(default = "default_num_rows")]
    pub num_rows: usize,
    /// Number of matrix columns
    #[serde(default = "default_num_cols")]
    pub num_cols: usize,
    /// Number of worker actors (shards)
    #[serde(default = "default_num_workers")]
    pub num_workers: usize,
}

impl Default for MatrixVectorConfig {
    fn default() -> Self {
        Self {
            num_rows: default_num_rows(),
            num_cols: default_num_cols(),
            num_workers: default_num_workers(),
        }
    }
}

impl MatrixVectorConfig {
    /// Reject sizes that cannot be decomposed row-wise across the workers.
    pub fn validate(&self) -> Result<(), String> {
        if self.num_workers == 0 {
            return Err("num_workers must be at least 1".to_string());
        }
        if self.num_cols == 0 {
            return Err("num_cols must be at least 1".to_string());
        }
        if self.num_rows < self.num_workers {
            return Err(format!(
                "num_rows ({}) must be at least num_workers ({})",
                self.num_rows, self.num_workers
            ));
        }
        Ok(())
    }
}

fn default_num_rows() -> usize { 2000 }
fn default_num_cols() -> usize { 2000 }
fn default_num_workers() -> usize { 4 }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_matches_serde_defaults() {
        let config = MatrixVectorConfig::default();
        assert_eq!((config.num_rows, config.num_cols, config.num_workers), (2000, 2000, 4));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_undecomposable_sizes() {
        let config = MatrixVectorConfig { num_rows: 3, num_cols: 4, num_workers: 4 };
        assert!(config.validate().is_err());
        let config = MatrixVectorConfig { num_rows: 8, num_cols: 4, num_workers: 0 };
        assert!(config.validate().is_err());
        let config = MatrixVectorConfig { num_rows: 8, num_cols: 0, num_workers: 2 };
        assert!(config.validate().is_err());
    }
}
