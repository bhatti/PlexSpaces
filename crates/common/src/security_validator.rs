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
// but WITHOUT EVEN THE IMPLIED WARRANTY OF MERCHANTABILITY or
// FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public
// License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Startup validation of the security config: an ES256 key when JWT auth is on (HS256 secrets
//! are rejected), mTLS files when mTLS is on. Missing material is fatal; mTLS certificates are
//! auto-generated for development only. Key material comes from env vars or key files, never
//! from inline defaults.

use plexspaces_proto::node::v1::{BootstrapAdmin, SecurityConfig};
use plexspaces_proto::security::v1::{JwtConfig, MtlsConfig};
use std::fs;
use std::path::Path;

use crate::config_manager::{
    config_then_env, get_env, get_env_bool, ENV_DISABLE_AUTH, ENV_JWT_PRIVATE_KEY,
    ENV_JWT_PRIVATE_KEY_FILE, ENV_MTLS_CA_CERT, ENV_MTLS_CERT_DIR, ENV_MTLS_SERVER_CERT,
    ENV_MTLS_SERVER_KEY,
};

/// Removed HS256 variable; named here only so a leftover value fails startup instead of being
/// ignored.
const REJECTED_ENV_JWT_SECRET: &str = "PLEXSPACES_JWT_SECRET";

/// Security configuration validation errors
#[derive(Debug, thiserror::Error)]
pub enum SecurityValidationError {
    /// JWT auth is enabled but no ES256 private key was provided.
    #[error("JWT authentication is enabled but the ES256 private key is missing. Required: Set PLEXSPACES_JWT_PRIVATE_KEY_FILE (or PLEXSPACES_JWT_PRIVATE_KEY), or configure SecurityConfig.jwt.private_key_file / private_key_pem in release config")]
    MissingJwtPrivateKey,

    /// A `trusted_proxies` entry is neither an IP address nor a CIDR range.
    #[error("SecurityConfig.trusted_proxies: {0}")]
    InvalidTrustedProxy(#[from] crate::trusted_proxies::InvalidTrustedProxy),

    /// An `application_seed_node_allowlist` entry is not a `host:port` address.
    #[error("SecurityConfig.application_seed_node_allowlist: '{0}' is not a host:port address")]
    InvalidSeedNodeAllowlistEntry(String),

    /// `bootstrap_admin` names an invalid email or tenant.
    #[error("SecurityConfig.bootstrap_admin: {0}")]
    InvalidBootstrapAdmin(String),

    /// An HS256 shared secret was supplied, which is not supported.
    #[error("HS256 is not supported: PLEXSPACES_JWT_SECRET must be unset. Use an ES256 key via PLEXSPACES_JWT_PRIVATE_KEY_FILE")]
    UnsupportedJwtSecret,

    /// mTLS is enabled but the CA certificate path is missing or empty.
    #[error("mTLS is enabled but CA certificate is missing. Required: Set PLEXSPACES_MTLS_CA_CERT environment variable (file path), or configure SecurityConfig.mtls.ca_cert_path in release config. Current value: {0}")]
    MissingCaCertificate(String),

    /// mTLS is enabled but the server certificate path is missing or empty.
    #[error("mTLS is enabled but server certificate is missing. Required: Set PLEXSPACES_MTLS_SERVER_CERT environment variable (file path), or configure SecurityConfig.mtls.server_cert_path in release config. Current value: {0}")]
    MissingServerCertificate(String),

    /// mTLS is enabled but the server private key path is missing or empty.
    #[error("mTLS is enabled but server key is missing. Required: Set PLEXSPACES_MTLS_SERVER_KEY environment variable (file path), or configure SecurityConfig.mtls.server_key_path in release config. Current value: {0}")]
    MissingServerKey(String),

    /// Failed to read a certificate file from disk.
    #[error("Failed to read certificate file {0}: {1}")]
    CertificateReadError(String, std::io::Error),

    /// Failed to create the directory that holds auto-generated certificates.
    #[error("Failed to create certificate directory {0}: {1}. Required: Set PLEXSPACES_MTLS_CERT_DIR environment variable (writable directory path), or configure SecurityConfig.mtls.cert_dir in release config. For testing, set PLEXSPACES_DISABLE_AUTH=1")]
    CertificateDirError(String, std::io::Error),

    /// Auto-generation of mTLS certificates failed.
    #[error("Auto-generation of mTLS certificates failed: {0}")]
    AutoGenerationFailed(String),
}

/// Checks the admin a node creates at start: a tenant name valid with authentication on, and an
/// email of the form `local@domain` without whitespace or control characters (the node never
/// sends mail; the email is the account key, so only its shape matters).
///
/// # Errors
/// [`SecurityValidationError::InvalidBootstrapAdmin`] naming the field.
pub fn validate_bootstrap_admin(admin: &BootstrapAdmin) -> Result<(), SecurityValidationError> {
    crate::validate_tenant_name(&admin.tenant_id, true)
        .map_err(|e| SecurityValidationError::InvalidBootstrapAdmin(format!("tenant_id: {e}")))?;
    let well_formed = admin.email.len() <= 254
        && !admin.email.contains(|c: char| c.is_whitespace() || c.is_control())
        && admin
            .email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty() && !domain.contains('@'));
    if well_formed {
        Ok(())
    } else {
        Err(SecurityValidationError::InvalidBootstrapAdmin(
            "email must look like name@domain".to_string(),
        ))
    }
}

