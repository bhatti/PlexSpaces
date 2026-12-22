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

//! Loads an application config type from env vars, `release.toml`, or `Default`, in that order.
//! The first source that deserializes wins as a whole; sources are not merged field by field.

use serde::de::DeserializeOwned;
use std::env;
use std::fs;
use std::path::Path;
use toml;

/// Configuration loading error
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// IO error while reading configuration
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// TOML parse error in configuration file
    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),

    /// Environment variable error
    #[error("Environment variable error: {0}")]
    Env(String),

    /// No config file was found at any searched location.
    #[error("Config not found: {0}. Hint: Check that the file exists and the path is correct.")]
    NotFound(String),
}

impl ConfigError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::config::v1::ConfigErrorCode {
        use plexspaces_proto::config::v1::ConfigErrorCode;
        match self {
            ConfigError::Io(_) => ConfigErrorCode::ConfigErrorIo,
            ConfigError::Toml(_) => ConfigErrorCode::ConfigErrorParse,
            ConfigError::Env(_) => ConfigErrorCode::ConfigErrorEnv,
            ConfigError::NotFound(_) => ConfigErrorCode::ConfigErrorNotFound,
        }
    }
}

/// Configuration bootstrap helper
///
/// ## Usage
/// ```rust
/// use plexspaces_node::config::ConfigBootstrap;
/// use serde::Deserialize;
///
/// #[derive(Deserialize, Default)]
/// struct MyConfig {
///     port: u16,
///     host: String,
/// }
///
/// let config: MyConfig = ConfigBootstrap::load().unwrap_or_default();
/// ```
pub struct ConfigBootstrap;

impl ConfigBootstrap {
    /// Loads with precedence env, then `release.toml` (cwd or `APP_CONFIG_PATH`), then `Default`.
    pub fn load<T: DeserializeOwned + Default>() -> Result<T, ConfigError> {
        // Try environment variables first (12-factor app)
        if let Ok(config) = Self::load_from_env::<T>() {
            return Ok(config);
        }

        // Try release.toml
        if let Ok(config) = Self::load_from_release_toml::<T>() {
            return Ok(config);
        }

        // Fallback to defaults
        Ok(T::default())
    }

    /// Loads `release.toml`, looked up via `APP_CONFIG_PATH`, then `./release.toml`, then
    /// `../release.toml`. `NotFound` if none exists.
    pub fn load_from_release_toml<T: DeserializeOwned>() -> Result<T, ConfigError> {
        // Check APP_CONFIG_PATH first
        let config_path = env::var("APP_CONFIG_PATH").ok().or_else(|| {
            // Try current directory
            if Path::new("release.toml").exists() {
                Some("release.toml".to_string())
            } else if Path::new("../release.toml").exists() {
                Some("../release.toml".to_string())
            } else {
                None
            }
        });

        if let Some(path) = config_path {
            Self::load_from_file::<T>(&path)
        } else {
            Err(ConfigError::NotFound("release.toml not found".to_string()))
        }
    }

    /// Parses the TOML file at `path`.
    pub fn load_from_file<T: DeserializeOwned>(path: &str) -> Result<T, ConfigError> {
        let content = fs::read_to_string(path)?;
        let config: T = toml::from_str(&content)?;
        Ok(config)
    }

    /// Deserializes the whole process environment (no prefix) via the `config` crate.
    /// Names are lowercased and `__` separates nested keys (`DB__HOST` becomes `db.host`);
    /// values are parsed into numbers/bools and `,` splits lists.
    pub fn load_from_env<T: DeserializeOwned>() -> Result<T, ConfigError> {
        use config::{Config, Environment};

        // Build config from environment variables
        // Environment variables are automatically converted to config keys
        let config = Config::builder()
            .add_source(
                Environment::with_prefix("")
                    .separator("__") // Use __ for literal underscores
                    .try_parsing(true) // Try to parse values (numbers, booleans, etc.)
                    .list_separator(","), // Comma-separated lists
            )
            .build()
            .map_err(|e| ConfigError::Env(format!("Failed to load from environment: {}", e)))?;

        config
            .try_deserialize::<T>()
            .map_err(|e| ConfigError::Env(format!("Failed to deserialize config: {}", e)))
    }

