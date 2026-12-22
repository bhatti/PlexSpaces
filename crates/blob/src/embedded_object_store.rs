// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Embedded S3-compatible object store process manager.
//!
//! Starts a local S3-compatible object store subprocess when no external blob endpoint is
//! configured, so blob storage works with no external dependencies.
//!
//! The binary defaults to `rustfs` (tested against 1.1.0); set `EMBEDDED_OBJECT_STORE_BIN` to
//! use another S3-compatible server. It is started as
//! `<bin> server --address HOST:PORT <DATA_DIR>` with the generated credentials in
//! `RUSTFS_ACCESS_KEY` / `RUSTFS_SECRET_KEY`, so it must take the data directory positionally
//! and read those variables.
//!
//! The server refuses anonymous requests, so every start generates a fresh key pair, which
//! [`EmbeddedObjectStore::access_key`] and [`EmbeddedObjectStore::secret_key`] expose to the
//! blob client. The endpoint is bound to the loopback interface and the data directory is
//! temporary, so the credentials never outlive the process.
//!
//! ```rust,no_run
//! use plexspaces_blob::embedded_object_store::EmbeddedObjectStore;
//!
//! # async fn example() -> Result<(), plexspaces_blob::BlobError> {
//! // The store keeps the subprocess alive; dropping it stops the process.
//! let store = EmbeddedObjectStore::start(9100).await?;
//! println!("S3 endpoint: {}", store.s3_endpoint);
//! # Ok(())
//! # }
//! ```

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::time::{sleep, timeout};

use crate::BlobError;

/// Default binary name for the embedded object store implementation.
pub const DEFAULT_EMBEDDED_BIN: &str = "rustfs";

/// Environment variable to override the embedded object store binary path.
pub const EMBEDDED_BIN_ENV: &str = "EMBEDDED_OBJECT_STORE_BIN";

/// How much of the subprocess's stderr is kept for the readiness error: the tail, because the
/// reason a server dies is printed last.
const STDERR_TAIL_BYTES: usize = 4096;

/// Manages an embedded S3-compatible object store subprocess.
///
/// Spawns the configured server binary with an S3 API endpoint on `s3_port`.
/// Data is stored in a temporary directory that is cleaned up when the manager is dropped.
/// The subprocess is killed when this struct is dropped.
pub struct EmbeddedObjectStore {
    process: Child,
    /// S3-compatible endpoint URL, e.g. "http://127.0.0.1:9100"
    pub s3_endpoint: String,
    /// Access key generated for this process; the server refuses anonymous access.
    pub access_key: String,
    /// Secret key generated for this process.
    pub secret_key: String,
    _data_dir: tempfile::TempDir,
}

/// Tail of a subprocess's stderr, filled by a task that keeps draining the pipe so the server
/// never blocks on a full one.
struct StderrTail {
    buffer: Arc<Mutex<Vec<u8>>>,
    reader: tokio::task::JoinHandle<()>,
}

impl StderrTail {
    fn capture(mut stderr: tokio::process::ChildStderr) -> Self {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&buffer);
        let reader = tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let mut tail = sink.lock().unwrap_or_else(|p| p.into_inner());
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > STDERR_TAIL_BYTES {
                    let excess = tail.len() - STDERR_TAIL_BYTES;
                    tail.drain(..excess);
                }
            }
        });
        Self { buffer, reader }
    }

    /// Waits (briefly) for the reader to reach end of file, which a dead process guarantees, so
    /// the text includes everything the process wrote before it exited.
    async fn drained(&mut self) {
        let _ = timeout(Duration::from_secs(1), &mut self.reader).await;
    }

    fn text(&self) -> String {
        let tail = self.buffer.lock().unwrap_or_else(|p| p.into_inner());
        String::from_utf8_lossy(&tail).trim().to_string()
    }
}

/// A fresh random key pair; ULIDs carry 80 random bits each and the secret joins two.
fn generate_credentials() -> (String, String) {
    (
        format!("px{}", ulid::Ulid::new()),
        format!("{}{}", ulid::Ulid::new(), ulid::Ulid::new()),
    )
}