/// Fails startup when authentication is on but required keys or certificates are missing.
///
/// Rules:
/// - A `trusted_proxies` entry that is neither an IP address nor a CIDR range is rejected
/// - If auth is disabled (via PLEXSPACES_DISABLE_AUTH or disable_auth=true), validation is skipped
/// - With auth enabled, a leftover `PLEXSPACES_JWT_SECRET` is rejected whether or not JWT is
///   enabled in the config
/// - If JWT is enabled, an ES256 private key must be available (from env var or config). With
///   `enable_jwt: false` and auth on, this check is skipped, but node startup still requires the
///   key (`resolve_auth_snapshot`) because node-to-node tokens are signed with it as well.
/// - If mTLS is enabled, certificate files must exist (or auto-generation must be enabled)
pub async fn validate_security_config(
    config: &SecurityConfig,
) -> Result<(), SecurityValidationError> {
    // A malformed proxy list is a configuration error whether or not auth is on.
    crate::trusted_proxies::TrustedProxies::parse(&config.trusted_proxies)?;
    for entry in &config.application_seed_node_allowlist {
        let valid = entry.rsplit_once(':').is_some_and(|(host, port)| {
            !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0)
        });
        if !valid {
            return Err(SecurityValidationError::InvalidSeedNodeAllowlistEntry(
                entry.clone(),
            ));
        }
    }

    if let Some(admin) = &config.bootstrap_admin {
        validate_bootstrap_admin(admin)?;
    }

    // Check if auth is disabled via env variable (for testing)
    // `debug!` is level-filtered by the subscriber; messages carry no interpolation.
    if get_env_bool(ENV_DISABLE_AUTH) {
        tracing::debug!(
            env = ENV_DISABLE_AUTH,
            "Auth disabled via environment - skipping security validation"
        );
        return Ok(());
    }

    // Check if auth is disabled in config
    if config.disable_auth {
        tracing::debug!("Auth disabled in SecurityConfig - skipping security validation");
        return Ok(());
    }

    // Design decision: a leftover HS256 secret fails startup whenever auth is on, not only when
    // `enable_jwt` is set. The node signs node-to-node tokens with the ES256 key regardless of
    // `enable_jwt`, so an operator who still exports the secret expects it to matter; silently
    // ignoring it would leave them believing HS256 tokens are accepted. A blank value is
    // treated as unset because compose files commonly declare `VAR=` placeholders.
    if is_set_and_not_blank(REJECTED_ENV_JWT_SECRET) {
        return Err(SecurityValidationError::UnsupportedJwtSecret);
    }

    // Validate JWT config if enabled
    // Note: JWT is typically for public APIs, mTLS for node-to-node
    // Both can be enabled simultaneously
    if let Some(ref jwt) = config.jwt {
        if jwt.enable_jwt {
            validate_jwt_config(jwt)?;
        }
    } else {
        // If JWT is not configured but we're not in disable mode, that's OK
        // (might be using mTLS only, or auth disabled via other means)
        tracing::debug!("JWT config not provided - assuming not needed");
    }

    // Validate mTLS config if enabled
    // Note: mTLS is for node-to-node authentication
    if let Some(ref mtls) = config.mtls {
        if mtls.enable_mtls {
            validate_mtls_config(mtls).await?;
        }
    } else {
        // If mTLS is not configured but we're not in disable mode, that's OK
        // (might be using JWT only, or auth disabled via other means)
        tracing::debug!("mTLS config not provided - assuming not needed");
    }

    Ok(())
}

fn is_set_and_not_blank(name: &str) -> bool {
    get_env(name).is_some_and(|value| !value.trim().is_empty())
}

/// Resolve the JWT private key source as the node does at startup. Shared by config loading,
/// startup validation, the auth snapshot and `JwtKeyPair::from_config`, so they cannot disagree
/// on what counts as a configured key.
///
/// ## Precedence (design decisions)
/// - If either config field is non-blank, the environment is not consulted at all: a key in
///   the release config always wins over a stale `PLEXSPACES_JWT_PRIVATE_KEY(_FILE)`. Rejected
///   alternative: merging per field, which let a leftover PEM variable silently replace the
///   key file an operator had configured, or pair a config PEM with an env file path.
/// - Otherwise `PLEXSPACES_JWT_PRIVATE_KEY` and `PLEXSPACES_JWT_PRIVATE_KEY_FILE` are read.
/// - Blank (whitespace-only) values count as unset, and the file path is trimmed so a stray
///   space can never name a file (the key file is created when missing).
/// - When both an inline PEM and a file remain, the PEM wins and the file is dropped, so
///   callers see exactly one source. Rejected alternative: failing on the conflict, which
///   would break the documented `from_config` contract that the PEM comes first.
/// - This function is silent: config conversion, validation and key loading all call it
///   during one startup, and a warning here was logged two or three times. The one loader
///   that builds the key, [`resolve_jwt_key_source_warning_on_conflict`], logs it once.
///
/// Returns `(pem, file)`; at most one is non-empty.
pub fn resolve_jwt_key_source(private_key_pem: &str, private_key_file: &str) -> (String, String) {
    let (pem, file, _) = select_jwt_key_source(private_key_pem, private_key_file);
    (pem, file)
}

/// Like [`resolve_jwt_key_source`], and logs the conflict warning when both an inline PEM and
/// a key file are set (the file is ignored). For the single place that loads the key.
pub fn resolve_jwt_key_source_warning_on_conflict(
    private_key_pem: &str,
    private_key_file: &str,
) -> (String, String) {
    let (pem, file, conflict) = select_jwt_key_source(private_key_pem, private_key_file);
    if conflict {
        tracing::warn!("Both a JWT private key PEM and a key file are set; using the PEM");
    }
    (pem, file)
}

