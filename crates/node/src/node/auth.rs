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

//! Authentication setup and startup validation of a node.
//!
//! Startup refuses to serve with an unsafe authentication setup, and the node token source
//! must be installed before the first outbound call; both are decided here, in one place,
//! so `Node::start` cannot reorder or skip them.

use super::definition::Node;
use super::error::NodeError;
use plexspaces_actor::ServiceLocator as _;
use plexspaces_grpc_middleware::JwtKeyPair;
use std::sync::Arc;

/// Whether authentication is disabled, and the JWT key resolved for this node (if any).
pub(super) type AuthSnapshot = (bool, Option<Arc<JwtKeyPair>>);

impl Node {
    /// Resolves the authentication setup of the node and installs its node credentials.
    ///
    /// With authentication enabled the node needs one persistent JWT key (shared by token
    /// signing and verification), a safe transport for the node token, and the token source
    /// installed on the connection manager *before* the first outbound call.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when authentication is enabled and: no persistent JWT key is
    /// configured; or the node has seed nodes, its connections to them are not TLS and
    /// `allow_insecure_node_transport` is not set. Also when authentication is disabled while
    /// the node listens on a non-loopback address and
    /// `allow_unauthenticated_public_bind` is not set.
    pub(super) async fn bootstrap_node_auth(&self) -> Result<AuthSnapshot, NodeError> {
        let (auth_disabled, jwt_key_pair) = self.resolve_auth_snapshot().await?;
        // From here on every consumer reads this value, never the environment or the (mutable)
        // security config again, so the gRPC layer and the handlers cannot disagree.
        self.service_locator
            .freeze_auth_disabled(auth_disabled)
            .map_err(|frozen| {
                NodeError::ConfigError(format!(
                    "authentication was already frozen as disabled={frozen} for this node"
                ))
            })?;
        if auth_disabled {
            self.check_unauthenticated_bind().await?;
            return Ok((true, jwt_key_pair));
        }
        let key_pair = jwt_key_pair.clone().ok_or_else(|| {
            NodeError::ConfigError("authentication is enabled but no JWT key resolved".to_string())
        })?;
        self.install_node_token_source(key_pair).await?;
        Ok((false, jwt_key_pair))
    }

    /// Reads the authentication switch and the persistent JWT key from the configuration.
    async fn resolve_auth_snapshot(&self) -> Result<AuthSnapshot, NodeError> {
        // A key error with authentication off is already logged by the resolver; the node starts.
        plexspaces_grpc_middleware::resolve_auth_snapshot(
            self.service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator + Send + Sync>
        )
        .await
        .map(|resolved| (resolved.auth_disabled, resolved.key_pair))
        .map_err(|e| {
            NodeError::ConfigError(format!(
                "authentication is enabled but no persistent JWT key is usable: {e}. \
                 Set PLEXSPACES_JWT_PRIVATE_KEY_FILE (or jwt.private_key_file / private_key_pem), \
                 or PLEXSPACES_DISABLE_AUTH=1 for local testing."
            ))
        })
    }

    /// With authentication disabled every caller is served as a tenant admin, so a node that
    /// listens beyond its own host must have been told explicitly that this is intended.
    ///
    /// A loopback bind is reachable only from this host and always passes. Any other bind
    /// (`0.0.0.0`, `[::]`, a LAN or public address, or an address that does not parse) is
    /// refused unless `allow_unauthenticated_public_bind` is set, which logs a warning.
    async fn check_unauthenticated_bind(&self) -> Result<(), NodeError> {
        if bind_is_loopback(&self.config.listen_addr) {
            return Ok(());
        }
        let opted_in = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.security)
            .is_some_and(|c| c.allow_unauthenticated_public_bind);
        if !opted_in {
            return Err(NodeError::ConfigError(format!(
                "authentication is disabled but the node listens on {}, which is not a loopback \
                 address: anyone who can reach it would act as an administrator of every tenant. \
                 Enable authentication, bind a loopback address (127.0.0.1), or, for an isolated \
                 development network only, set allow_unauthenticated_public_bind: true in the \
                 security config.",
                self.config.listen_addr
            )));
        }
        tracing::warn!(
            listen_addr = %self.config.listen_addr,
            "AUTHENTICATION IS DISABLED on a non-loopback address (allow_unauthenticated_public_bind \
             is set): every caller that can reach this node is an administrator of every tenant. \
             Never use this outside an isolated development network."
        );
        Ok(())
    }

    /// Checks that the node token cannot travel in plaintext, then gives the connection manager
    /// the token minter and the seed nodes it may send the token to.
    ///
    /// A node without seed nodes is not required to have TLS or the plaintext opt-in: it dials
    /// no configured peer, so it never has a reason to send the token, and the connection
    /// manager's interceptor stays fail-closed (a call to a peer that is neither TLS nor a
    /// trusted seed is refused rather than sent without credentials).
    async fn install_node_token_source(&self, key_pair: Arc<JwtKeyPair>) -> Result<(), NodeError> {
        let connections = self
            .service_locator
            .get_grpc_connection_manager()
            .await
            .ok_or_else(|| {
                NodeError::ConfigError("GrpcConnectionManager is not initialized".into())
            })?;
        let allow_insecure = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.security)
            .is_some_and(|c| c.allow_insecure_node_transport);
        let seeds = plexspaces_grpc_middleware::cluster_seed_nodes(&*self.service_locator).await;
        if !connections.has_mtls() && !seeds.is_empty() {
            if !allow_insecure {
                return Err(NodeError::ConfigError(
                    "authentication is enabled but node-to-node connections are not TLS, so the \
                     node token would travel in plaintext. Configure inter-node TLS: set \
                     security.mtls.enable_mtls: true and name the CA certificate, certificate and \
                     key in the security config or in PLEXSPACES_MTLS_CA_CERT, \
                     PLEXSPACES_MTLS_SERVER_CERT, PLEXSPACES_MTLS_SERVER_KEY, \
                     or, for development and isolated test clusters only, set \
                     allow_insecure_node_transport: true in the security config."
                        .to_string(),
                ));
            }
            tracing::warn!(
                "allow_insecure_node_transport is set: the node token is sent over plaintext to \
                 the configured seed nodes only. Do not use this outside development."
            );
        }
        connections.enable_node_auth(
            Arc::new(plexspaces_grpc_middleware::NodeTokenMinter::new(
                key_pair,
                self.id.as_str(),
            )),
            allow_insecure,
        );
        for seed in &seeds {
            connections.trust_peer(&plexspaces_common::dialable_node_address(seed));
        }
        Ok(())
    }
}

/// Whether a `host:port` listen address is a loopback IP. A name or an address that does not
/// parse is not treated as loopback: the check refuses what it cannot prove local.
pub(super) fn bind_is_loopback(listen_addr: &str) -> bool {
    listen_addr
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|addr| addr.ip().is_loopback())
}

#[cfg(test)]
mod tests {
    use super::bind_is_loopback;

    #[test]
    fn only_loopback_ips_count_as_local() {
        for local in [
            "127.0.0.1:8000",
            "127.0.0.1:0",
            "[::1]:8000",
            "127.1.2.3:80",
        ] {
            assert!(bind_is_loopback(local), "{local}");
        }
        for public in [
            "0.0.0.0:8000",
            "[::]:8000",
            "192.168.1.5:8000",
            "10.0.0.1:80",
            "example.com:8000",
            "localhost:8000",
            "garbage",
            "",
        ] {
            assert!(!bind_is_loopback(public), "{public}");
        }
    }
}
