// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! The AWS local environment setup (`setup_aws_local_env`) and [`EnvGuard`], the drop guard
//! for tests that set process environment variables.

/// Sets or removes environment variables for a test and restores them when dropped, also on a
/// panic. The environment is process global: tests that use a guard or read its variables must
/// be `#[serial]`; the guard does not serialize anything (see `docs/testing.md`).
///
/// ```
/// use plexspaces_test_utils::env::EnvGuard;
/// let mut env = EnvGuard::new();
/// env.set("EXAMPLE_GUARD_VAR", "value");
/// assert_eq!(std::env::var("EXAMPLE_GUARD_VAR").unwrap(), "value");
/// drop(env);
/// assert!(std::env::var("EXAMPLE_GUARD_VAR").is_err());
/// ```
#[derive(Default)]
pub struct EnvGuard {
    /// Original value of each touched variable (`None` = it was unset), first touch only.
    saved: Vec<(String, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    /// A guard that has not touched anything yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets `key` to `value` until the guard is dropped.
    pub fn set(&mut self, key: &str, value: impl AsRef<std::ffi::OsStr>) -> &mut Self {
        self.remember(key);
        std::env::set_var(key, value);
        self
    }

    /// Removes `key` until the guard is dropped.
    pub fn unset(&mut self, key: &str) -> &mut Self {
        self.remember(key);
        std::env::remove_var(key);
        self
    }

    fn remember(&mut self, key: &str) {
        if self.saved.iter().all(|(saved_key, _)| saved_key != key) {
            self.saved.push((key.to_string(), std::env::var_os(key)));
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, original) in self.saved.drain(..).rev() {
            match original {
                Some(value) => std::env::set_var(&key, value),
                None => std::env::remove_var(&key),
            }
        }
    }
}

/// Configure environment variables for AWS local testing (LocalStack / DynamoDB Local).
///
/// Sets sensible defaults for AWS credentials and endpoint URLs when not already set.
/// Safe to call multiple times — only sets variables that aren't already present.
///
/// Design decision: this sets both `S3_ENDPOINT_URL` (read by
/// `service_guards::get_s3_endpoint`) and `AWS_ENDPOINT_URL` (the SDK-wide override), so one
/// call serves every caller. Callers that need a specific endpoint pass it explicitly.
pub fn setup_aws_local_env() {
    // Credentials — use existing env if already set (e.g. in real CI)
    if std::env::var("AWS_REGION").is_err() {
        std::env::set_var("AWS_REGION", "us-east-1");
    }
    if std::env::var("AWS_ACCESS_KEY_ID").is_err() {
        std::env::set_var("AWS_ACCESS_KEY_ID", "test");
    }
    if std::env::var("AWS_SECRET_ACCESS_KEY").is_err() {
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
    }

    // Avoid long hangs in `aws_config::load()` when no cloud metadata is reachable.
    if std::env::var("AWS_EC2_METADATA_DISABLED").is_err() {
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    }

    // Endpoint URLs
    if std::env::var("DYNAMODB_ENDPOINT_URL").is_err() {
        std::env::set_var("DYNAMODB_ENDPOINT_URL", "http://localhost:8000");
    }
    if std::env::var("SQS_ENDPOINT_URL").is_err() {
        std::env::set_var("SQS_ENDPOINT_URL", "http://localhost:4566");
    }
    if std::env::var("S3_ENDPOINT_URL").is_err() {
        std::env::set_var("S3_ENDPOINT_URL", "http://localhost:4566");
    }
    if std::env::var("AWS_ENDPOINT_URL").is_err() {
        std::env::set_var("AWS_ENDPOINT_URL", "http://localhost:4566");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_guard_restores_original_values_and_unset_variables_on_drop() {
        std::env::set_var("ENV_GUARD_TEST_KEPT", "original");
        std::env::remove_var("ENV_GUARD_TEST_NEW");
        {
            let mut guard = EnvGuard::new();
            guard
                .set("ENV_GUARD_TEST_KEPT", "first")
                .set("ENV_GUARD_TEST_KEPT", "second")
                .set("ENV_GUARD_TEST_NEW", "value");
            assert_eq!(std::env::var("ENV_GUARD_TEST_KEPT").unwrap(), "second");
            assert_eq!(std::env::var("ENV_GUARD_TEST_NEW").unwrap(), "value");
        }

        assert_eq!(std::env::var("ENV_GUARD_TEST_KEPT").unwrap(), "original");
        assert_eq!(
            std::env::var("ENV_GUARD_TEST_NEW"),
            Err(std::env::VarError::NotPresent)
        );
        std::env::remove_var("ENV_GUARD_TEST_KEPT");
    }

    #[test]
    fn env_guard_unset_is_undone_and_cleanup_survives_a_panic() {
        std::env::set_var("ENV_GUARD_TEST_PANIC", "original");
        let outcome = std::panic::catch_unwind(|| {
            let mut guard = EnvGuard::new();
            guard.unset("ENV_GUARD_TEST_PANIC");
            assert_eq!(
                std::env::var("ENV_GUARD_TEST_PANIC"),
                Err(std::env::VarError::NotPresent)
            );
            panic!("failed assertion");
        });

        assert_eq!(
            outcome.unwrap_err().downcast_ref::<&str>(),
            Some(&"failed assertion")
        );
        assert_eq!(std::env::var("ENV_GUARD_TEST_PANIC").unwrap(), "original");
        std::env::remove_var("ENV_GUARD_TEST_PANIC");
    }

    #[test]
    fn test_setup_aws_local_env_is_idempotent() {
        setup_aws_local_env();
        setup_aws_local_env(); // second call must not panic or overwrite
        assert_eq!(std::env::var("AWS_EC2_METADATA_DISABLED").unwrap(), "true");
        assert!(std::env::var("S3_ENDPOINT_URL").is_ok());
        assert!(std::env::var("AWS_ENDPOINT_URL").is_ok());
    }
}
