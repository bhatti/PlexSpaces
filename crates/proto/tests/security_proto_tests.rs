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

//! Tests for simplified security.proto (TDD Phase 1.1)

#[cfg(test)]
mod tests {
    use plexspaces_proto::security::v1::{InboundTlsMode, JwtConfig, MtlsConfig, ServiceIdentity};
    use prost_types::Timestamp;

    #[test]
    fn test_service_identity_creation() {
        let identity = ServiceIdentity {
            service_id: "actor-service".to_string(),
            certificate: b"-----BEGIN CERTIFICATE-----\n...".to_vec(),
            private_key: b"-----BEGIN PRIVATE KEY-----\n...".to_vec(),
            expires_at: Some(Timestamp {
                seconds: 1735689600, // Future timestamp
                nanos: 0,
            }),
            allowed_services: vec!["scheduler-service".to_string(), "node-service".to_string()],
        };

        assert_eq!(identity.service_id, "actor-service");
        assert!(!identity.certificate.is_empty());
        assert!(!identity.private_key.is_empty());
        assert_eq!(identity.allowed_services.len(), 2);
    }

    #[test]
    fn test_mtls_config_creation() {
        let config = MtlsConfig {
            enable_mtls: true,
            ca_certificate_path: "/path/to/ca.pem".to_string(),
            server_certificate_path: "/path/to/server.pem".to_string(),
            server_key_path: "/path/to/server.key".to_string(),
            auto_generate: false,
            cert_dir: "/app/certs".to_string(),
            trusted_services: vec!["actor-service".to_string(), "scheduler-service".to_string()],
            certificate_rotation_interval: Some(prost_types::Duration {
                seconds: 86400 * 30, // 30 days
                nanos: 0,
            }),
            inbound_tls_mode: InboundTlsMode::InboundTlsModeOff as i32,
            crl_paths: vec![],
        };

        assert!(config.enable_mtls);
        assert!(!config.ca_certificate_path.is_empty());
        assert_eq!(config.trusted_services.len(), 2);
    }

    #[test]
    fn test_jwt_config_creation() {
        let config = JwtConfig {
            enable_jwt: true,
            issuer: "https://auth.example.com".to_string(),
            jwks_url: "https://auth.example.com/.well-known/jwks.json".to_string(),
            allowed_audiences: vec!["plexspaces-api".to_string(), "plexspaces-admin".to_string()],
            private_key_pem: String::new(),
            private_key_file: String::new(),
            auto_generate_key: true,
        };

        assert!(config.enable_jwt);
        assert_eq!(config.issuer, "https://auth.example.com");
        assert_eq!(config.allowed_audiences.len(), 2);
    }
}
