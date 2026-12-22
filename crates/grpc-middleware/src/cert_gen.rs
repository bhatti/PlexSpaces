// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Certificate generation for mTLS node-to-node communication.
//!
//! Generates CA and node certificates using `rcgen` for self-signed mTLS.
//! Intended for dev/test; production should use cert-manager or Vault PKI.
//!
//! ## Security Note
//! Auto-generated certificates are **not** for production use.
//! Rotate them or replace with a proper CA before deploying outside dev.

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Certificate generation errors.
#[derive(Debug, Error)]
pub enum CertGenError {
    /// I/O error when reading or writing certificate files.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Certificate generation failed.
    #[error("Certificate generation failed: {0}")]
    GenerationFailed(String),
    /// The specified certificate directory is invalid.
    #[error("Invalid certificate directory: {0}")]
    InvalidDirectory(String),
}

/// Paths for a generated cert set (CA + server/node).
#[derive(Debug, Clone)]
pub struct CertificatePaths {
    /// Path to the CA certificate PEM file.
    pub ca_cert: PathBuf,
    /// Path to the CA private key PEM file.
    pub ca_key: PathBuf,
    /// Path to the server certificate PEM file.
    pub server_cert: PathBuf,
    /// Path to the server private key PEM file.
    pub server_key: PathBuf,
}

impl CertificatePaths {
    /// Create certificate paths rooted at the given directory.
    pub fn new(cert_dir: &Path) -> Self {
        Self {
            ca_cert: cert_dir.join("ca.crt"),
            ca_key: cert_dir.join("ca.key"),
            server_cert: cert_dir.join("server.crt"),
            server_key: cert_dir.join("server.key"),
        }
    }

    /// Returns true if all four certificate/key files exist on disk.
    pub fn all_exist(&self) -> bool {
        self.ca_cert.exists()
            && self.ca_key.exists()
            && self.server_cert.exists()
            && self.server_key.exists()
    }
}

/// A file written next to its final path, waiting to be renamed into place.
struct StagedFile {
    tmp_path: PathBuf,
    final_path: PathBuf,
}

impl StagedFile {
    /// Moves the staged file over its final path.
    fn commit(self) -> Result<(), CertGenError> {
        fs::rename(&self.tmp_path, &self.final_path)?;
        Ok(())
    }
}

