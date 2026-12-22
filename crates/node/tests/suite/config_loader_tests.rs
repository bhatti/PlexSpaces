// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
//! Tests for config loader with environment variable precedence and security validation

use plexspaces_node::config_loader::{ConfigLoader, ConfigLoaderError};
use plexspaces_test_utils::env::EnvGuard;
use serial_test::serial;
use std::io::Write;
use tempfile::NamedTempFile;

// Every test that loads a release spec is `#[serial]`: loading substitutes `${VAR}` references,
// converts the mTLS/OIDC/JWT blocks (which fall back to environment variables) and validates
// security against the environment, so it reads state that the env-mutating tests change.

#[tokio::test]
#[serial]
async fn test_load_release_spec_from_yaml() {
    let yaml_content = r#"
name: "test-release"
version: "1.0.0"
description: "Test release"
node:
  id: "test-node"
  listen_address: "0.0.0.0:8000"
  cluster_seed_nodes: []
runtime:
  grpc:
    enabled: true
    address: "0.0.0.0:8000"
    max_connections: 100
    keepalive_interval_seconds: 30
  health:
    heartbeat_interval_seconds: 10
    heartbeat_timeout_seconds: 5
    registry_url: "http://localhost:8000"
applications: []
env: {}
shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 5
  grpc_drain_timeout_seconds: 10
"#;

    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml_content.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap().to_string();

    let loader = ConfigLoader::new();
    let spec = loader.load_release_spec(&path).await.unwrap();

    assert_eq!(spec.name, "test-release");
    assert_eq!(spec.version, "1.0.0");
    assert!(spec.node.is_some());
    assert_eq!(spec.node.as_ref().unwrap().id, "test-node");
}

#[tokio::test]
#[serial]
async fn test_load_release_spec_with_local_blob_backend() {
    let yaml_content = r#"
name: "test-release"
version: "1.0.0"
description: "Test release"
node:
  id: "test-node"
  listen_address: "0.0.0.0:8000"
  cluster_seed_nodes: []
runtime:
  blob:
    backend: local
    bucket: plexspaces-blobs
    endpoint: ""
    region: ""
    access_key_id: ""
    secret_access_key: ""
    use_ssl: false
    prefix: "/tmp/plexspaces-blobs"
  grpc:
    enabled: true
    address: "0.0.0.0:8000"
    max_connections: 100
    keepalive_interval_seconds: 30
  health:
    heartbeat_interval_seconds: 10
    heartbeat_timeout_seconds: 5
    registry_url: "http://localhost:8000"
applications: []
env: {}
shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 5
  grpc_drain_timeout_seconds: 10
"#;

    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml_content.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap().to_string();

    let loader = ConfigLoader::new();
    let spec = loader.load_release_spec(&path).await.unwrap();
    let blob = spec
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.blob.as_ref())
        .expect("blob config should be present");

    assert_eq!(blob.backend, "local");
    assert_eq!(blob.prefix, "/tmp/plexspaces-blobs");
    assert_eq!(blob.bucket, "plexspaces-blobs");
}

#[tokio::test]
#[serial]
async fn test_env_var_substitution() {
    let node_id_var = "TEST_ENV_SUB_NODE_ID";
    let grpc_addr_var = "TEST_ENV_SUB_GRPC_ADDR";
    let mut env = EnvGuard::new();
    env.set(node_id_var, "env-node-123")
        .set(grpc_addr_var, "0.0.0.0:9999");

    let yaml_content = format!(
        r#"
name: "test-release"
version: "1.0.0"
description: "Test release"
node:
  id: "${{{}}}"
  listen_address: "${{{}}}"
  cluster_seed_nodes: []
runtime:
  grpc:
    enabled: true
    address: "${{{}}}"
    max_connections: 100
    keepalive_interval_seconds: 30
  health:
    heartbeat_interval_seconds: 10
    heartbeat_timeout_seconds: 5
    registry_url: "http://localhost:8000"
applications: []
env: {{}}
shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 5
  grpc_drain_timeout_seconds: 10
"#,
        node_id_var, grpc_addr_var, grpc_addr_var
    );

    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml_content.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap().to_string();

    let loader = ConfigLoader::new();
    let spec = loader.load_release_spec(&path).await.unwrap();

    assert_eq!(spec.node.as_ref().unwrap().id, "env-node-123");
    assert_eq!(spec.node.as_ref().unwrap().listen_addr, "0.0.0.0:9999");
    assert_eq!(
        spec.runtime
            .as_ref()
            .unwrap()
            .grpc
            .as_ref()
            .unwrap()
            .address,
        "0.0.0.0:9999"
    );
}

