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

//! Integration tests for security configuration validation

use plexspaces_common::security_validator::{validate_security_config, SecurityValidationError};
use plexspaces_proto::node::v1::SecurityConfig;
use plexspaces_proto::security::v1::{JwtConfig, MtlsConfig};
use plexspaces_services::service_locator::ServiceLocatorImpl;
use plexspaces_test_utils::env::EnvGuard;
use serial_test::serial;
use tempfile::TempDir;

/// A guard with every variable the validator reads in `names` removed until it drops. The
/// tests that use it are `#[serial]`: the environment is process global.
fn env_without(names: &[&str]) -> EnvGuard {
    let mut env = EnvGuard::new();
    for name in names {
        env.unset(name);
    }
    env
}

#[tokio::test]
#[serial]
async fn test_security_config_validation_jwt_missing_key() {
    let _env = env_without(&[
        "PLEXSPACES_JWT_SECRET",
        "PLEXSPACES_JWT_PRIVATE_KEY",
        "PLEXSPACES_JWT_PRIVATE_KEY_FILE",
        "PLEXSPACES_DISABLE_AUTH",
    ]);

    let config = SecurityConfig {
        jwt: Some(JwtConfig {
            enable_jwt: true,
            ..Default::default()
        }),
        disable_auth: false,
        oidc: None,
        ..Default::default()
    };

    assert!(matches!(
        validate_security_config(&config).await.unwrap_err(),
        SecurityValidationError::MissingJwtPrivateKey
    ));
}

#[tokio::test]
#[serial]
async fn test_security_config_validation_mtls_missing_certs() {
    let _env = env_without(&[
        "PLEXSPACES_MTLS_CA_CERT",
        "PLEXSPACES_MTLS_SERVER_CERT",
        "PLEXSPACES_MTLS_SERVER_KEY",
        "PLEXSPACES_DISABLE_AUTH",
    ]);

    let config = SecurityConfig {
        mtls: Some(MtlsConfig {
            enable_mtls: true,
            auto_generate: false,
            ca_certificate_path: "/nonexistent/ca.crt".to_string(),
            server_certificate_path: "/nonexistent/server.crt".to_string(),
            server_key_path: "/nonexistent/server.key".to_string(),
            ..Default::default()
        }),
        disable_auth: false,
        oidc: None,
        ..Default::default()
    };

    match validate_security_config(&config).await.unwrap_err() {
        SecurityValidationError::MissingCaCertificate(path) => {
            assert_eq!(path, "/nonexistent/ca.crt")
        }
        e => panic!("Unexpected error: {:?}", e),
    }
}

#[tokio::test]
#[serial]
async fn test_security_config_validation_mtls_auto_generate() {
    let _env = env_without(&["PLEXSPACES_DISABLE_AUTH"]);

    let temp_dir = TempDir::new().unwrap();
    let cert_dir = temp_dir.path().to_str().unwrap();

    let config = SecurityConfig {
        mtls: Some(MtlsConfig {
            enable_mtls: true,
            auto_generate: true,
            cert_dir: cert_dir.to_string(),
            ..Default::default()
        }),
        disable_auth: false,
        oidc: None,
        ..Default::default()
    };

    let service_locator = ServiceLocatorImpl::new();
    service_locator.register_security_config(config).await.expect("valid security config");

    assert!(std::path::Path::new(&format!("{}/ca.crt", cert_dir)).exists());
    assert!(std::path::Path::new(&format!("{}/server.crt", cert_dir)).exists());
    assert!(std::path::Path::new(&format!("{}/server.key", cert_dir)).exists());

    let ca_cert = std::fs::read_to_string(format!("{}/ca.crt", cert_dir)).unwrap();
    assert!(ca_cert.contains("BEGIN CERTIFICATE"));
}

#[tokio::test]
#[serial]
async fn test_security_config_validation_jwt_jwks_only_is_rejected() {
    let _env = env_without(&[
        "PLEXSPACES_JWT_SECRET",
        "PLEXSPACES_JWT_PRIVATE_KEY",
        "PLEXSPACES_JWT_PRIVATE_KEY_FILE",
        "PLEXSPACES_DISABLE_AUTH",
    ]);

    let config = SecurityConfig {
        jwt: Some(JwtConfig {
            enable_jwt: true,
            jwks_url: "https://auth.example.com/.well-known/jwks.json".to_string(),
            ..Default::default()
        }),
        disable_auth: false,
        oidc: None,
        ..Default::default()
    };

    assert!(matches!(
        validate_security_config(&config).await.unwrap_err(),
        SecurityValidationError::MissingJwtPrivateKey
    ));
}

#[tokio::test]
#[serial]
async fn test_security_config_validation_jwt_key_file_without_secret() {
    let _env = env_without(&["PLEXSPACES_JWT_SECRET", "PLEXSPACES_DISABLE_AUTH"]);

    let config = SecurityConfig {
        jwt: Some(JwtConfig {
            enable_jwt: true,
            private_key_file: "/keys/jwt-es256.pem".to_string(),
            ..Default::default()
        }),
        disable_auth: false,
        oidc: None,
        ..Default::default()
    };

    // Registration of an invalid config would end the process, so prove it valid first.
    validate_security_config(&config).await.unwrap();
    let service_locator = ServiceLocatorImpl::new();
    service_locator.register_security_config(config).await.expect("valid security config");
}
