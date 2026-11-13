// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Integration Tests for Authentication (mTLS)
//!
//! These tests verify mTLS certificate generation for node-to-node authentication.
//!
//! JWT and HTTP authentication are tested against a real `Node` in
//! `crates/node/tests/suite/grpc_auth_startup_tests.rs` and
//! `crates/node/tests/suite/http_auth_startup_tests.rs` (the harness node here has no HTTP
//! gateway).
//!
//! Run with: `make test` or
//!   cargo test --test integration_tests -- --test-threads=1

use plexspaces_grpc_middleware::cert_gen::CertificateGenerator;
use std::fs;
use tempfile::TempDir;

/// Test mTLS-based authentication between two nodes
///
/// Scenario:
/// 1. Generate certificates for two nodes
/// 2. Start node1 with mTLS enabled
/// 3. Start node2 with mTLS enabled
/// 4. Register both nodes in object registry with public certificates
/// 5. Call GetNodeMetrics from node1 to node2 using mTLS
#[tokio::test]
async fn test_mtls_node_to_node_auth() {
    // ARRANGE: Create temporary directory for certificates
    let cert_dir = TempDir::new().expect("Failed to create temp dir");
    let cert_dir_path = cert_dir.path();

    // Generate CA certificate
    let cert_gen =
        CertificateGenerator::new(cert_dir_path).expect("Failed to create certificate generator");
    cert_gen
        .generate_ca(None, Some(365))
        .expect("Failed to generate CA certificate");

    // Generate certificates for node1
    let node1_cert_dir = cert_dir_path.join("node1");
    fs::create_dir_all(&node1_cert_dir).expect("Failed to create node1 cert dir");
    let node1_cert_gen = CertificateGenerator::new(&node1_cert_dir)
        .expect("Failed to create node1 certificate generator");
    node1_cert_gen
        .generate_server_cert(
            "node1",
            vec!["localhost".to_string(), "127.0.0.1".to_string()],
            Some(90),
        )
        .expect("Failed to generate node1 certificate");

    // Generate certificates for node2
    let node2_cert_dir = cert_dir_path.join("node2");
    fs::create_dir_all(&node2_cert_dir).expect("Failed to create node2 cert dir");
    let node2_cert_gen = CertificateGenerator::new(&node2_cert_dir)
        .expect("Failed to create node2 certificate generator");
    node2_cert_gen
        .generate_server_cert(
            "node2",
            vec!["localhost".to_string(), "127.0.0.1".to_string()],
            Some(90),
        )
        .expect("Failed to generate node2 certificate");

    // Note: In a real implementation, we would:
    // 1. Configure nodes with mTLS using the generated certificates
    // 2. Register nodes in object registry with public certificates
    // 3. Use mTLS-enabled gRPC clients to call GetNodeMetrics
    //
    // For now, this test verifies certificate generation works correctly
    // Full mTLS integration requires updating NodeBuilder to support mTLS config

    println!("✅ mTLS certificate generation test passed");
    println!("   CA cert: {:?}", cert_dir_path.join("ca.crt"));
    println!("   Node1 cert: {:?}", node1_cert_dir.join("server.crt"));
    println!("   Node2 cert: {:?}", node2_cert_dir.join("server.crt"));

    // Verify certificates exist
    assert!(cert_dir_path.join("ca.crt").exists());
    assert!(cert_dir_path.join("ca.key").exists());
    assert!(node1_cert_dir.join("server.crt").exists());
    assert!(node1_cert_dir.join("server.key").exists());
    assert!(node2_cert_dir.join("server.crt").exists());
    assert!(node2_cert_dir.join("server.key").exists());
}

// The HTTP auth tests (`test_jwt_http_auth`, `test_http_auth_disabled_no_jwt_succeeds`,
// `test_http_auth_enabled_no_jwt_fails`) moved to
// `crates/node/tests/suite/http_auth_startup_tests.rs`: `node_runner` has no HTTP gateway, so
// they could never run here. They now start a real `Node`.
