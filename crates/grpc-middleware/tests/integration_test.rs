// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! # gRPC Middleware Integration Tests
//!
//! ## Purpose
//! End-to-end integration tests for middleware chain with proto config.
//!
//! ## Tests
//! - InterceptorChain creation from proto config
//! - Middleware execution order (priority-based)
//! - Config-driven middleware activation
//! - Auth interceptor with JWT
//! - Metrics collection

use plexspaces_grpc_middleware::chain::InterceptorChain;
use plexspaces_grpc_middleware::jwt_keys::JwtKeyPair;
use plexspaces_proto::grpc::v1::{
    AuthMethod, AuthMiddlewareConfig, InterceptorRequest, MiddlewareConfig, MiddlewareSpec,
    MiddlewareType,
};

/// A fresh ES256 key pair and its public key PEM, the value `jwt_key` expects.
fn es256_key() -> (JwtKeyPair, String) {
    let kp = JwtKeyPair::generate_es256().unwrap();
    let public_pem = kp.public_key_pem().unwrap().to_string();
    (kp, public_pem)
}

/// Signs `claims` as an ES256 JWT with `kp`.
fn es256_sign<T: serde::Serialize>(kp: &JwtKeyPair, claims: &T) -> String {
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256),
        claims,
        kp.encoding_key(),
    )
    .unwrap()
}