/// The shared selection; the flag is true when a PEM and a file were both set.
fn select_jwt_key_source(private_key_pem: &str, private_key_file: &str) -> (String, String, bool) {
    let configured = !private_key_pem.trim().is_empty() || !private_key_file.trim().is_empty();
    let (pem, file) = if configured {
        (private_key_pem.to_string(), private_key_file.to_string())
    } else {
        (
            get_env(ENV_JWT_PRIVATE_KEY).unwrap_or_default(),
            get_env(ENV_JWT_PRIVATE_KEY_FILE).unwrap_or_default(),
        )
    };
    let pem = if pem.trim().is_empty() {
        String::new()
    } else {
        pem
    };
    let file = file.trim().to_string();

    if !pem.is_empty() && !file.is_empty() {
        return (pem, String::new(), true);
    }
    (pem, file, false)
}

/// Validate JWT configuration
///
/// ## Requirements
/// - A persistent ES256 private key (inline PEM or key file, from config or
///   `PLEXSPACES_JWT_PRIVATE_KEY(_FILE)`); an ephemeral auto-generated key differs per node
///   and per restart, so it does not satisfy this.
///
/// The caller has already rejected a leftover `PLEXSPACES_JWT_SECRET`.
fn validate_jwt_config(jwt: &JwtConfig) -> Result<(), SecurityValidationError> {
    let (pem, file) = resolve_jwt_key_source(&jwt.private_key_pem, &jwt.private_key_file);
    if pem.is_empty() && file.is_empty() {
        return Err(SecurityValidationError::MissingJwtPrivateKey);
    }

    tracing::debug!("JWT ES256 private key source validated");
    Ok(())
}

/// Validate mTLS configuration
///
/// ## Requirements
/// - If auto_generate is true, certificates will be generated
/// - Otherwise, certificate files must exist at specified paths
/// - Paths come from the config first, then `PLEXSPACES_MTLS_CA_CERT` etc. (same rule as the
///   JWT key, see [`config_then_env`])
///
/// The caller only invokes this when `enable_mtls` is set.
async fn validate_mtls_config(mtls: &MtlsConfig) -> Result<(), SecurityValidationError> {
    // If auto-generation is enabled, generate certificates
    if mtls.auto_generate {
        return generate_mtls_certificates(mtls).await;
    }

    // Otherwise, validate that certificate files exist
    let paths = MtlsFilePaths::resolve(mtls);
    let ca_cert_path = require_existing_file(
        paths.ca_certificate,
        SecurityValidationError::MissingCaCertificate,
    )?;
    let server_cert_path = require_existing_file(
        paths.certificate,
        SecurityValidationError::MissingServerCertificate,
    )?;
    let server_key_path =
        require_existing_file(paths.private_key, SecurityValidationError::MissingServerKey)?;

    tracing::debug!(
        ca_cert = %ca_cert_path,
        server_cert = %server_cert_path,
        server_key = %server_key_path,
        "mTLS certificate files validated"
    );

    Ok(())
}

/// The CA certificate, certificate and private key paths an mTLS config names, each resolved
/// config first, then `PLEXSPACES_MTLS_{CA_CERT,SERVER_CERT,SERVER_KEY}` (the rule of
/// [`config_then_env`]). The one resolution shared by startup validation and the node-to-node
/// connection manager, so what is validated is what is loaded. A path is empty when neither
/// source names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtlsFilePaths {
    /// CA certificate that signs the peers' certificates.
    pub ca_certificate: String,
    /// This node's certificate.
    pub certificate: String,
    /// This node's private key.
    pub private_key: String,
}

impl MtlsFilePaths {
    /// Resolves the paths of `mtls`.
    pub fn resolve(mtls: &MtlsConfig) -> Self {
        Self {
            ca_certificate: config_then_env(&mtls.ca_certificate_path, ENV_MTLS_CA_CERT),
            certificate: config_then_env(&mtls.server_certificate_path, ENV_MTLS_SERVER_CERT),
            private_key: config_then_env(&mtls.server_key_path, ENV_MTLS_SERVER_KEY),
        }
    }

    /// Whether at least one of the three paths is set.
    pub fn any_named(&self) -> bool {
        [&self.ca_certificate, &self.certificate, &self.private_key]
            .iter()
            .any(|path| !path.is_empty())
    }

    /// Whether all three paths are set and name existing files.
    pub fn all_exist(&self) -> bool {
        [&self.ca_certificate, &self.certificate, &self.private_key]
            .iter()
            .all(|path| !path.is_empty() && Path::new(path.as_str()).exists())
    }
}

/// Returns `path` when it names an existing file, else the `missing` error carrying the path
/// (or "path is empty").
fn require_existing_file(
    path: String,
    missing: fn(String) -> SecurityValidationError,
) -> Result<String, SecurityValidationError> {
    if path.is_empty() {
        return Err(missing("path is empty".to_string()));
    }
    if !Path::new(&path).exists() {
        return Err(missing(path));
    }
    Ok(path)
}

/// Auto-generate mTLS certificates
///
/// ## Purpose
/// Generates self-signed certificates for development/testing.
/// Production should use proper certificate management (cert-manager, Vault, etc.).
/// Certificate rotation is not implemented (tracked in PROJECT_TRACKER.md).
///
/// ## Implementation
/// Uses rcgen to generate proper X.509 certificates.
/// Saves them to cert_dir (config, then `PLEXSPACES_MTLS_CERT_DIR`, then /app/certs).
async fn generate_mtls_certificates(mtls: &MtlsConfig) -> Result<(), SecurityValidationError> {
    let cert_dir = match config_then_env(&mtls.cert_dir, ENV_MTLS_CERT_DIR) {
        dir if dir.is_empty() => DEFAULT_CERT_DIR.to_string(),
        dir => dir,
    };
    fs::create_dir_all(&cert_dir)
        .map_err(|e| SecurityValidationError::CertificateDirError(cert_dir.clone(), e))?;

    let paths = CertPaths::in_dir(&cert_dir);
    if paths.all_exist() {
        tracing::info!(
            cert_dir = %cert_dir,
            "mTLS certificates already exist, skipping auto-generation"
        );
        return Ok(());
    }

    tracing::info!(
        cert_dir = %cert_dir,
        "Auto-generating mTLS certificates (development mode)"
    );
    write_generated_certificates(&paths)?;
    tracing::info!(
        cert_dir = %cert_dir,
        ca_cert = %paths.ca_cert,
        server_cert = %paths.server_cert,
        "mTLS certificates generated successfully"
    );
    Ok(())
}

