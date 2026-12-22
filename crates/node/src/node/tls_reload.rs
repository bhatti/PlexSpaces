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

//! Reload of the inbound TLS material (certificate, key, client CA, CRLs).
//!
//! Certificates are renewed every few weeks (cert-manager, ACME). The node re-reads its TLS
//! files on an interval and swaps in a changed set, so a renewal needs no restart.
//!
//! ## Design
//! - Polling the file contents, not a filesystem watcher: it needs no dependency, behaves the
//!   same on every platform, and survives Kubernetes secret mounts, where a renewal replaces a
//!   symlink. Contents, not modification times, are compared for the same reason.
//! - A new set that fails to load or to build (unreadable, bad PEM, key of another
//!   certificate, expired CRL) is refused and the previous set keeps serving; the refusal is
//!   logged once per distinct set and counted, so a half-written renewal retries on the next
//!   tick without flooding the log. A CRL file that holds no list, or whose list is past its
//!   `nextUpdate`, refuses the set the same way (rustls would otherwise run without
//!   revocation, or refuse every client at handshake time).
//! - Listeners take the current acceptor per connection ([`ReloadableAcceptor`]), so open
//!   connections finish on the old certificate.

use std::time::Duration;

use plexspaces_grpc_middleware::{warn_if_key_is_shared, TlsServerConfig};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;

use crate::http_serve::ReloadableAcceptor;

/// How often the files are re-read when `certificate_rotation_interval` is unset or zero.
pub(crate) const DEFAULT_RELOAD_INTERVAL: Duration = Duration::from_secs(60);

/// Lower bound of the interval: a tighter loop only burns CPU re-reading unchanged files.
const MIN_RELOAD_INTERVAL: Duration = Duration::from_secs(1);

/// Upper bound of the interval: a huge value would overflow the timer, and a renewal that is
/// noticed a day late is already too late for a short-lived certificate.
const MAX_RELOAD_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Where the inbound TLS material lives.
#[derive(Clone)]
pub(crate) struct TlsSource {
    pub(crate) cert: String,
    pub(crate) key: String,
    /// `Some` selects mutual TLS.
    pub(crate) client_ca: Option<String>,
    pub(crate) crls: Vec<String>,
}

impl TlsSource {
    fn load(&self) -> Result<TlsServerConfig, Box<dyn std::error::Error + Send + Sync>> {
        TlsServerConfig::from_files(&self.cert, &self.key, self.client_ca.as_deref(), &self.crls)
    }
}

/// What one reload attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReloadOutcome {
    /// The files hold what is already being served (or what was already refused).
    Unchanged,
    /// A new set is serving.
    Reloaded,
    /// The new set was refused; the previous one keeps serving.
    Rejected,
}

/// Re-reads the TLS files and replaces the acceptor of the listeners when they changed.
pub(crate) struct TlsReloader {
    source: TlsSource,
    /// The last set examined, accepted or refused, so an unchanged refused set is not retried
    /// and logged on every tick.
    seen: TlsServerConfig,
    /// The read failure last logged, so a file missing for a while is reported once.
    unreadable: Option<String>,
    /// Whether the served set's expired CRL was already reported.
    expiry_reported: bool,
    tx: watch::Sender<TlsAcceptor>,
    interval: Duration,
}

impl TlsReloader {
    /// Loads the files once, as startup does, and returns the reloader with the acceptor the
    /// listeners share.
    ///
    /// # Errors
    /// A message naming what could not be loaded or built.
    pub(crate) fn start(
        source: TlsSource,
        interval: Duration,
    ) -> Result<(Self, ReloadableAcceptor), String> {
        warn_if_key_is_shared(&source.key);
        let seen = source.load().map_err(|e| e.to_string())?;
        let config = seen.build_rustls_config().map_err(|e| e.to_string())?;
        let (tx, acceptor) = ReloadableAcceptor::new(TlsAcceptor::from(config));
        let interval = interval.clamp(MIN_RELOAD_INTERVAL, MAX_RELOAD_INTERVAL);
        let reloader = Self {
            source,
            seen,
            unreadable: None,
            expiry_reported: false,
            tx,
            interval,
        };
        Ok((reloader, acceptor))
    }

