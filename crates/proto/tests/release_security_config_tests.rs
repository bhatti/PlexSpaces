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

//! Tests for SecurityConfig in release.proto (TDD)

#[cfg(test)]
mod tests {
    use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig, SecurityConfig};
    use plexspaces_proto::prost_types;
    use plexspaces_proto::security::v1::{JwtConfig, MtlsConfig, ServiceIdentity};

    #[test]
    fn test_security_config_creation() {
        let service_identity = ServiceIdentity {
            service_id: "actor-service".to_string(),
            certificate: b"-----BEGIN CERTIFICATE-----\n...".to_vec(),
            private_key: b"-----BEGIN PRIVATE KEY-----\n...".to_vec(),
            expires_at: Some(prost_types::Timestamp {
                seconds: 1735689600,
                nanos: 0,
            }),
            allowed_services: vec!["scheduler-service".to_string()],
        };

        let mtls_config = MtlsConfig {
            enable_mtls: true,
            ca_certificate_path: "/path/to/ca.pem".to_string(),
            server_certificate_path: "/path/to/server.pem".to_string(),
            server_key_path: "/path/to/server.key".to_string(),
            auto_generate: false,
            cert_dir: "/app/certs".to_string(),
            trusted_services: vec!["scheduler-service".to_string()],
            certificate_rotation_interval: Some(prost_types::Duration {
                seconds: 86400 * 30,
                nanos: 0,
            }),
            inbound_tls_mode: 0,
            crl_paths: vec![],
        };

        let jwt_config = JwtConfig {
            enable_jwt: true,
            issuer: "https://auth.example.com".to_string(),
            jwks_url: "https://auth.example.com/.well-known/jwks.json".to_string(),
            allowed_audiences: vec!["plexspaces-api".to_string()],
            private_key_pem: String::new(),
            private_key_file: String::new(),
            auto_generate_key: true,
        };

        let security_config = SecurityConfig {
            service_identity: Some(service_identity),
            mtls: Some(mtls_config),
            jwt: Some(jwt_config),
            disable_auth: false,
            oidc: None,
            allow_insecure_node_transport: false,
            allow_unauthenticated_public_bind: false,
            trusted_proxies: vec![],
            application_seed_node_allowlist: vec![],
            bootstrap_admin: None,
        };

        assert!(security_config.service_identity.is_some());
        assert!(security_config.mtls.is_some());
        assert!(security_config.jwt.is_some());
    }

    #[test]
    fn test_runtime_config_with_security() {
        let security_config = SecurityConfig {
            service_identity: Some(ServiceIdentity {
                service_id: "node-1".to_string(),
                certificate: b"cert".to_vec(),
                private_key: b"key".to_vec(),
                expires_at: None,
                allowed_services: vec![],
            }),
            mtls: None,
            jwt: None,
            disable_auth: false,
            oidc: None,
            allow_insecure_node_transport: false,
            allow_unauthenticated_public_bind: false,
            trusted_proxies: vec![],
            application_seed_node_allowlist: vec![],
            bootstrap_admin: None,
        };

        let runtime_config = RuntimeConfig {
            grpc: None,
            gateway: None,
            services: None,
            health: None,
            security: Some(security_config),
            blob: None,
            db: None,
            locks_provider: None,
            channel_provider: 0,
            mailbox_provider: 0,
            framework_info: None,
            base_dir: String::new(),
            wasm_apps_directory: String::new(),
            default_virtual_actor_config: None,
            save_wasm_apps: false,
            service_links: vec![],
            default_outbound_client_policy: None,
            outbound_policy_templates: std::collections::HashMap::new(),
            static_dirs: vec![],
            metrics: None,
            tuplespace_provider: None,
            keyvalue_provider: None,
            workflow_provider: None,
            workflow_runner: None,
            pools: vec![],
            pool_quota: None,
            outbox: None,
            tasks: vec![],
            task_quota: None,
            secrets: None,
        };

        assert!(runtime_config.security.is_some());
        assert!(runtime_config
            .security
            .as_ref()
            .unwrap()
            .service_identity
            .is_some());
    }

    #[test]
    fn test_release_spec_with_security() {
        let security_config = SecurityConfig {
            service_identity: Some(ServiceIdentity {
                service_id: "my-node".to_string(),
                certificate: b"cert".to_vec(),
                private_key: b"key".to_vec(),
                expires_at: None,
                allowed_services: vec![],
            }),
            mtls: None,
            jwt: None,
            disable_auth: false,
            oidc: None,
            allow_insecure_node_transport: false,
            allow_unauthenticated_public_bind: false,
            trusted_proxies: vec![],
            application_seed_node_allowlist: vec![],
            bootstrap_admin: None,
        };

        let runtime_config = RuntimeConfig {
            grpc: None,
            gateway: None,
            services: None,
            health: None,
            security: Some(security_config),
            blob: None,
            db: None,
            locks_provider: None,
            channel_provider: 0,
            mailbox_provider: 0,
            framework_info: None,
            base_dir: String::new(),
            wasm_apps_directory: String::new(),
            default_virtual_actor_config: None,
            save_wasm_apps: false,
            service_links: vec![],
            default_outbound_client_policy: None,
            outbound_policy_templates: std::collections::HashMap::new(),
            static_dirs: vec![],
            metrics: None,
            tuplespace_provider: None,
            keyvalue_provider: None,
            workflow_provider: None,
            workflow_runner: None,
            pools: vec![],
            pool_quota: None,
            outbox: None,
            tasks: vec![],
            task_quota: None,
            secrets: None,
        };

        let release_spec = ReleaseSpec {
            name: "test-release".to_string(),
            version: "1.0.0".to_string(),
            description: "Test release".to_string(),
            node: None,
            runtime: Some(runtime_config),
            system_applications: vec![],
            applications: vec![],
            env: std::collections::HashMap::new(),
            shutdown: None,
        };

        assert!(release_spec.runtime.is_some());
        assert!(release_spec.runtime.as_ref().unwrap().security.is_some());
    }
}
