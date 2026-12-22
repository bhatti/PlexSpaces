// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Tests for blob config validation

use plexspaces_blob::BlobConfigExt;
use plexspaces_proto::storage::v1::BlobConfig as ProtoBlobConfig;
use std::env;

fn make_config(backend: &str, bucket: &str, endpoint: &str, region: &str) -> ProtoBlobConfig {
    ProtoBlobConfig {
        backend: backend.to_string(),
        bucket: bucket.to_string(),
        endpoint: endpoint.to_string(),
        region: region.to_string(),
        access_key_id: String::new(),
        secret_access_key: String::new(),
        use_ssl: false,
        prefix: "/plexspaces".to_string(),
        gcp_service_account_json: String::new(),
        azure_account_name: String::new(),
        azure_account_key: String::new(),
        expiry_sweep_interval_seconds: 0,
        expiry_sweep_batch_size: 0,
        expiry_sweep_jitter_percent: None,
    }
}

#[test]
fn test_config_validation_embedded_no_endpoint_required() {
    // embedded backend: endpoint is optional (populated at runtime by EmbeddedObjectStore)
    let config = make_config("embedded", "test-bucket", "", "");
    assert!(config.validate().is_ok());
}

#[test]
fn test_config_validation_embedded_with_endpoint() {
    let config = make_config("embedded", "test-bucket", "http://localhost:9000", "");
    assert!(config.validate().is_ok());
}

#[test]
fn test_config_validation_s3_success() {
    let config = make_config("s3", "test-bucket", "", "us-east-1");
    assert!(config.validate().is_ok());
}

#[test]
fn test_config_validation_invalid_backend() {
    let config = make_config("invalid", "test", "", "");
    assert_eq!(
        config.validate().unwrap_err().to_string(),
        "Configuration error: Invalid backend: invalid"
    );
}

#[test]
fn test_config_validation_empty_bucket_for_s3() {
    let config = make_config("s3", "", "", "us-east-1");
    assert_eq!(
        config.validate().unwrap_err().to_string(),
        "Configuration error: bucket is required"
    );
}

#[test]
fn test_config_validation_s3_no_region() {
    let config = make_config("s3", "test", "", "");
    assert_eq!(
        config.validate().unwrap_err().to_string(),
        "Configuration error: region is required for S3 backend"
    );
}

#[test]
fn test_config_get_access_key_from_env() {
    env::set_var("BLOB_ACCESS_KEY_ID", "test-key");
    env::set_var("BLOB_SECRET_ACCESS_KEY", "test-secret");

    let config = make_config("embedded", "test", "http://localhost:9000", "");
    assert_eq!(config.get_access_key_id(), Some("test-key".to_string()));
    assert_eq!(
        config.get_secret_access_key(),
        Some("test-secret".to_string())
    );

    env::remove_var("BLOB_ACCESS_KEY_ID");
    env::remove_var("BLOB_SECRET_ACCESS_KEY");
}

#[test]
fn test_config_get_access_key_from_config() {
    let mut config = make_config("embedded", "test", "http://localhost:9000", "");
    config.access_key_id = "config-key".to_string();
    config.secret_access_key = "config-secret".to_string();

    assert_eq!(config.get_access_key_id(), Some("config-key".to_string()));
    assert_eq!(
        config.get_secret_access_key(),
        Some("config-secret".to_string())
    );
}

#[test]
fn test_expiry_sweep_defaults_apply_when_unset_and_explicit_values_win() {
    let mut config = make_config("embedded", "b", "", "");
    assert_eq!(
        config.expiry_sweep_interval(),
        std::time::Duration::from_secs(3600)
    );
    assert_eq!(config.expiry_sweep_batch(), 500);

    config.expiry_sweep_interval_seconds = 5;
    config.expiry_sweep_batch_size = 7;
    assert_eq!(
        config.expiry_sweep_interval(),
        std::time::Duration::from_secs(5)
    );
    assert_eq!(config.expiry_sweep_batch(), 7);
}

#[test]
fn test_expiry_sweep_delay_spreads_the_interval_by_the_jitter_and_defaults_to_ten_percent() {
    fn secs(config: &ProtoBlobConfig, unit: f64) -> f64 {
        config.expiry_sweep_delay(unit).as_secs_f64()
    }
    let mut config = make_config("embedded", "b", "", "");
    config.expiry_sweep_interval_seconds = 1000;

    // Unset: 10% either way around the interval.
    assert_eq!(config.expiry_sweep_jitter(), 10);
    assert_eq!(
        (secs(&config, 0.0), secs(&config, 0.5), secs(&config, 1.0)),
        (900.0, 1000.0, 1100.0)
    );

    // An explicit percent wins; 0 turns the spread off.
    config.expiry_sweep_jitter_percent = Some(50);
    assert_eq!((secs(&config, 0.0), secs(&config, 1.0)), (500.0, 1500.0));
    config.expiry_sweep_jitter_percent = Some(0);
    assert_eq!(
        (secs(&config, 0.0), secs(&config, 0.3), secs(&config, 1.0)),
        (1000.0, 1000.0, 1000.0)
    );
}

#[test]
fn test_a_jitter_above_a_hundred_percent_is_rejected_and_never_panics_the_delay() {
    let mut config = make_config("embedded", "b", "", "");
    config.expiry_sweep_interval_seconds = 1000;
    config.expiry_sweep_jitter_percent = Some(150);

    assert!(matches!(
        config.validate(),
        Err(plexspaces_blob::BlobError::ConfigError(_))
    ));
    // Unvalidated configs are clamped to 100%: the delay stays non-negative.
    assert_eq!(config.expiry_sweep_delay(0.0).as_secs_f64(), 0.0);
}
