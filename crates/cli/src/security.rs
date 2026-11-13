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

//! Security-related CLI commands
//!
//! ## Purpose
//! CLI commands for managing security configuration:
//! - Generate mTLS certificates
//! - Generate default release config
//! - Create JWT tokens for API authentication (tenant_id, roles, groups, is_admin)

use anyhow::{Context, Result};
use std::path::PathBuf;

/// Generate mTLS certificates
///
/// ## Purpose
/// Generates CA and server certificates for mTLS authentication.
/// Uses rcgen to create proper X.509 certificates.
///
/// ## Arguments
/// * `output_dir` - Directory to save certificates (default: ./certs)
/// * `ca_common_name` - Common name for CA certificate (default: "PlexSpaces CA")
/// * `server_common_name` - Common name for server certificate (default: "PlexSpaces Server")
/// * `validity_days` - Validity in days for server certificate (default: 90)
pub async fn generate_mtls_certificates(
    output_dir: Option<PathBuf>,
    ca_common_name: Option<String>,
    server_common_name: Option<String>,
    validity_days: Option<u32>,
) -> Result<()> {
    let cert_dir = output_dir.unwrap_or_else(|| PathBuf::from("./certs"));
    let ca_cn = ca_common_name.unwrap_or_else(|| "PlexSpaces CA".to_string());
    let server_cn = server_common_name.unwrap_or_else(|| "PlexSpaces Server".to_string());
    let validity = validity_days.unwrap_or(90);

    // Create directory if it doesn't exist
    std::fs::create_dir_all(&cert_dir).with_context(|| {
        format!(
            "Failed to create certificate directory: {}",
            cert_dir.display()
        )
    })?;

    println!("Generating mTLS certificates in: {}", cert_dir.display());

    let ca = write_ca_certificate(&cert_dir, &ca_cn)?;
    let server_files = write_server_certificate(&cert_dir, &server_cn, validity, &ca)?;
    print_mtls_usage(&ca.cert_path, &server_files.0, &server_files.1);
    Ok(())
}

/// The generated CA: its signing material and where its certificate was written.
struct GeneratedCa {
    cert: rcgen::Certificate,
    key_pair: rcgen::KeyPair,
    cert_path: PathBuf,
}

/// Generates a one-year CA and writes `ca.crt` / `ca.key` into `cert_dir`.
fn write_ca_certificate(cert_dir: &std::path::Path, ca_cn: &str) -> Result<GeneratedCa> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
    use time::OffsetDateTime;

    println!("  → Generating CA certificate...");
    let ca_key_pair = KeyPair::generate().context("Failed to generate CA key pair")?;

    let mut ca_params =
        CertificateParams::new(vec![]).context("Failed to create CA certificate parameters")?;
    ca_params.distinguished_name = DistinguishedName::new();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, ca_cn);
    ca_params
        .distinguished_name
        .push(DnType::OrganizationName, "PlexSpaces");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);

    // rcgen uses time crate, not chrono
    let now = OffsetDateTime::now_utc();
    ca_params.not_before = now;
    ca_params.not_after = now + time::Duration::days(365);

    let ca_cert = ca_params
        .self_signed(&ca_key_pair)
        .context("Failed to generate CA certificate")?;

    let ca_cert_path = cert_dir.join("ca.crt");
    let ca_key_path = cert_dir.join("ca.key");

    std::fs::write(&ca_cert_path, ca_cert.pem().as_bytes())
        .with_context(|| format!("Failed to write CA certificate: {}", ca_cert_path.display()))?;
    std::fs::write(&ca_key_path, ca_key_pair.serialize_pem().as_bytes())
        .with_context(|| format!("Failed to write CA key: {}", ca_key_path.display()))?;

    println!("    ✓ CA certificate: {}", ca_cert_path.display());
    println!("    ✓ CA private key: {}", ca_key_path.display());

    Ok(GeneratedCa {
        cert: ca_cert,
        key_pair: ca_key_pair,
        cert_path: ca_cert_path,
    })
}

