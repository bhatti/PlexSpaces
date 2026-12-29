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

//! Parsing and validation of the durability facet's JSON configuration.
//!
//! Why separate: configuration arrives as untyped JSON from actor specs, so every key is
//! validated here once and turned into the proto [`DurabilityConfig`] the rest of the facet
//! uses. Invalid values fail activation instead of being silently replaced by defaults.

use crate::{CheckpointConfig, CompressionType, DurabilityConfig, JournalMode};
use plexspaces_proto::prost_types;
use serde_json::Value;
use std::collections::HashMap;

/// Default journal entries between checkpoints.
const DEFAULT_CHECKPOINT_INTERVAL: u64 = 100;

/// Default number of checkpoints kept.
const DEFAULT_RETENTION_COUNT: u32 = 2;

/// Reads an optional non-negative integer key.
fn unsigned(config: &Value, key: &str) -> Result<Option<u64>, String> {
    match config.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a non-negative integer, got {value}")),
    }
}

/// Reads an optional unsigned integer key that must fit in `u32`.
fn unsigned_32(config: &Value, key: &str) -> Result<Option<u32>, String> {
    unsigned(config, key)?
        .map(|value| u32::try_from(value).map_err(|_| format!("'{key}' is too large: {value}")))
        .transpose()
}

/// Reads an optional boolean key.
fn flag(config: &Value, key: &str) -> Result<Option<bool>, String> {
    match config.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a boolean, got {value}")),
    }
}

/// Validates the compression value and that this build can perform it.
fn compression(config: &Value) -> Result<i32, String> {
    let Some(value) = unsigned_32(config, "compression")? else {
        return Ok(CompressionType::CompressionTypeNone as i32);
    };
    let kind = i32::try_from(value)
        .ok()
        .and_then(|v| CompressionType::try_from(v).ok())
        .ok_or_else(|| format!("'compression' is not a CompressionType value: {value}"))?;
    match kind {
        CompressionType::CompressionTypeZstd if !cfg!(feature = "compression-zstd") => {
            Err("'compression' is zstd but the 'compression-zstd' feature is not enabled".into())
        }
        CompressionType::CompressionTypeSnappy if !cfg!(feature = "compression-snappy") => Err(
            "'compression' is snappy but the 'compression-snappy' feature is not enabled".into(),
        ),
        _ => Ok(kind as i32),
    }
}

/// Reads the `journal` key: `"all"` (default) or `"on_change"`.
fn journal_mode(config: &Value) -> Result<i32, String> {
    match config.get("journal") {
        None | Some(Value::Null) => Ok(JournalMode::JournalModeAll as i32),
        Some(Value::String(mode)) if mode == "all" => Ok(JournalMode::JournalModeAll as i32),
        Some(Value::String(mode)) if mode == "on_change" => Ok(JournalMode::JournalModeOnChange as i32),
        Some(other) => Err(format!(
            "'journal' must be \"all\" or \"on_change\", got {other}"
        )),
    }
}

/// Parses the facet's JSON config into a [`DurabilityConfig`], applying defaults for absent
/// keys and rejecting invalid ones.
pub(super) fn parse_config(config: &Value) -> Result<DurabilityConfig, String> {
    let state_schema_version = unsigned_32(config, "state_schema_version")?.unwrap_or(1);
    if state_schema_version == 0 {
        return Err("'state_schema_version' starts at 1".to_string());
    }
    let checkpoint_timeout = unsigned(config, "checkpoint_timeout_secs")?
        .map(|seconds| {
            i64::try_from(seconds)
                .map(|seconds| prost_types::Duration { seconds, nanos: 0 })
                .map_err(|_| format!("'checkpoint_timeout_secs' is too large: {seconds}"))
        })
        .transpose()?;

    Ok(DurabilityConfig {
        checkpoint_interval: unsigned(config, "checkpoint_interval")?
            .unwrap_or(DEFAULT_CHECKPOINT_INTERVAL),
        checkpoint_timeout,
        replay_on_activation: flag(config, "replay_on_activation")?.unwrap_or(true),
        cache_side_effects: flag(config, "cache_side_effects")?.unwrap_or(true),
        compression: compression(config)?,
        state_schema_version,
        checkpoint_retention_count: unsigned_32(config, "checkpoint_retention_count")?
            .unwrap_or(DEFAULT_RETENTION_COUNT),
        auto_truncate: flag(config, "auto_truncate")?.unwrap_or(false),
        journal_mode: journal_mode(config)?,
    })
}

