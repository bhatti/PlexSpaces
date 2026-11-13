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

//! Tests for JWT authentication middleware (TDD Phase 1.3)

#[cfg(test)]
mod tests {
    use jsonwebtoken::errors::{Error, ErrorKind};
    use jsonwebtoken::{encode, Algorithm, Header};
    use plexspaces_grpc_middleware::auth::AuthInterceptor;
    use plexspaces_grpc_middleware::chain::{Interceptor, InterceptorError};
    use plexspaces_grpc_middleware::jwt_keys::JwtKeyPair;
    use plexspaces_proto::grpc::v1::{AuthMethod, AuthMiddlewareConfig, InterceptorResult};

    // Test JWT claims structure
    #[derive(serde::Serialize, serde::Deserialize)]
    struct TestClaims {
        sub: String,
        exp: i64,
        iat: i64,
        iss: String,
        aud: Vec<String>,
        roles: Vec<String>,
        tenant_id: String,
    }

    fn create_test_jwt(kp: &JwtKeyPair, claims: &TestClaims) -> String {
        encode(&Header::new(Algorithm::ES256), claims, kp.encoding_key()).unwrap()
    }

    /// Strict JWT-method config that verifies tokens against `kp`'s public key.
    fn jwt_config(kp: &JwtKeyPair) -> AuthMiddlewareConfig {
        AuthMiddlewareConfig {
            method: AuthMethod::AuthMethodJwt as i32,
            jwt_key: kp.public_key_pem().unwrap().to_string(),
            rbac: None,
            allow_unauthenticated: false,
            mtls_ca_certificate: String::new(),
            mtls_trusted_services: vec![],
            ..Default::default()
        }
    }

    /// Asserts the interceptor refused the request with an authentication failure caused by
    /// `kind`, so a test cannot pass for an unrelated reason.
    fn assert_rejected_because(
        result: Result<InterceptorResult, InterceptorError>,
        kind: ErrorKind,
    ) {
        let expected = format!("JWT validation failed: {} (", Error::from(kind));
        match result {
            Err(InterceptorError::AuthenticationFailed(message)) => {
                assert!(message.contains(&expected), "expected {expected:?} in {message:?}")
            }
            other => panic!(
                "expected an authentication failure, got {:?}",
                other.map(|r| r.decision)
            ),
        }
    }

    #[tokio::test]
    async fn test_jwt_rejects_invalid_token() {
        // Test that JWT interceptor rejects invalid tokens
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = AuthInterceptor::new(jwt_config(&kp)).unwrap();

        // Create JWT token signed by a different key
        let claims = TestClaims {
            sub: "user123".to_string(),
            exp: chrono::Utc::now().timestamp() + 3600,
            iat: chrono::Utc::now().timestamp(),
            iss: "test-issuer".to_string(),
            aud: vec![],
            roles: vec![],
            tenant_id: "tenant1".to_string(),
        };
        let token = create_test_jwt(&JwtKeyPair::generate_es256().unwrap(), &claims);

        // Create request with invalid JWT token
        let mut headers = std::collections::HashMap::new();
        headers.insert("authorization".to_string(), format!("Bearer {}", token));
        let request = plexspaces_proto::grpc::v1::InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers,
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: String::new(),
            peer_service_id: String::new(),
        };