/// Generates a server certificate signed by `ca` and writes `server.crt` / `server.key`;
/// returns their paths.
fn write_server_certificate(
    cert_dir: &std::path::Path,
    server_cn: &str,
    validity_days: u32,
    ca: &GeneratedCa,
) -> Result<(PathBuf, PathBuf)> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
    use time::OffsetDateTime;

    println!("  → Generating server certificate...");
    let server_key_pair = KeyPair::generate().context("Failed to generate server key pair")?;

    let mut server_params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .context("Failed to create server certificate parameters")?;
    server_params.distinguished_name = DistinguishedName::new();
    server_params
        .distinguished_name
        .push(DnType::CommonName, server_cn);
    server_params
        .distinguished_name
        .push(DnType::OrganizationName, "PlexSpaces");

    // rcgen uses time crate, not chrono
    let now = OffsetDateTime::now_utc();
    server_params.not_before = now;
    server_params.not_after = now + time::Duration::days(validity_days as i64);

    let server_cert = server_params
        .signed_by(&server_key_pair, &ca.cert, &ca.key_pair)
        .context("Failed to generate server certificate")?;

    let server_cert_path = cert_dir.join("server.crt");
    let server_key_path = cert_dir.join("server.key");

    std::fs::write(&server_cert_path, server_cert.pem().as_bytes()).with_context(|| {
        format!(
            "Failed to write server certificate: {}",
            server_cert_path.display()
        )
    })?;
    std::fs::write(&server_key_path, server_key_pair.serialize_pem().as_bytes())
        .with_context(|| format!("Failed to write server key: {}", server_key_path.display()))?;

    println!("    ✓ Server certificate: {}", server_cert_path.display());
    println!("    ✓ Server private key: {}", server_key_path.display());

    Ok((server_cert_path, server_key_path))
}

/// Tells the operator how to point a node at the generated files. The YAML keys are the ones
/// the release-config loader accepts (it rejects unknown keys).
fn print_mtls_usage(
    ca_cert_path: &std::path::Path,
    server_cert_path: &std::path::Path,
    server_key_path: &std::path::Path,
) {
    println!("\n✅ mTLS certificates generated successfully!");
    println!("\nTo use these certificates, set environment variables:");
    println!("  export PLEXSPACES_MTLS_CA_CERT=\"{}\"", ca_cert_path.display());
    println!("  export PLEXSPACES_MTLS_SERVER_CERT=\"{}\"", server_cert_path.display());
    println!("  export PLEXSPACES_MTLS_SERVER_KEY=\"{}\"", server_key_path.display());
    println!("\nOr configure in release.yaml (the file wins over the environment):");
    println!("  runtime:");
    println!("    security:");
    println!("      mtls:");
    println!("        enable_mtls: true");
    println!("        ca_certificate: \"{}\"", ca_cert_path.display());
    println!("        client_certificate: \"{}\"", server_cert_path.display());
    println!("        client_private_key: \"{}\"", server_key_path.display());
}

/// Generate default release configuration
///
/// ## Purpose
/// Generates a default ReleaseSpec configuration file in YAML format that can be customized.
///
/// ## Arguments
/// * `output_path` - Path to save release config (default: release.yaml)
/// * `release_name` - Release name (default: "plexspaces-cluster")
/// * `release_version` - Release version (default: "1.0.0")
/// * `node_id` - Node ID (default: "node-1")
/// * `listen_addr` - Listen address (default: "0.0.0.0:8000")
pub async fn generate_release_config(
    output_path: Option<PathBuf>,
    release_name: Option<String>,
    release_version: Option<String>,
    node_id: Option<String>,
    listen_addr: Option<String>,
) -> Result<()> {
    use plexspaces_common::release_config::create_default_release_config;

    let output = output_path.unwrap_or_else(|| PathBuf::from("release.yaml"));
    let name = release_name.unwrap_or_else(|| "plexspaces-cluster".to_string());
    let version = release_version.unwrap_or_else(|| "1.0.0".to_string());
    let node = node_id.unwrap_or_else(|| "node-1".to_string());
    let addr = listen_addr.unwrap_or_else(|| "0.0.0.0:8000".to_string());

    println!("Generating default release configuration...");
    println!("  Release: {} v{}", name, version);
    println!("  Node ID: {}", node);
    println!("  Listen Address: {}", addr);

    let release_spec =
        create_default_release_config(name.clone(), version.clone(), node.clone(), addr.clone());

    // Generate YAML manually (proto types don't serialize directly to YAML)
    let cert_dir =
        std::env::var("PLEXSPACES_MTLS_CERT_DIR").unwrap_or_else(|_| "/app/certs".to_string());

    let yaml = build_release_config_yaml(&release_spec, &node, &addr, &cert_dir);

    std::fs::write(&output, yaml.as_bytes())
        .with_context(|| format!("Failed to write release config: {}", output.display()))?;

    println!("✅ Release configuration generated: {}", output.display());
    println!("\nTo use this configuration:");
    println!(
        "  plexspaces start --node-id {} --listen-addr {} --release-config {}",
        node,
        addr,
        output.display()
    );
    println!("\nTo customize security settings:");
    println!(
        "  1. Edit {} and modify the security section",
        output.display()
    );
    println!("  2. Set PLEXSPACES_JWT_PRIVATE_KEY_FILE to a persistent ES256 key file for JWT authentication");
    println!("  3. For mTLS, either:");
    println!("     - Set auto_generate_certs: true (development)");
    println!("     - Or set certificate paths and use plexspaces generate-mtls to create them");

    Ok(())
}

