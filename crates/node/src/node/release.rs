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

//! Access to the node's `ReleaseSpec`: setting, loading from disk, and the values that other
//! startup steps read from it (shared database, runtime and security configuration).
//!
//! The release spec is the single source for those values because `config_manager::initialize`
//! has already applied environment overrides and defaults to it; no other module re-reads the
//! environment for them.

use super::definition::Node;
use super::error::NodeError;

impl Node {
    /// Sets the release spec; `start` then takes `NodeConfig` from `release_spec.node` instead of
    /// building defaults. Embedded applications call this before `start`.
    pub async fn set_release_spec(&self, release_spec: plexspaces_proto::node::v1::ReleaseSpec) {
        let mut spec = self.release_spec.write().await;
        *spec = Some(release_spec);
    }

    /// Get ReleaseSpec if set
    pub async fn get_release_spec(&self) -> Option<plexspaces_proto::node::v1::ReleaseSpec> {
        let spec = self.release_spec.read().await;
        spec.clone()
    }

    /// Release name, or `None` when no release spec is set.
    pub async fn release_name(&self) -> Option<String> {
        let spec = self.release_spec.read().await;
        spec.as_ref().map(|s| s.name.clone())
    }

    /// Release version, or `None` when no release spec is set.
    pub async fn release_version(&self) -> Option<String> {
        let spec = self.release_spec.read().await;
        spec.as_ref().map(|s| s.version.clone())
    }

    /// Loads the release spec from `PLEXSPACES_RELEASE_CONFIG_PATH`, else `release.yaml` in the
    /// current directory. `start` calls it when no spec was set; errors when the file is missing
    /// or invalid.
    pub(crate) async fn load_release_config(
        &self,
    ) -> Result<plexspaces_proto::node::v1::ReleaseSpec, NodeError> {
        use crate::config::loader::ConfigLoader;
        use plexspaces_common::config_manager::ENV_RELEASE_CONFIG_PATH;
        use std::env;

        if cfg!(test) && env::var(ENV_RELEASE_CONFIG_PATH).is_err() {
            return Err(NodeError::ConfigError(
                "Implicit release config auto-loading is disabled for test builds".to_string(),
            ));
        }

        // Check environment variable first
        let config_path = if let Ok(path) = env::var(ENV_RELEASE_CONFIG_PATH) {
            Some(path)
        } else if std::path::Path::new("release.yaml").exists() {
            Some("release.yaml".to_string())
        } else {
            None
        };

        if let Some(path) = config_path {
            let loader = ConfigLoader::new(); // Enable security validation by default
            let mut spec = loader.load_release_spec(&path).await.map_err(|e| {
                NodeError::ConfigError(format!(
                    "Failed to load release config from {}: {}",
                    path, e
                ))
            })?;
            // Apply env overrides and set defaults through config_manager
            plexspaces_common::config_manager::initialize(&mut spec);
            Ok(spec)
        } else {
            Err(NodeError::ConfigError(
                "No release config file found and PLEXSPACES_RELEASE_CONFIG_PATH not set"
                    .to_string(),
            ))
        }
    }

    /// Loads the release config when none was set explicitly; a missing config is not an error
    /// because the node then runs on its defaults.
    pub(super) async fn load_release_config_if_unset(&self) {
        let release_spec = self.release_spec.read().await;
        if release_spec.is_none() {
            drop(release_spec);
            // Try to load from file or env variable
            if let Ok(release_spec) = self.load_release_config().await {
                self.set_release_spec(release_spec).await;
                tracing::info!("Loaded release config from file or environment variable");
            } else if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!("No release config found, using defaults");
            }
        }
    }

    /// Registers RuntimeConfig and SecurityConfig of the release spec in the ServiceLocator.
    pub(super) async fn register_runtime_and_security_config(
        &self,
    ) -> Result<(), plexspaces_actor::ServiceInitError> {
        let release_spec = self.release_spec.read().await;
        if let Some(ref spec) = *release_spec {
            let locator = self.service_locator.clone();
            plexspaces_services::release_runtime_registration::register_runtime_and_security_from_release(
                locator,
                spec,
            )
            .await?;
        }
        Ok(())
    }

    /// Get the shared database URL from ReleaseSpec config
    ///
    /// This reads from the spec that was already initialized by config_manager::initialize(),
    /// which has applied env overrides and set defaults.
    ///
    /// All env var handling is centralized in config_manager::initialize().
    /// This function only reads from the already-initialized spec.
    pub(super) async fn get_shared_database_url(&self) -> Result<String, NodeError> {
        // Read from ReleaseSpec config (already initialized by config_manager with env overrides)
        if let Some(spec) = self.release_spec.read().await.as_ref() {
            if let Some(ref runtime) = spec.runtime {
                if let Some(ref db_config) = runtime.db {
                    if !db_config.connection_string.is_empty() {
                        tracing::info!(db_url = %plexspaces_common::config_manager::mask_db_url(&db_config.connection_string), "Using shared database from release config");
                        return Ok(plexspaces_services::scoped_shared_db(db_config)?.connection_string);
                    }
                }
            }
        }

        // Fallback default if spec not initialized (shouldn't happen in normal flow)
        let base_dir = plexspaces_common::config_manager::get_default_base_dir();
        let url = plexspaces_common::config_manager::default_shared_db_url(&base_dir);
        tracing::warn!(db_url = %plexspaces_common::config_manager::mask_db_url(&url), "Using fallback shared database (release config not available)");
        Ok(url)
    }

    /// Get the shared database config from ReleaseSpec config.
    ///
    /// This reads from the spec that was already initialized by config_manager::initialize(),
    /// which has applied env overrides and set defaults.
    pub(super) async fn get_shared_database_config(
        &self,
    ) -> Result<plexspaces_proto::storage::v1::SharedDbConfig, NodeError> {
        if let Some(spec) = self.release_spec.read().await.as_ref() {
            if let Some(ref runtime) = spec.runtime {
                if let Some(ref db_config) = runtime.db {
                    return Ok(plexspaces_services::scoped_shared_db(db_config)?);
                }
            }
        }

        Ok(plexspaces_proto::storage::v1::SharedDbConfig {
            connection_string: plexspaces_common::config_manager::default_shared_db_url(
                &plexspaces_common::config_manager::get_default_base_dir(),
            ),
            ..Default::default()
        })
    }
}