    /// One reload attempt.
    pub(crate) async fn reload(&mut self) -> ReloadOutcome {
        let source = self.source.clone();
        // Blocking file reads must not stall the runtime thread of the node.
        let loaded = tokio::task::spawn_blocking(move || source.load()).await;
        let outcome = match loaded {
            Ok(Ok(config)) => {
                self.unreadable = None;
                self.apply(config)
            }
            Ok(Err(error)) => {
                // A file may be mid-rename; `seen` is untouched so the next tick retries, and
                // the same failure is reported once.
                let error = error.to_string();
                if self.unreadable.as_ref() == Some(&error) {
                    return ReloadOutcome::Unchanged;
                }
                tracing::warn!(
                    %error,
                    "inbound TLS reload: files not readable; keeping the current certificate"
                );
                self.unreadable = Some(error);
                ReloadOutcome::Rejected
            }
            Err(error) => {
                tracing::warn!(%error, "inbound TLS reload: reader task failed");
                ReloadOutcome::Rejected
            }
        };
        let result = match outcome {
            ReloadOutcome::Unchanged => {
                self.report_expired_crl();
                return outcome;
            }
            ReloadOutcome::Reloaded => "reloaded",
            ReloadOutcome::Rejected => "rejected",
        };
        metrics::counter!("plexspaces_inbound_tls_reload_total", "result" => result).increment(1);
        outcome
    }

    /// A CRL of the served set can pass its `nextUpdate` while the files stay the same; the
    /// handshakes then fail for every client of that CA, so say so once.
    fn report_expired_crl(&mut self) {
        match self.seen.crl_ders() {
            Err(error) if !self.expiry_reported => {
                self.expiry_reported = true;
                tracing::error!(
                    %error,
                    "inbound TLS: a revocation list expired; clients are refused"
                );
                metrics::counter!("plexspaces_inbound_tls_reload_total", "result" => "crl_expired")
                    .increment(1);
            }
            Ok(_) => self.expiry_reported = false,
            Err(_) => {}
        }
    }

    fn apply(&mut self, config: TlsServerConfig) -> ReloadOutcome {
        if config == self.seen {
            return ReloadOutcome::Unchanged;
        }
        match config.build_rustls_config() {
            Ok(built) => {
                self.seen = config;
                self.expiry_reported = false;
                self.tx.send_replace(TlsAcceptor::from(built));
                tracing::info!("inbound TLS reload: serving the renewed certificate set");
                ReloadOutcome::Reloaded
            }
            Err(error) => {
                self.seen = config;
                tracing::warn!(
                    %error,
                    "inbound TLS reload: new certificate set refused; keeping the current one"
                );
                ReloadOutcome::Rejected
            }
        }
    }

    /// Reloads every interval until `stop` completes.
    pub(crate) async fn run(mut self, stop: impl std::future::Future<Output = ()>) {
        tokio::pin!(stop);
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick fires at once; startup just loaded the files.
        ticker.tick().await;
        loop {
            tokio::select! {
                () = &mut stop => break,
                _ = ticker.tick() => {
                    self.reload().await;
                }
            }
        }
    }
}