fn build_release_config_yaml(
    release_spec: &plexspaces_proto::node::v1::ReleaseSpec,
    node: &str,
    addr: &str,
    cert_dir: &str,
) -> String {
    let base_dir = "/var/lib/plexspaces";
    [
        release_identity_yaml(release_spec, node, addr),
        runtime_yaml(base_dir, addr),
        security_yaml(cert_dir),
        RELEASE_YAML_TAIL.to_string(),
    ]
    .concat()
}

/// Header, `name`/`version` and the `node` section.
fn release_identity_yaml(
    release_spec: &plexspaces_proto::node::v1::ReleaseSpec,
    node: &str,
    addr: &str,
) -> String {
    format!(
        r#"# PlexSpaces Release Configuration
# Generated by: plexspaces generate-release-config
#
# This file defines the complete system configuration for a PlexSpaces node.
# Customize as needed for your deployment.

name: {}
version: {}
description: "PlexSpaces release for node {}"

node:
  id: {}
  listen_addr: {}
  cluster_seed_nodes: []

"#,
        release_spec.name, release_spec.version, node, node, addr
    )
}

/// Storage directories, shared database, gRPC and health settings.
fn runtime_yaml(base_dir: &str, addr: &str) -> String {
    format!(
        r#"runtime:
  base_dir: "{base_dir}"
  wasm_apps_directory: "{base_dir}/apps"

  db:
    connection_string: "sqlite://{base_dir}/db/plexspaces.db?mode=rwc"
    pool_size: 10
    auto_migrate: true

  grpc:
    enabled: true
    address: {addr}
    max_connections: 100
    keepalive_interval_seconds: 30
    middleware: []

  health:
    heartbeat_interval_seconds: 5
    heartbeat_timeout_seconds: 30
    registry_url: ""

"#
    )
}

/// The `runtime.security` section.
fn security_yaml(cert_dir: &str) -> String {
    format!(
        r#"  security:
    # ES256 (asymmetric) JWT signing. With authentication on, a persistent key is required:
    # set PLEXSPACES_JWT_PRIVATE_KEY_FILE (a missing file is generated and saved) or
    # PLEXSPACES_JWT_PRIVATE_KEY (inline PEM). HS256 secrets are not supported.
    jwt:
      enable_jwt: true
      private_key_file: ""  # reads PLEXSPACES_JWT_PRIVATE_KEY_FILE when empty

    mtls:
      enable_mtls: true
      auto_generate_certs: true  # Auto-generate for development
      cert_dir: "{cert_dir}"
      # Or specify paths for production (the file wins over PLEXSPACES_MTLS_* variables):
      # ca_certificate: "/certs/ca.crt"
      # client_certificate: "/certs/server.crt"
      # client_private_key: "/certs/server.key"

    disable_auth: false  # Production: false, testing: can be enabled via PLEXSPACES_DISABLE_AUTH env var

"#
    )
}

const RELEASE_YAML_TAIL: &str = r#"system_applications: []

applications: []

env: {}

shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 25
  grpc_drain_timeout_seconds: 10
"#;