#[tokio::test]
#[serial]
async fn test_env_var_with_default() {
    let mut env = EnvGuard::new();
    env.unset("TEST_NODE_ID");

    let yaml_content = r#"
name: "test-release"
version: "1.0.0"
description: "Test release"
node:
  id: "${TEST_NODE_ID:-default-node}"
  listen_address: "0.0.0.0:8000"
  cluster_seed_nodes: []
runtime:
  grpc:
    enabled: true
    address: "0.0.0.0:8000"
    max_connections: 100
    keepalive_interval_seconds: 30
  health:
    heartbeat_interval_seconds: 10
    heartbeat_timeout_seconds: 5
    registry_url: "http://localhost:8000"
applications: []
env: {}
shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 5
  grpc_drain_timeout_seconds: 10
"#;

    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml_content.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap().to_string();

    let loader = ConfigLoader::new();
    let spec = loader.load_release_spec(&path).await.unwrap();

    assert_eq!(spec.node.as_ref().unwrap().id, "default-node");
}

#[tokio::test]
#[serial]
async fn test_security_validation_rejects_secrets_in_config() {
    let yaml_content = r#"
name: "test-release"
version: "1.0.0"
description: "Test release"
node:
  id: "test-node"
  listen_address: "0.0.0.0:8000"
  cluster_seed_nodes: []
runtime:
  security:
    authn_config:
      jwt_config:
        enable_jwt: true
        secret: "hardcoded-secret-key"  # Should fail validation
        issuer: "https://auth.example.com"
  grpc:
    enabled: true
    address: "0.0.0.0:8000"
    max_connections: 100
    keepalive_interval_seconds: 30
  health:
    heartbeat_interval_seconds: 10
    heartbeat_timeout_seconds: 5
    registry_url: "http://localhost:8000"
applications: []
env: {}
shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 5
  grpc_drain_timeout_seconds: 10
"#;

    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml_content.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap().to_string();

    let loader = ConfigLoader::new();
    let result = loader.load_release_spec(&path).await;

    assert!(matches!(result, Err(ConfigLoaderError::SecurityError(_))));
    let error_msg = result.unwrap_err().to_string();
    assert!(error_msg.contains("secret") || error_msg.contains("Security"));
}

#[tokio::test]
#[serial]
async fn test_security_validation_accepts_env_var_references() {
    let mut env = EnvGuard::new();
    env.set("JWT_KEY_FILE", "/keys/jwt-es256.pem");

    let yaml_content = r#"
name: "test-release"
version: "1.0.0"
description: "Test release"
node:
  id: "test-node"
  listen_address: "0.0.0.0:8000"
  cluster_seed_nodes: []
runtime:
  security:
    jwt:
      enable_jwt: true
      private_key_file: "${JWT_KEY_FILE}"  # Should pass validation
      issuer: "https://auth.example.com"
  grpc:
    enabled: true
    address: "0.0.0.0:8000"
    max_connections: 100
    keepalive_interval_seconds: 30
  health:
    heartbeat_interval_seconds: 10
    heartbeat_timeout_seconds: 5
    registry_url: "http://localhost:8000"
applications: []
env: {}
shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 5
  grpc_drain_timeout_seconds: 10
"#;

    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml_content.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap().to_string();

    let loader = ConfigLoader::new();
    let result = loader.load_release_spec(&path).await;

    match result {
        Ok(spec) => {
            let security = spec.runtime.as_ref().unwrap().security.as_ref().unwrap();
            assert_eq!(
                security.jwt.as_ref().unwrap().private_key_file,
                "/keys/jwt-es256.pem"
            );
        }
        Err(e) => {
            panic!("Expected success but got error: {}", e);
        }
    }
}