        // Should reject invalid token
        let result = interceptor.before_request(&request).await;
        assert_rejected_because(result, ErrorKind::InvalidSignature);
    }

    #[tokio::test]
    async fn test_jwt_rejects_expired_token() {
        // Test that JWT interceptor rejects expired tokens
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = AuthInterceptor::new(jwt_config(&kp)).unwrap();

        // Create expired JWT token
        let claims = TestClaims {
            sub: "user123".to_string(),
            exp: chrono::Utc::now().timestamp() - 3600, // 1 hour ago (expired)
            iat: chrono::Utc::now().timestamp() - 7200, // 2 hours ago
            iss: "test-issuer".to_string(),
            aud: vec![],
            roles: vec![],
            tenant_id: "tenant1".to_string(),
        };
        let token = create_test_jwt(&kp, &claims);

        // Create request with expired JWT token
        let mut headers = std::collections::HashMap::new();
        headers.insert("authorization".to_string(), format!("Bearer {}", token));
        let request = plexspaces_proto::grpc::v1::InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers,
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: String::new(),
            peer_service_id: String::new(),
        };

        // Should reject expired token
        let result = interceptor.before_request(&request).await;
        assert_rejected_because(result, ErrorKind::ExpiredSignature);
    }

    #[tokio::test]
    async fn test_jwt_extracts_tenant_id() {
        // Test that JWT interceptor extracts tenant_id from claims and adds to headers
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = AuthInterceptor::new(jwt_config(&kp)).unwrap();

        // Create JWT token with tenant_id
        let claims = TestClaims {
            sub: "user123".to_string(),
            exp: chrono::Utc::now().timestamp() + 3600,
            iat: chrono::Utc::now().timestamp(),
            iss: "test-issuer".to_string(),
            aud: vec![],
            roles: vec!["admin".to_string(), "user".to_string()],
            tenant_id: "tenant-456".to_string(),
        };
        let token = create_test_jwt(&kp, &claims);

        // Create request with JWT token
        let mut headers = std::collections::HashMap::new();
        headers.insert("authorization".to_string(), format!("Bearer {}", token));
        let request = plexspaces_proto::grpc::v1::InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers,
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: String::new(),
            peer_service_id: String::new(),
        };

        // Should allow and extract tenant_id
        let result = interceptor.before_request(&request).await;
        assert!(result.is_ok());
        let decision = result.unwrap();
        assert_eq!(
            decision.decision,
            plexspaces_proto::grpc::v1::InterceptorDecision::InterceptorDecisionAllow as i32
        );

        // Check that tenant_id was added to headers
        assert_eq!(
            decision.modified_headers.get("x-tenant-id"),
            Some(&"tenant-456".to_string())
        );
        assert_eq!(
            decision.modified_headers.get("x-user-id"),
            Some(&"user123".to_string())
        );
        assert_eq!(
            decision.modified_headers.get("x-user-roles"),
            Some(&"admin,user".to_string())
        );
    }

    #[tokio::test]
    async fn test_jwt_handles_missing_tenant_id() {
        // Test that JWT interceptor handles missing tenant_id gracefully
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = AuthInterceptor::new(jwt_config(&kp)).unwrap();

        // Create JWT token without tenant_id
        let claims = TestClaims {
            sub: "user123".to_string(),
            exp: chrono::Utc::now().timestamp() + 3600,
            iat: chrono::Utc::now().timestamp(),
            iss: "test-issuer".to_string(),
            aud: vec![],
            roles: vec![],
            tenant_id: "".to_string(), // Empty tenant_id
        };
        let token = create_test_jwt(&kp, &claims);

        // Create request with JWT token
        let mut headers = std::collections::HashMap::new();
        headers.insert("authorization".to_string(), format!("Bearer {}", token));
        let request = plexspaces_proto::grpc::v1::InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers,
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: String::new(),
            peer_service_id: String::new(),
        };

        // A token without a tenant must be rejected: tenant isolation needs a verified tenant.
        let result = interceptor.before_request(&request).await;
        assert!(
            matches!(
                &result,
                Err(InterceptorError::AuthenticationFailed(m)) if m.contains("missing tenant_id")
            ),
            "empty-tenant JWT must be rejected for its tenant, got {:?}",
            result.map(|r| r.decision)
        );
    }

    #[tokio::test]
    async fn test_jwt_strips_client_supplied_identity_headers() {
        use plexspaces_grpc_middleware::chain::InterceptorChain;
        use plexspaces_grpc_middleware::jwt::IDENTITY_HEADERS;
        use std::sync::Arc;

        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = AuthInterceptor::new(jwt_config(&kp)).unwrap();
        let mut chain = InterceptorChain::new();
        chain.add(Arc::new(interceptor));

        // Token has a tenant but no roles/groups; the client forges every identity header.
        let token = create_test_jwt(
            &kp,
            &TestClaims {
                sub: "user123".to_string(),
                exp: chrono::Utc::now().timestamp() + 3600,
                iat: chrono::Utc::now().timestamp(),
                iss: "test-issuer".to_string(),
                aud: vec![],
                roles: vec![],
                tenant_id: "tenant-real".to_string(),
            },
        );
        let mut headers = std::collections::HashMap::new();
        headers.insert("authorization".to_string(), format!("Bearer {}", token));
        for name in IDENTITY_HEADERS {
            headers.insert(name.to_string(), "forged".to_string());
        }
        let request = plexspaces_proto::grpc::v1::InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers,
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: String::new(),
            peer_service_id: String::new(),
        };

        let out = chain.before_request_headers(&request).await.unwrap();
        assert_eq!(out.get("x-tenant-id").map(String::as_str), Some("tenant-real"));
        assert_eq!(out.get("x-user-id").map(String::as_str), Some("user123"));
        assert_eq!(out.get("x-admin").map(String::as_str), Some("false"));
        // Claims with no roles/groups must leave no client value behind.
        assert!(!out.contains_key("x-user-roles"));
        assert!(!out.contains_key("x-user-groups"));
        assert!(!out.contains_key(plexspaces_actor::NODE_CALLER_HEADER));
        // A token without namespaces reaches none: the forged grant is removed, not replaced.
        assert!(!out.contains_key(plexspaces_actor::ALLOWED_NAMESPACES_HEADER));
    }

    #[tokio::test]
    async fn test_jwt_rejects_node_token_as_user_token() {
        let kp = JwtKeyPair::generate_es256().unwrap();
        let interceptor = AuthInterceptor::new(jwt_config(&kp)).unwrap();
        let token = create_test_jwt(
            &kp,
            &TestClaims {
                sub: "node:n1".to_string(),
                exp: chrono::Utc::now().timestamp() + 60,
                iat: chrono::Utc::now().timestamp(),
                iss: plexspaces_grpc_middleware::NODE_TOKEN_ISSUER.to_string(),
                aud: vec![plexspaces_grpc_middleware::NODE_TOKEN_AUDIENCE.to_string()],
                roles: vec![],
                tenant_id: "plexspaces-node".to_string(),
            },
        );
        let mut headers = std::collections::HashMap::new();
        headers.insert("authorization".to_string(), format!("Bearer {}", token));
        let request = plexspaces_proto::grpc::v1::InterceptorRequest {
            method: "/ActorService/SpawnActor".to_string(),
            headers,
            remote_addr: "127.0.0.1:12345".to_string(),
            timestamp: None,
            request_id: ulid::Ulid::new().to_string(),
            peer_certificate: String::new(),
            peer_service_id: String::new(),
        };
        let result = interceptor.before_request(&request).await;
        assert!(
            matches!(
                &result,
                Err(InterceptorError::AuthenticationFailed(m)) if m.contains("A node token is not a user token")
            ),
            "node token must be refused as a user token, got {:?}",
            result.map(|r| r.decision)
        );
    }
}