#[cfg(test)]
mod tests {
    use super::{
        build_release_config_yaml, create_jwt_token, load_signing_key, namespaces_hint,
        JwtTokenSpec,
    };

    fn spec(namespaces: &[&str]) -> JwtTokenSpec {
        JwtTokenSpec {
            tenant_id: "tenant-1".to_string(),
            sub: "cli-user".to_string(),
            namespaces: namespaces.iter().map(|n| n.to_string()).collect(),
            exp_hours: 1,
            ..Default::default()
        }
    }

    #[test]
    fn jwt_create_token_carries_the_namespaces_claim() {
        let key = plexspaces_grpc_middleware::JwtKeyPair::generate_es256().unwrap();
        let claims = spec(&["a", "*"]).into_claims(chrono::Utc::now()).unwrap();
        let token = plexspaces_grpc_middleware::sign_jwt_with_keypair(&key, &claims).unwrap();

        let decoded = plexspaces_grpc_middleware::validate_jwt_token_with_keypair(&key, &token).unwrap();

        assert_eq!(decoded.namespaces, vec!["a".to_string(), "*".to_string()]);
        assert_eq!(decoded.tenant_id, "tenant-1");
    }

    #[test]
    fn jwt_create_without_namespaces_signs_an_empty_claim() {
        let claims = spec(&[]).into_claims(chrono::Utc::now()).unwrap();
        assert!(claims.namespaces.is_empty());
    }

    #[test]
    fn jwt_create_rejects_invalid_namespace_entries() {
        use plexspaces_common::{NamespaceListError, ScopeNameError};
        for (bad, kind) in [
            ("a/b", ScopeNameError::InvalidCharacters),
            ("", ScopeNameError::Empty),
            ("a*", ScopeNameError::InvalidCharacters),
        ] {
            let err = spec(&[bad]).into_claims(chrono::Utc::now()).unwrap_err();
            let cause = err
                .root_cause()
                .downcast_ref::<NamespaceListError>()
                .unwrap_or_else(|| panic!("{bad:?}: not a NamespaceListError: {err:#}"));
            assert_eq!(cause, &NamespaceListError::Entry(kind), "{bad:?}");
        }
    }

    #[test]
    fn jwt_create_rejects_a_reserved_or_invalid_tenant() {
        use plexspaces_common::{ScopeNameError, RESERVED_TENANT_NAMES};
        for reserved in RESERVED_TENANT_NAMES {
            let mut token = spec(&[]);
            token.tenant_id = reserved.to_string();
            let err = token.into_claims(chrono::Utc::now()).unwrap_err();
            let cause = err.root_cause().downcast_ref::<ScopeNameError>();
            assert_eq!(cause, Some(&ScopeNameError::Reserved), "{reserved}");
        }
        let mut empty = spec(&[]);
        empty.tenant_id = String::new();
        assert!(empty.into_claims(chrono::Utc::now()).is_err());
    }

    #[test]
    fn the_hint_appears_only_for_a_non_admin_token_without_namespaces() {
        let claims = |namespaces: &[&str], is_admin: bool| {
            let mut claims = spec(namespaces).into_claims(chrono::Utc::now()).unwrap();
            claims.is_admin = is_admin;
            claims
        };
        let hint = namespaces_hint(&claims(&[], false)).unwrap();
        assert!(hint.contains("--namespaces"), "{hint}");
        assert_eq!(namespaces_hint(&claims(&["a"], false)), None);
        assert_eq!(namespaces_hint(&claims(&[], true)), None);
    }

    #[tokio::test]
    async fn jwt_create_fails_for_a_key_file_that_does_not_exist_and_does_not_create_it() {
        let dir = tempfile::tempdir().unwrap();
        let typo = dir.path().join("jwt-es265.pem");

        let err = create_jwt_token(spec(&[]), Some(typo.to_str().unwrap().to_string()))
            .await
            .unwrap_err();

        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(!typo.exists(), "a mistyped path must not create a key");
    }

    #[test]
    fn jwt_create_names_a_directory_as_not_a_file() {
        let dir = tempfile::tempdir().unwrap();

        let err = load_signing_key(Some(dir.path().to_str().unwrap().to_string()))
            .unwrap_err()
            .to_string();

        assert!(err.contains("is not a file"), "{err}");
        assert!(!err.contains("does not exist"), "{err}");
    }