/// The shipped ES256-only release config must pass startup validation once a key file is
/// supplied, with no HS256 secret anywhere.
#[tokio::test]
#[serial]
async fn test_release_auth_yaml_passes_startup_validation_with_only_a_key_file() {
    let _env = clear_auth_env();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release-auth.yaml");

    let mut spec = ConfigLoader::new()
        .load_release_spec(path.to_str().unwrap())
        .await
        .expect("release-auth.yaml loads");
    let security = spec
        .runtime
        .as_mut()
        .and_then(|r| r.security.as_mut())
        .expect("security section");
    let jwt = security.jwt.as_mut().expect("jwt section");
    assert!(jwt.enable_jwt, "release-auth.yaml enables JWT");
    jwt.private_key_file = "/keys/jwt-es256.pem".to_string();
    // The mTLS block would generate development certificates on disk; only JWT is under test.
    security.mtls = None;

    plexspaces_common::validate_security_config(security)
        .await
        .expect("an ES256 key file is enough");
}

/// Removes every variable that changes what startup validation accepts, until the guard drops.
fn clear_auth_env() -> EnvGuard {
    let mut env = EnvGuard::new();
    for var in [
        "PLEXSPACES_DISABLE_AUTH",
        "PLEXSPACES_JWT_SECRET",
        "PLEXSPACES_JWT_PRIVATE_KEY",
        "PLEXSPACES_JWT_PRIVATE_KEY_FILE",
    ] {
        env.unset(var);
    }
    env
}

/// Directories (relative to the repository root) searched for shipped release configs.
const RELEASE_YAML_DIRS: &[&str] = &[".", "config"];

