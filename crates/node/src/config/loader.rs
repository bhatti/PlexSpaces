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

//! Config Loader with Environment Variable Precedence and Security Validation
//!
//! ## Purpose
//! Loads ReleaseSpec from YAML files with:
//! - Environment variable substitution (${VAR_NAME} or ${VAR_NAME:-default})
//! - Environment variable precedence over file config
//! - Security validation (secrets must be in env vars, not config files)
//!
//! ## Design Principles
//! 1. **Env Var Precedence**: Environment variables override file config
//! 2. **Security First**: Secrets must be in env vars, validated at load time
//! 3. **Flexible**: Supports defaults in env var syntax
//! 4. **Production-Ready**: Comprehensive error handling and validation

use plexspaces_proto::node::v1::ReleaseSpec;
use regex::Regex;
use std::env;
use thiserror::Error;

use super::convert::convert_yaml_to_proto;
use super::yaml::ReleaseYaml;

/// Config loader errors
#[derive(Debug, Error)]
pub enum ConfigLoaderError {
    /// File I/O error
    #[error("Failed to read config file '{path}': {source}")]
    IoError {
        /// Path to the configuration file
        path: String,
        /// Underlying IO error
        source: std::io::Error,
    },
    /// YAML parsing error
    #[error("Failed to parse YAML at '{path}': {error}")]
    YamlError {
        /// Path to the YAML file
        path: String,
        /// YAML parse error details
        error: serde_yaml::Error,
    },
    /// Security validation error
    #[error("Security validation failed: {0}")]
    SecurityError(String),
    /// Environment variable substitution error
    #[error("Environment variable substitution failed: {0}")]
    EnvSubstitutionError(String),
}

impl ConfigLoaderError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::config::v1::ConfigErrorCode {
        use plexspaces_proto::config::v1::ConfigErrorCode;
        match self {
            ConfigLoaderError::IoError { .. } => ConfigErrorCode::ConfigErrorIo,
            ConfigLoaderError::YamlError { .. } => ConfigErrorCode::ConfigErrorParse,
            ConfigLoaderError::SecurityError(_) => ConfigErrorCode::ConfigErrorSecurity,
            ConfigLoaderError::EnvSubstitutionError(_) => {
                ConfigErrorCode::ConfigErrorEnvSubstitution
            }
        }
    }
}

/// Config loader with environment variable precedence and security validation
pub struct ConfigLoader {
    /// Whether to validate security (default: true)
    validate_security: bool,
}

impl ConfigLoader {
    /// Create a new config loader
    pub fn new() -> Self {
        Self {
            validate_security: true,
        }
    }

    /// Create a config loader with security validation disabled (for testing)
    pub fn without_security_validation() -> Self {
        Self {
            validate_security: false,
        }
    }

    /// Load ReleaseSpec from YAML file with environment variable substitution
    ///
    /// ## Arguments
    /// * `path` - Path to YAML config file
    ///
    /// ## Returns
    /// Parsed ReleaseSpec with env vars substituted
    ///
    /// ## Errors
    /// - `ConfigLoaderError::IoError` if file cannot be read
    /// - `ConfigLoaderError::YamlError` if YAML parsing fails
    /// - `ConfigLoaderError::SecurityError` if security validation fails
    pub async fn load_release_spec(&self, path: &str) -> Result<ReleaseSpec, ConfigLoaderError> {
        // Read file
        let content =
            tokio::fs::read_to_string(path)
                .await
                .map_err(|e| ConfigLoaderError::IoError {
                    path: path.to_string(),
                    source: e,
                })?;

        // Validate security in original YAML content (before substitution)
        // This ensures we catch hardcoded secrets in the config file
        if self.validate_security {
            self.validate_security_in_yaml(&content)?;
        }

        // Substitute environment variables
        let substituted = self.substitute_env_vars(&content)?;

        // Parse YAML into intermediate representation
        let yaml_release: ReleaseYaml =
            serde_yaml::from_str(&substituted).map_err(|e| ConfigLoaderError::YamlError {
                path: path.to_string(),
                error: e,
            })?;

        // Convert to proto ReleaseSpec
        let spec =
            convert_yaml_to_proto(yaml_release).map_err(ConfigLoaderError::EnvSubstitutionError)?;

        Ok(spec)
    }