impl EmbeddedObjectStore {
    /// Start an embedded S3-compatible object store on `s3_port`.
    ///
    /// Looks for the server binary via [`EMBEDDED_BIN_ENV`] env var or PATH.
    /// Polls readiness by sending HTTP requests to the S3 port; returns an error carrying the
    /// server's last stderr output if the binary is missing, exits early, or does not become
    /// ready within 15 seconds (`EMBEDDED_OBJECT_STORE_READY_TIMEOUT_SECS` overrides).
    pub async fn start(s3_port: u16) -> Result<Self, BlobError> {
        let bin =
            std::env::var(EMBEDDED_BIN_ENV).unwrap_or_else(|_| DEFAULT_EMBEDDED_BIN.to_string());
        Self::start_with_bin(&bin, s3_port).await
    }

    async fn start_with_bin(bin: &str, s3_port: u16) -> Result<Self, BlobError> {
        if which::which(bin).is_err() {
            return Err(BlobError::ConfigError(format!(
                "Embedded object store binary '{}' not found in PATH. \
                Install via: cargo install rustfs  |  \
                download from https://github.com/rustfs/rustfs/releases. \
                Or set {} env var to the binary path.",
                bin, EMBEDDED_BIN_ENV
            )));
        }

        let data_dir = tempfile::TempDir::new().map_err(|e| {
            BlobError::ConfigError(format!(
                "Failed to create embedded object store temp dir: {}",
                e
            ))
        })?;
        let (access_key, secret_key) = generate_credentials();

        tracing::info!(
            bin = %bin,
            port = s3_port,
            data_dir = %data_dir.path().display(),
            "Starting embedded object store"
        );

        let mut process = tokio::process::Command::new(bin)
            .arg("server")
            .arg("--address")
            .arg(format!("127.0.0.1:{}", s3_port))
            .arg(data_dir.path())
            .env("RUSTFS_ACCESS_KEY", &access_key)
            .env("RUSTFS_SECRET_KEY", &secret_key)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                BlobError::ConfigError(format!(
                    "Failed to spawn embedded object store process '{}': {}",
                    bin, e
                ))
            })?;
        let mut stderr = process
            .stderr
            .take()
            .map(StderrTail::capture)
            .ok_or_else(|| BlobError::ConfigError("embedded object store has no stderr".into()))?;

        let s3_endpoint = format!("http://127.0.0.1:{}", s3_port);

        Self::wait_until_ready(&mut process, &mut stderr, &s3_endpoint).await?;

        tracing::info!(endpoint = %s3_endpoint, "Embedded object store is ready");

        Ok(Self {
            process,
            s3_endpoint,
            access_key,
            secret_key,
            _data_dir: data_dir,
        })
    }

    /// Polls the S3 endpoint until it responds, the process exits, or the deadline passes.
    /// Retries on connection-refused; fails fast on other errors after first attempt. Every
    /// failure names the server's last stderr output, which says why it did not start.
    async fn wait_until_ready(
        process: &mut Child,
        stderr: &mut StderrTail,
        s3_endpoint: &str,
    ) -> Result<(), BlobError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .no_proxy()
            .build()
            .map_err(|e| BlobError::ConfigError(format!("Failed to build HTTP client: {}", e)))?;

        let health_url = format!("{}/", s3_endpoint);
        let deadline_secs: u64 = std::env::var("EMBEDDED_OBJECT_STORE_READY_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15);

        let ready = timeout(Duration::from_secs(deadline_secs), async {
            loop {
                if let Ok(Some(status)) = process.try_wait() {
                    return Err(format!(
                        "Embedded object store exited before it was ready ({status})"
                    ));
                }
                match client.get(&health_url).send().await {
                    // A foreign listener on the port answers too; our server must still be up.
                    Ok(_) => match process.try_wait() {
                        Ok(Some(status)) => {
                            return Err(format!(
                                "Embedded object store exited before it was ready ({status})"
                            ))
                        }
                        _ => return Ok(()),
                    },
                    Err(e) => {
                        // Only retry on connection errors; other errors (e.g. bad config) fail fast.
                        if !e.is_connect() && !e.is_timeout() {
                            return Err(format!(
                                "Embedded object store at {s3_endpoint} returned an unexpected error: {e}"
                            ));
                        }
                        tracing::debug!(error = %e, endpoint = %s3_endpoint, "Waiting for embedded object store to start");
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        })
        .await;

        let what = match ready {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(what)) => what,
            Err(_elapsed) => format!(
                "Embedded object store did not become ready within {deadline_secs}s at {s3_endpoint}"
            ),
        };
        if matches!(process.try_wait(), Ok(Some(_))) {
            stderr.drained().await;
        }
        let text = stderr.text();
        Err(BlobError::ConfigError(format!(
            "{what}; server stderr: {}",
            if text.is_empty() { "(none)" } else { &text }
        )))
    }
}

impl Drop for EmbeddedObjectStore {
    fn drop(&mut self) {
        tracing::info!(endpoint = %self.s3_endpoint, "Stopping embedded object store");
        let _ = self.process.start_kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in server: records how it was started, prints a reason on stderr, and exits.
    fn failing_server(dir: &std::path::Path) -> std::path::PathBuf {
        let script = dir.join("fake-store");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 echo \"$@\" > {dir}/args\n\
                 echo \"$RUSTFS_ACCESS_KEY $RUSTFS_SECRET_KEY\" > {dir}/creds\n\
                 echo 'fatal: address already in use' >&2\n\
                 exit 3\n",
                dir = dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[tokio::test]
    async fn test_binary_missing_returns_error() {
        let result =
            EmbeddedObjectStore::start_with_bin("/nonexistent/object_store_binary_xyzzy", 19000)
                .await;
        match result {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("binary '/nonexistent/object_store_binary_xyzzy' not found in PATH"),
                    "unexpected error: {}",
                    msg
                );
            }
            Ok(_) => panic!("expected error when binary is missing"),
        }
    }

    #[tokio::test]
    async fn a_server_that_dies_reports_its_exit_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let bin = failing_server(dir.path());
        let err = match EmbeddedObjectStore::start_with_bin(bin.to_str().unwrap(), 19001).await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a server that exits is not ready"),
        };
        assert!(err.contains("exited before it was ready"), "{err}");
        assert!(err.contains("address already in use"), "{err}");
    }

    #[tokio::test]
    async fn the_server_gets_a_positional_data_dir_and_generated_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let bin = failing_server(dir.path());
        let _ = EmbeddedObjectStore::start_with_bin(bin.to_str().unwrap(), 19002).await;

        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(
            args.starts_with("server --address 127.0.0.1:19002 /"),
            "{args}"
        );
        assert!(!args.contains("--data"), "{args}");
        let creds = std::fs::read_to_string(dir.path().join("creds")).unwrap();
        let (access, secret) = creds.trim().split_once(' ').expect("two credentials");
        assert!(access.len() >= 8 && secret.len() >= 32, "{creds}");
    }

    #[test]
    fn each_start_generates_a_different_key_pair() {
        assert_ne!(generate_credentials(), generate_credentials());
    }

    /// Runs against a real server when `EMBEDDED_OBJECT_STORE_BIN` names one (CI image with
    /// rustfs installed); a machine without one has nothing to start.
    #[tokio::test]
    #[ignore = "needs a real server: set EMBEDDED_OBJECT_STORE_BIN"]
    async fn a_real_server_starts_and_refuses_anonymous_requests() {
        let bin = std::env::var(EMBEDDED_BIN_ENV)
            .expect("EMBEDDED_OBJECT_STORE_BIN must be set for this test");
        let store = EmbeddedObjectStore::start_with_bin(&bin, 19003)
            .await
            .expect("the configured server starts");
        assert!(!store.access_key.is_empty() && !store.secret_key.is_empty());
        let anonymous = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("{}/plexspaces-probe/", store.s3_endpoint))
            .send()
            .await
            .unwrap();
        assert_eq!(anonymous.status().as_u16(), 403);
    }
}