    #[test]
    fn jwt_create_loads_an_existing_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jwt-es256.pem");
        let node_key = plexspaces_grpc_middleware::JwtKeyPair::load_or_generate(&path).unwrap();

        let loaded = load_signing_key(Some(path.to_str().unwrap().to_string())).unwrap();

        assert_eq!(loaded.kid(), node_key.kid());
    }

    #[tokio::test]
    async fn generated_release_config_uses_base_dir_shared_db_defaults() {
        let release_spec = plexspaces_common::release_config::create_default_release_config(
            "test-release".to_string(),
            "1.0.0".to_string(),
            "node-1".to_string(),
            "0.0.0.0:8000".to_string(),
        );

        let yaml = build_release_config_yaml(&release_spec, "node-1", "0.0.0.0:8000", "/app/certs");

        assert!(yaml.contains("base_dir: \"/var/lib/plexspaces\""));
        assert!(yaml.contains("wasm_apps_directory: \"/var/lib/plexspaces/apps\""));
        assert!(yaml.contains(
            "connection_string: \"sqlite:///var/lib/plexspaces/db/plexspaces.db?mode=rwc\""
        ));
        assert!(!yaml.contains("sqlite:///tmp/plexspaces"));
        assert!(!yaml.contains("node:\n  wasm_apps_directory"));
    }

    /// The generated file must be accepted by the release-config loader, key for key.
    #[tokio::test]
    async fn generated_release_config_parses_with_the_real_keys() {
        let release_spec = plexspaces_common::release_config::create_default_release_config(
            "test-release".to_string(),
            "1.0.0".to_string(),
            "node-1".to_string(),
            "0.0.0.0:8000".to_string(),
        );
        let yaml = build_release_config_yaml(&release_spec, "node-1", "0.0.0.0:8000", "/app/certs");

        for key in ["global_timeout_seconds", "grace_period_seconds", "grpc_drain_timeout_seconds"] {
            assert!(yaml.contains(key), "{key}");
        }
        assert!(yaml.contains("grace_period_seconds: 25"), "default grace period");
        assert!(!yaml.contains("graceful_timeout_seconds"));
        assert!(!yaml.contains("force_timeout_seconds"));
        assert!(!yaml.contains("PLEXSPACES_JWT_SECRET"));
        assert!(!yaml.contains("tenant_id_claim"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.yaml");
        std::fs::write(&path, &yaml).unwrap();
        let loaded = plexspaces_node::config::ConfigLoader::new()
            .load_release_spec(path.to_str().unwrap())
            .await;
        assert!(loaded.is_ok(), "{loaded:?}");
    }
}

/// Loads the key `jwt-create` signs with, resolved by the same rule as the node
/// (`--private-key-file`, else `PLEXSPACES_JWT_PRIVATE_KEY(_FILE)`).
///
/// A named key file must already exist. `JwtKeyPair::from_config` would generate a missing
/// file, which on a mistyped path silently yields tokens signed with a key no node trusts, so
/// the existence check happens here instead of changing the node's first-start behaviour.
fn load_signing_key(
    private_key_file: Option<String>,
) -> Result<plexspaces_grpc_middleware::JwtKeyPair> {
    let (pem, file) = plexspaces_common::resolve_jwt_key_source(
        "",
        private_key_file.as_deref().unwrap_or_default(),
    );
    if pem.is_empty() && file.is_empty() {
        anyhow::bail!(
            "ES256 private key required. Set --private-key-file, or the PLEXSPACES_JWT_PRIVATE_KEY_FILE (file) or PLEXSPACES_JWT_PRIVATE_KEY (inline PEM) environment variable."
        );
    }
    let key_path = std::path::Path::new(&file);
    if pem.is_empty() && !key_path.is_file() {
        if key_path.exists() {
            anyhow::bail!("ES256 private key path {file} is not a file");
        }
        anyhow::bail!("ES256 private key file {file} does not exist");
    }
    plexspaces_grpc_middleware::JwtKeyPair::from_config(&pem, &file, false)
        .context("Failed to load JWT key pair from private key file")
}

/// Create a JWT token for API authentication
///
/// ## Purpose
/// Generates a JWT with tenant_id, roles, groups, and is_admin for use with
/// HTTP (Authorization: Bearer) or gRPC metadata. Token is signed with the
/// ES256 private key and validated by the same key pair on the node.
///
/// ## Arguments
/// * `spec` - The claims to put in the token (see [`JwtTokenSpec`])
/// * `private_key_file` - Path to ES256 PEM file (from --private-key-file or PLEXSPACES_JWT_PRIVATE_KEY_FILE)
pub async fn create_jwt_token(spec: JwtTokenSpec, private_key_file: Option<String>) -> Result<()> {
    let key_pair = load_signing_key(private_key_file)?;
    let claims = spec.into_claims(chrono::Utc::now())?;

    let token = plexspaces_grpc_middleware::sign_jwt_with_keypair(&key_pair, &claims)
        .map_err(|e| anyhow::anyhow!(e))?;

    println!("{}", token);
    eprintln!(
        "Use with HTTP: Authorization: Bearer <token>\n\
         Tenant: {}  Sub: {}  Admin: {}",
        claims.tenant_id, claims.sub, claims.is_admin
    );
    if let Some(hint) = namespaces_hint(&claims) {
        eprintln!("{hint}");
    }
    Ok(())
}

/// The stderr hint for a token that reaches no namespace: no namespaces and not an admin.
fn namespaces_hint(claims: &plexspaces_grpc_middleware::JwtClaims) -> Option<&'static str> {
    (claims.namespaces.is_empty() && !claims.is_admin).then_some(
        "Hint: the token carries no namespaces, so it reaches no namespace. Pass --namespaces a,b (or \"*\" for all).",
    )
}

