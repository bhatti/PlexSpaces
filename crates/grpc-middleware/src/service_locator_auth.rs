// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Resolve HTTP / gRPC-gateway auth parameters from a [`ServiceLocator`](plexspaces_actor::ServiceLocator).

use std::sync::Arc;

use plexspaces_actor::ServiceLocator;

/// Resolves, once, whether authentication is enabled and the JWT key that signs and verifies
/// every token of the node (OIDC session tokens, API tokens, HTTP and gRPC verification, node
/// tokens). Callers share the returned `Arc`.
///
/// ## Resolution
/// With authentication **enabled** the key must be persistent: the inline PEM or key file of
/// the security config (or `PLEXSPACES_JWT_PRIVATE_KEY` / `PLEXSPACES_JWT_PRIVATE_KEY_FILE`).
/// An ephemeral auto-generated key would differ per node and per restart, so it is an error,
/// as is an unusable key (HS256 secrets are unsupported). With authentication **disabled**
/// the key is optional and best effort (an ephemeral one is allowed for local development).
///
/// ## Design decision: authentication on never falls back to an ephemeral key
/// `auto_generate_key` is passed as `false` here whatever the config says. A generated
/// in-memory key differs per node and per restart, so nodes would reject each other's tokens
/// and every restart would log all users out; failing at startup is the loud alternative.
/// A missing key *file* is still created (once, atomically) so a first start on a fresh volume
/// works. The key is required even when `jwt.enable_jwt` is false, because node-to-node tokens
/// are signed with it too.
///
/// ## Errors
/// Authentication is enabled and no usable persistent key is configured.
pub async fn resolve_auth_snapshot(
    service_locator: Arc<dyn ServiceLocator + Send + Sync>,
) -> Result<(bool, Option<Arc<crate::jwt_keys::JwtKeyPair>>), crate::jwt_keys::JwtKeyError> {
    let auth_disabled = service_locator.is_auth_disabled().await;
    let jwt_config = service_locator
        .get_security_config()
        .await
        .and_then(|c| c.jwt);

    if auth_disabled {
        let key = match jwt_config {
            Some(cfg) => crate::jwt_keys::JwtKeyPair::from_config(
                &cfg.private_key_pem,
                &cfg.private_key_file,
                cfg.auto_generate_key,
            ),
            None => crate::jwt_keys::JwtKeyPair::from_env(),
        }
        .map(Arc::new)
        .ok();
        return Ok((true, key));
    }

    // `from_config` applies the shared key-source rule (config fields, then environment).
    let (pem, file) = match jwt_config {
        Some(cfg) => (cfg.private_key_pem, cfg.private_key_file),
        None => Default::default(),
    };
    let has_seeds = !cluster_seed_nodes(&*service_locator).await.is_empty();
    refuse_generated_key_in_cluster(&pem, &file, has_seeds)?;
    let key = crate::jwt_keys::JwtKeyPair::from_config(&pem, &file, false)?;
    Ok((false, Some(Arc::new(key))))
}

/// The cluster seed nodes of the node config; empty when none are configured or the node
/// config is not registered. The one lookup behind both "does this node have peers" decisions
/// of startup: whether it may generate a JWT key and whether its node token needs TLS.
pub async fn cluster_seed_nodes(service_locator: &(dyn ServiceLocator + Send + Sync)) -> Vec<String> {
    service_locator
        .get_node_config()
        .await
        .map(|config| config.cluster_seed_nodes)
        .unwrap_or_default()
}

/// Design decision: a node with seed nodes never generates its own key file.
///
/// Each node of a cluster that generated its own key would sign tokens its peers reject, and
/// the node would look healthy until the first node-to-node call. A node without seed nodes
/// has no peers, so it may still create the key on a fresh volume (logged by the loader). The
/// operator creates the key once and distributes it (Kubernetes Secret, shared volume).
/// Rejected alternative: generate and warn, which turns a missing Secret mount into a
/// cluster that fails at runtime instead of at startup.
fn refuse_generated_key_in_cluster(
    private_key_pem: &str,
    private_key_file: &str,
    has_seeds: bool,
) -> Result<(), crate::jwt_keys::JwtKeyError> {
    if !has_seeds {
        return Ok(());
    }
    let (pem, file) = plexspaces_common::resolve_jwt_key_source(private_key_pem, private_key_file);
    if pem.is_empty() && !file.is_empty() && !std::path::Path::new(&file).exists() {
        return Err(crate::jwt_keys::JwtKeyError::Io(format!(
            "JWT key file {file} does not exist and this node has seed nodes, so it will not \
             generate one (peers would hold different keys). Create the key once and mount or \
             copy it to every node"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::refuse_generated_key_in_cluster;
    use crate::jwt_keys::JwtKeyError;
    use serial_test::serial;

    fn clear_key_env() {
        std::env::remove_var("PLEXSPACES_JWT_PRIVATE_KEY");
        std::env::remove_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE");
    }

    #[test]
    #[serial]
    fn a_missing_key_file_is_refused_when_the_node_has_seeds_and_names_the_path() {
        clear_key_env();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("jwt-es256.pem");
        let missing = missing.to_str().unwrap();

        let error = refuse_generated_key_in_cluster("", missing, true).unwrap_err();

        assert!(matches!(&error, JwtKeyError::Io(m) if m.contains(missing)), "{error}");
    }

    #[test]
    #[serial]
    fn a_lone_node_a_present_file_or_a_pem_are_not_refused() {
        clear_key_env();
        let dir = tempfile::tempdir().unwrap();
        let present = dir.path().join("present.pem");
        std::fs::write(&present, "pem").unwrap();
        let missing = dir.path().join("missing.pem");

        assert!(refuse_generated_key_in_cluster("", missing.to_str().unwrap(), false).is_ok());
        assert!(refuse_generated_key_in_cluster("", present.to_str().unwrap(), true).is_ok());
        assert!(refuse_generated_key_in_cluster("inline", missing.to_str().unwrap(), true).is_ok());
    }

    #[test]
    #[serial]
    fn the_environment_key_file_is_checked_like_the_configured_one() {
        clear_key_env();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("env-key.pem");
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", &missing);

        let result = refuse_generated_key_in_cluster("", "", true);
        clear_key_env();

        assert!(result.is_err());
    }
}