const DEFAULT_CERT_DIR: &str = "/app/certs";

/// The four files a generated certificate set consists of.
struct CertPaths {
    ca_cert: String,
    ca_key: String,
    server_cert: String,
    server_key: String,
}

impl CertPaths {
    fn in_dir(dir: &str) -> Self {
        Self {
            ca_cert: format!("{dir}/ca.crt"),
            ca_key: format!("{dir}/ca.key"),
            server_cert: format!("{dir}/server.crt"),
            server_key: format!("{dir}/server.key"),
        }
    }

    fn all_exist(&self) -> bool {
        [
            &self.ca_cert,
            &self.ca_key,
            &self.server_cert,
            &self.server_key,
        ]
        .iter()
        .all(|path| Path::new(path.as_str()).exists())
    }
}

/// Generates a CA and a server certificate signed by it, and writes both pairs to `paths`.
fn write_generated_certificates(paths: &CertPaths) -> Result<(), SecurityValidationError> {
    let write = |path: &str, pem: &str| {
        fs::write(path, pem.as_bytes())
            .map_err(|e| SecurityValidationError::CertificateReadError(path.to_string(), e))
    };
    let ca_cert = generate_ca_certificate()?;
    write(&paths.ca_cert, &ca_cert.cert_pem)?;
    write(&paths.ca_key, &ca_cert.key_pem)?;

    let server_cert = generate_server_certificate(&ca_cert)?;
    write(&paths.server_cert, &server_cert.cert_pem)?;
    write(&paths.server_key, &server_cert.key_pem)
}

/// CA certificate and key (PEM format)
struct CertificatePair {
    cert_pem: String,
    key_pem: String,
    // Store the Certificate object for signing server certs
    // (rcgen 0.13 doesn't support parsing from PEM)
    cert: Option<rcgen::Certificate>,
}

/// Generate CA certificate and private key
///
/// ## Returns
/// CertificatePair with CA certificate and key in PEM format
fn generate_ca_certificate() -> Result<CertificatePair, SecurityValidationError> {
    use rcgen::{CertificateParams, DistinguishedName, DnType};

    // Create CA certificate parameters
    let mut params = CertificateParams::new(vec![]).map_err(|e| {
        SecurityValidationError::AutoGenerationFailed(format!(
            "Failed to create CA certificate parameters: {}",
            e
        ))
    })?;
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "PlexSpaces CA");
    params
        .distinguished_name
        .push(DnType::OrganizationName, "PlexSpaces");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);

    // Set validity (1 year for CA)
    // rcgen uses time crate, not chrono
    use time::OffsetDateTime;
    let now = OffsetDateTime::now_utc();
    params.not_before = now;
    params.not_after = now + time::Duration::days(365);

    // Generate CA key pair
    let key_pair = rcgen::KeyPair::generate().map_err(|e| {
        SecurityValidationError::AutoGenerationFailed(format!(
            "Failed to generate CA key pair: {}",
            e
        ))
    })?;

    // Generate self-signed CA certificate
    let cert = params.self_signed(&key_pair).map_err(|e| {
        SecurityValidationError::AutoGenerationFailed(format!(
            "Failed to generate CA certificate: {}",
            e
        ))
    })?;

    Ok(CertificatePair {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
        cert: Some(cert),
    })
}

/// Subject, names and 90-day validity of the generated server certificate.
fn server_certificate_params() -> Result<rcgen::CertificateParams, SecurityValidationError> {
    use rcgen::{CertificateParams, DistinguishedName, DnType};

    let mut params = CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
        .map_err(|e| {
            SecurityValidationError::AutoGenerationFailed(format!(
                "Failed to create server certificate parameters: {}",
                e
            ))
        })?;
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "PlexSpaces Server");
    params
        .distinguished_name
        .push(DnType::OrganizationName, "PlexSpaces");

    let now = time::OffsetDateTime::now_utc();
    params.not_before = now;
    params.not_after = now + time::Duration::days(90);
    Ok(params)
}