    /// Like [`Self::load_from_env`] but only reads variables starting with `prefix` + `_`
    /// (`MY_APP` reads `MY_APP_PORT`).
    ///
    /// # Examples
    /// ```rust
    /// use plexspaces_node::config::{ConfigBootstrap, ConfigError};
    /// use serde::Deserialize;
    ///
    /// #[derive(Deserialize, Default)]
    /// struct MyConfig {
    ///     port: Option<u16>,
    ///     host: Option<String>,
    /// }
    ///
    /// // Load from MY_APP_PORT, MY_APP_HOST, etc.
    /// let config = ConfigBootstrap::load_from_env_with_prefix::<MyConfig>("MY_APP")?;
    /// # Ok::<(), ConfigError>(())
    /// ```
    pub fn load_from_env_with_prefix<T: DeserializeOwned>(prefix: &str) -> Result<T, ConfigError> {
        use config::{Config, Environment};

        let config = Config::builder()
            .add_source(
                Environment::with_prefix(prefix)
                    .prefix_separator("_")
                    .separator("__")
                    .try_parsing(true),
            )
            .build()
            .map_err(|e| {
                ConfigError::Env(format!(
                    "Failed to load from environment with prefix {}: {}",
                    prefix, e
                ))
            })?;

        config
            .try_deserialize::<T>()
            .map_err(|e| ConfigError::Env(format!("Failed to deserialize config: {}", e)))
    }

    /// Loads from `file_path`, then env if `use_env`, then `Default` if `use_defaults`.
    pub fn load_with_options<T: DeserializeOwned + Default>(
        file_path: Option<&str>,
        use_env: bool,
        use_defaults: bool,
    ) -> Result<T, ConfigError> {
        // 1. Try file if provided
        if let Some(path) = file_path {
            if let Ok(config) = Self::load_from_file::<T>(path) {
                return Ok(config);
            }
        }

        // 2. Try environment if enabled
        if use_env {
            if let Ok(config) = Self::load_from_env::<T>() {
                return Ok(config);
            }
        }

        // 3. Try release.toml
        if let Ok(config) = Self::load_from_release_toml::<T>() {
            return Ok(config);
        }

        // 4. Use defaults if enabled
        if use_defaults {
            Ok(T::default())
        } else {
            Err(ConfigError::NotFound(
                "No config found and defaults disabled".to_string(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, Default, PartialEq)]
    struct TestConfig {
        port: u16,
        host: String,
    }

    #[test]
    fn test_load_defaults() {
        let config: TestConfig = ConfigBootstrap::load().unwrap();
        assert_eq!(config, TestConfig::default());
    }

    #[test]
    fn test_load_from_file() {
        // Create temporary config file
        let temp_file = std::env::temp_dir().join("test_config.toml");
        fs::write(&temp_file, "port = 8080\nhost = \"localhost\"").unwrap();

        let config: TestConfig =
            ConfigBootstrap::load_from_file(temp_file.to_str().unwrap()).unwrap();

        assert_eq!(config.port, 8080);
        assert_eq!(config.host, "localhost");

        // Cleanup
        fs::remove_file(&temp_file).ok();
    }

    #[test]
    fn test_load_from_env_with_prefix_uses_single_underscore_after_prefix() {
        std::env::set_var("BOOTSTRAP_PREFIX_TEST_PORT", "9090");
        std::env::set_var("BOOTSTRAP_PREFIX_TEST_HOST", "example.org");

        let config: TestConfig =
            ConfigBootstrap::load_from_env_with_prefix("BOOTSTRAP_PREFIX_TEST").unwrap();

        assert_eq!(config.port, 9090);
        assert_eq!(config.host, "example.org");
    }
}