    /// Substitute environment variables in YAML content
    ///
    /// Supports:
    /// - `${VAR_NAME}` - Required env var
    /// - `${VAR_NAME:-default}` - Optional env var with default
    fn substitute_env_vars(&self, content: &str) -> Result<String, ConfigLoaderError> {
        // Regex to match ${VAR_NAME} or ${VAR_NAME:-default}
        static ENV_REFERENCE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let re = ENV_REFERENCE
            .get_or_init(|| Regex::new(r"\$\{([^}:]+)(?::-([^}]+))?\}").expect("constant pattern"));

        let mut result = content.to_string();
        let mut replacements = Vec::new();

        for cap in re.captures_iter(content) {
            let var_name = cap.get(1).unwrap().as_str();
            let default = cap.get(2).map(|m| m.as_str());

            let value = if let Ok(env_value) = env::var(var_name) {
                env_value
            } else if let Some(default_value) = default {
                default_value.to_string()
            } else {
                return Err(ConfigLoaderError::EnvSubstitutionError(format!(
                    "Environment variable '{}' is not set and no default provided",
                    var_name
                )));
            };

            let full_match = cap.get(0).unwrap().as_str();
            replacements.push((full_match.to_string(), value));
        }

        // Apply replacements
        for (pattern, replacement) in replacements {
            result = result.replace(&pattern, &replacement);
        }

        Ok(result)
    }

    /// Validate security configuration in YAML content (before substitution)
    ///
    /// Ensures secrets are not hardcoded in config files.
    /// Checks the original YAML content for hardcoded secrets.
    fn validate_security_in_yaml(&self, content: &str) -> Result<(), ConfigLoaderError> {
        // Parse YAML to check for hardcoded secrets
        // We'll do a simple string check for common secret patterns
        static HARDCODED_SECRET: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let re = HARDCODED_SECRET.get_or_init(|| {
            Regex::new(r#"(?i)(secret|password|key|token)\s*:\s*["']([^"']+)["']"#)
                .expect("constant pattern")
        });

        for cap in re.captures_iter(content) {
            let field_name = cap.get(1).unwrap().as_str().to_lowercase();
            let value = cap.get(2).unwrap().as_str();

            // Skip if it's an env var reference
            if value.starts_with("${") && value.ends_with("}") {
                continue;
            }

            // Check if it looks like a hardcoded secret (not empty, not a path, not a URL)
            if !value.is_empty()
                && !value.starts_with("/")
                && !value.starts_with("http://")
                && !value.starts_with("https://")
                && value.len() > 5
            // Likely a secret if longer than 5 chars
            {
                // Check if it's in the security section
                if content.contains("security:")
                    || content.contains("jwt_config:")
                    || content.contains("authn_config:")
                {
                    return Err(ConfigLoaderError::SecurityError(
                        format!("Hardcoded {} found in security configuration. Use environment variable reference (e.g., ${{{}}}) instead.", 
                            field_name, field_name.to_uppercase())
                    ));
                }
            }
        }

        Ok(())
    }
}

impl Default for ConfigLoader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checked-in release configs must start on a machine that has none of the optional API
    /// keys: every link that names a credential variable is marked `optional_credential`.
    #[test]
    fn the_checked_in_release_configs_start_without_any_api_key() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for name in ["release.yaml", "release-auth.yaml"] {
            let text = std::fs::read_to_string(root.join(name)).expect(name);
            let release: ReleaseYaml = serde_yaml::from_str(&text).expect(name);
            let links = release.runtime.service_links;
            assert!(!links.is_empty(), "{name}: no service links found, the test reads nothing");
            for link in links {
                let needs_credential =
                    link.api_key_env_var.is_some() || link.bearer_token_env_var.is_some();
                assert!(
                    !needs_credential || link.optional_credential,
                    "{name}: link {} requires its credential variable at startup",
                    link.name
                );
            }
        }
    }

    #[test]
    fn test_substitute_env_vars_simple() {
        env::set_var("TEST_VAR", "test-value");
        let loader = ConfigLoader::new();
        let content = "value: ${TEST_VAR}";
        let result = loader.substitute_env_vars(content).unwrap();
        assert_eq!(result, "value: test-value");
        env::remove_var("TEST_VAR");
    }

    #[test]
    fn test_substitute_env_vars_with_default() {
        env::remove_var("MISSING_VAR");
        let loader = ConfigLoader::new();
        let content = "value: ${MISSING_VAR:-default-value}";
        let result = loader.substitute_env_vars(content).unwrap();
        assert_eq!(result, "value: default-value");
    }

    #[test]
    fn test_substitute_env_vars_missing_required() {
        env::remove_var("REQUIRED_VAR");
        let loader = ConfigLoader::new();
        let content = "value: ${REQUIRED_VAR}";
        let result = loader.substitute_env_vars(content);
        assert!(matches!(
            result,
            Err(ConfigLoaderError::EnvSubstitutionError(msg))
                if msg == "Environment variable 'REQUIRED_VAR' is not set and no default provided"
        ));
    }
}
