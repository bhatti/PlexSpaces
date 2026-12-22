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

//! Node, security and runtime configuration held by the locator.

use super::ServiceLocatorImpl;

impl ServiceLocatorImpl {
    /// Register NodeConfig for accessing node_id, cluster_name, auth settings
    /// Call once, during node initialization.
    pub async fn register_node_config(&self, config: plexspaces_proto::node::v1::NodeConfig) {
        let mut node_config = self.node_config.lock().await;
        *node_config = Some(config);
    }

    /// Get NodeConfig (for accessing node_id, cluster_name, auth settings)
    pub async fn get_node_config(&self) -> Option<plexspaces_proto::node::v1::NodeConfig> {
        let node_config = self.node_config.lock().await;
        node_config.clone()
    }

    /// Get Node ID from NodeConfig
    pub async fn get_node_id(&self) -> Option<String> {
        let node_config = self.node_config.lock().await;
        node_config.as_ref().map(|config| config.id.clone())
    }

    /// Returns true if auth is disabled.
    ///
    /// Once the node has frozen its startup snapshot ([`Self::freeze_auth_disabled`]) this is
    /// that snapshot and nothing else, so a handler can never disagree with the gRPC layer
    /// about whether a request was authenticated. Before the snapshot (node assembly, tests
    /// that never start a node) it is read live: PLEXSPACES_DISABLE_AUTH or
    /// `SecurityConfig.disable_auth`, with auth enabled by default when neither is set.
    pub async fn is_auth_disabled(&self) -> bool {
        if let Some(frozen) = self.auth_disabled_snapshot.get() {
            return *frozen;
        }
        self.read_auth_disabled().await
    }

    /// Records the node's authentication switch for the rest of its life.
    ///
    /// Called once by `Node::start` after the final security config is registered. Idempotent
    /// for the same value.
    ///
    /// # Errors
    /// The value already frozen, when it differs: the switch is never allowed to flip.
    pub fn freeze_auth_disabled(&self, auth_disabled: bool) -> Result<(), bool> {
        match self.auth_disabled_snapshot.set(auth_disabled) {
            Ok(()) => Ok(()),
            Err(_) if self.auth_disabled_snapshot.get() == Some(&auth_disabled) => Ok(()),
            Err(_) => Err(self.auth_disabled_snapshot.get().copied().unwrap_or(false)),
        }
    }

    /// The live, unfrozen reading behind [`Self::is_auth_disabled`].
    async fn read_auth_disabled(&self) -> bool {
        // Check env variable first (for testing)
        if let Ok(env_value) = std::env::var("PLEXSPACES_DISABLE_AUTH") {
            if env_value == "1"
                || env_value.eq_ignore_ascii_case("true")
                || env_value.eq_ignore_ascii_case("yes")
            {
                return true;
            }
        }

        let runtime_config = self.runtime_config.lock().await;
        match runtime_config
            .as_ref()
            .and_then(|runtime| runtime.security.as_ref())
        {
            Some(security) => security.disable_auth,
            None => false, // Auth enabled by default if no config
        }
    }

    /// Get RuntimeConfig (for accessing wasm_apps_directory, save_wasm_apps, etc.)
    pub async fn get_runtime_config(&self) -> Option<plexspaces_proto::node::v1::RuntimeConfig> {
        let runtime_config = self.runtime_config.lock().await;
        runtime_config.clone()
    }

    /// Registers the runtime config (wasm_apps_directory, save_wasm_apps, ...). Replaces the
    /// whole config, including its `security` section.
    pub async fn register_runtime_config(&self, config: plexspaces_proto::node::v1::RuntimeConfig) {
        let mut runtime_config = self.runtime_config.lock().await;
        *runtime_config = Some(config);
    }

    /// Validates the security config and stores it as `RuntimeConfig.security` (the one place
    /// security settings live), creating a default runtime config if none is registered.
    ///
    /// # Errors
    /// [`ServiceInitError::ConfigInvalid`] if auth is enabled but required keys/secrets are
    /// missing; the stored config is left untouched.
    pub async fn register_security_config(
        &self,
        config: plexspaces_proto::node::v1::SecurityConfig,
    ) -> Result<(), plexspaces_actor::ServiceInitError> {
        use plexspaces_common::security_validator::validate_security_config;
        if let Err(e) = validate_security_config(&config).await {
            tracing::error!(error = %e, "Security configuration validation failed");
            return Err(plexspaces_actor::ServiceInitError::ConfigInvalid(format!(
                "Security configuration validation failed: {e}"
            )));
        }

        let mut runtime_config = self.runtime_config.lock().await;
        runtime_config.get_or_insert_with(Default::default).security = Some(config);
        Ok(())
    }
}