#[tokio::test]
async fn test_middleware_chain_from_empty_config() {
    let config = MiddlewareConfig { middleware: vec![] };

    let chain = InterceptorChain::from_config(&config).unwrap();

    // Should still have metrics (always added)
    let context = InterceptorRequest {
        method: "/test.Service/Method".to_string(),
        headers: std::collections::HashMap::new(),
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    let result = chain.before_request(&context).await;
    assert!(result.is_ok(), "Empty chain should allow requests");
}

#[tokio::test]
async fn test_middleware_chain_with_metrics_only() {
    let config = MiddlewareConfig {
        middleware: vec![MiddlewareSpec {
            middleware_type: MiddlewareType::MiddlewareTypeMetrics as i32,
            enabled: true,
            priority: 10,
            config: None, // Metrics doesn't need config
        }],
    };

    let chain = InterceptorChain::from_config(&config).unwrap();

    let context = InterceptorRequest {
        method: "/ActorService/SpawnActor".to_string(),
        headers: std::collections::HashMap::new(),
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    let result = chain.before_request(&context).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_middleware_chain_with_auth_permissive() {
    let auth_config = AuthMiddlewareConfig {
        method: AuthMethod::AuthMethodJwt as i32,
        jwt_key: es256_key().1,
        rbac: None,
        allow_unauthenticated: true, // Permissive mode
        mtls_ca_certificate: String::new(),
        mtls_trusted_services: vec![],
        ..Default::default()
    };

    let config = MiddlewareConfig {
        middleware: vec![MiddlewareSpec {
            middleware_type: MiddlewareType::MiddlewareTypeAuth as i32,
            enabled: true,
            priority: 30,
            config: Some(plexspaces_proto::grpc::v1::middleware_spec::Config::Auth(
                auth_config,
            )),
        }],
    };

    let chain = InterceptorChain::from_config(&config).unwrap();

    // Request without authorization header
    let context = InterceptorRequest {
        method: "/ActorService/SpawnActor".to_string(),
        headers: std::collections::HashMap::new(), // No auth
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    let result = chain.before_request(&context).await;
    assert!(
        result.is_ok(),
        "Permissive mode should allow unauthenticated requests"
    );
}

#[tokio::test]
async fn test_middleware_chain_with_auth_strict() {
    let auth_config = AuthMiddlewareConfig {
        method: AuthMethod::AuthMethodJwt as i32,
        jwt_key: es256_key().1,
        rbac: None,
        allow_unauthenticated: false, // Strict mode
        mtls_ca_certificate: String::new(),
        mtls_trusted_services: vec![],
        ..Default::default()
    };

    let config = MiddlewareConfig {
        middleware: vec![MiddlewareSpec {
            middleware_type: MiddlewareType::MiddlewareTypeAuth as i32,
            enabled: true,
            priority: 30,
            config: Some(plexspaces_proto::grpc::v1::middleware_spec::Config::Auth(
                auth_config,
            )),
        }],
    };

    let chain = InterceptorChain::from_config(&config).unwrap();

    // Request without authorization header
    let context = InterceptorRequest {
        method: "/ActorService/SpawnActor".to_string(),
        headers: std::collections::HashMap::new(), // No auth
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    let result = chain.before_request(&context).await;
    assert!(
        result.is_err(),
        "Strict mode should reject unauthenticated requests"
    );
}

#[tokio::test]
async fn test_middleware_chain_execution_order() {
    // Create chain with multiple middleware
    let config = MiddlewareConfig {
        middleware: vec![
            MiddlewareSpec {
                middleware_type: MiddlewareType::MiddlewareTypeAuth as i32,
                enabled: true,
                priority: 30,
                config: Some(plexspaces_proto::grpc::v1::middleware_spec::Config::Auth(
                    AuthMiddlewareConfig {
                        method: AuthMethod::AuthMethodUnspecified as i32,
                        jwt_key: String::new(),
                        rbac: None,
                        allow_unauthenticated: true,
                        mtls_ca_certificate: String::new(),
                        mtls_trusted_services: vec![],
                        ..Default::default()
                    },
                )),
            },
            MiddlewareSpec {
                middleware_type: MiddlewareType::MiddlewareTypeRateLimit as i32,
                enabled: true,
                priority: 40,
                config: None,
            },
            MiddlewareSpec {
                middleware_type: MiddlewareType::MiddlewareTypeCompression as i32,
                enabled: true,
                priority: 50,
                config: None,
            },
        ],
    };

    let chain = InterceptorChain::from_config(&config).unwrap();

    let context = InterceptorRequest {
        method: "/ActorService/SpawnActor".to_string(),
        headers: std::collections::HashMap::new(),
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    // Should execute in priority order: Metrics(10) -> Auth(30) -> RateLimit(40) -> Compression(50)
    let result = chain.before_request(&context).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_middleware_chain_disabled_middleware_skipped() {
    let config = MiddlewareConfig {
        middleware: vec![MiddlewareSpec {
            middleware_type: MiddlewareType::MiddlewareTypeAuth as i32,
            enabled: false, // Disabled
            priority: 30,
            config: Some(plexspaces_proto::grpc::v1::middleware_spec::Config::Auth(
                AuthMiddlewareConfig {
                    method: AuthMethod::AuthMethodJwt as i32,
                    jwt_key: es256_key().1,
                    rbac: None,
                    allow_unauthenticated: false, // Would deny if enabled
                    mtls_ca_certificate: String::new(),
                    mtls_trusted_services: vec![],
                    ..Default::default()
                },
            )),
        }],
    };

    let chain = InterceptorChain::from_config(&config).unwrap();

    // Request without auth should pass (auth middleware is disabled)
    let context = InterceptorRequest {
        method: "/ActorService/SpawnActor".to_string(),
        headers: std::collections::HashMap::new(),
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    let result = chain.before_request(&context).await;
    assert!(result.is_ok(), "Disabled middleware should be skipped");
}

#[tokio::test]
async fn test_auth_interceptor_with_valid_jwt() {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize)]
    struct Claims {
        sub: String,
        exp: i64,
        iat: i64,
        tenant_id: String,
    }

    // Create a valid JWT
    let (kp, public_pem) = es256_key();
    let claims = Claims {
        sub: "user-123".to_string(),
        exp: (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp(),
        iat: chrono::Utc::now().timestamp(),
        // Tokens without a tenant are rejected (tenant isolation).
        tenant_id: "tenant-1".to_string(),
    };

    let token = es256_sign(&kp, &claims);

    // Create auth interceptor
    let auth_config = AuthMiddlewareConfig {
        method: AuthMethod::AuthMethodJwt as i32,
        jwt_key: public_pem,
        rbac: None,
        allow_unauthenticated: false,
        mtls_ca_certificate: String::new(),
        mtls_trusted_services: vec![],
        ..Default::default()
    };

    let config = MiddlewareConfig {
        middleware: vec![MiddlewareSpec {
            middleware_type: MiddlewareType::MiddlewareTypeAuth as i32,
            enabled: true,
            priority: 30,
            config: Some(plexspaces_proto::grpc::v1::middleware_spec::Config::Auth(
                auth_config,
            )),
        }],
    };

    let chain = InterceptorChain::from_config(&config).unwrap();

    // Request with valid JWT
    let mut headers = std::collections::HashMap::new();
    headers.insert("authorization".to_string(), format!("Bearer {}", token));

    let context = InterceptorRequest {
        method: "/ActorService/SpawnActor".to_string(),
        headers,
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    let result = chain.before_request(&context).await;
    assert!(result.is_ok(), "Valid JWT should be accepted");
}

#[tokio::test]
async fn test_auth_interceptor_with_expired_jwt() {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize)]
    struct Claims {
        sub: String,
        exp: i64,
        iat: i64,
        tenant_id: String,
    }

    // Create an expired JWT (with a tenant, so expiry is the only reason to reject it)
    let (kp, public_pem) = es256_key();
    let claims = Claims {
        sub: "user-123".to_string(),
        exp: (chrono::Utc::now() - chrono::Duration::hours(1)).timestamp(), // Expired
        iat: (chrono::Utc::now() - chrono::Duration::hours(2)).timestamp(),
        tenant_id: "tenant-1".to_string(),
    };

    let token = es256_sign(&kp, &claims);

    // Create auth interceptor
    let auth_config = AuthMiddlewareConfig {
        method: AuthMethod::AuthMethodJwt as i32,
        jwt_key: public_pem,
        rbac: None,
        allow_unauthenticated: false,
        mtls_ca_certificate: String::new(),
        mtls_trusted_services: vec![],
        ..Default::default()
    };

    let config = MiddlewareConfig {
        middleware: vec![MiddlewareSpec {
            middleware_type: MiddlewareType::MiddlewareTypeAuth as i32,
            enabled: true,
            priority: 30,
            config: Some(plexspaces_proto::grpc::v1::middleware_spec::Config::Auth(
                auth_config,
            )),
        }],
    };

    let chain = InterceptorChain::from_config(&config).unwrap();

    // Request with expired JWT
    let mut headers = std::collections::HashMap::new();
    headers.insert("authorization".to_string(), format!("Bearer {}", token));

    let context = InterceptorRequest {
        method: "/ActorService/SpawnActor".to_string(),
        headers,
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    let result = chain.before_request(&context).await;
    assert!(result.is_err(), "Expired JWT should be rejected");
}

#[tokio::test]
async fn test_auth_interceptor_with_invalid_signature() {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize)]
    struct Claims {
        sub: String,
        exp: i64,
        iat: i64,
        tenant_id: String,
    }

    // Create JWT signed with one key
    let (signer, _) = es256_key();
    let claims = Claims {
        sub: "user-123".to_string(),
        exp: (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp(),
        iat: chrono::Utc::now().timestamp(),
        tenant_id: "tenant-1".to_string(),
    };

    let token = es256_sign(&signer, &claims);

    // Create auth interceptor trusting a different key
    let (_, other_public_pem) = es256_key();
    let auth_config = AuthMiddlewareConfig {
        method: AuthMethod::AuthMethodJwt as i32,
        jwt_key: other_public_pem,
        rbac: None,
        allow_unauthenticated: false,
        mtls_ca_certificate: String::new(),
        mtls_trusted_services: vec![],
        ..Default::default()
    };

    let config = MiddlewareConfig {
        middleware: vec![MiddlewareSpec {
            middleware_type: MiddlewareType::MiddlewareTypeAuth as i32,
            enabled: true,
            priority: 30,
            config: Some(plexspaces_proto::grpc::v1::middleware_spec::Config::Auth(
                auth_config,
            )),
        }],
    };

    let chain = InterceptorChain::from_config(&config).unwrap();

    // Request with JWT signed by wrong secret
    let mut headers = std::collections::HashMap::new();
    headers.insert("authorization".to_string(), format!("Bearer {}", token));

    let context = InterceptorRequest {
        method: "/ActorService/SpawnActor".to_string(),
        headers,
        remote_addr: "127.0.0.1:12345".to_string(),
        timestamp: None,
        request_id: ulid::Ulid::new().to_string(),
        peer_certificate: String::new(),
        peer_service_id: String::new(),
    };

    let result = chain.before_request(&context).await;
    assert!(
        result.is_err(),
        "JWT with invalid signature should be rejected"
    );
}