/// Generate server certificate signed by CA
///
/// ## Arguments
/// * `ca_cert` - CA certificate pair
///
/// ## Returns
/// CertificatePair with server certificate and key in PEM format
fn generate_server_certificate(
    ca_cert: &CertificatePair,
) -> Result<CertificatePair, SecurityValidationError> {
    use rcgen::KeyPair;

    let ca_key_pair = KeyPair::from_pem(&ca_cert.key_pem).map_err(|e| {
        SecurityValidationError::AutoGenerationFailed(format!("Failed to parse CA key: {}", e))
    })?;
    let params = server_certificate_params()?;
    let server_key_pair = KeyPair::generate().map_err(|e| {
        SecurityValidationError::AutoGenerationFailed(format!(
            "Failed to generate server key pair: {}",
            e
        ))
    })?;

    // rcgen 0.13 cannot parse a certificate from PEM, so the signing certificate object is kept.
    let ca_cert_obj = ca_cert.cert.as_ref().ok_or_else(|| {
        SecurityValidationError::AutoGenerationFailed(
            "CA certificate object not available (cannot parse from PEM in rcgen 0.13)".to_string(),
        )
    })?;

    let server_cert = params
        .signed_by(&server_key_pair, ca_cert_obj, &ca_key_pair)
        .map_err(|e| {
            SecurityValidationError::AutoGenerationFailed(format!(
                "Failed to sign server certificate: {}",
                e
            ))
        })?;

    Ok(CertificatePair {
        cert_pem: server_cert.pem(),
        key_pem: server_key_pair.serialize_pem(),
        cert: Some(server_cert),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::security::v1::{JwtConfig, MtlsConfig};
    use serial_test::serial;
    use tempfile::TempDir;

    fn clear_jwt_env() {
        std::env::remove_var("PLEXSPACES_JWT_SECRET");
        std::env::remove_var("PLEXSPACES_JWT_PRIVATE_KEY");
        std::env::remove_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE");
    }

    fn jwt_with_key_file(path: &str) -> JwtConfig {
        JwtConfig {
            enable_jwt: true,
            private_key_file: path.to_string(),
            ..Default::default()
        }
    }

    #[test]
    #[serial]
    fn test_validate_jwt_config_missing_key() {
        clear_jwt_env();
        let jwt = JwtConfig {
            enable_jwt: true,
            ..Default::default()
        };

        assert!(matches!(
            validate_jwt_config(&jwt).unwrap_err(),
            SecurityValidationError::MissingJwtPrivateKey
        ));
    }

    #[test]
    #[serial]
    fn test_validate_jwt_config_accepts_a_configured_key_path_without_reading_it() {
        clear_jwt_env();

        assert!(validate_jwt_config(&jwt_with_key_file("/keys/does-not-exist.pem")).is_ok());
    }

    #[test]
    #[serial]
    fn test_validate_jwt_config_accepts_an_inline_pem_without_parsing_it() {
        clear_jwt_env();
        let jwt = JwtConfig {
            enable_jwt: true,
            private_key_pem: "-----BEGIN PRIVATE KEY-----".to_string(),
            ..Default::default()
        };

        assert!(validate_jwt_config(&jwt).is_ok());
    }

    #[test]
    #[serial]
    fn test_validate_jwt_config_accepts_a_key_path_from_the_environment() {
        clear_jwt_env();
        let jwt = JwtConfig {
            enable_jwt: true,
            ..Default::default()
        };

        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", "/keys/jwt-es256.pem");
        let result = validate_jwt_config(&jwt);
        clear_jwt_env();

        assert!(result.is_ok());
    }

    #[test]
    #[serial]
    fn test_validate_jwt_config_accepts_a_pem_from_the_environment() {
        clear_jwt_env();
        let jwt = JwtConfig {
            enable_jwt: true,
            ..Default::default()
        };

        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY", "-----BEGIN PRIVATE KEY-----");
        let result = validate_jwt_config(&jwt);
        clear_jwt_env();

        assert!(result.is_ok());
    }

    #[test]
    #[serial]
    fn test_validate_jwt_config_jwks_url_is_not_a_substitute_for_a_key() {
        clear_jwt_env();
        let jwt = JwtConfig {
            enable_jwt: true,
            jwks_url: "https://auth.example.com/.well-known/jwks.json".to_string(),
            ..Default::default()
        };

        assert!(matches!(
            validate_jwt_config(&jwt).unwrap_err(),
            SecurityValidationError::MissingJwtPrivateKey
        ));
    }

    #[test]
    #[serial]
    fn test_validate_jwt_config_blank_env_key_is_missing() {
        clear_jwt_env();
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY", "  \n");
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", "   ");
        let result = validate_jwt_config(&JwtConfig {
            enable_jwt: true,
            ..Default::default()
        });
        clear_jwt_env();

        assert!(matches!(
            result.unwrap_err(),
            SecurityValidationError::MissingJwtPrivateKey
        ));
    }

    #[test]
    #[serial]
    fn test_resolve_jwt_key_source_config_field_ignores_the_environment() {
        clear_jwt_env();
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY", "env-pem");
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", "/env/key.pem");

        let from_file = resolve_jwt_key_source("", "/config/key.pem");
        let from_pem = resolve_jwt_key_source("config-pem", "");
        clear_jwt_env();

        assert_eq!(from_file, (String::new(), "/config/key.pem".to_string()));
        assert_eq!(from_pem, ("config-pem".to_string(), String::new()));
    }

    #[test]
    #[serial]
    fn test_resolve_jwt_key_source_reads_both_env_vars_only_when_config_is_blank() {
        clear_jwt_env();
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", "/env/key.pem");
        let file_only = resolve_jwt_key_source("", "");
        clear_jwt_env();

        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY", "env-pem");
        let pem_only = resolve_jwt_key_source("  ", "\t");
        clear_jwt_env();

        assert_eq!(file_only, (String::new(), "/env/key.pem".to_string()));
        assert_eq!(pem_only, ("env-pem".to_string(), String::new()));
    }

    #[test]
    #[serial]
    fn test_resolve_jwt_key_source_prefers_the_pem_when_both_are_set() {
        clear_jwt_env();
        let in_config = resolve_jwt_key_source("config-pem", "/config/key.pem");

        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY", "env-pem");
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", "/env/key.pem");
        let in_env = resolve_jwt_key_source("", "");
        clear_jwt_env();

        assert_eq!(in_config, ("config-pem".to_string(), String::new()));
        assert_eq!(in_env, ("env-pem".to_string(), String::new()));
    }

    #[test]
    #[serial]
    fn test_select_jwt_key_source_flags_only_a_pem_and_file_conflict() {
        clear_jwt_env();

        assert!(select_jwt_key_source("pem", "/key.pem").2);
        assert!(!select_jwt_key_source("pem", "").2);
        assert!(!select_jwt_key_source("", "/key.pem").2);
        assert!(!select_jwt_key_source("pem", "   ").2);
    }

    #[test]
    #[serial]
    fn test_resolve_jwt_key_source_trims_paths_and_treats_blank_as_unset() {
        clear_jwt_env();
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", "  /env/key.pem\n");
        let trimmed_env = resolve_jwt_key_source("", "");
        clear_jwt_env();

        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", "   ");
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY", " \n ");
        let blank_env = resolve_jwt_key_source("", "");
        clear_jwt_env();

        let trimmed_config = resolve_jwt_key_source("", "  /config/key.pem ");

        assert_eq!(trimmed_env, (String::new(), "/env/key.pem".to_string()));
        assert_eq!(blank_env, (String::new(), String::new()));
        assert_eq!(
            trimmed_config,
            (String::new(), "/config/key.pem".to_string())
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_accepts_a_key_path_and_no_mtls_section() {
        clear_jwt_env();
        std::env::remove_var("PLEXSPACES_DISABLE_AUTH");
        let config = SecurityConfig {
            jwt: Some(jwt_with_key_file("/keys/jwt-es256.pem")),
            ..Default::default()
        };

        assert!(validate_security_config(&config).await.is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn a_bootstrap_admin_must_name_a_valid_tenant_and_email_even_with_auth_off() {
        let admin = |email: &str, tenant: &str| BootstrapAdmin {
            email: email.into(),
            tenant_id: tenant.into(),
        };
        for (bad, why) in [
            (admin("ops", "acme"), "email"),
            (admin("ops@example.com", ""), "tenant_id"),
            (admin("ops@example.com", "default"), "tenant_id"),
        ] {
            let config = SecurityConfig {
                disable_auth: true,
                bootstrap_admin: Some(bad),
                ..Default::default()
            };
            let err = validate_security_config(&config).await.unwrap_err();
            assert!(err.to_string().contains(why), "{why}: {err}");
        }
        assert!(validate_bootstrap_admin(&admin("ops@example.com", "acme")).is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn a_trusted_proxy_that_is_neither_an_address_nor_a_range_is_rejected_even_with_auth_off()
    {
        for disable_auth in [false, true] {
            let config = SecurityConfig {
                disable_auth,
                trusted_proxies: vec!["10.0.0.0/8".to_string(), "lb.example.com".to_string()],
                ..Default::default()
            };
            assert!(matches!(
                validate_security_config(&config).await.unwrap_err(),
                SecurityValidationError::InvalidTrustedProxy(_)
            ));
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_seed_node_allowlist_entry_must_be_host_and_port() {
        let ok = SecurityConfig {
            disable_auth: true,
            application_seed_node_allowlist: vec![
                "localhost:8091".to_string(),
                "10.0.0.2:8094".to_string(),
            ],
            ..Default::default()
        };
        assert!(validate_security_config(&ok).await.is_ok());
        for bad in ["localhost", "localhost:0", ":8091", "host:notaport", ""] {
            let config = SecurityConfig {
                disable_auth: true,
                application_seed_node_allowlist: vec![bad.to_string()],
                ..Default::default()
            };
            assert!(
                matches!(
                    validate_security_config(&config).await.unwrap_err(),
                    SecurityValidationError::InvalidSeedNodeAllowlistEntry(_)
                ),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_enabled_jwt_without_key_fails() {
        clear_jwt_env();
        std::env::remove_var("PLEXSPACES_DISABLE_AUTH");
        let config = SecurityConfig {
            jwt: Some(JwtConfig {
                enable_jwt: true,
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(matches!(
            validate_security_config(&config).await.unwrap_err(),
            SecurityValidationError::MissingJwtPrivateKey
        ));
    }

    /// Runs `validate_security_config` with `PLEXSPACES_JWT_SECRET` set to `secret` (or unset).
    async fn validate_with_secret(
        config: &SecurityConfig,
        secret: Option<&str>,
    ) -> Result<(), SecurityValidationError> {
        clear_jwt_env();
        std::env::remove_var("PLEXSPACES_DISABLE_AUTH");
        if let Some(secret) = secret {
            std::env::set_var("PLEXSPACES_JWT_SECRET", secret);
        }
        let result = validate_security_config(config).await;
        clear_jwt_env();
        result
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_rejects_env_secret_even_with_key() {
        let config = SecurityConfig {
            jwt: Some(jwt_with_key_file("/keys/jwt-es256.pem")),
            ..Default::default()
        };

        let err = validate_with_secret(&config, Some("test-secret"))
            .await
            .unwrap_err();

        assert!(matches!(err, SecurityValidationError::UnsupportedJwtSecret));
        assert!(err.to_string().contains("HS256 is not supported"));
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_rejects_env_secret_when_jwt_is_disabled_or_absent() {
        let jwt_disabled = SecurityConfig {
            jwt: Some(JwtConfig {
                enable_jwt: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let no_jwt_section = SecurityConfig::default();

        for config in [jwt_disabled, no_jwt_section] {
            assert!(matches!(
                validate_with_secret(&config, Some("test-secret"))
                    .await
                    .unwrap_err(),
                SecurityValidationError::UnsupportedJwtSecret
            ));
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_treats_an_empty_or_blank_secret_as_unset() {
        let config = SecurityConfig {
            jwt: Some(jwt_with_key_file("/keys/jwt-es256.pem")),
            ..Default::default()
        };

        for blank in ["", "   ", "\n"] {
            validate_with_secret(&config, Some(blank))
                .await
                .unwrap_or_else(|e| panic!("{blank:?} must count as unset: {e}"));
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_ignores_env_secret_when_auth_is_disabled() {
        let config = SecurityConfig {
            disable_auth: true,
            ..Default::default()
        };

        assert!(validate_with_secret(&config, Some("test-secret"))
            .await
            .is_ok());
    }

    /// With `enable_jwt: false` and auth on, the validator does not ask for a key; node startup
    /// still requires one (`resolve_auth_snapshot`), as documented on `validate_security_config`.
    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_jwt_disabled_needs_no_key_here() {
        let config = SecurityConfig {
            jwt: Some(JwtConfig {
                enable_jwt: false,
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(validate_with_secret(&config, None).await.is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_mtls_config_missing_files() {
        let mtls = MtlsConfig {
            enable_mtls: true,
            auto_generate: false,
            ca_certificate_path: "/nonexistent/ca.crt".to_string(),
            server_certificate_path: "/nonexistent/server.crt".to_string(),
            server_key_path: "/nonexistent/server.key".to_string(),
            ..Default::default()
        };

        std::env::remove_var("PLEXSPACES_MTLS_CA_CERT");
        std::env::remove_var("PLEXSPACES_MTLS_SERVER_CERT");
        std::env::remove_var("PLEXSPACES_MTLS_SERVER_KEY");

        // The CA is checked first, and the error names the path that is missing.
        match validate_mtls_config(&mtls).await.unwrap_err() {
            SecurityValidationError::MissingCaCertificate(path) => {
                assert_eq!(path, "/nonexistent/ca.crt")
            }
            e => panic!("Unexpected error: {:?}", e),
        }
    }

    /// A path in the release config wins over a stale environment variable, as for the JWT key.
    #[tokio::test]
    #[serial]
    async fn test_validate_mtls_config_prefers_config_paths_over_the_environment() {
        let temp_dir = TempDir::new().unwrap();
        let files = ["ca.crt", "server.crt", "server.key"].map(|name| {
            let path = temp_dir.path().join(name);
            std::fs::write(&path, "dummy").unwrap();
            path.to_str().unwrap().to_string()
        });
        std::env::set_var("PLEXSPACES_MTLS_CA_CERT", "/env/missing-ca.crt");
        std::env::set_var("PLEXSPACES_MTLS_SERVER_CERT", "/env/missing-server.crt");
        std::env::set_var("PLEXSPACES_MTLS_SERVER_KEY", "/env/missing-server.key");

        let mtls = MtlsConfig {
            enable_mtls: true,
            ca_certificate_path: files[0].clone(),
            server_certificate_path: files[1].clone(),
            server_key_path: files[2].clone(),
            ..Default::default()
        };
        let result = validate_mtls_config(&mtls).await;

        std::env::remove_var("PLEXSPACES_MTLS_CA_CERT");
        std::env::remove_var("PLEXSPACES_MTLS_SERVER_CERT");
        std::env::remove_var("PLEXSPACES_MTLS_SERVER_KEY");
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_mtls_config_from_env() {
        let temp_dir = TempDir::new().unwrap();
        let ca_cert = temp_dir.path().join("ca.crt");
        let server_cert = temp_dir.path().join("server.crt");
        let server_key = temp_dir.path().join("server.key");

        // Create dummy certificate files
        std::fs::write(&ca_cert, "dummy ca cert").unwrap();
        std::fs::write(&server_cert, "dummy server cert").unwrap();
        std::fs::write(&server_key, "dummy server key").unwrap();

        std::env::set_var("PLEXSPACES_MTLS_CA_CERT", ca_cert.to_str().unwrap());
        std::env::set_var("PLEXSPACES_MTLS_SERVER_CERT", server_cert.to_str().unwrap());
        std::env::set_var("PLEXSPACES_MTLS_SERVER_KEY", server_key.to_str().unwrap());

        let mtls = MtlsConfig {
            enable_mtls: true,
            auto_generate: false,
            ca_certificate_path: String::new(),
            server_certificate_path: String::new(),
            server_key_path: String::new(),
            ..Default::default()
        };

        let result = validate_mtls_config(&mtls).await;

        std::env::remove_var("PLEXSPACES_MTLS_CA_CERT");
        std::env::remove_var("PLEXSPACES_MTLS_SERVER_CERT");
        std::env::remove_var("PLEXSPACES_MTLS_SERVER_KEY");

        assert!(result.is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_mtls_config_auto_generate() {
        let temp_dir = TempDir::new().unwrap();
        let cert_dir = temp_dir.path().to_str().unwrap();

        let mtls = MtlsConfig {
            enable_mtls: true,
            auto_generate: true,
            cert_dir: cert_dir.to_string(),
            ..Default::default()
        };

        let result = validate_mtls_config(&mtls).await;
        assert!(result.is_ok());

        // Verify certificates were generated
        let ca_cert_path = format!("{}/ca.crt", cert_dir);
        let server_cert_path = format!("{}/server.crt", cert_dir);
        let server_key_path = format!("{}/server.key", cert_dir);

        assert!(Path::new(&ca_cert_path).exists());
        assert!(Path::new(&server_cert_path).exists());
        assert!(Path::new(&server_key_path).exists());

        // Verify certificates are valid PEM
        let ca_cert_content = std::fs::read_to_string(&ca_cert_path).unwrap();
        assert!(ca_cert_content.contains("BEGIN CERTIFICATE"));
        assert!(ca_cert_content.contains("END CERTIFICATE"));

        let server_cert_content = std::fs::read_to_string(&server_cert_path).unwrap();
        assert!(server_cert_content.contains("BEGIN CERTIFICATE"));
        assert!(server_cert_content.contains("END CERTIFICATE"));

        let server_key_content = std::fs::read_to_string(&server_key_path).unwrap();
        assert!(
            server_key_content.contains("BEGIN PRIVATE KEY")
                || server_key_content.contains("BEGIN EC PRIVATE KEY")
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_skips_a_disabled_mtls_block() {
        clear_jwt_env();
        std::env::remove_var("PLEXSPACES_DISABLE_AUTH");
        let config = SecurityConfig {
            mtls: Some(MtlsConfig {
                enable_mtls: false,
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(validate_security_config(&config).await.is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_disabled_via_env() {
        std::env::set_var("PLEXSPACES_DISABLE_AUTH", "1");

        let config = SecurityConfig {
            jwt: Some(JwtConfig {
                enable_jwt: true,
                ..Default::default()
            }),
            mtls: Some(MtlsConfig {
                enable_mtls: true,
                auto_generate: false,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = validate_security_config(&config).await;
        std::env::remove_var("PLEXSPACES_DISABLE_AUTH");

        assert!(result.is_ok()); // Should pass when disabled via env
    }

    #[tokio::test]
    #[serial]
    async fn test_validate_security_config_disabled_in_config() {
        let config = SecurityConfig {
            disable_auth: true,
            oidc: None,
            jwt: Some(JwtConfig {
                enable_jwt: true,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = validate_security_config(&config).await;
        assert!(result.is_ok()); // Should pass when disabled in config
    }

    #[test]
    fn test_generate_ca_certificate() {
        let result = generate_ca_certificate();
        assert!(result.is_ok());

        let cert_pair = result.unwrap();
        assert!(cert_pair.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(cert_pair.cert_pem.contains("END CERTIFICATE"));
        assert!(cert_pair.key_pem.contains("BEGIN") && cert_pair.key_pem.contains("PRIVATE KEY"));
    }

    fn mtls_with_paths(ca: &str, cert: &str, key: &str) -> MtlsConfig {
        MtlsConfig {
            enable_mtls: true,
            ca_certificate_path: ca.to_string(),
            server_certificate_path: cert.to_string(),
            server_key_path: key.to_string(),
            ..Default::default()
        }
    }

    /// The three mTLS path variables for the duration of a test: unset, or pointing into
    /// `dir`. Removes them on drop, also when an assertion fails, so a failing test cannot leak
    /// them into the other `#[serial]` tests. (`plexspaces-test-utils` depends on this crate,
    /// so its `EnvGuard` is not available here.)
    struct MtlsEnv;

    impl MtlsEnv {
        fn unset() -> Self {
            Self::remove_all();
            Self
        }

        fn in_dir(dir: &str) -> Self {
            std::env::set_var(ENV_MTLS_CA_CERT, format!("{dir}/ca.crt"));
            std::env::set_var(ENV_MTLS_SERVER_CERT, format!("{dir}/server.crt"));
            std::env::set_var(ENV_MTLS_SERVER_KEY, format!("{dir}/server.key"));
            Self
        }

        fn remove_all() {
            for var in [ENV_MTLS_CA_CERT, ENV_MTLS_SERVER_CERT, ENV_MTLS_SERVER_KEY] {
                std::env::remove_var(var);
            }
        }
    }

    impl Drop for MtlsEnv {
        fn drop(&mut self) {
            Self::remove_all();
        }
    }

    fn paths(ca: &str, cert: &str, key: &str) -> MtlsFilePaths {
        MtlsFilePaths {
            ca_certificate: ca.to_string(),
            certificate: cert.to_string(),
            private_key: key.to_string(),
        }
    }

    #[test]
    #[serial]
    fn mtls_paths_come_from_the_config_alone() {
        let _env = MtlsEnv::unset();

        let resolved =
            MtlsFilePaths::resolve(&mtls_with_paths(" /c/ca.crt ", "/c/s.crt", "/c/s.key"));

        assert_eq!(resolved, paths("/c/ca.crt", "/c/s.crt", "/c/s.key"));
    }

    #[test]
    #[serial]
    fn mtls_paths_come_from_the_environment_alone() {
        let _env = MtlsEnv::in_dir("/env");

        let resolved = MtlsFilePaths::resolve(&mtls_with_paths("", "  ", ""));

        assert_eq!(
            resolved,
            paths("/env/ca.crt", "/env/server.crt", "/env/server.key")
        );
    }

    #[test]
    #[serial]
    fn mtls_config_paths_win_over_the_environment_per_path() {
        let _env = MtlsEnv::in_dir("/env");

        let resolved = MtlsFilePaths::resolve(&mtls_with_paths("/cfg/ca.crt", "", ""));

        assert_eq!(
            resolved,
            paths("/cfg/ca.crt", "/env/server.crt", "/env/server.key")
        );
    }

    #[test]
    #[serial]
    fn mtls_paths_are_empty_when_nothing_names_them_and_do_not_exist() {
        let _env = MtlsEnv::unset();
        let dir = TempDir::new().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, "x").unwrap();
            path.to_str().unwrap().to_string()
        };

        let unset = MtlsFilePaths::resolve(&MtlsConfig::default());
        assert_eq!(unset, paths("", "", ""));
        assert!(!unset.all_exist());
        assert!(!unset.any_named());
        assert!(paths("", "/x", "").any_named());

        assert!(paths(&file("a"), &file("b"), &file("c")).all_exist());
        assert!(!paths(&file("d"), &file("e"), "/no/such/file").all_exist());
    }

    #[test]
    fn test_generate_server_certificate() {
        let ca_cert = generate_ca_certificate().unwrap();
        let result = generate_server_certificate(&ca_cert);

        assert!(result.is_ok());

        let server_cert = result.unwrap();
        assert!(server_cert.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(server_cert.cert_pem.contains("END CERTIFICATE"));
        assert!(
            server_cert.key_pem.contains("BEGIN") && server_cert.key_pem.contains("PRIVATE KEY")
        );
    }
}
