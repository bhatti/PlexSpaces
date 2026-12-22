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

//! Extension traits for proto-generated config types

use crate::BlobError;
use plexspaces_proto::storage::v1::BlobConfig;
use std::env;
use std::time::Duration;

/// Period between expired-blob sweeps when the config leaves it at 0.
const DEFAULT_EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// Spread of each sweep delay, in percent of the interval, when unset.
const DEFAULT_EXPIRY_SWEEP_JITTER_PERCENT: u32 = 10;
/// Blobs per sweep batch when the config leaves it at 0.
const DEFAULT_EXPIRY_SWEEP_BATCH: i64 = 500;

/// Extension trait for BlobConfig to add helper methods
pub trait BlobConfigExt {
    /// Validate configuration
    fn validate(&self) -> Result<(), BlobError>;

    /// Get access key ID (from config or env)
    fn get_access_key_id(&self) -> Option<String>;

    /// Get secret access key (from config or env)
    fn get_secret_access_key(&self) -> Option<String>;

    /// Period between expired-blob sweeps, the default when unset.
    fn expiry_sweep_interval(&self) -> Duration;

    /// Most blobs one sweep batch reclaims, the default when unset.
    fn expiry_sweep_batch(&self) -> i64;

    /// Spread of each sweep delay in percent of the interval (unset is 10, 0 is none).
    fn expiry_sweep_jitter(&self) -> u32;

    /// The delay before the next sweep: the interval moved by up to the jitter either way.
    /// `unit` is a uniform random number in `[0, 1)`; it is a parameter so the spread is
    /// testable without a random source.
    fn expiry_sweep_delay(&self, unit: f64) -> Duration {
        // Clamped: a spread above 100% would make the factor negative and panic `mul_f64`.
        let spread = f64::from(self.expiry_sweep_jitter().min(100)) / 100.0;
        self.expiry_sweep_interval()
            .mul_f64(1.0 + spread * (2.0 * unit.clamp(0.0, 1.0) - 1.0))
    }
}

impl BlobConfigExt for BlobConfig {
    fn validate(&self) -> Result<(), BlobError> {
        match self.backend.as_str() {
            "s3" | "embedded" | "gcp" | "azure" | "local" => {}
            _ => {
                return Err(BlobError::ConfigError(format!(
                    "Invalid backend: {}",
                    self.backend
                )))
            }
        }

        if self.bucket.is_empty() && self.backend != "local" && self.backend != "embedded" {
            return Err(BlobError::ConfigError("bucket is required".to_string()));
        }

        if self.backend == "s3" && self.region.is_empty() {
            return Err(BlobError::ConfigError(
                "region is required for S3 backend".to_string(),
            ));
        }

        if self.expiry_sweep_jitter() > 100 {
            return Err(BlobError::ConfigError(format!(
                "expiry_sweep_jitter_percent must be at most 100, got {}",
                self.expiry_sweep_jitter()
            )));
        }

        Ok(())
    }

    fn expiry_sweep_interval(&self) -> Duration {
        match self.expiry_sweep_interval_seconds {
            0 => DEFAULT_EXPIRY_SWEEP_INTERVAL,
            seconds => Duration::from_secs(u64::from(seconds)),
        }
    }

    fn expiry_sweep_jitter(&self) -> u32 {
        self.expiry_sweep_jitter_percent
            .unwrap_or(DEFAULT_EXPIRY_SWEEP_JITTER_PERCENT)
    }

    fn expiry_sweep_batch(&self) -> i64 {
        match self.expiry_sweep_batch_size {
            0 => DEFAULT_EXPIRY_SWEEP_BATCH,
            size => i64::from(size),
        }
    }

    fn get_access_key_id(&self) -> Option<String> {
        if !self.access_key_id.is_empty() {
            Some(self.access_key_id.clone())
        } else {
            env::var("BLOB_ACCESS_KEY_ID")
                .or_else(|_| env::var("AWS_ACCESS_KEY_ID"))
                .ok()
        }
    }

    fn get_secret_access_key(&self) -> Option<String> {
        if !self.secret_access_key.is_empty() {
            Some(self.secret_access_key.clone())
        } else {
            env::var("BLOB_SECRET_ACCESS_KEY")
                .or_else(|_| env::var("AWS_SECRET_ACCESS_KEY"))
                .ok()
        }
    }
}