/// What `jwt-create` puts in a token; also the flattened clap arguments of the subcommand.
///
/// Design decision: a CLI-local struct, not the proto `JwtClaims`. The proto message holds an
/// absolute `exp`, while the command takes a validity in hours, and the token is signed from
/// the serde `JwtClaims` of the middleware crate, so a proto model would need a conversion and
/// still not cover `--exp-hours`. Rejected alternative: seven positional parameters.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct JwtTokenSpec {
    /// Tenant ID (required for multi-tenancy)
    #[arg(long)]
    pub tenant_id: String,
    /// Subject / user ID (default: "cli-user")
    #[arg(long, default_value = "cli-user")]
    pub sub: String,
    /// Comma-separated roles (e.g. admin,user)
    #[arg(long, value_delimiter = ',')]
    pub roles: Vec<String>,
    /// Comma-separated groups (e.g. team-a,team-b)
    #[arg(long, value_delimiter = ',')]
    pub groups: Vec<String>,
    /// Comma-separated namespaces the token may reach (e.g. a,b), or "*" for all namespaces of
    /// the tenant. Without it the token reaches no namespace.
    #[arg(long, value_delimiter = ',')]
    pub namespaces: Vec<String>,
    /// Set is_admin claim to true
    #[arg(long)]
    pub is_admin: bool,
    /// Token validity in hours (default: 24)
    #[arg(long, default_value = "24")]
    pub exp_hours: u32,
}

impl JwtTokenSpec {
    /// The claims for a token issued at `now`.
    ///
    /// The namespace list goes through the shared validator, as at every other issuance path.
    /// The CLI signs with the node's key and so holds the authority to grant anything, which is
    /// why no minter cap applies here.
    fn into_claims(
        self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<plexspaces_grpc_middleware::JwtClaims> {
        // Fixed `true`: only a node with authentication on reads tokens, and it refuses a
        // reserved tenant such as `default` (docs/security.md, "Reserved tenant names").
        plexspaces_common::validate_tenant_name(&self.tenant_id, true)
            .context("Invalid --tenant-id")?;
        plexspaces_common::validate_namespace_entries(&self.namespaces)
            .context("Invalid --namespaces")?;
        let exp = now + chrono::Duration::hours(self.exp_hours as i64);
        Ok(plexspaces_grpc_middleware::JwtClaims {
            sub: self.sub,
            exp: exp.timestamp(),
            iat: now.timestamp(),
            tenant_id: self.tenant_id,
            roles: self.roles,
            groups: self.groups,
            is_admin: self.is_admin,
            namespaces: self.namespaces,
            ..Default::default()
        })
    }
}