/// The checkpoint manager configuration derived from the facet configuration.
pub(super) fn checkpoint_config(config: &DurabilityConfig) -> CheckpointConfig {
    CheckpointConfig {
        enabled: config.checkpoint_interval > 0 || config.checkpoint_timeout.is_some(),
        entry_interval: config.checkpoint_interval,
        time_interval: config.checkpoint_timeout.clone(),
        compression: config.compression,
        retention_count: config.checkpoint_retention_count,
        auto_truncate: config.auto_truncate,
        async_checkpointing: false,
        metadata: HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_config_uses_defaults() {
        let config = parse_config(&json!({})).unwrap();
        assert_eq!(config.checkpoint_interval, 100);
        assert!(config.checkpoint_timeout.is_none());
        assert!(config.replay_on_activation);
        assert!(config.cache_side_effects);
        assert_eq!(
            config.compression,
            CompressionType::CompressionTypeNone as i32
        );
        assert_eq!(config.state_schema_version, 1);
        assert_eq!(config.checkpoint_retention_count, 2);
        assert!(!config.auto_truncate);
    }

    #[test]
    fn every_key_is_parsed() {
        let config = parse_config(&json!({
            "checkpoint_interval": 7,
            "checkpoint_timeout_secs": 30,
            "replay_on_activation": false,
            "cache_side_effects": false,
            "state_schema_version": 3,
            "checkpoint_retention_count": 5,
            "auto_truncate": true,
        }))
        .unwrap();
        assert_eq!(config.checkpoint_interval, 7);
        assert_eq!(config.checkpoint_timeout.unwrap().seconds, 30);
        assert!(!config.replay_on_activation);
        assert!(!config.cache_side_effects);
        assert_eq!(config.state_schema_version, 3);
        assert_eq!(config.checkpoint_retention_count, 5);
        assert!(config.auto_truncate);
    }

    #[test]
    fn invalid_values_are_rejected() {
        for (config, reason) in [
            (
                json!({"checkpoint_interval": -1}),
                "'checkpoint_interval' must be a non-negative",
            ),
            (
                json!({"checkpoint_interval": "100"}),
                "'checkpoint_interval' must be a non-negative",
            ),
            (
                json!({"checkpoint_timeout_secs": -5}),
                "'checkpoint_timeout_secs' must be a non-negative",
            ),
            (
                json!({"replay_on_activation": "yes"}),
                "'replay_on_activation' must be a boolean",
            ),
            (
                json!({"cache_side_effects": 1}),
                "'cache_side_effects' must be a boolean",
            ),
            (
                json!({"auto_truncate": "true"}),
                "'auto_truncate' must be a boolean",
            ),
            (
                json!({"state_schema_version": 0}),
                "'state_schema_version' starts at 1",
            ),
            (
                json!({"state_schema_version": -1}),
                "'state_schema_version' must be a non-negative",
            ),
            (
                json!({"state_schema_version": 4_294_967_296_u64}),
                "'state_schema_version' is too large",
            ),
            (
                json!({"checkpoint_retention_count": -2}),
                "'checkpoint_retention_count' must be a non-negative",
            ),
            (
                json!({"compression": 99}),
                "'compression' is not a CompressionType value: 99",
            ),
            (
                json!({"compression": -1}),
                "'compression' must be a non-negative",
            ),
        ] {
            let error = parse_config(&config).expect_err(&format!("accepted {config}"));
            assert!(error.contains(reason), "{config}: {error}");
        }
    }

    #[test]
    fn compression_requires_its_feature() {
        let zstd =
            parse_config(&json!({"compression": CompressionType::CompressionTypeZstd as i32}));
        assert_eq!(zstd.is_ok(), cfg!(feature = "compression-zstd"));
        let snappy =
            parse_config(&json!({"compression": CompressionType::CompressionTypeSnappy as i32}));
        assert_eq!(snappy.is_ok(), cfg!(feature = "compression-snappy"));
    }

    #[test]
    fn checkpoint_config_follows_the_facet_config() {
        let disabled =
            checkpoint_config(&parse_config(&json!({"checkpoint_interval": 0})).unwrap());
        assert!(!disabled.enabled);

        let timed = checkpoint_config(
            &parse_config(&json!({"checkpoint_interval": 0, "checkpoint_timeout_secs": 9}))
                .unwrap(),
        );
        assert!(timed.enabled);
        assert_eq!(timed.time_interval.unwrap().seconds, 9);

        let config = checkpoint_config(
            &parse_config(&json!({"checkpoint_retention_count": 4, "auto_truncate": true}))
                .unwrap(),
        );
        assert_eq!(config.retention_count, 4);
        assert!(config.auto_truncate);
    }
}
