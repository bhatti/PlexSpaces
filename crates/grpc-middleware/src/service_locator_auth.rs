// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Resolve HTTP / gRPC-gateway auth parameters from a [`ServiceLocator`].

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
/// Authentication is enabled and no usable persistent key is configured. With authentication
/// disabled this never fails: a configured key that cannot be used is reported in
/// [`ResolvedAuth::key_error`] and logged as a warning, and the node starts without it.
pub async fn resolve_auth_snapshot(
    service_locator: Arc<dyn ServiceLocator + Send + Sync>,
) -> Result<ResolvedAuth, crate::jwt_keys::JwtKeyError> {
    let auth_disabled = service_locator.is_auth_disabled().await;
    let jwt_config = service_locator
        .get_runtime_config()
        .await
        .and_then(|runtime| runtime.security)
        .and_then(|c| c.jwt);

    if auth_disabled {
        let (key_pair, key_error) = match jwt_config {
            Some(cfg) => key_when_auth_disabled(
                &cfg.private_key_pem,
                &cfg.private_key_file,
                cfg.auto_generate_key,
            ),
            None => key_when_auth_disabled("", "", true),
        };
        if let Some(error) = &key_error {
            // Warn: the operator configured a key, and it will not be used or published.
            tracing::warn!(
                error = %error,
                "configured JWT key is unusable; continuing because authentication is disabled"
            );
        }
        return Ok(ResolvedAuth {
            auth_disabled: true,
            key_pair,
            key_error,
        });
    }

    // `from_config` applies the shared key-source rule (config fields, then environment).
    let (pem, file) = match jwt_config {
        Some(cfg) => (cfg.private_key_pem, cfg.private_key_file),
        None => Default::default(),
    };
    let has_seeds = !cluster_seed_nodes(&*service_locator).await.is_empty();
    refuse_generated_key_in_cluster(&pem, &file, has_seeds)?;
    let key = crate::jwt_keys::JwtKeyPair::from_config(&pem, &file, false)?;
    Ok(ResolvedAuth {
        auth_disabled: false,
        key_pair: Some(Arc::new(key)),
        key_error: None,
    })
}

/// The authentication switch and JWT key a node resolved at startup.
///
/// Design decision: a struct with the key error instead of `(bool, Option<key>)`, which could
/// not tell "no key configured" from "the configured key is broken" and so hid the latter when
/// authentication is off. Rejected alternative: failing startup on a broken key with
/// authentication off, which would stop a development node over a key it does not use.
#[derive(Debug)]
pub struct ResolvedAuth {
    /// Whether authentication is disabled for this node.
    pub auth_disabled: bool,
    /// The JWT key; always `Some` when authentication is enabled.
    pub key_pair: Option<Arc<crate::jwt_keys::JwtKeyPair>>,
    /// Why a configured key could not be used. Only set when authentication is disabled (when
    /// enabled the same failure is the `Err` of [`resolve_auth_snapshot`]); "no key configured"
    /// is not an error.
    pub key_error: Option<crate::jwt_keys::JwtKeyError>,
}

/// The key of a node with authentication disabled: best effort, and the reason when a
/// configured key is unusable. Nothing configured (and no ephemeral key allowed) is `(None, None)`.
fn key_when_auth_disabled(
    private_key_pem: &str,
    private_key_file: &str,
    auto_generate_key: bool,
) -> (
    Option<Arc<crate::jwt_keys::JwtKeyPair>>,
    Option<crate::jwt_keys::JwtKeyError>,
) {
    use crate::jwt_keys::{JwtKeyError, JwtKeyPair};
    match JwtKeyPair::from_config(private_key_pem, private_key_file, auto_generate_key) {
        Ok(key) => (Some(Arc::new(key)), None),
        Err(JwtKeyError::NotConfigured) => (None, None),
        Err(error) => (None, Some(error)),
    }
}

/// The cluster seed nodes of the node config; empty when none are configured or the node
/// config is not registered. The one lookup behind both "does this node have peers" decisions
/// of startup: whether it may generate a JWT key and whether its node token needs TLS.
pub async fn cluster_seed_nodes(
    service_locator: &(dyn ServiceLocator + Send + Sync),
) -> Vec<String> {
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
    use super::{key_when_auth_disabled, refuse_generated_key_in_cluster};
    use crate::jwt_keys::JwtKeyError;
    use serial_test::serial;

    fn clear_key_env() {
        std::env::remove_var("PLEXSPACES_JWT_PRIVATE_KEY");
        std::env::remove_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE");
    }

    #[test]
    #[serial]
    fn with_auth_disabled_a_broken_configured_key_is_reported_and_not_fatal() {
        clear_key_env();
        let dir = tempfile::tempdir().unwrap();
        let broken_file = dir.path().join("broken.pem");
        std::fs::write(&broken_file, "not a key").unwrap();
        let broken_file = broken_file.to_str().unwrap();

        let (key, error) = key_when_auth_disabled("garbage pem", "", false);
        assert!(key.is_none());
        assert!(
            matches!(error, Some(JwtKeyError::NoPrivateKey)),
            "{error:?}"
        );

        let (key, error) = key_when_auth_disabled("", broken_file, false);
        assert!(key.is_none());
        assert!(
            matches!(error, Some(JwtKeyError::NoPrivateKey)),
            "{error:?}"
        );
    }

    #[test]
    #[serial]
    fn with_auth_disabled_no_key_configured_is_not_an_error() {
        clear_key_env();
        let (key, error) = key_when_auth_disabled("", "", false);
        assert!(key.is_none());
        assert!(error.is_none(), "{error:?}");
    }

    #[test]
    #[serial]
    fn with_auth_disabled_a_usable_or_ephemeral_key_is_returned_without_error() {
        clear_key_env();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jwt-es256.pem");
        let (key, error) = key_when_auth_disabled("", path.to_str().unwrap(), false);
        assert!(key.is_some() && error.is_none(), "{error:?}");

        let (key, error) = key_when_auth_disabled("", "", true);
        assert!(key.is_some() && error.is_none(), "{error:?}");
    }

    #[test]
    #[serial]
    fn a_missing_key_file_is_refused_when_the_node_has_seeds_and_names_the_path() {
        clear_key_env();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("jwt-es256.pem");
        let missing = missing.to_str().unwrap();

        let error = refuse_generated_key_in_cluster("", missing, true).unwrap_err();

        assert!(
            matches!(&error, JwtKeyError::Io(m) if m.contains(missing)),
            "{error}"
        );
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

        let error = result.unwrap_err();
        let missing = missing.to_str().unwrap();
        assert!(
            matches!(&error, JwtKeyError::Io(m) if m.contains(missing)),
            "{error}"
        );
    }
}