/// The reload interval of `certificate_rotation_interval`: unset or zero is the default.
pub(crate) fn interval_of(configured: Option<&prost_types::Duration>) -> Duration {
    configured
        .and_then(|d| {
            let seconds = Duration::from_secs(u64::try_from(d.seconds).ok()?);
            // Not `Duration::new`: its nanosecond carry panics on a huge seconds value.
            seconds.checked_add(Duration::from_nanos(u64::try_from(d.nanos).ok()?))
        })
        .filter(|d| !d.is_zero())
        .unwrap_or(DEFAULT_RELOAD_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_grpc_middleware::{CertificateGenerator, CertificatePaths};
    use plexspaces_test_utils::wait::HANG_GUARD;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A CA and a `localhost` certificate in a temp directory.
    struct Pki {
        _dir: tempfile::TempDir,
        paths: CertificatePaths,
    }

    impl Pki {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let paths = CertificateGenerator::new(dir.path())
                .unwrap()
                .generate_all("localhost", vec!["localhost".to_string()])
                .unwrap();
            Self { _dir: dir, paths }
        }

        /// A client that trusts this PKI's CA.
        fn connector(&self) -> tokio_rustls::TlsConnector {
            let pem = std::fs::read(&self.paths.ca_cert).unwrap();
            let ca = rustls_pemfile::certs(&mut pem.as_slice())
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let mut roots = rustls::RootCertStore::empty();
            roots.add_parsable_certificates(ca);
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            tokio_rustls::TlsConnector::from(Arc::new(config))
        }
    }

    /// The served set: copies of a PKI's files that tests overwrite like a renewal does.
    struct Served {
        _dir: tempfile::TempDir,
        source: TlsSource,
    }

    impl Served {
        fn from(pki: &Pki) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let source = TlsSource {
                cert: dir.path().join("cert.pem").to_str().unwrap().to_string(),
                key: dir.path().join("key.pem").to_str().unwrap().to_string(),
                client_ca: None,
                crls: vec![],
            };
            let served = Self { _dir: dir, source };
            served.renew_with(pki);
            served
        }

        fn renew_with(&self, pki: &Pki) {
            std::fs::copy(&pki.paths.server_cert, &self.source.cert).unwrap();
            std::fs::copy(&pki.paths.server_key, &self.source.key).unwrap();
        }
    }

    /// Whether a client trusting `pki` completes a handshake with the listener's current
    /// acceptor.
    async fn handshake_succeeds(acceptor: &ReloadableAcceptor, pki: &Pki) -> bool {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let acceptor = acceptor.current();
        let server = tokio::spawn(async move {
            let mut tls = acceptor.accept(server_io).await.ok()?;
            let mut byte = [0u8; 1];
            tls.read_exact(&mut byte).await.ok()?;
            Some(())
        });
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let connected = tokio::time::timeout(HANG_GUARD, pki.connector().connect(name, client_io))
            .await
            .expect("the handshake must end");
        let ok = match connected {
            Ok(mut tls) => tls.write_all(b"x").await.is_ok(),
            Err(_) => false,
        };
        let _ = server.await;
        ok
    }

    fn start(served: &Served) -> (TlsReloader, ReloadableAcceptor) {
        TlsReloader::start(served.source.clone(), Duration::from_secs(60)).unwrap()
    }

    #[tokio::test]
    async fn unchanged_files_change_nothing() {
        let a = Pki::new();
        let served = Served::from(&a);
        let (mut reloader, acceptor) = start(&served);

        assert_eq!(reloader.reload().await, ReloadOutcome::Unchanged);
        assert!(handshake_succeeds(&acceptor, &a).await);
    }

    #[tokio::test]
    async fn a_renewed_certificate_serves_new_connections_without_a_restart() {
        let (old, new) = (Pki::new(), Pki::new());
        let served = Served::from(&old);
        let (mut reloader, acceptor) = start(&served);
        assert!(handshake_succeeds(&acceptor, &old).await);
        assert!(!handshake_succeeds(&acceptor, &new).await);

        served.renew_with(&new);

        assert_eq!(reloader.reload().await, ReloadOutcome::Reloaded);
        assert!(handshake_succeeds(&acceptor, &new).await);
        assert!(!handshake_succeeds(&acceptor, &old).await);
        assert_eq!(reloader.reload().await, ReloadOutcome::Unchanged);
    }

    #[tokio::test]
    async fn a_bad_renewal_is_refused_and_the_old_certificate_keeps_serving() {
        let (old, other) = (Pki::new(), Pki::new());
        let served = Served::from(&old);
        let (mut reloader, acceptor) = start(&served);

        // Certificate of one PKI with the key of another: the set does not build.
        std::fs::copy(&other.paths.server_cert, &served.source.cert).unwrap();
        assert_eq!(reloader.reload().await, ReloadOutcome::Rejected);
        assert!(handshake_succeeds(&acceptor, &old).await);
        // The refused set is remembered: the same bytes are not examined again.
        assert_eq!(reloader.reload().await, ReloadOutcome::Unchanged);

        // Garbage in the certificate file.
        std::fs::write(&served.source.cert, b"not pem").unwrap();
        assert_eq!(reloader.reload().await, ReloadOutcome::Rejected);
        assert!(handshake_succeeds(&acceptor, &old).await);

        // A missing file (mid-rename) is retried every tick, never remembered as examined.
        std::fs::remove_file(&served.source.cert).unwrap();
        assert_eq!(reloader.reload().await, ReloadOutcome::Rejected);
        // The same failure is reported once, not on every tick.
        assert_eq!(reloader.reload().await, ReloadOutcome::Unchanged);
        std::fs::copy(&old.paths.server_cert, &served.source.cert).unwrap();
        assert_eq!(reloader.reload().await, ReloadOutcome::Reloaded);
        assert!(handshake_succeeds(&acceptor, &old).await);
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_reloads_on_its_interval_and_ends_on_stop() {
        let (old, new) = (Pki::new(), Pki::new());
        let served = Served::from(&old);
        let (reloader, acceptor) = start(&served);
        let mut changes = acceptor.clone();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(reloader.run(async move {
            let _ = stop_rx.await;
        }));

        // Let the loop start and park on its first interval before the clock moves.
        tokio::task::yield_now().await;
        served.renew_with(&new);
        tokio::time::advance(Duration::from_secs(61)).await;
        // The reload reads files on a blocking thread: a paused clock would auto-advance past the
        // guard while it runs, so the clock runs again from here.
        tokio::time::resume();
        tokio::time::timeout(HANG_GUARD, changes.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(handshake_succeeds(&acceptor, &new).await);

        stop_tx.send(()).unwrap();
        tokio::time::timeout(HANG_GUARD, task)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn the_interval_defaults_when_unset_or_zero_and_is_never_negative() {
        let secs = |seconds, nanos| prost_types::Duration { seconds, nanos };
        assert_eq!(interval_of(None), DEFAULT_RELOAD_INTERVAL);
        assert_eq!(interval_of(Some(&secs(0, 0))), DEFAULT_RELOAD_INTERVAL);
        assert_eq!(interval_of(Some(&secs(-5, 0))), DEFAULT_RELOAD_INTERVAL);
        assert_eq!(interval_of(Some(&secs(30, 0))), Duration::from_secs(30));
        assert_eq!(interval_of(Some(&secs(5, -1))), DEFAULT_RELOAD_INTERVAL);
    }

    #[test]
    fn the_interval_is_clamped_to_its_bounds() {
        let pki = Pki::new();
        let served = Served::from(&pki);
        let reloader = |interval| {
            TlsReloader::start(served.source.clone(), interval)
                .unwrap()
                .0
        };
        assert_eq!(
            reloader(Duration::from_millis(1)).interval,
            MIN_RELOAD_INTERVAL
        );
        assert_eq!(
            reloader(Duration::from_secs(u64::MAX / 2)).interval,
            MAX_RELOAD_INTERVAL
        );
    }

    #[test]
    fn a_missing_file_at_startup_is_an_error_naming_it() {
        let source = TlsSource {
            cert: "/no/such/cert.pem".into(),
            key: "/no/such/key.pem".into(),
            client_ca: None,
            crls: vec![],
        };
        let error = TlsReloader::start(source, Duration::from_secs(1))
            .err()
            .unwrap();
        assert!(error.contains("Cannot read cert"), "{error}");
    }
}
