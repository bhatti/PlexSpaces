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

//! Tests of the inbound TLS setting of a node: what `runtime.security.mtls.inbound_tls_mode`
//! turns into at startup.

use super::support::*;
use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig, SecurityConfig};
use plexspaces_proto::security::v1::{InboundTlsMode, MtlsConfig};
use plexspaces_proto::storage::v1::SharedDbConfig;

fn spec_with(mtls: MtlsConfig, db: &TestDb) -> ReleaseSpec {
    ReleaseSpec {
        runtime: Some(RuntimeConfig {
            db: Some(SharedDbConfig {
                connection_string: db.url(),
                auto_migrate: true,
                ..Default::default()
            }),
            security: Some(SecurityConfig {
                mtls: Some(mtls),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn node_with(mtls: MtlsConfig, db: &TestDb) -> Arc<Node> {
    Arc::new(
        NodeBuilder::new("inbound-tls-node")
            .with_release_spec(spec_with(mtls, db))
            .with_auth_disabled()
            .with_listen_addr("127.0.0.1:0")
            .build()
            .await,
    )
}

fn generated_pki() -> (
    tempfile::TempDir,
    plexspaces_grpc_middleware::CertificatePaths,
) {
    let dir = tempfile::tempdir().unwrap();
    let generator = plexspaces_grpc_middleware::CertificateGenerator::new(dir.path()).unwrap();
    let paths = generator
        .generate_all("localhost", vec!["localhost".to_string()])
        .unwrap();
    (dir, paths)
}

fn tls_config(
    mode: InboundTlsMode,
    paths: Option<&plexspaces_grpc_middleware::CertificatePaths>,
) -> MtlsConfig {
    let path = |p: &std::path::Path| p.to_str().unwrap().to_string();
    MtlsConfig {
        inbound_tls_mode: mode as i32,
        server_certificate_path: paths.map(|p| path(&p.server_cert)).unwrap_or_default(),
        server_key_path: paths.map(|p| path(&p.server_key)).unwrap_or_default(),
        ca_certificate_path: paths.map(|p| path(&p.ca_cert)).unwrap_or_default(),
        ..Default::default()
    }
}

#[tokio::test]
async fn off_and_an_absent_setting_leave_the_listeners_plain() {
    let db = TestDb::new();
    let off = node_with(tls_config(InboundTlsMode::InboundTlsModeOff, None), &db).await;
    assert!(off.inbound_tls().await.unwrap().is_none());
    let unset = node_with(MtlsConfig::default(), &db).await;
    assert!(unset.inbound_tls().await.unwrap().is_none());
}

#[tokio::test]
async fn tls_and_mutual_tls_load_the_certificate_the_outbound_side_uses() {
    let db = TestDb::new();
    let (_dir, paths) = generated_pki();
    for mode in [
        InboundTlsMode::InboundTlsModeTls,
        InboundTlsMode::InboundTlsModeMtls,
    ] {
        let node = node_with(tls_config(mode.clone(), Some(&paths)), &db).await;
        assert!(node.inbound_tls().await.unwrap().is_some(), "{mode:?}");
    }
}

#[tokio::test]
async fn a_mode_without_its_files_is_a_startup_error_naming_the_key() {
    let db = TestDb::new();
    let (_dir, paths) = generated_pki();
    let mut no_ca = tls_config(InboundTlsMode::InboundTlsModeMtls, Some(&paths));
    no_ca.ca_certificate_path.clear();
    for (mtls, key) in [
        (
            tls_config(InboundTlsMode::InboundTlsModeTls, None),
            "server_certificate_path",
        ),
        (no_ca, "ca_certificate_path"),
    ] {
        let node = node_with(mtls, &db).await;
        let error = node.inbound_tls().await.err().expect(key);
        assert!(error.to_string().contains(key), "{key}: {error}");
    }
}

#[tokio::test]
async fn an_unreadable_or_invalid_certificate_is_a_startup_error() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.pem");
    std::fs::write(&junk, b"not pem").unwrap();
    let junk = junk.to_str().unwrap().to_string();
    let mtls = MtlsConfig {
        inbound_tls_mode: InboundTlsMode::InboundTlsModeTls as i32,
        server_certificate_path: junk.clone(),
        server_key_path: junk,
        ..Default::default()
    };
    let db = TestDb::new();
    let node = node_with(mtls, &db).await;
    let error = node.inbound_tls().await.err().unwrap();
    assert!(error.to_string().contains("inbound TLS"), "{error}");
}

#[tokio::test]
async fn crl_paths_are_refused_without_mutual_tls_and_a_crl_less_file_is_refused_with_it() {
    let db = TestDb::new();
    let (dir, paths) = generated_pki();
    let empty = dir.path().join("empty.crl");
    std::fs::write(&empty, b"").unwrap();
    let crl_paths = vec![empty.to_str().unwrap().to_string()];

    // Plain TLS has no client certificates to revoke: a list there is a misconfiguration.
    let mut tls = tls_config(InboundTlsMode::InboundTlsModeTls, Some(&paths));
    tls.crl_paths = crl_paths.clone();
    let error = node_with(tls, &db).await.inbound_tls().await.err().unwrap();
    assert!(
        error
            .to_string()
            .contains("crl_paths only apply to mode mtls"),
        "{error}"
    );

    // With mTLS the node reads the list: a file with no list must not silently disable revocation.
    let mut mtls = tls_config(InboundTlsMode::InboundTlsModeMtls, Some(&paths));
    mtls.crl_paths = crl_paths;
    let error = node_with(mtls, &db)
        .await
        .inbound_tls()
        .await
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("holds no PEM `X509 CRL` block"),
        "{error}"
    );
}