/// Writes `contents` to a sibling temp file of `path` and fsyncs it. A `private` file (a key)
/// is created with mode 0600 (set at creation, so there is no window with default
/// permissions); renaming it over `path` later also replaces an older file that had looser
/// permissions. Mirrors `JwtKeyPair::load_or_generate`.
fn stage_file(path: &Path, contents: &[u8], private: bool) -> Result<StagedFile, CertGenError> {
    use std::io::Write;

    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp_path = PathBuf::from(tmp_name);

    // A stale temp file from a crashed run could carry looser permissions, and
    // `create_new` below refuses to reuse it.
    match fs::remove_file(&tmp_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options.open(&tmp_path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(StagedFile {
        tmp_path,
        final_path: path.to_path_buf(),
    })
}

/// Replaces a set of files whose members only make sense together (a CA and the certificates
/// it signed). Every file is staged first; then `last` is removed, the other files are renamed
/// into place and `last` is renamed in. Until that final rename `last` does not exist, so
/// [`CertificatePaths::all_exist`] is false and a crash cannot leave a set that looks complete
/// but mixes old and new members.
fn replace_set(others: Vec<StagedFile>, last: StagedFile) -> Result<(), CertGenError> {
    match fs::remove_file(&last.final_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    for staged in others {
        staged.commit()?;
    }
    last.commit()
}

/// The CA name when the caller gives none.
const DEFAULT_CA_COMMON_NAME: &str = "PlexSpaces CA";

/// Generates mTLS certificates using `rcgen`.
#[derive(Debug)]
pub struct CertificateGenerator {
    cert_dir: PathBuf,
    ca_common_name: String,
}

impl CertificateGenerator {
    /// Create a new generator using the given certificate directory (created if absent).
    pub fn new(cert_dir: impl AsRef<Path>) -> Result<Self, CertGenError> {
        let cert_dir = cert_dir.as_ref().to_path_buf();
        if !cert_dir.exists() {
            fs::create_dir_all(&cert_dir)?;
        }
        if !cert_dir.is_dir() {
            return Err(CertGenError::InvalidDirectory(format!(
                "Not a directory: {}",
                cert_dir.display()
            )));
        }
        Ok(Self {
            cert_dir,
            ca_common_name: DEFAULT_CA_COMMON_NAME.to_string(),
        })
    }

    /// Names the generated CA (default `PlexSpaces CA`).
    pub fn with_ca_common_name(mut self, common_name: impl Into<String>) -> Self {
        self.ca_common_name = common_name.into();
        self
    }

    /// Generate a self-signed CA certificate + key, writing PEM files to `cert_dir`.
    ///
    /// Idempotent: returns existing paths without regenerating if all CA files are present.
    pub fn generate_ca(
        &self,
        common_name: Option<&str>,
        validity_days: Option<u32>,
    ) -> Result<CertificatePaths, CertGenError> {
        let paths = CertificatePaths::new(&self.cert_dir);

        // Idempotent: skip if CA files already exist.
        if paths.ca_cert.exists() && paths.ca_key.exists() {
            return Ok(paths);
        }

        let cn = common_name.unwrap_or(&self.ca_common_name);
        let days = validity_days.unwrap_or(365) as i64;
        let (cert_pem, key_pem) = Self::make_ca_pem(cn, days)?;

        let key = stage_file(&paths.ca_key, key_pem.as_bytes(), true)?;
        let cert = stage_file(&paths.ca_cert, cert_pem.as_bytes(), false)?;
        replace_set(vec![key], cert)?;
        Ok(paths)
    }

    /// Generate a server/node certificate.
    ///
    /// In dev mode this is a freshly self-signed cert (the CA and server cert are generated
    /// together so the CA can sign the server cert without reloading PEM).
    /// If CA PEM already exists on disk it is overwritten so the CA–cert chain remains valid.
    pub fn generate_server_cert(
        &self,
        common_name: &str,
        san_dns_names: Vec<String>,
        validity_days: Option<u32>,
    ) -> Result<CertificatePaths, CertGenError> {
        let now = time::OffsetDateTime::now_utc();
        let days = validity_days.unwrap_or(90) as i64;
        self.write_server_set(
            common_name,
            san_dns_names,
            now,
            now + time::Duration::days(days),
        )
    }

    /// Like [`Self::generate_server_cert`], valid exactly from `not_before` to `not_after` (the CA
    /// keeps its usual window); mints expired or not-yet-valid certificates. Takes std types only.
    pub fn generate_server_cert_valid_between(
        &self,
        common_name: &str,
        san_dns_names: Vec<String>,
        not_before: std::time::SystemTime,
        not_after: std::time::SystemTime,
    ) -> Result<CertificatePaths, CertGenError> {
        if not_after <= not_before {
            return Err(CertGenError::GenerationFailed(
                "not_after must be later than not_before".to_string(),
            ));
        }
        self.write_server_set(
            common_name,
            san_dns_names,
            not_before.into(),
            not_after.into(),
        )
    }

    fn write_server_set(
        &self,
        common_name: &str,
        san_dns_names: Vec<String>,
        not_before: time::OffsetDateTime,
        not_after: time::OffsetDateTime,
    ) -> Result<CertificatePaths, CertGenError> {
        // Always regenerate both CA and server cert together so the CA can sign the server.
        let paths = CertificatePaths::new(&self.cert_dir);
        let (ca_cert_pem, ca_key_pem, server_cert_pem, server_key_pem) =
            Self::make_ca_and_server_pem(
                &self.ca_common_name,
                common_name,
                san_dns_names,
                not_before,
                not_after,
            )?;

        let ca_key = stage_file(&paths.ca_key, ca_key_pem.as_bytes(), true)?;
        let ca_cert = stage_file(&paths.ca_cert, ca_cert_pem.as_bytes(), false)?;
        let server_key = stage_file(&paths.server_key, server_key_pem.as_bytes(), true)?;
        let server_cert = stage_file(&paths.server_cert, server_cert_pem.as_bytes(), false)?;
        replace_set(vec![ca_key, ca_cert, server_key], server_cert)?;
        Ok(paths)
    }

    /// Generate CA + server cert in one shot (most common entry point).
    ///
    /// Idempotent: if all four files already exist, returns their paths unchanged.
    pub fn generate_all(
        &self,
        service_id: &str,
        san_dns_names: Vec<String>,
    ) -> Result<CertificatePaths, CertGenError> {
        let paths = CertificatePaths::new(&self.cert_dir);
        if paths.all_exist() {
            return Ok(paths);
        }
        self.generate_server_cert(service_id, san_dns_names, None)
    }

    // ─── Private helpers ─────────────────────────────────────────────────────

    fn make_ca_pem(cn: &str, days: i64) -> Result<(String, String), CertGenError> {
        let key = KeyPair::generate().map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;

        let mut params = CertificateParams::new(vec![])
            .map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, cn);
        params.distinguished_name = dn;
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.not_before = time::OffsetDateTime::now_utc();
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(days);

        let cert = params
            .self_signed(&key)
            .map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;
        Ok((cert.pem(), key.serialize_pem()))
    }

    fn make_ca_and_server_pem(
        ca_cn: &str,
        server_cn: &str,
        san_dns_names: Vec<String>,
        server_not_before: time::OffsetDateTime,
        server_not_after: time::OffsetDateTime,
    ) -> Result<(String, String, String, String), CertGenError> {
        // Generate CA key + cert.
        let ca_key =
            KeyPair::generate().map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;
        let mut ca_params = CertificateParams::new(vec![])
            .map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;
        {
            let mut dn = DistinguishedName::new();
            dn.push(DnType::CommonName, ca_cn);
            ca_params.distinguished_name = dn;
        }
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.not_before = time::OffsetDateTime::now_utc();
        // The CA must outlive what it signs, or the server certificate is cut short.
        ca_params.not_after =
            (time::OffsetDateTime::now_utc() + time::Duration::days(365)).max(server_not_after);
        let ca_cert = ca_params
            .self_signed(&ca_key)
            .map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;

        // Build SANs — always include localhost.
        let mut sans: Vec<SanType> = san_dns_names
            .iter()
            .map(|n| SanType::DnsName(n.clone().try_into().expect("SAN")))
            .collect();
        if !san_dns_names.iter().any(|n| n == "localhost") {
            sans.push(SanType::DnsName("localhost".try_into().expect("SAN")));
        }

        // Generate server key + cert signed by CA.
        let server_key =
            KeyPair::generate().map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;
        let mut server_params = CertificateParams::new(vec![])
            .map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;
        {
            let mut dn = DistinguishedName::new();
            dn.push(DnType::CommonName, server_cn);
            server_params.distinguished_name = dn;
        }
        server_params.subject_alt_names = sans;
        server_params.not_before = server_not_before;
        server_params.not_after = server_not_after;
        let server_cert = server_params
            .signed_by(&server_key, &ca_cert, &ca_key)
            .map_err(|e| CertGenError::GenerationFailed(e.to_string()))?;

        Ok((
            ca_cert.pem(),
            ca_key.serialize_pem(),
            server_cert.pem(),
            server_key.serialize_pem(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// What the CLI relies on: the CA carries the given name and outlives a long server
    /// certificate, and the server certificate names `plexspaces.local` when asked.
    #[test]
    fn a_named_ca_outlives_the_server_certificate_it_signed() {
        use x509_parser::pem::parse_x509_pem;
        let dir = TempDir::new().unwrap();
        let paths = CertificateGenerator::new(dir.path())
            .unwrap()
            .with_ca_common_name("Acme CA")
            .generate_server_cert("node-1", vec!["plexspaces.local".to_string()], Some(1000))
            .unwrap();

        let ca_pem = fs::read(&paths.ca_cert).unwrap();
        let server_pem = fs::read(&paths.server_cert).unwrap();
        let (_, ca) = parse_x509_pem(&ca_pem).unwrap();
        let (_, server) = parse_x509_pem(&server_pem).unwrap();
        let ca = ca.parse_x509().unwrap();
        let server = server.parse_x509().unwrap();

        assert!(ca.subject().to_string().contains("Acme CA"));
        assert!(ca.validity().not_after >= server.validity().not_after);
        let names = server
            .subject_alternative_name()
            .unwrap()
            .unwrap()
            .value
            .general_names
            .clone();
        assert!(
            names
                .iter()
                .any(|n| n.to_string().contains("plexspaces.local")),
            "{names:?}"
        );
    }

    #[test]
    fn test_certificate_paths_new() {
        let dir = Path::new("/tmp/certs");
        let paths = CertificatePaths::new(dir);
        assert_eq!(paths.ca_cert, dir.join("ca.crt"));
        assert_eq!(paths.server_key, dir.join("server.key"));
    }

    #[test]
    fn test_certificate_paths_all_exist() {
        let temp_dir = TempDir::new().unwrap();
        let paths = CertificatePaths::new(temp_dir.path());
        assert!(!paths.all_exist());
        fs::write(&paths.ca_cert, "x").unwrap();
        fs::write(&paths.ca_key, "x").unwrap();
        fs::write(&paths.server_cert, "x").unwrap();
        fs::write(&paths.server_key, "x").unwrap();
        assert!(paths.all_exist());
    }

    #[test]
    fn test_certificate_generator_new() {
        let temp_dir = TempDir::new().unwrap();
        assert!(CertificateGenerator::new(temp_dir.path()).is_ok());
    }

    #[test]
    fn test_certificate_generator_new_creates_directory() {
        let temp_dir = TempDir::new().unwrap();
        let subdir = temp_dir.path().join("certs");
        assert!(CertificateGenerator::new(&subdir).is_ok());
        assert!(subdir.is_dir());
    }

    #[test]
    fn test_certificate_generator_new_invalid_path() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("file.txt");
        fs::write(&file_path, "test").unwrap();
        let result = CertificateGenerator::new(&file_path);
        assert!(result.unwrap_err().to_string().contains("Not a directory"));
    }

    #[test]
    fn test_generate_ca_produces_valid_pem() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let paths = gen.generate_ca(Some("Test CA"), Some(30)).unwrap();
        assert!(paths.ca_cert.exists());
        assert!(paths.ca_key.exists());
        let pem = fs::read_to_string(&paths.ca_cert).unwrap();
        assert!(pem.contains("BEGIN CERTIFICATE"), "CA cert should be PEM");
    }

    #[test]
    fn test_generate_ca_idempotent() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        gen.generate_ca(None, None).unwrap();
        let content1 = fs::read_to_string(temp_dir.path().join("ca.crt")).unwrap();
        gen.generate_ca(None, None).unwrap();
        let content2 = fs::read_to_string(temp_dir.path().join("ca.crt")).unwrap();
        assert_eq!(
            content1, content2,
            "idempotent: should not overwrite existing certs"
        );
    }

    #[test]
    fn test_generate_server_cert_produces_valid_pem() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let paths = gen
            .generate_server_cert("node-1", vec!["node-1.local".to_string()], Some(30))
            .unwrap();
        assert!(paths.all_exist());
        let pem = fs::read_to_string(&paths.server_cert).unwrap();
        assert!(pem.contains("BEGIN CERTIFICATE"));
    }

    #[test]
    fn test_generate_all() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let paths = gen
            .generate_all("node-1", vec!["node-1.local".to_string()])
            .unwrap();
        assert!(paths.all_exist());
    }

    #[test]
    fn test_generate_all_idempotent() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let paths1 = gen.generate_all("node-1", vec![]).unwrap();
        let cert1 = fs::read_to_string(&paths1.server_cert).unwrap();
        let paths2 = gen.generate_all("node-1", vec![]).unwrap();
        let cert2 = fs::read_to_string(&paths2.server_cert).unwrap();
        assert_eq!(cert1, cert2);
    }

    #[cfg(unix)]
    #[test]
    fn private_keys_are_written_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let paths = gen.generate_server_cert("svc", vec![], None).unwrap();
        for key in [&paths.ca_key, &paths.server_key] {
            let mode = fs::metadata(key).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} must be owner-only", key.display());
        }
        assert!(!temp_dir.path().join("server.key.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn generate_ca_key_is_mode_0600_and_replaces_loose_stale_temp() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir = TempDir::new().unwrap();
        let stale = temp_dir.path().join("ca.key.tmp");
        fs::write(&stale, "stale").unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o644)).unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let paths = gen.generate_ca(None, None).unwrap();
        let mode = fs::metadata(&paths.ca_key).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(fs::read_to_string(&paths.ca_key)
            .unwrap()
            .contains("PRIVATE KEY"));
    }

    #[test]
    fn an_interrupted_replacement_never_leaves_a_set_that_looks_complete() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let paths = gen.generate_server_cert("svc", vec![], None).unwrap();
        assert!(paths.all_exist());
        let old_ca_cert = fs::read_to_string(&paths.ca_cert).unwrap();

        // Make the middle of the replacement fail: a directory cannot be renamed over.
        fs::remove_file(&paths.server_key).unwrap();
        fs::create_dir(&paths.server_key).unwrap();
        let result = gen.generate_server_cert("svc", vec![], None);

        assert!(matches!(result, Err(CertGenError::Io(_))));
        assert!(
            !paths.all_exist(),
            "the old server certificate must not pair with the new CA"
        );
        assert!(!paths.server_cert.exists());
        assert_ne!(
            old_ca_cert,
            fs::read_to_string(&paths.ca_cert).unwrap(),
            "the failure happened after the new CA was already in place"
        );
    }

    #[test]
    fn no_temp_files_remain_after_generation() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        gen.generate_all("svc", vec![]).unwrap();
        let leftovers: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// Splits one DER element into (tag, content, rest).
    fn der_element(bytes: &[u8]) -> (u8, &[u8], &[u8]) {
        let tag = bytes[0];
        let (len, header) = if bytes[1] < 0x80 {
            (bytes[1] as usize, 2)
        } else {
            let n = (bytes[1] & 0x7f) as usize;
            let len = bytes[2..2 + n]
                .iter()
                .fold(0usize, |l, b| (l << 8) | *b as usize);
            (len, 2 + n)
        };
        (tag, &bytes[header..header + len], &bytes[header + len..])
    }

    /// Parses a DER UTCTime/GeneralizedTime (`[YY]YYMMDDHHMMSSZ`) into unix seconds.
    fn der_time_to_unix(tag: u8, content: &[u8]) -> i64 {
        let text = std::str::from_utf8(content).unwrap();
        let (year, rest) = match tag {
            0x17 => {
                let yy: i32 = text[..2].parse().unwrap();
                (if yy < 50 { 2000 + yy } else { 1900 + yy }, &text[2..])
            }
            0x18 => (text[..4].parse().unwrap(), &text[4..]),
            other => panic!("unexpected time tag {other:#x}"),
        };
        let field = |i: usize| -> u8 { rest[i * 2..i * 2 + 2].parse().unwrap() };
        let date = time::Date::from_calendar_date(
            year,
            time::Month::try_from(field(0)).unwrap(),
            field(1),
        )
        .unwrap();
        date.with_hms(field(2), field(3), field(4))
            .unwrap()
            .assume_utc()
            .unix_timestamp()
    }

    /// Reads (notBefore, notAfter) as unix seconds out of a PEM certificate.
    fn validity_of(cert_path: &Path) -> (i64, i64) {
        let mut reader = std::io::BufReader::new(fs::File::open(cert_path).unwrap());
        let der = rustls_pemfile::certs(&mut reader).next().unwrap().unwrap();
        let (_, certificate, _) = der_element(der.as_ref());
        let (_, tbs, _) = der_element(certificate);
        let mut rest = tbs;
        // Skip the optional [0] version, then serial, signature algorithm and issuer.
        if rest[0] == 0xa0 {
            rest = der_element(rest).2;
        }
        for _ in 0..3 {
            rest = der_element(rest).2;
        }
        let (_, validity, _) = der_element(rest);
        let (not_before_tag, not_before, rest) = der_element(validity);
        let (not_after_tag, not_after, _) = der_element(rest);
        (
            der_time_to_unix(not_before_tag, not_before),
            der_time_to_unix(not_after_tag, not_after),
        )
    }

    fn unix(t: std::time::SystemTime) -> i64 {
        match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(e) => -(e.duration().as_secs() as i64),
        }
    }

    #[test]
    fn explicit_validity_is_written_into_the_certificate() {
        use std::time::{Duration, SystemTime};
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let day = Duration::from_secs(86_400);
        let now = SystemTime::now();
        let (not_before, not_after) = (now - 3 * day, now - day);

        let paths = gen
            .generate_server_cert_valid_between("svc", vec![], not_before, not_after)
            .unwrap();

        let (read_before, read_after) = validity_of(&paths.server_cert);
        assert_eq!(read_before, unix(not_before));
        assert_eq!(read_after, unix(not_after));
        assert!(read_after < unix(now), "the certificate is already expired");
        let (ca_before, ca_after) = validity_of(&paths.ca_cert);
        assert!(
            ca_before <= unix(now) && unix(now) < ca_after,
            "the CA keeps its usual window"
        );
    }

    #[test]
    fn a_not_yet_valid_window_is_written_into_the_certificate() {
        use std::time::{Duration, SystemTime};
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let day = Duration::from_secs(86_400);
        let now = SystemTime::now();

        let paths = gen
            .generate_server_cert_valid_between("svc", vec![], now + day, now + 2 * day)
            .unwrap();

        let (read_before, _) = validity_of(&paths.server_cert);
        assert!(read_before > unix(now), "the certificate is not valid yet");
    }

    #[test]
    fn whole_days_api_still_starts_now_and_lasts_the_given_days() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let before = unix(std::time::SystemTime::now());
        let paths = gen.generate_server_cert("svc", vec![], Some(30)).unwrap();
        let after = unix(std::time::SystemTime::now());

        let (not_before, not_after) = validity_of(&paths.server_cert);
        assert!(before <= not_before && not_before <= after);
        assert_eq!(not_after - not_before, 30 * 86_400);
    }

    #[test]
    fn an_empty_or_inverted_validity_window_is_rejected() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let now = std::time::SystemTime::now();
        let err = gen
            .generate_server_cert_valid_between("svc", vec![], now, now)
            .unwrap_err();
        assert!(err.to_string().contains("not_after must be later"), "{err}");
        assert!(!CertificatePaths::new(temp_dir.path()).server_cert.exists());
    }

    #[test]
    fn test_generate_server_cert_creates_ca() {
        let temp_dir = TempDir::new().unwrap();
        let gen = CertificateGenerator::new(temp_dir.path()).unwrap();
        let paths = gen.generate_server_cert("svc", vec![], None).unwrap();
        assert!(paths.all_exist());
        let ca_pem = fs::read_to_string(&paths.ca_cert).unwrap();
        assert!(ca_pem.contains("BEGIN CERTIFICATE"));
    }
}