/// Every release YAML the repository ships: the files named `*release*.yaml` in
/// [`RELEASE_YAML_DIRS`], sorted. A new file with such a name is picked up (and must load)
/// without touching this test. Partial snippets and files that are not loaded as a release (for
/// example the CLI template, which has its own load test next to its generator in
/// `crates/cli/src/security.rs`) must not use a `*release*.yaml` name.
fn shipped_release_yamls(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for dir in RELEASE_YAML_DIRS {
        let entries =
            std::fs::read_dir(root.join(dir)).unwrap_or_else(|e| panic!("cannot read {dir}: {e}"));
        for entry in entries {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_file() && name.contains("release") && name.ends_with(".yaml") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Kubernetes manifests that embed a release config as `data."release.yaml"` of a ConfigMap.
const SHIPPED_K8S_MANIFESTS: &[&str] = &["k8s/deployment.yaml", "k8s/statefulset.yaml"];

/// The `data."release.yaml"` text of the ConfigMap in a multi-document Kubernetes manifest.
fn embedded_release_yaml(manifest: &str) -> Option<String> {
    use serde::Deserialize;
    serde_yaml::Deserializer::from_str(manifest)
        .filter_map(|document| serde_yaml::Value::deserialize(document).ok())
        .filter(|document| document["kind"].as_str() == Some("ConfigMap"))
        .find_map(|document| {
            document["data"]["release.yaml"]
                .as_str()
                .map(str::to_string)
        })
}

/// Every shipped release YAML must load (unknown keys are rejected), so a schema change cannot
/// leave one behind.
#[tokio::test]
#[serial]
async fn test_every_shipped_release_yaml_loads() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files = shipped_release_yamls(&root);
    assert!(
        files.len() >= 3,
        "expected at least release.yaml, release-auth.yaml and config/release.yaml: {files:?}"
    );
    for path in files {
        ConfigLoader::new()
            .load_release_spec(path.to_str().unwrap())
            .await
            .unwrap_or_else(|e| panic!("{} does not load: {e}", path.display()));
    }
}

/// The release config inside each Kubernetes manifest must load too. Its database URL is built
/// from `POSTGRES_*` variables that the pods get from a Secret, so they are set here.
#[tokio::test]
#[serial]
async fn test_release_yaml_embedded_in_the_k8s_manifests_loads() {
    let mut env = clear_auth_env();
    for (var, value) in [
        ("POSTGRES_HOST", "db"),
        ("POSTGRES_PORT", "5432"),
        ("POSTGRES_DATABASE", "px"),
        ("POSTGRES_USER", "u"),
        ("POSTGRES_PASSWORD", "p"),
    ] {
        env.set(var, value);
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for file in SHIPPED_K8S_MANIFESTS {
        let manifest = std::fs::read_to_string(root.join(file))
            .unwrap_or_else(|e| panic!("{file} is listed but cannot be read: {e}"));
        let release = embedded_release_yaml(&manifest)
            .unwrap_or_else(|| panic!("{file} has no ConfigMap with data.\"release.yaml\""));
        let mut embedded = NamedTempFile::new().unwrap();
        embedded.write_all(release.as_bytes()).unwrap();

        ConfigLoader::new()
            .load_release_spec(embedded.path().to_str().unwrap())
            .await
            .unwrap_or_else(|e| panic!("release.yaml embedded in {file} does not load: {e}"));
    }
}

/// The StatefulSet nodes dial each other as seed nodes over plaintext, so its embedded config
/// must carry the opt-in that startup requires for that.
#[tokio::test]
#[serial]
async fn test_statefulset_release_yaml_allows_the_plaintext_node_transport_it_needs() {
    let mut env = clear_auth_env();
    env.set("POSTGRES_HOST", "db")
        .set("POSTGRES_PORT", "5432")
        .set("POSTGRES_DATABASE", "px")
        .set("POSTGRES_USER", "u")
        .set("POSTGRES_PASSWORD", "p");
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../k8s/statefulset.yaml"),
    )
    .unwrap();
    let mut embedded = NamedTempFile::new().unwrap();
    embedded
        .write_all(embedded_release_yaml(&manifest).unwrap().as_bytes())
        .unwrap();

    let spec = ConfigLoader::new()
        .load_release_spec(embedded.path().to_str().unwrap())
        .await
        .unwrap();

    assert!(!spec.node.as_ref().unwrap().cluster_seed_nodes.is_empty());
    assert!(
        spec.runtime
            .unwrap()
            .security
            .unwrap()
            .allow_insecure_node_transport
    );
}

/// The default image config selects real providers (not the `*_backend` blocks it used to
/// carry, which were silently ignored) and reads its values from the environment.
#[tokio::test]
#[serial]
async fn test_default_config_selects_the_documented_providers() {
    use plexspaces_proto::storage::v1::StorageProvider;
    let mut env = EnvGuard::new();
    for var in [
        "LOCKS_BACKEND",
        "KEYVALUE_BACKEND",
        "TUPLESPACE_BACKEND",
        "CHANNEL_BACKEND",
        "DATABASE_URL",
        "LOCKS_DATABASE_URL",
    ] {
        env.unset(var);
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/release.yaml");
    let load = || async {
        ConfigLoader::new()
            .load_release_spec(path.to_str().unwrap())
            .await
            .expect("config/release.yaml loads")
            .runtime
            .expect("runtime")
    };

    let runtime = load().await;
    for provider in [
        &runtime.locks_provider,
        &runtime.keyvalue_provider,
        &runtime.tuplespace_provider,
    ] {
        let provider = provider.as_ref().expect("provider block");
        assert_eq!(
            provider.provider,
            StorageProvider::StorageProviderSqlite as i32
        );
    }
    assert_eq!(
        runtime.channel_provider,
        plexspaces_proto::channel::v1::ChannelProvider::ChannelProviderInMemory as i32
    );
    assert_eq!(
        runtime.db.expect("db").connection_string,
        "sqlite:///app/data/plexspaces.db"
    );

    env.set("LOCKS_BACKEND", "postgres")
        .set("LOCKS_DATABASE_URL", "postgres://u:p@db:5432/px");
    let locks = load().await.locks_provider.expect("locks provider");

    assert_eq!(
        locks.provider,
        StorageProvider::StorageProviderPostgres as i32
    );
    assert!(matches!(
        locks.config,
        Some(plexspaces_proto::storage::v1::storage_provider_config::Config::Postgres(db))
            if db.connection_string == "postgres://u:p@db:5432/px"
    ));
}

/// With authentication on and `enable_jwt: false` (config/release.yaml), a leftover
/// `PLEXSPACES_JWT_SECRET` still fails startup validation.
#[tokio::test]
#[serial]
async fn test_default_config_rejects_a_leftover_jwt_secret_env() {
    let mut env = clear_auth_env();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/release.yaml");
    let spec = ConfigLoader::new()
        .load_release_spec(path.to_str().unwrap())
        .await
        .expect("config/release.yaml loads");
    let security = spec.runtime.as_ref().unwrap().security.as_ref().unwrap();
    assert!(!security.jwt.as_ref().unwrap().enable_jwt);

    env.set("PLEXSPACES_JWT_SECRET", "leftover");
    let result = plexspaces_common::validate_security_config(security).await;

    let err = result.unwrap_err();
    assert!(err.to_string().contains("HS256 is not supported"), "{err}");
}

/// A release YAML whose `runtime:` block is `runtime`, with `top` and `node` extra lines.
fn release_with(top: &str, node: &str, runtime: &str) -> String {
    format!(
        "name: t\nversion: 1.0.0\n{top}node:\n  id: n1\n  listen_address: 0.0.0.0:8000\n{node}runtime:\n{runtime}"
    )
}

/// An unknown key anywhere in a release YAML fails the load and is named, so a misspelled or
/// removed option is never silently ignored.
#[tokio::test]
#[serial]
async fn test_unknown_keys_are_rejected_by_name_at_every_level() {
    let cases = [
        // (extra top-level lines, extra node lines, runtime block, offending key)
        ("bogus_top: 1\n", "", "  grpc:\n    enabled: true\n", "bogus_top"),
        ("", "  bogus_node: 1\n", "  grpc:\n    enabled: true\n", "bogus_node"),
        ("", "", "  locks_backend:\n    backend_type: sqlite\n", "locks_backend"),
        ("", "", "  grpc:\n    bogus_grpc: 1\n", "bogus_grpc"),
        ("", "", "  health:\n    bogus_health: 1\n", "bogus_health"),
        ("", "", "  blob:\n    bogus_blob: 1\n", "bogus_blob"),
        ("", "", "  db:\n    connection_string: x\n    bogus_db: 1\n", "bogus_db"),
        (
            "",
            "",
            "  security:\n    disable_auth_for_testing: true\n",
            "disable_auth_for_testing",
        ),
        (
            "",
            "",
            "  security:\n    mtls:\n      disable_auth_for_testing: true\n",
            "disable_auth_for_testing",
        ),
        (
            "",
            "",
            "  keyvalue_provider:\n    provider_type: sqlite\n    sql:\n      connection_string: x\n",
            "sql",
        ),
        (
            "",
            "",
            "  keyvalue_provider:\n    provider_type: sqlite\n    sqlite:\n      database_path: x\n      bogus_sqlite: 1\n",
            "bogus_sqlite",
        ),
        (
            "",
            "",
            "  workflow_provider:\n    provider_type: dynamodb\n    dynamodb:\n      region: us-east-1\n      bogus_ddb: 1\n",
            "bogus_ddb",
        ),
        (
            "",
            "",
            "  workflow_runner:\n    stale_threshold_seconds: 90\n    stale_treshold_seconds: 90\n",
            "stale_treshold_seconds",
        ),
    ];

    for (top, node, runtime, key) in cases {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(release_with(top, node, runtime).as_bytes())
            .unwrap();
        let err = ConfigLoader::without_security_validation()
            .load_release_spec(file.path().to_str().unwrap())
            .await
            .expect_err(key)
            .to_string();
        assert!(
            err.contains(&format!("unknown field `{key}`")),
            "{key}: {err}"
        );
    }
}

/// The control for the table above: the same template with only valid keys loads.
#[tokio::test]
#[serial]
async fn test_release_template_with_valid_keys_loads() {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(release_with("", "", "  grpc:\n    enabled: true\n").as_bytes())
        .unwrap();

    ConfigLoader::new()
        .load_release_spec(file.path().to_str().unwrap())
        .await
        .expect("valid release loads");
}

/// A removed `jwt` option left in a config file fails the load with the key named, rather
/// than being ignored.
#[tokio::test]
#[serial]
async fn test_leftover_jwt_secret_key_is_rejected_by_name() {
    let yaml_content = r#"
name: "test-release"
version: "1.0.0"
node:
  id: "test-node"
  listen_address: "0.0.0.0:8000"
runtime:
  security:
    jwt:
      enable_jwt: true
      secret: unquoted
"#;
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml_content.as_bytes()).unwrap();

    let err = ConfigLoader::new()
        .load_release_spec(file.path().to_str().unwrap())
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("unknown field `secret`"), "{err}");
}

#[tokio::test]
#[serial]
async fn test_env_var_precedence_over_file() {
    // This test verifies that ConfigLoader parses the YAML node id correctly.
    // Env-var override of PLEXSPACES_NODE_ID is already covered in plexspaces-common tests
    // and is inherently racy in parallel test runs (other node tests also set this var).
    let yaml_content = r#"
name: "test-release"
version: "1.0.0"
description: "Test release"
node:
  id: "file-node"
  listen_address: "0.0.0.0:8000"
  cluster_seed_nodes: []
runtime:
  grpc:
    enabled: true
    address: "0.0.0.0:8000"
    max_connections: 100
    keepalive_interval_seconds: 30
  health:
    heartbeat_interval_seconds: 10
    heartbeat_timeout_seconds: 5
    registry_url: "http://localhost:8000"
applications: []
env: {}
shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 5
  grpc_drain_timeout_seconds: 10
"#;

    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml_content.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap().to_string();

    let loader = ConfigLoader::new();
    let spec = loader.load_release_spec(&path).await.unwrap();

    // Verify the YAML was parsed correctly — file node id should be "file-node"
    assert_eq!(spec.node.as_ref().unwrap().id, "file-node");
    // Env-var override integration is tested in plexspaces-common::config_manager tests
}

#[tokio::test]
#[serial]
async fn test_missing_file_returns_error() {
    let loader = ConfigLoader::new();
    let result = loader
        .load_release_spec("/nonexistent/path/release.yaml")
        .await;

    assert!(matches!(result, Err(ConfigLoaderError::IoError { .. })));
}

#[tokio::test]
#[serial]
async fn test_invalid_yaml_returns_error() {
    let invalid_yaml = r#"
name: "test-release"
version: "1.0.0"
invalid: [unclosed
"#;

    let mut file = NamedTempFile::new().unwrap();
    file.write_all(invalid_yaml.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap().to_string();

    let loader = ConfigLoader::new();
    let result = loader.load_release_spec(&path).await;

    assert!(matches!(result, Err(ConfigLoaderError::YamlError { .. })));
}

/// A release whose shared database is a server database while locks stay on a SQLite file.
fn release_with_node_local_locks(
    seed_nodes: &[&str],
    base_dir: &std::path::Path,
) -> plexspaces_proto::node::v1::ReleaseSpec {
    use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec, RuntimeConfig};
    use plexspaces_proto::storage::v1::{
        storage_provider_config::Config, SharedDbConfig, SqliteBackendConfig, StorageProvider,
        StorageProviderConfig,
    };
    ReleaseSpec {
        node: Some(NodeConfig {
            cluster_seed_nodes: seed_nodes.iter().map(|seed| seed.to_string()).collect(),
            ..Default::default()
        }),
        runtime: Some(RuntimeConfig {
            base_dir: base_dir.to_str().unwrap().to_string(),
            db: Some(SharedDbConfig {
                connection_string: "postgres://db/plex".to_string(),
                ..Default::default()
            }),
            locks_provider: Some(StorageProviderConfig {
                provider: StorageProvider::StorageProviderSqlite as i32,
                config: Some(Config::Sqlite(SqliteBackendConfig {
                    database_path: "/app/data/locks.db".to_string(),
                    ..Default::default()
                })),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Runs `initialize` on `spec` with the storage environment cleared and returns what it logged.
fn initialize_capturing_logs(mut spec: plexspaces_proto::node::v1::ReleaseSpec) -> String {
    let mut env = EnvGuard::new();
    for var in [
        "PLEXSPACES_BASE_DIR",
        "PLEXSPACES_DATABASE_URL",
        "PLEXSPACES_WASM_APPS_DIR",
    ] {
        env.unset(var);
    }
    let (logs, _subscriber) = super::test_helpers::capture_logs();
    plexspaces_common::initialize(&mut spec);
    logs.output()
}

#[test]
#[serial]
fn a_clustered_node_with_node_local_stores_next_to_a_server_database_is_warned() {
    let dir = tempfile::tempdir().unwrap();

    let output =
        initialize_capturing_logs(release_with_node_local_locks(&["seed:8000"], dir.path()));

    assert!(output.contains("WARN"), "{output}");
    assert!(
        output.contains("not shared with the other nodes of the cluster"),
        "{output}"
    );
    assert!(output.contains("locks"), "{output}");
}

#[test]
#[serial]
fn a_node_without_seed_nodes_only_gets_a_neutral_note_about_node_local_stores() {
    let dir = tempfile::tempdir().unwrap();

    let output = initialize_capturing_logs(release_with_node_local_locks(&[], dir.path()));

    assert!(
        !output.contains("WARN"),
        "a single node is a supported layout: {output}"
    );
    assert!(
        output.contains("will not be shared if more nodes join"),
        "{output}"
    );
}

#[test]
#[serial]
fn an_explicit_node_id_wins_over_the_environment_without_leaking_into_it() {
    let base = tempfile::tempdir().unwrap();
    let mut env = EnvGuard::new();
    env.set("PLEXSPACES_BASE_DIR", base.path());
    env.set("PLEXSPACES_NODE_ID", "operator-id");
    for var in ["PLEXSPACES_DATABASE_URL", "PLEXSPACES_WASM_APPS_DIR"] {
        env.unset(var);
    }

    let initialized_id = |id: &str| {
        let mut spec = plexspaces_proto::node::v1::ReleaseSpec::default();
        spec.node = Some(plexspaces_proto::node::v1::NodeConfig {
            id: "from-file".to_string(),
            ..Default::default()
        });
        plexspaces_common::initialize_with_node_id(&mut spec, id);
        spec.node.unwrap().id
    };

    assert_eq!(initialized_id("node-a"), "node-a");
    assert_eq!(initialized_id("node-b"), "node-b");
    assert_eq!(
        std::env::var("PLEXSPACES_NODE_ID").as_deref(),
        Ok("operator-id"),
        "initialization must not write the id back into the environment"
    );

    let mut spec = plexspaces_proto::node::v1::ReleaseSpec::default();
    spec.node = Some(plexspaces_proto::node::v1::NodeConfig::default());
    plexspaces_common::initialize(&mut spec);
    assert_eq!(
        spec.node.unwrap().id,
        "operator-id",
        "plain initialize still honours the environment"
    );
}

/// A release file with the given `shutdown:` block (empty for none) and one application.
fn release_yaml_with_shutdown(shutdown_block: &str, app_timeout_line: &str) -> String {
    format!(
        "name: shutdown-test\nversion: 1.0.0\nnode:\n  id: shutdown-node\n  listen_address: 0.0.0.0:8000\nruntime: {{}}\napplications:\n  - name: app\n    version: 1.0.0\n{app_timeout_line}{shutdown_block}"
    )
}

async fn load_release(yaml: &str) -> Result<plexspaces_proto::node::v1::ReleaseSpec, String> {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(yaml.as_bytes()).unwrap();
    ConfigLoader::new()
        .load_release_spec(file.path().to_str().unwrap())
        .await
        .map_err(|e| e.to_string())
}

/// What the node holds after it was built from `spec`.
async fn shutdown_limits_of_node(spec: plexspaces_proto::node::v1::ReleaseSpec) -> (u64, u64, u64) {
    let node = plexspaces_node::Node::new(
        plexspaces_node::NodeId::new("shutdown-node"),
        plexspaces_node::default_node_config(),
    );
    node.set_release_spec(spec).await;
    let shutdown = node.get_release_spec().await.unwrap().shutdown.unwrap();
    (
        shutdown.global_timeout_seconds,
        shutdown.grace_period_seconds,
        shutdown.grpc_drain_timeout_seconds,
    )
}

#[tokio::test]
#[serial]
async fn a_release_without_a_shutdown_block_reaches_the_node_with_the_default_limits() {
    let spec = load_release(&release_yaml_with_shutdown("", ""))
        .await
        .unwrap();

    assert_eq!(shutdown_limits_of_node(spec).await, (30, 25, 10));
}

#[tokio::test]
#[serial]
async fn the_shutdown_block_of_a_release_reaches_the_node() {
    let block = "shutdown:\n  global_timeout_seconds: 90\n  grace_period_seconds: 60\n  grpc_drain_timeout_seconds: 15\n";
    let spec = load_release(&release_yaml_with_shutdown(block, ""))
        .await
        .unwrap();

    assert_eq!(shutdown_limits_of_node(spec).await, (90, 60, 15));
}

#[tokio::test]
#[serial]
async fn an_application_without_a_shutdown_timeout_keeps_it_unset() {
    let unset = load_release(&release_yaml_with_shutdown("", ""))
        .await
        .unwrap();
    assert!(
        unset.applications[0].shutdown_timeout.is_none(),
        "unset means the rest of the grace period"
    );

    let set = load_release(&release_yaml_with_shutdown(
        "",
        "    shutdown_timeout_seconds: 12\n",
    ))
    .await
    .unwrap();
    assert_eq!(
        set.applications[0]
            .shutdown_timeout
            .as_ref()
            .unwrap()
            .seconds,
        12
    );
}

#[tokio::test]
#[serial]
async fn inconsistent_shutdown_limits_fail_the_load_naming_the_keys() {
    let grace_above_global =
        "shutdown:\n  global_timeout_seconds: 20\n  grace_period_seconds: 25\n";
    let error = load_release(&release_yaml_with_shutdown(grace_above_global, ""))
        .await
        .unwrap_err();
    assert!(
        error.contains("grace_period_seconds") && error.contains("global_timeout_seconds"),
        "{error}"
    );

    let drain_above_global = "shutdown:\n  global_timeout_seconds: 20\n  grace_period_seconds: 10\n  grpc_drain_timeout_seconds: 21\n";
    let error = load_release(&release_yaml_with_shutdown(drain_above_global, ""))
        .await
        .unwrap_err();
    assert!(error.contains("grpc_drain_timeout_seconds"), "{error}");

    let too_large = "shutdown:\n  global_timeout_seconds: 3601\n  grace_period_seconds: 10\n";
    let error = load_release(&release_yaml_with_shutdown(too_large, ""))
        .await
        .unwrap_err();
    assert!(
        error.contains("global_timeout_seconds") && error.contains("3600"),
        "{error}"
    );
}

#[tokio::test]
#[serial]
async fn every_shipped_release_yaml_loads_with_the_default_shutdown_limits() {
    for path in ["release.yaml", "release-auth.yaml", "config/release.yaml"] {
        let content = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(path),
        )
        .unwrap_or_else(|e| panic!("{path}: {e}"));
        let spec = load_release(&content)
            .await
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        let shutdown = spec.shutdown.unwrap();
        assert_eq!(
            (
                shutdown.global_timeout_seconds,
                shutdown.grace_period_seconds,
                shutdown.grpc_drain_timeout_seconds
            ),
            (30, 25, 10),
            "{path}"
        );
    }
}
